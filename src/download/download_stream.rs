//! 单流与多流（H1 / H2 / H3）4KB 对齐分段下载核心执行引擎。
//!
//! 实现流程：
//! 1. 在任务顶层通过 [`JoinWithCleanup`] 并发驱动无 `spawn` 的协议驱动协程 [`run_protocol_drivers`]
//!    与下载逻辑主体，实现同源 H2 / H3 单连接多路复用与 H1 Keep-Alive 复用；
//! 2. 首请求握手（跨协议多跳重定向、Cookie 传播、连接超时保护、断点续传与 `416` 已完成识别）；
//! 3. 支持单偏移续传与多段离散空洞（`unfinished_ranges`）恢复，以及可选 `.dtool.part` 临时文件原子重命名；
//! 4. 根据文件大小与服务器能力决定进入 `SingleConnect`（定长 / H1 `chunked` / EOF-FIN 流）或两阶段 `Sniffing`；
//! 5. 嗅探成功切入 `MutiConnect`，按 4KB 对齐并发拉取剩余区间：
//!    - H1 保留双缓冲向量化接收 `read_vectored((work_buf.uninit(), (next_buf,)))` 与 Keep-Alive 复用；
//!    - H2 / H3 在同源多路复用连接上以 0 RTT 并发开启多条 `Range` 流（超对端并发上限时自动扩容连接），
//!      嗅探收缩首流时由 `Drop` 自动发 `RST_STREAM(CANCEL)` / `STOP_SENDING` 而不中断底层多路复用连接；
//! 6. 所有写入句柄由 RAII `WriteHandleGuard` 托管，确保超时或外部取消时零句柄与零缓冲泄漏。

mod context;
mod io_resume;
mod range_reader;
mod single_stream;
mod worker;

use std::cell::{RefCell, UnsafeCell};
use std::path::PathBuf;
use std::pin::pin;

use compio::fs::OpenOptions;
use futures::future::{Either, select};
use futures::stream::{FuturesUnordered, StreamExt};

use crate::download::client::{ClientInner, DownloadConfig};
use crate::download::error::{DownloadError, TransportError};
use crate::download::interface::{ErrorHook, ProgressHook};
use crate::download::result::{
    ConnectionMode, DownloadReport, TaskFailure, TaskInitedError, TaskUninitedError,
};
use crate::download::schedule::{ALIGN, plan_aligned_segments};
use crate::download::task::{ConnectType, Task};
use crate::transport::client_session::{
    DriverChannel, ExchangeBody, TaskSessions, recycle_exchange_body_on_discard,
    run_protocol_drivers,
};
use crate::transport::cookie_interface::CookieJar;
use crate::transport::header_praser::{
    DefaultHeaderStrategy, HeaderError, HeaderStrategy, PackedTaskMeta,
};
use crate::transport::interface::{DNS, TransportProvider};
use crate::transport::prase_headers::infer_filename_from_uri;
use crate::utils::future::JoinWithCleanup;
use crate::utils::type_alias::TaskId;

use context::{
    SessionPageReclaimGuard, SharedRuntime, SharedTaskRanges, TaskSlotGuard,
    report_direct_progress, request_with_redirects,
};
pub(crate) use io_resume::part_file_path;
use io_resume::{
    collect_unfinished_ranges, open_direct_io_file, rename_part_to_target,
    required_resume_file_len,
};
use single_stream::{
    finalize_unknown_length_download, run_chunked_single_stream, run_eof_single_stream,
};
use worker::{WorkerInit, await_all_workers, dial_range_stream, push_worker, run_segment_worker};

/// 目标文件输出位置配置。
#[derive(Debug, Clone)]
pub enum OutputTarget {
    /// 写入到指定精确文件路径
    File(PathBuf),
    /// 写入到指定目录，文件名由响应 `Content-Disposition` 或最终 URL 自动推导
    Dir(PathBuf),
}

/// 顶层单任务下载入口：在单任务作用域内使用 [`JoinWithCleanup`] 并发驱动协议驱动协程与任务主体（零 `spawn`）。
pub(crate) async fn execute_download_task<C, D, T, E, P>(
    client: &ClientInner<C, D, T>,
    error_hook: &RefCell<E>,
    progress_hook: &RefCell<P>,
    config: &DownloadConfig,
    packed: PackedTaskMeta,
    output_target: OutputTarget,
) -> Result<DownloadReport, TaskFailure>
where
    C: CookieJar,
    D: DNS,
    T: TransportProvider,
    E: ErrorHook<DownloadError>,
    P: ProgressHook,
{
    let dns_cache = UnsafeCell::new(Vec::new());
    let sessions = UnsafeCell::new(TaskSessions::new());
    let drivers = UnsafeCell::new(DriverChannel::new());
    let _reclaim_guard = SessionPageReclaimGuard {
        sessions: &sessions,
        mem_pool: &client.mem_pool,
    };

    let rt = SharedRuntime {
        client,
        error_hook,
        progress_hook,
        dns_cache: &dns_cache,
        sessions: &sessions,
        drivers: &drivers,
        config,
    };

    JoinWithCleanup::new(
        run_protocol_drivers(&drivers),
        Box::pin(execute_download_task_inner(rt, packed, output_target)),
        || {
            // SAFETY: 任务完成、报错或被外部取消时，单线程同步通知所有 H2/H3 会话与驱动协程退出。
            unsafe {
                (&mut *sessions.get()).shutdown_all();
                (&mut *drivers.get()).request_shutdown();
            }
        },
    )
    .await
}

/// 执行完整的单任务下载流程（握手 -> 准备文件 -> 单流或两阶段嗅探多流 / 空洞续传 -> 落盘同步与原子重命名）。
async fn execute_download_task_inner<C, D, T, E, P>(
    rt: SharedRuntime<'_, C, D, T, E, P>,
    mut packed: PackedTaskMeta,
    output_target: OutputTarget,
) -> Result<DownloadReport, TaskFailure>
where
    C: CookieJar,
    D: DNS,
    T: TransportProvider,
    E: ErrorHook<DownloadError>,
    P: ProgressHook,
{
    // 0. 握手前先校验断点续传所需的本地文件是否存在且长度足够；
    //    若本地文件已被删除或截断，立即重置为从 0 开始下载，绝不静默填零或按 416 误判完成
    let mut force_restart_from_zero = false;
    if (packed.downloaded_offset > 0 || !packed.unfinished_ranges.is_empty())
        && let OutputTarget::File(ref target_path) = output_target
    {
        let required_len = required_resume_file_len(
            packed.downloaded_offset,
            &packed.unfinished_ranges,
            packed.file_size,
        );
        let candidate_path = if rt.config.use_part_file {
            let part = part_file_path(target_path);
            if part.exists() {
                part
            } else {
                target_path.clone()
            }
        } else {
            target_path.clone()
        };
        let actual_len = std::fs::metadata(&candidate_path).ok().map(|m| m.len());
        if actual_len.is_none_or(|len| len < required_len) {
            packed.downloaded_offset = 0;
            packed.unfinished_ranges.clear();
            force_restart_from_zero = true;
        }
    }

    // 1. 首请求握手（若断点续传遭遇 ETag/Last-Modified 不匹配，则自动清空偏移与空洞列表从 0 重新握手）
    let (strategy, http_version, body0) = loop {
        let (req_url, req_headers) = DefaultHeaderStrategy::resume_download(&packed);
        let packed_attempt = packed.clone();

        let req_res = request_with_redirects(
            &rt,
            req_url,
            &req_headers,
            false,
            |final_url, persistent_url, version, status, hdrs| {
                let strat = DefaultHeaderStrategy::from_full_response_header(
                    packed_attempt,
                    final_url,
                    persistent_url,
                    status,
                    hdrs,
                )
                .map_err(DownloadError::from)?;
                Ok((strat, version))
            },
        )
        .await;

        match req_res {
            Ok((body, (mut strat, version))) => {
                if force_restart_from_zero {
                    strat.restarted_from_zero = true;
                }
                break (strat, version, body);
            }
            Err(DownloadError::Transport(TransportError::Header(
                HeaderError::ValidatorMismatch,
            ))) if packed.downloaded_offset > 0 || !packed.unfinished_ranges.is_empty() => {
                rt.error_hook
                    .borrow_mut()
                    .record_inner_error(DownloadError::ValidatorMismatch);
                packed.downloaded_offset = 0;
                packed.unfinished_ranges.clear();
                packed.etag = None;
                packed.last_modified = None;
                packed.file_size = None;
                force_restart_from_zero = true;
                continue;
            }
            Err(e) => {
                return Err(TaskUninitedError::from(e).into());
            }
        }
    };

    // 2. 推导最终落盘路径与实际工作文件路径（支持 `.dtool.part` 原子重命名）
    let output_path = match output_target {
        OutputTarget::File(p) => p,
        OutputTarget::Dir(dir) => {
            let name = strategy
                .suggested_filename()
                .map(ToString::to_string)
                .or_else(|| infer_filename_from_uri(strategy.final_url()))
                .or_else(|| infer_filename_from_uri(strategy.persistent_url()))
                .unwrap_or_else(|| "download.bin".to_string());
            dir.join(name)
        }
    };

    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        recycle_exchange_body_on_discard(body0, &rt.client.mem_pool);
        return Err(TaskUninitedError::from(DownloadError::Io(e)).into());
    }

    let has_holes = !strategy.packed.unfinished_ranges.is_empty();
    let is_resuming = (strategy.effective_start_offset() > 0 || has_holes)
        && !strategy.restarted_from_zero();

    let (working_path, need_rename_part) = if rt.config.use_part_file {
        let part = part_file_path(&output_path);
        if is_resuming && !part.exists() && output_path.exists() {
            (output_path.clone(), false)
        } else {
            (part, true)
        }
    } else {
        (output_path.clone(), false)
    };

    let start_offset = strategy.effective_start_offset();

    // 续传路径二次防线：确认打开前磁盘上的工作文件确实存在且长度不小于已假定落盘偏移，
    // 防止目录模式续传或握手期间外部截断文件导致 `set_len` 静默填零甚至 `416` 误判完成
    if is_resuming {
        let min_existing = required_resume_file_len(
            start_offset,
            &strategy.packed.unfinished_ranges,
            strategy.file_size(),
        );
        let actual_len = std::fs::metadata(&working_path).ok().map(|m| m.len());
        if actual_len.is_none_or(|len| len < min_existing) {
            recycle_exchange_body_on_discard(body0, &rt.client.mem_pool);
            let mut reset_cp = strategy.into_data();
            reset_cp.downloaded_offset = 0;
            reset_cp.unfinished_ranges.clear();
            return Err(TaskInitedError {
                source: DownloadError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "本地续传文件 {} 缺失或长度不足（期望至少 {} 字节，实际 {:?} 字节）",
                        working_path.display(),
                        min_existing,
                        actual_len
                    ),
                )),
                checkpoint: reset_cp,
                output_path: Some(output_path),
                working_path: need_rename_part.then_some(working_path),
            }
            .into());
        }
    }

    let file_open_res = if is_resuming {
        OpenOptions::new()
            .create(true)
            .write(true)
            .read(true)
            .open(&working_path)
            .await
    } else {
        OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&working_path)
            .await
    };

    let file = match file_open_res {
        Ok(f) => f,
        Err(e) => {
            recycle_exchange_body_on_discard(body0, &rt.client.mem_pool);
            return Err(TaskUninitedError::from(DownloadError::Io(e)).into());
        }
    };

    // 若已知文件总大小，预置目标文件长度以便多流随机偏移向量化落盘
    if let Some(total_size) = strategy.file_size()
        && let Err(e) = file.set_len(total_size).await
    {
        recycle_exchange_body_on_discard(body0, &rt.client.mem_pool);
        return Err(TaskInitedError {
            source: DownloadError::Io(e),
            checkpoint: strategy.into_data(),
            output_path: Some(output_path),
            working_path: need_rename_part.then_some(working_path),
        }
        .into());
    }

    // 尝试打开同路径 Direct I/O 句柄，专供 4KB 地址、偏移与长度均对齐的内存页块使用
    let direct_file = open_direct_io_file(&working_path).await;

    let mut task_slot = TaskSlotGuard::insert(
        &rt.client.task_client,
        Task::new(
            0,
            strategy.persistent_url().clone(),
            strategy.final_url().clone(),
            strategy.packed.etag.clone(),
            strategy.packed.last_modified.clone(),
            strategy.file_size(),
            strategy.suggested_filename().map(ToString::to_string),
            file,
            ConnectType::Sniffing(start_offset),
        )
        .with_direct_file(direct_file),
    );
    let task_id = task_slot.task_id();

    // 3. 处理 0 字节文件或 `416` 识别已完成快速路径
    if !strategy.is_chunked() && !has_holes && strategy.file_size() == Some(start_offset) {
        recycle_exchange_body_on_discard(body0, &rt.client.mem_pool);
        if let Some(f) = task_slot.clone_file() {
            let _ = f.sync_data().await;
        }
        task_slot.release();
        if need_rename_part && let Err(e) = rename_part_to_target(&working_path, &output_path) {
            return Err(TaskInitedError {
                source: DownloadError::Io(e),
                checkpoint: strategy.into_data(),
                output_path: Some(output_path),
                working_path: Some(working_path),
            }
            .into());
        }
        report_direct_progress(&rt, start_offset, Some(start_offset), 0);
        let final_url = strategy.final_url().clone();
        let persistent_url = strategy.persistent_url().clone();
        let suggested_filename = strategy.suggested_filename().map(ToString::to_string);
        let restarted_from_zero = strategy.restarted_from_zero();
        let mut checkpoint = strategy.into_data();
        checkpoint.downloaded_offset = start_offset;
        checkpoint.unfinished_ranges.clear();
        return Ok(DownloadReport {
            output_path,
            final_url,
            persistent_url,
            http_version,
            total_bytes: start_offset,
            mode: ConnectionMode::SingleConnect,
            suggested_filename,
            checkpoint,
            restarted_from_zero,
        });
    }

    // 4. 分支 A：HTTP/1.1 Transfer-Encoding: chunked（原地解码 + 4KB 聚合落盘，多空洞续传禁止进入）
    if !has_holes
        && strategy.is_chunked()
        && matches!(body0, ExchangeBody::H1 { .. })
    {
        let ExchangeBody::H1 {
            stream: stream0,
            head_buf,
            head_len,
            ..
        } = body0
        else {
            unreachable!()
        };
        task_slot.mark_single_connect(start_offset);
        let written_res =
            run_chunked_single_stream(&rt, stream0, head_buf, head_len, task_id, start_offset)
                .await;

        return finalize_unknown_length_download(
            written_res,
            &mut task_slot,
            need_rename_part,
            &working_path,
            output_path,
            start_offset,
            http_version,
            strategy,
        )
        .await;
    }

    // 5. 分支 B：未知总长度（H1 读至 EOF，或 H2/H3 读至 END_STREAM / FIN）
    let Some(file_size) = strategy.file_size() else {
        task_slot.mark_single_connect(start_offset);
        let written_res = run_eof_single_stream(&rt, body0, task_id, start_offset).await;

        return finalize_unknown_length_download(
            written_res,
            &mut task_slot,
            need_rename_part,
            &working_path,
            output_path,
            start_offset,
            http_version,
            strategy,
        )
        .await;
    };

    // 6. 分支 C：已知总长度（支持离散空洞续传、单流或两阶段并发嗅探多流）
    let use_holes = has_holes && !strategy.restarted_from_zero();
    let initial_downloaded = if use_holes {
        let holes_bytes: u64 = strategy
            .packed
            .unfinished_ranges
            .iter()
            .map(|&(s, e)| e.saturating_sub(s))
            .sum();
        file_size.saturating_sub(holes_bytes)
    } else {
        start_offset
    };

    let task_state = UnsafeCell::new(SharedTaskRanges::new(initial_downloaded, Some(file_size)));

    let run_res = if use_holes {
        run_holes_resume(&rt, &task_state, &task_slot, &strategy, task_id, body0).await
    } else {
        run_standard_or_sniffed(
            &rt,
            &task_state,
            &task_slot,
            &strategy,
            task_id,
            start_offset,
            file_size,
            body0,
        )
        .await
    };

    match run_res {
        Ok(mode) => {
            if let Some(f) = task_slot.clone_file() {
                let sync_res = f.sync_data().await;
                drop(f);
                if let Err(e) = sync_res {
                    let mut cp = strategy.into_data();
                    cp.downloaded_offset = start_offset;
                    return Err(TaskInitedError {
                        source: DownloadError::Io(e),
                        checkpoint: cp,
                        output_path: Some(output_path),
                        working_path: need_rename_part.then_some(working_path),
                    }
                    .into());
                }
            }
            task_slot.release();
            if need_rename_part && let Err(e) = rename_part_to_target(&working_path, &output_path) {
                let mut cp = strategy.into_data();
                cp.downloaded_offset = file_size;
                cp.unfinished_ranges.clear();
                return Err(TaskInitedError {
                    source: DownloadError::Io(e),
                    checkpoint: cp,
                    output_path: Some(output_path),
                    working_path: Some(working_path),
                }
                .into());
            }
            let final_url = strategy.final_url().clone();
            let persistent_url = strategy.persistent_url().clone();
            let suggested_filename = strategy.suggested_filename().map(ToString::to_string);
            let restarted_from_zero = strategy.restarted_from_zero();
            let mut checkpoint = strategy.into_data();
            checkpoint.downloaded_offset = file_size;
            checkpoint.unfinished_ranges.clear();
            Ok(DownloadReport {
                output_path,
                final_url,
                persistent_url,
                http_version,
                total_bytes: file_size,
                mode,
                suggested_filename,
                checkpoint,
                restarted_from_zero,
            })
        }
        Err(err) => {
            if let Some(f) = task_slot.clone_file() {
                let _ = f.sync_data().await;
            }
            let mut checkpoint = strategy.into_data();
            let st = task_state.into_inner();
            let unfinished = collect_unfinished_ranges(
                &st.ranges,
                st.pending_ranges.iter().copied(),
                &st.dirty_ranges,
            );
            let safe_prefix = if unfinished.is_empty() && matches!(err, DownloadError::Io(_)) {
                // 兜底防御：若发生磁盘 I/O 错误但未收集到脏区间，保守回退至本次任务起点，绝不虚报 100% 完成
                start_offset.min(file_size)
            } else {
                unfinished.first().map_or(file_size, |&(s, _)| s)
            };
            checkpoint.downloaded_offset = safe_prefix;
            if unfinished.len() > 1
                || unfinished
                    .first()
                    .is_some_and(|&(_, end)| end < file_size)
            {
                checkpoint.unfinished_ranges = unfinished;
            } else {
                checkpoint.unfinished_ranges.clear();
            }
            Err(TaskInitedError {
                source: err,
                checkpoint,
                output_path: Some(output_path),
                working_path: need_rename_part.then_some(working_path),
            }
            .into())
        }
    }
}

/// 分支 6a：多段离散空洞恢复路径（首流已握手 `[s0, e0)`，并发拉取其余未完成空洞并支持动态窃取）。
async fn run_holes_resume<C, D, T, E, P>(
    rt: &SharedRuntime<'_, C, D, T, E, P>,
    task_state: &UnsafeCell<SharedTaskRanges>,
    task_slot: &TaskSlotGuard<'_>,
    strategy: &DefaultHeaderStrategy,
    task_id: TaskId,
    body0: ExchangeBody<T::H1Stream>,
) -> Result<ConnectionMode, DownloadError>
where
    C: CookieJar,
    D: DNS,
    T: TransportProvider,
    E: ErrorHook<DownloadError>,
    P: ProgressHook,
{
    let holes = &strategy.packed.unfinished_ranges;
    let (s0, e0) = holes[0];

    let (range_idx_0, direct_jobs) = {
        // SAFETY: 单线程同步注册全部未完成区间，并严格按 `max_connections` 上限分配初始并发工作协程，
        // 超出并发上限的空洞子分段存入 `pending_ranges`，由完成当前分段的工作协程接力认领。
        let st = unsafe { &mut *task_state.get() };
        let idx0 = st
            .ranges
            .insert_range(s0, e0)
            .expect("空洞首区间必然非空");
        let max_extra_workers = rt.config.max_connections.saturating_sub(1);
        let mut direct = Vec::with_capacity(max_extra_workers);
        let other_holes = &holes[1..];
        if !other_holes.is_empty() {
            let per_hole_max = if max_extra_workers == 0 {
                1
            } else {
                (max_extra_workers / other_holes.len()).max(1)
            };
            for &(hs, he) in other_holes {
                let sub_segs =
                    plan_aligned_segments(hs, he, per_hole_max, rt.config.min_segment_size);
                for (ss, se) in sub_segs {
                    if ss >= se {
                        continue;
                    }
                    if direct.len() < max_extra_workers {
                        if let Some(idx) = st.ranges.insert_range(ss, se) {
                            direct.push(idx);
                        }
                    } else {
                        st.pending_ranges.push_back((ss, se));
                    }
                }
            }
        }
        let total_workers = 1 + direct.len();
        if total_workers > 1 || rt.config.max_connections > 1 || !st.pending_ranges.is_empty() {
            st.multi_enabled = true;
            st.mode = if total_workers > 1 {
                ConnectionMode::MutiConnect(total_workers)
            } else {
                ConnectionMode::SingleConnect
            };
        }
        (idx0, direct)
    };

    {
        // SAFETY: 单线程同步刷新 `Slab<Task>` 状态。
        let st = unsafe { &*task_state.get() };
        task_slot.sync_muti_connect(st);
    }

    let workers = FuturesUnordered::new();

    push_worker(&workers, || {
        run_segment_worker(
            *rt,
            task_state,
            strategy,
            task_id,
            WorkerInit::ExistingWithRetry {
                range_index: range_idx_0,
                initial_start: s0,
                requested_len: e0 - s0,
                body: body0,
            },
        )
    });

    for idx in direct_jobs {
        push_worker(&workers, || {
            run_segment_worker(
                *rt,
                task_state,
                strategy,
                task_id,
                WorkerInit::DialRange { range_index: idx },
            )
        });
    }

    let extra_stealers = rt.config.max_connections.saturating_sub(workers.len());
    if extra_stealers > 0 && !strategy.explicitly_rejects_range() {
        for _ in 0..extra_stealers {
            push_worker(&workers, || {
                run_segment_worker(*rt, task_state, strategy, task_id, WorkerInit::StealOnly)
            });
        }
    }

    await_all_workers(workers, task_state).await
}

/// 分支 6b：常规全新下载 / 单偏移连续续传路径（按配置单流直下或两阶段并发嗅探切入多流）。
#[allow(clippy::too_many_arguments)]
async fn run_standard_or_sniffed<C, D, T, E, P>(
    rt: &SharedRuntime<'_, C, D, T, E, P>,
    task_state: &UnsafeCell<SharedTaskRanges>,
    task_slot: &TaskSlotGuard<'_>,
    strategy: &DefaultHeaderStrategy,
    task_id: TaskId,
    start_offset: u64,
    file_size: u64,
    body0: ExchangeBody<T::H1Stream>,
) -> Result<ConnectionMode, DownloadError>
where
    C: CookieJar,
    D: DNS,
    T: TransportProvider,
    E: ErrorHook<DownloadError>,
    P: ProgressHook,
{
    let planned = plan_aligned_segments(
        start_offset,
        file_size,
        rt.config.max_connections,
        rt.config.min_segment_size,
    );
    let can_sniff = rt.config.max_connections > 1
        && !strategy.explicitly_rejects_range()
        && planned.len() >= 2;

    let range_idx_0 = {
        // SAFETY: 单线程同步插入首流覆盖的全区间 `[start_offset, file_size)`。
        let st = unsafe { &mut *task_state.get() };
        st.ranges
            .insert_range(start_offset, file_size)
            .expect("start_offset < file_size 已在上方检查")
    };

    let requested_len_0 = file_size - start_offset;

    if !can_sniff {
        task_slot.mark_single_connect(start_offset);
        let mut workers = FuturesUnordered::new();
        push_worker(&workers, || {
            run_segment_worker(
                *rt,
                task_state,
                strategy,
                task_id,
                WorkerInit::ExistingDirect {
                    range_index: range_idx_0,
                    start_pos: start_offset,
                    requested_len: requested_len_0,
                    body: body0,
                },
            )
        });
        return workers
            .next()
            .await
            .expect("单流 workers 包含首流")
            .map(|()| ConnectionMode::SingleConnect);
    }

    // 两阶段并发嗅探：流 1 立即在结构化并发集合中开跑，同时流 2 发起 Range 探测
    let mut workers = FuturesUnordered::new();
    push_worker(&workers, || {
        run_segment_worker(
            *rt,
            task_state,
            strategy,
            task_id,
            WorkerInit::ExistingDirect {
                range_index: range_idx_0,
                start_pos: start_offset,
                requested_len: requested_len_0,
                body: body0,
            },
        )
    });

    let (probe_start, probe_end) = planned[1];
    let sniffer_fut = pin!(dial_range_stream(rt, strategy, probe_start, probe_end));

    match select(workers.next(), sniffer_fut).await {
        Either::Left((first_res, _dropped_sniffer)) => {
            task_slot.mark_single_connect(file_size);
            first_res
                .expect("workers 包含首流")
                .map(|()| ConnectionMode::SingleConnect)
        }
        Either::Right((sniff_res, pending_next)) => {
            drop(pending_next);
            match sniff_res {
                Err(sniff_err) => {
                    task_slot.mark_single_connect(start_offset);
                    rt.error_hook.borrow_mut().record_inner_error(sniff_err);
                    workers
                        .next()
                        .await
                        .expect("首流仍在 workers 中")
                        .map(|()| ConnectionMode::SingleConnect)
                }
                Ok(body2) => {
                    let p1_opt = {
                        // SAFETY: 单线程同步读取流 1 进度。
                        let st = unsafe { &*task_state.get() };
                        st.ranges.current_pos(range_idx_0)
                    };

                    if let Some(p1) = p1_opt {
                        if p1 <= probe_start {
                            let (range_idx_1, extra_jobs) = {
                                // SAFETY: 单线程同步更新区间集合。
                                let st = unsafe { &mut *task_state.get() };
                                st.ranges.shrink_end(range_idx_0, probe_start);
                                let idx1 = st
                                    .ranges
                                    .insert_range(probe_start, probe_end)
                                    .expect("probe_start < probe_end");
                                let mut extras = Vec::new();
                                for &(s, e) in &planned[2..] {
                                    if let Some(idx) = st.ranges.insert_range(s, e) {
                                        extras.push((idx, s, e));
                                    }
                                }
                                let used = 2 + extras.len();
                                st.multi_enabled = true;
                                st.mode = ConnectionMode::MutiConnect(used);
                                task_slot.sync_muti_connect(st);
                                (idx1, extras)
                            };

                            push_worker(&workers, || {
                                run_segment_worker(
                                    *rt,
                                    task_state,
                                    strategy,
                                    task_id,
                                    WorkerInit::ExistingWithRetry {
                                        range_index: range_idx_1,
                                        initial_start: probe_start,
                                        requested_len: probe_end - probe_start,
                                        body: body2,
                                    },
                                )
                            });

                            for (idx, _seg_start, _seg_end) in extra_jobs {
                                push_worker(&workers, || {
                                    run_segment_worker(
                                        *rt,
                                        task_state,
                                        strategy,
                                        task_id,
                                        WorkerInit::DialRange { range_index: idx },
                                    )
                                });
                            }
                        } else {
                            recycle_exchange_body_on_discard(body2, &rt.client.mem_pool);

                            let cutoff = p1.div_ceil(ALIGN) * ALIGN;
                            let rem_segs = if cutoff < file_size {
                                plan_aligned_segments(
                                    cutoff,
                                    file_size,
                                    rt.config.max_connections.saturating_sub(1).max(1),
                                    rt.config.min_segment_size,
                                )
                            } else {
                                Vec::new()
                            };

                            if !rem_segs.is_empty() {
                                let jobs = {
                                    // SAFETY: 单线程同步收缩流 1 并注册剩余 4KB 对齐区间。
                                    let st = unsafe { &mut *task_state.get() };
                                    st.ranges.shrink_end(range_idx_0, cutoff);
                                    let mut jobs = Vec::new();
                                    for (s, e) in rem_segs {
                                        if let Some(idx) = st.ranges.insert_range(s, e) {
                                            jobs.push((idx, s));
                                        }
                                    }
                                    st.multi_enabled = true;
                                    st.mode = ConnectionMode::MutiConnect(1 + jobs.len());
                                    task_slot.sync_muti_connect(st);
                                    jobs
                                };

                                for (idx, _seg_start) in jobs {
                                    push_worker(&workers, || {
                                        run_segment_worker(
                                            *rt,
                                            task_state,
                                            strategy,
                                            task_id,
                                            WorkerInit::DialRange { range_index: idx },
                                        )
                                    });
                                }
                            }
                        }
                    } else {
                        recycle_exchange_body_on_discard(body2, &rt.client.mem_pool);
                    }

                    await_all_workers(workers, task_state).await
                }
            }
        }
    }
}

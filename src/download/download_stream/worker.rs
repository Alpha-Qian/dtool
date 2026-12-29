//! 多流分段工作协程、动态二分工作窃取、Range 重拨与指数退避重试策略。

use std::cell::UnsafeCell;
use std::future::Future;
use std::time::Duration;

use futures::stream::{FuturesUnordered, StreamExt};

use crate::download::error::{DownloadError, TransportError};
use crate::download::interface::{ErrorHook, ProgressHook};
use crate::download::manager::RangeKey;
use crate::download::result::ConnectionMode;
use crate::transport::client_session::ExchangeBody;
use crate::transport::cookie_interface::CookieJar;
use crate::transport::h2::H2Error;
use crate::transport::h3::H3Error;
use crate::transport::header_praser::{DefaultHeaderStrategy, HeaderError, HeaderStrategy};
use crate::transport::http_methods::H1Error;
use crate::transport::interface::{DNS, TransportProvider};
use crate::transport::tls::TlsError;
use crate::utils::type_alias::TaskId;

use super::context::{SharedRuntime, SharedTaskRanges, request_with_redirects};
use super::range_reader::stream_range_on_existing;

/// 重试指数退避最大等待时长
const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(5);

/// 同构分段工作协程的启动模式，用于将各类分段流统一放入零 `Rc` 栈借用 [`FuturesUnordered`]。
pub(super) enum WorkerInit<H1St> {
    /// 首流直接消费已握手的响应体（首段不重连，完成后若已开启多流则参与窃取）
    ExistingDirect {
        range_index: RangeKey,
        start_pos: u64,
        requested_len: u64,
        body: ExchangeBody<H1St>,
    },
    /// 在已握手的分段流上运行（支持断流退避重试，完成后参与窃取）
    ExistingWithRetry {
        range_index: RangeKey,
        initial_start: u64,
        requested_len: u64,
        body: ExchangeBody<H1St>,
    },
    /// 新建/多路复用 Range 请求拉取指定区间（支持断流退避重试，完成后参与窃取）
    DialRange { range_index: RangeKey },
    /// 无初始区间，直接进入动态二分窃取循环
    StealOnly,
}

/// 将分段工作协程压入 `FuturesUnordered`（禁止内联，避免父协程帧为多次 push 预留多份临时栈空间）。
#[inline(never)]
pub(super) fn push_worker<F>(workers: &FuturesUnordered<F>, make: impl FnOnce() -> F)
where
    F: Future<Output = Result<(), DownloadError>>,
{
    workers.push(make());
}

/// 统一同构的分段下载工作协程入口（纯栈生命周期借用，无需 `spawn` 与 `Rc`）。
pub(super) async fn run_segment_worker<'a, C, D, T, E, P>(
    rt: SharedRuntime<'a, C, D, T, E, P>,
    task_state: &'a UnsafeCell<SharedTaskRanges>,
    strategy: &'a DefaultHeaderStrategy,
    task_id: TaskId,
    init: WorkerInit<T::H1Stream>,
) -> Result<(), DownloadError>
where
    C: CookieJar,
    D: DNS,
    T: TransportProvider,
    E: ErrorHook<DownloadError>,
    P: ProgressHook,
{
    enum RetryPolicy {
        None,
        ResetFromZero,
        InAttempt { attempt: usize, dial_end: u64 },
    }

    enum WorkerStep<H1St> {
        StreamExisting {
            range_index: RangeKey,
            start: u64,
            requested_len: u64,
            body: ExchangeBody<H1St>,
            retry_policy: RetryPolicy,
        },
        DialWithRetries {
            range_index: RangeKey,
            attempt: usize,
        },
        Steal,
    }

    let max_attempts = rt.config.max_retries.saturating_add(1);
    let mut step = match init {
        WorkerInit::ExistingDirect {
            range_index,
            start_pos,
            requested_len,
            body,
        } => WorkerStep::StreamExisting {
            range_index,
            start: start_pos,
            requested_len,
            body,
            retry_policy: RetryPolicy::None,
        },
        WorkerInit::ExistingWithRetry {
            range_index,
            initial_start,
            requested_len,
            body,
        } => WorkerStep::StreamExisting {
            range_index,
            start: initial_start,
            requested_len,
            body,
            retry_policy: RetryPolicy::ResetFromZero,
        },
        WorkerInit::DialRange { range_index } => WorkerStep::DialWithRetries {
            range_index,
            attempt: 0,
        },
        WorkerInit::StealOnly => WorkerStep::Steal,
    };

    loop {
        match step {
            WorkerStep::StreamExisting {
                range_index,
                start,
                requested_len,
                body,
                retry_policy,
            } => {
                match stream_range_on_existing(
                    &rt,
                    task_state,
                    range_index,
                    start,
                    requested_len,
                    body,
                    task_id,
                )
                .await
                {
                    Ok(()) => {
                        step = WorkerStep::Steal;
                    }
                    Err(err) => match retry_policy {
                        RetryPolicy::None => {
                            // 若首流已成功切入多流分段（证明服务端支持 Range）且遇可重试瞬断错误，
                            // 允许流 1 按多流策略重连续下剩余区间，避免单次瞬断打断整个多流任务
                            let can_retry_as_multi = !is_fatal_non_retryable(&err) && {
                                // SAFETY: 单线程同步查询任务多流状态与剩余字节。
                                let st = unsafe { &*task_state.get() };
                                st.multi_enabled
                                    && !st.aborted
                                    && st.ranges.remaining(range_index) > 0
                            };
                            if can_retry_as_multi {
                                rt.error_hook.borrow_mut().record_inner_error(err);
                                step = WorkerStep::DialWithRetries {
                                    range_index,
                                    attempt: 0,
                                };
                            } else {
                                return Err(err);
                            }
                        }
                        RetryPolicy::ResetFromZero => {
                            if is_fatal_non_retryable(&err) {
                                // SAFETY: 遇到致命不可重试错误立即置位中止标志。
                                unsafe { (&mut *task_state.get()).aborted = true };
                                return Err(err);
                            }
                            rt.error_hook.borrow_mut().record_inner_error(err);
                            let has_more = {
                                // SAFETY: 单线程同步查询该段是否仍有剩余字节。
                                let st = unsafe { &*task_state.get() };
                                st.ranges.remaining(range_index) > 0
                            };
                            if has_more {
                                step = WorkerStep::DialWithRetries {
                                    range_index,
                                    attempt: 0,
                                };
                            } else {
                                step = WorkerStep::Steal;
                            }
                        }
                        RetryPolicy::InAttempt { attempt, dial_end } => {
                            if is_fatal_non_retryable(&err) {
                                // SAFETY: 致命错误立即置位中止标志。
                                unsafe { (&mut *task_state.get()).aborted = true };
                                return Err(err);
                            }
                            let last_err_msg = err.to_string();
                            rt.error_hook.borrow_mut().record_inner_error(err);
                            let still_remaining = {
                                // SAFETY: 单线程同步检查剩余字节。
                                let st = unsafe { &*task_state.get() };
                                st.ranges.remaining(range_index)
                            };
                            if still_remaining == 0 {
                                step = WorkerStep::Steal;
                                continue;
                            }
                            if attempt + 1 >= max_attempts {
                                let final_end = {
                                    // SAFETY: 单线程同步读取结束偏移。
                                    let st = unsafe { &*task_state.get() };
                                    st.ranges.get(range_index).map_or(dial_end, |r| r.end)
                                };
                                // SAFETY: 重试耗尽立即置位中止标志。
                                unsafe { (&mut *task_state.get()).aborted = true };
                                return Err(DownloadError::RetriesExhausted {
                                    start,
                                    end: final_end,
                                    last_error: last_err_msg,
                                });
                            }
                            step = WorkerStep::DialWithRetries {
                                range_index,
                                attempt: attempt + 1,
                            };
                        }
                    },
                }
            }
            WorkerStep::DialWithRetries {
                range_index,
                attempt,
            } => {
                if attempt >= max_attempts {
                    step = WorkerStep::Steal;
                    continue;
                }
                if attempt > 0 {
                    let backoff = compute_retry_backoff(
                        rt.config.retry_initial_backoff,
                        attempt - 1,
                        range_index.index(),
                    );
                    if !backoff.is_zero() {
                        compio::time::sleep(backoff).await;
                    }
                }

                let (start, end, aborted) = {
                    // SAFETY: 单线程同步读取区间最新起止。
                    let st = unsafe { &*task_state.get() };
                    if st.aborted {
                        return Ok(());
                    }
                    let Some(r) = st.ranges.get(range_index) else {
                        step = WorkerStep::Steal;
                        continue;
                    };
                    (r.process(), r.end, st.aborted)
                };
                if aborted || start >= end {
                    step = WorkerStep::Steal;
                    continue;
                }

                let body = match dial_range_stream(&rt, strategy, start, end).await {
                    Ok(v) => v,
                    Err(e) => {
                        if is_fatal_non_retryable(&e) {
                            // SAFETY: 遇到致命不可重试错误立即置位中止标志。
                            unsafe { (&mut *task_state.get()).aborted = true };
                            return Err(e);
                        }
                        let last_err_msg = e.to_string();
                        rt.error_hook.borrow_mut().record_inner_error(e);
                        if attempt + 1 >= max_attempts {
                            // SAFETY: 重试耗尽立即置位中止标志。
                            unsafe { (&mut *task_state.get()).aborted = true };
                            return Err(DownloadError::RetriesExhausted {
                                start,
                                end,
                                last_error: last_err_msg,
                            });
                        }
                        step = WorkerStep::DialWithRetries {
                            range_index,
                            attempt: attempt + 1,
                        };
                        continue;
                    }
                };

                step = WorkerStep::StreamExisting {
                    range_index,
                    start,
                    requested_len: end - start,
                    body,
                    retry_policy: RetryPolicy::InAttempt {
                        attempt,
                        dial_end: end,
                    },
                };
            }
            WorkerStep::Steal => {
                let next_key = {
                    // SAFETY: 单线程同步优先认领待处理空洞队列，其次尝试二分窃取最大剩余分段。
                    let st = unsafe { &mut *task_state.get() };
                    if st.aborted || !st.multi_enabled {
                        return Ok(());
                    }
                    let mut picked: Option<RangeKey> = None;
                    // 1. 优先整块认领空闲待领队列中的未分配区间，认领后才注册进活跃 `DownloadTasks`
                    while let Some((s, e)) = st.pending_ranges.pop_front() {
                        if let Some(k) = st.ranges.insert_range(s, e) {
                            picked = Some(k);
                            break;
                        }
                    }
                    // 2. 空闲队列耗尽后，再从活跃 `DownloadTasks` 中二分窃取剩余量最大区间的后半段
                    if picked.is_none()
                        && let Some((split_key, _, _)) = st
                            .ranges
                            .try_split_largest_aligned(rt.config.min_segment_size)
                    {
                        picked = Some(split_key);
                    }
                    if picked.is_some() {
                        match st.mode {
                            ConnectionMode::SingleConnect => {
                                st.mode = ConnectionMode::MutiConnect(2);
                            }
                            ConnectionMode::MutiConnect(ref mut count) => {
                                *count += 1;
                            }
                        }
                    }
                    picked
                };

                let Some(new_idx) = next_key else {
                    return Ok(());
                };

                // `dial_range_stream` 内部自动优先复用 H2 多路复用会话、H3 多路复用会话或 H1 Keep-Alive 空闲流
                step = WorkerStep::DialWithRetries {
                    range_index: new_idx,
                    attempt: 0,
                };
            }
        }
    }
}

/// 并发等待所有分段工作协程完成；任一协程率先报错时立即置位 `aborted` 通知其余协程提前收尾。
pub(super) async fn await_all_workers<F>(
    mut workers: FuturesUnordered<F>,
    task_state: &UnsafeCell<SharedTaskRanges>,
) -> Result<ConnectionMode, DownloadError>
where
    F: Future<Output = Result<(), DownloadError>>,
{
    let mut first_err: Option<DownloadError> = None;
    while let Some(res) = workers.next().await {
        if let Err(e) = res {
            // SAFETY: 单线程同步置位中止标志，促使其他慢协程立即退出循环。
            unsafe { (&mut *task_state.get()).aborted = true };
            if first_err.is_none() {
                first_err = Some(e);
            }
        }
    }

    if let Some(err) = first_err {
        Err(err)
    } else {
        // SAFETY: 所有工作协程均已结束，单线程同步读取最终连接模式。
        let mode = unsafe { (&*task_state.get()).mode };
        Ok(mode)
    }
}

/// 发起一次分段 `Range` 请求并校验 `206 Partial Content`、`Content-Range` 及 `ETag`/`Last-Modified`。
///
/// 底层自动走同源 H2/H3 0-RTT 多路复用或 H1 Keep-Alive 复用，容量满或断连时自动扩容新连接。
pub(super) async fn dial_range_stream<C, D, T, E, P>(
    rt: &SharedRuntime<'_, C, D, T, E, P>,
    strategy: &DefaultHeaderStrategy,
    start: u64,
    end: u64,
) -> Result<ExchangeBody<T::H1Stream>, DownloadError>
where
    C: CookieJar,
    D: DNS,
    T: TransportProvider,
    E: ErrorHook<DownloadError>,
{
    let (url, headers) = strategy.build_part_header(start, end);
    let (body, ()) = request_with_redirects(
        rt,
        url,
        &headers,
        true,
        |_final_url, _persistent_url, _version, status, hdrs| {
            strategy
                .check_part_header(start, end, status, hdrs)
                .map_err(DownloadError::from)
        },
    )
    .await?;
    Ok(body)
}

/// 计算单段重试的指数退避时长（带确定性微抖动，上限 [`MAX_RETRY_BACKOFF`]）。
fn compute_retry_backoff(base: Duration, attempt: usize, range_index: usize) -> Duration {
    if base.is_zero() {
        return Duration::ZERO;
    }
    let factor = 1u32 << attempt.min(5);
    let exp = base.saturating_mul(factor);
    let jitter_ms = ((range_index.wrapping_mul(37) ^ attempt.wrapping_mul(17)) % 50) as u64;
    exp.saturating_add(Duration::from_millis(jitter_ms))
        .min(MAX_RETRY_BACKOFF)
}

/// 判断错误是否属于确定性不可恢复错误（不应对其做无意义的盲目重试）。
fn is_fatal_non_retryable(err: &DownloadError) -> bool {
    match err {
        DownloadError::ValidatorMismatch
        | DownloadError::Io(_)
        | DownloadError::InvalidUrl(_, _)
        | DownloadError::RetriesExhausted { .. }
        | DownloadError::TaskCancelled => true,
        DownloadError::Transport(TransportError::Header(header_err)) => match header_err {
            HeaderError::ValidatorMismatch
            | HeaderError::ContentRangeMismatch { .. }
            | HeaderError::InvalidValue(_)
            | HeaderError::NoExist(_)
            | HeaderError::Duplicate(_) => true,
            HeaderError::RangeRejected(code) | HeaderError::UnexpectedStatus(code) => {
                (400..500).contains(code) && !matches!(code, 408 | 429)
            }
        },
        DownloadError::Transport(TransportError::HeaderDsl(_)) => true,
        DownloadError::Transport(TransportError::H1(
            H1Error::MaxRedirect(_)
            | H1Error::HeadTooLarge
            | H1Error::InvalidUrl
            | H1Error::HeaderDsl(_),
        )) => true,
        DownloadError::Transport(TransportError::Tls(
            TlsError::AlpnMismatch { .. } | TlsError::CertLoad(_) | TlsError::InvalidHost,
        )) => true,
        DownloadError::Transport(TransportError::H2(
            H2Error::InvalidUrl | H2Error::InvalidHeader(_) | H2Error::HeaderDsl(_),
        )) => true,
        DownloadError::Transport(TransportError::H3(
            H3Error::UnsupportedScheme(_)
            | H3Error::InvalidUrl
            | H3Error::InvalidHeader(_)
            | H3Error::HeaderDsl(_)
            | H3Error::Tls(_),
        )) => true,
        _ => false,
    }
}

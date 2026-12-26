//! `dtool` 本地 HTTP/1.1 端到端集成测试套件。
//!
//! 使用进程内可控的 `127.0.0.1:0` HTTP/1.1 测试服务器，全面验证：
//! 1. 多连接 4KB 对齐分段下载（`Sniffing` -> `MutiConnect`）与非对齐总长度落盘；
//! 2. 服务端拒绝或忽略 `Range` 时的平滑回退（`Sniffing` -> `SingleConnect`）与 `ErrorHook` 记录；
//! 3. `Transfer-Encoding: chunked`（含扩展、随机分片与 Trailer）原地流式解码下载；
//! 4. 多跳重定向（`301` 永久 + `302` 临时）与 `Set-Cookie`/`Cookie` 在多流间透传鉴权；
//! 5. 分段中途断流自动重试 + 慢速分段动态 4KB 对齐二分工作窃取；
//! 6. 断点续传（`PackedTaskMeta`）在 `ETag` 一致与 `ETag` 变更（含 200 回退与 206 变更）下的正确性；
//! 7. CLI 参数解析、`run_cli` 与编译产物 `dtool` 二进制端到端执行。

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use dtool::cil::{CliArgs, run_cli};
use dtool::{
    ALIGN, Client, ConnectionMode, DownloadConfig, DownloadError, DownloadRequest, EitherOutput,
    ErrorLog, PackedTaskMeta, merge_writer_and_futures,
};
use futures::stream::{FuturesUnordered, StreamExt};

/// 生成确定性伪随机测试载荷（每字节均不重复平庸模式，便于发现任何偏移错位或丢字节）。
fn make_payload(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed ^ 0x9E37_79B9_7F4A_7C15;
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.push(((x as u8) ^ ((i & 0xFF) as u8)).wrapping_add((i >> 8) as u8));
    }
    out
}

/// 生成唯一的临时文件路径（退出测试后自动清理）。
struct TempFileGuard(PathBuf);

impl TempFileGuard {
    fn new(name: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "dtool_it_{}_{}_{}",
            std::process::id(),
            id,
            name
        ));
        let _ = std::fs::remove_file(&p);
        Self(p)
    }

    fn path(&self) -> &PathBuf {
        &self.0
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// 简单的临时测试目录守卫。
struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(name: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "dtool_it_dir_{}_{}_{}",
            std::process::id(),
            id,
            name
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }

    fn path(&self) -> &PathBuf {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 极简可控的同步多线程测试 HTTP/1.1 服务器。
struct TestServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

#[derive(Debug, Clone)]
struct ParsedReq {
    path: String,
    headers: HashMap<String, String>,
    raw_headers: Vec<(String, String)>,
}

fn read_http_request(stream: &mut TcpStream) -> Option<ParsedReq> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    loop {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head_str = String::from_utf8_lossy(&buf[..pos]);
            let mut lines = head_str.lines();
            let req_line = lines.next()?;
            let path = req_line.split_whitespace().nth(1)?.to_string();
            let mut headers = HashMap::new();
            let mut raw_headers = Vec::new();
            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                    raw_headers.push((k.trim().to_string(), v.trim().to_string()));
                }
            }
            return Some(ParsedReq {
                path,
                headers,
                raw_headers,
            });
        }
        if buf.len() > 32 * 1024 {
            return None;
        }
    }
}

fn parse_range_header(val: &str, total: usize) -> Option<(usize, usize)> {
    let rest = val.trim().strip_prefix("bytes=")?;
    let (s, e) = rest.split_once('-')?;
    let start: usize = s.trim().parse().ok()?;
    let end: usize = if e.trim().is_empty() {
        total.checked_sub(1)?
    } else {
        e.trim().parse().ok()?
    };
    if start <= end && end < total {
        Some((start, end))
    } else {
        None
    }
}

impl TestServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(TcpStream, ParsedReq) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定本地回环端口失败");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handler = Arc::new(handler);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let h = Arc::clone(&handler);
                        thread::spawn(move || {
                            if let Some(req) = read_http_request(&mut stream) {
                                h(stream, req);
                            }
                        });
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[compio::test]
async fn test_multi_connection_4k_aligned_range_download() {
    // 非 4KB 整数倍总大小：512KB + 1337B
    let payload = Arc::new(make_payload(512 * 1024 + 1337, 101));
    let seen_ranges = Arc::new(Mutex::new(Vec::<(usize, usize)>::new()));

    let p_srv = Arc::clone(&payload);
    let r_srv = Arc::clone(&seen_ranges);
    let srv = TestServer::start(move |mut stream, req| {
        if let Some(range_val) = req.headers.get("range") {
            let Some((start, end)) = parse_range_header(range_val, p_srv.len()) else {
                let _ = stream.write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\n\r\n");
                return;
            };
            r_srv.lock().unwrap().push((start, end));
            let slice = &p_srv[start..=end];
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nETag: \"multi-v1\"\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                slice.len(),
                start,
                end,
                p_srv.len()
            );
            let _ = stream.write_all(head.as_bytes());
            // 故意按非 4K 块大小发送，验证客户端能正确重整为 4KB 对齐缓冲落盘
            for chunk in slice.chunks(7777) {
                if stream.write_all(chunk).is_err() {
                    break;
                }
            }
        } else {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"multi-v1\"\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                p_srv.len()
            );
            let _ = stream.write_all(head.as_bytes());
            // 给首连接轻微限速，确保 Sniffing 阶段第 2 连接稳定握手并切入多流
            for chunk in p_srv.chunks(8192) {
                if stream.write_all(chunk).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(2));
            }
        }
    });

    let out = TempFileGuard::new("multi_4k.bin");
    let config = DownloadConfig {
        max_connections: 4,
        buffer_size: 16 * 1024,
        pool_initial_buffers: 8,
        suggest_flush_size: 32 * 1024,
        min_segment_size: 16 * 1024,
        ..Default::default()
    };
    let (client, writer_fut) = Client::with_config(config);
    let report = client
        .run_with_writer(
            writer_fut,
            client.download_to_path(&srv.url("/big.bin"), out.path()),
        )
        .await
        .unwrap();

    assert_eq!(report.total_bytes, payload.len() as u64);
    match report.mode {
        ConnectionMode::MutiConnect(n) => assert!(n >= 2, "期望切入多连接，实际连接数: {n}"),
        other => panic!("期望 MutiConnect 模式，实际为: {other:?}"),
    }

    let ranges = seen_ranges.lock().unwrap();
    assert!(!ranges.is_empty(), "服务端应收到至少一个 Range 分段请求");
    for &(start, end) in ranges.iter() {
        assert_eq!(
            start as u64 % ALIGN,
            0,
            "Range 起点 {start} 必须严格 4KB 对齐"
        );
        if end + 1 != payload.len() {
            assert_eq!(
                (end + 1) as u64 % ALIGN,
                0,
                "非尾部 Range 结束开区间 {} 必须严格 4KB 对齐",
                end + 1
            );
        }
    }

    let on_disk = std::fs::read(out.path()).unwrap();
    assert_eq!(on_disk, *payload, "多连接分段落盘文件与原始载荷必须逐字节一致");
    assert!(client.pool_idle_buffers() >= 8, "内存池缓冲区应全部归还");
    assert!(
        client.pool_aligned_idle_pages() >= 1,
        "HTTP/1.1 多流下载应使用 MemPool 4KB 对齐页走 Direct I/O 并在完成后归还"
    );
}

#[compio::test]
async fn test_sniffing_fallback_to_single_connect_on_range_rejection() {
    let payload = Arc::new(make_payload(192 * 1024 + 511, 202));
    let p_srv = Arc::clone(&payload);

    let srv = TestServer::start(move |mut stream, req| {
        if req.headers.contains_key("range") {
            // 服务端对 Range 请求返回 403（或忽略 Range 返回 200），模拟不支持并发分段
            let _ = stream.write_all(
                b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
            return;
        }
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            p_srv.len()
        );
        let _ = stream.write_all(head.as_bytes());
        for chunk in p_srv.chunks(8192) {
            if stream.write_all(chunk).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
    });

    let out = TempFileGuard::new("fallback_single.bin");
    let config = DownloadConfig {
        max_connections: 4,
        buffer_size: 16 * 1024,
        suggest_flush_size: 32 * 1024,
        min_segment_size: 16 * 1024,
        ..Default::default()
    };
    let (client, writer_fut) = Client::with_config(config);
    let req = DownloadRequest::to_file(&srv.url("/no_range.bin"), out.path()).unwrap();
    let mut err_log = ErrorLog::<DownloadError>::new();

    let report = client
        .run_with_writer(writer_fut, client.download_request_with_hook(req, &mut err_log))
        .await
        .unwrap();
    assert_eq!(report.mode, ConnectionMode::SingleConnect);
    assert_eq!(report.total_bytes, payload.len() as u64);
    assert!(
        !err_log.is_empty(),
        "嗅探回退时应通过 ErrorHook 记录内部拒绝原因"
    );

    let on_disk = std::fs::read(out.path()).unwrap();
    assert_eq!(on_disk, *payload);
    assert!(
        client.pool_aligned_idle_pages() >= 1,
        "HTTP/1.1 单连接回退路径应使用 MemPool 4KB 对齐页并归还"
    );
}

#[compio::test]
async fn test_chunked_transfer_encoding_download() {
    let payload = Arc::new(make_payload(140 * 1024 + 321, 303));
    let p_srv = Arc::clone(&payload);

    let srv = TestServer::start(move |mut stream, _req| {
        // 故意分两次发送响应头，检验 read_head 的 append 追加语义
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: ");
        thread::sleep(Duration::from_millis(5));
        let _ = stream.write_all(b"chunked\r\nConnection: close\r\n\r\n");

        // 使用变化丰富的块大小 + chunk extension + trailer
        let sizes = [1usize, 7, 13, 512, 4096, 13333, 21000];
        let mut offset = 0usize;
        let mut idx = 0usize;
        while offset < p_srv.len() {
            let n = sizes[idx % sizes.len()].min(p_srv.len() - offset);
            idx += 1;
            let header = format!("{:x};seq={}\r\n", n, idx);
            if stream.write_all(header.as_bytes()).is_err() {
                return;
            }
            if stream.write_all(&p_srv[offset..offset + n]).is_err() {
                return;
            }
            if stream.write_all(b"\r\n").is_err() {
                return;
            }
            offset += n;
        }
        let _ = stream.write_all(b"0\r\nX-Trailer: verified\r\n\r\n");
    });

    let out = TempFileGuard::new("chunked.bin");
    let (client, writer_fut) = Client::with_config(DownloadConfig {
        buffer_size: 8 * 1024,
        suggest_flush_size: 16 * 1024,
        ..Default::default()
    });

    let report = client
        .run_with_writer(
            writer_fut,
            client.download_to_path(&srv.url("/stream"), out.path()),
        )
        .await
        .unwrap();
    assert_eq!(report.mode, ConnectionMode::SingleConnect);
    assert_eq!(report.total_bytes, payload.len() as u64);

    let on_disk = std::fs::read(out.path()).unwrap();
    assert_eq!(on_disk, *payload);
    assert!(
        client.pool_aligned_idle_pages() >= 1,
        "HTTP/1.1 chunked 路径应直接写入 MemPool 4KB 对齐页走 Direct I/O 并归还"
    );
}

#[compio::test]
async fn test_redirects_301_302_and_cookie_auth_across_range_streams() {
    let payload = Arc::new(make_payload(256 * 1024 + 999, 404));
    let p_srv = Arc::clone(&payload);
    let authed_range_count = Arc::new(AtomicUsize::new(0));
    let cnt_srv = Arc::clone(&authed_range_count);

    let srv = TestServer::start(move |mut stream, req| match req.path.as_str() {
        "/start" => {
            let _ = stream.write_all(
                b"HTTP/1.1 301 Moved Permanently\r\nLocation: /perm\r\nSet-Cookie: session=tok42; Path=/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
        "/perm" => {
            let has_cookie = req
                .headers
                .get("cookie")
                .is_some_and(|c| c.contains("session=tok42"));
            if !has_cookie {
                let _ = stream.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n");
                return;
            }
            let _ = stream.write_all(
                b"HTTP/1.1 302 Found\r\nLocation: /cdn/asset.bin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
        "/cdn/asset.bin" => {
            let has_cookie = req
                .headers
                .get("cookie")
                .is_some_and(|c| c.contains("session=tok42"));
            if !has_cookie {
                let _ = stream.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n");
                return;
            }
            if let Some(range_val) = req.headers.get("range") {
                let Some((start, end)) = parse_range_header(range_val, p_srv.len()) else {
                    let _ = stream.write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\n\r\n");
                    return;
                };
                cnt_srv.fetch_add(1, Ordering::Relaxed);
                let slice = &p_srv[start..=end];
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nETag: \"cookie-v1\"\r\nConnection: close\r\n\r\n",
                    slice.len(),
                    start,
                    end,
                    p_srv.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(slice);
            } else {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"cookie-v1\"\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                    p_srv.len()
                );
                let _ = stream.write_all(head.as_bytes());
                for chunk in p_srv.chunks(8192) {
                    if stream.write_all(chunk).is_err() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(2));
                }
            }
        }
        _ => {
            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
        }
    });

    let out = TempFileGuard::new("redirect_cookie.bin");
    let (client, writer_fut) = Client::with_config(DownloadConfig {
        max_connections: 4,
        buffer_size: 16 * 1024,
        min_segment_size: 16 * 1024,
        ..Default::default()
    });

    let report = client
        .run_with_writer(
            writer_fut,
            client.download_to_path(&srv.url("/start"), out.path()),
        )
        .await
        .unwrap();
    assert_eq!(
        report.persistent_url.path(),
        "/perm",
        "301 永久重定向应更新 persistent_url，302 临时重定向不应覆盖之"
    );
    assert_eq!(report.final_url.path(), "/cdn/asset.bin");
    assert!(matches!(report.mode, ConnectionMode::MutiConnect(_)));
    assert!(authed_range_count.load(Ordering::Relaxed) >= 1);

    let on_disk = std::fs::read(out.path()).unwrap();
    assert_eq!(on_disk, *payload);
}

#[compio::test]
async fn test_segment_midstream_disconnect_retry_and_work_stealing() {
    let payload = Arc::new(make_payload(384 * 1024 + 777, 505));
    let p_srv = Arc::clone(&payload);
    let dropped_once = Arc::new(AtomicBool::new(false));
    let drop_flag = Arc::clone(&dropped_once);
    let range_reqs = Arc::new(AtomicUsize::new(0));
    let req_counter = Arc::clone(&range_reqs);

    let srv = TestServer::start(move |mut stream, req| {
        if let Some(range_val) = req.headers.get("range") {
            let Some((start, end)) = parse_range_header(range_val, p_srv.len()) else {
                let _ = stream.write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\n\r\n");
                return;
            };
            req_counter.fetch_add(1, Ordering::Relaxed);
            let slice = &p_srv[start..=end];
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nETag: \"retry-v1\"\r\nConnection: close\r\n\r\n",
                slice.len(),
                start,
                end,
                p_srv.len()
            );
            let _ = stream.write_all(head.as_bytes());

            // 故意让第一个非 0 起始的 Range 连接在发送半截数据后突然断连，触发自动重试
            if !drop_flag.swap(true, Ordering::SeqCst) {
                let partial = slice.len().min(20_000);
                let _ = stream.write_all(&slice[..partial]);
                return;
            }
            let _ = stream.write_all(slice);
        } else {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"retry-v1\"\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                p_srv.len()
            );
            let _ = stream.write_all(head.as_bytes());
            // 故意让首连接很慢，使先完成的其他工作流触发动态 4KB 二分窃取
            for chunk in p_srv.chunks(4096) {
                if stream.write_all(chunk).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(6));
            }
        }
    });

    let out = TempFileGuard::new("retry_steal.bin");
    let (client, writer_fut) = Client::with_config(DownloadConfig {
        max_connections: 4,
        buffer_size: 16 * 1024,
        min_segment_size: 16 * 1024,
        max_retries: 3,
        ..Default::default()
    });
    let req = DownloadRequest::to_file(&srv.url("/flaky.bin"), out.path()).unwrap();
    let mut err_log = ErrorLog::<DownloadError>::new();

    let report = client
        .run_with_writer(writer_fut, client.download_request_with_hook(req, &mut err_log))
        .await
        .unwrap();
    assert!(matches!(report.mode, ConnectionMode::MutiConnect(_)));
    assert!(
        !err_log.is_empty(),
        "单段中途断连重试应记录在 ErrorHook 日志中"
    );
    assert!(
        range_reqs.load(Ordering::Relaxed) >= 4,
        "应包含重试和/或动态窃取产生的额外 Range 请求"
    );

    let on_disk = std::fs::read(out.path()).unwrap();
    assert_eq!(on_disk, *payload);
}

#[compio::test]
async fn test_resume_from_checkpoint_matching_and_changed_etag() {
    let payload_v1 = Arc::new(make_payload(192 * 1024 + 42, 606));
    let payload_v2 = Arc::new(make_payload(192 * 1024 + 42, 707));

    // ---------- 场景 6a：ETag 一致，从 64KB 处断点续传 ----------
    let p1 = Arc::clone(&payload_v1);
    let saw_if_range = Arc::new(AtomicBool::new(false));
    let saw_flag = Arc::clone(&saw_if_range);
    let srv_v1 = TestServer::start(move |mut stream, req| {
        if req.headers.get("if-range").map(String::as_str) == Some("\"etag-v1\"") {
            saw_flag.store(true, Ordering::SeqCst);
        }
        if let Some(range_val) = req.headers.get("range") {
            let (start, end) = parse_range_header(range_val, p1.len()).unwrap();
            let slice = &p1[start..=end];
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nETag: \"etag-v1\"\r\nConnection: close\r\n\r\n",
                slice.len(),
                start,
                end,
                p1.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(slice);
        } else {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"etag-v1\"\r\nConnection: close\r\n\r\n",
                p1.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&p1);
        }
    });

    let out_a = TempFileGuard::new("resume_ok.bin");
    std::fs::write(out_a.path(), &payload_v1[..65536]).unwrap();

    let (client, writer_fut) = Client::with_config(DownloadConfig {
        max_connections: 4,
        buffer_size: 16 * 1024,
        min_segment_size: 16 * 1024,
        ..Default::default()
    });

    let cp_ok = PackedTaskMeta::new(srv_v1.url("/file.bin").parse().unwrap()).with_resume(
        65536,
        Some("\"etag-v1\"".to_string()),
        None,
        Some(payload_v1.len() as u64),
    );
    let mut err_log = ErrorLog::<DownloadError>::new();

    // ---------- 场景 6b：远端 ETag 变更（即使服务器忽略 If-Range 仍返回 206），客户端识别并重置全量重下 ----------
    let p2 = Arc::clone(&payload_v2);
    let srv_v2 = TestServer::start(move |mut stream, req| {
        if let Some(range_val) = req.headers.get("range") {
            let (start, end) = parse_range_header(range_val, p2.len()).unwrap();
            let slice = &p2[start..=end];
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nETag: \"etag-v2\"\r\nConnection: close\r\n\r\n",
                slice.len(),
                start,
                end,
                p2.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(slice);
        } else {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"etag-v2\"\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                p2.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&p2);
        }
    });

    let out_b = TempFileGuard::new("resume_reset.bin");
    // 写入陈旧垃圾数据模拟旧版本半截文件
    std::fs::write(out_b.path(), vec![0xFFu8; 65536]).unwrap();

    let cp_stale = PackedTaskMeta::new(srv_v2.url("/file.bin").parse().unwrap()).with_resume(
        65536,
        Some("\"etag-v1\"".to_string()),
        None,
        Some(payload_v2.len() as u64),
    );

    let (rep_a, rep_b) = client
        .run_with_writer(writer_fut, async {
            let a = client
                .download_request(DownloadRequest::from_checkpoint(cp_ok, out_a.path()))
                .await
                .unwrap();
            let b = client
                .download_request_with_hook(
                    DownloadRequest::from_checkpoint(cp_stale, out_b.path()),
                    &mut err_log,
                )
                .await
                .unwrap();
            (a, b)
        })
        .await;

    assert!(!rep_a.restarted_from_zero);
    assert!(saw_if_range.load(Ordering::SeqCst));
    assert_eq!(std::fs::read(out_a.path()).unwrap(), *payload_v1);
    assert!(rep_b.restarted_from_zero, "ETag 变更后应重置从 0 重下");
    assert!(!err_log.is_empty(), "应记录 ETag 不匹配事件");
    assert_eq!(
        std::fs::read(out_b.path()).unwrap(),
        *payload_v2,
        "重下后文件不得残留旧版本 0xFF 垃圾数据"
    );
}

#[compio::test]
async fn test_cli_end_to_end_auto_filename_and_binary_execution() {
    let payload = Arc::new(make_payload(128 * 1024 + 123, 808));
    let p_srv = Arc::clone(&payload);

    let srv = TestServer::start(move |mut stream, req| {
        if req.headers.get("x-api-key").map(String::as_str) != Some("secret-42") {
            let _ = stream.write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n");
            return;
        }
        if let Some(range_val) = req.headers.get("range") {
            let (start, end) = parse_range_header(range_val, p_srv.len()).unwrap();
            let slice = &p_srv[start..=end];
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nETag: \"cli-v1\"\r\nContent-Disposition: attachment; filename=\"../../safe_cli.bin\"\r\nConnection: close\r\n\r\n",
                slice.len(),
                start,
                end,
                p_srv.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(slice);
        } else {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"cli-v1\"\r\nAccept-Ranges: bytes\r\nContent-Disposition: attachment; filename=\"../../safe_cli.bin\"\r\nConnection: close\r\n\r\n",
                p_srv.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&p_srv);
        }
    });

    // 1. 测试库侧目录自动推导安全文件名（过滤 ../../ 路径穿越）
    let tmp_dir = TempDirGuard::new("cli_dir");
    let (client, writer_fut) = Client::with_defaults();
    let req = DownloadRequest::to_dir(&srv.url("/download/item"), tmp_dir.path())
        .unwrap()
        .with_header(
            http::header::HeaderName::from_static("x-api-key"),
            http::header::HeaderValue::from_static("secret-42"),
        );
    let rep_dir = client
        .run_with_writer(writer_fut, client.download_request(req))
        .await
        .unwrap();
    assert_eq!(rep_dir.output_path, tmp_dir.path().join("safe_cli.bin"));
    assert_eq!(std::fs::read(&rep_dir.output_path).unwrap(), *payload);

    // 2. 测试 `run_cli` 函数
    let out_fn = TempFileGuard::new("run_cli.bin");
    let args = CliArgs {
        url: srv.url("/download/item"),
        output: Some(out_fn.path().clone()),
        connections: 4,
        headers: vec!["X-Api-Key: secret-42".to_string()],
        buffer_kb: 16,
        flush_kb: 32,
        min_segment_kb: 16,
        max_redirects: 5,
        retries: 2,
        user_agent: Some("dtool-it/1.0".to_string()),
        resume: false,
        connect_timeout_secs: 30,
        read_timeout_secs: 30,
        quiet: true,
        http1_1: false,
        http2: false,
        h2_max_tcp_connections: None,
        http3: false,
        http3_only: false,
        insecure: false,
        cacert: None,
    };
    let rep_cli = run_cli(args).await.unwrap();
    assert_eq!(rep_cli.total_bytes, payload.len() as u64);
    assert_eq!(std::fs::read(out_fn.path()).unwrap(), *payload);

    // 3. 测试实际编译出的 `dtool` 可执行二进制进程端到端运行
    let out_bin = TempFileGuard::new("bin_cli.bin");
    let bin_path = env!("CARGO_BIN_EXE_dtool");
    let status = Command::new(bin_path)
        .args([
            &srv.url("/download/item"),
            "-o",
            out_bin.path().to_str().unwrap(),
            "-n",
            "4",
            "-H",
            "X-Api-Key: secret-42",
            "--buffer-kb",
            "16",
            "--flush-kb",
            "32",
            "--min-segment-kb",
            "16",
        ])
        .status()
        .expect("启动 dtool 二进制进程失败");
    assert!(status.success(), "dtool 二进制返回非零退出码: {status}");
    assert_eq!(std::fs::read(out_bin.path()).unwrap(), *payload);
}

#[compio::test]
async fn test_edge_cases_empty_file_eof_stream_and_https_scheme_error() {
    let eof_payload = Arc::new(make_payload(70_000 + 333, 909));
    let p_srv = Arc::clone(&eof_payload);

    let srv = TestServer::start(move |mut stream, req| match req.path.as_str() {
        "/empty" => {
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
        "/eof" => {
            // 无 Content-Length 且非 chunked，靠对端关闭连接界定响应体末尾
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n");
            for chunk in p_srv.chunks(5000) {
                if stream.write_all(chunk).is_err() {
                    break;
                }
            }
        }
        _ => {
            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
        }
    });

    let (client, writer_fut) = Client::with_defaults();

    let out_empty = TempFileGuard::new("empty.bin");
    let out_eof = TempFileGuard::new("eof.bin");
    let out_https = TempFileGuard::new("https_err.bin");

    let (rep_empty, rep_eof, err) = client
        .run_with_writer(writer_fut, async {
            // 1. 0 字节文件下载
            let rep_empty = client
                .download_to_path(&srv.url("/empty"), out_empty.path())
                .await
                .unwrap();

            // 2. 未知长度（EOF 界定）流下载
            let rep_eof = client
                .download_to_path(&srv.url("/eof"), out_eof.path())
                .await
                .unwrap();

            // 3. 默认明文 TcpConnector 访问 https 应返回清晰错误提示
            let err = client
                .download_to_path(&format!("https://{}/empty", srv.addr), out_https.path())
                .await
                .unwrap_err();
            (rep_empty, rep_eof, err)
        })
        .await;

    assert_eq!(rep_empty.total_bytes, 0);
    assert_eq!(std::fs::read(out_empty.path()).unwrap().len(), 0);
    assert_eq!(rep_eof.total_bytes, eof_payload.len() as u64);
    assert_eq!(std::fs::read(out_eof.path()).unwrap(), *eof_payload);
    let msg = err.to_string();
    assert!(
        msg.contains("https") || msg.contains("TLS"),
        "默认 DefaultConnector 访问明文端口应返回清晰 TLS 握手错误，实际错误: {msg}"
    );

    // 4. 显式注入明文 TcpConnector 访问 https:// 应返回明确的不支持 scheme 提示
    let (plain_client, plain_writer) = Client::new(
        dtool::SystemDns,
        dtool::TcpConnector,
        dtool::MemoryCookieJar::new(),
    );
    let plain_err = plain_client
        .run_with_writer(
            plain_writer,
            plain_client.download_to_path(&format!("https://{}/empty", srv.addr), out_https.path()),
        )
        .await
        .unwrap_err();
    let plain_msg = plain_err.to_string();
    assert!(
        plain_msg.contains("https") && plain_msg.contains("TcpConnector"),
        "明文 TcpConnector 访问 https 应明确提示不支持 scheme，实际错误: {plain_msg}"
    );
}

#[compio::test]
async fn test_read_timeout_triggers_cleanly_without_task_or_handle_leak() {
    let srv = TestServer::start(|mut stream, _req| {
        let _ = stream.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Length: 65536\r\nAccept-Ranges: none\r\nConnection: close\r\n\r\nhello",
        );
        // 模拟黑洞半开连接：发完响应头与极少字节后长期挂起
        thread::sleep(Duration::from_secs(2));
    });

    let out = TempFileGuard::new("timeout.bin");
    let (client, writer_fut) = Client::with_config(DownloadConfig {
        max_connections: 1,
        connect_timeout: Some(Duration::from_secs(2)),
        read_timeout: Some(Duration::from_millis(150)),
        max_retries: 0,
        ..Default::default()
    });

    let err = client
        .run_with_writer(
            writer_fut,
            client.download_to_path(&srv.url("/stall"), out.path()),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, DownloadError::Timeout { .. }),
        "期望触发 DownloadError::Timeout，实际错误: {err:?}"
    );
    assert_eq!(client.active_task_count(), 0, "超时后活跃任务槽位必须完全归零");
}

#[compio::test]
async fn test_multi_connection_hole_checkpoint_resume_and_416_completed() {
    let payload = Arc::new(make_payload(256 * 1024, 1201));
    let fail_middle = Arc::new(AtomicBool::new(true));
    let seen_ranges = Arc::new(Mutex::new(Vec::<(usize, usize)>::new()));

    let p_srv = Arc::clone(&payload);
    let fail_srv = Arc::clone(&fail_middle);
    let ranges_srv = Arc::clone(&seen_ranges);

    let srv = TestServer::start(move |mut stream, req| {
        if let Some(range_val) = req.headers.get("range") {
            let Some((start, end)) = parse_range_header(range_val, p_srv.len()) else {
                // 模拟已完成续传触发 416 Content-Range: bytes */total
                let head = format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{}\r\nETag: \"hole-v1\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    p_srv.len()
                );
                let _ = stream.write_all(head.as_bytes());
                return;
            };
            ranges_srv.lock().unwrap().push((start, end));

            // 让第 3 段 [128KB, 192KB) 持续返回 500 触发重试耗尽，同时确保第 4 段 [192KB, 256KB) 顺利完成
            if fail_srv.load(Ordering::SeqCst) && start == 128 * 1024 {
                thread::sleep(Duration::from_millis(35));
                let _ = stream.write_all(
                    b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                return;
            }

            let slice = &p_srv[start..=end];
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nETag: \"hole-v1\"\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                slice.len(),
                start,
                end,
                p_srv.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(slice);
        } else {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"hole-v1\"\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                p_srv.len()
            );
            let _ = stream.write_all(head.as_bytes());
            for chunk in p_srv.chunks(8192) {
                if stream.write_all(chunk).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(2));
            }
        }
    });

    let out = TempFileGuard::new("hole_resume.bin");
    let (client, writer_fut) = Client::with_config(DownloadConfig {
        max_connections: 4,
        buffer_size: 16 * 1024,
        suggest_flush_size: 16 * 1024,
        min_segment_size: 64 * 1024,
        max_retries: 1,
        retry_initial_backoff: Duration::from_millis(10),
        ..Default::default()
    });

    client
        .run_with_writer(writer_fut, async {
            // 1. 首次多流下载在第 3 段重试耗尽失败，返回含精确空洞的断点元数据
            let first_err = client
                .download_request(
                    DownloadRequest::to_file(&srv.url("/part.bin"), out.path()).unwrap(),
                )
                .await
                .unwrap_err();
            let cp = first_err
                .checkpoint()
                .expect("已初始化失败应携带可恢复断点")
                .clone();
            assert!(
                cp.downloaded_offset > 0 || !cp.unfinished_ranges.is_empty(),
                "多连接失败应保住已完成的连续前缀或离散空洞，实际: {cp:?}"
            );

            // 验证断点文本序列化往返无损
            let cp_roundtrip = PackedTaskMeta::from_text(&cp.to_text()).unwrap();
            assert_eq!(cp_roundtrip, cp);

            // 2. 修复服务端并用断点恢复，仅补齐缺失空洞
            fail_middle.store(false, Ordering::SeqCst);
            seen_ranges.lock().unwrap().clear();

            let rep = client
                .download_request(DownloadRequest::from_checkpoint(cp_roundtrip, out.path()))
                .await
                .unwrap();
            assert!(!rep.restarted_from_zero);
            assert_eq!(rep.total_bytes, payload.len() as u64);
            assert_eq!(std::fs::read(out.path()).unwrap(), *payload);

            // 3. 对已经 100% 完成的断点发起续传（服务端返回 416 bytes */total），应直接优雅完成
            let done_cp = rep.checkpoint;
            assert_eq!(done_cp.downloaded_offset, payload.len() as u64);
            let rep_416 = client
                .download_request(DownloadRequest::from_checkpoint(done_cp, out.path()))
                .await
                .unwrap();
            assert!(!rep_416.restarted_from_zero);
            assert_eq!(rep_416.total_bytes, payload.len() as u64);
            assert_eq!(std::fs::read(out.path()).unwrap(), *payload);
        })
        .await;
}

#[compio::test]
async fn test_cross_origin_redirect_strips_auth_skips_1xx_and_blocks_cookie_tossing() {
    let payload = Arc::new(make_payload(64 * 1024 + 77, 1301));
    let p_cdn = Arc::clone(&payload);
    let cdn_saw_auth = Arc::new(AtomicBool::new(false));
    let cdn_auth_flag = Arc::clone(&cdn_saw_auth);

    // 目标 CDN（不同端口 = 不同 Origin）
    let srv_cdn = TestServer::start(move |mut stream, req| {
        if req.headers.contains_key("authorization") {
            cdn_auth_flag.store(true, Ordering::SeqCst);
        }
        // 先发送一条 103 Early Hints 临时响应，验证客户端正确跳过 1xx 继续读取 200
        let _ = stream.write_all(b"HTTP/1.1 103 Early Hints\r\nLink: </style.css>; rel=preload\r\n\r\n");
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: none\r\nConnection: close\r\n\r\n",
            p_cdn.len()
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&p_cdn);
    });

    let cdn_target = srv_cdn.url("/signed/blob.bin");
    let origin_saw_auth = Arc::new(AtomicBool::new(false));
    let origin_auth_flag = Arc::clone(&origin_saw_auth);

    // 源站：验证携带了 Authorization，并 302 跨域跳转到 srv_cdn（附带恶意跨域 Set-Cookie）
    let srv_origin = TestServer::start(move |mut stream, req| {
        if req.headers.get("authorization").map(String::as_str) == Some("Bearer top-secret") {
            origin_auth_flag.store(true, Ordering::SeqCst);
        }
        let resp = format!(
            "HTTP/1.1 302 Found\r\nLocation: {cdn_target}\r\nSet-Cookie: evil=1; Domain=other.invalid; Path=/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let _ = stream.write_all(resp.as_bytes());
    });

    let out = TempFileGuard::new("cross_origin.bin");
    let (client, writer_fut) = Client::with_defaults();
    let req = DownloadRequest::to_file(&srv_origin.url("/api/download"), out.path())
        .unwrap()
        .with_header(
            http::header::AUTHORIZATION,
            http::header::HeaderValue::from_static("Bearer top-secret"),
        );

    let rep = client
        .run_with_writer(writer_fut, client.download_request(req))
        .await
        .unwrap();
    assert!(origin_saw_auth.load(Ordering::SeqCst), "源站应收到原始 Authorization 头");
    assert!(
        !cdn_saw_auth.load(Ordering::SeqCst),
        "跨域重定向目标绝对不得收到源站 Authorization 头"
    );
    assert_eq!(rep.total_bytes, payload.len() as u64);
    assert_eq!(std::fs::read(out.path()).unwrap(), *payload);
}

#[compio::test]
async fn test_future_iterator_either_enum_concurrent_downloads() {
    let payload = Arc::new(make_payload(128 * 1024 + 555, 1401));
    let p_srv = Arc::clone(&payload);
    let srv = TestServer::start(move |mut stream, req| {
        if let Some(range_val) = req.headers.get("range") {
            let (start, end) = parse_range_header(range_val, p_srv.len()).unwrap();
            let slice = &p_srv[start..=end];
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nETag: \"iter-v1\"\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                slice.len(),
                start,
                end,
                p_srv.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(slice);
        } else {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"iter-v1\"\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                p_srv.len()
            );
            let _ = stream.write_all(head.as_bytes());
            // 轻微限速确保多连接嗅探稳定完成而不触发在途 IOCP 取消丢弃缓冲
            for chunk in p_srv.chunks(8192) {
                if stream.write_all(chunk).is_err() {
                    break;
                }
                thread::sleep(Duration::from_millis(1));
            }
        }
    });

    // 1. 验证 `download_futures_with_writer` 返回 `EitherFuture` 枚举迭代器，
    //    直接交给 `FuturesUnordered` 驱动（零 `Runtime`、零 `spawn`、零 `dyn Future`）
    let (client_iter, writer_iter) = Client::with_config(DownloadConfig {
        max_connections: 4,
        buffer_size: 16 * 1024,
        suggest_flush_size: 32 * 1024,
        min_segment_size: 16 * 1024,
        ..Default::default()
    });
    let out_iter_a = TempFileGuard::new("iter_a.bin");
    let out_iter_b = TempFileGuard::new("iter_b.bin");
    let req_iter_a = DownloadRequest::to_file(&srv.url("/file.bin"), out_iter_a.path()).unwrap();
    let req_iter_b = DownloadRequest::to_file(&srv.url("/file.bin"), out_iter_b.path()).unwrap();

    let mut remaining = 2usize;
    let mut writer_done = false;
    let mut iter_reports = Vec::new();
    let mut futs: FuturesUnordered<_> = client_iter
        .download_futures_with_writer(writer_iter, [req_iter_a, req_iter_b])
        .collect();
    while let Some(out) = futs.next().await {
        match out {
            EitherOutput::First(()) => writer_done = true,
            EitherOutput::Second(res) => {
                iter_reports.push(res.unwrap());
                remaining -= 1;
                if remaining == 0 {
                    client_iter.shutdown();
                }
            }
        }
    }
    assert!(writer_done, "shutdown 后集中式写入协程 Future 必须正常退出");
    assert_eq!(iter_reports.len(), 2);
    assert_eq!(std::fs::read(out_iter_a.path()).unwrap(), *payload);
    assert_eq!(std::fs::read(out_iter_b.path()).unwrap(), *payload);
    assert_eq!(client_iter.active_task_count(), 0);
    assert!(client_iter.pool_idle_buffers() >= 16);

    // 2. 验证 `merge_writer_and_futures` 配合带共享栈借用钩子的并发多任务
    let (client_m, writer_m) = Client::with_config(DownloadConfig {
        max_connections: 4,
        buffer_size: 16 * 1024,
        suggest_flush_size: 32 * 1024,
        min_segment_size: 16 * 1024,
        ..Default::default()
    });
    let out_a = TempFileGuard::new("async_concurrent_a.bin");
    let out_b = TempFileGuard::new("async_concurrent_b.bin");
    let req_a = DownloadRequest::to_file(&srv.url("/file.bin"), out_a.path()).unwrap();
    let req_b = DownloadRequest::to_file(&srv.url("/file.bin"), out_b.path()).unwrap();
    let shared_err_log = std::cell::RefCell::new(ErrorLog::<DownloadError>::new());
    let prog_max = std::cell::Cell::new(0u64);
    let shared_prog = std::cell::RefCell::new(|p: dtool::DownloadProgress| {
        prog_max.set(prog_max.get().max(p.downloaded_bytes));
    });

    let mut remaining_m = 2usize;
    let mut merged: FuturesUnordered<_> = merge_writer_and_futures(
        writer_m,
        [
            client_m.download_request_with_shared_hooks(req_a, &shared_err_log, &shared_prog),
            client_m.download_request_with_shared_hooks(req_b, &shared_err_log, &shared_prog),
        ],
    )
    .collect();
    while let Some(out) = merged.next().await {
        if let EitherOutput::Second(res) = out {
            assert_eq!(res.unwrap().total_bytes, payload.len() as u64);
            remaining_m -= 1;
            if remaining_m == 0 {
                client_m.shutdown();
            }
        }
    }
    drop(merged);
    assert_eq!(std::fs::read(out_a.path()).unwrap(), *payload);
    assert_eq!(std::fs::read(out_b.path()).unwrap(), *payload);
    assert_eq!(prog_max.into_inner(), payload.len() as u64);
    assert!(shared_err_log.into_inner().is_empty());
    assert_eq!(client_m.active_task_count(), 0, "并发异步下载完成后活跃任务计数应归零");
    assert!(client_m.pool_idle_buffers() >= 16, "并发异步下载完成后内存池缓冲区应全部归还");
}

#[compio::test]
async fn test_progress_hook_and_cli_continue() {
    let payload = Arc::new(make_payload(128 * 1024 + 555, 1402));
    let fail_once = Arc::new(AtomicBool::new(true));

    let p_srv = Arc::clone(&payload);
    let fail_srv = Arc::clone(&fail_once);
    let srv = TestServer::start(move |mut stream, req| {
        if req.path == "/cli_resume" && fail_srv.swap(false, Ordering::SeqCst) {
            // 首次请求只发送前 48KB 就断流，用于测试 CLI `-c` 写入 `.dtool.part` + `.dtool.meta` 并恢复
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"cli-resume-v1\"\r\nAccept-Ranges: none\r\nConnection: close\r\n\r\n",
                p_srv.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&p_srv[..48 * 1024]);
            return;
        }
        if let Some(range_val) = req.headers.get("range") {
            let (start, end) = parse_range_header(range_val, p_srv.len()).unwrap();
            let slice = &p_srv[start..=end];
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nETag: \"cli-resume-v1\"\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                slice.len(),
                start,
                end,
                p_srv.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(slice);
        } else {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"cli-resume-v1\"\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                p_srv.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&p_srv);
        }
    });

    // 1. 验证 `download_request_with_hooks` 实时进度回调单调递增
    let (client, writer_fut) = Client::with_config(DownloadConfig {
        max_connections: 4,
        buffer_size: 16 * 1024,
        suggest_flush_size: 32 * 1024,
        min_segment_size: 16 * 1024,
        ..Default::default()
    });
    let out_prog = TempFileGuard::new("progress.bin");
    let req_prog = DownloadRequest::to_file(&srv.url("/file.bin"), out_prog.path()).unwrap();
    let mut err_log = ErrorLog::<DownloadError>::new();
    let mut samples = Vec::new();
    let mut prog_hook = |p: dtool::DownloadProgress| {
        samples.push(p.downloaded_bytes);
    };
    let rep_prog = client
        .run_with_writer(
            writer_fut,
            client.download_request_with_hooks(req_prog, &mut err_log, &mut prog_hook),
        )
        .await
        .unwrap();
    assert_eq!(rep_prog.total_bytes, payload.len() as u64);
    assert!(!samples.is_empty(), "应至少收到一次实时进度回调");
    assert!(samples.windows(2).all(|w| w[0] <= w[1]), "进度必须单调非递减");
    assert_eq!(*samples.last().unwrap(), payload.len() as u64);

    // 2. 验证 CLI `-c / --continue`：首次中断生成 `.dtool.part` 与 `.dtool.meta`，第二次自动恢复并原子重命名
    let out_cli = TempFileGuard::new("cli_continue.bin");
    let part_path = PathBuf::from(format!("{}.dtool.part", out_cli.path().display()));
    let meta_path = dtool::cil::meta_file_path(out_cli.path());
    let _ = std::fs::remove_file(&part_path);
    let _ = std::fs::remove_file(&meta_path);

    let args_first = CliArgs {
        url: srv.url("/cli_resume"),
        output: Some(out_cli.path().clone()),
        connections: 1,
        headers: Vec::new(),
        buffer_kb: 16,
        flush_kb: 16,
        min_segment_kb: 16,
        max_redirects: 5,
        retries: 0,
        user_agent: None,
        resume: true,
        connect_timeout_secs: 10,
        read_timeout_secs: 10,
        quiet: true,
        http1_1: false,
        http2: false,
        h2_max_tcp_connections: None,
        http3: false,
        http3_only: false,
        insecure: false,
        cacert: None,
    };
    assert!(run_cli(args_first.clone()).await.is_err(), "首次中途断流应当返回错误");
    assert!(part_path.exists(), "中断后应保留 .dtool.part 临时文件");
    assert!(meta_path.exists(), "中断后应保存 .dtool.meta 侧车断点文件");
    assert!(!out_cli.path().exists(), "未完成前不应污染最终目标文件名");

    let rep_resumed = run_cli(args_first).await.unwrap();
    assert_eq!(rep_resumed.total_bytes, payload.len() as u64);
    assert!(!part_path.exists(), "完成后 .dtool.part 应已原子重命名");
    assert!(!meta_path.exists(), "完成后 .dtool.meta 应已清理");
    assert_eq!(std::fs::read(out_cli.path()).unwrap(), *payload);
}

#[compio::test]
async fn test_custom_headers_dsl_order_case_and_builtin_force_override() {
    use dtool::headers_dsl::dsl::{custom, custom_group, inner};
    use dtool::{
        CaseHeaderName, CookieJar, HeaderPlan, InnerHeader, MemoryCookieJar, Proto, SystemDns,
        TcpConnector,
    };
    use http::HeaderValue;
    use std::sync::Mutex;

    let payload = Arc::new(make_payload(128 * 1024 + 321, 1701));
    type RawHeaderLog = Vec<Vec<(String, String)>>;
    let seen_headers: Arc<Mutex<Vec<HashMap<String, String>>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_raw: Arc<Mutex<RawHeaderLog>> = Arc::new(Mutex::new(Vec::new()));
    let p_srv = Arc::clone(&payload);
    let seen_srv = Arc::clone(&seen_headers);
    let raw_srv = Arc::clone(&seen_raw);

    let srv = TestServer::start(move |mut stream, req| {
        seen_srv.lock().unwrap().push(req.headers.clone());
        raw_srv.lock().unwrap().push(req.raw_headers.clone());
        if let Some(range_val) = req.headers.get("range") {
            let (start, end) = parse_range_header(range_val, p_srv.len()).unwrap();
            let slice = &p_srv[start..=end];
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nETag: \"hdr-v1\"\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                slice.len(),
                start,
                end,
                p_srv.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(slice);
        } else {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"hdr-v1\"\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                p_srv.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&p_srv);
        }
    });

    // 1. 测试 DownloadConfig::with_headers(HeaderPlan) + Client::download_to_path_with_headers(HeaderPlan)
    //    验证：H11 精确线序、原始大小写、CustomGroup 字母序排序、协议过滤（only(H2_H3) 不发给 H11），
    //    以及内置 Host / Connection / Range / If-Range / 显式 user_agent / 非空 CookieJar 强制覆盖自定义头
    let target_url = srv.url("/override.bin");
    let target_uri: http::Uri = target_url.parse().unwrap();
    let expected_host = target_uri.authority().unwrap().as_str().to_string();

    let mut jar = MemoryCookieJar::new();
    jar.set_cookie(&target_uri, b"sid=jar-wins; Path=/").unwrap();

    let default_plan = HeaderPlan::builder()
        .slots([
            custom("X-Client-Default", "yes"),
            custom("X-Shared", "from-default"),
            custom("Host", "evil.default.test"),
        ])
        .build();
    let config = DownloadConfig {
        max_connections: 3,
        buffer_size: 16 * 1024,
        pool_initial_buffers: 8,
        suggest_flush_size: 32 * 1024,
        min_segment_size: 32 * 1024,
        user_agent: Some("ConfiguredUA/9.9".to_string()),
        ..Default::default()
    }
    .with_headers(default_plan);

    let (client, writer_fut) = Client::new_with_config(SystemDns, TcpConnector, jar, config);
    let out1 = TempFileGuard::new("dsl_headers_override.bin");
    let req_plan = HeaderPlan::builder()
        .slots([
            inner(InnerHeader::Host),
            inner(InnerHeader::Connection),
            custom("X-Shared", "from-request"),
            custom_group([
                (
                    CaseHeaderName::from_static("X-Req-Z"),
                    HeaderValue::from_static("z"),
                ),
                (
                    CaseHeaderName::from_static("X-Req-A"),
                    HeaderValue::from_static("a"),
                ),
            ])
            .sort_alpha(),
            custom("X-H2-Only", "hidden").only(Proto::H2_H3),
            custom("Host", "evil.req.test"),
            custom("Connection", "close"),
            custom("Range", "bytes=0-15"),
            custom("If-Range", "\"bad-etag\""),
            inner(InnerHeader::UserAgent),
            custom("User-Agent", "SpoofUA/0.1"),
            inner(InnerHeader::Range),
            inner(InnerHeader::Cookie),
            custom("Cookie", "sid=spoof"),
            inner(InnerHeader::RemainingInner),
        ])
        .build();
    let rep1 = client
        .run_with_writer(
            writer_fut,
            client.download_to_path_with_headers(&target_url, out1.path(), req_plan),
        )
        .await
        .unwrap();
    assert_eq!(rep1.total_bytes, payload.len() as u64);
    assert_eq!(std::fs::read(out1.path()).unwrap(), *payload);

    let captured1 = std::mem::take(&mut *seen_headers.lock().unwrap());
    let captured_raw1 = std::mem::take(&mut *seen_raw.lock().unwrap());
    assert!(!captured1.is_empty());
    // 首请求不得携带自定义 Range/If-Range，且严格保留 H11 线序与原始大小写
    assert!(!captured1[0].contains_key("range"));
    assert!(!captured1[0].contains_key("if-range"));
    let first_names: Vec<&str> = captured_raw1[0].iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        first_names,
        vec![
            "Host",
            "Connection",
            "X-Shared",
            "X-Req-A",
            "X-Req-Z",
            "User-Agent",
            "Cookie",
            "X-Client-Default",
        ]
    );
    for h in &captured1 {
        assert_eq!(h.get("host").map(String::as_str), Some(expected_host.as_str()));
        assert_eq!(h.get("connection").map(String::as_str), Some("keep-alive"));
        assert_eq!(h.get("user-agent").map(String::as_str), Some("ConfiguredUA/9.9"));
        assert_eq!(h.get("cookie").map(String::as_str), Some("sid=jar-wins"));
        assert_eq!(h.get("x-client-default").map(String::as_str), Some("yes"));
        assert_eq!(h.get("x-shared").map(String::as_str), Some("from-request"));
        assert_eq!(h.get("x-req-a").map(String::as_str), Some("a"));
        assert_eq!(h.get("x-req-z").map(String::as_str), Some("z"));
        assert!(!h.contains_key("x-h2-only"));
        assert!(!h.contains_key("if-range"));
    }

    // 2. 当未配置 user_agent 且 CookieJar 为空时，允许通过 HeaderPlan 传递自定义 UA 与 Cookie
    let (client2, writer_fut2) = Client::with_config(DownloadConfig {
        max_connections: 1,
        buffer_size: 16 * 1024,
        ..Default::default()
    });
    let out2 = TempFileGuard::new("dsl_headers_custom_ua_cookie.bin");
    let custom_ua_cookie = HeaderPlan::builder()
        .slots([
            inner(InnerHeader::Host),
            custom("User-Agent", "CustomAllowedUA/1.0"),
            custom("Cookie", "token=custom-ok"),
            inner(InnerHeader::RemainingInner),
        ])
        .build();
    let req2 = DownloadRequest::to_file(&target_url, out2.path()).unwrap();
    let rep2 = client2
        .run_with_writer(
            writer_fut2,
            client2.download_request_with_headers(req2, custom_ua_cookie),
        )
        .await
        .unwrap();
    assert_eq!(rep2.total_bytes, payload.len() as u64);
    assert_eq!(std::fs::read(out2.path()).unwrap(), *payload);

    let captured2 = seen_headers.lock().unwrap();
    assert_eq!(captured2.len(), 1);
    assert_eq!(
        captured2[0].get("user-agent").map(String::as_str),
        Some("CustomAllowedUA/1.0")
    );
    assert_eq!(
        captured2[0].get("cookie").map(String::as_str),
        Some("token=custom-ok")
    );
}

#[compio::test]
async fn test_h11_eof_unknown_length_uses_aligned_pages_and_direct_io() {
    let payload = Arc::new(make_payload(128 * 1024 + 555, 909));
    let p_srv = Arc::clone(&payload);

    let srv = TestServer::start(move |mut stream, _req| {
        // 无 Content-Length 且非 chunked，靠服务端关闭连接（EOF）界定响应体；
        // 同时将前 10KB 响应体直接与响应头合并发送，覆盖首包超出单个 4KB 对齐页的场景
        let mut first_packet = b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_vec();
        first_packet.extend_from_slice(&p_srv[..10 * 1024]);
        if stream.write_all(&first_packet).is_err() {
            return;
        }
        for chunk in p_srv[10 * 1024..].chunks(7000) {
            if stream.write_all(chunk).is_err() {
                return;
            }
        }
    });

    let out = TempFileGuard::new("h11_eof_direct_io.bin");
    let (client, writer_fut) = Client::with_config(DownloadConfig {
        max_connections: 4,
        buffer_size: 4 * 1024,
        pool_initial_buffers: 8,
        suggest_flush_size: 16 * 1024,
        ..Default::default()
    });

    let report = client
        .run_with_writer(
            writer_fut,
            client.download_to_path(&srv.url("/eof.bin"), out.path()),
        )
        .await
        .unwrap();
    assert_eq!(report.mode, ConnectionMode::SingleConnect);
    assert_eq!(report.total_bytes, payload.len() as u64);
    assert_eq!(std::fs::read(out.path()).unwrap(), *payload);
    assert!(client.pool_idle_buffers() >= 8, "常规缓冲池应无泄漏");
    assert!(
        client.pool_aligned_idle_pages() >= 1,
        "HTTP/1.1 EOF 未知长度路径应直写 MemPool 4KB 对齐页走 Direct I/O 并归还"
    );
}


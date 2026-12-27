//! 高吞吐本地 HTTP/1.1 与 HTTPS/1.1（BoringSSL ALPN `http/1.1`）基准测试服务端。
//!
//! 特性：
//! - 支持 `Connection: keep-alive` 长连接复用与多并发连接；
//! - `TCP_NODELAY = true` + 256 KiB 大块写出，避免服务端自身成为基准瓶颈；
//! - 支持 `/file`（200 OK 全量与 206 Partial Content 字节范围请求）与 `/chunked`（64 KiB 分块 `Transfer-Encoding: chunked`）。

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use crate::pki::{BenchPki, parse_range_header};
use crate::stats::ServerStatsSnapshot;

const WRITE_CHUNK_BYTES: usize = 256 * 1024;
const CHUNKED_BLOCK_BYTES: usize = 64 * 1024;

#[derive(Default)]
pub struct H1ServerStats {
    tcp_accepts: AtomicUsize,
    requests_served: AtomicUsize,
    bytes_sent: AtomicU64,
}

impl H1ServerStats {
    pub fn reset(&self) {
        self.tcp_accepts.store(0, Ordering::SeqCst);
        self.requests_served.store(0, Ordering::SeqCst);
        self.bytes_sent.store(0, Ordering::SeqCst);
    }

    pub fn snapshot(&self) -> ServerStatsSnapshot {
        ServerStatsSnapshot {
            connections: self.tcp_accepts.load(Ordering::SeqCst),
            streams: self.requests_served.load(Ordering::SeqCst),
            rst_streams: 0,
            window_updates: 0,
            bytes_sent: self.bytes_sent.load(Ordering::SeqCst),
        }
    }
}

pub struct BenchH1Server {
    addr: SocketAddr,
    stats: Arc<H1ServerStats>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl BenchH1Server {
    pub fn start(pki: Option<&BenchPki>, payload: Arc<Vec<u8>>) -> Self {
        let acceptor = pki.map(|p| Arc::new(p.build_acceptor(b"http/1.1")));
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定本地 H1 端口失败");
        let addr = listener.local_addr().unwrap();

        let stats = Arc::new(H1ServerStats::default());
        let stop = Arc::new(AtomicBool::new(false));
        let stats_bg = Arc::clone(&stats);
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                let Ok((tcp, _)) = listener.accept() else {
                    break;
                };
                if stop_bg.load(Ordering::Relaxed) {
                    break;
                }
                let _ = tcp.set_nodelay(true);
                let _ = tcp.set_read_timeout(Some(Duration::from_millis(200)));
                let acc = acceptor.clone();
                let data = Arc::clone(&payload);
                let st = Arc::clone(&stats_bg);
                let stop_conn = Arc::clone(&stop_bg);

                thread::spawn(move || {
                    if let Some(acceptor) = acc {
                        let Ok(tls) = acceptor.accept(tcp) else {
                            return;
                        };
                        st.tcp_accepts.fetch_add(1, Ordering::Relaxed);
                        serve_h1_connection(tls, &data, &st, &stop_conn);
                    } else {
                        st.tcp_accepts.fetch_add(1, Ordering::Relaxed);
                        serve_h1_connection(tcp, &data, &st, &stop_conn);
                    }
                });
            }
        });

        Self {
            addr,
            stats,
            stop,
            handle: Some(handle),
        }
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn stats(&self) -> &H1ServerStats {
        &self.stats
    }
}

impl Drop for BenchH1Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct ParsedH1Req {
    path: String,
    range: Option<String>,
    close: bool,
}

fn read_next_request<S: Read>(
    io: &mut S,
    rx_buf: &mut Vec<u8>,
    stop: &AtomicBool,
) -> Option<ParsedH1Req> {
    let mut tmp = [0u8; 4096];
    loop {
        if let Some(pos) = rx_buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head_str = String::from_utf8_lossy(&rx_buf[..pos]);
            let mut lines = head_str.lines();
            let req_line = lines.next()?;
            let path = req_line.split_whitespace().nth(1)?.to_string();
            let mut range = None;
            let mut close = false;
            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    let key = k.trim();
                    let val = v.trim();
                    if key.eq_ignore_ascii_case("range") {
                        range = Some(val.to_string());
                    } else if key.eq_ignore_ascii_case("connection")
                        && val.eq_ignore_ascii_case("close")
                    {
                        close = true;
                    }
                }
            }
            rx_buf.drain(..pos + 4);
            return Some(ParsedH1Req { path, range, close });
        }

        if rx_buf.len() > 32 * 1024 || stop.load(Ordering::Relaxed) {
            return None;
        }

        match io.read(&mut tmp) {
            Ok(0) => return None,
            Ok(n) => rx_buf.extend_from_slice(&tmp[..n]),
            Err(ref e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                if stop.load(Ordering::Relaxed) {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
}

fn write_slice_chunked<S: Write>(
    io: &mut S,
    slice: &[u8],
    stats: &H1ServerStats,
    stop: &AtomicBool,
) -> bool {
    for chunk in slice.chunks(WRITE_CHUNK_BYTES) {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        if io.write_all(chunk).is_err() {
            return false;
        }
        stats
            .bytes_sent
            .fetch_add(chunk.len() as u64, Ordering::Relaxed);
    }
    io.flush().is_ok()
}

fn serve_h1_connection<S: Read + Write>(
    mut io: S,
    payload: &[u8],
    stats: &H1ServerStats,
    stop: &AtomicBool,
) {
    let mut rx_buf = Vec::with_capacity(4096);
    let mut chunk_wire = Vec::new();

    while let Some(req) = read_next_request(&mut io, &mut rx_buf, stop) {
        stats.requests_served.fetch_add(1, Ordering::Relaxed);
        let conn_hdr = if req.close { "close" } else { "keep-alive" };

        if req.path == "/chunked" {
            let head = format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: {conn_hdr}\r\n\r\n"
            );
            if io.write_all(head.as_bytes()).is_err() {
                break;
            }
            if chunk_wire.capacity() < CHUNKED_BLOCK_BYTES + 32 {
                chunk_wire.reserve(CHUNKED_BLOCK_BYTES + 32);
            }
            let mut ok = true;
            for block in payload.chunks(CHUNKED_BLOCK_BYTES) {
                if stop.load(Ordering::Relaxed) {
                    ok = false;
                    break;
                }
                chunk_wire.clear();
                let _ = write!(&mut chunk_wire, "{:x}\r\n", block.len());
                chunk_wire.extend_from_slice(block);
                chunk_wire.extend_from_slice(b"\r\n");
                if io.write_all(&chunk_wire).is_err() {
                    ok = false;
                    break;
                }
                stats
                    .bytes_sent
                    .fetch_add(block.len() as u64, Ordering::Relaxed);
            }
            if !ok || io.write_all(b"0\r\n\r\n").is_err() || io.flush().is_err() {
                break;
            }
        } else if let Some(rv) = req.range.as_deref() {
            let Some((s, e)) = parse_range_header(rv, payload.len()) else {
                let _ = io.write_all(
                    b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                let _ = io.flush();
                break;
            };
            let slice = &payload[s..=e];
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nETag: \"bench-h1\"\r\nAccept-Ranges: bytes\r\nConnection: {conn_hdr}\r\n\r\n",
                slice.len(),
                s,
                e,
                payload.len()
            );
            if io.write_all(head.as_bytes()).is_err()
                || !write_slice_chunked(&mut io, slice, stats, stop)
            {
                break;
            }
        } else {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"bench-h1\"\r\nAccept-Ranges: bytes\r\nConnection: {conn_hdr}\r\n\r\n",
                payload.len()
            );
            if io.write_all(head.as_bytes()).is_err()
                || !write_slice_chunked(&mut io, payload, stats, stop)
            {
                break;
            }
        }

        if req.close {
            break;
        }
    }
}

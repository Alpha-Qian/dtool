//! 高吞吐非阻塞本地 HTTP/2（明文 `h2c` 与 TLS ALPN `h2`）基准测试服务端。
//!
//! 性能优化要点：
//! - 握手后立即切换非阻塞模式 + `TCP_NODELAY = true`，彻底消除阻塞读超时导致的 Windows 15ms 定时器抖动；
//! - 严格遵循对端 `SETTINGS_MAX_FRAME_SIZE`（适配 `dtool` 默认 64 KiB 大帧）与双级流控窗口；
//! - 分离在途写缓冲 `tx_buf` 与待组装帧缓冲 `pending_out`，在非阻塞 BoringSSL `SslStream` 下保证重试指针稳定；
//! - 单次批量生成至多 256 KiB 出站 `DATA` 帧并在活跃多流间公平轮转。

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use dtool::transport::h2::frame::{
    CLIENT_PREFACE, FRAME_HEADER_LEN, Frame, FrameHeader, SETTINGS_INITIAL_WINDOW_SIZE,
    SETTINGS_MAX_CONCURRENT_STREAMS, SETTINGS_MAX_FRAME_SIZE, SettingParam, parse_frame,
    write_data_frame, write_headers_frames, write_ping_frame, write_settings_frame,
};
use dtool::transport::h2::hpack::{HpackDecoder, HpackEncoder};

use crate::pki::{BenchPki, parse_range_header};
use crate::stats::ServerStatsSnapshot;

const OUT_BATCH_TARGET_BYTES: usize = 256 * 1024;
const SERVER_MAX_CONCURRENT_STREAMS: u32 = 128;
const SERVER_MAX_FRAME_SIZE: u32 = 65_536;
const SERVER_INIT_WINDOW_SIZE: u32 = 4 * 1024 * 1024;

#[derive(Default)]
pub struct H2ServerStats {
    tcp_accepts: AtomicUsize,
    streams_served: AtomicUsize,
    rst_streams: AtomicUsize,
    window_updates: AtomicUsize,
    bytes_sent: AtomicU64,
}

impl H2ServerStats {
    pub fn reset(&self) {
        self.tcp_accepts.store(0, Ordering::SeqCst);
        self.streams_served.store(0, Ordering::SeqCst);
        self.rst_streams.store(0, Ordering::SeqCst);
        self.window_updates.store(0, Ordering::SeqCst);
        self.bytes_sent.store(0, Ordering::SeqCst);
    }

    pub fn snapshot(&self) -> ServerStatsSnapshot {
        ServerStatsSnapshot {
            connections: self.tcp_accepts.load(Ordering::SeqCst),
            streams: self.streams_served.load(Ordering::SeqCst),
            rst_streams: self.rst_streams.load(Ordering::SeqCst),
            window_updates: self.window_updates.load(Ordering::SeqCst),
            bytes_sent: self.bytes_sent.load(Ordering::SeqCst),
        }
    }
}

pub struct BenchH2Server {
    addr: SocketAddr,
    stats: Arc<H2ServerStats>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl BenchH2Server {
    pub fn start(pki: Option<&BenchPki>, payload: Arc<Vec<u8>>) -> Self {
        let acceptor = pki.map(|p| Arc::new(p.build_acceptor(b"h2")));
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定本地 H2 端口失败");
        let addr = listener.local_addr().unwrap();

        let stats = Arc::new(H2ServerStats::default());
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
                let acc = acceptor.clone();
                let data = Arc::clone(&payload);
                let st = Arc::clone(&stats_bg);
                let stop_conn = Arc::clone(&stop_bg);

                thread::spawn(move || {
                    if let Some(acceptor) = acc {
                        let Ok(tls) = acceptor.accept(tcp) else {
                            return;
                        };
                        let _ = tls.get_ref().set_nonblocking(true);
                        st.tcp_accepts.fetch_add(1, Ordering::Relaxed);
                        serve_h2_connection(tls, &data, &st, &stop_conn);
                    } else {
                        let _ = tcp.set_nonblocking(true);
                        st.tcp_accepts.fetch_add(1, Ordering::Relaxed);
                        serve_h2_connection(tcp, &data, &st, &stop_conn);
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

    pub fn stats(&self) -> &H2ServerStats {
        &self.stats
    }
}

impl Drop for BenchH2Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct ServerH2Stream {
    pos: usize,
    end_exclusive: usize,
    peer_window: i64,
}

fn read_preface_nonblocking<S: Read>(io: &mut S, stop: &AtomicBool) -> bool {
    let mut preface = [0u8; 24];
    let mut off = 0usize;
    let mut spins = 0u32;
    while off < preface.len() {
        if stop.load(Ordering::Relaxed) {
            return false;
        }
        match io.read(&mut preface[off..]) {
            Ok(0) => return false,
            Ok(n) => {
                off += n;
                spins = 0;
            }
            Err(ref e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                spins += 1;
                if spins < 128 {
                    thread::yield_now();
                } else {
                    thread::sleep(Duration::from_micros(200));
                }
            }
            Err(_) => return false,
        }
    }
    &preface == CLIENT_PREFACE
}

fn flush_tx_buf<S: Write>(io: &mut S, tx_buf: &mut Vec<u8>, tx_off: &mut usize) -> io::Result<bool> {
    let mut wrote_any = false;
    while *tx_off < tx_buf.len() {
        match io.write(&tx_buf[*tx_off..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "H2 peer closed during write",
                ));
            }
            Ok(n) => {
                *tx_off += n;
                wrote_any = true;
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) => return Err(e),
        }
    }
    if *tx_off >= tx_buf.len() {
        tx_buf.clear();
        *tx_off = 0;
    }
    Ok(wrote_any)
}

fn serve_h2_connection<S: Read + Write>(
    mut io: S,
    payload: &[u8],
    stats: &H2ServerStats,
    stop: &AtomicBool,
) {
    if !read_preface_nonblocking(&mut io, stop) {
        return;
    }

    let mut enc = HpackEncoder::default();
    let mut dec = HpackDecoder::default();
    let mut tx_buf: Vec<u8> = Vec::with_capacity(OUT_BATCH_TARGET_BYTES + 64 * 1024);
    let mut tx_off: usize = 0;
    let mut pending_out: Vec<u8> = Vec::with_capacity(OUT_BATCH_TARGET_BYTES + 64 * 1024);

    // 立即排队发送服务端初始 SETTINGS
    write_settings_frame(
        &mut tx_buf,
        &[
            SettingParam {
                id: SETTINGS_MAX_CONCURRENT_STREAMS,
                value: SERVER_MAX_CONCURRENT_STREAMS,
            },
            SettingParam {
                id: SETTINGS_MAX_FRAME_SIZE,
                value: SERVER_MAX_FRAME_SIZE,
            },
            SettingParam {
                id: SETTINGS_INITIAL_WINDOW_SIZE,
                value: SERVER_INIT_WINDOW_SIZE,
            },
        ],
        false,
    );

    let mut rx_buf: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut tmp = [0u8; 32 * 1024];
    let mut peer_conn_window: i64 = 65_535;
    let mut peer_init_stream_window: i64 = 65_535;
    let mut peer_max_frame_size: usize = 16_384;
    let mut streams: HashMap<u32, ServerH2Stream> = HashMap::new();
    let mut collecting_headers: Option<(u32, Vec<u8>)> = None;
    let mut sids_scratch: Vec<u32> = Vec::with_capacity(16);
    let mut finished_sids: Vec<u32> = Vec::with_capacity(16);
    let mut rr_cursor: usize = 0;
    let mut idle_spins: u32 = 0;

    while !stop.load(Ordering::Relaxed) {
        let mut did_work = false;

        // 1. 先尝试刷出在途写缓冲
        if tx_off < tx_buf.len() {
            match flush_tx_buf(&mut io, &mut tx_buf, &mut tx_off) {
                Ok(w) => did_work |= w,
                Err(_) => break,
            }
        }

        // 2. 非阻塞尽可能多读取入站帧（保证 WINDOW_UPDATE / RST_STREAM / HEADERS 零延迟响应）
        let mut peer_eof = false;
        for _ in 0..16 {
            match io.read(&mut tmp) {
                Ok(0) => {
                    peer_eof = true;
                    break;
                }
                Ok(n) => {
                    rx_buf.extend_from_slice(&tmp[..n]);
                    did_work = true;
                }
                Err(ref e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        || e.kind() == io::ErrorKind::TimedOut =>
                {
                    break;
                }
                Err(_) => {
                    peer_eof = true;
                    break;
                }
            }
        }
        if peer_eof {
            break;
        }

        // 3. 解析全部完整入站帧
        let mut pos = 0usize;
        let mut goaway = false;
        while rx_buf.len() - pos >= FRAME_HEADER_LEN {
            let hdr = FrameHeader::parse(rx_buf[pos..pos + 9].try_into().unwrap());
            let total = FRAME_HEADER_LEN + hdr.length as usize;
            if rx_buf.len() - pos < total {
                break;
            }
            let frame_payload = &rx_buf[pos + FRAME_HEADER_LEN..pos + total];
            pos += total;

            let Ok(frame) = parse_frame(hdr, frame_payload) else {
                goaway = true;
                break;
            };
            match frame {
                Frame::Settings { ack, params } => {
                    if !ack {
                        for p in params {
                            if p.id == SETTINGS_INITIAL_WINDOW_SIZE {
                                let new_w = p.value as i64;
                                let delta = new_w - peer_init_stream_window;
                                peer_init_stream_window = new_w;
                                for st in streams.values_mut() {
                                    st.peer_window += delta;
                                }
                            } else if p.id == SETTINGS_MAX_FRAME_SIZE {
                                peer_max_frame_size = (p.value as usize).clamp(16_384, 65_536);
                            }
                        }
                        write_settings_frame(&mut pending_out, &[], true);
                    }
                }
                Frame::Ping { ack, opaque_data } => {
                    if !ack {
                        write_ping_frame(&mut pending_out, opaque_data, true);
                    }
                }
                Frame::WindowUpdate {
                    stream_id,
                    increment,
                } => {
                    stats.window_updates.fetch_add(1, Ordering::Relaxed);
                    if stream_id == 0 {
                        peer_conn_window += increment as i64;
                    } else if let Some(st) = streams.get_mut(&stream_id) {
                        st.peer_window += increment as i64;
                    }
                }
                Frame::RstStream { stream_id, .. } => {
                    stats.rst_streams.fetch_add(1, Ordering::Relaxed);
                    streams.remove(&stream_id);
                }
                Frame::GoAway { .. } => {
                    goaway = true;
                    break;
                }
                Frame::Headers {
                    stream_id,
                    header_block_fragment,
                    end_headers,
                    ..
                } => {
                    if end_headers {
                        handle_h2_request(
                            stream_id,
                            header_block_fragment,
                            &mut dec,
                            &mut enc,
                            &mut pending_out,
                            &mut streams,
                            peer_init_stream_window,
                            peer_max_frame_size,
                            payload,
                            stats,
                        );
                    } else {
                        collecting_headers = Some((stream_id, header_block_fragment.to_vec()));
                    }
                }
                Frame::Continuation {
                    stream_id,
                    header_block_fragment,
                    end_headers,
                } => {
                    if let Some((sid, mut block)) = collecting_headers.take()
                        && sid == stream_id
                    {
                        block.extend_from_slice(header_block_fragment);
                        if end_headers {
                            handle_h2_request(
                                stream_id,
                                &block,
                                &mut dec,
                                &mut enc,
                                &mut pending_out,
                                &mut streams,
                                peer_init_stream_window,
                                peer_max_frame_size,
                                payload,
                                stats,
                            );
                        } else {
                            collecting_headers = Some((sid, block));
                        }
                    }
                }
                _ => {}
            }
        }
        if pos > 0 {
            rx_buf.drain(..pos);
        }
        if goaway {
            break;
        }

        // 4. 在活跃流间轮转批量生成 DATA 帧（目标单批 ~256 KiB）
        if !streams.is_empty() && peer_conn_window > 0 && pending_out.len() < OUT_BATCH_TARGET_BYTES
        {
            sids_scratch.clear();
            sids_scratch.extend(streams.keys().copied());
            sids_scratch.sort_unstable();
            finished_sids.clear();

            let len_sids = sids_scratch.len();
            if len_sids > 0 {
                let mut sent_in_round = true;
                while sent_in_round
                    && peer_conn_window > 0
                    && pending_out.len() < OUT_BATCH_TARGET_BYTES
                {
                    sent_in_round = false;
                    for i in 0..len_sids {
                        if peer_conn_window <= 0 || pending_out.len() >= OUT_BATCH_TARGET_BYTES {
                            break;
                        }
                        let sid = sids_scratch[(rr_cursor + i) % len_sids];
                        let Some(st) = streams.get_mut(&sid) else {
                            continue;
                        };
                        if st.pos >= st.end_exclusive || st.peer_window <= 0 {
                            continue;
                        }
                        let rem = st.end_exclusive - st.pos;
                        let budget =
                            (peer_conn_window.min(st.peer_window) as usize).min(peer_max_frame_size);
                        let send_len = rem.min(budget);
                        if send_len > 0 {
                            let slice = &payload[st.pos..st.pos + send_len];
                            st.pos += send_len;
                            let end_stream = st.pos >= st.end_exclusive;
                            write_data_frame(&mut pending_out, sid, slice, end_stream);
                            peer_conn_window -= send_len as i64;
                            st.peer_window -= send_len as i64;
                            stats
                                .bytes_sent
                                .fetch_add(send_len as u64, Ordering::Relaxed);
                            did_work = true;
                            sent_in_round = true;
                            if end_stream {
                                finished_sids.push(sid);
                            }
                        }
                    }
                    rr_cursor = rr_cursor.wrapping_add(1);
                }
            }

            for sid in finished_sids.drain(..) {
                streams.remove(&sid);
            }
        }

        // 5. 当 tx_buf 为空时无拷贝切换 pending_out -> tx_buf 并立即写出
        if tx_buf.is_empty() && !pending_out.is_empty() {
            std::mem::swap(&mut tx_buf, &mut pending_out);
            tx_off = 0;
            match flush_tx_buf(&mut io, &mut tx_buf, &mut tx_off) {
                Ok(w) => did_work |= w,
                Err(_) => break,
            }
        }

        // 6. 无事件时先短自旋让出，避免在回环压测中触发操作系统毫秒级睡眠抖动
        if did_work {
            idle_spins = 0;
        } else {
            idle_spins += 1;
            let spin_limit = if streams.is_empty() && tx_buf.is_empty() {
                64
            } else {
                256
            };
            if idle_spins < spin_limit {
                thread::yield_now();
            } else {
                thread::sleep(Duration::from_micros(200));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_h2_request(
    stream_id: u32,
    block: &[u8],
    dec: &mut HpackDecoder,
    enc: &mut HpackEncoder,
    out: &mut Vec<u8>,
    streams: &mut HashMap<u32, ServerH2Stream>,
    peer_init_stream_window: i64,
    peer_max_frame_size: usize,
    payload: &[u8],
    stats: &H2ServerStats,
) {
    let Ok(hdrs) = dec.decode(block) else {
        return;
    };
    let mut range_val: Option<String> = None;
    for (k, v) in hdrs {
        if k.eq_ignore_ascii_case(b"range") {
            range_val = String::from_utf8(v).ok();
        }
    }

    stats.streams_served.fetch_add(1, Ordering::Relaxed);
    let mut hb = Vec::with_capacity(128);

    if let Some(rv) = range_val {
        let Some((start, end)) = parse_range_header(&rv, payload.len()) else {
            enc.encode([(b":status".as_slice(), b"416".as_slice())], &mut hb);
            write_headers_frames(out, stream_id, &hb, true, peer_max_frame_size as u32);
            return;
        };
        let seg_len = (end - start + 1).to_string();
        let cr = format!("bytes {start}-{end}/{}", payload.len());
        enc.encode(
            [
                (b":status".as_slice(), b"206".as_slice()),
                (b"content-length".as_slice(), seg_len.as_bytes()),
                (b"content-range".as_slice(), cr.as_bytes()),
                (b"etag".as_slice(), b"\"bench-h2\"".as_slice()),
                (b"accept-ranges".as_slice(), b"bytes".as_slice()),
            ],
            &mut hb,
        );
        write_headers_frames(out, stream_id, &hb, false, peer_max_frame_size as u32);
        streams.insert(
            stream_id,
            ServerH2Stream {
                pos: start,
                end_exclusive: end + 1,
                peer_window: peer_init_stream_window,
            },
        );
    } else {
        let len_str = payload.len().to_string();
        enc.encode(
            [
                (b":status".as_slice(), b"200".as_slice()),
                (b"content-length".as_slice(), len_str.as_bytes()),
                (b"etag".as_slice(), b"\"bench-h2\"".as_slice()),
                (b"accept-ranges".as_slice(), b"bytes".as_slice()),
            ],
            &mut hb,
        );
        write_headers_frames(out, stream_id, &hb, false, peer_max_frame_size as u32);
        streams.insert(
            stream_id,
            ServerH2Stream {
                pos: 0,
                end_exclusive: payload.len(),
                peer_window: peer_init_stream_window,
            },
        );
    }
}

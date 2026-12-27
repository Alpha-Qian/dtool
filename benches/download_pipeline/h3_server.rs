//! 高吞吐非阻塞本地 `quiche` HTTP/3（QUIC）基准测试服务端。
//!
//! 性能优化要点：
//! - 非阻塞 `UdpSocket` + 单轮最多批量收包 256 个 + 全量刷出 `conn.send()`，消除阻塞超时抖动；
//! - 关闭本地回环发包 pacing 定时器干扰（保留 CUBIC 拥塞控制与 QUIC 流控），放大客户端 H3 协议栈真实吞吐能力；
//! - 单轮活跃流公平轮转灌入至多 512 KiB 响应体，及时处理对端 `STOP_SENDING`（两阶段嗅探收缩首流）。

use std::collections::HashMap;
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use quiche::h3::NameValue;

use crate::pki::{BenchPki, parse_range_header};
use crate::stats::ServerStatsSnapshot;

const MAX_RECV_UDP_PER_TICK: usize = 256;
const SEND_BODY_CHUNK_BYTES: usize = 64 * 1024;
const SEND_BODY_TICK_BUDGET: usize = 512 * 1024;

#[derive(Default)]
pub struct H3ServerStats {
    quic_conns: AtomicUsize,
    streams_served: AtomicUsize,
    rst_streams: AtomicUsize,
    bytes_sent: AtomicU64,
}

impl H3ServerStats {
    pub fn reset(&self) {
        self.quic_conns.store(0, Ordering::SeqCst);
        self.streams_served.store(0, Ordering::SeqCst);
        self.rst_streams.store(0, Ordering::SeqCst);
        self.bytes_sent.store(0, Ordering::SeqCst);
    }

    pub fn snapshot(&self) -> ServerStatsSnapshot {
        ServerStatsSnapshot {
            connections: self.quic_conns.load(Ordering::SeqCst),
            streams: self.streams_served.load(Ordering::SeqCst),
            rst_streams: self.rst_streams.load(Ordering::SeqCst),
            window_updates: 0,
            bytes_sent: self.bytes_sent.load(Ordering::SeqCst),
        }
    }
}

struct ServerH3Stream {
    pos: usize,
    end_exclusive: usize,
}

struct ServerH3Client {
    conn: Box<quiche::Connection>,
    h3: Option<Box<quiche::h3::Connection>>,
    streams: HashMap<u64, ServerH3Stream>,
    rr_cursor: usize,
}

pub struct BenchH3Server {
    addr: SocketAddr,
    stats: Arc<H3ServerStats>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl BenchH3Server {
    pub fn start(pki: &BenchPki, payload: Arc<Vec<u8>>) -> Self {
        let cert_path = pki.cert_path().to_str().expect("有效证书路径").to_string();
        let key_path = pki.key_path().to_str().expect("有效私钥路径").to_string();

        let sock = UdpSocket::bind("127.0.0.1:0").expect("绑定本地 H3 UDP 端口失败");
        let addr = sock.local_addr().unwrap();
        sock.set_nonblocking(true)
            .expect("设置 UDP 非阻塞模式失败");

        let stats = Arc::new(H3ServerStats::default());
        let stop = Arc::new(AtomicBool::new(false));
        let stats_bg = Arc::clone(&stats);
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            let mut qcfg = quiche::Config::new(quiche::PROTOCOL_VERSION).unwrap();
            qcfg.load_cert_chain_from_pem_file(&cert_path).unwrap();
            qcfg.load_priv_key_from_pem_file(&key_path).unwrap();
            qcfg.set_application_protos(quiche::h3::APPLICATION_PROTOCOL)
                .unwrap();
            qcfg.set_max_idle_timeout(30_000);
            qcfg.set_max_recv_udp_payload_size(65_535);
            qcfg.set_max_send_udp_payload_size(1350);
            qcfg.set_initial_max_data(64 * 1024 * 1024);
            qcfg.set_initial_max_stream_data_bidi_local(8 * 1024 * 1024);
            qcfg.set_initial_max_stream_data_bidi_remote(8 * 1024 * 1024);
            qcfg.set_initial_max_stream_data_uni(1024 * 1024);
            qcfg.set_initial_max_streams_bidi(128);
            qcfg.set_initial_max_streams_uni(16);
            qcfg.set_disable_active_migration(true);
            qcfg.set_cc_algorithm(quiche::CongestionControlAlgorithm::CUBIC);
            qcfg.enable_pacing(false);

            let h3_cfg = quiche::h3::Config::new().unwrap();
            let mut clients: HashMap<Vec<u8>, ServerH3Client> = HashMap::new();
            let mut odcid_to_scid: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
            let mut in_buf = vec![0u8; 65_535];
            let mut out_buf = vec![0u8; 1350];
            let mut sids_scratch: Vec<u64> = Vec::with_capacity(16);
            let mut done_streams: Vec<u64> = Vec::with_capacity(16);
            let mut dead_keys: Vec<Vec<u8>> = Vec::new();
            let mut idle_spins: u32 = 0;

            while !stop_bg.load(Ordering::Relaxed) {
                let mut did_work = false;

                // 1. 批量接收所有待处理入站 UDP 数据报
                for _ in 0..MAX_RECV_UDP_PER_TICK {
                    match sock.recv_from(&mut in_buf) {
                        Ok((len, from)) => {
                            did_work = true;
                            let Ok(hdr) = quiche::Header::from_slice(&mut in_buf[..len], 16) else {
                                continue;
                            };
                            let dcid = hdr.dcid.as_ref().to_vec();
                            let mapped_cid = odcid_to_scid.get(&dcid).cloned().unwrap_or(dcid.clone());
                            let client = if let Some(c) = clients.get_mut(&mapped_cid) {
                                c
                            } else if hdr.ty == quiche::Type::Initial {
                                let mut scid_bytes = [0u8; 16];
                                boring::rand::rand_bytes(&mut scid_bytes).unwrap();
                                let scid = quiche::ConnectionId::from_ref(&scid_bytes);
                                let Ok(conn) = quiche::accept(&scid, None, addr, from, &mut qcfg)
                                else {
                                    continue;
                                };
                                stats_bg.quic_conns.fetch_add(1, Ordering::Relaxed);
                                let scid_vec = scid_bytes.to_vec();
                                odcid_to_scid.insert(dcid, scid_vec.clone());
                                clients.insert(
                                    scid_vec.clone(),
                                    ServerH3Client {
                                        conn: Box::new(conn),
                                        h3: None,
                                        streams: HashMap::new(),
                                        rr_cursor: 0,
                                    },
                                );
                                clients.get_mut(&scid_vec).unwrap()
                            } else {
                                continue;
                            };

                            let _ = client.conn.recv(
                                &mut in_buf[..len],
                                quiche::RecvInfo { from, to: addr },
                            );
                        }
                        Err(ref e)
                            if e.kind() == io::ErrorKind::WouldBlock
                                || e.kind() == io::ErrorKind::TimedOut =>
                        {
                            break;
                        }
                        Err(ref e) if e.kind() == io::ErrorKind::ConnectionReset => {
                            // Windows 对关闭的回环 UDP 端口可能返回 WSAECONNRESET，忽略即可
                            continue;
                        }
                        Err(_) => break,
                    }
                }

                // 2. 驱动各活跃 QUIC/H3 连接：超时、H3 事件、流响应体灌入与 UDP 刷包
                dead_keys.clear();
                for (cid, client) in clients.iter_mut() {
                    if client.conn.timeout() == Some(Duration::ZERO) {
                        client.conn.on_timeout();
                        did_work = true;
                    }
                    if client.conn.is_established()
                        && client.h3.is_none()
                        && let Ok(h3) =
                            quiche::h3::Connection::with_transport(&mut client.conn, &h3_cfg)
                    {
                        client.h3 = Some(Box::new(h3));
                        did_work = true;
                    }

                    if let Some(h3) = client.h3.as_mut() {
                        loop {
                            match h3.poll(&mut client.conn) {
                                Ok((stream_id, quiche::h3::Event::Headers { list, .. })) => {
                                    did_work = true;
                                    let mut range_val: Option<String> = None;
                                    for h in list {
                                        if h.name().eq_ignore_ascii_case(b"range") {
                                            range_val =
                                                Some(String::from_utf8_lossy(h.value()).into_owned());
                                        }
                                    }
                                    stats_bg.streams_served.fetch_add(1, Ordering::Relaxed);

                                    if let Some(rv) = range_val {
                                        let Some((s, e)) = parse_range_header(&rv, payload.len())
                                        else {
                                            let resp = [quiche::h3::Header::new(b":status", b"416")];
                                            let _ = h3.send_response(
                                                &mut client.conn,
                                                stream_id,
                                                &resp,
                                                true,
                                            );
                                            continue;
                                        };
                                        let seg_len = (e - s + 1).to_string();
                                        let cr = format!("bytes {s}-{e}/{}", payload.len());
                                        let resp = [
                                            quiche::h3::Header::new(b":status", b"206"),
                                            quiche::h3::Header::new(
                                                b"content-length",
                                                seg_len.as_bytes(),
                                            ),
                                            quiche::h3::Header::new(
                                                b"content-range",
                                                cr.as_bytes(),
                                            ),
                                            quiche::h3::Header::new(b"etag", b"\"bench-h3\""),
                                            quiche::h3::Header::new(b"accept-ranges", b"bytes"),
                                        ];
                                        if h3
                                            .send_response(&mut client.conn, stream_id, &resp, false)
                                            .is_ok()
                                        {
                                            client.streams.insert(
                                                stream_id,
                                                ServerH3Stream {
                                                    pos: s,
                                                    end_exclusive: e + 1,
                                                },
                                            );
                                        }
                                    } else {
                                        let len_str = payload.len().to_string();
                                        let resp = [
                                            quiche::h3::Header::new(b":status", b"200"),
                                            quiche::h3::Header::new(
                                                b"content-length",
                                                len_str.as_bytes(),
                                            ),
                                            quiche::h3::Header::new(b"etag", b"\"bench-h3\""),
                                            quiche::h3::Header::new(b"accept-ranges", b"bytes"),
                                        ];
                                        if h3
                                            .send_response(&mut client.conn, stream_id, &resp, false)
                                            .is_ok()
                                        {
                                            client.streams.insert(
                                                stream_id,
                                                ServerH3Stream {
                                                    pos: 0,
                                                    end_exclusive: payload.len(),
                                                },
                                            );
                                        }
                                    }
                                }
                                Ok((stream_id, quiche::h3::Event::Reset(_))) => {
                                    did_work = true;
                                    stats_bg.rst_streams.fetch_add(1, Ordering::Relaxed);
                                    client.streams.remove(&stream_id);
                                }
                                Ok(_) => {
                                    did_work = true;
                                }
                                Err(quiche::h3::Error::Done) => break,
                                Err(_) => break,
                            }
                        }

                        // 在活跃流间公平轮转发送响应体（受单轮预算约束，保证及时收包与发包）
                        if !client.streams.is_empty() {
                            sids_scratch.clear();
                            sids_scratch.extend(client.streams.keys().copied());
                            sids_scratch.sort_unstable();
                            done_streams.clear();

                            let mut tick_sent = 0usize;
                            let len_sids = sids_scratch.len();
                            let mut progressed = true;
                            while progressed && tick_sent < SEND_BODY_TICK_BUDGET {
                                progressed = false;
                                for i in 0..len_sids {
                                    if tick_sent >= SEND_BODY_TICK_BUDGET {
                                        break;
                                    }
                                    let sid = sids_scratch[(client.rr_cursor + i) % len_sids];
                                    let Some(st) = client.streams.get_mut(&sid) else {
                                        continue;
                                    };
                                    if st.pos >= st.end_exclusive {
                                        continue;
                                    }
                                    let chunk_end =
                                        (st.pos + SEND_BODY_CHUNK_BYTES).min(st.end_exclusive);
                                    let fin = chunk_end >= st.end_exclusive;
                                    match h3.send_body(
                                        &mut client.conn,
                                        sid,
                                        &payload[st.pos..chunk_end],
                                        fin,
                                    ) {
                                        Ok(written) => {
                                            if written > 0 {
                                                st.pos += written;
                                                tick_sent += written;
                                                stats_bg
                                                    .bytes_sent
                                                    .fetch_add(written as u64, Ordering::Relaxed);
                                                did_work = true;
                                                progressed = true;
                                            }
                                            if st.pos >= st.end_exclusive {
                                                done_streams.push(sid);
                                            }
                                        }
                                        Err(quiche::h3::Error::Done) => {}
                                        Err(_) => {
                                            // 对端发送 STOP_SENDING（例如两阶段嗅探收缩流 0）
                                            stats_bg.rst_streams.fetch_add(1, Ordering::Relaxed);
                                            done_streams.push(sid);
                                        }
                                    }
                                }
                                client.rr_cursor = client.rr_cursor.wrapping_add(1);
                            }

                            for sid in done_streams.drain(..) {
                                client.streams.remove(&sid);
                            }
                        }
                    }

                    // 刷出所有待发送 QUIC UDP 数据报
                    loop {
                        match client.conn.send(&mut out_buf) {
                            Ok((written, send_info)) => {
                                did_work = true;
                                match sock.send_to(&out_buf[..written], send_info.to) {
                                    Ok(_) => {}
                                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break,
                                    Err(_) => break,
                                }
                            }
                            Err(quiche::Error::Done) => break,
                            Err(_) => break,
                        }
                    }

                    if client.conn.is_closed() {
                        dead_keys.push(cid.clone());
                    }
                }

                for k in dead_keys.drain(..) {
                    clients.remove(&k);
                    odcid_to_scid.retain(|_, v| v != &k);
                }

                if did_work {
                    idle_spins = 0;
                } else {
                    idle_spins += 1;
                    if clients.is_empty() {
                        thread::sleep(Duration::from_micros(500));
                    } else if idle_spins < 256 {
                        thread::yield_now();
                    } else {
                        thread::sleep(Duration::from_micros(100));
                    }
                }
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

    pub fn stats(&self) -> &H3ServerStats {
        &self.stats
    }
}

impl Drop for BenchH3Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

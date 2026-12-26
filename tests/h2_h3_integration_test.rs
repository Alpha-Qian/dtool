//! `dtool` HTTPS (BoringSSL)、自研 HTTP/2 与 `quiche` HTTP/3 端到端集成测试套件。
//!
//! 使用进程内动态签发的测试根 CA + 叶证书（含 `DNS:localhost` 与 `IP:127.0.0.1` SAN），
//! 全面验证：
//! 1. BoringSSL TLS + HTTP/1.1（ALPN `http/1.1`）：多连接 4KB 分段下载、未信任 CA 拒绝、自定义 CA 通过与 `-k` 跳过校验；
//! 2. 自研 HTTP/2（TLS ALPN `h2`）：单 TCP 连接多路复用多流 4KB 分段下载（>512KB 验证 `WINDOW_UPDATE`）、
//!    两阶段嗅探收缩流 1 触发 `RST_STREAM` 不断连、动态窃取与零缓冲池泄漏；
//! 3. 自研 HTTP/2 对端 `SETTINGS_MAX_CONCURRENT_STREAMS` 并发上限自动扩容多连接；
//! 4. 自研 HTTP/2 明文 `h2c` Prior Knowledge + `103 Early Hints` 跳过 + `PING ACK` + `HEADERS`+`CONTINUATION` + `END_STREAM` 未知长度流；
//! 5. 跨协议重定向（`http://` H1 `302` + `Set-Cookie` -> `https://` ALPN `h2`）与跨域 `Authorization` 头剥离；
//! 6. 基于 `quiche` 的 HTTP/3：单 QUIC 连接多路复用多流 4KB 分段下载、重定向/Cookie、无 `Content-Length` FIN 流；
//! 7. `HttpVersionPref::Http3` 自动回退至 TCP/TLS H2 vs `HttpVersionPref::Http3Only` 严格失败；
//! 8. 编译产物 `dtool` CLI 二进制端到端测试 `--http2 --cacert`、`--http3-only --cacert` 与 `-k`。

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use boring::asn1::Asn1Time;
use boring::bn::{BigNum, MsbOption};
use boring::ec::{EcGroup, EcKey};
use boring::hash::MessageDigest;
use boring::nid::Nid;
use boring::pkey::{PKey, Private};
use boring::ssl::{AlpnError, SslAcceptor, SslMethod};
use boring::x509::extension::{
    BasicConstraints, ExtendedKeyUsage, KeyUsage, SubjectAlternativeName,
};
use boring::x509::{X509, X509Builder, X509Name};
use dtool::transport::h2::frame::{
    CLIENT_PREFACE, FLAG_END_HEADERS, FRAME_CONTINUATION, FRAME_HEADER_LEN, FRAME_HEADERS, Frame,
    FrameHeader, SETTINGS_INITIAL_WINDOW_SIZE, SETTINGS_MAX_CONCURRENT_STREAMS, SettingParam,
    parse_frame, write_data_frame, write_headers_frames, write_ping_frame, write_settings_frame,
};
use dtool::transport::h2::hpack::{HpackDecoder, HpackEncoder};
use dtool::{
    ALIGN, Client, ConnectionMode, DownloadConfig, DownloadError, DownloadRequest, ErrorLog,
    HttpVersion, HttpVersionPref, TlsConfig,
};
use quiche::h3::NameValue;

// ───────────────────────── 通用辅助 ─────────────────────────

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

struct TempFileGuard(PathBuf);

impl TempFileGuard {
    fn new(name: &str) -> Self {
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "dtool_h2h3_{}_{}_{}",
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

struct TestPki {
    ca_pem: Vec<u8>,
    leaf_cert: X509,
    leaf_key: PKey<Private>,
    ca_file: TempFileGuard,
    cert_file: TempFileGuard,
    key_file: TempFileGuard,
}

impl TestPki {
    fn generate() -> Self {
        let group = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap();
        let ca_key = PKey::from_ec_key(EcKey::generate(&group).unwrap()).unwrap();

        let mut ca_name = X509Name::builder().unwrap();
        ca_name.append_entry_by_text("CN", "dtool-it-root-ca").unwrap();
        let ca_name = ca_name.build();

        let mut ca_builder = X509Builder::new().unwrap();
        ca_builder.set_version(2).unwrap();
        let mut serial = BigNum::new().unwrap();
        serial.rand(64, MsbOption::MAYBE_ZERO, false).unwrap();
        ca_builder
            .set_serial_number(&serial.to_asn1_integer().unwrap())
            .unwrap();
        ca_builder.set_subject_name(&ca_name).unwrap();
        ca_builder.set_issuer_name(&ca_name).unwrap();
        ca_builder.set_pubkey(&ca_key).unwrap();
        ca_builder
            .set_not_before(&Asn1Time::days_from_now(0).unwrap())
            .unwrap();
        ca_builder
            .set_not_after(&Asn1Time::days_from_now(30).unwrap())
            .unwrap();
        ca_builder
            .append_extension(&BasicConstraints::new().critical().ca().build().unwrap())
            .unwrap();
        ca_builder
            .append_extension(
                &KeyUsage::new()
                    .critical()
                    .key_cert_sign()
                    .crl_sign()
                    .build()
                    .unwrap(),
            )
            .unwrap();
        ca_builder.sign(&ca_key, MessageDigest::sha256()).unwrap();
        let ca_cert = ca_builder.build();
        let ca_pem = ca_cert.to_pem().unwrap();

        let leaf_key = PKey::from_ec_key(EcKey::generate(&group).unwrap()).unwrap();
        let mut leaf_name = X509Name::builder().unwrap();
        leaf_name.append_entry_by_text("CN", "localhost").unwrap();
        let leaf_name = leaf_name.build();

        let mut leaf_builder = X509Builder::new().unwrap();
        leaf_builder.set_version(2).unwrap();
        let mut leaf_serial = BigNum::new().unwrap();
        leaf_serial.rand(64, MsbOption::MAYBE_ZERO, false).unwrap();
        leaf_builder
            .set_serial_number(&leaf_serial.to_asn1_integer().unwrap())
            .unwrap();
        leaf_builder.set_subject_name(&leaf_name).unwrap();
        leaf_builder.set_issuer_name(&ca_name).unwrap();
        leaf_builder.set_pubkey(&leaf_key).unwrap();
        leaf_builder
            .set_not_before(&Asn1Time::days_from_now(0).unwrap())
            .unwrap();
        leaf_builder
            .set_not_after(&Asn1Time::days_from_now(30).unwrap())
            .unwrap();
        leaf_builder
            .append_extension(&BasicConstraints::new().build().unwrap())
            .unwrap();
        leaf_builder
            .append_extension(
                &KeyUsage::new()
                    .critical()
                    .digital_signature()
                    .key_encipherment()
                    .build()
                    .unwrap(),
            )
            .unwrap();
        leaf_builder
            .append_extension(&ExtendedKeyUsage::new().server_auth().build().unwrap())
            .unwrap();
        let san = {
            let ctx = leaf_builder.x509v3_context(Some(&ca_cert), None);
            SubjectAlternativeName::new()
                .dns("localhost")
                .ip("127.0.0.1")
                .build(&ctx)
                .unwrap()
        };
        leaf_builder.append_extension(&san).unwrap();
        leaf_builder.sign(&ca_key, MessageDigest::sha256()).unwrap();
        let leaf_cert = leaf_builder.build();

        let cert_pem = leaf_cert.to_pem().unwrap();
        let key_pem = leaf_key.private_key_to_pem_pkcs8().unwrap();

        let ca_file = TempFileGuard::new("ca.pem");
        let cert_file = TempFileGuard::new("cert.pem");
        let key_file = TempFileGuard::new("key.pem");
        std::fs::write(ca_file.path(), &ca_pem).unwrap();
        std::fs::write(cert_file.path(), &cert_pem).unwrap();
        std::fs::write(key_file.path(), &key_pem).unwrap();

        Self {
            ca_pem,
            leaf_cert,
            leaf_key,
            ca_file,
            cert_file,
            key_file,
        }
    }

    fn tls_config(&self) -> TlsConfig {
        TlsConfig::default()
            .with_system_root_certs(false)
            .with_extra_root_cert_pem(self.ca_pem.clone())
    }

    fn build_acceptor(&self, alpn_proto: &'static [u8]) -> SslAcceptor {
        let mut b = SslAcceptor::mozilla_intermediate_v5(SslMethod::tls()).unwrap();
        b.set_certificate(&self.leaf_cert).unwrap();
        b.set_private_key(&self.leaf_key).unwrap();
        b.set_alpn_select_callback(move |_ssl, client_protos| {
            let mut i = 0;
            while i < client_protos.len() {
                let len = client_protos[i] as usize;
                let proto = &client_protos[i + 1..i + 1 + len];
                if proto == alpn_proto {
                    return Ok(alpn_proto);
                }
                i += 1 + len;
            }
            Err(AlpnError::NOACK)
        });
        b.build()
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

// ───────────────────────── 测试服务端 1：HTTPS HTTP/1.1 ─────────────────────────

struct TestHttpsH1Server {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl TestHttpsH1Server {
    fn start(pki: &TestPki, payload: Arc<Vec<u8>>) -> Self {
        let acceptor = Arc::new(pki.build_acceptor(b"http/1.1"));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((tcp, _)) => {
                        let _ = tcp.set_nonblocking(false);
                        let acc = Arc::clone(&acceptor);
                        let data = Arc::clone(&payload);
                        thread::spawn(move || {
                            let Ok(mut tls) = acc.accept(tcp) else {
                                return;
                            };
                            let mut buf = Vec::with_capacity(1024);
                            let mut tmp = [0u8; 1024];
                            let req_head = loop {
                                let Ok(n) = tls.read(&mut tmp) else { return };
                                if n == 0 {
                                    return;
                                }
                                buf.extend_from_slice(&tmp[..n]);
                                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                    break String::from_utf8_lossy(&buf[..pos]).into_owned();
                                }
                            };
                            let mut range_hdr = None;
                            for line in req_head.lines().skip(1) {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("range")
                                {
                                    range_hdr = Some(v.trim().to_string());
                                }
                            }
                            if let Some(rv) = range_hdr {
                                let (s, e) = parse_range_header(&rv, data.len()).unwrap();
                                let slice = &data[s..=e];
                                let head = format!(
                                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nETag: \"https-h1-v1\"\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                                    slice.len(),
                                    s,
                                    e,
                                    data.len()
                                );
                                let _ = tls.write_all(head.as_bytes());
                                let _ = tls.write_all(slice);
                                let _ = tls.flush();
                            } else {
                                let head = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"https-h1-v1\"\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                                    data.len()
                                );
                                let _ = tls.write_all(head.as_bytes());
                                for chunk in data.chunks(8192) {
                                    if tls.write_all(chunk).is_err() {
                                        break;
                                    }
                                    thread::sleep(Duration::from_millis(2));
                                }
                                let _ = tls.flush();
                            }
                        });
                    }
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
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
}

impl Drop for TestHttpsH1Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

// ───────────────────────── 测试服务端 2：HTTP/2 (TLS h2 & 明文 h2c) ─────────────────────────

#[derive(Clone)]
struct H2ServerOptions {
    max_concurrent_streams: u32,
    send_ping_and_103_continuation: bool,
    omit_content_length: bool,
    required_cookie: Option<String>,
    forbid_authorization: bool,
    pace_full_stream_ms: u64,
}

impl Default for H2ServerOptions {
    fn default() -> Self {
        Self {
            max_concurrent_streams: 100,
            send_ping_and_103_continuation: false,
            omit_content_length: false,
            required_cookie: None,
            forbid_authorization: false,
            pace_full_stream_ms: 2,
        }
    }
}

#[derive(Default)]
struct H2ServerStats {
    tcp_accepts: AtomicUsize,
    rst_streams: AtomicUsize,
    window_updates: AtomicUsize,
    saw_ping_ack: AtomicBool,
    saw_forbidden_auth: AtomicBool,
    seen_ranges: Mutex<Vec<(usize, usize)>>,
    seen_headers: Mutex<Vec<Vec<(String, String)>>>,
}

struct TestH2Server {
    addr: SocketAddr,
    stats: Arc<H2ServerStats>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl TestH2Server {
    fn start(pki: Option<&TestPki>, payload: Arc<Vec<u8>>, opts: H2ServerOptions) -> Self {
        let acceptor = pki.map(|p| Arc::new(p.build_acceptor(b"h2")));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let stats = Arc::new(H2ServerStats::default());
        let stop = Arc::new(AtomicBool::new(false));
        let stats_bg = Arc::clone(&stats);
        let stop_bg = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((tcp, _)) => {
                        let _ = tcp.set_nonblocking(false);
                        let _ = tcp.set_nodelay(true);
                        let acc = acceptor.clone();
                        let data = Arc::clone(&payload);
                        let st = Arc::clone(&stats_bg);
                        let o = opts.clone();
                        let stop_conn = Arc::clone(&stop_bg);
                        thread::spawn(move || {
                            if let Some(acceptor) = acc {
                                let Ok(tls) = acceptor.accept(tcp) else {
                                    return;
                                };
                                st.tcp_accepts.fetch_add(1, Ordering::SeqCst);
                                let _ = tls.get_ref().set_read_timeout(Some(Duration::from_millis(2)));
                                serve_h2_connection(tls, data, st, o, stop_conn);
                            } else {
                                st.tcp_accepts.fetch_add(1, Ordering::SeqCst);
                                let _ = tcp.set_read_timeout(Some(Duration::from_millis(2)));
                                serve_h2_connection(tcp, data, st, o, stop_conn);
                            }
                        });
                    }
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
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
}

impl Drop for TestH2Server {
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
    is_full_stream: bool,
    last_sent: Instant,
}

fn read_exact_with_timeout<S: Read>(io: &mut S, dst: &mut [u8], stop: &AtomicBool) -> io::Result<bool> {
    let mut off = 0;
    while off < dst.len() {
        if stop.load(Ordering::Relaxed) {
            return Ok(false);
        }
        match io.read(&mut dst[off..]) {
            Ok(0) => return Ok(false),
            Ok(n) => off += n,
            Err(ref e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

fn serve_h2_connection<S: Read + Write>(
    mut io: S,
    payload: Arc<Vec<u8>>,
    stats: Arc<H2ServerStats>,
    opts: H2ServerOptions,
    stop: Arc<AtomicBool>,
) {
    let mut preface = [0u8; 24];
    if !matches!(read_exact_with_timeout(&mut io, &mut preface, &stop), Ok(true))
        || &preface != CLIENT_PREFACE
    {
        return;
    }

    let mut enc = HpackEncoder::default();
    let mut dec = HpackDecoder::default();
    let mut out = Vec::with_capacity(4096);

    // 立即发送服务端 SETTINGS
    write_settings_frame(
        &mut out,
        &[SettingParam {
            id: SETTINGS_MAX_CONCURRENT_STREAMS,
            value: opts.max_concurrent_streams,
        }],
        false,
    );
    if opts.send_ping_and_103_continuation {
        write_ping_frame(&mut out, *b"dtool-p!", false);
    }
    if io.write_all(&out).is_err() || io.flush().is_err() {
        return;
    }
    out.clear();

    let mut rx_buf: Vec<u8> = Vec::with_capacity(32 * 1024);
    let mut tmp = [0u8; 16 * 1024];
    let mut peer_conn_window: i64 = 65_535;
    let mut peer_init_stream_window: i64 = 65_535;
    let mut streams: HashMap<u32, ServerH2Stream> = HashMap::new();
    let mut collecting_headers: Option<(u32, Vec<u8>)> = None;

    while !stop.load(Ordering::Relaxed) {
        // 1. 读取网络入站字节（短超时不阻塞并发出站 DATA 发送）
        match io.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => rx_buf.extend_from_slice(&tmp[..n]),
            Err(ref e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {}
            Err(_) => break,
        }

        // 2. 解析全部完整入站帧
        let mut pos = 0usize;
        while rx_buf.len() - pos >= FRAME_HEADER_LEN {
            let hdr = FrameHeader::parse(rx_buf[pos..pos + 9].try_into().unwrap());
            let total = 9 + hdr.length as usize;
            if rx_buf.len() - pos < total {
                break;
            }
            let frame_payload = &rx_buf[pos + 9..pos + total];
            pos += total;

            let Ok(frame) = parse_frame(hdr, frame_payload) else {
                return;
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
                            }
                        }
                        write_settings_frame(&mut out, &[], true);
                    }
                }
                Frame::Ping { ack, opaque_data } => {
                    if ack {
                        if &opaque_data == b"dtool-p!" {
                            stats.saw_ping_ack.store(true, Ordering::SeqCst);
                        }
                    } else {
                        write_ping_frame(&mut out, opaque_data, true);
                    }
                }
                Frame::WindowUpdate {
                    stream_id,
                    increment,
                } => {
                    stats.window_updates.fetch_add(1, Ordering::SeqCst);
                    if stream_id == 0 {
                        peer_conn_window += increment as i64;
                    } else if let Some(st) = streams.get_mut(&stream_id) {
                        st.peer_window += increment as i64;
                    }
                }
                Frame::RstStream { stream_id, .. } => {
                    stats.rst_streams.fetch_add(1, Ordering::SeqCst);
                    streams.remove(&stream_id);
                }
                Frame::GoAway { .. } => return,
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
                            &mut out,
                            &mut streams,
                            peer_init_stream_window,
                            &payload,
                            &stats,
                            &opts,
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
                                &mut out,
                                &mut streams,
                                peer_init_stream_window,
                                &payload,
                                &stats,
                                &opts,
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

        // 3. 轮询所有活跃流发送 DATA 帧（严格遵守连接与流级窗口）
        let mut finished_sids = Vec::new();
        let mut sids: Vec<u32> = streams.keys().copied().collect();
        sids.sort_unstable();
        for sid in sids {
            if peer_conn_window <= 0 {
                break;
            }
            let Some(st) = streams.get_mut(&sid) else {
                continue;
            };
            if st.peer_window <= 0 {
                continue;
            }
            if st.is_full_stream
                && opts.pace_full_stream_ms > 0
                && st.last_sent.elapsed() < Duration::from_millis(opts.pace_full_stream_ms)
            {
                continue;
            }
            let rem = st.end_exclusive - st.pos;
            let budget = (peer_conn_window.min(st.peer_window) as usize).min(16 * 1024);
            let send_len = rem.min(budget);
            if send_len > 0 || rem == 0 {
                let slice = &payload[st.pos..st.pos + send_len];
                st.pos += send_len;
                let end_stream = st.pos >= st.end_exclusive;
                write_data_frame(&mut out, sid, slice, end_stream);
                peer_conn_window -= send_len as i64;
                st.peer_window -= send_len as i64;
                st.last_sent = Instant::now();
                if end_stream {
                    finished_sids.push(sid);
                }
            }
        }
        for sid in finished_sids {
            streams.remove(&sid);
        }

        if !out.is_empty() {
            if io.write_all(&out).is_err() || io.flush().is_err() {
                break;
            }
            out.clear();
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
    payload: &[u8],
    stats: &H2ServerStats,
    opts: &H2ServerOptions,
) {
    let Ok(hdrs) = dec.decode(block) else {
        return;
    };
    let mut range_val: Option<String> = None;
    let mut cookies: Vec<String> = Vec::new();
    let mut wire_list: Vec<(String, String)> = Vec::with_capacity(hdrs.len());
    for (k, v) in hdrs {
        let ks = String::from_utf8_lossy(&k).into_owned();
        let vs = String::from_utf8_lossy(&v).into_owned();
        wire_list.push((ks, vs));
        if k.eq_ignore_ascii_case(b"range") {
            range_val = String::from_utf8(v).ok();
        } else if k.eq_ignore_ascii_case(b"cookie") {
            if let Ok(c) = String::from_utf8(v) {
                cookies.push(c);
            }
        } else if k.eq_ignore_ascii_case(b"authorization") && opts.forbid_authorization {
            stats.saw_forbidden_auth.store(true, Ordering::SeqCst);
        }
    }
    stats.seen_headers.lock().unwrap().push(wire_list);
    let cookie_val = (!cookies.is_empty()).then(|| cookies.join("; "));

    if let Some(req_cookie) = &opts.required_cookie {
        let ok = cookie_val
            .as_deref()
            .is_some_and(|c| c.contains(req_cookie.as_str()));
        if !ok {
            let mut hb = Vec::new();
            enc.encode([(b":status".as_slice(), b"401".as_slice())], &mut hb);
            write_headers_frames(out, stream_id, &hb, true, 16_384);
            return;
        }
    }

    if opts.send_ping_and_103_continuation {
        let mut h103 = Vec::new();
        enc.encode(
            [
                (b":status".as_slice(), b"103".as_slice()),
                (b"link".as_slice(), b"</preload>; rel=preload".as_slice()),
            ],
            &mut h103,
        );
        write_headers_frames(out, stream_id, &h103, false, 16_384);
    }

    if let Some(rv) = range_val {
        let Some((start, end)) = parse_range_header(&rv, payload.len()) else {
            let mut hb = Vec::new();
            enc.encode([(b":status".as_slice(), b"416".as_slice())], &mut hb);
            write_headers_frames(out, stream_id, &hb, true, 16_384);
            return;
        };
        stats.seen_ranges.lock().unwrap().push((start, end));
        let seg_len = (end - start + 1).to_string();
        let cr = format!("bytes {start}-{end}/{}", payload.len());
        let mut hb = Vec::new();
        enc.encode(
            [
                (b":status".as_slice(), b"206".as_slice()),
                (b"content-length".as_slice(), seg_len.as_bytes()),
                (b"content-range".as_slice(), cr.as_bytes()),
                (b"etag".as_slice(), b"\"h2-v1\"".as_slice()),
                (b"accept-ranges".as_slice(), b"bytes".as_slice()),
            ],
            &mut hb,
        );
        write_headers_frames(out, stream_id, &hb, false, 16_384);
        streams.insert(
            stream_id,
            ServerH2Stream {
                pos: start,
                end_exclusive: end + 1,
                peer_window: peer_init_stream_window,
                is_full_stream: false,
                last_sent: Instant::now(),
            },
        );
    } else {
        let len_str = payload.len().to_string();
        let mut resp_hdrs: Vec<(&[u8], &[u8])> = vec![
            (b":status", b"200"),
            (b"etag", b"\"h2-v1\""),
            (b"accept-ranges", b"bytes"),
        ];
        if !opts.omit_content_length {
            resp_hdrs.push((b"content-length", len_str.as_bytes()));
        }
        if opts.send_ping_and_103_continuation {
            resp_hdrs.push((b"x-continuation-test", b"alpha-beta-gamma-delta"));
        }
        let mut hb = Vec::new();
        enc.encode(resp_hdrs, &mut hb);

        if opts.send_ping_and_103_continuation && hb.len() >= 4 {
            // 故意拆为 HEADERS + CONTINUATION 验证客户端组装能力
            let split = hb.len() / 2;
            FrameHeader {
                length: split as u32,
                frame_type: FRAME_HEADERS,
                flags: 0,
                stream_id,
            }
            .encode(out);
            out.extend_from_slice(&hb[..split]);
            FrameHeader {
                length: (hb.len() - split) as u32,
                frame_type: FRAME_CONTINUATION,
                flags: FLAG_END_HEADERS,
                stream_id,
            }
            .encode(out);
            out.extend_from_slice(&hb[split..]);
        } else {
            write_headers_frames(out, stream_id, &hb, false, 16_384);
        }

        streams.insert(
            stream_id,
            ServerH2Stream {
                pos: 0,
                end_exclusive: payload.len(),
                peer_window: peer_init_stream_window,
                is_full_stream: true,
                last_sent: Instant::now(),
            },
        );
    }
}

// ───────────────────────── 测试服务端 3：quiche HTTP/3 ─────────────────────────

struct H3ServerStats {
    quic_conns: AtomicUsize,
    seen_ranges: Mutex<Vec<(usize, usize)>>,
}

struct ServerH3Stream {
    pos: usize,
    end_exclusive: usize,
    is_full_stream: bool,
    last_sent: Instant,
}

struct ServerH3Client {
    conn: Box<quiche::Connection>,
    h3: Option<Box<quiche::h3::Connection>>,
    streams: HashMap<u64, ServerH3Stream>,
}

struct TestH3Server {
    addr: SocketAddr,
    stats: Arc<H3ServerStats>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl TestH3Server {
    fn start(pki: &TestPki, payload: Arc<Vec<u8>>) -> Self {
        let cert_path = pki.cert_file.path().to_str().unwrap().to_string();
        let key_path = pki.key_file.path().to_str().unwrap().to_string();

        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = sock.local_addr().unwrap();
        sock.set_read_timeout(Some(Duration::from_millis(2))).unwrap();

        let stats = Arc::new(H3ServerStats {
            quic_conns: AtomicUsize::new(0),
            seen_ranges: Mutex::new(Vec::new()),
        });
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
            qcfg.set_initial_max_data(32 * 1024 * 1024);
            qcfg.set_initial_max_stream_data_bidi_local(4 * 1024 * 1024);
            qcfg.set_initial_max_stream_data_bidi_remote(4 * 1024 * 1024);
            qcfg.set_initial_max_stream_data_uni(1024 * 1024);
            qcfg.set_initial_max_streams_bidi(128);
            qcfg.set_initial_max_streams_uni(16);
            qcfg.set_disable_active_migration(true);

            let h3_cfg = quiche::h3::Config::new().unwrap();
            let mut clients: HashMap<Vec<u8>, ServerH3Client> = HashMap::new();
            let mut odcid_to_scid: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
            let mut in_buf = vec![0u8; 65_535];
            let mut out_buf = vec![0u8; 1350];

            while !stop_bg.load(Ordering::Relaxed) {
                // 1. 接收并分发入站 UDP 包
                for _ in 0..32 {
                    match sock.recv_from(&mut in_buf) {
                        Ok((len, from)) => {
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
                                let conn = Box::new(
                                    quiche::accept(&scid, None, addr, from, &mut qcfg).unwrap(),
                                );
                                stats_bg.quic_conns.fetch_add(1, Ordering::SeqCst);
                                let scid_vec = scid_bytes.to_vec();
                                odcid_to_scid.insert(dcid, scid_vec.clone());
                                clients.insert(
                                    scid_vec.clone(),
                                    ServerH3Client {
                                        conn,
                                        h3: None,
                                        streams: HashMap::new(),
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
                                || e.kind() == io::ErrorKind::TimedOut
                                || e.kind() == io::ErrorKind::ConnectionReset =>
                        {
                            break;
                        }
                        Err(_) => break,
                    }
                }

                // 2. 驱动所有活跃 QUIC/H3 客户端事件与响应体发送
                let mut dead_keys = Vec::new();
                for (cid, client) in clients.iter_mut() {
                    if client.conn.timeout() == Some(Duration::ZERO) {
                        client.conn.on_timeout();
                    }
                    if client.conn.is_established() && client.h3.is_none() {
                        client.h3 = Some(Box::new(
                            quiche::h3::Connection::with_transport(&mut client.conn, &h3_cfg)
                                .unwrap(),
                        ));
                    }

                    if let Some(h3) = client.h3.as_mut() {
                        loop {
                            match h3.poll(&mut client.conn) {
                                Ok((stream_id, quiche::h3::Event::Headers { list, .. })) => {
                                    let mut path = String::from("/");
                                    let mut range_val: Option<String> = None;
                                    let mut cookie_val: Option<String> = None;
                                    for h in list {
                                        if h.name() == b":path" {
                                            path = String::from_utf8_lossy(h.value()).into_owned();
                                        } else if h.name().eq_ignore_ascii_case(b"range") {
                                            range_val =
                                                Some(String::from_utf8_lossy(h.value()).into_owned());
                                        } else if h.name().eq_ignore_ascii_case(b"cookie") {
                                            cookie_val =
                                                Some(String::from_utf8_lossy(h.value()).into_owned());
                                        }
                                    }

                                    if path == "/jump" {
                                        let resp = vec![
                                            quiche::h3::Header::new(b":status", b"302"),
                                            quiche::h3::Header::new(b"location", b"/eof_stream"),
                                            quiche::h3::Header::new(
                                                b"set-cookie",
                                                b"quic_sid=ok77; Path=/",
                                            ),
                                        ];
                                        let _ = h3.send_response(
                                            &mut client.conn,
                                            stream_id,
                                            &resp,
                                            true,
                                        );
                                    } else if path == "/eof_stream" {
                                        let authed = cookie_val
                                            .as_deref()
                                            .is_some_and(|c| c.contains("quic_sid=ok77"));
                                        if !authed {
                                            let resp = vec![quiche::h3::Header::new(
                                                b":status", b"401",
                                            )];
                                            let _ = h3.send_response(
                                                &mut client.conn,
                                                stream_id,
                                                &resp,
                                                true,
                                            );
                                        } else {
                                            // 故意不返回 content-length，靠 FIN 界定响应体末尾
                                            let resp = vec![quiche::h3::Header::new(
                                                b":status", b"200",
                                            )];
                                            let _ = h3.send_response(
                                                &mut client.conn,
                                                stream_id,
                                                &resp,
                                                false,
                                            );
                                            client.streams.insert(
                                                stream_id,
                                                ServerH3Stream {
                                                    pos: 0,
                                                    end_exclusive: payload.len(),
                                                    is_full_stream: false,
                                                    last_sent: Instant::now(),
                                                },
                                            );
                                        }
                                    } else if let Some(rv) = range_val {
                                        let (s, e) = parse_range_header(&rv, payload.len()).unwrap();
                                        stats_bg.seen_ranges.lock().unwrap().push((s, e));
                                        let seg_len = (e - s + 1).to_string();
                                        let cr = format!("bytes {s}-{e}/{}", payload.len());
                                        let resp = vec![
                                            quiche::h3::Header::new(b":status", b"206"),
                                            quiche::h3::Header::new(
                                                b"content-length",
                                                seg_len.as_bytes(),
                                            ),
                                            quiche::h3::Header::new(
                                                b"content-range",
                                                cr.as_bytes(),
                                            ),
                                            quiche::h3::Header::new(b"etag", b"\"h3-v1\""),
                                            quiche::h3::Header::new(b"accept-ranges", b"bytes"),
                                        ];
                                        let _ = h3.send_response(
                                            &mut client.conn,
                                            stream_id,
                                            &resp,
                                            false,
                                        );
                                        client.streams.insert(
                                            stream_id,
                                            ServerH3Stream {
                                                pos: s,
                                                end_exclusive: e + 1,
                                                is_full_stream: false,
                                                last_sent: Instant::now(),
                                            },
                                        );
                                    } else {
                                        let len_str = payload.len().to_string();
                                        let resp = vec![
                                            quiche::h3::Header::new(b":status", b"200"),
                                            quiche::h3::Header::new(
                                                b"content-length",
                                                len_str.as_bytes(),
                                            ),
                                            quiche::h3::Header::new(b"etag", b"\"h3-v1\""),
                                            quiche::h3::Header::new(b"accept-ranges", b"bytes"),
                                        ];
                                        let _ = h3.send_response(
                                            &mut client.conn,
                                            stream_id,
                                            &resp,
                                            false,
                                        );
                                        client.streams.insert(
                                            stream_id,
                                            ServerH3Stream {
                                                pos: 0,
                                                end_exclusive: payload.len(),
                                                is_full_stream: true,
                                                last_sent: Instant::now(),
                                            },
                                        );
                                    }
                                }
                                Ok((stream_id, quiche::h3::Event::Reset(_))) => {
                                    client.streams.remove(&stream_id);
                                }
                                Ok(_) => {}
                                Err(quiche::h3::Error::Done) => break,
                                Err(_) => break,
                            }
                        }

                        // 轮询发送各流响应体数据
                        let mut done_streams = Vec::new();
                        let sids: Vec<u64> = client.streams.keys().copied().collect();
                        for sid in sids {
                            let Some(st) = client.streams.get_mut(&sid) else {
                                continue;
                            };
                            if st.is_full_stream
                                && st.last_sent.elapsed() < Duration::from_millis(2)
                            {
                                continue;
                            }
                            let chunk_end = (st.pos + 16 * 1024).min(st.end_exclusive);
                            let fin = chunk_end >= st.end_exclusive;
                            match h3.send_body(
                                &mut client.conn,
                                sid,
                                &payload[st.pos..chunk_end],
                                fin,
                            ) {
                                Ok(written) => {
                                    st.pos += written;
                                    st.last_sent = Instant::now();
                                    if st.pos >= st.end_exclusive {
                                        done_streams.push(sid);
                                    }
                                }
                                Err(quiche::h3::Error::Done) => {}
                                Err(_) => {
                                    // 对端发送了 STOP_SENDING（例如两阶段嗅探收缩流 0）
                                    done_streams.push(sid);
                                }
                            }
                        }
                        for sid in done_streams {
                            client.streams.remove(&sid);
                        }
                    }

                    // 刷出所有待发送 QUIC UDP 包
                    loop {
                        match client.conn.send(&mut out_buf) {
                            Ok((written, send_info)) => {
                                let _ = sock.send_to(&out_buf[..written], send_info.to);
                            }
                            Err(quiche::Error::Done) => break,
                            Err(_) => break,
                        }
                    }

                    if client.conn.is_closed() {
                        dead_keys.push(cid.clone());
                    }
                }
                for k in dead_keys {
                    clients.remove(&k);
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
}

impl Drop for TestH3Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

// ───────────────────────── 集成测试用例 ─────────────────────────

#[compio::test]
async fn test_https_http11_tls_verification_and_multi_range() {
    let pki = TestPki::generate();
    let payload = Arc::new(make_payload(300 * 1024 + 777, 2001));
    let srv = TestHttpsH1Server::start(&pki, Arc::clone(&payload));
    let url_ip = format!("https://{}/big.bin", srv.addr);
    let url_host = format!("https://localhost:{}/big.bin", srv.addr.port());

    // 1. 未配置自定义 CA 且禁用系统根证书库时必须拒绝自签名证书
    let out_fail = TempFileGuard::new("https_h1_fail.bin");
    let (client_untrusted, writer_untrusted) = Client::with_config(DownloadConfig {
        tls: TlsConfig::default().with_system_root_certs(false),
        max_retries: 0,
        ..Default::default()
    });
    let err = client_untrusted
        .run_with_writer(
            writer_untrusted,
            client_untrusted.download_to_path(&url_ip, out_fail.path()),
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("TLS"),
        "未信任证书应触发 TLS 握手失败，实际错误: {err}"
    );

    // 2. 注入自定义 CA 后，IP SAN 校验通过并按 HTTP/1.1 多流 4KB 分段完成下载
    let out_ok = TempFileGuard::new("https_h1_ok.bin");
    let (client_ok, writer_ok) = Client::with_config(DownloadConfig {
        max_connections: 4,
        buffer_size: 16 * 1024,
        pool_initial_buffers: 8,
        suggest_flush_size: 32 * 1024,
        min_segment_size: 16 * 1024,
        tls: pki.tls_config(),
        ..Default::default()
    });
    let report = client_ok
        .run_with_writer(
            writer_ok,
            client_ok.download_to_path(&url_ip, out_ok.path()),
        )
        .await
        .unwrap();
    assert_eq!(report.http_version, HttpVersion::Http11);
    assert!(matches!(report.mode, ConnectionMode::MutiConnect(n) if n >= 2));
    assert_eq!(std::fs::read(out_ok.path()).unwrap(), *payload);
    assert!(client_ok.pool_idle_buffers() >= 8);
    assert!(
        client_ok.pool_aligned_idle_pages() >= 1,
        "HTTPS HTTP/1.1 多流下载应直写 MemPool 4KB 对齐页走 Direct I/O 并归还"
    );

    // 3. 开启 danger_accept_invalid_certs（无需 CA）访问 localhost 成功
    let out_insecure = TempFileGuard::new("https_h1_insecure.bin");
    let (client_ins, writer_ins) = Client::with_config(DownloadConfig {
        max_connections: 2,
        tls: TlsConfig::default().with_danger_accept_invalid_certs(true),
        ..Default::default()
    });
    let rep_ins = client_ins
        .run_with_writer(
            writer_ins,
            client_ins.download_to_path(&url_host, out_insecure.path()),
        )
        .await
        .unwrap();
    assert_eq!(rep_ins.http_version, HttpVersion::Http11);
    assert_eq!(std::fs::read(out_insecure.path()).unwrap(), *payload);
    assert!(
        client_ins.pool_aligned_idle_pages() >= 1,
        "HTTPS HTTP/1.1 下载应使用并归还 MemPool 4KB 对齐页"
    );
}

#[compio::test]
async fn test_h2_single_connection_multiplexed_4k_range_rst_stream_and_window_update() {
    let pki = TestPki::generate();
    // 600KB + 1337B（远超默认 65,535 流控窗口，验证连接级/流级 WINDOW_UPDATE 与非对齐尾块）
    let payload = Arc::new(make_payload(600 * 1024 + 1337, 2002));
    let srv = TestH2Server::start(Some(&pki), Arc::clone(&payload), H2ServerOptions::default());

    let out = TempFileGuard::new("h2_mux.bin");
    let (client, writer) = Client::with_config(DownloadConfig {
        max_connections: 4,
        buffer_size: 16 * 1024,
        pool_initial_buffers: 8,
        suggest_flush_size: 32 * 1024,
        min_segment_size: 64 * 1024,
        http_version: HttpVersionPref::Auto,
        tls: pki.tls_config(),
        ..Default::default()
    });

    let report = client
        .run_with_writer(
            writer,
            client.download_to_path(&format!("https://{}/big.bin", srv.addr), out.path()),
        )
        .await
        .unwrap();

    assert_eq!(report.http_version, HttpVersion::Http2);
    assert!(
        matches!(report.mode, ConnectionMode::MutiConnect(n) if n >= 2),
        "期望切入多流分段下载，实际模式: {:?}",
        report.mode
    );
    assert_eq!(
        srv.stats.tcp_accepts.load(Ordering::SeqCst),
        1,
        "所有 HTTP/2 并发 Range 流必须多路复用同一条 TLS+TCP 连接"
    );
    assert!(
        srv.stats.rst_streams.load(Ordering::SeqCst) >= 1,
        "两阶段嗅探收缩流 1 必须发送 RST_STREAM(CANCEL) 而不断连"
    );
    assert!(
        srv.stats.window_updates.load(Ordering::SeqCst) >= 1,
        "应发出连接/流级 WINDOW_UPDATE 维持大文件高吞吐流控"
    );

    let ranges = srv.stats.seen_ranges.lock().unwrap();
    assert!(!ranges.is_empty());
    for &(s, e) in ranges.iter() {
        assert_eq!(s as u64 % ALIGN, 0, "Range 起点必须 4KB 对齐");
        if e + 1 != payload.len() {
            assert_eq!((e + 1) as u64 % ALIGN, 0, "非尾段结束偏移必须 4KB 对齐");
        }
    }

    assert_eq!(std::fs::read(out.path()).unwrap(), *payload);
    assert!(client.pool_idle_buffers() >= 8, "内存池缓冲区应无泄漏");
    assert!(
        client.pool_aligned_idle_pages() >= 1,
        "HTTP/2 零拷贝路径应复用并完整归还 MemPool 中的 4KB 地址对齐页"
    );
}

#[compio::test]
async fn test_h2_scales_multiple_connections_on_max_concurrent_streams_limit() {
    let pki = TestPki::generate();
    let payload = Arc::new(make_payload(512 * 1024 + 333, 2003));
    let srv = TestH2Server::start(
        Some(&pki),
        Arc::clone(&payload),
        H2ServerOptions {
            max_concurrent_streams: 2,
            pace_full_stream_ms: 4,
            ..Default::default()
        },
    );

    let out = TempFileGuard::new("h2_scale.bin");
    let (client, writer) = Client::with_config(DownloadConfig {
        max_connections: 4,
        buffer_size: 16 * 1024,
        min_segment_size: 64 * 1024,
        http_version: HttpVersionPref::Http2,
        tls: pki.tls_config(),
        ..Default::default()
    });

    let report = client
        .run_with_writer(
            writer,
            client.download_to_path(&format!("https://{}/scaled.bin", srv.addr), out.path()),
        )
        .await
        .unwrap();

    assert_eq!(report.http_version, HttpVersion::Http2);
    assert!(
        srv.stats.tcp_accepts.load(Ordering::SeqCst) >= 2,
        "当对端 MAX_CONCURRENT_STREAMS=2 而客户端并发 4 流时，应自动扩容至 >=2 条 H2 连接"
    );
    assert_eq!(std::fs::read(out.path()).unwrap(), *payload);
    assert!(
        client.pool_aligned_idle_pages() >= 1,
        "HTTP/2 h2c 未知长度 END_STREAM 流完成后应完整归还 MemPool 中的 4KB 地址对齐页"
    );
}

#[compio::test]
async fn test_h2_max_tcp_connections_spreads_and_strictly_caps_tcp_connections() {
    let pki = TestPki::generate();
    let payload = Arc::new(make_payload(768 * 1024 + 513, 2006));

    // 场景 1：服务端单连允许 100 并发流，客户端开启 6 流并配置 h2_max_tcp_connections = Some(3)
    // 应主动铺开至 3 条独立 TCP+H2 连接，并将超出流复用在已有连接上，严格不超过 3 条 TCP 连接
    let srv_spread = TestH2Server::start(
        Some(&pki),
        Arc::clone(&payload),
        H2ServerOptions {
            max_concurrent_streams: 100,
            pace_full_stream_ms: 4,
            ..Default::default()
        },
    );
    let out_spread = TempFileGuard::new("h2_max_tcp_spread.bin");
    let (client_spread, writer_spread) = Client::with_config(DownloadConfig {
        max_connections: 6,
        buffer_size: 16 * 1024,
        pool_initial_buffers: 12,
        suggest_flush_size: 32 * 1024,
        min_segment_size: 64 * 1024,
        http_version: HttpVersionPref::Http2,
        h2_max_tcp_connections: Some(3),
        tls: pki.tls_config(),
        ..Default::default()
    });
    let rep_spread = client_spread
        .run_with_writer(
            writer_spread,
            client_spread.download_to_path(
                &format!("https://{}/spread.bin", srv_spread.addr),
                out_spread.path(),
            ),
        )
        .await
        .unwrap();
    assert_eq!(rep_spread.http_version, HttpVersion::Http2);
    assert!(matches!(rep_spread.mode, ConnectionMode::MutiConnect(n) if n >= 3));
    assert_eq!(
        srv_spread.stats.tcp_accepts.load(Ordering::SeqCst),
        3,
        "配置 h2_max_tcp_connections=Some(3) 且并发 6 流时，应精确建立 3 条 TCP 连接"
    );
    assert_eq!(std::fs::read(out_spread.path()).unwrap(), *payload);
    assert!(client_spread.pool_idle_buffers() >= 12, "内存池缓冲区应无泄漏");
    assert!(
        client_spread.pool_aligned_idle_pages() >= 1,
        "HTTP/2 多连接下载完成后应完整归还 MemPool 中的 4KB 地址对齐页"
    );

    // 场景 2：硬上限验证——服务端单连仅允许 2 并发流，客户端并发 4 流但显式通过请求级覆盖限制为 1 条 TCP 连接
    // 绝不新建第 2 条 TCP 连接，而是等待流槽释放平滑完成全部 4 段下载
    let srv_cap = TestH2Server::start(
        Some(&pki),
        Arc::clone(&payload),
        H2ServerOptions {
            max_concurrent_streams: 2,
            pace_full_stream_ms: 4,
            ..Default::default()
        },
    );
    let out_cap = TempFileGuard::new("h2_max_tcp_cap1.bin");
    let (client_cap, writer_cap) = Client::with_config(DownloadConfig {
        max_connections: 4,
        buffer_size: 16 * 1024,
        pool_initial_buffers: 8,
        min_segment_size: 64 * 1024,
        http_version: HttpVersionPref::Http2,
        tls: pki.tls_config(),
        ..Default::default()
    });
    let req_cap = DownloadRequest::to_file(
        &format!("https://{}/capped.bin", srv_cap.addr),
        out_cap.path(),
    )
    .unwrap()
    .with_h2_max_tcp_connections(1);
    let rep_cap = client_cap
        .run_with_writer(writer_cap, client_cap.download_request(req_cap))
        .await
        .unwrap();
    assert_eq!(rep_cap.http_version, HttpVersion::Http2);
    assert_eq!(
        srv_cap.stats.tcp_accepts.load(Ordering::SeqCst),
        1,
        "显式限制 h2_max_tcp_connections=1 时，即使对端并发流上限为 2 也绝不得新建第 2 条 TCP 连接"
    );
    assert_eq!(std::fs::read(out_cap.path()).unwrap(), *payload);
    assert!(client_cap.pool_idle_buffers() >= 8, "内存池缓冲区应无泄漏");
}

#[compio::test]
async fn test_h2c_prior_knowledge_103_ping_continuation_and_eof_stream() {
    let payload = Arc::new(make_payload(180 * 1024 + 555, 2004));
    let srv = TestH2Server::start(
        None,
        Arc::clone(&payload),
        H2ServerOptions {
            send_ping_and_103_continuation: true,
            omit_content_length: true,
            pace_full_stream_ms: 0,
            ..Default::default()
        },
    );

    let out = TempFileGuard::new("h2c_eof.bin");
    let (client, writer) = Client::with_config(DownloadConfig {
        max_connections: 4,
        buffer_size: 16 * 1024,
        http_version: HttpVersionPref::Http2,
        ..Default::default()
    });

    let report = client
        .run_with_writer(
            writer,
            client.download_to_path(&format!("http://{}/stream", srv.addr), out.path()),
        )
        .await
        .unwrap();

    assert_eq!(report.http_version, HttpVersion::Http2);
    assert_eq!(report.mode, ConnectionMode::SingleConnect);
    assert!(
        srv.stats.saw_ping_ack.load(Ordering::SeqCst),
        "自研 H2 客户端必须自动回送 PING ACK"
    );
    assert_eq!(std::fs::read(out.path()).unwrap(), *payload);
    assert!(
        client.pool_aligned_idle_pages() >= 1,
        "HTTP/2 h2c 未知长度 END_STREAM 流完成后应完整归还 MemPool 中的 4KB 地址对齐页"
    );
}

#[compio::test]
async fn test_cross_protocol_redirect_h1_to_h2_with_cookie_and_auth_strip() {
    let pki = TestPki::generate();
    let payload = Arc::new(make_payload(256 * 1024 + 444, 2005));

    // 目标站：HTTPS ALPN h2（不同端口 = 跨域）
    let h2_srv = TestH2Server::start(
        Some(&pki),
        Arc::clone(&payload),
        H2ServerOptions {
            required_cookie: Some("h2tok=xyz".to_string()),
            forbid_authorization: true,
            pace_full_stream_ms: 2,
            ..Default::default()
        },
    );
    let h2_target = format!("https://{}/protected.bin", h2_srv.addr);

    // 源站：明文 HTTP/1.1，校验 Authorization 并下发 Set-Cookie + 302 跨域跳转到 h2_srv
    let h1_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let h1_addr = h1_listener.local_addr().unwrap();
    let h1_saw_auth = Arc::new(AtomicBool::new(false));
    let auth_flag = Arc::clone(&h1_saw_auth);
    let h1_thread = thread::spawn(move || {
        if let Ok((mut s, _)) = h1_listener.accept() {
            let mut buf = [0u8; 2048];
            let n = s.read(&mut buf).unwrap_or(0);
            let txt = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
            if txt.contains("authorization: bearer origin-secret") {
                auth_flag.store(true, Ordering::SeqCst);
            }
            let resp = format!(
                "HTTP/1.1 302 Found\r\nLocation: {h2_target}\r\nSet-Cookie: h2tok=xyz; Path=/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = s.write_all(resp.as_bytes());
        }
    });

    let out = TempFileGuard::new("h1_to_h2_redirect.bin");
    let (client, writer) = Client::with_config(DownloadConfig {
        max_connections: 4,
        buffer_size: 16 * 1024,
        min_segment_size: 32 * 1024,
        http_version: HttpVersionPref::Auto,
        tls: pki.tls_config(),
        ..Default::default()
    });
    let req = DownloadRequest::to_file(&format!("http://{h1_addr}/start"), out.path())
        .unwrap()
        .with_header(
            http::header::AUTHORIZATION,
            http::header::HeaderValue::from_static("Bearer origin-secret"),
        );

    let report = client
        .run_with_writer(writer, client.download_request(req))
        .await
        .unwrap();
    h1_thread.join().unwrap();

    assert!(h1_saw_auth.load(Ordering::SeqCst), "源站必须收到原始 Authorization");
    assert!(
        !h2_srv.stats.saw_forbidden_auth.load(Ordering::SeqCst),
        "跨域跳转到 H2 站点后绝不得透传原站 Authorization"
    );
    assert_eq!(report.http_version, HttpVersion::Http2);
    assert_eq!(std::fs::read(out.path()).unwrap(), *payload);
    assert!(
        client.pool_aligned_idle_pages() >= 1,
        "HTTP/2 h2c 未知长度 END_STREAM 流完成后应完整归还 MemPool 中的 4KB 地址对齐页"
    );
}

#[compio::test]
async fn test_h3_single_quic_connection_multiplexed_4k_range_download() {
    let pki = TestPki::generate();
    let payload = Arc::new(make_payload(512 * 1024 + 987, 3001));
    let srv = TestH3Server::start(&pki, Arc::clone(&payload));

    let out = TempFileGuard::new("h3_mux.bin");
    let (client, writer) = Client::with_config(DownloadConfig {
        max_connections: 4,
        buffer_size: 16 * 1024,
        pool_initial_buffers: 8,
        suggest_flush_size: 32 * 1024,
        min_segment_size: 64 * 1024,
        http_version: HttpVersionPref::Http3Only,
        tls: pki.tls_config(),
        ..Default::default()
    });

    let report = client
        .run_with_writer(
            writer,
            client.download_to_path(&format!("https://{}/big.bin", srv.addr), out.path()),
        )
        .await
        .unwrap();

    assert_eq!(report.http_version, HttpVersion::Http3);
    assert!(
        matches!(report.mode, ConnectionMode::MutiConnect(n) if n >= 2),
        "期望 HTTP/3 切入多流分段下载，实际模式: {:?}",
        report.mode
    );
    assert_eq!(
        srv.stats.quic_conns.load(Ordering::SeqCst),
        1,
        "所有 HTTP/3 并发 Range 流必须多路复用同一条 QUIC 连接"
    );
    let ranges = srv.stats.seen_ranges.lock().unwrap();
    assert!(!ranges.is_empty());
    for &(s, e) in ranges.iter() {
        assert_eq!(s as u64 % ALIGN, 0, "HTTP/3 Range 起点必须 4KB 对齐");
        if e + 1 != payload.len() {
            assert_eq!((e + 1) as u64 % ALIGN, 0, "HTTP/3 非尾段结束偏移必须 4KB 对齐");
        }
    }
    assert_eq!(std::fs::read(out.path()).unwrap(), *payload);
    assert!(client.pool_idle_buffers() >= 8, "HTTP/3 下载完成后内存池应零泄漏");
    assert!(
        client.pool_aligned_idle_pages() >= 1,
        "HTTP/3 零拷贝路径应复用并完整归还 MemPool 中的 4KB 地址对齐页"
    );
}

#[compio::test]
async fn test_h3_redirect_cookie_and_unknown_length_fin_stream() {
    let pki = TestPki::generate();
    let payload = Arc::new(make_payload(160 * 1024 + 123, 3002));
    let srv = TestH3Server::start(&pki, Arc::clone(&payload));

    let out = TempFileGuard::new("h3_redirect_fin.bin");
    let (client, writer) = Client::with_config(DownloadConfig {
        max_connections: 4,
        buffer_size: 16 * 1024,
        http_version: HttpVersionPref::Http3Only,
        tls: pki.tls_config(),
        ..Default::default()
    });

    let report = client
        .run_with_writer(
            writer,
            client.download_to_path(&format!("https://{}/jump", srv.addr), out.path()),
        )
        .await
        .unwrap();

    assert_eq!(report.http_version, HttpVersion::Http3);
    assert_eq!(report.final_url.path(), "/eof_stream");
    assert_eq!(report.mode, ConnectionMode::SingleConnect);
    assert_eq!(std::fs::read(out.path()).unwrap(), *payload);
    assert!(
        client.pool_aligned_idle_pages() >= 1,
        "HTTP/3 未知长度 FIN 流完成后应完整归还 MemPool 中的 4KB 地址对齐页"
    );
}

#[compio::test]
async fn test_h3_fallback_to_h2_vs_h3_only_strict_failure() {
    let pki = TestPki::generate();
    let payload = Arc::new(make_payload(128 * 1024 + 55, 3003));
    // 仅启动 TCP+TLS H2 服务端（该端口上没有任何 UDP/QUIC 服务）
    let h2_only_srv = TestH2Server::start(Some(&pki), Arc::clone(&payload), H2ServerOptions::default());
    let target_url = format!("https://{}/fallback.bin", h2_only_srv.addr);

    // 1. Http3Only 必须严格失败
    let out_strict = TempFileGuard::new("h3_strict_fail.bin");
    let (client_strict, writer_strict) = Client::with_config(DownloadConfig {
        connect_timeout: Some(Duration::from_millis(600)),
        max_retries: 0,
        http_version: HttpVersionPref::Http3Only,
        tls: pki.tls_config(),
        ..Default::default()
    });
    assert!(
        client_strict
            .run_with_writer(
                writer_strict,
                client_strict.download_to_path(&target_url, out_strict.path()),
            )
            .await
            .is_err(),
        "Http3Only 在无 UDP QUIC 服务时必须直接报错"
    );

    // 2. Http3 优先模式：记录内部回退错误并平滑回退至 TCP+TLS HTTP/2 完成下载
    let out_fb = TempFileGuard::new("h3_fallback_ok.bin");
    let (client_fb, writer_fb) = Client::with_config(DownloadConfig {
        max_connections: 4,
        connect_timeout: Some(Duration::from_secs(3)),
        http_version: HttpVersionPref::Http3,
        tls: pki.tls_config(),
        ..Default::default()
    });
    let req = DownloadRequest::to_file(&target_url, out_fb.path()).unwrap();
    let mut err_log = ErrorLog::<DownloadError>::new();
    let report = client_fb
        .run_with_writer(
            writer_fb,
            client_fb.download_request_with_hook(req, &mut err_log),
        )
        .await
        .unwrap();

    assert_eq!(report.http_version, HttpVersion::Http2);
    assert!(
        !err_log.is_empty(),
        "HTTP/3 回退至 HTTP/2 时应在 ErrorHook 中记录内部回退原因"
    );
    assert_eq!(std::fs::read(out_fb.path()).unwrap(), *payload);
}

#[compio::test]
async fn test_cli_binary_http2_http3_cacert_and_insecure() {
    let pki = TestPki::generate();
    let payload_h2 = Arc::new(make_payload(192 * 1024 + 88, 4001));
    let payload_h3 = Arc::new(make_payload(192 * 1024 + 99, 4002));

    let h2_srv = TestH2Server::start(Some(&pki), Arc::clone(&payload_h2), H2ServerOptions::default());
    let h3_srv = TestH3Server::start(&pki, Arc::clone(&payload_h3));
    let bin = env!("CARGO_BIN_EXE_dtool");

    // 1. CLI --http2 --cacert (先验证 -n 1 再验证 -n 4)
    let out_h2_1 = TempFileGuard::new("cli_h2_1.bin");
    let st_h2_1 = Command::new(bin)
        .args([
            &format!("https://{}/cli_h2.bin", h2_srv.addr),
            "-o",
            out_h2_1.path().to_str().unwrap(),
            "-n",
            "1",
            "--http2",
            "--cacert",
            pki.ca_file.path().to_str().unwrap(),
            "-q",
        ])
        .status()
        .expect("启动 dtool CLI (--http2 -n 1) 失败");
    assert!(st_h2_1.success(), "CLI --http2 -n 1 返回非零状态: {st_h2_1}");

    let out_h2 = TempFileGuard::new("cli_h2.bin");
    let st_h2 = Command::new(bin)
        .args([
            &format!("https://{}/cli_h2.bin", h2_srv.addr),
            "-o",
            out_h2.path().to_str().unwrap(),
            "-n",
            "4",
            "--http2",
            "--h2-max-tcp-connections",
            "2",
            "--cacert",
            pki.ca_file.path().to_str().unwrap(),
            "-q",
        ])
        .status()
        .expect("启动 dtool CLI (--http2) 失败");
    assert!(st_h2.success(), "CLI --http2 返回非零状态: {st_h2}");
    assert_eq!(std::fs::read(out_h2.path()).unwrap(), *payload_h2);

    // 2. CLI --http3-only --cacert
    let out_h3 = TempFileGuard::new("cli_h3.bin");
    let st_h3 = Command::new(bin)
        .args([
            &format!("https://{}/cli_h3.bin", h3_srv.addr),
            "-o",
            out_h3.path().to_str().unwrap(),
            "-n",
            "4",
            "--http3-only",
            "--cacert",
            pki.ca_file.path().to_str().unwrap(),
            "-q",
        ])
        .status()
        .expect("启动 dtool CLI (--http3-only) 失败");
    assert!(st_h3.success(), "CLI --http3-only 返回非零状态: {st_h3}");
    assert_eq!(std::fs::read(out_h3.path()).unwrap(), *payload_h3);

    // 3. CLI --http2 -k (跳过证书校验)
    let out_ins = TempFileGuard::new("cli_h2_k.bin");
    let st_ins = Command::new(bin)
        .args([
            &format!("https://{}/cli_k.bin", h2_srv.addr),
            "-o",
            out_ins.path().to_str().unwrap(),
            "--http2",
            "-k",
            "-q",
        ])
        .status()
        .expect("启动 dtool CLI (-k) 失败");
    assert!(st_ins.success(), "CLI --http2 -k 返回非零状态: {st_ins}");
    assert_eq!(std::fs::read(out_ins.path()).unwrap(), *payload_h2);
}

#[compio::test]
async fn test_h2_header_plan_pseudo_order_slot_order_and_cookie_split() {
    use dtool::headers_dsl::dsl::{custom, inner};
    use dtool::{CookieJar, DefaultConnector, HeaderPlan, InnerHeader, MemoryCookieJar, Proto, Pseudo, SystemDns};

    let pki = TestPki::generate();
    let payload = Arc::new(make_payload(64 * 1024 + 123, 4242));
    let h2_srv = TestH2Server::start(
        Some(&pki),
        Arc::clone(&payload),
        H2ServerOptions {
            pace_full_stream_ms: 0,
            ..Default::default()
        },
    );

    let url = format!("https://{}/dsl_h2.bin", h2_srv.addr);
    let uri: http::Uri = url.parse().unwrap();
    let mut jar = MemoryCookieJar::new();
    jar.set_cookie(&uri, b"sid=h2a; Path=/").unwrap();
    jar.set_cookie(&uri, b"theme=dark; Path=/").unwrap();

    let plan = HeaderPlan::builder()
        .pseudo_order([
            Pseudo::Method,
            Pseudo::Path,
            Pseudo::Authority,
            Pseudo::Scheme,
        ])
        .slots([
            inner(InnerHeader::Host),
            custom("X-H1-Only", "skip-in-h2").only(Proto::H11),
            custom("sec-ch-ua", "\"Chromium\";v=\"131\""),
            inner(InnerHeader::UserAgent),
            custom("Accept", "*/*"),
            inner(InnerHeader::Cookie),
            custom("Priority", "u=1, i").only(Proto::H2_H3),
            inner(InnerHeader::RemainingInner),
        ])
        .build();

    let config = DownloadConfig {
        max_connections: 1,
        buffer_size: 16 * 1024,
        http_version: HttpVersionPref::Http2,
        user_agent: Some("H2DslUA/1.0".to_string()),
        tls: pki.tls_config(),
        ..Default::default()
    };

    let (client, writer) = Client::with_transport(SystemDns, DefaultConnector::new(), jar, config);
    let out = TempFileGuard::new("h2_header_plan.bin");
    let report = client
        .run_with_writer(
            writer,
            client.download_to_path_with_headers(&url, out.path(), plan),
        )
        .await
        .unwrap();

    assert_eq!(report.http_version, HttpVersion::Http2);
    assert_eq!(std::fs::read(out.path()).unwrap(), *payload);

    let seen = h2_srv.stats.seen_headers.lock().unwrap();
    assert_eq!(seen.len(), 1);
    let names: Vec<&str> = seen[0].iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        names,
        vec![
            ":method",
            ":path",
            ":authority",
            ":scheme",
            "sec-ch-ua",
            "user-agent",
            "accept",
            "cookie",
            "cookie",
            "priority",
        ]
    );
    let cookies: Vec<&str> = seen[0]
        .iter()
        .filter(|(k, _)| k == "cookie")
        .map(|(_, v)| v.as_str())
        .collect();
    assert_eq!(cookies.len(), 2);
    assert!(cookies.contains(&"sid=h2a"));
    assert!(cookies.contains(&"theme=dark"));
}

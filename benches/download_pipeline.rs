//! `dtool` HTTP/1.1、HTTP/2（h2c & TLS）与 HTTP/3（QUIC）端到端下载链路性能基准测试。
//!
//! 覆盖完整异步下载管线：
//! 本地高吞吐非阻塞回环服务端 -> BoringSSL TLS / QUIC -> H1.1 双缓冲向量化接收 / H2 流式零拷贝帧解码 /
//! H3 `quiche::h3::recv_body` 零拷贝对齐页 -> `MemPool` 4KB 页复用 -> 集中式 Direct I/O 向量化落盘 (`sync_data`)。
//!
//! 常用运行示例：
//! ```powershell
//! cargo bench --bench download_pipeline
//! cargo bench --bench download_pipeline -- --quick
//! cargo bench --bench download_pipeline -- --filter h2 --size-mb 32 --iters 5
//! cargo bench --bench download_pipeline -- --filter tls --json
//! cargo bench --bench download_pipeline -- --list
//! ```

#[path = "download_pipeline/h1_server.rs"]
mod h1_server;
#[path = "download_pipeline/h2_server.rs"]
mod h2_server;
#[path = "download_pipeline/h3_server.rs"]
mod h3_server;
#[path = "download_pipeline/pki.rs"]
mod pki;
#[path = "download_pipeline/stats.rs"]
mod stats;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dtool::{
    Client, ConnectionMode, DownloadConfig, DownloadRequest, HttpVersion, HttpVersionPref,
};

use crate::h1_server::BenchH1Server;
use crate::h2_server::BenchH2Server;
use crate::h3_server::BenchH3Server;
use crate::pki::{BenchPki, TempFileGuard, make_payload};
use crate::stats::{
    BenchResult, ServerStatsSnapshot, format_bytes, print_json_report, print_progress_row,
    print_summary_table,
};

#[derive(Debug, Clone)]
struct BenchCli {
    size_mb: usize,
    unaligned_tail: bool,
    small_kb: usize,
    warmup: usize,
    iters: usize,
    buffer_kb: usize,
    flush_kb: usize,
    out_dir: PathBuf,
    filter: Option<String>,
    list_only: bool,
    json: bool,
    verify: bool,
}

impl Default for BenchCli {
    fn default() -> Self {
        Self {
            size_mb: 16,
            unaligned_tail: false,
            small_kb: 256,
            warmup: 1,
            iters: 5,
            buffer_kb: 64,
            flush_kb: 1024,
            out_dir: std::env::temp_dir(),
            filter: None,
            list_only: false,
            json: false,
            verify: true,
        }
    }
}

fn print_usage() {
    println!(
        "\
dtool H1.1 / H2 / H3 Download Pipeline Benchmark

Usage:
  cargo bench --bench download_pipeline -- [OPTIONS] [FILTER]

Options:
  --list                  List all available benchmark scenario names and exit
  --filter <TEXT>         Only run scenarios whose name or protocol contains TEXT (case-insensitive)
  --size-mb <N>           Large-file payload size in MiB (default: 16)
  --unaligned-tail        Add +1337 bytes to large payload to benchmark non-4KB tail handling
  --small-kb <N>          Small-file latency payload size in KiB (default: 256)
  --warmup <N>            Warmup iterations per scenario (default: 1)
  --iters <N>             Measured iterations per scenario (default: 5)
  --buffer-kb <N>         dtool MemPool buffer size in KiB (default: 64)
  --flush-kb <N>          dtool suggest_flush_size in KiB (default: 1024)
  --out-dir <PATH>        Output directory for temporary benchmark files (default: system temp dir)
  --quick                 Shortcut for --size-mb 4 --warmup 1 --iters 3
  --no-verify             Skip byte-for-byte payload integrity verification on warmup
  --json                  Also emit machine-readable JSON report
  -h, --help              Show this help message"
    );
}

fn parse_cli() -> BenchCli {
    let mut cfg = BenchCli::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--bench" => {
                // Cargo 执行 `cargo bench` 时会自动传入 `--bench`
            }
            "-h" | "--help" => {
                print_usage();
                std::process::exit(0);
            }
            "--list" => cfg.list_only = true,
            "--quick" => {
                cfg.size_mb = 4;
                cfg.warmup = 1;
                cfg.iters = 3;
            }
            "--unaligned-tail" => cfg.unaligned_tail = true,
            "--json" => cfg.json = true,
            "--no-verify" => cfg.verify = false,
            "--filter" => {
                let v = args.next().expect("--filter 需要一个参数值");
                cfg.filter = Some(v);
            }
            "--size-mb" => {
                let v = args.next().expect("--size-mb 需要一个整数参数");
                cfg.size_mb = v.parse::<usize>().expect("--size-mb 必须为正整数").max(1);
            }
            "--small-kb" => {
                let v = args.next().expect("--small-kb 需要一个整数参数");
                cfg.small_kb = v.parse::<usize>().expect("--small-kb 必须为正整数").max(4);
            }
            "--warmup" => {
                let v = args.next().expect("--warmup 需要一个整数参数");
                cfg.warmup = v.parse::<usize>().expect("--warmup 必须为非负整数");
            }
            "--iters" => {
                let v = args.next().expect("--iters 需要一个整数参数");
                cfg.iters = v.parse::<usize>().expect("--iters 必须为正整数").max(1);
            }
            "--buffer-kb" => {
                let v = args.next().expect("--buffer-kb 需要一个整数参数");
                cfg.buffer_kb = v.parse::<usize>().expect("--buffer-kb 必须为正整数").max(4);
            }
            "--flush-kb" => {
                let v = args.next().expect("--flush-kb 需要一个整数参数");
                cfg.flush_kb = v.parse::<usize>().expect("--flush-kb 必须为正整数").max(4);
            }
            "--out-dir" => {
                let v = args.next().expect("--out-dir 需要一个路径参数");
                cfg.out_dir = PathBuf::from(v);
            }
            other if other.starts_with('-') => {
                eprintln!("未知参数: {other}");
                print_usage();
                std::process::exit(2);
            }
            positional => {
                cfg.filter = Some(positional.to_string());
            }
        }
    }
    cfg
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServerKind {
    H1Tcp,
    H1Tls,
    H2c,
    H2Tls,
    H3Quic,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PayloadClass {
    Large,
    Small,
}

#[derive(Debug, Clone, Copy)]
struct ScenarioSpec {
    name: &'static str,
    proto_label: &'static str,
    server: ServerKind,
    payload_class: PayloadClass,
    path: &'static str,
    http_version: HttpVersionPref,
    expected_version: HttpVersion,
    max_connections: usize,
    h2_max_tcp_connections: Option<usize>,
}

fn build_scenarios() -> Vec<ScenarioSpec> {
    vec![
        // ── HTTP/1.1 明文 TCP ──
        ScenarioSpec {
            name: "h11_tcp_single",
            proto_label: "H1.1",
            server: ServerKind::H1Tcp,
            payload_class: PayloadClass::Large,
            path: "/file",
            http_version: HttpVersionPref::Http11,
            expected_version: HttpVersion::Http11,
            max_connections: 1,
            h2_max_tcp_connections: None,
        },
        ScenarioSpec {
            name: "h11_tcp_multi_4",
            proto_label: "H1.1",
            server: ServerKind::H1Tcp,
            payload_class: PayloadClass::Large,
            path: "/file",
            http_version: HttpVersionPref::Http11,
            expected_version: HttpVersion::Http11,
            max_connections: 4,
            h2_max_tcp_connections: None,
        },
        ScenarioSpec {
            name: "h11_tcp_multi_8",
            proto_label: "H1.1",
            server: ServerKind::H1Tcp,
            payload_class: PayloadClass::Large,
            path: "/file",
            http_version: HttpVersionPref::Http11,
            expected_version: HttpVersion::Http11,
            max_connections: 8,
            h2_max_tcp_connections: None,
        },
        ScenarioSpec {
            name: "h11_tcp_chunked",
            proto_label: "H1.1",
            server: ServerKind::H1Tcp,
            payload_class: PayloadClass::Large,
            path: "/chunked",
            http_version: HttpVersionPref::Http11,
            expected_version: HttpVersion::Http11,
            max_connections: 1,
            h2_max_tcp_connections: None,
        },
        // ── HTTPS HTTP/1.1 (BoringSSL ALPN http/1.1) ──
        ScenarioSpec {
            name: "h11_tls_single",
            proto_label: "H1.1+TLS",
            server: ServerKind::H1Tls,
            payload_class: PayloadClass::Large,
            path: "/file",
            http_version: HttpVersionPref::Http11,
            expected_version: HttpVersion::Http11,
            max_connections: 1,
            h2_max_tcp_connections: None,
        },
        ScenarioSpec {
            name: "h11_tls_multi_4",
            proto_label: "H1.1+TLS",
            server: ServerKind::H1Tls,
            payload_class: PayloadClass::Large,
            path: "/file",
            http_version: HttpVersionPref::Http11,
            expected_version: HttpVersion::Http11,
            max_connections: 4,
            h2_max_tcp_connections: None,
        },
        // ── HTTP/2 明文 h2c (Prior Knowledge) ──
        ScenarioSpec {
            name: "h2c_single",
            proto_label: "H2c",
            server: ServerKind::H2c,
            payload_class: PayloadClass::Large,
            path: "/file",
            http_version: HttpVersionPref::Http2,
            expected_version: HttpVersion::Http2,
            max_connections: 1,
            h2_max_tcp_connections: None,
        },
        ScenarioSpec {
            name: "h2c_mux_4",
            proto_label: "H2c",
            server: ServerKind::H2c,
            payload_class: PayloadClass::Large,
            path: "/file",
            http_version: HttpVersionPref::Http2,
            expected_version: HttpVersion::Http2,
            max_connections: 4,
            h2_max_tcp_connections: None,
        },
        ScenarioSpec {
            name: "h2c_multi_tcp_2x4",
            proto_label: "H2c",
            server: ServerKind::H2c,
            payload_class: PayloadClass::Large,
            path: "/file",
            http_version: HttpVersionPref::Http2,
            expected_version: HttpVersion::Http2,
            max_connections: 4,
            h2_max_tcp_connections: Some(2),
        },
        // ── HTTPS HTTP/2 (BoringSSL ALPN h2) ──
        ScenarioSpec {
            name: "h2_tls_single",
            proto_label: "H2+TLS",
            server: ServerKind::H2Tls,
            payload_class: PayloadClass::Large,
            path: "/file",
            http_version: HttpVersionPref::Http2,
            expected_version: HttpVersion::Http2,
            max_connections: 1,
            h2_max_tcp_connections: None,
        },
        ScenarioSpec {
            name: "h2_tls_mux_4",
            proto_label: "H2+TLS",
            server: ServerKind::H2Tls,
            payload_class: PayloadClass::Large,
            path: "/file",
            http_version: HttpVersionPref::Http2,
            expected_version: HttpVersion::Http2,
            max_connections: 4,
            h2_max_tcp_connections: None,
        },
        ScenarioSpec {
            name: "h2_tls_mux_8",
            proto_label: "H2+TLS",
            server: ServerKind::H2Tls,
            payload_class: PayloadClass::Large,
            path: "/file",
            http_version: HttpVersionPref::Http2,
            expected_version: HttpVersion::Http2,
            max_connections: 8,
            h2_max_tcp_connections: None,
        },
        ScenarioSpec {
            name: "h2_tls_multi_tcp_2x4",
            proto_label: "H2+TLS",
            server: ServerKind::H2Tls,
            payload_class: PayloadClass::Large,
            path: "/file",
            http_version: HttpVersionPref::Http2,
            expected_version: HttpVersion::Http2,
            max_connections: 4,
            h2_max_tcp_connections: Some(2),
        },
        // ── HTTPS HTTP/3 (quiche QUIC + BoringSSL TLS) ──
        ScenarioSpec {
            name: "h3_quic_single",
            proto_label: "H3/QUIC",
            server: ServerKind::H3Quic,
            payload_class: PayloadClass::Large,
            path: "/file",
            http_version: HttpVersionPref::Http3Only,
            expected_version: HttpVersion::Http3,
            max_connections: 1,
            h2_max_tcp_connections: None,
        },
        ScenarioSpec {
            name: "h3_quic_mux_4",
            proto_label: "H3/QUIC",
            server: ServerKind::H3Quic,
            payload_class: PayloadClass::Large,
            path: "/file",
            http_version: HttpVersionPref::Http3Only,
            expected_version: HttpVersion::Http3,
            max_connections: 4,
            h2_max_tcp_connections: None,
        },
        ScenarioSpec {
            name: "h3_quic_mux_8",
            proto_label: "H3/QUIC",
            server: ServerKind::H3Quic,
            payload_class: PayloadClass::Large,
            path: "/file",
            http_version: HttpVersionPref::Http3Only,
            expected_version: HttpVersion::Http3,
            max_connections: 8,
            h2_max_tcp_connections: None,
        },
        // ── 小文件端到端握手 + 落盘延迟对比 ──
        ScenarioSpec {
            name: "small_h11_tls_256k",
            proto_label: "H1.1+TLS",
            server: ServerKind::H1Tls,
            payload_class: PayloadClass::Small,
            path: "/file",
            http_version: HttpVersionPref::Http11,
            expected_version: HttpVersion::Http11,
            max_connections: 1,
            h2_max_tcp_connections: None,
        },
        ScenarioSpec {
            name: "small_h2_tls_256k",
            proto_label: "H2+TLS",
            server: ServerKind::H2Tls,
            payload_class: PayloadClass::Small,
            path: "/file",
            http_version: HttpVersionPref::Http2,
            expected_version: HttpVersion::Http2,
            max_connections: 1,
            h2_max_tcp_connections: None,
        },
        ScenarioSpec {
            name: "small_h3_quic_256k",
            proto_label: "H3/QUIC",
            server: ServerKind::H3Quic,
            payload_class: PayloadClass::Small,
            path: "/file",
            http_version: HttpVersionPref::Http3Only,
            expected_version: HttpVersion::Http3,
            max_connections: 1,
            h2_max_tcp_connections: None,
        },
    ]
}

enum ActiveServer {
    H1(BenchH1Server, bool),
    H2(BenchH2Server, bool),
    H3(BenchH3Server),
}

impl ActiveServer {
    fn start(kind: ServerKind, pki: Option<&BenchPki>, payload: Arc<Vec<u8>>) -> Self {
        match kind {
            ServerKind::H1Tcp => Self::H1(BenchH1Server::start(None, payload), false),
            ServerKind::H1Tls => {
                Self::H1(BenchH1Server::start(Some(pki.expect("需要 PKI")), payload), true)
            }
            ServerKind::H2c => Self::H2(BenchH2Server::start(None, payload), false),
            ServerKind::H2Tls => {
                Self::H2(BenchH2Server::start(Some(pki.expect("需要 PKI")), payload), true)
            }
            ServerKind::H3Quic => Self::H3(BenchH3Server::start(pki.expect("需要 PKI"), payload)),
        }
    }

    fn url(&self, path: &str) -> String {
        match self {
            Self::H1(s, false) => format!("http://{}{}", s.addr(), path),
            Self::H1(s, true) => format!("https://{}{}", s.addr(), path),
            Self::H2(s, false) => format!("http://{}{}", s.addr(), path),
            Self::H2(s, true) => format!("https://{}{}", s.addr(), path),
            Self::H3(s) => format!("https://{}{}", s.addr(), path),
        }
    }

    fn reset_stats(&self) {
        match self {
            Self::H1(s, _) => s.stats().reset(),
            Self::H2(s, _) => s.stats().reset(),
            Self::H3(s) => s.stats().reset(),
        }
    }

    fn snapshot_stats(&self) -> ServerStatsSnapshot {
        match self {
            Self::H1(s, _) => s.stats().snapshot(),
            Self::H2(s, _) => s.stats().snapshot(),
            Self::H3(s) => s.stats().snapshot(),
        }
    }
}

fn format_mode(spec: &ScenarioSpec, mode: ConnectionMode) -> String {
    if spec.path == "/chunked" {
        return "Chunked".to_string();
    }
    match mode {
        ConnectionMode::SingleConnect => "Single".to_string(),
        ConnectionMode::MutiConnect(n) => format!("Multi({n})"),
    }
}

fn run_scenario(
    rt: &compio::runtime::Runtime,
    spec: &ScenarioSpec,
    cli: &BenchCli,
    pki: Option<&BenchPki>,
    payload: Arc<Vec<u8>>,
) -> BenchResult {
    let server = ActiveServer::start(spec.server, pki, Arc::clone(&payload));
    let url = server.url(spec.path);

    let mut dl_cfg = DownloadConfig {
        max_connections: spec.max_connections,
        buffer_size: cli.buffer_kb * 1024,
        pool_initial_buffers: (spec.max_connections * 4).max(16),
        suggest_flush_size: cli.flush_kb * 1024,
        min_segment_size: 256 * 1024,
        max_retries: 0,
        http_version: spec.http_version,
        h2_max_tcp_connections: spec.h2_max_tcp_connections,
        ..Default::default()
    };
    if let Some(p) = pki {
        dl_cfg.tls = p.tls_config();
    }

    let out_guard = TempFileGuard::in_dir(&cli.out_dir, &format!("{}.bin", spec.name));
    let out_path = out_guard.path().to_path_buf();
    let expected_len = payload.len() as u64;

    let (client, writer_fut) = Client::with_config(dl_cfg);
    let mut samples: Vec<Duration> = Vec::with_capacity(cli.iters);
    let mut last_mode = ConnectionMode::SingleConnect;

    let server_snapshot = rt.block_on(async {
        client
            .run_with_writer(writer_fut, async {
                // 1. 预热轮次（暖机 MemPool、TLS/QUIC 路径与文件系统路径，并在首轮校验逐字节完整性）
                for w in 0..cli.warmup {
                    let _ = std::fs::remove_file(&out_path);
                    let req = DownloadRequest::to_file(&url, &out_path).expect("构造下载请求失败");
                    let report = client
                        .download_request(req)
                        .await
                        .unwrap_or_else(|e| panic!("[{}] warmup #{w} 失败: {e}", spec.name));
                    assert_eq!(
                        report.total_bytes, expected_len,
                        "[{}] warmup 字节数不一致",
                        spec.name
                    );
                    assert_eq!(
                        report.http_version, spec.expected_version,
                        "[{}] 协商协议不符合预期",
                        spec.name
                    );
                    if w == 0 && cli.verify {
                        let on_disk = std::fs::read(&out_path).expect("读取预热落盘文件失败");
                        assert_eq!(
                            on_disk.len(),
                            payload.len(),
                            "[{}] 落盘长度不一致",
                            spec.name
                        );
                        assert!(
                            on_disk == *payload,
                            "[{}] 预热落盘文件与源载荷存在字节差异！",
                            spec.name
                        );
                    }
                }

                // 若 warmup == 0 且需要校验，则在首轮测量后校验一次
                let verify_on_first_measured = cli.warmup == 0 && cli.verify;

                // 2. 重置服务端计数，进入正式测量轮次
                server.reset_stats();

                for it in 0..cli.iters {
                    let _ = std::fs::remove_file(&out_path);
                    let req = DownloadRequest::to_file(&url, &out_path).expect("构造下载请求失败");
                    let t0 = Instant::now();
                    let report = client
                        .download_request(req)
                        .await
                        .unwrap_or_else(|e| panic!("[{}] iter #{it} 失败: {e}", spec.name));
                    let elapsed = t0.elapsed();

                    assert_eq!(
                        report.total_bytes, expected_len,
                        "[{}] iter #{it} 字节数不一致",
                        spec.name
                    );
                    assert_eq!(
                        report.http_version, spec.expected_version,
                        "[{}] iter #{it} 协议版本不一致",
                        spec.name
                    );
                    assert_eq!(
                        client.active_task_count(),
                        0,
                        "[{}] iter #{it} 结束后存在残留活跃任务",
                        spec.name
                    );

                    if it == 0 && verify_on_first_measured {
                        let on_disk = std::fs::read(&out_path).expect("读取落盘文件失败");
                        assert!(
                            on_disk == *payload,
                            "[{}] 落盘文件与源载荷存在字节差异！",
                            spec.name
                        );
                    }

                    last_mode = report.mode;
                    samples.push(elapsed);
                }

                server.snapshot_stats()
            })
            .await
    });

    let pool_idle = client.pool_idle_buffers();
    let pool_aligned_idle = client.pool_aligned_idle_pages();

    BenchResult::from_samples(
        spec.name.to_string(),
        spec.proto_label.to_string(),
        expected_len,
        format_mode(spec, last_mode),
        &samples,
        server_snapshot,
        pool_idle,
        pool_aligned_idle,
    )
}

fn main() {
    let cli = parse_cli();
    let all_scenarios = build_scenarios();

    if cli.list_only {
        for s in &all_scenarios {
            println!("{:<24} ({})", s.name, s.proto_label);
        }
        return;
    }

    let selected: Vec<ScenarioSpec> = all_scenarios
        .into_iter()
        .filter(|s| {
            let Some(ref f) = cli.filter else {
                return true;
            };
            let fl = f.to_ascii_lowercase();
            s.name.to_ascii_lowercase().contains(&fl)
                || s.proto_label.to_ascii_lowercase().contains(&fl)
        })
        .collect();

    if selected.is_empty() {
        eprintln!("没有匹配过滤条件 {:?} 的基准场景。", cli.filter);
        std::process::exit(1);
    }

    std::fs::create_dir_all(&cli.out_dir).expect("创建基准输出目录失败");

    let large_len = cli.size_mb * 1024 * 1024 + if cli.unaligned_tail { 1337 } else { 0 };
    let small_len = cli.small_kb * 1024;

    println!("dtool Download Pipeline Benchmark (H1.1 / H2 / H3)");
    println!(
        "  Platform : {}/{} | Large payload: {} | Small payload: {} | Warmup: {} | Iters: {}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        format_bytes(large_len as u64),
        format_bytes(small_len as u64),
        cli.warmup,
        cli.iters,
    );
    println!(
        "  Config   : buffer_size = {} KiB | suggest_flush_size = {} KiB | verify = {} | out_dir = {}",
        cli.buffer_kb,
        cli.flush_kb,
        cli.verify,
        cli.out_dir.display(),
    );
    println!(
        "  Running {} scenario(s)...\n",
        selected.len()
    );

    let need_tls = selected.iter().any(|s| {
        matches!(
            s.server,
            ServerKind::H1Tls | ServerKind::H2Tls | ServerKind::H3Quic
        )
    });
    let need_large = selected
        .iter()
        .any(|s| s.payload_class == PayloadClass::Large);
    let need_small = selected
        .iter()
        .any(|s| s.payload_class == PayloadClass::Small);

    let pki = need_tls.then(BenchPki::generate);
    let large_payload = need_large.then(|| Arc::new(make_payload(large_len, 0xD700_1123)));
    let small_payload = need_small.then(|| Arc::new(make_payload(small_len, 0xD700_0256)));

    let rt = compio::runtime::Runtime::new().expect("创建 compio 运行时失败");
    let mut results = Vec::with_capacity(selected.len());

    for spec in &selected {
        let payload = match spec.payload_class {
            PayloadClass::Large => Arc::clone(large_payload.as_ref().unwrap()),
            PayloadClass::Small => Arc::clone(small_payload.as_ref().unwrap()),
        };
        let res = run_scenario(&rt, spec, &cli, pki.as_ref(), payload);
        print_progress_row(&res);
        results.push(res);
    }

    print_summary_table(&results);
    if cli.json {
        print_json_report(&results);
    }
}

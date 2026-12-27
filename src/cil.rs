//! 命令行参数解析与 CLI 执行入口（基于 `clap`）。

use std::error::Error;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::Parser;
use http::HeaderValue;

use crate::download::client::{Client, DownloadConfig, DownloadRequest};
use crate::download::download_stream::part_file_path;
use crate::download::interface::{DownloadProgress, NoopErrorHook};
use crate::download::result::{ConnectionMode, DownloadReport};
use crate::headers_dsl::{CaseHeaderName, HeaderPlan};
use crate::transport::header_praser::PackedTaskMeta;
use crate::transport::interface::HttpVersionPref;
use crate::transport::prase_headers::infer_filename_from_uri;
use crate::transport::tls::TlsConfig;
use crate::write_client::handle_client::DEFAULT_MAX_BUFFERED_SIZE;

/// `dtool` — 基于 `compio` 完成式异步 I/O 的高性能 4KB 对齐多流 HTTP/1.1 / HTTP/2 / HTTP/3 下载器。
#[derive(Debug, Clone, Parser)]
#[command(
    name = "dtool",
    version,
    about = "基于 compio 的高性能多流 HTTP/1.1 / HTTP/2 / HTTP/3 分段下载器"
)]
pub struct CliArgs {
    /// 目标下载 URL（支持 http:// 与 https://，默认内置 BoringSSL TLS 与 ALPN 自动协商）
    pub url: String,

    /// 输出文件路径（未指定时自动从 Content-Disposition 或 URL 推导并保存至当前目录）
    #[arg(short = 'o', long = "output")]
    pub output: Option<PathBuf>,

    /// 最大并发分段流数量
    #[arg(short = 'n', long = "connections", default_value_t = 8)]
    pub connections: usize,

    /// 自定义请求头，格式为 "Name: Value"（可重复指定）
    #[arg(short = 'H', long = "header")]
    pub headers: Vec<String>,

    /// 池化单块缓冲区大小（KB，自动按 4KB 向上对齐）
    #[arg(long = "buffer-kb", default_value_t = 64)]
    pub buffer_kb: usize,

    /// 单句柄触发后台向量化刷盘的积压阈值（KB）
    #[arg(long = "flush-kb", default_value_t = 1024)]
    pub flush_kb: usize,

    /// 最小分段大小（KB，自动按 4KB 向上对齐）
    #[arg(long = "min-segment-kb", default_value_t = 64)]
    pub min_segment_kb: u64,

    /// 最大 HTTP 重定向跳转次数
    #[arg(long = "max-redirects", default_value_t = 10)]
    pub max_redirects: usize,

    /// 单分段失败最大重试次数
    #[arg(long = "retries", default_value_t = 3)]
    pub retries: usize,

    /// 自定义 User-Agent
    #[arg(short = 'A', long = "user-agent")]
    pub user_agent: Option<String>,

    /// 启用断点续传（配合 `.dtool.part` 与 `.dtool.meta` 实现崩溃/中断恢复与原子落盘）
    #[arg(short = 'c', long = "continue", default_value_t = false)]
    pub resume: bool,

    /// 连接建立与响应头读取超时秒数（0 表示不限制）
    #[arg(long = "connect-timeout", default_value_t = 30)]
    pub connect_timeout_secs: u64,

    /// 响应体单次网络读取超时秒数（0 表示不限制）
    #[arg(long = "read-timeout", default_value_t = 30)]
    pub read_timeout_secs: u64,

    /// 静默模式（不输出实时进度与完成摘要）
    #[arg(short = 'q', long = "quiet", default_value_t = false)]
    pub quiet: bool,

    /// 强制仅使用 HTTP/1.1
    #[arg(
        long = "http1.1",
        default_value_t = false,
        conflicts_with_all = ["http2", "http3", "http3_only"]
    )]
    pub http1_1: bool,

    /// 强制使用自研 HTTP/2（https 经 ALPN 协商 h2，http 走明文 h2c）
    #[arg(
        long = "http2",
        default_value_t = false,
        conflicts_with_all = ["http1_1", "http3", "http3_only"]
    )]
    pub http2: bool,

    /// HTTP/2 同源最大并发 TCP 连接数（未指定时默认单连接多路复用并按对端并发流上限自动扩容）
    #[arg(long = "h2-max-tcp-connections")]
    pub h2_max_tcp_connections: Option<usize>,

    /// 优先尝试 HTTP/3（QUIC），失败时自动回退至 TCP/TLS（H2 / HTTP/1.1）
    #[arg(
        long = "http3",
        default_value_t = false,
        conflicts_with_all = ["http1_1", "http2", "http3_only"]
    )]
    pub http3: bool,

    /// 强制仅使用基于 quiche 的 HTTP/3（QUIC），禁止回退
    #[arg(
        long = "http3-only",
        default_value_t = false,
        conflicts_with_all = ["http1_1", "http2", "http3"]
    )]
    pub http3_only: bool,

    /// 跳过服务端 TLS 证书校验（仅限调试或自签名环境）
    #[arg(short = 'k', long = "insecure", default_value_t = false)]
    pub insecure: bool,

    /// 指定额外信任的自定义 CA 证书 PEM 文件路径
    #[arg(long = "cacert")]
    pub cacert: Option<PathBuf>,
}

impl CliArgs {
    /// 根据命令行标志推导 HTTP 协议版本偏好。
    pub fn http_version_pref(&self) -> HttpVersionPref {
        if self.http3_only {
            HttpVersionPref::Http3Only
        } else if self.http3 {
            HttpVersionPref::Http3
        } else if self.http2 {
            HttpVersionPref::Http2
        } else if self.http1_1 {
            HttpVersionPref::Http11
        } else {
            HttpVersionPref::Auto
        }
    }

    /// 根据命令行标志构建 [`TlsConfig`]。
    pub fn tls_config(&self) -> TlsConfig {
        let mut tls = TlsConfig::default().with_danger_accept_invalid_certs(self.insecure);
        if let Some(path) = &self.cacert {
            tls = tls.with_ca_cert_file(path.clone());
        }
        tls
    }
}

/// 构造侧车断点元数据文件路径 `<target>.dtool.meta`。
pub fn meta_file_path(output: &Path) -> PathBuf {
    let mut os: OsString = output.as_os_str().to_os_string();
    os.push(".dtool.meta");
    PathBuf::from(os)
}

/// 解析单条 `"Name: Value"` 自定义请求头字符串（保留 HTTP/1.1 原始大小写）。
pub fn parse_header_pair(raw: &str) -> Result<(CaseHeaderName, HeaderValue), String> {
    let Some((k, v)) = raw.split_once(':') else {
        return Err(format!("自定义请求头格式非法（期望 'Name: Value'）: {raw}"));
    };
    let name = CaseHeaderName::try_new(k.trim().to_string())
        .map_err(|e| format!("无效的请求头名称 '{}': {e}", k.trim()))?;
    let value = HeaderValue::from_str(v.trim())
        .map_err(|e| format!("无效的请求头值 '{}': {e}", v.trim()))?;
    Ok((name, value))
}

/// 异步执行命令行下载流程并返回详细下载报告。
pub async fn run_cli(args: CliArgs) -> Result<DownloadReport, Box<dyn Error>> {
    let mut parsed_headers = Vec::with_capacity(args.headers.len());
    for raw in &args.headers {
        parsed_headers.push(parse_header_pair(raw)?);
    }
    let parsed_header_plan = HeaderPlan::from_headers(parsed_headers);

    let connect_timeout = (args.connect_timeout_secs > 0)
        .then(|| Duration::from_secs(args.connect_timeout_secs));
    let read_timeout =
        (args.read_timeout_secs > 0).then(|| Duration::from_secs(args.read_timeout_secs));

    let suggest_flush_size = args.flush_kb.saturating_mul(1024);
    let config = DownloadConfig {
        max_connections: args.connections.max(1),
        buffer_size: args.buffer_kb.saturating_mul(1024),
        pool_initial_buffers: args.connections.saturating_mul(2).max(8),
        suggest_flush_size,
        max_buffered_size: DEFAULT_MAX_BUFFERED_SIZE.max(suggest_flush_size.saturating_mul(2)),
        min_segment_size: args.min_segment_kb.saturating_mul(1024),
        max_redirects: args.max_redirects,
        max_retries: args.retries,
        user_agent: args.user_agent.clone(),
        connect_timeout,
        read_timeout,
        use_part_file: args.resume,
        http_version: args.http_version_pref(),
        h2_max_tcp_connections: args.h2_max_tcp_connections.map(|n| n.max(1)),
        tls: args.tls_config(),
        ..Default::default()
    };

    let (client, writer_fut) = Client::with_config(config);
    let requested_uri: http::Uri = args
        .url
        .parse()
        .map_err(|e: http::uri::InvalidUri| format!("无效的 URL '{}': {e}", args.url))?;
    let explicit_output = args.output.clone();

    let try_load_matching_checkpoint =
        |target_path: &Path| -> Option<PackedTaskMeta> {
            let meta_path = meta_file_path(target_path);
            let part_path = part_file_path(target_path);
            if !(meta_path.exists() && part_path.exists()) {
                return None;
            }
            let mut meta = PackedTaskMeta::load_from_path(&meta_path).ok()?;
            // 仅当持久化断点中的原始 URL 与本次请求一致时才复用，避免残留 `.dtool.meta` 劫持其他 URL
            if meta.raw_url != requested_uri {
                return None;
            }
            if !parsed_header_plan.is_empty() {
                meta.custom_headers = parsed_header_plan.clone();
            }
            Some(meta)
        };

    let req = match &explicit_output {
        Some(path) if path.is_dir() => {
            if args.resume
                && let Some(inferred) = infer_filename_from_uri(&requested_uri)
                && let Some(meta) = try_load_matching_checkpoint(&path.join(&inferred))
            {
                DownloadRequest::from_checkpoint(meta, path.join(inferred)).with_part_file(true)
            } else {
                DownloadRequest::to_dir(&args.url, path.clone())?
                    .with_headers(parsed_header_plan)
                    .with_part_file(args.resume)
            }
        }
        Some(path) if args.resume => {
            if let Some(meta) = try_load_matching_checkpoint(path) {
                DownloadRequest::from_checkpoint(meta, path.clone()).with_part_file(true)
            } else {
                DownloadRequest::to_file(&args.url, path.clone())?
                    .with_headers(parsed_header_plan)
                    .with_part_file(true)
            }
        }
        Some(path) => DownloadRequest::to_file(&args.url, path.clone())?
            .with_headers(parsed_header_plan),
        None => {
            let cwd = std::env::current_dir()?;
            if args.resume
                && let Some(inferred) = infer_filename_from_uri(&requested_uri)
                && let Some(meta) = try_load_matching_checkpoint(&cwd.join(&inferred))
            {
                DownloadRequest::from_checkpoint(meta, cwd.join(inferred)).with_part_file(true)
            } else {
                DownloadRequest::to_dir(&args.url, cwd)?
                    .with_headers(parsed_header_plan)
                    .with_part_file(args.resume)
            }
        }
    };

    let started = Instant::now();
    let mut last_print = started.checked_sub(Duration::from_secs(1)).unwrap_or(started);
    let mut printed_progress = false;
    let quiet = args.quiet;

    let mut err_hook = NoopErrorHook;
    let mut progress_hook = |p: DownloadProgress| {
        if quiet {
            return;
        }
        let now = Instant::now();
        let is_done = p.total_bytes.is_some_and(|t| p.downloaded_bytes >= t);
        if !is_done && now.duration_since(last_print) < Duration::from_millis(150) {
            return;
        }
        last_print = now;
        printed_progress = true;
        let secs = now.duration_since(started).as_secs_f64().max(1e-6);
        let speed_mb = (p.downloaded_bytes as f64) / (1024.0 * 1024.0) / secs;
        match p.total_bytes {
            Some(total) if total > 0 => {
                let pct = (p.downloaded_bytes as f64 / total as f64 * 100.0).min(100.0);
                let _ = write!(
                    std::io::stderr(),
                    "\r进度: {:5.1}% ({} / {} B) | {:.2} MiB/s | 流: {}   ",
                    pct, p.downloaded_bytes, total, speed_mb, p.active_connections
                );
            }
            _ => {
                let _ = write!(
                    std::io::stderr(),
                    "\r已下载: {} B | {:.2} MiB/s | 流: {}   ",
                    p.downloaded_bytes, speed_mb, p.active_connections
                );
            }
        }
        let _ = std::io::stderr().flush();
    };

    let res = client
        .run_with_writer(
            writer_fut,
            client.download_request_with_hooks(req, &mut err_hook, &mut progress_hook),
        )
        .await;
    if printed_progress {
        eprintln!();
    }

    let report = match res {
        Ok(report) => {
            if args.resume {
                let meta_path = meta_file_path(&report.output_path);
                let _ = std::fs::remove_file(meta_path);
            }
            report
        }
        Err(failure) => {
            if args.resume
                && let Some(cp) = failure.checkpoint()
            {
                let meta_target = failure
                    .output_path()
                    .or_else(|| explicit_output.as_deref().filter(|p| !p.is_dir()));
                if let Some(path) = meta_target {
                    let _ = cp.save_to_path(meta_file_path(path));
                }
            }
            return Err(Box::<dyn Error>::from(failure.into_download_error()));
        }
    };
    let elapsed = started.elapsed();

    if !args.quiet {
        let secs = elapsed.as_secs_f64().max(1e-6);
        let speed_mb = (report.total_bytes as f64) / (1024.0 * 1024.0) / secs;
        let mode_str = match report.mode {
            ConnectionMode::SingleConnect => "单流 (SingleConnect)".to_string(),
            ConnectionMode::MutiConnect(n) => format!("多流分段 (MutiConnect x{n})"),
        };
        println!(
            "下载完成: {} | 协议: {} | 大小: {} 字节 | 模式: {} | 耗时: {:.2}s ({:.2} MiB/s)",
            report.output_path.display(),
            report.http_version,
            report.total_bytes,
            mode_str,
            secs,
            speed_mb
        );
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_args_parse_flags_headers_and_protocols() {
        let args = CliArgs::try_parse_from([
            "dtool",
            "https://127.0.0.1:8443/file.bin",
            "-o",
            "out.bin",
            "-n",
            "4",
            "-H",
            "Authorization: Bearer tok",
            "-H",
            "X-Test: 1",
            "--buffer-kb",
            "16",
            "--flush-kb",
            "256",
            "--min-segment-kb",
            "16",
            "--max-redirects",
            "5",
            "--retries",
            "2",
            "-A",
            "CustomUA/1.0",
            "-c",
            "--connect-timeout",
            "15",
            "--read-timeout",
            "20",
            "--http2",
            "--h2-max-tcp-connections",
            "3",
            "-k",
            "--cacert",
            "ca.pem",
            "-q",
        ])
        .unwrap();

        assert_eq!(args.url, "https://127.0.0.1:8443/file.bin");
        assert_eq!(args.output, Some(PathBuf::from("out.bin")));
        assert_eq!(args.connections, 4);
        assert_eq!(args.headers.len(), 2);
        assert_eq!(args.http_version_pref(), HttpVersionPref::Http2);
        assert_eq!(args.h2_max_tcp_connections, Some(3));
        assert!(args.insecure);
        assert_eq!(args.cacert, Some(PathBuf::from("ca.pem")));
        assert!(args.quiet);

        let (k, v) = parse_header_pair(&args.headers[0]).unwrap();
        assert_eq!(k.raw(), "Authorization");
        assert_eq!(k.canonical(), &http::header::AUTHORIZATION);
        assert_eq!(v, "Bearer tok");

        // 互斥协议标志必须被 clap 拒绝
        assert!(
            CliArgs::try_parse_from(["dtool", "https://example.com/a", "--http2", "--http3"])
                .is_err()
        );
        let h3_only =
            CliArgs::try_parse_from(["dtool", "https://example.com/a", "--http3-only"]).unwrap();
        assert_eq!(h3_only.http_version_pref(), HttpVersionPref::Http3Only);
    }
}

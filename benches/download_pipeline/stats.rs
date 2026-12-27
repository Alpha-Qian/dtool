//! 基准测试统计聚合、表格渲染与 JSON 报告输出。

use std::time::Duration;

/// 服务端在测量阶段记录的累计统计快照。
#[derive(Debug, Default, Clone, Copy)]
pub struct ServerStatsSnapshot {
    pub connections: usize,
    pub streams: usize,
    pub rst_streams: usize,
    pub window_updates: usize,
    pub bytes_sent: u64,
}

/// 单个基准场景的完整汇总指标。
#[derive(Debug, Clone)]
pub struct BenchResult {
    pub name: String,
    pub proto_label: String,
    pub payload_bytes: u64,
    pub iterations: usize,
    pub mode_label: String,
    pub median_ms: f64,
    pub mean_ms: f64,
    pub min_ms: f64,
    pub max_ms: f64,
    pub p95_ms: f64,
    pub stddev_ms: f64,
    pub median_mib_s: f64,
    pub mean_mib_s: f64,
    pub min_mib_s: f64,
    pub max_mib_s: f64,
    pub avg_conns_per_iter: f64,
    pub avg_streams_per_iter: f64,
    pub wire_amplification: f64,
    pub rst_streams: usize,
    pub window_updates: usize,
    pub pool_idle_buffers: usize,
    pub pool_aligned_idle_pages: usize,
}

impl BenchResult {
    #[allow(clippy::too_many_arguments)]
    pub fn from_samples(
        name: String,
        proto_label: String,
        payload_bytes: u64,
        mode_label: String,
        samples: &[Duration],
        server: ServerStatsSnapshot,
        pool_idle_buffers: usize,
        pool_aligned_idle_pages: usize,
    ) -> Self {
        assert!(!samples.is_empty(), "samples 不能为空");
        let n = samples.len();
        let mut secs: Vec<f64> = samples.iter().map(Duration::as_secs_f64).collect();
        secs.sort_by(|a, b| a.total_cmp(b));

        let min_s = secs[0];
        let max_s = secs[n - 1];
        let median_s = if n % 2 == 1 {
            secs[n / 2]
        } else {
            0.5 * (secs[n / 2 - 1] + secs[n / 2])
        };
        let p95_idx = (((n as f64) * 0.95).ceil() as usize)
            .saturating_sub(1)
            .min(n - 1);
        let p95_s = secs[p95_idx];

        let mean_s = secs.iter().sum::<f64>() / (n as f64);
        let var_s = if n > 1 {
            secs.iter()
                .map(|&x| {
                    let d = x - mean_s;
                    d * d
                })
                .sum::<f64>()
                / ((n - 1) as f64)
        } else {
            0.0
        };
        let stddev_s = var_s.sqrt();

        let mib = (payload_bytes as f64) / (1024.0 * 1024.0);
        let to_mib_s = |s: f64| if s > 0.0 { mib / s } else { 0.0 };

        let total_expected_bytes = payload_bytes.saturating_mul(n as u64);
        let wire_amplification = if total_expected_bytes > 0 {
            (server.bytes_sent as f64) / (total_expected_bytes as f64)
        } else {
            1.0
        };

        Self {
            name,
            proto_label,
            payload_bytes,
            iterations: n,
            mode_label,
            median_ms: median_s * 1_000.0,
            mean_ms: mean_s * 1_000.0,
            min_ms: min_s * 1_000.0,
            max_ms: max_s * 1_000.0,
            p95_ms: p95_s * 1_000.0,
            stddev_ms: stddev_s * 1_000.0,
            median_mib_s: to_mib_s(median_s),
            mean_mib_s: to_mib_s(mean_s),
            min_mib_s: to_mib_s(max_s),
            max_mib_s: to_mib_s(min_s),
            avg_conns_per_iter: (server.connections as f64) / (n as f64),
            avg_streams_per_iter: (server.streams as f64) / (n as f64),
            wire_amplification,
            rst_streams: server.rst_streams,
            window_updates: server.window_updates,
            pool_idle_buffers,
            pool_aligned_idle_pages,
        }
    }
}

/// 打印单条即时进度行。
pub fn print_progress_row(r: &BenchResult) {
    let size_label = format_bytes(r.payload_bytes);
    println!(
        "  [OK] {:<24} | {:<9} | {:>7} | {:<9} | med {:>8.1} MiB/s ({:>7.2} ms, p95 {:>7.2} ms) | conn/it {:>4.1} | stm/it {:>4.1}",
        r.name,
        r.proto_label,
        size_label,
        r.mode_label,
        r.median_mib_s,
        r.median_ms,
        r.p95_ms,
        r.avg_conns_per_iter,
        r.avg_streams_per_iter,
    );
}

/// 打印对齐的汇总性能对比表与跨协议对比摘要。
pub fn print_summary_table(results: &[BenchResult]) {
    if results.is_empty() {
        return;
    }

    println!();
    println!("==================================================================================================================================================");
    println!(
        "{:<24} {:<9} {:>7} {:<9} {:>11} {:>10} {:>17} {:>9} {:>9} {:>7} {:>7} {:>6} {:>6}",
        "Scenario",
        "Proto",
        "Size",
        "Mode",
        "Med MiB/s",
        "Mean MiB/s",
        "Min..Max MiB/s",
        "Med ms",
        "P95 ms",
        "Conn/i",
        "Stm/i",
        "WireX",
        "Pages"
    );
    println!("--------------------------------------------------------------------------------------------------------------------------------------------------");
    for r in results {
        println!(
            "{:<24} {:<9} {:>7} {:<9} {:>11.1} {:>10.1} {:>7.1}..{:<8.1} {:>9.2} {:>9.2} {:>7.1} {:>7.1} {:>5.2}x {:>6}",
            r.name,
            r.proto_label,
            format_bytes(r.payload_bytes),
            r.mode_label,
            r.median_mib_s,
            r.mean_mib_s,
            r.min_mib_s,
            r.max_mib_s,
            r.median_ms,
            r.p95_ms,
            r.avg_conns_per_iter,
            r.avg_streams_per_iter,
            r.wire_amplification,
            r.pool_aligned_idle_pages,
        );
    }
    println!("==================================================================================================================================================");

    print_protocol_comparison(results);
}

fn find_result<'a>(results: &'a [BenchResult], name: &str) -> Option<&'a BenchResult> {
    results.iter().find(|r| r.name == name)
}

fn print_protocol_comparison(results: &[BenchResult]) {
    let mut lines = Vec::new();

    // 1. 加密单流对比：H1.1 TLS vs H2 TLS vs H3 QUIC
    if let (Some(h1), Some(h2), Some(h3)) = (
        find_result(results, "h11_tls_single"),
        find_result(results, "h2_tls_single"),
        find_result(results, "h3_quic_single"),
    ) {
        lines.push(format!(
            "  Encrypted 1-stream  : H1.1 TLS = {:>7.1} MiB/s (1.00x) | H2 TLS = {:>7.1} MiB/s ({:.2}x) | H3 QUIC = {:>7.1} MiB/s ({:.2}x)",
            h1.median_mib_s,
            h2.median_mib_s,
            safe_ratio(h2.median_mib_s, h1.median_mib_s),
            h3.median_mib_s,
            safe_ratio(h3.median_mib_s, h1.median_mib_s),
        ));
    }

    // 2. 加密 4 流并发对比：H1.1 TLS (4 TCP) vs H2 TLS (1 TCP mux) vs H2 TLS (2 TCP) vs H3 QUIC (1 UDP mux)
    if let (Some(h1), Some(h2_1), Some(h3)) = (
        find_result(results, "h11_tls_multi_4"),
        find_result(results, "h2_tls_mux_4"),
        find_result(results, "h3_quic_mux_4"),
    ) {
        let mut s = format!(
            "  Encrypted 4-stream  : H1.1 TLS = {:>7.1} MiB/s (1.00x) | H2 1-TCP = {:>7.1} MiB/s ({:.2}x)",
            h1.median_mib_s,
            h2_1.median_mib_s,
            safe_ratio(h2_1.median_mib_s, h1.median_mib_s),
        );
        if let Some(h2_2) = find_result(results, "h2_tls_multi_tcp_2x4") {
            s.push_str(&format!(
                " | H2 2-TCP = {:>7.1} MiB/s ({:.2}x)",
                h2_2.median_mib_s,
                safe_ratio(h2_2.median_mib_s, h1.median_mib_s),
            ));
        }
        s.push_str(&format!(
            " | H3 QUIC = {:>7.1} MiB/s ({:.2}x)",
            h3.median_mib_s,
            safe_ratio(h3.median_mib_s, h1.median_mib_s),
        ));
        lines.push(s);
    }

    // 3. 明文 4 流对比：H1.1 TCP vs H2c
    if let (Some(h1), Some(h2)) = (
        find_result(results, "h11_tcp_multi_4"),
        find_result(results, "h2c_mux_4"),
    ) {
        lines.push(format!(
            "  Plaintext 4-stream  : H1.1 TCP = {:>7.1} MiB/s (1.00x) | H2c 1-TCP = {:>7.1} MiB/s ({:.2}x)",
            h1.median_mib_s,
            h2.median_mib_s,
            safe_ratio(h2.median_mib_s, h1.median_mib_s),
        ));
    }

    // 4. 小文件握手延迟对比（256 KiB）
    if let (Some(h1), Some(h2), Some(h3)) = (
        find_result(results, "small_h11_tls_256k"),
        find_result(results, "small_h2_tls_256k"),
        find_result(results, "small_h3_quic_256k"),
    ) {
        lines.push(format!(
            "  Small-file latency  : H1.1 TLS = {:>6.2} ms | H2 TLS = {:>6.2} ms | H3 QUIC = {:>6.2} ms",
            h1.median_ms, h2.median_ms, h3.median_ms,
        ));
    }

    if !lines.is_empty() {
        println!("\nProtocol Highlights (median):");
        for line in lines {
            println!("{line}");
        }
    }
}

/// 输出机器可读的 JSON 基准报告（零额外 serde 依赖）。
pub fn print_json_report(results: &[BenchResult]) {
    println!("\nJSON_BENCH_REPORT_BEGIN");
    println!("[");
    for (idx, r) in results.iter().enumerate() {
        let comma = if idx + 1 < results.len() { "," } else { "" };
        println!(
            "  {{\"name\":\"{}\",\"proto\":\"{}\",\"payload_bytes\":{},\"iterations\":{},\"mode\":\"{}\",\"median_ms\":{:.3},\"mean_ms\":{:.3},\"min_ms\":{:.3},\"max_ms\":{:.3},\"p95_ms\":{:.3},\"stddev_ms\":{:.3},\"median_mib_s\":{:.2},\"mean_mib_s\":{:.2},\"min_mib_s\":{:.2},\"max_mib_s\":{:.2},\"avg_conns_per_iter\":{:.2},\"avg_streams_per_iter\":{:.2},\"wire_amplification\":{:.3},\"rst_streams\":{},\"window_updates\":{},\"pool_idle_buffers\":{},\"pool_aligned_idle_pages\":{}}}{}",
            escape_json(&r.name),
            escape_json(&r.proto_label),
            r.payload_bytes,
            r.iterations,
            escape_json(&r.mode_label),
            r.median_ms,
            r.mean_ms,
            r.min_ms,
            r.max_ms,
            r.p95_ms,
            r.stddev_ms,
            r.median_mib_s,
            r.mean_mib_s,
            r.min_mib_s,
            r.max_mib_s,
            r.avg_conns_per_iter,
            r.avg_streams_per_iter,
            r.wire_amplification,
            r.rst_streams,
            r.window_updates,
            r.pool_idle_buffers,
            r.pool_aligned_idle_pages,
            comma,
        );
    }
    println!("]");
    println!("JSON_BENCH_REPORT_END");
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

fn safe_ratio(num: f64, den: f64) -> f64 {
    if den > 0.0 { num / den } else { 0.0 }
}

pub fn format_bytes(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    const KIB: u64 = 1024;
    if bytes >= MIB && bytes.is_multiple_of(MIB) {
        format!("{}MiB", bytes / MIB)
    } else if bytes >= MIB {
        format!("{:.1}MiB", (bytes as f64) / (MIB as f64))
    } else if bytes >= KIB && bytes.is_multiple_of(KIB) {
        format!("{}KiB", bytes / KIB)
    } else {
        format!("{bytes}B")
    }
}

# Handoff — `dtool` H1.1 / H2 / H3 性能基准测试与后续优化交接

> 创建时间：2026-12-27  
> 适用范围：下一会话接手执行 H3 / H1.1 / H2 性能瓶颈优化与基准回归对比。

---

## 1. 当前工作区状态（尚未提交）

本会话已完成 H1.1 / H2 / H3 端到端下载链路性能基准测试套件，当前工作区变更（`jj status`）：

- `M Cargo.toml`：新增 `[[bench]] name = "download_pipeline" harness = false`（零新增外部 crate 依赖）。
- `A benches/download_pipeline.rs`：基准主入口（19 个端到端场景、CLI 参数解析、预热逐字节落盘完整性校验、`MemPool` 空闲页统计）。
- `A benches/download_pipeline/pki.rs`：进程内动态签发 ECDSA P-256 自签名 CA 与 `localhost`/`127.0.0.1` 叶证书。
- `A benches/download_pipeline/h1_server.rs`：高吞吐 HTTP/1.1 & HTTPS/1.1 回环服务端（Keep-Alive、`206 Range`、64 KiB `chunked`、256 KiB 大块写出）。
- `A benches/download_pipeline/h2_server.rs`：高吞吐非阻塞 HTTP/2（`h2c` & TLS ALPN `h2`）服务端（适配 64 KiB `SETTINGS_MAX_FRAME_SIZE`、分离 `tx_buf`/`pending_out` 保证非阻塞 BoringSSL 写指针稳定、多流轮转 256 KiB 批量组帧）。
- `A benches/download_pipeline/h3_server.rs`：高吞吐非阻塞 `quiche` HTTP/3 服务端（单轮最多 256 包批量收包、全量 `conn.send` 刷包、多流轮转 512 KiB/轮灌入、关闭回环 pacing 定时器）。
- `A benches/download_pipeline/stats.rs`：中位数/均值/Min..Max/P95 统计、线放大率 `WireX`、跨协议对比摘要与 `--json` 输出。
- `M GEMINI.md`：同步补充了 `benches/` 目录说明与 `cargo bench` 命令。

### 已完成的验证
- `cargo check --all-targets`：通过
- `cargo clippy --all-targets -- -D warnings`：零警告通过
- `cargo bench --bench download_pipeline -- --size-mb 16 --warmup 1 --iters 5`：19 个场景全部通过且逐字节校验无误
- `cargo bench --bench download_pipeline -- --list` 与 `--filter small --quick --json`：通过

> **环境提示**：在当前 Windows 环境下，`rustc 1.100.0` 在沙箱内写 `.rmeta` 可能触发 `os error 650`，且基准测试需绑定本地回环端口，编译与运行基准时若沙箱受限可直接用非沙箱模式执行。

---

## 2. 基线性能数据（优化前 Baseline）

运行命令：`cargo bench --bench download_pipeline -- --size-mb 16 --warmup 1 --iters 5`  
测试环境：`windows/x86_64`，`buffer_size = 64 KiB`，`suggest_flush_size = 1024 KiB`，真实 NTFS 落盘 + `sync_data()`。

```text
Scenario                 Proto        Size Mode        Med MiB/s Mean MiB/s    Min..Max MiB/s    Med ms    P95 ms  Conn/i   Stm/i  WireX  Pages
--------------------------------------------------------------------------------------------------------------------------------------------------
h11_tcp_single           H1.1        16MiB Single          130.2      126.4    85.6..202.1       122.87    186.94     1.0     1.0  1.00x    192
h11_tcp_multi_4          H1.1        16MiB Multi(7)        243.3      233.4   211.5..252.9        65.77     75.65     4.2     7.0  1.05x    173
h11_tcp_multi_8          H1.1        16MiB Multi(14)       278.2      297.3   257.1..350.6        57.52     62.24     9.4    12.6  1.09x    247
h11_tcp_chunked          H1.1        16MiB Chunked         199.1      185.7   103.7..335.4        80.37    154.25     1.0     1.0  1.00x     81
h11_tls_single           H1.1+TLS    16MiB Single          149.7      136.3    94.1..179.2       106.86    169.95     1.0     1.0  1.00x    129
h11_tls_multi_4          H1.1+TLS    16MiB Multi(6)        260.3      240.9   175.7..279.7        61.48     91.07     4.2     6.8  1.01x     94
h2c_single               H2c         16MiB Single          277.2      299.0   266.7..396.9        57.73     60.00     1.0     1.0  1.00x     87
h2c_mux_4                H2c         16MiB Multi(6)        261.1      259.4   226.1..334.6        61.29     70.76     1.0     5.8  1.01x    122
h2c_multi_tcp_2x4        H2c         16MiB Multi(7)        223.0      202.8   153.4..242.4        71.74    104.29     2.0     7.0  1.05x    311
h2_tls_single            H2+TLS      16MiB Single          198.2      217.5   181.5..324.3        80.73     88.14     1.0     1.0  1.00x     56
h2_tls_mux_4             H2+TLS      16MiB Multi(5)        212.4      211.2   158.4..265.5        75.32    101.01     1.0     5.0  1.00x     80
h2_tls_mux_8             H2+TLS      16MiB Multi(9)        188.1      185.2   151.3..231.7        85.07    105.78     1.0     9.0  1.00x    143
h2_tls_multi_tcp_2x4     H2+TLS      16MiB Multi(5)        252.4      255.4   199.6..358.6        63.40     80.17     2.0     6.2  1.03x    104
h3_quic_single           H3/QUIC     16MiB Single           70.0       70.3    68.9..71.7        228.49    232.33     1.0     1.0  1.00x   1277
h3_quic_mux_4            H3/QUIC     16MiB Multi(5)         56.0       54.5    47.0..59.5        285.59    340.74     1.0     5.8  1.30x   1321
h3_quic_mux_8            H3/QUIC     16MiB Multi(8)         67.3       62.1    54.7..68.2        237.89    292.30     1.0     9.4  1.22x   1394
small_h11_tls_256k       H1.1+TLS   256KiB Single           31.3       21.4    11.2..40.1          7.99     22.35     1.0     1.0  1.00x      5
small_h2_tls_256k        H2+TLS     256KiB Single           42.8       43.2    41.8..45.1          5.85      5.98     1.0     1.0  1.00x      8
small_h3_quic_256k       H3/QUIC    256KiB Single           28.3       23.3    13.7..29.2          8.83     18.27     1.0     1.0  1.00x     13
```

---

## 3. 已定位的 3 个真实性能/内存瓶颈（下一会话优化重点）

### P0（最严重）：HTTP/3 内存页暴涨（`1277–1394` 页 ≈ 80–87 MiB）与吞吐偏低（`56–70 MiB/s`）

核心文件：`src/transport/h3/driver.rs`

1. **`MemPool` 复用失效，每轮疯狂 `alloc_zeroed`**
   - 位置：`H3Shared::take_free_page` (`L114-L124`)、`H3Shared::replenish_from_mem_pool` (`L132-L152`)、`H3ResponseStream::read_aligned_page` (`L521`)。
   - 根因：`read_aligned_page` 每次只将 `H3Shared::free_pages` 补充到 **4 页**（256 KiB）；在 Windows IOCP (`FILE_SKIP_COMPLETION_PORT_ON_SUCCESS`) 下，`recv_from` 在回环队列有包时连续同步完成，`drive_h3_connection` 不会让出调度，一口气灌满 `STREAM_HIGH_WATER_MARK = 2 MiB`（32 页）。第 5–32 页均触发 `take_free_page()` 兜底调用 `PinData::new_zeroed(65536)`，完全绕过了 `MemPool` 中已归还的空闲页。每 16 MiB（8 次 2 MiB 突发）新分配 ~213 页，6 轮累积 `~1277` 页。
   - 建议方案：
     - 方案 A（推荐）：让 `H3Shared`（及 `H2Proto`）在需要页时通过受控的弱/任务级引用直接向 `MemPool` 取页（或将 `replenish_from_mem_pool` 目标水位提升至与 `STREAM_HIGH_WATER_MARK / page_size` 匹配、例如 `36` 页，并在驱动层于突发达一定包数/页数时协作让出一次让下游消费并补充）。注意必须严格遵守 `GEMINI.md` 的单线程无锁与零跨 `.await` 借用红线。
2. **每 1 个 1.2 KiB UDP 包都无效唤醒读协程**
   - 位置：`drain_single_stream_body` (`L1407`)。
   - 根因：每收到 1 个 ~1.2 KiB UDP 包就无条件调用 `st.wake_slot(slot_id)`，即便 `front` 远未满 64 KiB、`read_aligned_page` 必然返回 `Poll::Pending`，导致每 64 KiB 页多出 ~50 次无效唤醒与轮询（16 MiB 约 13,000 次）。
   - 建议方案：仅当 `slot` 真正满足可读/交付条件（如 `front.is_full()`、`data_queue.len() > 1`、`readable_pending`、流已 `Finished`/`Failed` 或存在 `read_into_buf` 消费者需求）时才 `wake_slot`。
3. **每收 1 个 1350B UDP 包就跑一轮完整驱动循环 + 重建定时器**
   - 位置：`drive_h3_connection` (`L979-L1090`)。
   - 根因：每轮仅执行 1 次 `recv_dgram`（1 个 1350B 包），就跑一次 `process_client_commands` + `poll_h3_events` + `flush_quic_packets` + 重建 `compio::time::sleep(timer)`。16 MiB 对应 ~12,400 次循环与定时器创建/销毁。
   - 建议方案：
     - 收包批量化：在持久化 `recv_fut` 就绪后，若可用非阻塞方式或在一次 `select` 后配合轻量连续排空（注意保持 `pin!` + `Pin::set` 不取消在途 `recv_from` 红线！）一次喂入多包（如最多 16–32 个 UDP 包）再统一 `poll_h3_events` 与 `flush_quic_packets`；
     - 定时器复用或避免在已知尚有待处理事件时重建 `compio::time::sleep`；
     - 检查 `quiche` 客户端 `qcfg` 参数（如 `enable_pacing`、`set_cc_algorithm`、`ack_delay_exponent`、UDP recv/send buffer）是否受限。

### P1：HTTP/1.1 明文单流（`130.2 MiB/s`, `Pages = 192`）反常慢于 TLS/Chunked/H2c

核心文件：`src/write_client/handle_client.rs`、`src/download/download_stream/range_reader.rs`

- 现象：`h11_tcp_single` 仅 `130.2 MiB/s`，慢于 `h11_tls_single`（`149.7 MiB/s`）、`h11_tcp_chunked`（`199.1 MiB/s`）和 `h2c_single`（`277.2 MiB/s`），且池化对齐页膨胀到 `192` 页（12 MiB）。
- 根因：`push_buffer_and_maybe_wake` (`src/write_client/handle_client.rs:376-407`) 缺乏写入积压背压，Windows IOCP 下明文回环 `read_vectored` 连续同步完成，在单线程 `compio` 中持续抢占 CPU、饿死集中式写入协程 `execute_forever`，导致原本应并行的「网络读 + 磁盘写」退化为「先分配 12 MiB 新页全部读完 -> 再串行写盘」。
- 建议方案：
  - 在写入通道/句柄侧增加轻量背压阈值（例如单句柄在途/积压超过 `2 * suggest_flush_size` 或 `4 MiB` 时，异步等待一次在途写入完成或主动 `yield_now` 让出给 `execute_forever`），恢复网络读与 `WriteFileGather` Direct I/O 的双缓冲并行流水线，同时把 `Pages` 峰值压回 `~32–64` 页。

### P2：HTTP/2 多连接页补充阈值偏低

核心文件：`src/transport/h2/proto.rs` (`L290-L334`)、`src/transport/h2/driver.rs`

- 现象：`h2c_multi_tcp_2x4` `Pages = 311`（~19.4 MiB），`h2_tls_mux_8` `Pages = 143`。
- 根因：与 H3 同源，`replenish_from_mem_pool(..., 4)` 偏小，高速突发下会落入 `PinData::new_zeroed` 兜底路径。与 P0 同步治理即可。

---

## 4. 下一会话推荐执行步骤

1. **先读关键文件**：
   - `src/transport/h3/driver.rs`
   - `src/transport/h2/proto.rs` 与 `src/transport/h2/driver.rs`
   - `src/write_client/handle_client.rs` 与 `src/write_client/write_executer.rs`
   - `src/download/download_stream/range_reader.rs`
2. **分步优化并每步用基准量化验证**：
   - 第一步：修 H3 页复用 + 精准唤醒 + 批量收包/定时器优化 -> 跑 `cargo bench --bench download_pipeline -- --filter h3` 对比 `70 MiB/s` & `1277 Pages` 基线；
   - 第二步：加写入背压/协作让出解决 H1.1 单流饥饿 + 同步调优 H2 页补充 -> 跑 `cargo bench --bench download_pipeline -- --size-mb 16 --warmup 1 --iters 5` 全面对比基线表；
   - 第三步：全量回归验证：
     ```powershell
     cargo check --all-targets
     cargo clippy --all-targets -- -D warnings
     cargo test -- --nocapture
     cargo bench --bench download_pipeline -- --size-mb 16 --warmup 1 --iters 5
     ```
3. **严格遵守的架构红线（参见 `GEMINI.md`）**：
   - 零 `compio::runtime::spawn`、零 `dyn Future`；
   - 绝不跨 `.await` 持有 `UnsafeCell` 借用；
   - H2/H3 驱动绝不取消在途 `read_net_chunk` / `recv_dgram`（坚持 `pin!` + `Pin::set`）；
   - 保持 `debug_future_sizes_stay_bounded` 单测通过；
   - 优化完成后可按需决定是否保留或删除本交接文件 `HANDOFF.md`。

# Windows → Windows 4K60 流畅性排查与优化（2026-12-16）

场景：4K 原生分辨率（3840×2160 @ 160 Hz）· 60 fps · H.265 · Hd 档（原生档位放大后峰值
40 Mbps）· WGC GPU 采集 + NVENC 零拷贝编码 + Media Foundation DXVA 解码。
本地回环压测（`crates/remote/examples/loopback_bench.rs`，同进程跑真实采集/编解码/会话/QoS，
WGC-GPU + NVENC + MF DXVA）复现并验证。

## 1. 根因

2026-12-16 两轮"流畅性优化"（`a854dc75`、`0736c116`）叠加出几处回归，再加上 4K60 解码路径
本身的老问题，在"打开浏览器 / 最小化到桌面 / 视频播放"这类全屏切换时同时爆发：

1. **即时 QoS 反馈被当成 1 Hz tick（最致命）**
   - 控制器侧：`urgent feedback` 在解码积压 ≥4 帧时每 150 ms 发一条 `QosFeedback`。
   - 被控端侧：`RateController::on_feedback` 每条反馈都推进 `backlog_streak` /
     `decode_bound_streak`，决策没有任何时间节流。
   - 结果：一次解码抖动（旧版解码 4K 单帧 22 ms，偶尔 520 ms 回读停顿）后，日志里
     0.3 s 内连出 4–5 次 `Decrease`：码率 40 → 32 → 25.6 → 20.5 → … Mbps，帧率
     60 → 45 → 33 → 24，最低掉到 200 kbps；每次降档之后又要十几个 1 s 节拍才能爬回来，
     用户看到长时间"又卡又糊"。
   - 另外即时反馈的 `recv_kbps` 是 150 ms 短窗，却和整 1 s 的 `sent_kbps` 算投递率，
     比值不可比，会误判拥塞。
2. **Windows 控制端没有跳过迟到帧**
   - 解码队列从 8 加到 24 后，`on_frame_stale` 只有安卓 Surface 实现；`GuiFrameSink` 走
     默认实现（等同 `on_frame`），网络停顿后 24 帧旧画面被逐帧回放且延迟拉长。
3. **DXVA 解码器无条件优先 Intel 核显**
   - 本机 4K60 HEVC 在 Intel 核显上：`dec` 22–26 ms（> 16.7 ms 节拍），且周期性出现
     `readback_us=519861`（≈520 ms）的 staging 回读停顿；RTX 5070 Ti 上无停顿。
4. **4K NV12 打包单线程逐行拷贝 + 每帧重新分配**
   - 解码四段计时：`submit 0.2 ms / output 0.6 ms / readback 11 ms / color 10–18 ms`。
     `pack_nv12` 逐行 `extend_from_slice` 从映射区拷 12.4 MB 并每帧分配/释放两块大 Vec，
     单帧解码 20–30 ms，4K60 物理上追不上 16.7 ms 节拍。
5. **自适应 QP 的窗口按帧数计 + 回落太慢**
   - `AdaptiveQp` 每 `fps/4` 帧（250 ms @60fps）才评估一次；编码预算跳帧到 7 fps 时一个
     窗口被拉长到 2 s，QP 迟迟不放宽（视频启动前 3 秒只有 7 fps）。
   - 回落每窗只 -2 QP，静止桌面 15 fps 保活下从 40 回到 20 要 ~10 s；上限 40 对 4K 文本
     块效应明显 → 切窗口/最小化后长时间模糊。
6. **编码链路预算的自我强化低点 + 突发容量过小**
   - 初始 `delivered_peak=8 Mbps` → 预算 10 Mbps；预算把实际发送压到 ~10 Mbps，下一条
     反馈的实测峰值还是 ~10 Mbps → 预算只能 ×1.25/秒慢慢爬（视频启动要 4–5 秒才到 60 fps）。
   - 50 ms 突发容量（40 Mbps 下 250 KB）容纳不下 4K 整屏重绘帧（100–300 KB），一帧超额
     下一帧就被编码前跳过，60 fps 下是明显顿挫。
7. **冷启动"安静→活跃"突发封顶压得太狠**
   - 尚无实测峰值时（初始估计 8 Mbps）切窗口封顶到 10 Mbps 持续 700 ms，40 Mbps 档位
     瞬间被腰斩，配合自适应 QP 会误升 QP。

## 2. 改动

| 文件 | 改动 |
|---|---|
| `crates/remote/src/qos.rs` | 决策最短间隔 1 s（`on_feedback_at` 带时间戳，首条即时反馈仍可提前触发第一次降档，之后 150 ms 连发一律 Hold）；短窗反馈不参与投递率/严重拥塞比值；`network_pressure` 状态；突发封顶加「上限 3/4」下限 |
| `crates/remote/src/controller.rs` | 即时反馈的 `recv_kbps` 改用当前 1 s 统计窗口（与 `sent_kbps` 口径一致） |
| `crates/remote/src/controlled.rs` | `on_feedback_at` 传时间戳；编码预算健康链路下限 = 生效码率 ×1.25，网络有压力时收到实测峰值 ×1.0；令牌桶突发 50 → 150 ms |
| `crates/win-video/src/decode/dxva.rs` | DXVA 适配器选择：独显优先（按专用显存排序，核显垫底）；保留 `RUST_TUNNEL_DXVA_VENDOR=nvidia\|amd\|intel` 诊断覆盖 |
| `crates/win-video/src/decode/mod.rs` | `pack_nv12` 整块范围校验 + 预分配 + 多线程按行拷贝（`copy_rows`，4K 下 4 worker），去掉逐行 `extend_from_slice` |
| `crates/win-video/src/nvenc/encoder.rs` | `AdaptiveQp` 改为时间（250 ms）或帧数先到结算；高熵 +3 上限 32；欠预算 -4；远欠（<0.25×，静止/保活）**当窗直接回画质地板 20** |
| `crates/client-gui/src/remote/mod.rs` | `GuiFrameSink::on_frame_stale` 丢弃迟到整帧（不再更新合成帧/不唤醒重绘） |
| `crates/remote/examples/loopback_bench.rs` | 支持 `--encoder nvenc` / `--codec h264\|h265` / `--capture wgc-gpu` / `--no-window`；`BenchSink` 同步迟到帧丢弃语义 |

## 3. 本地测试结果

测试环境：RTX 5070 Ti（采集/NVENC/DXVA 解码）+ Intel Graphics，3840×2160 @160 Hz，
Edge 全屏播放 `anim120.html`（4K 低熵动画）/ `play120.html`（4K120 高熵视频），
单进程回环 `--delay-ms 1`、原生分辨率、Hd 档（4K 放大后 40 Mbps 上限）、60 fps、H.265。

### 3.1 改前基线（自动选择 Intel DXVA，原优化代码）

| 场景 | 结果 |
|---|---|
| 4K60 动画稳态 | 平均 25 fps；e2e p50 49 / **p95 489 / max 560 ms**；8 次 ≥500 ms 冻结；`dec` p50 21.5 / max 539 ms；`readback_us=519861` 停顿 10.5 次/30 s；QoS 崩到 200 kbps / 19 fps |
| 4K60 高熵视频 | 启动前 4 秒 6–15 fps，QP 20→29 后才到 59 fps |
| 4K60 高熵视频（20 Mbps 限速） | 队列堆积 e2e p50 678 / p95 917 ms |

### 3.2 改后（最终代码，NVIDIA 解码 + 并行打包 + 上述修复）

| 场景（15–16 s） | 平均 fps | e2e p50 / p95 / p99 / max (ms) | 解码 p50 / p95 | 冻结/丢包 |
|---|---|---|---|---|
| 4K60 动画稳态 | 51.1（含启动）· 稳态 53–55 | 26 / 36 / 40 / 63 | 11 / 13 ms | 0 丢包 · 0 解码停顿 |
| 4K60 动画 toggle（2.0 s 最大化 / 1.3 s 最小化） | 47.6（含最小化静止期） | 24 / 38 / 53 / 78 | 10 / 13 ms | 0 丢包 · 0 停顿 |
| 4K60 高熵视频稳态 | 49.5（首秒 24 后 53+） | 28 / 40 / 46 / 155 | 12 / 14 ms | 0 丢包 · 0 停顿 |
| 4K60 高熵视频快速 toggle（0.8 s / 0.5 s） | 49.7 | 22 / 33 / 38 / 150 | 10 / 13 ms | 0 丢包 · 0 停顿 |
| 4K60 动画 + 注入链路停顿 200 ms / 2.5 s | 36.6（含停顿） | 22 / 35 / 54 / 159 | 10 / 12 ms | 0 丢包 |

- 编码侧：`enc` p50 6.1–6.7 ms / p95 8–9 ms；采集 p50 2.3–2.8 ms；出站队列峰值 0；
  编码前跳过 0–4 帧（2.5 s 压测的启动/切窗口瞬间）。
- 解码侧：`dec` p50 10–12 ms / p95 12–14 ms（改前 21–26 ms + 520 ms 停顿），
  DXVA 回读 p95 4–5 ms；4K60 稳态不再触发解码饱和降帧。
- 自适应 QP：高熵视频 1 秒内 20→23→26→29；切回静止桌面/最小化后 250 ms 窗口直接回 20；
  toggle 场景 QP 只在 20↔23 间小幅变化。
- 说明：本机单进程回环里 Edge、NVENC、DXVA 共用同一块 RTX，Edge 动画/视频源本身在
  160 Hz 显示器上只产出约 53 个唯一帧/秒（采集节拍 60 次/秒，其中约 6 次像素无变化被
  去重跳过，`fps+skipped≈60`），所以表内稳态为 53–55 fps；所有唯一帧都被编码/解码/呈现，
  丢包 0、解码停顿 0、无 ≥500 ms 冻结。真机双机时源与采集解耦，管线本身具备 60 fps 处理余量。

## 4. 复现命令

```bash
export PATH="/c/msys64/mingw64/bin:$PATH"
cargo build --release -p rust-tunnel-remote --example loopback_bench --target x86_64-pc-windows-gnu
# 4K60 稳态动画（需 Edge 打开 anim120.html 全屏；或用 --no-window 以外置负载）
./target/x86_64-pc-windows-gnu/release/examples/loopback_bench.exe \
  --seconds 15 --fps 60 --bitrate-kbps 10000 --native --capture wgc-gpu \
  --encoder nvenc --codec h265 --no-window --delay-ms 1
```

单测：`cargo test -p rust-tunnel-remote --lib qos::`（49 通过，含
`urgent_feedbacks_do_not_multiply_decisions`）、`cargo test -p rust-tunnel-win-video --lib`
（162 通过，3 ignored）。已知环境性失败：`file::tests::oversize_transfers_are_rejected`、
`transfer::tests::upload_over_cap_is_rejected`（磁盘空间不足），以及本机真实 UDP 下
偶发的 `signaling::tests::nat_probe_*`。

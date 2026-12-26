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

---

## 5. 第二轮优化（2026-12-16 晚：限速链路、极端突发与画质恢复）

第一轮后局域网/直连场景已稳定，但把链路人为限速到 20 / 10 / 5 Mbps 播放 4K60 高熵视频
（`--bandwidth-kbps`）时暴露出一组新的收敛问题；同时快速切窗口场景出现 0.6–1 秒画面冻结。
本轮逐项定位并修复：

### 5.1 根因

1. **限速链路上 QoS 连续对半砍，码率崩到地板**
   - 严重拥塞路径 `min(当前/2, 收码率×0.9)` 每秒执行一次；第一秒 40 Mbps→18 Mbps 后，
     队列还在排空（RTT 仍 500–1200 ms），后续反馈仍判「严重」继续砍：18→9→4.5→2.2→1.1 Mbps。
   - 判定「正在排空」（`sent < recv`）的门槛/窗口不可靠：控制器即时反馈的 `recv_kbps` 与
     被控端 `sent_kbps` 曾经窗口不一致；AI 决策冷却对**升档**也生效，升档后的下一个 1 秒
     节拍因 0.995 s 抖动被挡成 Hold，白等 1–2 秒才刹车。
   - 结果：20 Mbps 链路 e2e 从 741 ms 横盘到 1.3 秒；10 Mbps 链路 e2e 稳定 2.6 秒、丢包 48%。
2. **起步就按 40 Mbps 上限编码，慢上行第一秒就灌满队列**
   - 4K 原生档位上限 24–60 Mbps，会话建立第一秒按上限（或 QP20 自然码率 ~37 Mbps）出码，
     10 Mbps 上行 1 秒堆 2 秒队列，之后编码器 QP 上限 32 又压不到 10 Mbps 以下
     （4K60 高熵 QP32 最低 ~10–16 Mbps），链路永远排不空。
3. **「迟到帧只解码不上屏」在追平期间造成整段冻结**
   - 解码队列积压 ≥2 帧时 `sink.on_frame` 被替换成 `on_frame_stale`（丢弃显示），但帧仍然
     逐帧解码；解码 80–85 fps 追 60 fps 到达，16 帧积压要 0.6 秒才追平，期间屏幕 **0 帧**
     不动（bench 每秒显示帧为 0），然后跳变。隐藏不能降低延迟，只是把慢放换成冻结。
4. **大帧 pacing 门槛过低（96 KiB），P 帧也被逐帧 sleep 20 ms**
   - 4K 高熵 40 Mbps 的 P 帧 60–190 KB，写任务每帧付满 20 ms pacing 后吞吐低于 60 fps，
     切窗口整屏重绘突发时屏队列（深 2）塞满 → 编码前跳过 20–40 帧，视频快速切换 p95 67–118 ms、
     帧间隔变大。
5. **RTT 上升平滑太慢 + 阈值偏高**
   - 上升 EWMA 0.3：队列 120→200→350→520 ms 缓升时，平滑值要到第 3–4 秒才越过 150 ms
     阈值，10 Mbps 链路先堆 600 ms 才刹车。
6. **实测容量峰值在低发送时被衰减掉，闭环卡在低点**
   - `delivered_peak` 每秒无条件 ×0.95：QoS 降到 10 Mbps 后发送远低于峰值，峰值仍继续衰减，
     下一个爬坡周期只敢按「峰值 × 比例」慢慢探，20 Mbps 链路曾卡在 ~10 Mbps。
7. **自适应 QP 收敛慢 / 上限不够低码率场景用**
   - 250 ms 窗口 +3 对 10→4 Mbps 的骤降要约 1 秒才把 QP 抬到位；QP 32 对 4K60 高熵最低只能
     压到 10–16 Mbps，10 Mbps 和 5 Mbps 链路永远排不空。起步 QP 固定 20 也让首秒 4K 帧过大。

### 5.2 改动（本轮）

| 文件 | 改动 |
|---|---|
| `remote/qos.rs` | `draining` 按队列深度自适应（`sent ≤ recv × (1-0.4×queue/1600ms)`）；严重/网络拥塞降档按「实测容量×0.9×排空折扣」一次收低（下限实测容量 50%）；只对 **Decrease** 设 1 s 决策冷却；统一 `sent/recv` 窗口；RTT 拥塞判据改瞬时样本连续 2 tick，阈值 80/100，下降侧非对称衰减 0.6；`capacity_known` + 起步探针 12 Mbps（×1.5，过半档位 ×1.25，RTT 抬升 >15 ms 转 +5%）；`delivered_peak` 只在发送≥峰值 80% 时才衰减；按峰值比例分级回升（×1.5/×1.2/×1.1/×1.05）；投递率确认 3→2 tick、无写队列积压时超发阈值 1.5→1.3 |
| `remote/controller.rs` | 反馈收码率窗口改为「上一条反馈 → 本条反馈」（与 `sent_kbps` 同窗口）；`DECODE_QUEUE` 24→40；取消积压时 `on_frame_stale` 隐藏，每解码一帧都呈现 |
| `remote/controlled.rs` | 起步调用 `start_capacity_probe(12 Mbps)`；出码计量首条反馈即带窗口样本；`PACING_MIN_FRAME_BYTES` 96→192 KiB（只 pace IDR/超大帧） |
| `win-video/nvenc/encoder.rs` | `ADAPTIVE_QP_CAP` 32→46；超预算快速窗口 60 ms（`hot`），砍码率立即进入快窗；起步 QP 按目标 bpp 估算（4K60 12 Mbps→QP≈31，40 Mbps→20） |
| `remote/screen.rs`、`client-gui/remote/mod.rs` | 同步 `on_frame_stale` 文档（引擎现行路径不再按积压隐藏） |

### 5.3 第二轮最终结果

同一压测环境与参数（4K60 · H.265 · NVENC · WGC-GPU · DXVA，`--delay-ms 1`）：

| 场景 | 平均 fps（解出/编码） | e2e p50 / p95 / p99 / max (ms) | 帧间隔 max / ≥500 ms | 丢包 |
|---|---|---|---|---|
| 4K60 动画稳态（14 s） | 59.1 / 54.7 | 26 / 46 / 77 / 138 | 81 ms / 0 | 0 |
| 4K60 动画 toggle（2.0 s / 1.3 s，14 s） | 39.9 / 36.1 | 26 / 37 / 50 / 115 | 1082 ms（最小化静止期）/ 2 | 0 |
| 4K60 高熵视频稳态（14 s） | 58.0 / 53.6 | 27 / 36 / 39 / 145 | 101 ms / 0 | 0 |
| 4K60 高熵视频快速 toggle（0.8 s / 0.5 s，16 s） | 45.0 / 42.5 | 25 / 37 / 42 / 145 | 274 ms / 0 | 0 |
| 注入 200 ms 链路停顿 / 2.5 s | 31.9 / 31.4 | 29 / 194 / 272 / 296 | 1094 ms（静止期）/ 1 | 0 |
| 20 Mbps 限速 + 4K60 高熵视频（10 s，2 次） | 57.7 / 51.7 | 41 / **174–180** / 189–197 / 262–263 | 54–63 ms / 0 | 0 |
| 10 Mbps 限速 + 4K60 高熵视频（10 s，2 次） | 57.3 / 51.4 | 44–46 / **318–351** / 341–372 / 429–445 | 130–137 ms / 0 | 0 |
| 5 Mbps 限速 + 4K60 高熵视频（10 s，极端） | 52.2 / 51.7 | 38 / **1184** / 1235 / 1253 | 261 ms / 0 | 55（10.6%，极端场景） |

- 限速链路改前 vs 改后：20 Mbps e2e p50 741 / p95 1313 → **41 / 180 ms**；
  10 Mbps e2e p50 2600 / 丢包 48% → **45 / 330 ms，0 丢包**；
  5 Mbps 从 2.6 s 横盘降至 p50 38 ms（首秒从 12 Mbps 探针起步仍有一次 ~1.2 s 排空尾）。
- 快速视频切换：出站队列满跳过 21–48 → **0**，p95 67–118 → **37 ms**，
  整段无 0 显示帧秒（改前 bench 每秒显示 0 帧的冻结消失）。
- 冷启动（Edge 最小化 4 s 后最大化）：QP 在 ~1 s 内 34→30→26→22→20 回到画质地板，
  e2e p50 26 / p95 36 ms，0 丢包。
- 编码 `enc` p50 6.2–6.5 ms / p95 8–9 ms；解码 `dec` p50 10–11 / p95 13–14 ms，
  DXVA 回读 p95 4–5 ms；出站队列峰值 0。

说明：取消 `on_frame_stale` 隐藏后，e2e 统计把所有被延迟的帧都算进来，因此注入停顿/限速
恢复期的 p95 比第一轮（当时隐藏帧不计入）更「诚实」；p50 与帧间隔（无 0 帧秒、无跳变）
反映真实观感。

### 5.4 测试

- `cargo test -p rust-tunnel-remote --lib qos::`：52 通过（新增起步探测、排空不连砍、
  接近容量慢探等回归）。
- `cargo test -p rust-tunnel-win-video --lib`：163 通过，3 ignored（新增起步 QP 估计）。
- `cargo clippy -p rust-tunnel-remote -p rust-tunnel-win-video --all-targets -- -D warnings`：通过。
- remote 全量单测仅剩 2 例已知环境失败（`file::tests::oversize_transfers_are_rejected`、
  `transfer::tests::upload_over_cap_is_rejected`：写 1 TiB 稀疏文件报磁盘空间不足）。

---

## 6. 第六轮（2026-12-22）：分阶段极限延迟优化（采集 / 编码 / 传输 / 解码 / 显示）

本轮按管线五段逐项压延迟，所有改动均在 RTX 5070 Ti + 3840×2160@60 显示器 + Core Ultra 7
265K 上用 `loopback_bench` 真机回环（WGC-GPU 采集整屏 4K → NVENC H.265 1080p/10 Mbps/
60 fps → ChunkStream + AEAD → MF DXVA 解码）与真机 GPU 单测复测。

### 6.1 编码：NVENC 低延迟 deferred 收集（协议不变，默认 12 ms 预算）

- **问题**：`supports_deferred_output` 的编码器（NVENC 异步会话）在 12-19 的流水接线里
  「第 N 帧提交、第 N+1 帧才收第 N 帧输出」——用一帧间隔（60 fps 16.7 ms / 30 fps 33 ms）
  换帧间重叠。实测 `RUST_TUNNEL_NVENC_ASYNC=1` 且旧收集语义时 e2e p50 23 / p95 26 ms，
  比同步路径（10 / 13 ms）整整多一个采集周期。
- **改动**：
  - `remote/media/codec.rs`：`VideoEncoderApi::deferred_frame_wait_budget()`（默认 0，保持
    旧流水语义；测试桩/未声明编码器逐位不变）。
  - `remote/engine/controlled/encode.rs`：`encode_worker_item` 的 `CollectPlan::One` 在预算
    非零时提交后**限时**循环收集（含本帧，按 FIFO），预算内没完成则保留挂起帧下一拍再收；
    首帧（创建编码器那一项）也走 `CollectPlan::One`，因此首帧同样不拖到下一拍。
  - `client-gui/remote/win_video.rs`：`NvencAdapter` 声明预算 12 ms（`RUST_TUNNEL_DEFERRED_WAIT_MS`
    可覆盖，0 = 关闭；上限 50 ms），新增解析单测。
  - `loopback_bench.rs`：NVENC 适配器补齐真实客户端的 **GPU 缩放直通（TextureScaler 3 环）
    + 异步两段式流水 + 低延迟收集**，使回环压测覆盖真实 4K→1080p 客户端路径（旧适配器
    每次 4K 回读 + CPU 缩放，enc 23 ms 不代表真实路径）。
- **实测（1080p H.265 10 Mbps 60 fps，10 s，同步 vs 异步预算 0 / 12 ms）**：

| 路径 | 编码帧率 | e2e p50 / p95 (ms) | enc 阶段 p50 (ms) | 说明 |
|---|---|---|---|---|
| 同步（`RUST_TUNNEL_NVENC_ASYNC=0`） | 43.2 fps | 10 / 13 | 4.70 | 基线 |
| 异步 + 旧流水（预算 0） | 50.6 fps | **23 / 26** | 18.18 | 多等一帧 |
| 异步 + 低延迟收集（预算 12 ms） | 50.2 fps | **10 / 12** | 4.65 | 延迟与同步持平，吞吐保持异步优势 |

- 异步路径延迟 **−57%（p50）/ −54%（p95）**，且编码吞吐不降（50.2 vs 50.6 fps），比同步
  路径编码帧率约 +16%。本轮最初保留显式开关；**2026-12-23 已按验证结果把异步改为默认开启**
  （`RUST_TUNNEL_NVENC_ASYNC=0` / `off` / `false` 可强制同步回退，见 §6.7）。

### 6.2 解码：NV12 打包常驻并行拷贝池 + 双平面合并任务

- **问题**：DXVA 回读路径 `pack_nv12` 用 `std::thread::scope` 每帧、每平面各新建 3–4 条
  OS 线程（4K/1080p 每帧 Y/UV 两次分发），1080p 四段拆解 `color_us` 实测 1.4–2.9 ms。
- **改动**：
  - 新增 `win-video/copy_pool.rs`：常驻 3 条 worker + 调用线程参与（最多 4 路并行），
    `Mutex<Option<Arc<CopyJob>>> + Condvar` 任务分发；任务完成前提交方等待（裸地址生命周期
    安全）；**一次任务合并拷贝 NV12 Y + UV 两平面**（总行数一起均分，只唤醒一次）。
  - `win-video/decode/mod.rs` 的 `pack_nv12` Interleaved 分支改为一次
    `parallel_copy_nv12`；Planar/小平面保持原路径；单测覆盖两平面逐字节一致与连续多轮复用。
- **实测（1080p 解码四段拆解，`RT_DECODE_BREAKDOWN=1`）**：
  - `color_us`：1.4–2.9 ms → **0.9–1.4 ms**（约 −45%）；单帧 `dec` 总耗时 3.2–4.2 ms →
    2.5–3.0 ms。
  - 回环汇总 `dec` 阶段：p50 4.08~4.11 ms / p95 6.2 ms → **p50 2.8–3.1 ms / p95 4.3–4.6 ms**
    （约 −30%，4K 同样受益，受 DXVA 回读 5 ms 大头上限约束）。

### 6.3 传输：ChunkStream 发送端批量写（1200 B 分片合并）

- **问题**：`sender_task` 每个 1200 B 分片单独 `write_all + flush`；4K P 帧 20–150 KB 需要
  17–125 次异步写/系统调用与锁往返；每片还各做一次 `ChunkHeader::encode` 临时 Vec 分配。
- **改动**：`remote/net/chunk_stream.rs` 的 `pop_step` 每次持锁批量取至多 8 片（≈9.6 KB）
  连续 chunk 追加进复用缓冲（同一批内仍严格按 Control > Audio > Video > File 调度优先级
  逐片挑选），`sender_task` 每批只写一次；缓冲按 `8 × MAX_DATAGRAM_BYTES` 预分配后跨批复用。
- **验证**：新增单测 `sender_batches_multiple_chunks_per_underlying_write`：60,000 B 帧切
  51 片，底层写次数从 51 降至 ≤7（断言 ≤ceil(chunks/8)+2 且 < chunks/4），读侧逐字节还原；
  回环 `write` 阶段 p50 ~0.04 ms 持平，收益主要体现在真实 TCP/UDP 链路的系统调用与锁次数。

### 6.4 显示：零拷贝上屏着色器跳过无用 4-tap 采样

- **问题**：`ZERO_COPY_SHADER::sample_rgb` 无论是否缩小都先算 4 次额外纹理采样再
  `mix(fetch, boxed, smoothstep(1.2, 2.0, foot))`；1:1 原尺寸 / 放大显示（远程桌面最常见）
  时权重恒为 0，等于每像素白白 5 次采样。
- **改动**：`client-gui/remote/zero_copy_renderer.rs` 在 `foot <= 1.2` 时直接返回单次
  `fetch(uv)`，仅在缩小 >1.2× 时才走 4-tap 盒式预滤波（数学结果与旧版一致）。
- **实测**：新增 `#[ignore]` 真机基准 `zero_copy_shader_branch_benchmark_real_gpu`（4K
  离屏 20 遍取最优）：旧 5 采样 **80.9 us/帧** → 新 1 采样 **38.4 us/帧**（**−52.5%**）；
  真机 `zero_copy_wgpu_dx12_import_and_render_real_gpu` 8 帧导入/3-slot 复用/颜色比对通过
  （均值误差 0.93/255、alpha 全 255）。

### 6.5 采集：去掉每 2 秒全量显示器枚举 + 视频模式不再克隆脏格点网格

- **问题 1**：`WinVideoScreen` 每 2 秒校验显示器时都调 `xcap::Monitor::all()` + 逐字段读
  geometry + `capture::enumerate_monitors()`；在 DPI 口径不一致（xcap 物理像素 vs 无感知
  Win32 虚拟化坐标）时还会误判几何变化直接重开采集源（实测一次 120–170 ms 停顿）。
- **改动 1**：`win-video/capture/mod.rs` 新增 `monitor_rect(hmonitor)`（`GetMonitorInfoW`，
  微秒级）；`client-gui/remote/win_video.rs` 缓存源保存 `hmonitor` 与 win-video 口径的
  `hardware_rect`，2 秒校验只做一次 `monitor_rect` 比较，全部一致就刷新时间戳直接返回；
  句柄失效/矩形变化或 30 s 兜底才全量枚举。真机对照：单次校验 7–14 us → **0 us**（约 7–14×）。
- **问题 2**：视频模式（`capture_texture_with_change`）每帧也走 `changed_with_grid`：填
  57.6 KB 脏格点网格并 `clone()` 一份 `DirtyGrid::cells`，随后丢弃。
- **改动 2**：`win-video/capture/change.rs` 新增不建网格的 `changed_only` / `count_differing`
  快速路径；`wgc.rs` 的 `capture_texture_inner(need_grid)` 按需选择（只有补丁模式要网格）。
  4K/1080p 回环 `cap` 阶段 p50 1.0–1.1 ms，无回归（采集本身已是 WGC CopyResource + Map
  同步的 GPU 下限；剩余抖动来自合成器帧相位）。

### 6.6 验证汇总

| 项目 | 结果 |
|---|---|
| `cargo test -p rust-tunnel-remote --lib --target x86_64-pc-windows-gnu` | **692 passed / 0 failed / 3 ignored**（含新增低延迟收集、批量写回归） |
| `cargo test -p rust-tunnel-win-video --lib --target x86_64-pc-windows-gnu` | **215 passed / 0 failed / 5 ignored**（含 copy_pool 3 项、monitor_rect） |
| `cargo test -p rust-tunnel-client-gui --bin rust-tunnel-client-gui --target x86_64-pc-windows-gnu` | **328 passed / 0 failed / 4 ignored** + 2 项 `#[ignore]` 真机基准手动通过（采集校验、4K 着色器） |
| `cargo clippy -p rust-tunnel-remote --lib` / `-p rust-tunnel-win-video --lib` / `-p rust-tunnel-client-gui --bin` / `--example loopback_bench -- -D warnings` | 全部通过 |
| `rustfmt --check`（仅本轮改动文件） | 通过 |

新增环境变量：`RUST_TUNNEL_DEFERRED_WAIT_MS`（NVENC 异步流水单拍收集预算，默认 12 ms，
0 = 旧流水、上限 50 ms）。

### 6.7 2026-12-23：NVENC 异步流水改为默认开启 + 抬版 0.36.0

- `win-video/nvenc/encoder.rs::parse_async_switch` 语义改为「缺省/空/其余值启用，仅显式
  `0`/`off`/`false`（容忍空白与大小写）关闭同步回退」；初始化任一步失败仍粘性回退同步。
  真机异步单测不再需要 `RUST_TUNNEL_NVENC_ASYNC=1` 才运行（`=0` 时按预期跳过），
  `async_switch_parsing` 单测同步覆盖默认开启/显式关闭/非法值（非法值按开启处理）。
- 客户端四个发布 crate（`client` / `client-gui` / `win-platform` / `win-service`）同步抬到
  **0.36.0**；数据面 v16（0.35.0 发布时为 v15，两端需同为 0.36.0 才能会话）。

## 7. 2026-12-23：4K60 快速变动画面五段延迟与波动实测

### 7.1 测试方法与新增工具

- 压测场景：`loopback_bench --scenario motion`（新增）——全屏 4K 高速滚动高熵纹理
  （32×32 随机色块 + 对角渐变 + 逐像素颗粒；37 px/帧横移、23 px/帧纵移 → 60 Hz 下每秒
  2220 / 1380 px），每帧整屏像素全部变化。`--fullscreen --native --hz 60 --fps 60`。
- 链路与编解码：本机回环（单向 1 ms 延迟、不限带宽、无丢包/停顿）；WGC-GPU 采集 3840×2160
  （零拷贝纹理）→ NVENC H.265 原生 4K（Native 档，目标 45 Mbps）→ MF DXVA 解码。
- 机器：RTX 5070 Ti（3840×2160@60）+ Core Ultra 7 265K，Windows 桌面。
- 阶段表新增「均值 / 抖动σ」列（`print_stage_table`）；`RUST_TUNNEL_LATENCY_LOG=2` 配合
  `--log` 可输出逐帧 `controlled` / `controlled_wire` / `controller` 三段明细（稳态统计
  即由逐帧日志解析，跳过前 4 s 冷启动；两次 20 s 重复 + 一次 30 s 非日志运行交叉校验）。
- 统计口径：下表稳态为 4 s 后的 906~925 帧；`e2e` 为整数毫秒（日志口径），其余阶段为微秒
  样本（展示为毫秒）。**本压测不含 GUI `present` 上屏/VSync 与真实输入注入**；解码为
  MF DXVA 输出 NV12 的 CPU 回读（`DXVA 回读 p95 ≈ 6 ms`），不同于真实客户端的
  GpuShared 零拷贝路径。

### 7.2 稳态各阶段延迟与波动（4 s 后，单位 ms）

| 阶段 | 均值 | 抖动σ | p50 | p95 | p99 | max |
|---|---:|---:|---:|---:|---:|---:|
| cap_wait（采集调度等待） | 0.02 | 0.02 | 0.02 | 0.03 | 0.06 | 0.32 |
| cap（采集） | 1.24 | 0.71 | 0.89 | 2.74 | 3.38 | 5.58 |
| enc_q（采集→编码） | 0.06 | 0.43 | 0.03 | 0.06 | 0.09 | 11.68 |
| enc（编码，含异步收集） | 9.00 | 2.29 | 9.24 | 11.68 | 12.49 | 27.09 |
| out_q（出站队列） | 0.00 | 0.01 | 0.00 | 0.00 | 0.01 | 0.20 |
| write（分片写出） | 0.23 | 0.09 | 0.22 | 0.36 | 0.55 | 1.50 |
| recv_q（收包→解码） | 0.10 | 0.85 | 0.00 | 0.01 | 3.47 | 10.30 |
| dec（解码 + DXVA 回读） | 8.35 | 0.95 | 8.30 | 9.96 | 10.87 | 12.96 |
| e2e（采集→解码完成） | 20.19 | 2.84 | 20.00 | 23.00 | 33.00 | 40.00 |

- 第二次 20 s 重复：cap 0.91 / 2.83 / 4.09（p50/p95/p99）、enc 9.23 / 11.67 / 12.47（mean 8.93，
  σ 2.26，max 27.07）、write 0.21 / 0.34 / 0.48、dec 7.90 / 9.53 / 10.22（mean 7.94，σ 0.89，
  max 12.41）、e2e mean 19.80 / σ 2.64 / p50 20 / p95 23 / p99 31 / max 40；两次一致。
- `send_q`（采集完成→写任务取走，含 enc_q+enc+out_q 的重叠口径）p50 9.32–9.34、p95 11.78–11.83、
  p99 12.98–17.83、max 27.2–28.7 ms，与 enc 基本一致，说明编码是唯一主耗时。
- 非重叠链路中位数：cap_wait 0.02 + cap 0.89 + enc_q 0.03 + enc 9.24 + write 0.22 +
  传输/收包 ≈1.1 + dec 8.30 ≈ 19.8 ms ≈ e2e p50 20 ms。
- 稳态 30 s 非日志运行：27 个稳态秒内 e2e p50 17–21（均值 19.5）、p95 20–31（均值 22.3）、
  p99 20–38（均值 23.3）、逐秒 max 21–41；其中 2/27 秒 max>30 ms（38 / 41 ms）、4/27 秒 >25 ms。
  解码逐秒 p50 7–8、max 9–12 ms；帧间隔无 ≥500 ms。

### 7.3 波动来源

- **编码偶发单帧尖峰**：稳态约每 2–4 秒出现一次 enc 25–27 ms（常态 9 ms，约 +16.7 ms ≈ 一个
  60 Hz 帧周期）；该帧触发 e2e 36–41 ms，且下一帧因管线相位顺延 e2e 31–34 ms（`recv_q`
  升至 ~9–10 ms）。其余阶段尾部很小：cap ≤5.6 ms、write ≤1.5 ms、dec ≤13 ms。
  第一轮 16 s 稳态 6 次、第二轮 16 s 稳态 12 帧 e2e>28 ms（约 1.5–2% 帧），与 30 s 运行
  2/27 秒的尖峰密度一致。来源集中在 NVENC 异步输出/GPU 调度，未观察到队列积压
  （out_q≈0、enc_q p99 <0.15 ms）。
- **采集 `cap` 尾部 3–4 ms**：60 Hz 合成器相位与采集 tick 不同步，p50 0.9 ms、尾部
  3–4 ms，未出现 >6 ms 的稳态采集卡顿。
- **冷启动（前 4 s，独立于稳态）**：首帧 IDR ~350 KB；随后高熵 P 帧因初始 QP/码控尚未
  收敛出现 4.37 MB、2.97 MB、1.68 MB、1.35 MB 的突发大帧（约 1 s 内 9.6 MB），
  编码 13–21 ms、write 9–17 ms、解码 15–41 ms；e2e 最坏 126–195 ms（不同轮次），
  首秒仅出 4–7 帧，帧间隔 max 332–677 ms（≥100 ms 3–5 次、无 ≥500 ms）。约 2 s 后
  回落到 70–140 KB/帧、~42–43 Mbps。整场 30 s 汇总因此为 e2e p50 19 / p95 22 / p99 31 /
  max 126 ms（均值 19.57、σ 5.66），其中 p99/max 主要被冷启动拉高。

### 7.4 吞吐与限制

- 窗口重绘实测 60.8–61.0 Hz，但编码/收帧稳定在 **56–58 fps**（稳态均值约 57 fps，约 95%），
  非日志 30 s 整场 53.0 fps（含冷启动）；丢帧 0、IDR 1 张 / 30 s、无补丁模式。
- 与 1080p（H.265 4K→1080p 回环）对比：4K 编码 p50 9.24 vs 4.65 ms、解码 p50 8.3 vs 2.8–3.1 ms、
  e2e p50 20 vs 10 ms；4K 下解码 DXVA 回读与编码是主要成本，采集/传输/队列仍 <1.5 ms。
- 待优化项（本轮仅测量，未改动生产代码）：① 冷启动码控收敛前的大帧突发与第二 IDR
  （初始 QP 过高/码控未预热）；② 稳态每 2–4 秒一次的编码 26 ms 尖峰（NVENC 异步输出/
  GPU 调度，+1 帧周期）；③ 60 fps 采集 tick 与 60 Hz 合成相位错位导致 ~5% 拍未取到新帧
  （57 fps 而非 60 fps）；④ 真实客户端零拷贝上屏/GUI present 阶段的延迟未在本压测覆盖。

## 8. 2026-12-23：编码输出改事件推送模型（消除 26 ms 稳态尖峰）

### 8.1 根因

第 7 节实测的 26 ms 稳态编码尖峰由两段叠加：

1. **等待预算被取整缩短**：`wait_slice_ms` 用 `as_millis()` 向下取整，`deadline = now + 12ms`
   后立刻算 `remaining` 必略小于 12 ms → 实际只等 11 ms；稳态 collect 尾部 10.8–12.75 ms
   正好踩线触发超时。
2. **超时后的恢复放大**：超时后帧留在编码器；下一拍的工作项先提交新帧，再把旧帧 + 新帧
   一起收完才回执，旧帧被压后约 8–9 ms（新帧的收集耗时），`enc_us` 记成 26–27 ms、
   e2e 36–41 ms，新帧也被连带推迟。

### 8.2 改动

- **接口**（`remote/media/codec.rs`）：`VideoEncoderApi` 新增 `supports_push_output()`
  （默认 `false`；NVENC 适配器在异步启用时返回 `true`）。
- **编码线程 actor**（`remote/engine/controlled/encode.rs`）：
  - `rt-encode` 指令分 `Work`（旧同步/旧 deferred/创建重建，oneshot 回执）与
    `PushSubmit { ticket, frame, idr, rates }` / `PushDrain`；推送结果经无界事件通道
    `PushEvent { generation, kind: Packet{ticket, packet, encode_us} | Error | Drained }` 推回。
  - `PushSubmit`：`apply_online_rates` → `deferred_submit` → **无逐帧预算/超时**，阻塞
    `deferred_collect(500ms 仅防挂死)` 到 `deferred_pending()==0`，输出一就绪立刻推
    `Packet`；整体 3 s 无输出按驱动故障错误事件处理。每次提交后收干净再处理下一条指令，
    任一时刻至多一帧在飞。
  - 新创建的编码器在 `Work` 首帧强制 `CollectPlan::All`，避免推送首帧残留。
- **编码任务**（`encode.rs` `encode_loop`）：改为 `tokio::select!` 同时消费采集任务与
  推送事件，`Packet` 到达即按 `ticket`/FIFO 配对 `FrameMeta` 调 `EmitState::handle` 写出，
  不再等下一采集拍；新增 `PUSH_MAX_IN_FLIGHT=2` 与出站队列槽位预留（`out.capacity()`
  必须大于在飞帧数），超限按编码前跳过并保留关键帧/强制编码请求；`PushEvent::Error`
  沿用「丢弃挂起帧 → 保留请求 → 下一帧重建」；新增 `drain_push` 作为重建/配置变化/
  退出前的排空屏障；看门狗改为在飞帧超 3 s 重启 actor（事件带 generation，旧线程迟到
  事件被忽略）。旧的同步/旧 deferred 路径逐位不变。
- **win-video**（`nvenc/encoder.rs`）：`wait_slice_ms` 改向上取整（12 ms 不再变 11 ms，
  补单测）。`libseg` 下 `rt-encode` 线程沿用既有 `NvencEncoder` 异步 API，无需改驱动调用。
- **适配器**（`client-gui/remote/win_video.rs`、`loopback_bench.rs`）：`NvencAdapter` /
  `NvencBenchAdapter` 声明 `supports_push_output()`；GPU 缩放环、直通纹理 hold 的释放仍
  在 `deferred_collect` 弹出时完成，生命周期不变。

### 8.3 实测（RTX 5070 Ti 4K60 `motion` H.265 native，WGC-GPU，1 ms 回环，≥5 s 稳态）

逐帧日志（`RUST_TUNNEL_LATENCY_LOG=2`，20 s，848 稳态帧）各阶段与第 7 节旧模型对比：

| 阶段 (ms) | 新：均值 / σ / p50 / p95 / p99 / max | 旧（第 7 节）p50 / p99 / max |
|---|---|---|
| cap | 1.36 / 0.79 / 1.02 / 2.94 / 4.13 / 5.93 | 0.89 / 3.38 / 5.58 |
| enc_q | 0.05 / 0.13 / 0.04 / 0.09 / 0.20 / 3.61 | 0.03 / 0.09 / 11.68 |
| enc | **7.33 / 1.37 / 7.08 / 10.17 / 11.63 / 13.29** | 9.24 / 12.49 / **27.09** |
| write | 0.21 / 0.12 / 0.19 / 0.36 / 0.63 / 2.07 | 0.22 / 0.55 / 1.50 |
| recv_q | 0.02 / 0.15 / 0.01 / 0.01 / 0.03 / 3.42 | 0.00 / 3.47 / 10.30 |
| dec | 6.88 / 0.79 / 6.73 / 8.39 / 9.41 / 10.74 | 8.30 / 10.87 / 12.96 |
| e2e | **17.38 / 2.07 / 17.00 / 21.00 / 23.00 / 30.00** | 20.00 / 33.00 / 40.00 |

- 稳态 **enc 最大 13.29 ms，26–27 ms 尖峰完全消失**（两轮 20 s 逐帧均无 >15 ms 编码）；
  e2e p99 33→23 ms、σ 2.84→2.07 ms；稳态 >28 ms 的帧仅 2/848。
- 非日志 30 s 两轮（≥5 s，逐秒）：e2e p50 14–20、p95 16–23、p99 18–25、逐秒 max 19–27，
  **两轮均 0 秒 max>28 ms**；稳态平均 **59.2–59.3 fps**（旧 57.0 fps）；整场汇总 e2e
  p99 23 / 26 ms（旧 31 ms），丢帧 0、IDR 1 张、无会话异常。
- 冷启动（前 4–5 s）仍是初始码控大帧突发：e2e 最坏 183–194 ms、前 4 s 内仍有
  3–4 帧长尾，与本轮推送模型无关，留待后续「码控/QP 预热」专项处理。
- 回退路径（`RUST_TUNNEL_NVENC_ASYNC=0 RUST_TUNNEL_DEFERRED_ENCODE=0`）6 s 运行正常，
  旧同步路径无回归。

### 8.4 验证

| 项目 | 结果 |
|---|---|
| `cargo test -p rust-tunnel-remote --lib --target x86_64-pc-windows-gnu` | **695 passed / 0 failed / 3 ignored**（含新增 3 项推送模型单测：立即出包、错误重建并保留 IDR、几何变化排空顺序） |
| `cargo test -p rust-tunnel-win-video --lib` | 215 passed / 0 failed / 5 ignored |
| `cargo test -p rust-tunnel-client-gui --bin rust-tunnel-client-gui` | 328 passed / 0 failed / 4 ignored |
| clippy `-D warnings`（remote lib+tests、win-video lib、client-gui bin、loopback_bench example） | 通过 |
| `rustfmt --check`（本轮改动文件） | 通过 |


---

## 9. 2026-12-26：最大化/最小化浏览器瞬间画面发糊

现场：本机远程 WORK-PC（4K 原生档 `Native` / 60 fps / H.264 / 60 Mbps 上限），在对端最大化/最小化
浏览器时画面明显发糊，要 1 秒多才恢复清晰。

### 9.1 真机探针（4K60 H.264 NVENC 原生 60 Mbps）

在 `win-video/nvenc/encoder.rs` 用真机测试驱动 3840×2160@60 的 BGRA 输入：静态文本桌面 10 帧 →
10 帧整屏切换（模拟最大化动画，每帧换内容）→ 新画面静止 90 帧（66 ms 保活），逐帧记录字节、
驱动 `frameAvgQP` 与 `AdaptiveQp` 当前 QP 上限。

改前（HEAD `da6e3f66`）：

- 切换第 1 帧起自适应 QP 上限 20→26→38→44→46（约 250 ms 拉满）：切换帧以 QP 32–46 编出
  1.1–3.1 MB，4K 文本在 QP 30 以上已不可读；动画帧与紧随其后的静止参考帧都是糊的。
- 画面静止后要 4 个安静窗口（≈1 s）才回落 20（干净时的回落），回落瞬间编码器吐一张 4.5 MB
  整屏补齐帧（QP 20），该帧又计为超预算把上限顶回 26 约 0.8 s；GDR 刷新条纹（78 KB/帧）到
  t≈4.9 s 才开始。
- 从切换开始到收到清晰整屏帧 ≈ **1.3 s**。

另外实测：驱动在 `NV_ENC_LOCK_BITSTREAM` 里**不填** `intraMBCount / interMBCount / averageMVX/Y`
（恒为 0，只填 `frameAvgQP / frameSatd`），所以 `classify_content` 的 `TextUi` / 准静止分支在真机
上不会命中，非静止窗口一律按 `HighEntropy` 处理——「内容自适应 QP（W2-3）」实际退化为旧的
「字节/预算」策略。这是后续单独修复的方向（需要换统计来源），不在本次改动内。

### 9.2 改动（`crates/win-video/src/nvenc/encoder.rs`）

| 改动 | 说明 |
|---|---|
| `QP_RAISE_HOLD`（300 ms，墙钟） | 超预算必须**持续**这么久才允许把 QP 上限从画质地板抬起来（首个超预算窗口不再立刻 +6）；一次性整屏切换动画仍按 QP 20 编，不再被 QP 38–46 量化。上限已高于地板时不再拦；`set_peak_bps` 砍码率（QoS 降档）直接旁路，收敛不延迟 |
| `STATIC_QUIET_WINDOWS_TO_RECOVER = 2` | 真正静止（逐像素不变、单帧 ≤16 KiB、均值 ≤4 KiB）的回落门槛 4 窗 → 2 窗，静止后约 0.4 s 收回画质地板并出补齐帧；非静止/切换间隙场景仍用原来的 4 窗门槛防 QP 振荡 |
| 单测时钟 | `AdaptiveQp` 的「超预算持续多久」用线程局部假时钟（单测每次取时刻 +100 ms），300 ms 门槛可确定演算；窗口时长仍由帧数先到关窗 |

### 9.3 改后真机结果（同场景、真实时钟）

- 切换前 9 帧（≈300 ms）QP 保持 20，仅动画尾帧升到 26 → 32；静止后 0.4 s 回 20、0.5 s 时出新画面：
  从切换开始到清晰整屏帧 ≈ **0.5 s**（改前 ≈1.3 s），且切换期间的帧不再是糊帧。
- 代价：画质地板下的整屏切换帧更大（高密度文本探针 6.5 MB/帧，实际桌面小得多）。真实会话里
  被控端 `EncodeBudget` 令牌桶按链路预算在编码前跳过超额可选帧（不破坏参考链），表现为切换动画
  少几帧、停在屏幕上的每一帧都是清晰的。
- 验证：`cargo test -p rust-tunnel-win-video --lib --target x86_64-pc-windows-gnu`
  **218 passed / 0 failed / 5 ignored**（含新增 `transient_fullscreen_switch_does_not_raise_qp_from_floor`）；
  `cargo clippy -p rust-tunnel-win-video --lib -- -D warnings` 通过。



---

## 10. 2026-12-26（补）：被控端是 Intel QSV 时的同款发糊

WORK-PC（被控端）走的是 **Intel® Quick Sync Video H.264 Encoder MFT**（集成显卡采集 + MFT 编码），
不是 NVENC，所以 §9 的 NVENC AdaptiveQp 改动对它无效；单独用本机 Intel Graphics 做了 MFT 真机探针
（同款「静态文本桌面 → 8 帧整屏切换 → 新画面静止」序列，解码回 RGBA 算与源图的 MAD）。

### 10.1 根因

1. **`CODECAPI_AVEncVideoMaxQP` 的 `IsSupported` 在 QSV MFT 上是假阴性**：`IsSupported` 返回失败，
   但 `SetValue(20)` 成功且 `GetValue` 回读 `UI4(20)`；`configure_codec_defaults` 原来按
   `IsSupported` 跳过 → QSV 停在驱动默认 **`maxQP = 51`**（`AVEncCommonQuality` 在 QSV 上只写不可读，
   质量下限完全靠它兜不住）。
2. 结果：整屏切换帧被 QSV 码控量化到高 QP（1080p 探针：切换帧仅 334–475 KB，静止后 MAD **25.4**），
   靠后续 P 帧残差逐帧补回来 —— 1080p 要 **~40 帧（约 2.5–3 s）** 才回到 MAD < 1。
3. QSV 的 `CODECAPI_AVEncVideoGradualIntraRefresh` 也是假阳性：`IsSupported` 成功、`SetValue` 返回
   `S_OK`，但 `GetValue` 回读恒为 0（未生效）→ `intra_refresh_enabled() == false`，没有 GDR 兜底，
   糊只能等 P 帧残差或 10 s 周期 IDR。

### 10.2 改动（`crates/win-video/src/mft_encoder/mod.rs`）

- `configure_codec_defaults`：**不再用 `IsSupported` 当门槛**，直接 `SetValue(AVEncVideoMaxQP, max_qp)`
  并用 `GetValue` 回读核对（新增 `variant_u32` 解释 `VT_UI4/VT_I4/VT_UI8/VT_BOOL`）；回读不一致或
  `SetValue` 被拒才记 debug。NVIDIA MFT（`IsSupported` 正常）行为不变。新增单测
  `variant_u32_reads_integer_and_bool_variants`。

### 10.3 真机对比（本机 Intel Graphics，H.264，60 Mbps 上限）

| 场景 | 改前（maxQP=51） | 改后（maxQP=20） |
|---|---|---|
| 1080p30 整屏切换帧 | 334–475 KB | 1.20 MB（按 QP 上限编，整帧清晰） |
| 1080p30 切换完成首帧 MAD | 25.4（糊） | **1.84**（与稳态 ~0.9 同一量级，无糊帧） |
| 1080p30 回到 MAD<1 的耗时 | ~2.5–3 s | 立即（0 帧） |
| 4K60 整屏切换帧 / MAD | 未测（同机制） | 4.8 MB / **1.84**，之后立即稳态 ~1.38 |
| `after-init MaxQP` | `51` | `20` |

- 已有质量地板路径（NVENC `MAX_QP=20`）与此一致；QSV 现在同样把整屏切换帧按画质地板编，突发由被控端
  `EncodeBudget` 令牌桶在编码前跳过超额可选帧来削峰（与 §9 相同取舍）。
- 验证：`cargo test -p rust-tunnel-win-video --lib --target x86_64-pc-windows-gnu` → **219 passed / 0 failed / 5 ignored**；
  `cargo clippy -p rust-tunnel-win-video --lib -- -D warnings` 通过。


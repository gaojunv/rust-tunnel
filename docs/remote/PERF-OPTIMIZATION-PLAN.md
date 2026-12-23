# 远程控制全链路性能优化方案（流畅度 / 延迟 / 资源占用 / 弱网稳定性）

> 日期：2026-12-19
> 范围：`crates/remote`（会话、传输、QoS、可靠层）、`crates/win-video` / `crates/mac-video` / `crates/mac-capture` / `crates/win-audio`、`crates/client-gui/src/remote`、`crates/android-video` / `crates/android-jni` / `crates/controller-core`、`crates/remote-access`（中继）。
> 依据：仓库代码与既有实测记录（`docs/windows/WINDOWS-REMOTE-PERF.md`、`docs/remote/REMOTE-LATENCY-REVIEW.md`、`docs/android/ANDROID-REMOTE.md`、`docs/remote/PUNCH-STRATEGY.md`），以及对 ToDesk、网易 UU 远程、Parsec、Moonlight/Sunshine、RustDesk、WebRTC/QUIC 公开资料的对标。本文是**方案**，不是实测报告；文中「当前」均指代码事实或仓库已有记录。

---

## 0. 结论摘要

前两轮优化（2026-11-16 队列/非阻塞/IDR 治理、2026-12-16 两轮 4K60 流畅性修复）已经消掉了「吞吐型深队列」「QoS 连砍」「DXVA 核显抢占」「NV12 打包」这几类大头问题：局域网 1080p/4K60 直连的瓶颈已经不在管线缓冲。剩余的体验差距集中在 **6 个结构性问题**，它们分别对应后面的工作流（W1–W7）：

| 编号 | 结构性问题 | 现状证据 | 影响 | 归属 |
|---|---|---|---|---|
| S1 | **单字节流多路复用，帧粒度调度**：一个 100–300 KB 的视频帧在写任务里写完之前，音频/输入/控制帧无法插队；只能靠「裁剪陈旧音频」兜底 | `controlled.rs` `writer_loop` 五档队列；`ANDROID-REMOTE.md` §9.3 明示「单字节流上音频/控制帧无法插进大画面帧内部」 | 大帧突发时输入回显与声音被拖 20–100 ms；中继/TCP 路径上尤其明显 | W1-1 |
| S2 | **缺段级抗丢包与发送节奏**：无 FEC、无段级 pacing、无帧级 NACK；`DELAYED_ACK = 50 ms`、`RTO_MIN = 200 ms`、只有 1 RTT 一次 TLP；丢包恢复主要靠请求 IDR（150–400 KB 尖峰） | `reliable.rs` 常量；`REMOTE-LATENCY-REVIEW.md` P1-2 | 3–10% 丢包下画面频繁冻结/尖峰；弱网可用性远低于 ToDesk 宣称的「5% 无感、30% 可用」 | W1-2 ~ W1-5 |
| S3 | **没有软件 H.264 回退**：硬件 H.264/H.265 都不可用时直接落到 VP9 4:4:4 软件编码（现场 HD 630 1080p 约 113 ms/帧、9 fps） | `codec.rs` `choose_codec`；`REMOTE-LATENCY-REVIEW.md` P0-3（明确「未纳入本轮」）；仓库无 x264/OpenH264/MFT 软件编码依赖 | 虚拟机、老核显、嵌套远控、驱动异常时体验断崖；这是最大的单点体验悬崖 | W2-1 |
| S4 | **资源占用没有预算、没有治理**：采集/编码/解码每帧 `spawn_blocking`（COM 反复初始化、对象跨池线程迁移）、帧打包多份拷贝、整帧 clone、每帧大块 Vec 分配释放；静止桌面仍以 15 fps 整帧保活（约 1–2 Mbps） | `controlled.rs` L12/L672–685、`controller.rs` L2786、`ANDROID-REMOTE.md` §8.3；前次审查 P2 列表 | CPU/GPU/内存/功耗无上界；笔记本续航、低配机、多会话并发吃亏；「静止也占 1–2 Mbps」与 ToDesk「静止 < 50 kbps」差距明显 | W6、W3-4 |
| S5 | **上屏路径未完全零拷贝、帧节奏策略不统一**：Windows 走 wgpu 着色器（NV12 仍经 staging 上传），macOS 依赖 VideoToolbox 回读；迟到帧策略在「隐藏（冻结）」与「全部呈现（慢放）」之间摆动 | `nv12_renderer.rs`、`controller.rs` L2864、`WINDOWS-REMOTE-PERF.md` §5.1 根因 3 | 4K 下多 3–10 ms 与额外拷贝；追平期间要么冻结要么跳变；120/144 Hz 屏没有利用 | W4 |
| S6 | **弱网降级是「码率/帧率/分辨率」二维阶梯，没有分层编码、没有内容分级、没有会话级自愈**：恢复依赖 1 s 节拍与请求 IDR；断线重连要重新握手；中继无多节点择优/切换；无漫游（Wi-Fi↔热点）保持 | `qos.rs`（AIMD + 容量探测）、`controller.rs` `KeyframeGate`、`signaling.rs` 单中继 | 极端网络下「降得下去、回得慢」「一次丢包 1 s 冻结」「换网即断」；长时间运行稳定性无自动化验证 | W1-5、W2-5、W7 |

**一句话路线**：先用 Phase 0 把度量与压测矩阵固化（否则无法验收），然后 **Phase 1 改传输**（分片/抢占调度 + FEC/NACK/pacing + 延迟梯度带宽估计，协议 v13），**Phase 2 改编码与上屏**（软件 H.264 回退、专用线程与零拷贝、intra-refresh、静止零码率、A/V 同步），**Phase 3 做高阶能力与稳定性工程**（分层编码、虚拟屏、HDR/4:4:4、AV1、24h soak、漫游与会话续传）。

---

## 1. 基线与不变量

### 1.1 当前管线（Windows 被控端 → 控制器）

```text
[采集线程/pacer]  WGC/DXGI GPU 零拷贝 ──(变化检测 320x180 / 脏矩形补丁)──┐
                                                                          │ 有界 2 (SCREEN_QUEUE)
[编码任务]  NVENC / QSV-MFT / (无硬件 → VP9 4:4:4 软件) ◀── 在线重配码率/帧率/QP ── QoS
                                                                          │
[发送任务 writer_loop]  五档优先队列 close > ctrl > audio > screen > file
      └─ 大帧分块 pacing(≥192 KiB, 32 KiB/块) ─ 单字节流 (TCP / 中继 / UDP 可靠层)
                                                  │
[控制器]  读循环 → 解码队列 40 深(时间戳老化) → spawn_blocking 解码(DXVA / VT / MediaCodec / VP9)
      → FrameSink: 全帧/补丁 → CompositeFrame → wgpu NV12 着色器(+CAS/FSR) / Android Surface → swap
      └─ 1 s QosFeedback {rtt, recv_kbps, decode_ms, backlog} + 积压≥4 时 150 ms 即时反馈
[音频]  WASAPI loopback → Opus 96 kbps / 20 ms → 同一字节流(Lane::Audio) → 抖动缓冲 60–120 ms → WASAPI
```

关键参数（当前值）：`SCREEN_QUEUE = 2`、`DECODE_QUEUE = 40`（60 fps 约 660 ms 突发吸收）、`PACING_MIN_FRAME_BYTES = 192 KiB`、`PERIODIC_KEYFRAME_INTERVAL = 10 s`、`KEYFRAME_DEDUP_WINDOW = 200 ms`、`DEFAULT_FRAME_RATE = 30`（2026-11-16 用户决定保持默认 30，不改成 60）、码率档位 2 / 6 / 10 / 60 Mbps（Smooth / Balanced / Hd / Native）、编码宽度默认封顶 1920（Native 档 3840）、QP 地板 20 / 自适应上限 46、可靠层 `MAX_RECV_WINDOW = 256` 段（约 307 KB 在途）、`DELAYED_ACK = 50 ms`、`RTO_MIN = 200 ms`。

### 1.2 既有实测基线（摘自 `WINDOWS-REMOTE-PERF.md` 第二轮，4K60 H.265 / NVENC / WGC-GPU / DXVA / 本机回环）

| 场景 | 编码/解码 fps | e2e p50 / p95 / max (ms) | 备注 |
|---|---|---|---|
| 4K60 动画稳态 | 59.1 / 54.7 | 26 / 46 / 138 | 0 丢包 |
| 4K60 高熵视频稳态 | 58.0 / 53.6 | 27 / 36 / 145 | 0 丢包 |
| 4K60 快速 toggle | 45.0 / 42.5 | 25 / 37 / 145 | 编码前跳过 0 |
| 20 Mbps 限速 + 4K60 视频 | 57.7 / 51.7 | 41 / 174–180 / 263 | 0 丢包 |
| 10 Mbps 限速 + 4K60 视频 | 57.3 / 51.4 | 44–46 / 318–351 / 445 | 0 丢包 |
| 5 Mbps 限速 + 4K60 视频（极端） | 52.2 / 51.7 | 38 / 1184 / 1253 | 丢包 55（10.6%），首秒探针有一次 ~1.2 s 排空尾 |
| 安卓控制端 4K60 toggle（中继） | 56.3 / — | 中位 24 / 最大 34（稳态） | 0 丢帧；present_ms 1–2 ms |

编码 `enc` p50 6.2–6.5 ms / p95 8–9 ms，采集 p50 2.3–2.8 ms，解码 `dec` p50 10–12 ms / p95 12–14 ms。既有短板：5 Mbps 档恢复尾、测试全是**回环**（真实链路丢包/抖动/漫游/长稳几乎未覆盖）。

### 1.3 不可破坏的不变量（任何优化都必须保持）

1. **编码后的帧绝不丢弃**：时域参考链一断，后续 P 帧永远解不出；背压出口只能在编码之前。
2. **在线重配置不重建编码器、不插 IDR**：普通码率/帧率步进不触发关键帧；只有几何变化（分辨率）才重建 + IDR。
3. **解码侧参考链状态机**：序号断层 → 丢弃后续 P → 等 IDR → 400 ms 起指数退避限频，这条不能绕开，只能让「等 IDR」更快、更少。
4. **协议版本硬相等**：新消息/新帧格式一律抬版本号（当前 v12），先铺客户端再抬服务端门禁；已冻结结构（`Hello`/`HelloAck`/`DisplayInfo`、段头 27 字节、心跳等）不动。
5. **静止画面也发心跳**：中继 30 s 空闲超时依赖心跳与保活消息。
6. **默认帧率 30 不擅自改**：动态帧率/刷新率跟进只能作为用户可选项或按显示器刷新率的「上限」，不能改默认值。

---

## 2. 对标：成熟方案的关键做法

| 维度 | ToDesk | 网易 UU 远程 | Parsec / Moonlight | WebRTC / QUIC 生态 | 我们现状与差距 | 采用策略 |
|---|---|---|---|---|---|---|
| 传输引擎 | 自研 ZeroSync（源自直播 RTC）：拥塞预测、发包节奏控制、接收侧重排与抖动缓冲、多层抗弱网；对外宣称 30% 丢包可用、5% 丢包无感 | 依托网易游戏加速网络（200+ 布点）、P2P 优先、绕不开走专网节点 | Parsec：UDP 上 NACK + 小 FEC、极低延迟；Moonlight：帧切片（slice）+ 帧级 FEC（可调百分比）+ 帧节奏整形 | GCC（延迟梯度拥塞控制）、NACK/PLI/FIR、FlexFEC/ULPFEC、SVC（VP9 L3T5）、QUIC 多流 + 连接 ID 漫游 | 自研 TCP 式 ARQ over UDP + 应用层 AIMD（1 s 反馈 + 150 ms 即时反馈）；无 FEC、无段级 pacing、无帧级 NACK、单字节流 | 保留 AIMD 作应用层 ABR，传输层补：**分片抢占调度 + FEC + 帧级 NACK + 延迟梯度带宽样本 + 连接 ID 漫游**（W1） |
| 编码 | 自研编解码 + GPU 直通（采集 <5 ms、编码 <8 ms）；「灵活参考帧」抗丢包；**桌面内容编码**（静态 <50 kbps、办公 <200 kbps）；4K60 / 2K144 | 4K / 144 帧、4:4:4 真彩、HDR 三项独立可选；「超级屏」虚拟显示突破物理屏限制 | Parsec 强制 4:4:4 H.264、NVENC 低延迟预设；Moonlight 以 H.264/H.265/AV1 + 硬件编码为主 | H.264/H.265/VP9/AV1，分层（temporal/SVC）、intra-refresh、ROI | H.265 > H.264 > VP9 4:4:4；硬件 NVENC/MFT/VT/MediaCodec + 软件 VP9；**无软件 H.264**；无 AV1；无 4:4:4 硬件；HDR 仅做 HDR→SDR 色调映射；自适应 QP、在线重配已有；静止桌面保活 15 fps 整帧 1–2 Mbps | **软件 H.264 回退（P0）**、intra-refresh 替代周期 IDR、内容分级编码、静止零码率、AV1/4:4:4/HDR 作为 P2（W2） |
| 采集 | GPU 显存直采、无需 CPU 介入 | 虚拟屏 + 可变分辨率/刷新率 | Parsec 支持虚拟显示器；Moonlight 依赖主机 GPU 捕获 | — | WGC GPU 零拷贝（Win，主路径）、DXGI（安全桌面回退）、SCK（macOS）；无虚拟屏；静止时仍按节拍抓取 | 事件驱动采集 + 静止停帧；虚拟显示（P2）；macOS SCK 验收与 NV12 直出（W3） |
| 解码/呈现 | 并行编解码架构；硬件加速 | — | Parsec 低延迟呈现；Moonlight 主机/客户端帧节奏整形 | — | DXVA 独显优先、NV12 wgpu 着色器 + CAS/FSR、Android Surface 直出；Windows 仍 staging 上传 | D3D11 共享纹理直出到交换链、Metal/IOSurface 直出、统一帧节奏策略（W4） |
| 音频 | 实时音频通路 | — | — | Opus + in-band FEC + DTX + 自适应 jitter buffer | Opus 20 ms / 96 kbps、固定档位 jitter buffer 60–120 ms、无 A/V 同步、与视频同一字节流 | 独立高优 lane + Opus FEC/DTX + 抖动感知缓冲 + A/V 同步（W5） |
| 弱网策略 | 自适应码率 + 抗丢包 + 专网调度 | 弱网先降码率保流畅、恢复后快速切回 4K；切后台会话不中断 | 阶梯式降分辨率/码率/帧率 | SVC 按层丢弃、GCC 快速探测回升 | AIMD 1 s 冷却、容量探测起步 12 Mbps、`delivered_peak` 比例回升；无分层、无丢包分级 | 降级阶梯矩阵 + 分层/帧优先级 + 快速回升 + 冻结自愈 + 漫游（W7） |

**借鉴但不照搬**：

- 不引入完整 WebRTC/ICE Full/DTLS/SRTP 栈（与现有一次性 token + AEAD 会话层冲突，升级成本大）；只借「ICE-lite 候选（已做）+ 段级调度 + FEC/NACK + 延迟梯度估计」这几件组件。
- 不引入自研专网/节点调度（ToDesk/UU 的基础设施壁垒学不来）；能做的是**中继多候选择优与故障切换 + P2P 优先**（打洞已在 `PUNCH-STRATEGY.md` 中升级到 P0–P6）。
- 不照搬 Parsec 的「强制 4:4:4」：4:4:4 只对文字/设计场景有价值，且硬件编码普遍不支持 4:4:4；保持 `prefer_444` 选项（VP9），新增硬件 4:4:4 作为可选高档位（P2）。

---

## 3. 优化工作流

### W1 传输层：从「可靠字节流」走向「低延迟数据报通道」（P0，最高杠杆）

#### W1-1 消除 lane 队头阻塞：帧分片 + 优先级抢占调度（协议 v13）

- **问题**：`SessionFrame` 以整帧为单位进 writer 的五档队列，一条大视频帧的字节在单条流上写完之前，后面的 `Lane::Audio` / 控制帧出不去。目前只靠 `AUDIO_STALE_BACKLOG = 4` 裁剪陈旧音频兜底（见 `ANDROID-REMOTE.md` §9.3）。
- **方案**：在「帧」与「段（≤1200 B）」之间加一层**分片层**（新 `Lane::Chunk` 或帧内 chunk 头，建议直接进 v13 帧格式）：
  - 发出的一帧被切成 `ceil(len/1200)` 个 chunk，每个 chunk 带 `frame_id / chunk_idx / chunk_count / frame_lane / frame_bytes`；
  - 调度器**段粒度**优先：控制/输入（最小段、最高优）> 音频 > 视频关键 chunk（IDR 的前若干 chunk 用于尽早启动解码）> 视频 P 帧 > 文件；
  - 同一帧内 chunk 顺序发送；不同 lane 之间可抢占；接收侧按 `frame_id` 重组完整帧后再交给既有 `SessionCodec`（帧级 AEAD 不变，chunk 不单独加密，或 chunk 级 AEAD 加 nonce 派生——前者改动最小，推荐先做前者）；
  - 这层同时把「UDP 可靠层是字节流、没有消息边界」变成「天然知道帧边界」，后续 NACK/FEC/pacing 都直接受益。
- **落点**：`crates/remote/src/session.rs`（帧格式/版本 13）、`controlled.rs::writer_loop` 与 `OutboundQueues`、`controller.rs` 读循环、`reliable.rs` 的 `push_app_data` 边界；`remote-access/relay.rs` 中继透明转发不变（中继只看字节）。
- **收益**：大帧突发期间输入回显与音频延迟从「一帧写出时间（可达 30–100 ms）」降到「一个段（<1 ms）+ 调度延迟」；为 W1-2/3/4 铺路。
- **风险**：协议版本升级（双端同版本，已有发布流程）；分片/重组的状态机与内存上界（每帧 chunk 表复用，单帧 ≤16 MiB 上限沿用）。
- **验收**：注入 200 KB 帧在写的同时下发音频/输入，控制器侧音频到达抖动 p95 < 10 ms、输入回显不被该帧推迟；新增回归：`large_frame_does_not_block_audio_or_control`。

> 备选（低成本过渡，不抬版本）：TCP/中继路径上为 audio/control 开第二条独立连接；UDP 路径上按 lane 逻辑复用同一 socket + conn_id。缺点是 NAT 映射/中继会话要双开，复杂度并不低，因此**推荐直接做分片层**，一次解决 UDP/TCP/中继三条路径。

#### W1-2 抗丢包：帧级 NACK + 自适应 FEC

- **问题**：一次丢包 → 接收侧参考链断 → 发 `RequestKeyframe` → 等 150–400 KB IDR（6 Mbps 上 200–530 ms）→ 期间冻结。3–10% 丢包时进入「IDR 风暴 ↔ 冻结」振荡。
- **方案**：
  1. **帧级 NACK**：接收侧在 chunk 层（W1-1 后）检测到缺 chunk 立即回报 `Nack{frame_id, chunk_bitmap}`，发送侧按 IDR/小帧优先重传**丢失 chunk**而不是整帧/整 IDR；NACK 限频（每 RTT 窗口每帧最多 2 次）防 NACK 风暴；RTO 自适应 `min = max(1.5×SRTT, 20 ms)`，静止/无丢包时关闭。
  2. **自适应 FEC**：按链路测得丢包率 `p` 在视频帧内加 Reed-Solomon / 小尾巴 FEC：`p < 0.5%` 关闭；`0.5–2%` 仅对 IDR 与「最近 500 ms 内丢过包的帧」加 10%；`2–10%` 全视频帧 15–25%；`>10%` 交给 NACK + 降码率，不堆冗余。用**帧内横向 FEC**（同帧 chunk + m 个校验 chunk），不跨帧，延迟代价为零（组齐即可发），解码侧缺 ≤m 个 chunk 时本地恢复，不走请求 IDR。
  3. **丢弃「等 IDR」**：参考链断后，**先尝试 NACK 补帧**；只有 NACK 重试超时（≥ 1.5 RTT 或 2 次）才发 `RequestKeyframe`。把「丢 1 个包 = 一张 IDR」变成「丢 1 个包 = 1 个 chunk 重传」。
- **落点**：`reliable.rs`（chunk 级选择性确认/NACK 编码；当前只有 SACK 位图 `ack_bits`，可扩展）、`controller.rs` 解码队列前的重组/恢复路径、`controlled.rs` 的编码后分片与 FEC 生成。
- **收益**：5% 随机丢包下冻结次数从「每次丢包一次 300 ms–1 s」降到「偶发 1 个 RTT 的 chunk 补传（< 50 ms）」；对标 ToDesk「5% 无感」。
- **验收**：回环压测注入丢包 1% / 5% / 10%（现有 `loopback_bench` + 可靠层 impairment 模拟器扩展），要求 5% 丢包下 e2e p95 < 150 ms、IDR 请求速率 < 1 次/5 s、无 >200 ms 冻结；10% 下仍能维持 ≥ 30 fps 且不冻结 >500 ms。

#### W1-3 发送节奏：段级 pacing + 即时 ACK

- **问题**：当前大帧 pacing 在帧粒度（`PACING_MIN_FRAME_BYTES = 192 KiB`，块间 sleep），4K 下每帧 60–190 KB 的 P 帧全速灌入瓶颈；TCP 风格 delayed ACK 50 ms 与 RTO 200 ms 对实时流偏保守；拥塞反馈只有 1 s 节拍 + 150 ms 即时反馈，存在「看到拥塞时队列已堆 100–300 ms」。
- **方案**：
  - 段级 pacer：发送侧令牌桶按「当前生效码率 × 1.05」放行 chunk（或每 `τ = chunk_bytes × 8 / rate` 节拍），替代帧级 sleep；与 W1-1 调度器合为一体（先优先级、再 pacer）。
  - 即时 ACK：视频段到达即 ACK（每 2 段或 10 ms，取先到），去掉视频流的 50 ms delayed ack；ACK 本身带接收窗口与最新 RTT 样本。
  - 保活段（TLP）保留并扩展到 chunk 级。
- **落点**：`controlled.rs`（`pacing_plan` 升级为段级 pacer）、`reliable.rs`（`DELAYED_ACK` 改为自适应/即时）。
- **收益**：瓶颈队列从「一帧的串行化时间」降到「一两个段」；10 Mbps 限速链路 e2e p95 预期从 330 ms 降到 < 150 ms；5 Mbps 的 1.2 s 排空尾消失。
- **验收**：20/10/5 Mbps 限速矩阵 p95 目标 ≤ 80 / 150 / 250 ms（5 Mbps 允许降分辨率后达标），无 > 500 ms 冻结。

#### W1-4 拥塞控制：延迟梯度带宽估计（应用层 ABR 保留）

- **问题**：现为「应用层 AIMD（1 s 决策 + 150 ms 即时反馈）+ 可靠层 cwnd 保守地板」；对「队列开始堆积」的感知依赖 RTT 阈值（80/100 ms）和 1 s 窗口，慢链路首秒探针仍会造成一次 1.2 s 排空；没有「排空速度」的连续估计。
- **方案**：不替换现有 `qos.rs` 的决策器，而是在其**输入**上加一个轻量带宽估计器（GCC Trendline 简化版）：
  - 发送侧给每个 chunk 打 `send_ts`；接收侧每 100 ms 用「到达间隔 vs 发送间隔」的梯度 `d(arrival)/d(send)` 判断过载（>1.1 过载，<1.0 排空），生成 `BandwidthEstimate{kbps, trend}`；
  - 把 `QosFeedback` 从 1 s 一条扩展为 `QosReport`（100–200 ms 周期，含带宽估计、排队延迟 `queue_delay_ms`、丢包率、接收速率）；`qos.rs` 的 `on_feedback_at` 保持 1 s 决策冷却（防止 2026-12-16 的连砍回归），但**可用 200 ms 样本提前触发「降一档」**并直接取 `BandwidthEstimate × 0.95` 作为目标码率，而不是靠多次对半砍；
  - 回升沿用 `delivered_peak` 比例爬坡，但把冷却对 Increase 的抖动容差从 ±5 ms 明确为窗口对齐（已有 0.995 s 抖动 bug 修复，补回归）。
- **落点**：`reliable.rs`/`controlled.rs`（chunk 时间戳与到达统计）、`controller.rs`（反馈打包）、`qos.rs`（新入口，保留现有单测与不变量）。
- **收益**：收敛时间从 3–5 s 降到 < 1 s；慢上行（5–10 Mbps）首秒不再堆 1 s 队列；恢复期不再卡在低点。
- **验收**：带宽阶跃 40→10→20 Mbps 收敛 < 1.5 s；e2e p95 在稳态限速下不超 2 个帧间隔 + 1 个 RTT。

#### W1-5 连接韧性：连接 ID 漫游 + 会话续传 + 中继择优

- **方案**：
  - **连接 ID（QUIC 风格）**：会话建立后协商 2 个 conn_id（当前/预备），对端地址变化（NAT rebinding、Wi-Fi↔5G）时按 conn_id 认会话并 `PathMigrate` 到新地址（`migrate.rs` 已有会话内迁移状态机，扩展为「地址变化触发」而非仅「中继→P2P 升级」）。
  - **会话续传（Resume）**：断线 60 s 内重连带 `session_resume_token + last_frame_seq`，跳过重新握手/密钥协商（或仅重协商密钥），被控端保留最近一个 GOP 的解码状态不可行（编码器状态无法恢复），但可**从最近 IDR 或立即新 IDR 继续**，避免全量重建会话与权限确认；目标断线恢复 < 1.5 s。
  - **中继候选与故障切换**：`RequestRelay` 返回 2–3 个候选节点（由会合服务按地域/负载给出），控制器并行探测 RTT 选最优，主节点 3 s 无响应自动切备；`relay.rs` 增加会话保持与健康心跳。
- **落点**：`signaling.rs`、`migrate.rs`、`punch.rs`、`crates/remote-access/src/relay.rs`、`docs/remote/PUNCH-STRATEGY.md` 后续阶段。
- **验收**：切换 Wi-Fi/热点后会话 2 s 内恢复画面且不重连 UI；中继节点 kill 后 3 s 内切备；漫游期间丢帧 < 1 s 且无需用户操作。

---

### W2 编码层：消除体验悬崖，减少关键帧尖峰（P0）

#### W2-1 软件 H.264 回退（最高优先单项）

- **问题**：`choose_codec` 在无硬件 H.264/H.265 时落到 VP9 4:4:4 软件编码（HD 630 1080p ≈ 113 ms/帧 ≈ 9 fps）；虚拟机、老核显、远程桌面里的远程桌面、驱动异常都会掉进去。
- **方案**：新增软件 H.264 编码后端，按优先级 **硬件 NVENC → 硬件 MFT(QSV/AMF) → 软件 H.264 → VP9 4:4:4**：
  - 候选实现：① Windows 自带 **Media Foundation H.264 Encoder MFT**（`MFT_ENUM_FLAG_SYNCMFT | SOFTWARE`，`CODECAPI_AVEncCommonRealTime`/low-latency，无新依赖，Cross-platform 不适用）；② **OpenH264**（BSD-2，与仓库 MIT/Apache 兼容，`rc` 模式、slice 模式、无 B 帧、`DISABLE_DEBLOCKING` 可调、SIMD 好）；③ libx264 `ultrafast/zerolatency`（GPL，许可风险，不推荐直接链接）。
  - 推荐：**Windows 先用 MFT 软件 H.264（零依赖），macOS/Linux 及 MFT 不可用时用 OpenH264**；统一走 `VideoEncoderApi`，`EncoderInfo.backend = "software-h264"`。
  - 参数基线：Baseline/Main、无 B 帧、slice-based 多线程（按 CPU 核数 2–4 slices）、码控 CBR/VBR、GOP 可配 + intra-refresh；目标 **1080p30 ≤ 6 ms/帧 单核**，4K30 ≤ 20 ms/帧（4 核内），1080p30 总 CPU ≤ 1.5 核。
  - 探测失败回退链也要做「运行时降级」：硬件编码器创建成功但首帧/持续超时（> 2× 帧间隔）→ 自动降级到软件 H.264 并重建（一次性代价 IDR）。
- **落点**：新 `crates/win-video/src/soft_encoder/`（或复用 `mft_encoder` 的 software 枚举路径）、`codec.rs`/`controlled.rs::choose_codec`、`client-gui/src/remote/win_video.rs` 的编码器工厂、macOS `vt_encoder.rs` 旁路。
- **收益**：无硬件场景从 9 fps 回到 30 fps，且 4:2:0 与硬件路径解码兼容（Android/Windows 都能硬解）；这是「全流畅」覆盖率最大的一项。
- **验收**：禁用 NVENC/MFT 硬件（环境变量/无驱动虚拟机）后 1080p30 稳定 ≥ 28 fps、编码排队为 0、e2e p95 < 120 ms LAN。

#### W2-2 关键帧治理：intra-refresh 替代周期 IDR + 恢复加速

- **方案**：
  - 用 **intra-refresh**（NVENC `NV_ENC_PIC_PARAMS::enableIntraRefresh`，MFT `CODECAPI_AVEncVideoIntraRefresh`，VT 可配；软件编码用 slice 级刷新）把 10 s 周期 IDR 摊平成每帧 1/N 的刷新条带，**消除 150–400 KB 尖峰**；周期 IDR 只在「解码端参考链断裂且 NACK 补不回来」时使用。
  - 首帧/切分辨率仍用 IDR；丢包恢复的 `RequestKeyframe` 退化为「请求一次 intra-refresh 起始 + 关键条带优先」或「请求小 IDR（限制 QP/目标尺寸）」。
  - IDR 大小护栏：编码器侧约束关键帧 QP 不得低于日常 QP - 6、或开启 `NV_ENC_RC_PARAMS::maxFrameSize`（如驱动支持）；超过阈值的 IDR 用 W1-3 段级 pacing 摊开。
- **收益**：周期尖峰消失；带宽平滑，弱网下少一类冻结源。
- **验收**：稳态 30 s 内无 > 2× 平均帧大小的单帧尖峰；切换窗口/丢包恢复 p95 不劣于当前。

#### W2-3 内容自适应编码（桌面文本 vs 运动画面）

- **方案**：基于采集侧已有的变化面积 `changed_permille` / 补丁密度 / 画面熵，分三类信号喂给编码器在线参数：
  - **文本/UI 静止**：降低 QP 上限（保清晰）、关闭/降低自适应 QP 的激进升档、`prefer_444` 选项下用 VP9 4:4:4 或 H.265 高 QP 质量档；
  - **滚动/拖动**：保持帧率、允许 QP 稍高（运动中人眼不敏感）、开启 ROI 把码率给活动窗口/光标附近（NVENC `NV_ENC_PIC_PARAMS::roiParams`，MFT 无 ROI 则跳过）；
  - **视频/游戏**：沿用当前自适应 QP（250 ms 窗口，高熵 +3 封顶 46）与容量探测。
- **落点**：`controlled.rs`（活动分类与 `set_qp_floor`/ROI 参数下发）、`nvenc/encoder.rs`、`win-video` 软件编码器。
- **验收**：打字/滚动 1080p 码率下降 ≥ 30% 且文字主观清晰度不降（PSNR/SSIM 抽检 + 人工）；4K60 视频帧率不降。

#### W2-4 编码线程模型与异步流水

- **方案**：把「采集 → 缩放/转换 → 编码 → 取 bitstream」改为**两条常驻专用线程**（capture thread + encode thread）各持有独立的 D3D11 设备/上下文（或 shared texture + 各自 device），消除每帧 `spawn_blocking` 与 COM 初始化；NVENC 用异步模式（`nvEncEncodePicture` 后轮询/事件 `nvEncLockBitstream`），把编码耗时的尾延迟与采集/发送解耦；帧缓冲用固定环形池（`N` 张 GPU 纹理 + NV12 合成缓冲），禁止每帧分配。
- **落点**：`controlled.rs::run_capture` 改为常驻线程 + 有界 ring；`win-video/src/nvenc`、`mft_encoder` 异步接口；`client-gui/src/remote/encoder_reuse.rs` 已有复用机制，延用其思路。
- **收益**：编码 p95 从 8–9 ms 降到 5–6 ms（NVENC 异步）；CPU 调度抖动消失；每帧堆分配趋零（配合 W6）。
- **验收**：`spawn_blocking` 调用次数/会话 = 0（除初始化）；编码 `encode_ms` p95 ≤ 1.5× 帧间隔 @60fps。

#### W2-5 高阶（P2）：AV1、硬件 4:4:4、HDR 直通

- AV1：NVENC AV1 / VAAPI AV1 编码 + dav1d 软解/硬解（Android MediaCodec、Windows AV1 硬解按显卡），低码率 WAN 场景比 H.265 再省 20–30%；`CodecId::Av1` 需抬协议版本（v14+）。
- 硬件 4:4:4：NVENC H.264 High 4:4:4 / H.265 Main 4:4:4（仅部分显卡支持），让文字场景不必落到 VP9 软编。
- HDR 直通：当前 `capture/hdr.rs` 只做 HDR→SDR 色调映射；P2 支持 Main10/P010 10-bit + BT.2020 PQ/HLG 透传，客户端 HDR 屏直显（Windows HDR swapchain / Android HDR Surface），SDR 屏本地 tonemap。

---

### W3 采集层：事件驱动、静止零成本、虚拟屏

#### W3-1 静止桌面零码率（P0 速赢）

- **问题**：当前静止桌面仍以约 15 fps 整帧保活（约 1–2 Mbps）——见 `ANDROID-REMOTE.md` §8.3。典型切到静止后（最小化窗口、打字间隙、空桌面）持续消耗上传带宽与 GPU。
- **方案**：
  - 变化检测为「零变化」连续 ≥ 2 拍后：**暂停编码**，只发心跳（`Heartbeat` 1 s，约几十字节）；补丁模式已有的 `PATCH_EXIT`/冷却逻辑收敛为「静止态」状态机；
  - 任一像素变化（含光标移动/输入事件）→ 立即触发一拍采集 + 编码；光标单独作为 `CursorShape`/光标位置消息（已有），保证光标移动不触发整帧；
  - 静止态下拒绝发送 P 帧保活（解码端不需要）；这样「静止 < 50 kbps」对标 ToDesk。
- **验收**：静止 60 s 会话平均码率 < 50 kbps、被控端 GPU/CPU 增量 < 1%、恢复（移动鼠标）首帧上屏 < 1 帧时间。

#### W3-2 事件驱动采集与帧节奏

- WGC 支持 `FreeThreaded` + 帧到达事件驱动（当前 pacer 固定节拍 30/60 Hz + 输入相位对齐）；改为「事件驱动 + 最大帧率限制 + 输入相位提前（已有）」：源端 160 Hz 显示器不要求按 160 抓，按用户帧率上限 + 输入截止（input-to-photon）触发；键盘输入到达时若距下一帧 > 半周期则提前抓一拍。
- 验收：采集「采样相位」平均等待从 16.7 ms（30 fps）降到 ≤ 1 帧间隔内按输入到达对齐；p50 按键回显延迟再降 5–10 ms。

#### W3-3 macOS / 安全桌面 / 虚拟屏

- macOS：SCK 采集利用 `SCStreamFrameInfoDirtyRects`（若 SDK 暴露）直接做补丁，避免全帧；像素格式优先直出 NV12/IOSurface 零拷贝进 VideoToolbox；完成 `MACOS-REMOTE.md` 的真机验收清单（阶段 B/C 仍待真机验证）。
- 安全桌面/UAC：DXGI duplication 失败 → GDI BitBlt ~200 ms/帧是硬伤但低频；增加 dirty rect 局部 BitBlt 与提示 UI（已有「当前为安全桌面采集」建议）；不做过度投入。
- 虚拟显示（P2，对标 UU「超级屏」/Parsec）：Windows IddCx 虚拟显示器驱动 + macOS CGVirtualDisplay，支持无头机/分辨率超物理屏/远程改分辨率；需要签名驱动，单独立项。

---

### W4 解码与呈现：零拷贝直出 + 统一帧节奏（P1）

#### W4-1 呈现路径零拷贝

- Windows：DXVA 解码输出 NV12 → 走 **D3D11 共享纹理（shared handle / NT handle）→ 交换链直接采样**，绕过当前「staging 回读 → `CompositeFrame` 拷贝 → wgpu `write_texture`」；wgpu 侧用 `external` D3D11 纹理注册（egui-wgpu 同 device 可直接采样）；补丁路径保留 `CompositeFrame` + 脏矩形上传（已有）作为非零拷贝回退。
- macOS：VideoToolbox `CVPixelBuffer`（IOSurface）→ Metal 纹理零拷贝；当前 `vt_decoder.rs` 若回读 CPU 则改直出。
- 收益：4K 每帧省 staged copy（`readback_us` 4–5 ms 的 p95，改后 < 1 ms）与 12–33 MB 内存带宽；控制器 CPU 降 5–10%。
- 验收：4K60 解码 `dec` p50 ≤ 8 ms（当前 10–12 ms）；GPU 路径下控制器 CPU 单核占用 < 15%。

#### W4-2 帧节奏与迟到帧策略（统一语义）

- 现状：`DECODE_QUEUE = 40`（约 660 ms 突发吸收）用于抗传输突发，但**突然的网络停顿恢复后** 40 帧只能慢放「追平」；此前在「隐藏」和「全部呈现」间改过一次（2026-12-16 第二轮取消隐藏，因为慢放比冻结好）。
- 方案：**解码全部、呈现最新**：
  - 参考链要求每帧必须解（H.264/H.265 线性依赖），但 **呈现**可跳过：渲染线程只取「最新可用帧」，队列里旧帧解码完直接丢弃呈现（不更新合成缓冲）；这样队列积压时画面时间轴跳跃到最新，而不是慢放或冻结；补丁模式下按序应用后呈现最新。
  - 呈现节奏按显示器刷新率对齐（`present_mode`：Windows 用 `AutoVsync`/FIFO 1，Android `swapInterval=1` 已有），双缓冲/三缓冲按驱动选择，避免 egui 默认 FIFO 额外 1–2 帧；全屏远程窗口隐藏本地光标/工具栏自动收起。
  - 加「呈现延迟上限」：从采集到上屏超过 2 个帧间隔的帧不再走补丁累积，强制下一关键帧/全帧。
- 验收：注入 300–500 ms 传输停顿后恢复，画面在 ≤ 2 帧内回到最新（不慢放、不冻结），e2e p95 ≤ 2×帧间隔 + RTT。

#### W4-3 解码器选择/回退/独占线程

- 已有 DXVA 适配器按独显优先选择 + 诊断环境变量；增加**运行时健康检查**：连续 N 帧 `decode_ms` > 帧间隔或出现 > 100 ms 停顿（如 Intel 520 ms readback）→ 标记该适配器降级并切下一个候选（无需用户干预）；解码线程独立常驻（去掉每帧 `spawn_blocking`），解码失败（驱动重置/TDR）自动重建会话解码器并请求 IDR。

---

### W5 音频与 A/V 同步（P1）

- **独立高优通道**：依赖 W1-1/W1-3，音频不再与视频共用写队列，不再靠裁剪旧包；`AUDIO_QUEUE = 8` 保留为抖动吸收。
- **Opus 增强**：开启 in-band FEC（LBRR，丢包时用下一帧恢复上一帧）、DTX（静音段不发包，静止桌面功耗大降）、按链路质量切 mono（32 kbps）/ stereo（96 kbps）；采样/播放 48 kHz 不变。
- **抖动缓冲自适应**：当前 60–120 ms 固定档位；改为按 RTT 抖动（`jitter_ms` 反馈）和目标缓冲 = `max(40 ms, 2×jitter)`、上限 200 ms；弱网加大缓冲优先保连续，交互优先时上限 120 ms。
- **A/V 同步**：当前音频与视频无时间戳对齐（各自通路）。方案：音频帧带 `capture_ts_us`（已有字段），控制器以音频播放时钟为主时钟，视频帧按 `capture_ts_us` 找对应音频时刻：偏差 > 60 ms 时丢/重复呈现一帧或音频侧微调播放速率（±5%），目标 |Δ| < 40 ms；不增加额外延迟。
- 验收：音频端到端（采集→扬声器）p50 < 80 ms LAN，丢包 5% 下 PLC 连续可懂；视频/音频相对偏移 < 40 ms（稳态与切换窗口后）。

---

### W6 资源占用治理：CPU / GPU / 内存 / 功耗（P1）

#### W6-1 预算与度量（先有尺子）

在没有预算前，「性能优化」无法验收。建议 SLO 以「被控端 + 控制端」各自计量，均按**单进程增量**：

| 场景 | 被控端 CPU（占总核数） | 被控端 GPU 编码/VRAM | 被控端网络 | 控制端 CPU | 控制端 GPU 解码/VRAM | 控制端 RSS 增量 |
|---|---|---|---|---|---|---|
| 静止桌面（无变化，补丁心跳） | < 1% 单核 | < 1% / < 50 MB | < 50 kbps | < 1% 单核 | < 1% | < 50 MB |
| 办公 1080p30 打字/滚动 | ≤ 10%（1 核内） | ≤ 10% / < 200 MB | 0.2–2 Mbps | ≤ 10% | ≤ 10% | ≤ 150 MB |
| 1080p60 视频/网页滚动 | ≤ 12% | ≤ 25% / < 300 MB | 4–8 Mbps | ≤ 15% | ≤ 20% | ≤ 200 MB |
| 4K60 高熵视频（H.265，Native 档） | ≤ 15%（NVENC 路径） | ≤ 50% NVENC / < 600 MB | 25–40 Mbps | ≤ 20% | ≤ 30% | ≤ 400 MB |
| 无硬件回退（软件 H.264 1080p30） | ≤ 150%（1.5 核） | — | 2–4 Mbps | ≤ 15% | ≤ 15% | ≤ 200 MB |
| 4K144（目标，P3） | ≤ 20% | ≤ 70% | 40–80 Mbps | ≤ 30% | ≤ 45% | ≤ 500 MB |

（RSS 含解码环形缓冲、Composite 帧 12.4 MB×N、纹理；VRAM 为显存增量估计。首次基线用现有 `mem_probe` / `loopback_bench` / Android CSV 采集后校准。）

#### W6-2 每帧零多余拷贝

- 现状：帧打包三份拷贝（`bincode::serialize` → `cipher.seal` → `put_slice`）；全帧 GPU 路径 `CompositeFrame::take_upload` 有整块 clone（4K 约 12 MB）。
- 方案：
  - 发送：编码 bitstream 直接放入目标 `BytesMut` 预留头部的加密区，AEAD in-place `encrypt_in_place`（`aes-gcm`/`chacha20poly1305` 均支持 `in_place`），帧头/长度手工写，取消中间 `Vec`；chunk 化（W1-1）后直接按 chunk 切片引用，不再拼整帧字节流。
  - 接收：解码队列持有 `Bytes`（零拷贝切片引用同一接收缓冲页），解码器读引用；会话帧长度前缀 + AEAD 解密在接收线程原地完成。
  - 呈现：W4-1 零拷贝；补丁合成缓冲复用（已有），staging 用固定 ring，禁止每帧 `Vec` 分配。
- 收益：每帧内存拷贝从 ~3× 帧大小降到 ~0；4K60 下省 100–200 MB/s 内存带宽与 1–2 ms CPU。

#### W6-3 线程与调度

- 目标线程模型（每会话）：被控端 = capture 线程 + encode 线程 + tokio 主循环 + writer + audio ×2；控制端 = 读循环 + decode 线程 + 渲染/UI 线程 + audio 播放 + jitter。全部常驻、命名、可观测（线程数、每线程 CPU 时长）。
- 禁用路径：运行时路径无 `spawn_blocking`（仅初始化/一次性操作）；COM 只初始化一次；GPU 设备每线程/每用途独立（采集 device、编码 device、解码 device、呈现 device 按零拷贝边界合并）。
- 空闲退避：静止桌面停编码/停渲染；控制器窗口最小化时暂停上屏（保留解码状态或只收关键帧）；降低音频轮询。

#### W6-4 内存上界与泄漏

- 队列硬上界已有多处（`SCREEN_QUEUE=2`、`DECODE_QUEUE=40`、`MAX_RECV_WINDOW=256`、`SEND_BUFFER_LIMIT`、`FILE_QUEUE=2`、`PATCH_STAGING_MAX_BYTES`）；补充：分片重组表按 `MAX_SESSION_FRAME` 上界 + 超时回收；关键帧去重/请求表按条数上界；文件传输背压（已有限速/背压）。
- 验收：被控端与控制端 24 h 连续会话（动/静交替 + 反复切换分辨率/分辨率重建 50 次）RSS 斜率 < 1 MB/h、句柄数/线程数平稳、无累积。

---

### W7 弱网、极端网络与稳定性（P0/P1 混合）

#### W7-1 降级阶梯矩阵（明确每一档的触发与退出）

| 档位 | 触发（估计带宽 / 排队延迟 / 丢包） | 分辨率 | 帧率 | 码率上限 | 编码策略 | 退出条件 |
|---|---|---|---|---|---|---|
| L0 原生 | 容量 ≥ Native 档 且 RTT 稳定 | 原生（4K） | 用户档（60/120） | 档位上限（≤60 Mbps） | 硬件 H.265/AV1、ROI | 持续 3 s 满足下一档 |
| L1 高清 | 估算容量 < 60% 档位上限，或 e2e p95 > 120 ms | 原生 | 60 | 10–25 Mbps | 自适应 QP 升档 | 连续 5 s 无过载 |
| L2 均衡 | < 8 Mbps 或丢包 > 3% | ≤1080p（若原生 4K） | 30–60 | 3–6 Mbps | 降 QP 上限、降帧优先 | 连续 5 s |
| L3 流畅 | < 2 Mbps 或 RTT > 250 ms 或丢包 > 8% | 720p | 20–30 | 1–2 Mbps | 硬件/软件 H.264、低帧率、intra-refresh | 连续 8 s |
| L4 求生 | < 600 kbps 或 RTT > 500 ms 或丢包 > 20% | 480p | 10–15 | 300–600 kbps | 强降分辨率、粗量化、优先操作跟手（保输入/光标/音频） | 连续 10 s |
| 恢复 | 带宽回升（`delivered_peak` 比例爬坡 + 200 ms 样本） | 逐档回 | 逐档回 | 每 2 s 最多升一档 | 不重建、不插 IDR（分辨率变化除外） | — |

规则：**降档优先降码率/帧率，最后降分辨率**（分辨率变化要重建编码器 + IDR，代价最高）；任何档都不让输入/音频停顿；分辨率降级期间保留「原生画面」标记，恢复时若几何变化再插一次 IDR。

#### W7-2 冻结检测与自愈

- 控制器：1 s 无新帧且会话活跃 → 主动 `RequestKeyframe`（走 W1-2 的 NACK 优先）；2 s 仍无 → 升级为「重建解码器 + 请求 IDR」；3 s 无 → 报「画面冻结」并触发会话重连流程（保留会话续传）。
- 被控端：采集看门狗从 10 s × 3（最长 30 s）改为分级：1 拍超时告警、3 拍（~100 ms）重建采集源、10 拍结束会话；编码器连续 5 帧超时 → 降级/重建；GPU TDR / 设备丢失 → 重建 device 并请求 IDR；显示拓扑变化（分辨率/缩放/拔插屏）→ 重建采集与编码器（已有几何重建路径）。
- 音频：连续欠载 > 2 s 停播并等待恢复（已有 IDLE_STOP），恢复后重置抖动缓冲。

#### W7-3 极端网络场景清单（必须进回归）

| 场景 | 参数 | 目标 |
|---|---|---|
| 随机丢包 | 1% / 5% / 10% / 20% | 5% 下无 >200 ms 冻结、IDR < 1/5 s；20% 下仍可操作（≥10 fps，输入不丢） |
| 突发丢包 | 连续 100 ms 全丢 | 恢复 ≤ 1 个 RTT + 1 帧 |
| 高 RTT | 200 / 400 ms（跨洲/中继双跳） | p50 接近网络 RTT + 管线 < 2 帧间隔；无持续积压 |
| 抖动 | RTT 50 ± 40 ms 正弦 | 视频不冻结；音频无爆音（PLC/抖动缓冲） |
| 带宽受限 | 20 / 10 / 5 / 2 / 1 / 0.5 Mbps | 收敛 < 1.5 s；p95 ≤ 目标（W1-3 表）；画面不出现持续糊/卡死 |
| 带宽阶跃 | 40→5→40、5→40→5 | 降档快（≤1 s）、回升不卡低点（≤5 s） |
| 漫游/换网 | Wi-Fi↔5G、NAT rebinding | 会话不断，≤ 2 s 恢复，不重新登录 |
| 中间盒 | TCP 中继 / UDP 限制 / 对称 NAT | 首选 P2P，失败回退中继时延迟不劣化（中继续 W1-5 择优） |
| 慢速上行 | 被控端上行 2–10 Mbps（典型家庭宽带） | 首秒不堆队列（W1-4 解决 1.2 s 排空尾） |
| 长时间 | 24 h / 72 h 动静态交替 | 无泄漏、无累积延迟（e2e p50 不漂移）、断线重连 100 次正常 |

#### W7-4 稳定性工程

- **重连与状态机**：断线自动重连已有；补会话续传（W1-5）；重连期间 UI 保留最后一帧并提示；重连后首帧 IDR 时间 < 1.5 s。
- **版本与升级**：协议 v13/v14 的抬版发布顺序不变（先客户端后服务端门禁）；分片层/连接 ID 必须双端同版本。
- **抗异常输入**：分片头/重组/FEC/NACK 解码器做 fuzz 与边界单测（截断、重复、超大 chunk_count、乱序、伪造 NACK），保证不 panic、内存有界；沿用现有 `bincode` 上限与冻结段头的机械锁测试模式。
- **看门狗与资源回收**：会话结束释放采集源（已有修复）；新增长稳测试里的 fd/句柄/线程计数断言。

---

## 4. 目标 SLO（总表）

| 指标 | 局域网直连 1080p30 | 局域网 4K60（Native） | 跨网 P2P（RTT 30–50 ms） | 跨网中继（RTT 60–100 ms） | 弱网（5 Mbps / 5% 丢包） |
|---|---|---|---|---|---|
| 按键→画面回显 p50 | < 40 ms | < 50 ms | < 100 ms | < 130 ms | < 200 ms |
| e2e 采集→上屏 p95 | < 60 ms | < 80 ms | < 180 ms | < 250 ms | < 350 ms |
| 画面无冻结（>500 ms） | 0 | 0 | 0 / 30 s | 0 / 30 s | 0 / 60 s |
| 稳态帧率 | 30/30 | ≥ 55 | ≥ 30（按档） | ≥ 30（按档） | ≥ 25（降档后） |
| 丢包恢复（单次） | — | — | < 1 RTT + 50 ms | < 2 RTT | < 300 ms，不请求 IDR |
| 断网恢复 | — | — | ≤ 1.5 s | ≤ 2 s | — |
| 音频端到端 p50 | < 80 ms | < 80 ms | < 120 ms | < 150 ms | < 200 ms |
| A/V 偏差 | < 40 ms | < 40 ms | < 40 ms | < 40 ms | < 40 ms |

资源预算见 W6-1。所有 SLO 均以「同一套压测脚本 + 真机矩阵」复测，避免只写在文档里。

---

## 5. 路线图

| 阶段 | 内容 | 主要项 | 预期 KPI | 复杂度 | 风险/依赖 |
|---|---|---|---|---|---|
| **Phase 0 度量与速赢**（2 周） | 固化压测矩阵；静止零码率；基线埋点补齐；低风险修复 | 网络模拟器（丢包/延迟/限速/抖动注入，扩展 `loopback_bench` 与可靠层 impairment）；`perf` 指标：`queue_wait_us` / `encode_wait_us` / `present_wait_us` / `audio_hold_us` / 每帧 chunk 重传/FEC 恢复计数；W3-1 静止零码率；W2-2 周期 IDR 改 intra-refresh 预研；`DELAYED_ACK` 收敛（W1-3 小步）；W7-2 冻结检测分级（纯控制面，低风险）；`mem_probe` 基线出表 | 静止 < 50 kbps；冻结恢复从 1.4 s 降到 < 1 s；压测矩阵可一键跑 | 低 | 无协议变更；只改控制面与客户端 |
| **Phase 1 传输改造（v13）**（4–6 周） | 分片抢占调度 + FEC/NACK + 段级 pacing + 延迟梯度带宽估计 + 连接 ID 漫游 | W1-1 → W1-2 → W1-3 → W1-4 → W1-5；协议 v13（chunk 层）；`qos.rs` 新反馈入口；`reliable.rs` 选择性重传 | 5% 丢包 p95 < 150 ms；10 Mbps p95 < 150 ms；5 Mbps 无 1.2 s 尾；漫游 2 s 恢复 | 高 | 协议抬版需双端同步；分片/重组状态机内存上界；与现有 writer/队列单测的兼容改造 |
| **Phase 2 编码/渲染资源**（4–6 周） | 软件 H.264 回退；专用线程与异步编码；零拷贝呈现与「解码全部、呈现最新」；A/V 同步；音频 Opus FEC/DTX | W2-1、W2-4、W4-1、W4-2、W4-3、W5、W6-2、W6-3 | 无硬件 1080p30 ≥ 28 fps；4K60 解码 p50 ≤ 8 ms；4K60 控制器 CPU ≤ 15%；内存拷贝 −95%；A/V < 40 ms | 中高 | 平台代码多（Win/macOS/Android）；零拷贝呈现要处理 wgpu/egui 与共享纹理的生命周期；软件编码 CPU 核数预算 |
| **Phase 3 高阶与稳定性**（持续） | 分层/内容自适应编码；虚拟屏；HDR/4:4:4/AV1；中继多候选；会话续传；24 h/72 h soak 与 CI 性能门禁 | W2-3、W2-5、W3-3、W1-5 中继部分、W7-3/7-4 自动化 | 4K144 达 55+ fps；24 h 无泄漏；CI 每次 PR 跑 LAN 回环 + 10 Mbps + 5% 丢包三套门禁 | 中高 | 虚拟屏需签名驱动；AV1 需新协议版本与解码端覆盖；长稳测试机资源 |

**依赖关系**：W1-1 是 W1-2/3、W5（独立音频高优）、W7-2 的前置；W2-1 与 W1 独立可并行（不同文件边界）；W4-1 依赖零拷贝纹理共享接口；W7-3 的自动化依赖 Phase 0 的网络模拟器。

---

## 6. 测试与验收矩阵

1. **回环压测（每次 PR / 每周）**：`loopback_bench` 增加 `--loss-pct --rtt-ms --jitter-ms --bandwidth-kbps --reorder-pct --burst-loss`；三套门禁：
   - G1 局域网 1080p30/4K60：e2e p95、丢帧 0、冻结 0、CPU/GPU/RSS 预算；
   - G2 限速 10 Mbps + 30 ms RTT：p95 ≤ 150 ms、无 1 s 冻结、收敛 ≤ 1.5 s；
   - G3 5 Mbps + 5% 丢包：p95 ≤ 350 ms、无 > 500 ms 冻结、IDR 请求 < 1/5 s。
2. **真机矩阵**：Windows 10/11（NVENC、QSV、无硬件/虚拟机、HDR 屏、160 Hz 屏）、macOS 14+（Apple Silicon / Intel）、Android 平板（Wi-Fi / 5G）、被控端锁屏/换用户/多屏拔插；每平台至少一档「软件编码回退」验证。
3. **长稳**：24 h 连续会话（动/静/限速/丢包循环 + 每 10 min 切换分辨率/重建 10 次）；72 h 日夜交替；验收：RSS 斜率、句柄/线程数、e2e p50 漂移、重连 100 次成功率、无僵尸任务。
4. **边界/鲁棒**：分片层、FEC、NACK、连接 ID、迁移状态机的 fuzz 测试（cargo-fuzz 或确定性变异单测）+ 现有不变量机械锁（帧头布局、段头 27 字节、版本硬相等、默认帧率 30 等）全部保留。
5. **性能回归门禁**：关键数字进 CI 工件（见 `WINDOWS-REMOTE-PERF.md` §5.4 形式的表格），PR 改动涉及 `controlled.rs`/`controller.rs`/`qos.rs`/`reliable.rs`/`win-video` 时自动跑 G1–G3 并贴对比。

---

## 7. 风险与取舍

- **协议 v13/v14 的升级成本**：分片层与连接 ID 都会抬版本，必须走「先铺客户端、再抬服务端门禁」的既有流程；过渡期旧端被干净拒绝（已有机制）。建议把 W1 的协议改动集中到**一次** v13，避免连续抬版。
- **性能 vs 画质**：降档阶梯以「操作跟手」优先，但用户显式选「原生/高清」档位时不做静默降分辨率；自适应降档要给出 UI 提示（当前档位/网络状态），用户可锁定画质。
- **默认帧率 30 不动**：W3-2 只做输入对齐与事件驱动；60/120/144 保持用户可选（`prefer` 不改默认值，`manager.rs` / `prefs.rs` 的对应测试保留）。
- **FEC 的带宽开销**：按丢包率自适应，低丢包关闭；FEC 只做帧内，不增加帧延迟；与 NACK 并存但互斥触发（FEC 能恢复的不重传）。
- **软件编码的 CPU 代价**：只在无硬件路径启用，默认限制线程数（≤ 核数/2 且 ≤ 4），并在 UI 标注「软件编码」；有硬件时绝不走软件。
- **零拷贝的复杂度**：共享纹理/egui 生命周期的坑多，保留现有 `CompositeFrame` + 着色器路径作为回退开关（`RUST_TUNNEL_PRESENT=zero-copy|shader`），出问题可一键切回。
- **基础设施差距**：ToDesk/UU 的专网与节点数无法复制，只能通过 P2P 成功率（`PUNCH-STRATEGY` 已规划）、中继候选与协议效率弥补；SLO 表中跨网指标按「同 RTT 公网直连/单中继」口径设定，不承诺其专网数字。

---

## 8. 附录：新增指标与埋点建议

| 指标 | 含义 | 用途 |
|---|---|---|
| `chunk_retrans` / `fec_recovered` / `nack_sent` | 段级重传、FEC 本地恢复、NACK 次数 | 评估 W1-2/1-3 实际效果 |
| `queue_delay_ms` / `bw_est_kbps` | 接收侧排队延迟梯度与带宽估计 | W1-4 调参、现场解释「为什么降档」 |
| `audio_hold_ms` / `av_skew_ms` | 音频被视频阻塞时长、音画偏差 | W1-1/W5 验收 |
| `present_skip` / `present_latency_ms` | 解码后跳过呈现的帧数、解码完成→swap | W4-2 验收 |
| `idle_ms` / `idle_kbps` | 静止态时长与码率 | W3-1 验收 |
| `proc_cpu_pct` / `proc_gpu_pct` / `rss_mb` / `vram_mb` / `threads` | 两端资源占用（被控端已有 `HostStats` 链路可扩展） | W6 预算门禁与长稳 |
| `recover_reason` / `recover_ms` | 冻结/断线恢复原因与耗时 | W7-2 验收 |

（现有字段继续沿用：`HostStats.skipped`、`out_queue_depth/skips`、`capture_us`、`encode_ms`、`keyframes/idr_kbps/idr_bytes`、`e2e_ms`、`rtt_ms/backlog/local_backlog`、`rto/fast_retransmit/out_of_order`、`patch_mode/changed_permille`、`present_ms`。）

---

## 9. 实施进度（2026-12-19，6 个并行子代理落地）

本轮已完成「可独立交付、不依赖协议抬版」的并行工作流，全部通过单测 / clippy `-D warnings` / rustfmt：

| 工作项 | 状态 | 落点 | 验证 |
|---|---|---|---|
| W1-3 即时 ACK | 已落地 | `reliable.rs`：`DELAYED_ACK` 50→5 ms（每 2 个按序段立即 ACK，乱序/重复/探测保持立即） | reliable 37 项通过 |
| W1-3 自适应 RTO 下限 | 已落地 | `reliable.rs`：`rto_floor = clamp(2×SRTT, 30 ms, 200 ms)`，RTO 公式 `SRTT+4×RTTVAR` 钳到 `[floor, 2 s]`；`TLP_MIN_INTERVAL` 30→15 ms 保证 TLP 先于 RTO | 同上 |
| W1-2 SACK 空洞快速重传 | 已落地 | `reliable.rs`：部分确认/重复 ACK 带 SACK 位即立即重传最低空洞（`fast_retx_base` 每 base 至多一次，与 3-dup-ack 共用、不重复计拥塞） | 同上 |
| W1-3 段级 pacing（TCP 风格） | 已落地 | `reliable.rs`：`gap = SRTT / max(cwnd 段数, 1)`，仅约束新数据段，`pacing_deadline` 并入 `run_conn` 定时器；不降吞吐、不改线上格式 | 同上（含 4% 丢包+12% 乱序+8% 重复回归） |
| W1-1/W1-2 分片层与 FEC 基础模块 | 模块完成，**未接线**（待协议 v13） | 新增 `fec.rs`（系统码 RS over GF(256)，Cauchy 校验矩阵，k+m≤255、parity≤8，`encode`/`recover`）；新增 `chunk.rs`（16 B 冻结 chunk 头、`split_frame`、`Reassembler` 乱序/重复/超时/帧数与字节硬上界/FEC 本地恢复、`ChunkScheduler` 5 级 lane 抢占调度（抢占粒度=1 chunk）、`TokenBucket` 段级 pacer、`NackTracker`+`RetransmitSet` 限频 | fec 17 项 + chunk 51 项通过 |
| W1-4 延迟梯度带宽估计 | 估计器 + QoS 入口完成，**未接线**（需协议把样本送到被控端） | 新增 `bw.rs`（`TrendlineEstimator` 20 样本最小二乘 + 滞回、`BandwidthEstimator` 500 ms 实测吞吐窗口 + 100 ms 调拍、过载 ×0.85 / 正常 ×1.08、丢包钳制、乱序/回绕防护）；`qos.rs` 新增 `RateController::on_transport_estimate`，与 `on_feedback_at` 共享 1 s 冷却、过载一次降到 `est.kbps×0.9`、不置 `force_keyframe`/不改分辨率 | bw 12 项 + qos 60 项（52 既有 + 8 新增）通过 |
| W2-1 软件 H.264 回退 | 已落地（真机系统自带 MFT 实测可编码） | `win-video/src/mft_encoder/mod.rs`：`MfVideoEncoder::new_software`（不绑 D3D11、CPU 输入、同步 MFT、`AVEncCommonMeanBitRate` 在线改码率不插 IDR、`AVEncVideoForceKeyFrame`、`encode_texture` 明确报错）、`SOFTWARE_H264_ENCODER_CLSID`、`enumerate_software_h264_encoders`、候选排序；`client-gui/src/remote/win_video.rs`：`SoftwareH264EncoderFactory` + 组合工厂 `H264EncoderFactory`，回退链 **NVENC/硬件 MFT → 软件 H.264 → VP9 4:4:4**，`EncoderInfo.backend="software-h264"`。限制：软件 MFT 不支持在线改帧率（`set_fps` 返回 Err，沿用 Intel MFT 口径不重建） | win-video 166 项通过；`cargo check/clippy -p rust-tunnel-client-gui` 通过 |
| W5 音频（Opus FEC/DTX + FEC 解码 + 抖动感知缓冲） | 已落地 | `win-audio/src/opus.rs`：`EncodeOptions{inband_fec,packet_loss_perc,dtx}`（默认 FEC 开 / 丢包率 10 / DTX 关）、`Decoder::decode_fec`；`jitter.rs`：`push_at`、到达间隔抖动 EWMA、`target = clamp(2×jitter+20, min, max)` 并与欠载迟滞取较大者、`pull_fec` 向后兼容（仅当 `next_seq+1` 在队首才给 FEC；连续丢两包语义为第一包 PLC、第二包用下一包 FEC）；`playback.rs` 用 FEC 失败回退 PLC | win-audio 26 项（原 16 + 新 10）通过 |
| W7-2 控制器冻结分级自愈 | 已落地 | `controller.rs`：`FreezeWatchdog` 状态机——3 s 无帧请求关键帧（语义不变）→ 6 s 第 2 级重置解码链路（`DecodeQueue::clear_pending` + `DecodeJob::Reset` 复用解码失败恢复路径 + `ChainGate` 丢 P + `KeyframeGate::on_reset` 立即重发）→ 9 s 再请求 → 10 s 第 3 级以 `SessionEnd{deliberate:false}` 结束交给上层重连；收帧即清零恢复计数 | controller 37 项通过 |

**本轮验证汇总**：`rust-tunnel-remote --lib` 583 passed / 0 failed / 1 ignored；`rust-tunnel-win-video --lib` 166 passed / 0 failed / 3 ignored；`rust-tunnel-win-audio --lib` 26 passed / 0 failed；四个受影响 crate（remote / win-video / win-audio / client-gui）`clippy -D warnings` 干净；改动文件 `rustfmt --check` 通过；`cargo check -p rust-tunnel-client-gui` 通过。

**尚未实施（后续轮次）**：协议 v13 接线（把 `chunk.rs`/`fec.rs`/`bw.rs` 接入 `session.rs`/`controlled.rs`/`controller.rs`，含 FEC 方案协商、NACK 消息、`QosFeedback` 带样本与 `on_transport_estimate` 调用、连接 ID 漫游与会话续传）；W2-2 intra-refresh / 周期 IDR 改条带刷新、W2-3 内容自适应编码、W2-4 专用采集/编码线程与 NVENC 异步；W3（静止零码率、事件驱动采集、macOS SCK 验收、虚拟屏）；W4（零拷贝直出呈现、解码全部呈现最新、解码器健康回退）；W6（线程模型、零拷贝打包、资源预算与长稳）；W7 自动化网络模拟压测矩阵（丢包/抖动/限速/漫游）与 24 h soak。这些项要么依赖 v13 协议一次性合并，要么会改动 `controlled.rs`/`controller.rs`/渲染层等热点文件，建议单独分支按第 5 节 Phase 1–3 推进。

### 9.1 第二轮并行开发（2026-12-19 下午）

| 工作项 | 状态 | 落点 | 验证 |
|---|---|---|---|
| W6-2 会话/加密层零拷贝 | 已落地 | `crypto.rs`：`AEAD_TAG_LEN`、`seal_in_place`、`open_in_place`、`open_in_place_slice`（nonce 语义与 `seal`/`open` 一致）；`session.rs`：`SessionCodec` 增加复用 `scratch`，`encode` 每帧 0 次暂存分配 + 1 次拷贝（旧 2 次大分配 + 3 份拷贝），`encode_frame_bytes/owned` 复用 scratch，`decode` 对 `BytesMut` 原地解密（省 2 份拷贝）。线上字节与原实现逐字节一致（新旧路径对比测试） | crypto 13 项、session 27 项通过；全量 remote 602 项通过 |
| W3-1 静止桌面保活退避 | 已落地 | `controlled.rs`：`IDLE_BACKOFF_AFTER = 1500 ms`、`IDLE_BACKOFF_STEP = 250 ms`、`IDLE_UNCHANGED_RESEND_MAX = 1000 ms`；连续无变化/无输入 1.5 s 后保活间隔 66→132→264→528→1000 ms（静止编码帧数降约 15×，码率预期 1–2 Mbps → ~0.1 Mbps 量级，真机待复测）；退避后仍为普通 P 帧、绝不带 IDR；变化或输入（`input_activity` 代次）立即恢复 66 ms；1 s 上限相对控制器 3 s `NO_FRAME_TIMEOUT` 留 3× 余量 | controlled 80 项通过（原 78 + 新 2） |
| Phase 0 受损网络压测矩阵（可靠层） | 已落地 | 新增 `impairment_tests.rs`：纯 tokio 模拟器（单向延迟+抖动、随机丢包、Gilbert–Elliott / 周期突发、乱序、重复、按方向带宽上限队列+尾丢、MTU 断言，splitmix64 固定种子）；双向 6 场景（clean LAN 1 ms、WAN 30 ms+0.2%、5% 丢包、10% 丢包+5% 乱序+2% 重复、2 Mbps 队列、2 Mbps+每 5 s 断网 100 ms）+ 3 个模拟器自检；逐字节校验 + 吞吐/重传/耗时阈值断言，全矩阵 0.16 s（虚拟时钟） | impairment 10 项通过；实测：clean LAN 466 Mbps / 0 重传；WAN 3.45 Mbps；5% 丢包 2.29 Mbps；10% 丢包+乱序+重复 0.91 Mbps；2 Mbps 场景聚合 1.67 Mbps（上限 4 Mbps，cwnd 被尾丢/快重传压得偏保守）；100 ms 周期断网 1.19 Mbps |
| 可靠层双向缺陷修复（压测矩阵暴露的存量 bug） | 已修复 | ① 数据/重传/TLP/FIN/persist 段的 `ack` 字段误填 `self.send_base` → 改为 `self.recv_next`（6 处）。此前双向会话会假确认、0 丢包 clean LAN 也出现 38–49 次虚假快重传、0.2% 丢包即截断丢数据；② 低 RTT 下 pacing 间隔被 tokio 1 ms 定时器粒度量化成 1 段/ms（~9.4 Mbps 上限）→ 新增 `MIN_PACING_GAP = 1 ms`（gap < 1 ms 不 pacing），高 RTT 链路照常逐段；③ 数据段/FIN 搭车确认与上一条纯 ACK 同值时被计入 3-dup-ack → `process_ack` 只对纯 ACK（无载荷、flags==ACK）计 `dup_acks`，SACK 空洞证据不受限；④ `run_conn` 在本端写完 + 自己的 FIN 被确认时就退出（drop task_side）→ 改为半关闭语义：需 `peer_fin && recv_deliver.is_empty()` 才关闭。同步更新 `tail_loss_probe_retransmits_last_segment_before_rto` 的旧 `ack==3` 断言为 `recv_next` | reliable 37 项通过；impairment 10 项由全红转全绿 |

**第二轮验证汇总**：`rust-tunnel-remote --lib` 602 passed / 0 failed / 1 ignored（含 reliable 37、chunk 51、fec 17、bw 12、qos 60、session 27、crypto 13、controller 37、controlled 80、impairment 10）；`rust-tunnel-win-video --lib` 166 passed；`rust-tunnel-win-audio --lib` 26 passed；`clippy -D warnings`（remote / win-video / win-audio / client-gui bins）干净；全部改动文件 `rustfmt --check` 通过。

**据此更新「尚未实施」**：v13 接线（chunk/fec/bw 进 `session.rs`/`controlled.rs`/`controller.rs` 及 FEC 协商、NACK 消息、QoS 样本上报、连接 ID 漫游/会话续传）；W2-2 剩余项（NVENC 已有 1 s GDR intra-refresh、MFT 已无限 GOP，余下为 MFT intra-refresh 与周期 IDR 兜底治理）；W2-3 内容自适应编码、W2-4 专用采集/编码线程与 NVENC 异步；W3-2/3-3（事件驱动采集、macOS SCK、虚拟屏）；W4（零拷贝直出呈现、解码全部呈现最新、解码器健康回退）；W6 其余（线程模型、资源预算采集与门禁、长稳）；W7 会话级（E2E/QoS/迁移/断连）受损网络矩阵与 24 h soak。

### 9.2 第三轮并行开发（2026-12-19 傍晚）

| 工作项 | 状态 | 落点 | 验证 |
|---|---|---|---|
| W1-4 延迟梯度带宽估计**端到端接线**（协议 v13→v14） | 已落地 | `session.rs`：`SESSION_PROTO_VERSION = 14`，`QosFeedback` 既有字段后追加 `bw_kbps / trend_permille / trend_state / loss_permille`（常量 `QOS_TREND_NORMAL/OVERUSE/UNDERUSE`，线上 29 字节；`Hello/HelloAck/DisplayInfo` 冻结形状不动，版本历史已补「版本 14」）；`controller.rs`：`BandwidthEstimator` 在 `VideoPacket`/`RegionUpdate` 入队同一处喂样本（`capture_ts_us` 作 send_ts、本端 `clock::now_us()` 作 recv_ts，相对间隔漂移 > 600 s 的异常样本跳过且仍推进基准；1 s 与 150 ms 即时反馈都填新字段，状态变化才 debug 日志）；`controlled.rs`：`apply_qos_feedback` 先 `on_feedback_at` 再 `on_transport_estimate`（同一 `now`、共享 1 s 冷却），普通步进在线重配置、不重建、不插 IDR。新增 6 项回归（Overuse 一步降到 `bw_kbps×0.9`、冷却内连发不重复砍、`bw_kbps=0` 与旧路径逐字段等价等） | remote 613 项通过 |
| W2-2 剩余：MFT intra-refresh | 已落地（尽力而为） | 新增 `win-video/src/mft_encoder/intra_refresh.rs`（`INTRA_REFRESH_SECONDS = 1`、`plan_intra_refresh`/`refresh_policy`/`gop_size_with_intra_refresh`、5 项单测）；`mod.rs` 在媒体类型协商前对硬件 MFT 尝试 `CODECAPI_AVEncVideoGradualIntraRefresh`（VT_BOOL→VT_UI4 顺序、仅 SetValue 成功才回读确认；仅硬件路径、不碰 GOPSize），暴露 `supports_intra_refresh()/intra_refresh_enabled()/intra_refresh_period_frames()`。本机实测：NVIDIA MFT 写入生效（真编码 45 帧无周期 IDR）；Intel QSV 驱动 `IsSupported=true` 但写入不生效（回读 0）→ 保持 10 s 周期 IDR 兜底；软件 MFT 按策略不启用 | win-video 173 项通过 |
| W7 / Phase 0 **会话级**受损网络矩阵 | 已落地 | 新增 `session_matrix_tests.rs`：字节流整形器（4 KiB 分块、延迟/固定种子抖动/带宽串行化/周期停顿窗口、EOF 与背压语义保留），真实会话 `run_controlled ↔ run_controller` 4 场景：基线 LAN（帧 72、E2E p50 15.6 / p95 23.1 ms、max_gap 47.6 ms）、抖动 10±15 ms（p95 35.9 ms）、每 2 s 停 300 ms（停后恢复 7 ms、恢复后 p95 24.1 ms）、上行 800 kbps 噪声（持续出帧、max_gap 581 ms、E2E ≈950 ms 来自整形器约 96 KiB 有界缓冲的排队）；`integration_tests.rs` 仅 6 行可见性提升 | session_matrix 5 项通过（单次 ~4 s）；全量 613 项 |
| 可靠层收尾竞态修复 | 已修复 | `run_conn` 原在循环顶部判「双向收尾」就 break，会跳过 `try_consume_fin` 置位的 FIN-ACK flush（干净 LAN 双向偶发 `rto_timeouts=2`）→ 改为先 `step + send_out + sync_metrics` 再判收尾 | impairment 10 项连跑 8 次全过；全量 remote 连跑多次 613 通过 |

**第三轮验证汇总**：`rust-tunnel-remote --lib` **613 passed / 0 failed / 1 ignored**（含 impairment 10、session_matrix 5、reliable 37、chunk 51、fec 17、bw 12、qos 60、session 28、crypto 13、controller 37、controlled 80+）；`rust-tunnel-win-video --lib` **173 passed**；`rust-tunnel-win-audio --lib` 26 passed；`clippy -D warnings`（remote / win-video / win-audio / client-gui bins）干净；`cargo check -p rust-tunnel-client-gui` 通过；改动文件 `rustfmt --check` 通过。

**仍未实施（需专门分支/真机资源，非本轮可闭环）**：
- **W1-1/W1-2 分片层 + FEC/NACK 线上接线**：`chunk.rs`/`fec.rs` 已就绪并有单测，但接入需要在 `controlled.rs`/`controller.rs` 会话字节流外加分片流适配层（并与 v12 的会话内 `PathMigrate` 路径迁移协同）且需与可靠层「逐段 ARQ」语义二选一，属架构级改造，需单独立项（建议 v15，同时确定 FEC 方案协商字段）。
- **W2-3 内容自适应编码 / W2-4 专用采集编码线程与 NVENC 异步**：需真机 GPU 会话回归与 `controlled.rs` 采集/编码流水线改造。
- **W3-2 事件驱动采集 / W3-3 macOS SCK 验收与虚拟屏**（IddCx 需签名驱动、macOS 需真机）。
- **W4 零拷贝直出呈现（D3D11 共享纹理 / IOSurface）、解码全部呈现最新、解码器健康回退**：需真机 GPU 显示链路验证。
- **W6 其余**（`session.rs` 以外线程模型、资源预算采集与 CI 门禁、24 h soak）。
- **W7 其余场景**：高 RTT 200/400 ms、带宽阶跃、漫游/重连、会话级丢包（当前会话矩阵整形器不注入丢包）；另 `controller.rs` 尚未喂 `on_loss`（`loss_permille` 恒 0，丢包钳制未激活）；`crates/agent/src/runner/version_gate.rs` 的 `MIN_REMOTE_CLIENT_VERSION` 需随 v14 客户端发布同步抬升。

### 9.3 第四、五轮并行开发（2026-12-19 晚）

| 工作项 | 状态 | 落点 | 验证 |
|---|---|---|---|
| W1-1/W1-3 分片帧流上线接线 | 已落地 | 新增 `chunk_stream.rs`：会话字节流按会话帧切分（`ChunkHeader` 16B + ≤1184B 载荷，单 chunk ≤1200B；首帧握手保持原始帧），5 级 lane 独立限额（Control 16 帧/1 MiB、Audio 6/32 KiB、Video 1 帧/256 KiB、File 8/128 KiB，空 lane 无条件放行整帧防饿死），超限 `poll_write` 返回 Pending 回压；发送任务按 Control>Audio>Video>File 逐 chunk 抢占写出；读侧 `poll_read` 驱动重组 + 按 `frame_id` 严格重排交付；`poll_flush`=入队即返回；包装在 `MigratableDuplex` 外层并被迁移屏障 `wait_drained` 协同（迁移透明）；`RUST_TUNNEL_CHUNK_PACING_KBPS` 可选 pacing（默认关）。抢占自测：150 KB 视频帧中途插入的 Control/Audio chunk 排到视频剩余分片之前，重排后逐字节还原。`fec`/`nack` 未在可靠字节流启用（其下无丢包，留给未来数据报丢包模式） | `chunk_stream` 6 项；remote 全量 638 项通过 |
| W2-3/W2-4 NVENC 编码器侧 | 已落地（异步评估后不做半吊子） | `nvenc/encoder.rs`：`NV_ENC_PIC_PARAMS`/`NV_ENC_LOCK_BITSTREAM` 结构体复用（每帧不再清零 ~3 KB）、新增 `encode_into`/`encode_texture_into`/`encode_pixels_into` 复用输出缓冲（`write_packet` 一次必要拷贝）、内容自适应 `classify_content`（Static/TextUi/HighEntropy，用锁定位流已有宏块/MV 统计；Static→地板、TextUi +1/窗封顶 base+12、HighEntropy 保持 +3/-4；`RUST_TUNNEL_NVENC_CONTENT_ADAPT=0` 回退旧逻辑）；异步编码评估结论写入文档（需两段式 API/输入生命周期/真机驱动验证，不引入 CPU 轮询） | win-video 183 项通过（+10） |
| W2-4 采集/编码常驻线程模型 | 已落地 | `controlled.rs`：每会话两条常驻 OS 线程 `rt-capture`/`rt-encode`，采集/编码/COM/编码器实例常驻同一线程；tokio 侧只做定拍/判据/看门狗（虚拟时钟语义不变），std mpsc + oneshot 回传；`catch_unwind` 吞线程内 panic（看门狗兜底）；看门狗超时 `restart()` 换线程、旧结果按 generation 丢弃；`encode_loop`/`run_capture` 签名不变、现有测试零改动。热路径每拍/每帧 `spawn_blocking` 2→0；W3-2 核对确认输入相位提前/在途挂起/到期即派发已覆盖，仅补注释 | controlled 全量通过；remote 638 项 |
| W3-3 macOS 采集/编解码热路径减负 | 已落地（交叉编译通过，真机待验） | `mac-capture/sck.rs`：静止零脏矩形快路径省 57.6 KB/帧、320×180 目标缓冲直读比较（紧包零拷贝，省 ~225 KB 拷贝/帧）、`store` 释放 CVPixelBuffer 移出锁、补丁提取临时缓冲复用；`mac-capture/geometry.rs`：区域缩放预计算列区间+输出复用；`mac-video/change.rs`：亮度/网格缓冲复用、`observe_report`/`observe_in_place`/`platform_unchanged` 稳态零分配；`mac-video/color.rs`：`bgra_to_nv12` 单趟 Y/UV、`pack_rows_into`；`vt_decoder.rs` 用 `pack_rows` 去掉 4K 每帧 12.4 MB 零初始化；`vt_encoder.rs`+`annexb.rs` 帧缓冲直接拼 Annex B（`avcc_to_annex_b_into`）；`docs/macos/MACOS-REMOTE.md` 增阶段 B 热路径减负表与 §2.6 性能验收项 P1–P11 | mac-video 48 项 + mac-capture 7 项（Windows host）；aarch64-apple-darwin check/clippy `-D warnings` 通过 |
| W4-2 解码全部、呈现最新 + W4-3 慢解码兜底 | 已落地 | `controller.rs`：每帧照常解码（参考链不断），解码完成时若待解队列 ≥2 或帧龄 >120 ms 判陈旧 → 跳过 `on_frame`，每跳 3 帧强制呈现第 4 帧（追平期间间隔 ≤4 帧），非陈旧/IDR/排空后最新帧立即呈现；补丁 `on_patch` 永不节流且基底整帧必呈现；安卓 Surface 占位帧走 `on_frame_stale` 归还渲染信用；`SlowDecodeWatch`：纯解码耗时（剔除 credit_wait）连续 6 帧 > max(2×帧间隔,20 ms) 或单帧 >500 ms → 丢弃实例走既有重连/请求 IDR 路径（10 s 冷却、2 帧预热），正常 60fps 10–14 ms 不误触发 | controller 新增 10 项；remote 638 项通过 |
| W4 客户端呈现埋点与解码器健康回退 | 已落地（真机待验） | `client-gui/src/remote/present_stats.rs`：原子 `PresentStats`（到达/合并/`present_us`、≥1 s 日志、会话重置清零）；`GuiFrameSink::on_frame/on_patch` 记到达、`Nv12Callback::paint` 记上屏，`ui/session_window.rs` 显示「上屏耗时」；`decoder_health.rs`：进程级 `DecoderHealth`（10 s 内 create≥3 次 / configure 失败 / 静默退化软件 / 10 s 内 2 次解码错 → 降级软件后端 60 s 后自动恢复；`rank_decode_candidates` 复用），`win_video.rs` 解码工厂接入；零拷贝直出结论：`DecodedNv12` 为 CPU 紧包，需 win-video 跳过 staging 回读并暴露 D3D11 共享句柄 + remote 携带句柄 + wgpu 外部纹理导入，接口清单已写入 `nv12_renderer.rs` 文档 | present_stats 6 项 + decoder_health 9 项 + nv12_renderer 14 项 + client-gui check/clippy 通过 |
| W7 会话级矩阵扩展与长稳 | 已落地 | `session_matrix_tests.rs` 扩至 12 项 + 1 ignored：高 RTT 200 ms（p95 214–220 ms）/ 400 ms（p95 472–475 ms）、带宽阶跃 4M→300k→4M（升速后 429–466 ms 回到 E2E<500 ms）、链路黑洞 1.5 s 自动恢复（16–23 ms 恢复首帧、会话不关）、同 manager 重连恢复（169–176 ms）、8 s 混合受损 soak（无漂移/无重复/不关会话）与 `#[ignore]` 24 h soak 入口（`SOAK_SECONDS`）；`LinkControl` 原子热更新带宽/暂停；800 kbps 既有用例收紧 ChunkStream 队列后恢复（p95 ≈1205 ms < 2000） | session_matrix 12 passed / 1 ignored；remote 638 项两次全过 |

**第四/五轮验证汇总**：`rust-tunnel-remote --lib` **638 passed / 0 failed / 2 ignored**（连跑两次一致，约 8.6 s）；`rust-tunnel-win-video --lib` **183 passed**；`rust-tunnel-win-audio --lib` 26 passed；`rust-tunnel-mac-video` 48 passed、`rust-tunnel-mac-capture` 7 passed（Windows host 纯逻辑单测）；`client-gui` check/clippy 通过（present_stats 6 + decoder_health 9 单测通过）；remote / win-video / win-audio / client-gui `clippy -D warnings` 干净；`cargo check -p rust-tunnel-mac-capture -p rust-tunnel-mac-video --target aarch64-apple-darwin` + clippy 通过；全部改动文件 `rustfmt --check` 通过。

**仍受环境/硬件约束的项（非本轮代码可闭环）**：
1. **W4-1 真零拷贝直出呈现**：`DecodedNv12` 目前是 CPU 紧包，需要 win-video 解码跳过 staging 回读并暴露 D3D11 共享纹理句柄 + remote 协议/结构携带句柄 + wgpu 外部纹理导入；属真机 GPU 才能验证的跨 crate 改造（接口清单已在 `nv12_renderer.rs` 文档）。
2. **W3-3 虚拟显示器**（Windows IddCx / macOS CGVirtualDisplay）：需要内核驱动/WDK 签名与真机权限；macOS 其余优化已交叉编译通过，**真机验收项 P1–P11 需真机复测**。
3. **W2-4 NVENC 异步流水**：FFI 已齐但现有 API 同步返回包，需两段式提交/轮询接口 + 输入映射生命周期双缓冲 + 真机驱动验证，评估结论已写入 `encoder.rs`（未引入不可验证的异步）。
4. **W1-5 连接 ID 漫游 / 会话续传 token / 中继多候选故障切换**：当前矩阵已验证「链路黑洞 1.5 s 不关会话」「断线重连 169–176 ms」；协议级漫游（NAT rebinding 保持连接）、resume token（v15）、中继多候选需会合/中继协议扩展与双端发布门禁，尚未实现。
5. **W1-2 FEC/NACK 在线上启用**：可靠字节流（`reliable.rs`）保证交付，无丢包场景可恢复；模块与单测已就绪，待未来把可靠层改为「丢包数据报 + 帧级 ARQ/FEC」模式时启用（`ChunkStream` 已预留 `split_frame` FEC 参数入口）。

### 9.4 第六轮：零拷贝直出上屏（W4-1）与 NVENC 异步流水（W2-4）真机落地（2026-12-19 深夜）

本机为真实 Windows 11 + NVIDIA RTX 5070 Ti + Intel Graphics，以下均含**真实 GPU 测试**，不是纸面设计。

| 工作项 | 状态 | 落点 | 真机/测试验证 |
|---|---|---|---|
| W4-1 零拷贝直出上屏 · 解码端 | 已落地 | `win-video/src/decode/gpu_shared.rs`（新，~1650 行）：`H264OutputMode::GpuShared`、`GpuSharedFrame { width, height, texture_handle, produce_fence_handle, produce_value, release_fence_handle, release_value, slot }`；DXVA 解码输出 NV12 纹理后**不 staging 回读**，同 D3D11 设备 `VideoProcessorBlt`（BT.709 limited→full、按显示光圈裁源矩形）转 3-slot 环形 BGRA8 共享纹理（`SHARED_NTHANDLE|SHARED`），`ID3D11Fence` 两条共享栅栏（produce/release）做跨 API 同步（首用跳过 wait、复用先 GPU 侧 Wait release）；`MfVideoDecoder::gpu_adapter_luid()/gpu_fallback_reason()/last_gpu_us()`；软件路径/任意失败自动回退 CPU NV12。真机测试：RTX 5070 Ti 8 帧 D3D12 同卡 `OpenSharedHandle` 读回验证（slot 复用 5 次、颜色均值误差 0.738/255），单帧 CPU 侧平均 **233 µs**（壁钟 ~518 µs）vs 原 NV12 回读+转换 588 µs（壁钟 ~926 µs） | win-video `gpu_shared_decode_d3d12_interop_real_gpu` 通过；全量 197 passed |
| W4-1 零拷贝直出上屏 · 客户端呈现 | 已落地（默认启用，`RUST_TUNNEL_ZERO_COPY_PRESENT=0` 可关） | `client-gui/src/remote/zero_copy.rs`（收件箱+占位帧，解码适配器压入 `GpuSharedFrame`、返回 `is_surface_frame` 占位帧，remote 零改动；`on_frame_stale`/session 重置补发 release 防 slot 卡死）、`zero_copy_dx12.rs`（wgpu DX12 HAL：`as_hal::<wgpu::core::api::Dx12>` → `OpenSharedHandle` 纹理/双栅栏缓存 → raw queue `Wait(produce)` → `texture_from_raw` + `create_texture_from_hal(Bgra8Unorm)`；release 在下一 egui 帧经自建 D3D12 命令列表 [读→COMMON 屏障→Signal] 发出，3-slot 环允许 1 帧延迟）、`zero_copy_renderer.rs`（单纹理 WGSL sRGB/linear 双入口 + 4-tap 缩小，FSR/CAS 未接入）、`remote/mod.rs`/`win_video.rs`/`main.rs`（eframe `WgpuConfiguration` Windows 优先 DX12、登记上屏适配器 LUID；LUID/导入/后端不匹配自动回退 NV12 + 一次 warn）。真机测试（`zero_copy_wgpu_dx12_import_and_render_real_gpu`）：软件 MFT 编码→GpuShared 硬解 8 帧→wgpu DX12 同 LUID 导入→真实 `ZeroCopyCallback` 着色器绘制到离屏 Rgba8→读回比对（均值误差 0.93/255、alpha 全 255、slot 复用 5 次）通过，1.3 s | client-gui `zero_copy` 13 passed；win-video 197；全量单测 313（311 pass/2 ignored） |
| W2-4 NVENC 异步编码流水 · 引擎 | 已落地（真机） | `win-video/src/nvenc/encoder.rs`：会话 `enableEncodeAsync=1` + Win32 完成事件注册（`nvEncRegisterAsyncEvent`），3 槽 CPU 输入映射/bitstream 池、`ASYNC_MAX_IN_FLIGHT=3`；两段式 `submit_*_async`（返回 `EncodeTicket`，在飞满自动先收最老帧保序、同纹理重复提交拒绝、GPU 直通延迟 unmap 到 collect 后）/ `collect_one(timeout)`/`try_collect`/`*_into`/`in_flight()`/`is_async_enabled()`/`async_stats()`；事件 wait + `nvEncLockBitstream(doNotWait=1)` 切片轮询（≤2ms 切片、超时可重试不丢帧）；`RUST_TUNNEL_NVENC_ASYNC=0` 或初始化失败粘性回退同步；`AdaptiveQp`/重配置前排空在飞帧保序；新增 FFI 布局单测（EVENT_PARAMS/PIC_PARAMS/LOCK_BITSTREAM）。真机测试：RTX 5070 Ti 连投 6 帧全部按序取回（首/第 3 帧关键帧）、软件解码校验像素、纹理直通 3 帧+在飞重复拒绝、异步会话上同步 API 混用保序、同步回退路径通过；submit 合计 5.8–12.8 ms（前 3 帧即时返回）、在飞 collect 0.5–1.3 ms | win-video `nvenc_async_*` 实跑通过；nvenc 88 passed |
| W2-4 NVENC 异步 · 被控端流水接线 | 已落地 | `remote/src/codec.rs`：`VideoEncoderApi` 新增默认方法 `supports_deferred_output/deferred_pending/deferred_submit/deferred_collect(timeout) -> DeferredCollect{Ready, Pending}`（VP9/MFT/旧 mock 行为不变）；`controlled.rs` 编码循环 deferred 模式：`EncodeWork{frame: Option<RawFrame>, collect: CollectPlan}`、`EncodeReply.outputs: Vec<EncodedVideo>`、`pending_metas: VecDeque<FrameMeta>`（capture_ts_us/geometry/idr/forced_encode/IdrInFlight 按 FIFO 与输出配对）、首帧只提交、每帧提交后收上一帧、退出/去重/几何变化/重建/在线重配置前按序排空、背压跳过不消费 pending 元数据、失败重建并回灌关键帧请求；`RUST_TUNNEL_DEFERRED_ENCODE=0` 可关。`client-gui/src/remote/win_video.rs` `NvencAdapter`：GPU 同尺寸直通 `submit_texture_async`（在飞期间持 `Arc<dyn GpuFrame>` 保纹理池租约）、CPU 帧 `submit_bgra_async`、缩放直通仍逐帧同步 `encode_texture` 保零拷贝、`deferred_collect` Ready/Async 双队列 3 次失败才 Err。真机测试 `nvenc_adapter_deferred_pipeline_roundtrips_on_real_hardware`：640×360 连投 3+1 帧按序取回、首帧关键帧、pending 归零 | remote 新增 8 项 deferred 测试；remote 全量 **646 passed / 0 failed / 2 ignored**（连跑两次一致） |

**第六轮验证汇总**：`rust-tunnel-remote --lib` **646 passed / 2 ignored**；`rust-tunnel-win-video --lib` **197 passed / 3 ignored**（含真机 D3D11→D3D12 共享纹理互操作、NVENC 异步流水、软件 MFT 编码等）；`rust-tunnel-win-audio --lib` 26；client-gui `zero_copy` 13 passed（含真机 wgpu DX12 导入+着色器渲染读回）、`remote::win_video::` 12 passed/1 ignored、全量 313 项 311 通过/2 ignored；remote / win-video / win-audio / client-gui `clippy -D warnings` 干净；`cargo check -p rust-tunnel-client-gui`（MSVC 与 GNU）通过；改动文件 `rustfmt --check` 通过。

**W4-1 / W2-4 遗留说明**：① 零拷贝呈现的着色器未接 FSR/CAS（当前为采样+4-tap 缩小）；② 零拷贝路径依赖 eframe 在 Windows 走 DX12 且 wgpu 适配器与 DXVA 解码器同一 LUID，不匹配时自动回退原 NV12 路径并 warn（真机整窗 GUI 会话未起窗口验证，已用离屏 wgpu DX12 真实渲染读回验证同一条导入/着色器/栅栏链路）；③ 4K→1080p 缩放的 GPU 直通在 deferred 下仍逐帧同步（需多缓冲缩放纹理才能跨帧重叠，保持零拷贝）；④ 补丁模式当前 `PATCH_MODE_ENABLED=false`，零拷贝路径按全帧画面工作，若未来重新开启补丁需把补丁合成接入 GPU 纹理或回退 CPU 路径；⑤ 真机 GUI 端到端体感（含同一机器双客户端会话）仍需实机跑一轮确认。

### 9.5 收尾：4K→1080p 缩放直通改多缓冲 ring + 异步提交（2026-12-20）

原先 `TextureScaler` 只有一张持久输出纹理，4K 采集→1920 编码的 GPU 缩放直通无法多帧在飞（deferred 下只能同步 `encode_texture` 逐帧，不能跨帧重叠）。本轮补齐：

- **`win-video/src/scale.rs`**：`TextureScaler` 支持输出纹理环——`new(device)` 保持 ring=1 旧语义/测试零改动；新增 `new_pooled(device, ring)`（ring clamp 1..=255，导出 `OUTPUT_RING = 3`、`EQUAL_SIZE_SLOT = u8::MAX`）；`ScalerState.outputs: Vec<OutputSlot{texture, view}>` round-robin `next_slot`；`scale_next -> (ID3D11Texture2D, slot)`（同尺寸快路径返回源纹理克隆+哨兵且不推进环）、`plan_next_slot`（不 Blt 仅预告 slot 供释放检查）；`ScaleKey` 变化整组重建并释放旧环；输入视图缓存/SRGB-UNORM 回退/绑定策略不变。新增测试辅助 `create_bgra_texture/update_bgra_texture`。
- **`client-gui/src/remote/win_video.rs` `NvencAdapter`**：`PendingOut::Async { _gpu_hold, scaled_slot: Option<u8> }`；`collect_oldest_into_queue` 把引擎最老输出取出并把队列首个 `Async` 原地换 `Ready`（FIFO 不变量保持）；`ensure_slot_reusable(slot, 500ms)` 复用 slot 前确保旧帧已收集解映射（超时仅本帧回退读回、不覆盖在飞纹理、不丢旧帧、不永久关直通）；缩放分支 `plan_next_slot → ensure_slot_reusable → scale_next → submit_texture_async → 入队 Async{scaled_slot}`；同步 `encode_frame` 改用 `scale_next`。`nvenc/encoder.rs` 未改（`DIRECT_INPUT_CAPACITY=8` 足够环 3+采集池 4，`ASYNC_MAX_IN_FLIGHT` 已 pub；引擎满 3 时内部 `InFlight→Ready` 原地换状态不破坏 1:1 映射）。
- **真机验证（RTX 5070 Ti）**：win-video 新增 pooled ring 真机测试（4K→1080p 3 张互异 COM 指针、slot 0,1,2,0 轮转、staging 回读四象限颜色正确、改源只影响对应 slot；`new()` ring=1 兼容）；client-gui 新增 `nvenc_adapter_scaled_ring_async_pipeline_on_real_hardware`：3 帧不 collect 时 `in_flight==3`、队列全 Async slots [0,1,2]（证明真走异步而非旧同步 Ready）、软件解码 1920×1080 红/绿/蓝顺序正确；连投 4 帧复用 slot0 按序取回、混合缩放/同尺寸/缩放 slots [Some(1),None,Some(2)] 正确、全程未禁用零拷贝。
- **验证汇总**：`rust-tunnel-win-video --lib` **199 passed / 3 ignored**；client-gui `remote::win_video::` 13 passed/1 ignored、`zero_copy` 13 passed；`rust-tunnel-remote --lib` 646 passed/2 ignored；win-video / client-gui `clippy -D warnings` 干净；改动文件 `rustfmt --check` 通过。
- 遗留：slot 复用等待上限 500ms（超时回退读回本帧，不丢帧）；`nvenc/encoder.rs` 多遍/缩放等其余能力不变。

### 9.6 性能回归 A/B 实测（2026-12-20，本机回环压测）

环境：Windows 11 + NVIDIA RTX 5070 Ti + Intel Graphics（20 逻辑核，3840×2160@160 Hz 主屏）。工具：`crates/remote/examples/loopback_bench.rs`（release，`--target x86_64-pc-windows-gnu`），A/B = 优化前 `6e240b4f` 与优化后 `a2c216d3`；每场景 20 s（单次 + 关键场景复测）。资源占用由 `typeperf` 1 s 采样：CPU 为整机 20 核的百分比，GPU 为该进程所有 GPU Engine 利用率之和，内存为工作集（Working Set）。脚本与原始日志：`F:/Projects/rust-tunnel-perf/`。

| 场景 | 指标 | 优化前 6e240b4f | 优化后 a2c216d3 |
|---|---|---|---|
| S1 1080p30 DXGI + Intel QSV MFT + DXVA | 编码/解出 fps · e2e p50/p95/p99/max | 28.2 / 29.5 · 45/47/56/253 ms · enc 30.8/33/45 ms | 28.2 / 29.5 · 44/46/52/256 ms（复测 44/46/50/258）· enc 30.9/32/36 ms |
| | CPU · GPU · 工作集 | 7.1% · 21.9% · 358 MB | 6.9% · 20.7% · 340 MB |
| S2 1080p30 WGC（CPU 回读）+ QSV | 编码/解出 fps · e2e p50/p95/p99/max | 27.2 / 28.6 · 23/25/28/237 ms · 采集均 35.65 ms | 27.3 / 28.8 · 23/25/30/233 ms · 采集均 32.32 ms（−9%） |
| | CPU · GPU · 工作集 | 8.1% · 20.6% · 294 MB | 7.7% · 20.7% · 300 MB |
| S3 1080p30 WGC-GPU 零拷贝 + NVENC | 编码/解出 fps · e2e p50/p95/p99/max | 28.4 / 29.7 · 39/41/61/161 ms · enc max 37 ms | 28.4 / 29.7 · 39/41/49/147 ms · enc max 33 ms · 采集均 0.92→0.83 ms |
| | CPU · GPU · 工作集 | 6.3% · 14.6% · 254 MB | 6.2% · 14.8% · 264 MB |
| S4 4K60 WGC-GPU + NVENC（native 3840，fullscreen，20 Mbps 档） | 编码/解出 fps · e2e p50/p95/p99/max | 50.1 / 52.9 · 23/27/84/301 ms · 出码 93.8 MB/20s | 50.2 / 53.0 · 23/26/78/251 ms（复测 23/27/89/306，p99/max 在噪声内）· 出码 93.0 MB/20s |
| | CPU · GPU · 工作集 · 写阻塞 | 5.9% · 69.5% · 284 MB · 47 次 | 5.3% · 69.3% · 321 MB（+37 MB）· 32 次 |
| S5 1080p30 WGC `idle`（每 500 ms 小改动） | 出码 · e2e p95 | 1026 KB/20s · 25 ms | 1028 KB/20s · 24 ms（变化未停 ≥1.5 s，退避未触发） |
| S6 1080p30 WGC `mixed` + 2 Mbps 限速 | e2e p50/p95/p99/max | 1429/3469/3626/3691 ms | 1297/3356/3537/3609 ms（仍 ~3.4 s：`NETWORK_LIMITS_ENABLED=false`，QoS 不降档，30 fps 2.5 Mbps 灌 2 Mbps 队列） |
| S7 静态桌面（`--no-window`）+ S9 `burst` 每 5 s 切换 | 编码 fps · 出码 | 27–29 fps · 761 KB/20s（S9 1488 KB） | 27–29 fps · 791 KB/20s（S9 1500 KB）· **编码前跳过 0 帧**（本机桌面始终有变化，静止退避未触发） |
| S8 4K60 + 10 Mbps 限速 | 首帧 IDR ~8.9 MB 即占满 10 Mbps 队列（写阻塞 ~1000 ms/s），两版均未形成出帧，无有效读数 | — | — |

**读法与结论**

- 可确认的改善：DXGI/WGC/NVENC 三条路径的 E2E p95/p99 小幅下降（p95 1–2 ms、p99 4–10 ms，S4 复测中 p99/max 波动落在噪声内，±10–30 ms）；WGC CPU 回读采集耗时 −9%；NVENC 与 WGC-GPU 路径编码 p95/max 与写阻塞次数下降；CPU 整机占比 −0.2~−0.6 个百分点；4K60 出码 −0.8%。
- 内存：4K60 场景工作集 284→321 MB（+37 MB，ChunkStream/统计缓冲等），1080p 基本持平，需在长稳里观察是否有增长。
- **本压测未覆盖的优化**：loopback_bench 不走 client-gui 窗口（零拷贝直出上屏、`present_stats`、GUI 刷新不在内）；解码固定 `H264OutputMode::Nv12`（CPU 回读路径，不走 GPU 共享纹理）；NVENC 走同步 adapter（不走 deferred 异步流水与 4K→1080p ring 缩放直通）；链路是 `tokio::duplex` 字节流（无丢包/乱序/重传，可靠层 pacing/即时 ACK/SACK 快重传与 FEC/NACK 模块不在内）；WGC CPU 回读下补丁模式关闭。这些项的收益目前只有各自的硬件/单元测试数字（GPU 解码 CPU 侧 233 µs vs 回读 588 µs、NVENC 异步 submit/collect 毫秒级等），仍需真实双端 GUI 会话复测。
- 静止保活退避未在压测里复现（`编码前跳过 0 帧`），只有单测覆盖；S8 也暴露 4K 首帧 IDR ~9 MB 在 10 Mbps 链路上会长时间写阻塞（两版相同，属既有问题，非本次回归）。

### 9.7 启用 QoS 限速与 4K 首帧 IDR 修复（2026-12-20）

**1) 启用网络流量限制（`NETWORK_LIMITS_ENABLED = true`）**

- `crates/remote/src/controlled.rs`：开关翻开，QoS 闭环（AIMD + 延迟梯度估计）、内容上限（仅 VP9）、大帧分块 pacing、链路预算令牌桶、`start_capacity_probe(12 Mbps)` 起步探路全部生效。
- 同一拍防「双爬坡」：`apply_qos_feedback` 中旧入口（`on_feedback_at`）已 `Increase` 时，新入口在 `Normal/Underuse` 下不再叠一次爬坡（冷却只挂在降档上，不设闸门健康探路期一秒内 12→18→27 连跳两档，20 Mbps 上限链路会越界）；`Overuse` 仍允许新入口抢先降档。
- 测试：原先断言「关闭时忽略反馈」的 `native_quality_and_disabled_network_limits_hold_the_ceiling` 改为 `native_quality_ceiling_with_qos_downshifts_under_congestion`（原生档 + 连续严重拥塞/解码饱和反馈 → 必须压到上限之下）；新增 `healthy_feedback_does_not_double_increase_with_transport_normal`。
- 实测 2 Mbps 限速 `mixed` 场景（1080p30，WGC+QSV）：e2e p50 **1429 → 46–400 ms**、p95 **3469 → 1282–2133 ms**（`mixed` 含每 2 s 整屏切换的 burst 相位，p95 被它主导且轮次波动大）；`v4b` 1080p30 常规链路无回归（e2e p50/95/99 22/24/27 ms，出码 7.4 MB/20 s 与开关前一致）。

**2) 4K 首帧 IDR 修复（`crates/win-video/src/nvenc/encoder.rs`）**

问题：`MAX_QP=20`（intra 上限 18）强制画质地板，4K 整屏首帧 IDR 达 8925 KB；10 Mbps 链路上写阻塞 ~1000 ms/s，20 s 压测 5 s 内就无帧可用。

- 首帧放宽 intra QP：新增 `startup_relaxed_intra_qp(width, height, base_qp)`——编码尺寸 > 1080p 时首个关键帧用 `max(48, base_qp+2)`（封顶 51）作为 `qpIntra`；首个输出帧产出后 `restore_startup_intra_if_needed()` 把 `qpIntra` 恢复为 `qpInterP-2`（不重建、不插 IDR；异步会话若仍有在飞帧先排空成 `Ready` 再重配置，失败保留标志下一帧重试）。
- 起步 QP 估计落到初始 `maxQP`：创建会话时 `qpInterP/qpInterB = estimate_initial_qp(bitrate, fps, w, h, base, 46)`（此前只喂了 `AdaptiveQp` 状态，配置仍是地板 20——低码率 4K60 在 QoS 已降到 6 Mbps 时 P 帧仍按 QP 20 出到 38 Mbps，队列堆 3 s 触发强制关键帧）。
- 实测（4K60 native/fullscreen，WGC-GPU + NVENC）：
  - 首帧 IDR：**8925 KB → 1024–1025 KB**（约 8.8×）。
  - 4K60 + 10 Mbps 限速：修复前 5 s 内写阻塞卡死（无有效出帧）→ 修复后 20 s 完整跑通，出码 23.8 MB/20 s（≈9.5 Mbps，贴着 10 Mbps 上限），e2e p50/p95/p99 303/489/619 ms、max 1283 ms，解码 p50 8 ms。
  - 4K60 无限速（20 Mbps 档）：e2e p99 84→53 ms、max 301→170 ms；编码 fps 50–59 不变。
- 残余：首帧后恢复画质地板，**10 s 周期 IDR / 强制 IDR 在 4K 仍约 2.0–2.5 MB**（10 Mbps 下 t≈12 s 出现一次 1283 ms 尖峰）——属「后续关键帧受画质地板约束」的下一议题，不在本次「首帧」范围。

**验证**：`rust-tunnel-remote --lib` **647 passed / 2 ignored**（连跑两次）；`rust-tunnel-win-video --lib` **200 passed / 3 ignored**；`win-audio` 26；`client-gui` `cargo check`（MSVC + GNU）通过；remote / win-video / client-gui `clippy -D warnings` 干净；改动文件 `rustfmt --check` 通过。

### 9.8 慢链路关键帧预算 + 周期 IDR 抑制（2026-12-20 晚）

**慢链路预算规则（NVENC 编码器内，`crates/win-video/src/nvenc/encoder.rs`）**

- 预算：`KEYFRAME_LINK_BUDGET_MS = 300 ms`；单张关键帧的码率预算 = `当前目标码率(bps) × 300 ms`；画质地板整帧估计 = `宽 × 高 × 2 bit/px`（与 VBV 同口径）。预算 < 估计即「慢链路」（4K 约 < 55 Mbps 触发：10/20/40 Mbps 放宽，60 Mbps 不放宽；1080p ≥14 Mbps 不触发）。
- 动作：任何 `force_idr`（首帧 / 控制器 `RequestKeyframe` / 切档位等）命中预算时，把 `qpIntra` 放宽到 48（`startup_relaxed_intra_qp` 同规则、仅 >1080p 几何），让码控按目标码率/VBV 量化整帧关键帧（4K 约 1.0–1.2 MB vs QP18 的 2–9 MB）；该帧输出后 `restore_relaxed_intra_if_needed()` 恢复 `qpIntra = qpInterP - 2`。异步会话重配置前先排空在飞帧成 `Ready`（保序、不丢帧、限时）；失败只 debug 并保留状态下帧重试。
- 1080p 及以下不触发此规则（首帧 IDR 约 0.2–0.4 MB，慢链路档位由目标码率与 VBV 约束）。

**10 s 周期 IDR 抑制（GDR 编码器不再发兜底 IDR）**

- `VideoEncoderApi::intra_refresh_active()`（`crates/remote/src/codec.rs`，默认 `false`）：NVENC 暴露 `NvencEncoder::intra_refresh_enabled()`（驱动支持 GDR 时配置 `intraRefreshPeriod/Cnt` 即 `true`）；NVIDIA MFT 用 `MfVideoEncoder::intra_refresh_enabled()`（回读确认才 `true`）；QSV / 软件 MFT / VP9 / 旧桩均 `false`。
- `controlled.rs`：`EncodeReply` / `EncodeSnapshot` 携带 `intra_refresh`；主循环周期判定抽成纯函数 `periodic_keyframe_due(...)`——在 Video 模式 + 无待发关键帧 + 未处补丁冷却 + 距上个关键帧 ≥10 s + **编码器未启用 GDR** 时才发。GDR 编码器（NVENC / NVIDIA MFT）彻底省掉 10 s 周期 IDR；真正的参考链断裂由控制器 `RequestKeyframe` 走强制 IDR（受上面的慢链路预算约束）。

**QoS 启动误判修复（压测发现，`crates/remote/src/qos.rs`）**

- 会话首条反馈的发送/接收统计窗口起点不同、不可比：不参与投递率与 `queue_overrun` 判据。
- 无写队列证据（`local_backlog` 未满）的「出码 ≥ 1.3× 收码」要求连续 2 个可比窗口才判严重拥塞（4K60 起步实测曾把 18 Mbps 一步砍到 3.6 Mbps，健康链路白花 ~10 s 才爬回）。写队列满 / RTT 抬升的即时降档语义不变。

**实测（4K60 native/fullscreen，WGC-GPU + NVENC，RTX 5070 Ti）**

| 场景 | 改前 | 改后 |
|---|---|---|
| 4K60 + 10 Mbps 限速 14–20 s | 首帧 IDR 8925 KB；5 s 内写阻塞卡死无帧（a2c216d3）；v4 首帧 1025 KB 但 10 s 周期 IDR 2069 KB → max 1283 ms | 首帧 1025 KB、**IDR 仅 1 张（周期 IDR 消失）**；出码 16.8–19.9 MB/14–16 s（≈9.6–10 Mbps）；e2e p50 289–312 / p95 390–492 / p99 631–642 / max 1024–1633 ms |
| 4K60 无限速 | e2e p50/p95/p99 23/27/84、max 301；IDR 2 张（共 11.3 MB 级） | 23/26/47（另一次 22/25/35）、max 159–189；IDR 1 张 1025 KB；出码 57.5 MB/16 s ≈ 28.8 Mbps（与改前持平，无画质退化）；QoS 目标健康爬坡 18→27→40.5→50.6→60 Mbps |
| 1080p30 NVENC（GDR 生效） | IDR 2 张（首帧 + 10 s 周期）、e2e p99 49–61 | IDR **1 张**、e2e p50/95/99 39/41/43、出码 11.5 MB/20 s |
| 1080p30 WGC + QSV（GDR 未生效） | IDR 2 张、e2e 23/25/28 | IDR 2 张、23/25/26（周期 IDR 保留，无回归） |

**验证**：`rust-tunnel-remote --lib` **649 passed / 2 ignored**（连跑两次；新增 `periodic_keyframe_due_respects_intra_refresh_and_guards`、`first_feedback_window_mismatch_is_not_severe_overrun`，扩展慢链路回归）；`rust-tunnel-win-video --lib` **202 passed / 3 ignored**（新增 `slow_link_keyframe_budget_boundaries` 纯逻辑 + `slow_link_keyframe_budget_relaxes_intra_qp_on_real_hardware` 真机验证「IDR 提交后 qpIntra=48、收集后恢复 inter-2」，实机打印 `intra_refresh=true`）；`win-audio` 26；`client-gui` MSVC+GNU check 通过；remote / win-video / client-gui `clippy -D warnings` 干净；`rustfmt --check` 通过。

**残余**：强制 IDR 在 4K 慢链路放宽到 QP48 后仍约 1.0–1.2 MB（H.264 intra 下限），10 Mbps 上约 0.8–1.0 s，属于不可再压的分辨率/编码格式成本；起步 1 s 的首帧 IDR + 动态 QP 收敛仍有 max ~1.0–1.6 s 的冷启动尖峰；慢链路预算目前只在 NVENC 路径实现，QSV / 软件 MFT 的 4K 关键帧未放宽（且它们无 GDR，仍依赖 10 s 周期 IDR）。

### 9.9 QoS 启用后的 4K60/120 快速变动场景回归与修复（2026-12-20 下午）

**现象（用户反馈：最近优化后反而更卡，网页滚动 / 最大化最小化时明显）**：`7d736b2e` 启用 QoS 限速后，4K60 快速变动场景掉帧严重，且 120 档位编码 p95 超过 8.33 ms 节拍。

**定位（RTX 5070 Ti，`loopback_bench` release，WGC-GPU + NVENC，native 3840，60 Mbps 档，`--delay-ms 4`）**

| 场景（改前 7d736b2e） | 编码/解出 fps | e2e p50 / p95 / p99 / max (ms) | 关键证据 |
|---|---|---|---|
| 4K60 steady 12 s | 40.8 / 45.2 | 20 / 24 / 28 / 193 | 前 3 s 73 次「链路预算不足」跳帧；首帧后冻结 585 ms |
| 4K60 滚动等效（burst `--switch-ms 16`，按帧整屏变化）8 s | 8.0 / 8.1 | 18 / 168 / 202 / 209 | 编码预算跳帧 264 次/5 s；QoS 被砍到 7.5–10 Mbps；≥500 ms 冻结 6 次、max 1317 ms |
| 4K60 最大化/最小化等效（burst `--switch-ms 400`）12 s | 4.9 / 5.4 | 21 / 190 / 199 / 223 | 出码 72 MB；写阻塞 33 次；max 帧间隔 956 ms |
| 4K120 档位（`--hz 120 --fps 120`）10 s | 52.2 / 56.8 | 19 / 22 / 23 / 151 | 编码 p95 10.8–12.2 ms > 120 Hz 的 8.33 ms（两遍编码）；显示器仅 4K60，采集上限 60 fps |

根因：① NVENC VBV 旧口径 350 ms/2 bit/px 在 4K 60 Mbps 下允许单帧 2.07 MB；② 自适应 QP 的「静止/远欠预算」窗口会在切换间隙被 1–3 KB 保活帧命中，直接把上限打回 QP 20，下一次整屏变化再出 0.5–2.8 MB 巨帧，同时 EncodeBudget 令牌桶被单帧打成深欠账并持续跳帧（跳帧又减少自适应窗口能看到的帧数，收敛被拖到数秒），形成 QP 20↔46 周期振荡；③ QoS 探路用上一条瞬时 RTT 判「排空收油」，一次 30–40 ms 事件循环抖动即把探测钉死在 +5%/s（目标码率 4 s 停在 25–27 Mbps）；④ 大帧 ≥192 KiB 触发应用层 20 ms 分段 sleep；⑤ >60 fps 仍开 NVENC 四分之一分辨率两遍编码。

**改动**

- `win-video/src/nvenc/encoder.rs`：VBV 突发上界 350→100 ms（4K60 单帧上限 750 KB、4K120 同为 100 ms）；`AdaptiveQp` 新增超预算后连续安静窗口门槛（4 窗）+ 严重超预算（>2.5×）快速 +6 升档 + 静止判定要求窗口内最大单帧 ≤16 KiB 且均值 ≤4 KiB（区分保活帧与高 QP 下的小整屏切换帧），仅真正连续静止才回画质地板，非静止只按 -4 阶梯缓降；`fps > 60` 自动关闭两遍编码（实测 4K120 p95 10.8→7–8 ms）。
- `remote/src/controlled.rs`：`EncodeBudget` 突发额度 150→500 ms；关键帧不再计入令牌桶欠账；`PACING_MAX_TOTAL_WAIT` 20 ms→0（取消大帧应用层 sleep，限速交给传输层）。
- `remote/src/qos.rs`：`LINK_BUDGET_MAX_KBPS` 40→150 Mbps；探路加速（低于档位一半 ×2、过半 ×1.5，4K 原生 60 Mbps 档 12→24→48→60 用 3 tick）；`probe_queueing` 改用平滑 RTT（不再被单条尖峰钉死）。

**改后实测（同机同参数）**

| 场景 | 编码/解出 fps | e2e p50 / p95 / p99 / max (ms) | 备注 |
|---|---|---|---|
| 4K60 steady 10 s | 43.4 / 48.9 | 20 / 26 / 29 / 190 | 稳态 50–54 fps（GDI 源唯一帧上限约 53–55）；0 链路写阻塞、0 编码队列跳过 |
| 4K60 滚动等效 6 s（两次） | 稳态 53–59 编码 | 21 / 30 / 48–53 / 178–190 | 稳态 p95 24–32 ms；启动前 ~1 s 仍有一次 QP 收敛尖峰 |
| 4K60 最大化/最小化等效 8 s | 9.5 / 10.9 | 21 / 38 / 117 / 166 | 出码 9.8 MB（−86%）；稳态 p95 20–30 ms；p99 仅启动首帧 |
| 4K120 档位 8 s（显示器 60 Hz 限制） | 54.2 / 61.4 | 17 / 20 / 22 / 107 | 编码均 5.8 / p95 8.0 ms、解码 p50 5.3 / p95 6.5 ms，落在 8.33 ms 节拍内 |

**验证**：`rust-tunnel-remote --lib` 650 passed / 2 ignored；`rust-tunnel-win-video --lib` 205 passed / 3 ignored；`clippy --lib -D warnings` 通过（remote/win-video）；改动文件 `rustfmt --check` 通过。

**残余**：本机显示器 4K 最高 60 Hz，无法产生真实 4K120 采集帧，120 档数据只覆盖编码/解码单帧耗时与 60 Hz 步进吞吐；真 120 Hz 屏仍需实机复测。冷启动前 ~0.5–1 s 仍有首帧 IDR + QP 收敛尖峰（e2e max 150–190 ms）；`samples=0`（驱动未填 MV/宏块统计）导致 TextUi 分类路径在 NVENC 上实际未生效，只依赖字节比值 + 绝对单帧阈值。

### 9.10 真 4K120 复测：WGC 默认最小更新间隔 16 ms 把采集锁在 60 fps（2026-12-20 晚）

**条件**：显示器已切到 3840×2160 @160 Hz（DWM 实测合成 159.7 Hz），`loopback_bench --capture wgc-gpu --encoder nvenc --codec h264 --native --hz 120 --fps 120 --delay-ms 4`。

**定位过程**

1. 自绘 GDI 窗口（`--scenario steady`）在 4K120 档位只编出 **53 fps**，且 `WM_PAINT` 实测 130–168 Hz；`skipped≈33–60/s` 全部是「无变化跳过」，不是预算/队列丢帧。
2. 对照 `--capture dxgi`：同一负载能到 **80+ fps**（采集 115 次/s，其中约 30% 像素相同）；WGC 轨迹里所有检测都是 `changed=true`，但 WGC 新帧只以 ~53 个/秒交付（等待 6.3 ms 与 12 ms 超时交替）。
3. 细分耗时显示等待新帧 ~6.5 ms/次、拷贝 0.01 ms、变化检测 1.0 ms；把帧池从 2 加到 4 无效。
4. 读取 `GraphicsCaptureSession.MinUpdateInterval()`：**默认 160000（100 ns 单位）= 16 ms**，即 WGC 默认把交付速率限制在 ~60 fps——这就是此前所有 4K60/120 档「GDI/动画源唯一帧上限只有 53–55 fps」的真因；**显式 `SetMinUpdateInterval(0)`** 后同一负载采集即时升到 ~115 新帧/秒。

**改动**（仅 `crates/win-video/src/capture/wgc.rs`）：打开 WGC 会话后显式 `SetMinUpdateInterval(TimeSpan::ZERO)`（失败仅 debug，老系统维持默认）。

**改后实测**

| 场景（4K 原生，60 Mbps 档，`--delay-ms 4`） | 改前 | 改后 |
|---|---|---|
| 4K120 自绘 GDI 源（`steady`，160 Hz 桌面） | 编码 53 fps · 解出 52 fps · e2e p50 18 / p95 20 | 编码 81–85 fps · 解出 80–81 fps · e2e p50 18 / p95 21 · 0 丢包/0 停顿（残余 ~81 是 GDI 窗口在 160 Hz 桌面上的可见更新节奏，不是管线丢帧） |
| 4K120 WebGL 高刷动画源（Edge 全屏 `anim120.html`，rAF 160 Hz，采集目标 120） | 被 60 fps 上限锁住（同源只能 ~53） | **编码 117–118 fps · 解出 ~112（稳态 117）fps** · e2e p50 16–18 / p95 19–21 / max 138–150 · enc 均 3.9 / p95 6 ms · dec 均 6.2 / p95 7.1 ms · 丢包 0 · 停顿 0 · ≥100 ms 帧间隔 0 |

**验证**：`rust-tunnel-win-video --lib` 205 passed / 3 ignored；`clippy --lib -D warnings` 与 `rustfmt --check` 通过。

### 9.11 Direct 打洞可靠层（reliable.rs）秒级卡顿修复（2026-12-20 晚）

**症状（用户反馈：安卓连本机时"隔一会儿卡死一下、变成 0 fps"）**：平板（M367FC）连本机 Windows 客户端时，画面每隔数秒到数十秒整段停 2.5–3.5 秒，随后恢复；不是每次都发生，背景播放/操作时明显。

**定位**

- 当前实际路径为 **Direct 打洞直连**（`path=Direct`，IPv6 同前缀，自研 UDP 可靠层 `reliable.rs`），不是中继（Relay/TCP）。此前所有 4K120 基准测试都走 Relay，没覆盖这条路径。
- 平板 logcat 抓到多次同一形态：停 2.5–3.5 秒后恢复的首帧是 **IDR**，且 `capture_to_recv_ms` 就是 2.5–3.4 秒（帧在停顿开始时已捕获）；卡顿期间本机网卡发送几乎为 0（约 1 KB/0.5 s），被控实例 CPU 无异常；有几次同时 `rtt_ms=861`、`input_q=972 ms`（双向心跳与输入回显一起停）。
- 根因全部在可靠层的丢包恢复策略：
  1. `RTO_MAX = 2 s` + 指数退避（200→400→800→1600→2000 ms），连续丢包时累计 3–5 秒；
  2. 同一 `send_base` 只允许**一次**快速重传（`fast_retx_base` 闸门），重传副本再丢就只能等 RTO；
  3. RTO 只重传 `send_base` 一段，丢包簇（Wi-Fi 突发丢多段）时后面每段各等一轮 RTO；
  4. 只有非重传 RTT 样本才重算 `rto`：丢包簇里部分确认前进后 `rto` 仍停在退避上限（2 s），后续每段都按 2 s 计时；
  5. 低 RTT 链路 `pacing_gap < 1 ms` 时完全不做 pacing：一帧 4K IDR（100+ KB = 85+ 段）在一次 `pump` 里整窗突发灌进 Wi-Fi，本身又是丢包簇的诱因。

**改动（`crates/remote/src/reliable.rs`，段格式不变）**

- `RTO_MAX` 2 s → **800 ms**（覆盖高 RTT 链路，同时压掉最坏恢复时间）。
- 新增 `base_rto()`；`process_ack` 收到**任何新确认**（ACK 前进）即把 `rto` 复原到基础值（连续超时计数已清零），不再依赖下一枚非重传 RTT 样本。
- 快速重传允许同一 `send_base` 多次（上限 `MAX_FAST_RETX_PER_BASE=4`）：首次 SACK 空洞立即重传，之后每满 3 个 dup-ack 再重传一次；同一 base 的后续重传不再降 `cwnd`。
- RTO 改为**批量重传**：一次最多补发 `MAX_RTO_RETX_SEGMENTS=12` 个未确认段，跳过最近 SACK 位图已证明收到的段（`sack_base/sack_bits`）。
- TLP 同一 base 允许 2 次（`MAX_TLP_PER_BASE=2`），第二次从上一次探测时刻起算，不立刻到期。
- 段级 pacing：`gap < 1 ms` 时单次唤醒最多放行 `MAX_BURST_SEGMENTS=16` 段，余下 1 ms 后继续（约 150 Mbps 峰值上限），大帧不再整窗突发。

**实测（真 Direct，`path=Direct`，4K 原生，120 档）**

| 场景 | 改前（Direct，用户视频会话日志） | 改后（新 exe + 新 APK） |
|---|---|---|
| 4K120 anim120 60 s | 每数秒一次 2.5–3.5 s 停顿 + 0 fps，恢复首帧 IDR | 实收 **81 fps（min 59 / max 110）**、e2e 均 48.5 / max 195 ms、丢帧 0、**idle/c2r ≥ 1 s 事件 0 次**、WARN 0 |
| 4K120 extreme 60 s（每帧 48–86% 像素变化，quality 3） | — | 编码 25.7 ms 重负载超载（QoS 降档），但无可靠层停顿（唯一低帧段为解码等关键帧，包仍 60/s 到达） |

**验证**：`rust-tunnel-remote --lib` **654 passed / 2 ignored**（reliable 41 passed，新增 4 条回归：RTO 批量重传跳过 SACK、ACK 前进 RTO 复原、低 RTT 突发限流、同 base 二次 TLP）；`clippy --lib -D warnings`、`rustfmt --check` 通过。

**部署状态**：平板 APK 已重装（20:27 构建，含新可靠层）；`D://rust-tunnel//rust-tunnel-client-gui.exe` 仍是 17:48 旧构建，**需以管理员替换为新 `F://Projects//rust-tunnel//target//x86_64-pc-windows-gnu//release//rust-tunnel-client-gui.exe` 并重启 service/GUI** 才能在实际使用中生效。平板配置测试后已还原（server = www.gaojun.top:8080）。

### 9.12 B 站高速滚动仍「卡到 0 帧」：NVENC 异步流水输出超时 → 默认改回同步（2026-12-20 深夜）

**现象**：用户反馈改完可靠层后，在平板上高速滚动 B 站页面仍「滚一会卡一会、直接卡到 0 帧」（每 5–6 秒一次，停 2.5–3.4 秒后以 IDR 恢复）。

**定位过程（先复现，再分责）**

- 第一轮 `loopback_bench` 式 Mouse-Wheel 滚动（`bili_scroll.py`，32 s）**没有**触发停顿（平板 24–90 包/s 连续），所以初看「测试不卡」；但把滚动改成 **adb 真实触摸滑动**（每 0.6 s 一次 `input swipe` + 开启音频转发）后稳定复现：32 s 内 2 次 0 包秒（3.4–3.5 s），恢复首帧均为 IDR、`capture_to_recv_ms≈3300`。
- 双端对照（主机逐帧 `latency` 日志 + 平板 logcat）把停顿钉在**主机编码器**而非网络/可靠层：
  - 主机在停顿窗口内不再产出任何已编码帧（`latency: controlled seq` 断流 3.4 s，`enc_q_us≈3 260 000`）；
  - 日志原文：`NVENC 异步纹理直通不可用，本帧回退回读上传：NVENC: 异步编码等待输出超时（上限 500ms，仍在飞 3 帧）` → 约 2.0 s 后 `NVENC Drop 时在飞帧未在限时内完成…（上限 2s，仍在飞 3 帧）` → `画面编码失败，重建编码器` → 新会话首帧强制 IDR；
  - 同步落回 CPU 上传也失败（同一个卡死的异步会话），直到重建编码器才恢复。
- 直接诱因：QoS 闭环的高频在线重配置（滤波/估计器驱动，150–300 ms 就可能一次 `set_bitrate`/`set_fps`；实测码率在 3.1–6.6 Mbps 间来回跳）叠加 4K H.265 高熵大帧（120–250 KB/帧），异步会话偶发**输出完成事件永不触发**，3 个在飞槽位全部卡死。同步模式下同一负载 32 s 无一次该告警。

**实验（同机同负载）**

| 模式 | 编码耗时（4K H.265） | 回环 4K120 出码 | 高速滚动 32–45 s |
|---|---|---|---|
| 异步（默认） | 12–18 ms/帧，偶发 130–200 ms | 117 fps，enc 3.9–4.7 ms | **2 次 3.5 s 冻结**（NVENC 超时 + 重建） |
| 同步（`RUST_TUNNEL_NVENC_ASYNC=0`） | 4.8–6.2 ms/帧（p99 8.9 ms） | 112–115 fps，enc 4.8 ms | 无 NVENC 告警/冻结 |

**改动（`crates/win-video/src/nvenc/encoder.rs`）**

- `parse_async_switch` 语义反转：**默认关闭**，仅显式 `RUST_TUNNEL_NVENC_ASYNC=1`/`on`/`true` 才启用异步（模块文档与 3 条真机异步测试的跳过提示同步更新）；同步路径与异步路径的其余代码不动。

**验证（新构建、默认同步、45 s 触摸滚动 B 站页面）**

- 平板：`packets` 连续 45 s 无 0 包秒（13:24:16–13:25:01 最低 1 包/s、常态 10–39 包/s），丢帧 0，无 WARN，无重建 IDR；
- 主机：全窗口无 `NVENC … 超时` / `画面编码失败` / `重建编码器`，不再出现 3 s 级 `enc_q`；
- 该轮 B 站页面持续播放高复杂度画面时 `enc≈25–43 ms/帧`（采集/编码受页面 GPU 负载影响，fps 被 QoS 自动压低到 8–38 但连续不断流），不属于冻结类卡顿。
- 另：同步模式 32 s 触摸测试中出现过一次**不同类型的 3 s 传输停顿**（主机持续产出 3–15 Mbps，平板只收到 6–7 包/s，随后 `queue_full` 刷掉 40 帧并以 IDR 接回，`rtt_ms≈2796`）；属于 Direct/UDP 链路层问题，待后续单独观察。
- `rust-tunnel-win-video --lib` 205 passed / 3 ignored；`clippy --lib -D warnings`、`rustfmt --check` 通过。

**部署**：`F://Projects//rust-tunnel//target//x86_64-pc-windows-gnu//release//rust-tunnel-client-gui.exe` 已为默认同步的新构建；`D://rust-tunnel//rust-tunnel-client-gui.exe` 需管理员权限替换（普通用户复制被拒），替换后重启 GUI/service 才在实际会话生效。改动尚未提交（仅 `crates/win-video/src/nvenc/encoder.rs` 一处代码）。

### 9.13 NVENC 异步「输出永不完成」根因找到并修复（2026-12-20 晚）

**结论**：不是驱动偶发缺陷，是**收集方式违反 NVENC 异步契约**——旧实现在完成事件置位**之前**就每 ≤2 ms 调用一次 `nvEncLockBitstream(doNotWait = 1)` 探测输出；真机驱动（RTX 5070 Ti / 621.24）在这种提前非阻塞 lock 下会把该输出槽**永久留在 `LOCK_BUSY`**（之后新提交的帧也一并卡住），并且所有在飞帧**共用一个**完成事件也不符合编程指南「事件句柄数 = 输出缓冲数，一一对应」。

**复现**（临时探针，逻辑同生产 deferred 流水：到点先在线重配置 → 提交新帧 → 带 100 ms 超时收最老一帧；4K H.265、120 档、高熵噪声帧 160–345 KB/帧、CPU 上传）

| 场景 | 改前 |
|---|---|
| 关重配置（`reconfig=none`） | 约 19 s 卡死：1 帧在飞永久 `LOCK_BUSY` → 3 帧全卡 → 提交/重配置超时 |
| 每 200 ms 码率 3.1↔6.6 Mbps | 3.7 s 卡死 |
| 每 200 ms 帧率 120↔60 | 2.1 s 卡死 |
| 每 200 ms 码率+帧率 | 4.9 s 卡死 |
| 每 100 ms 码率+帧率 | 卡死 |

→ QoS 高频重配置**不是必要条件**，只是放大了命中率（不改的重配置也 19 s 命中）。

**归因对照**：改成「每输出槽独立事件」但仍每 2 ms 轮询 `lock(doNotWait=1)` → **0.2–0.6 s 必现**（更频繁）⇒ 问题不在共享事件，而在「事件置位前提前 lock」。

**修复（`crates/win-video/src/nvenc/encoder.rs`）**

- `AsyncResources`：单事件 → `events` 池（每个输出 bitstream / 输入槽一个已注册的手动重置事件，数量 = `ASYNC_MAX_IN_FLIGHT`）；`submit_hardware` 提交前 `ResetEvent` 该槽事件；`shutdown` 逐个注销并关闭。
- `submit_hardware`：`completionEvent` 传该槽自己的事件（不再共用）。
- `wait_lock_in_flight_at`：先 `WaitForSingleObject(槽事件, 剩余超时)`，**置位后**才 `nvEncLockBitstream(doNotWait=1)`；极端可见性滞后短步重试到 deadline。
- `try_lock_in_flight_at`：事件未置位直接返回 `Ok(None)`，**不调用** lock（`try_collect` / 非阻塞补收同样遵守）。

**验证（修复后同探针）**

| 场景 | 结果 |
|---|---|
| 每 200 ms 码率+帧率，CPU，60 s | 4218 帧，p50 13.9 / p95 19.2 / p99 20.7 / max 29.1 ms，0 超时 |
| 关重配置，CPU，60 s | 4215 帧，p50 13.9 / p99 20.8 / max 27.6 ms，0 超时 |
| 每 100 ms 码率+帧率，CPU，45 s | 4124 帧，p50 9.3 / p99 18.9 / max 21.4 ms，0 超时 |
| 每 200 ms 码率+帧率，GPU 纹理直通，60 s | 0 次超时/0 错（53–56 s 出现数次 136–236 ms 慢帧，非卡死、不累积） |

- 新增真机回归（`#[ignore]`）`nvenc_async_4k_h265_reconfig_stress_on_real_hardware`：4K H.265 噪声大帧 600 帧 + 每 7 帧一次 3.1↔6.6 Mbps / 120↔60 重配置，9.2 s 通过。
- `RUST_TUNNEL_NVENC_ASYNC=1 cargo test -p rust-tunnel-win-video --lib`：205 passed / 4 ignored；`clippy --lib -D warnings`、`rustfmt --check` 通过。

**默认开关**：仍保持**默认同步**（`RUST_TUNNEL_NVENC_ASYNC=1` 才启用异步）。修复后异步可用了，但同步实测吞吐相当且更简单；要切回默认异步只需改 `parse_async_switch` 的默认值，建议真机长跑后再定。

> 后续（2026-12-23）：低延迟 deferred 收集预算落地后，异步 e2e 与同步持平且吞吐更高，**已改为默认开启**（`RUST_TUNNEL_NVENC_ASYNC=0` 回退同步）；详见 `docs/windows/WINDOWS-REMOTE-PERF.md` §6.7。

**补记：纹理直通 136–236 ms 慢帧（13:54–13:56 那次）定位（2026-12-20 深夜）**

- 现象：GPU 纹理直通探针（4K H.265 噪声大帧 + 200 ms 一次重配置）偶发 1–3 s 慢帧簇，单帧 42–238 ms；后续 8 轮长跑（90/300/120/60 s×多轮，合计 15 min+）只有 1 轮再次命中，非必现。
- 分阶段计时（临时在 `submit_texture_async` 埋点，已还原）抓到两次：`[SUBMIT STALL] total=82.4ms register=0.0ms(hit=true) map=0.0ms encode_picture=82.3ms`、`total=151.0ms register=0.0ms map=0.0ms encode_picture=151.0ms`；同帧探针侧 `collect_wait=4–10ms`、`lat≈submit_us`。
- 结论：慢帧全部耗在驱动调用 `nvEncEncodePicture`（异步提交）**内部阻塞**，与纹理注册/映射/事件等待无关；提交返回后 4–10 ms 即出码流，无超时、无丢帧、不累积。对照：同机并发第二个 4K120 NVENC 会话 120 s、`nvidia-smi` 高频查询 120 s 均 0 慢帧；但采样显示探针运行期间 GPU 在 P0（显存 14001 MHz）↔ P3（7001 MHz）间频繁切换（桌面合成、Edge、ToDesk、WorkBuddy UI 与探针共用同一块 GPU），推测为驱动在 GPU 时钟/电源仲裁或 WDDM 调度下的瞬时提交阻塞（宿主/驱动侧现象，非编码器代码问题）。
- 影响：单帧延迟尖峰 ≤ ~0.23 s，被流水与 QoS 吸收；编码器侧无需也无可改。

### 9.14 剩余 P0/P1 六项落地 + 硬件 4:4:4 实现 + HDR 直通阻塞记录（2026-12-21）

分支 `perf/remote-p0-p1-advanced`（版本抬到 **0.32.5**，`SESSION_PROTO_VERSION` 14→15）。7 个并行 worktree 分别实现后合入，集成分支全量验证：

| 命令 | 结果 |
|---|---|
| `cargo test -p rust-tunnel-remote --lib --target x86_64-pc-windows-gnu` | **671 passed / 0 failed / 2 ignored** |
| `cargo test -p rust-tunnel-win-video --lib`（MSVC，真机 RTX 5070 Ti） | **211 passed / 0 failed / 5 ignored** |
| `cargo test -p rust-tunnel-win-audio --lib`（MSVC / GNU 带 opus） | **26 / 31 passed** |
| `cargo test -p rust-tunnel-client-gui --bin rust-tunnel-client-gui --target x86_64-pc-windows-gnu` | **319 passed / 0 failed / 2 ignored** |
| `cargo clippy -p rust-tunnel-remote --lib --target x86_64-pc-windows-gnu -- -D warnings`；`-p rust-tunnel-win-video -p rust-tunnel-win-audio --lib`；`-p rust-tunnel-client-gui --bin rust-tunnel-client-gui` | 全部通过 |
| `cargo fmt -p rust-tunnel-remote -p rust-tunnel-win-video -p rust-tunnel-win-audio -p rust-tunnel-client-gui -- --check` | 通过 |

**P0-1 可靠层丢包后吞吐塌陷 + 丢包信号接入 QoS（`reliable.rs`、`controller.rs`）**

- `Conn` 跟踪 `min_rtt`（只取非重传样本，Karn 不变）；`rtt_indicates_congestion()` = `srtt > min_rtt×1.5` **且** `srtt-min_rtt > 5ms`（避免亚毫秒链路的延迟确认抖动误判）。
- `retransmit_oldest` 分级降窗：首次 RTO 且无拥塞证据 → `ssthresh = cwnd = max(cwnd/2, 4 段)`（`MIN_CWND_FLOOR_SEGMENTS=4`）；连续 ≥2 次超时或 RTT 抬升 → 保持旧的 2 段地板 + 指数退避；`RTO_MAX=800ms`/`MAX_RETRANSMITS`/TLP/批量重传/快速重传语义不变。`grow_cwnd` 慢启动上限/快速重传降窗自洽。
- 控制器 QoS tick 每窗口用 `ReliableSnapshot` 增量 `loss_sample = (Δretransmitted, Δsent+Δretransmitted)` 喂 `BandwidthEstimator::on_loss`（`loss_permille` 不再恒 0，>10% 时实测钳制激活并随 `QosFeedback` 上报）；只对直连/打洞路径（有可靠层句柄）生效。

**P0-2 被控端编码线程看门狗（`controlled.rs`）**

- `EncodeWorker` 封装 `rt-encode` 线程（每代独立通道 + 每项独立 oneshot；`restart` 关旧通道、受控分离旧线程、起新线程；迟到的旧回执无处可送）；`ENCODE_REPLY_TIMEOUT = 3s` 覆盖 `encode_loop` 与 `flush_deferred` 的回执等待（正常 p99 <30ms、慢帧 ≤236ms、控制器 3s 无帧才判冻结/10s 断会话）。
- 超时：`warn!` + `abandon_pending_metas`（保留 keyframe/force_encode 请求）+ `encoder_live/deferred_active=false` + 清 `prev_rgba/sent_dims/applied_rates` + `worker.restart()` + 本帧 `pending_keyframe/pending_encode` 保留 → 下一帧 `create` 重建编码器并强制 IDR；`idr_in_flight` 由本帧守卫 Drop 销一次、不重复扣账。
- 虚拟时钟测试（`start_paused`）不能注册真实 3s 定时器：看门狗时限参数化为 `Option<Duration>`，生产恒 `Some(3s)`，仅该既有测试传 `None`。

**P0-3 高 RTT 接收窗口（`reliable.rs`）**

- `MAX_RECV_WINDOW` 256 → **1024 段**（≈1.23 MB 在途硬上界；`recv_ooo+recv_deliver` 同步，`window()` 仍 u16）。200/400 ms RTT 的窗口吞吐上限由 ≈12.3/6.1 Mbps 抬到 ≈49.2/24.6 Mbps；发送侧背压内存上界相应 <2 MiB。`controlled.rs`/`codec.rs` 的过时注释同步。

**P1-4 解码改用常驻 `rt-decode` 线程（`controller.rs`）**

- 会话级 `DecodeWorker`：`decode_loop` 把 `(Box<dyn VideoDecoderApi>, data)` 经通道送入固定 OS 线程执行 `decode()`、oneshot 取回 `(decoder, result, elapsed)`；`catch_unwind` 兜 panic（解码器随栈展开丢弃、线程继续接单）；`shutdown` 关通道短等后分离、`Drop` 兜底、通道断开后下次 submit 自动重建。消除每帧 `spawn_blocking` 派发与 MFT 每帧跨池线程的 COM 重初始化；状态机/补丁/慢解码看门狗/呈现节流语义不变。

**P1-5 分片帧流减少整帧拷贝（`chunk_stream.rs`、`chunk.rs`）**

- 接收：`ReadyQueue` 多段就绪队列（4B 前缀内联段 + **move** 进来的 owned 帧体），`Reassembler` 单分片帧直接 move、多分片帧只在组装时拷 1 次；原「拼 `wire` → 拷进 `ready`」两次整帧拷贝消失（多分片 3→1，单分片帧 0 次整帧拷贝）。握手原始首帧同样 move。
- 发送：`poll_write` 改「4B 前缀 + 帧级状态机 + 边收边切」，字节直接写入 `Chunk.payload`（2→1 次；握手首帧与 `wr_pending` 原语义保留）。线上格式/容量背压/重排上限/错误类型不变。

**P1-6 WGC 采集改 `FrameArrived` 事件驱动（`win-video/capture/wgc.rs`）**

- 打开采集源时 `CreateEventW`（自动复位、未触发）+ `pool.FrameArrived(...)` 回调只做 `SetEvent`；事件句柄以 `isize` 存 `Arc`，`WgcSource` 与回调共同持有，`Drop` 先 `RemoveFrameArrived` 再释放（Arc 保证句柄在回调返回前不被关闭）。注册/创建失败回退原 1 ms sleep 轮询。
- 两个采集循环统一 `wait_next_frame(deadline)`：`drain → 判 deadline → ResetEvent → 再 drain（防丢唤醒）→ WaitForSingleObject(min(剩余, 4ms))`；`WAIT_FAILED` 退 1 ms sleep；`event_wait_millis` 纯函数（剩余 <1ms 返回 None，不以 0 忙等）；`DisplayStalled`/`no_new_frame`/复用上一帧语义不变。
- **未改** `capture-pacer` 的 1 ms 轮询（`controlled.rs`）：tokio `Sleep` 实测 ~15 ms 粒度、`Condvar::wait_timeout` ~15.6 ms 粒度，精确 8–16 ms 节拍只能靠 `thread::sleep` 分片 + 末尾自旋；再降唤醒需要 Windows 高精度可等待定时器/`timeBeginPeriod` 平台分支，单列为后续项。

**P1-7 音频 A/V 同步（`win-audio/jitter.rs`、`playback.rs`、`client-gui`）**

- `Playback::push(seq, capture_ts_us, data)` 透传采集时间戳（旧 `EncodedAudio.capture_ts_us` 不再被丢弃）。
- `JitterBuffer::push_ts` + `CaptureTimeline`：首包 `play_at = 到达 + 生效 target`；之后按「采集时钟→本地播放时刻」映射排期，连续帧间隔 = 采集时间戳间隔（20 ms），到达抖动不进播放节奏；迟到阈值 `LATE_DROP_MS = 20ms` 丢弃并计数（后续走 PLC/FEC）；漂移由余量 EWMA（1/16）校正，仅高水位（>target+25ms、预热 32 包后）按每包 ≤200µs 缓慢提前锚点；欠载/断流重启清映射重锚，target 每档 +20ms 封顶 120ms、8s 健康回落。
- 基线 `DEFAULT_SYNC_BASE_MS = 50ms`（对齐视频编码/传输/解码/呈现管线数十 ms 延迟并吸收 ±15–20ms 抖动）；`buffer_ms` 反映生效 target；`capture_ts_us == 0` 完全退化旧到达节奏路径（默认 80ms）。

**P1-8 剪贴板序列号门控（`client-gui/clipboard_sync.rs`、`mod.rs`）**

- 新增纯逻辑 `ClipboardSequenceGate`（首次/变化/回到旧值放行；`seq==0` 始终放行且不写 last_seen）；Windows `request_local_clipboard` 先查 `GetClipboardSequenceNumber()`，未变直接返回（不 spawn 线程、不递增 `clipboard_read_gen`、不丢在途结果），变化才记序列号并起线程；读取失败 reset 门控、`reset_session` 复位。
- `POLL_INTERVAL`：Windows 400ms（探测零成本，同步延迟 ≤400ms），非 Windows 保持 1500ms；`windows-sys` 加 `Win32_System_DataExchange` feature（同时为 0.32.5 依赖）。

**P2 硬件 4:4:4（已实现，HEVC only）：`win-video/nvenc`、`decode`、`remote`、`client-gui`**

- 本机探测（RTX 5070 Ti，NVENC 13.1）：`yuv444_encode=1`；profile 含 `H264_HIGH_444`、`HEVC_FREXT`；输入格式含 `AYUV`/`YUV444`；`ARGB/ABGR/AYUV` 输入编码 H.264 High 444 / HEVC Rext 均成功（ffprobe: `yuv444p`）；`Y410/Y416` + `YUV444_10BIT` 被 `nvEncRegisterResource` 拒（`INVALID_PARAM`）。
- 解码：`MSH264DecoderMFT` 只能输出 NV12/YV12/IYUV/YUY2，H.264 444 报 `CopyDecodedFrame failed 0x80004005` → **H.264 444 不参与产品协商**（仅 `win-video` 底层单测保留能力）；HEVC 444：`CLSID_MSH265DecoderMFT` 本机未注册，但 `MFTEnumEx` 枚举到 `HEVCVideoExtension`，`STREAM_CHANGE` 后输出 AYUV（软件 MFT 与 DXVA 均实测解出 4/5 帧）；本机 4 色块 640×360 闭环 RGB 误差在容差内。
- 实现：`SESSION_PROTO_VERSION = 15`，`CodecOffer` 末尾追加 `h265_444`（沿用 `CodecId::H265`，控制器按码流 SPS 自动切 AYUV 输出）；协商条件 `prefer_444 && prefer_h265 && offer.h265_444 && 有 444 编码器` → `H265444EncoderFactory`（NVENC FREXT 444，Bgra 输入），否则仍 VP9 4:4:4；创建失败沿 H265→H264→VP9 回退。解码端新增 AYUV→RGBA（BT.709 limited）与 DXVA AYUV staging 回读；4:4:4 帧不压 NV12，统一 CPU RGBA（与 VP9 同一条上屏路径），GpuShared 自动降级 CPU。
- 限制：需控制器 HEVC MFT 可解 4:4:4（HEVC 扩展且输出 AYUV；DXVA 不吐 AYUV 的驱动依赖软件 MFT）；4K AYUV→RGBA CPU 转换耗时未单独压测；旧版（v14）对端握手被干净拒绝。

**P2 HDR 直通：硬阻塞在控制端 GUI 上屏（只探测、未保留任何代码；worktree 已还原到基线）**

本机（Win10 Pro 26H2 Build 26300，RTX 5070 Ti，HDR10 4K160 显示器，SDR 白点 280 nits）逐环实测：
- NVENC HEVC Main10 + P010 直通 **可行**：`bounds api (12,1)/driver (13,1)`；Main10 会话创建成功，`DXGI_FORMAT_P010` 纹理注册/编码成功，682 字节 IDR（SPS: profile_idc=2 Main10、10-bit、1280×736 crop 720）。
- 采集 **可行**：WGC `CreateFreeThreaded`/`Create` 用 `R16G16B16A16_FLOAT` 帧池在普通会话拿到 scRGB FP16（1.0=80 nits，全图 max≈3.5，采样 129600 中 85737 像素有 >1.0 高光）；DXGI Duplication FP16 在普通会话取不到帧（仅作 SYSTEM/无人值守回退）。注意 `wgc.rs` 现硬编码 `B8G8R8A8UIntNormalized`，HDR 需改帧池格式并检测 HDR 桌面回退。
- 解码 **可行**：`HEVCVideoExtension`（`MFTEnumEx`）可设输出 P010（首次 `ProcessOutput` 触发 `STREAM_CHANGE` 后再设 P010）；DXVA 输出 `IMF2DBuffer` 纹理 `DXGI_FORMAT_P010`（coded 1280×736 需按 720 裁剪；软件缓冲 < w×h×4 会 `0xC00D36B1`）；D3D11 解码 profile 表含 `HEVC_VLD_MAIN10`（P010 支持=2）。本机 `CLSID_MSH265DecoderMFT` 未注册（0x80040154），只能走枚举。
- 上屏 **硬阻塞**：OS/硬件层 DXGI 可建 HDR 交换链（`R10G10B10A2_UNORM` + `G2084_P2020` + HDR10 metadata 实测 OK；`R16G16B16A16_FLOAT` + `G10_P709`(scRGB) OK），但仓库 GUI 栈 **eframe 0.31.1 / egui-wgpu 0.31.1 / wgpu 24.0.5** 无 HDR surface 能力：`egui-wgpu preferred_framebuffer_format` 仅接受 `Rgba8Unorm|Bgra8Unorm`；`WgpuConfiguration`/`SurfaceConfiguration` 无 surface 格式/色彩空间/HDR 元数据入口；wgpu 24 全量源码无 `SetColorSpace1`/`SetHDRMetaData`/`CheckColorSpaceSupport` 调用（DX12 `Surface::configure` 建链后从不设色彩空间）→ 即使改 surface 格式也会被 DWM 按 SDR 解释。
- 结论：在「不改换 GUI 框架、不 fork/patch egui-wgpu/wgpu、不接管窗口 swapchain」约束下无法把 HDR 真正输出到 HDR 显示器；**未写半成品**。解除路径（择一，需立项）：A. 升级/打补丁 wgpu（暴露 surface 色彩空间 + HDR 元数据）+ egui-wgpu 支持 HDR surface 且 UI 按 SDR 白点合成；B. 客户端自建/接管 HDR 窗口交换链；C. 独立 HDR 视频窗口自有 swapchain。可选的完整中间阶段（不碰 HDR swapchain）：HDR 采集→Main10/P010 透传→控制端 Main10 解码→现有 8-bit SDR surface 内本地色调映射，技术可行、可作为独立里程碑。

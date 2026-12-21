//! QoS 闭环（阶段 3）：控制器反馈 → 被控端 AIMD。
//!
//! # 数据流
//!
//! ```text
//! 控制器（每秒）──QosFeedback{rtt_ms,recv_kbps,decode_ms,backlog}──▶ 被控端（每秒决策一次）
//!                                                                      │
//!                                          RateController::on_feedback ─┘
//!                                                                      │
//!                        ┌─────────────────────────────────────────────┴───────────────┐
//!                        │ 码率/帧率 → 在线重配置（vendor 补丁 6，不重建、不插 IDR）        │
//!                        │ 分辨率     → 重建编码器 + 强制 IDR（罕见，几何变化）             │
//!                        └───────────────────────────────────────────────────────────────┘
//! ```
//!
//! 反馈是**每秒一条**（控制器侧的心跳 RTT + 解码耗时 + 收码率 + 待解码积压）。被控端本地还
//! 额外量一份**出站队列积压**（编码任务的输出队列），与反馈里的积压一起参与判定。
//!
//! # 为什么是 AIMD 而不是直接设码率
//!
//! 码率/帧率都走**在线重配置**（[`crate::video::VideoEncoder::set_bitrate`] /
//! [`crate::video::VideoEncoder::set_fps`]）。**关键不变量**：普通步进（±10%/20%）**绝不**
//! 重建编码器——重建会强制一个 IDR，AIMD 每秒动一次就变成每秒一个关键帧，正好把阶段 2 要消掉的
//! 带宽尖峰引回来。只有**降编码分辨率**（几何变化，本模块的 `force_keyframe`）才需要重建 + IDR。
//!
//! # 变化面积驱动的生效上限（默认关闭，仅作可选项）
//!
//! AIMD 只看**链路**（RTT/积压），看不见**内容**：整帧编码 + VBR 会把档位预算与「画面变了
//! 多少」解耦——打字只改几十个像素，编码器照样花完预算。采集层本来就在算像素级变化检测
//! （`win-video` 的 `ChangeReport.changed_permille`）：**逐帧**交给
//! [`RateController::promote_activity`] 负责升档，每秒的 `QosFeedback` 再交给
//! [`RateController::observe_activity`] 负责带迟滞的降档。
//!
//! **默认不启用这些上限**（[`QosParams::content_caps_enabled`] = false，画质优先）：
//! 上限压低码率后，编码器的 VBV 单帧预算跟着塌，画面一变就被量化成一团（现场「切浏览器
//! 标签整页糊」）。静态画面本来就不花比特（VBR 无残差只发几 KB），不需要这层保护。
//! 打开时按三档加钳制：
//!
//! | 面积 | 等级 | 码率上限 | 帧率上限 |
//! |---|---|---|---|
//! | < 5% | UI | [`QosParams::ui_bitrate_cap_kbps`] 1.2 Mbps | 不额外压制（= 档位上限） |
//! | 5–20% | Mixed | [`QosParams::mixed_bitrate_cap_kbps`] 2.5 Mbps | 不额外压制（= 档位上限） |
//! | > 20% | Active | 不设上限（AIMD） | 不设上限（AIMD） |
//!
//! **帧率不再随内容档下调**（2026-11-16 真机 A/B）：直连链路上 RTT 只有 2–6 ms，UI 档把
//! 帧率压到 15 fps 没有带宽收益，只会让光标/窗口操作明显发顿；ToDesk 在同网络不这么做。
//! `ui_fps_cap` / `mixed_fps_cap` 仍保留为可调上限，默认 60（等于不压制）。
//!
//! 三条设计约束：
//!
//! - **升快降慢**：面积变大要立刻放开（视频一开始就要放量）。升档由**逐帧**的
//!   [`RateController::promote_activity`] 驱动——变化面积是本地、逐帧可得的信号；若只在
//!   1 Hz 的 `QosFeedback` 里升档，「安静两秒后开始拖窗/切窗口」的第一秒仍卡在 UI 档
//!   （1.2 Mbps 码率上限），用户看到的就是每次开始操作都先顿一下。面积变小则由每秒一次的
//!   [`RateController::observe_activity`] 连续 [`QosParams::cap_hold_ticks`]（2 秒）才收紧，
//!   防止视频里的单个静止帧把上限压死。
//! - **只钳制生效值，不改 AIMD 状态**：`bitrate_kbps`/`fps` 的爬升/下降历史保留，面积一变
//!   大就立刻回到 AIMD 水平，不用重新爬。上限本身也不越过档位上限。
//! - **不置 `force_keyframe`、不改 `scale`**：上限只改在线重配置的码率/帧率，绝不重建编码器
//!   或插 IDR；分辨率降级仍只由「解码耗时成为瓶颈」触发。
//!
//! 面积**不进** `QosFeedback`：那是控制器的网络反馈，面积是被控端本地的采集读数，两者方向
//! 与来源都不同；塞进线上结构要改 `SESSION_PROTO_VERSION`，而本特性不需要跨端信息。
//!
//! # 解码瓶颈与网络拥塞必须分开（阶段 4）
//!
//! 两者的**解法相反**：网络拥塞该降码率/分辨率（少占链路），解码瓶颈再降码率只会让画面更糊
//! 却一点都不减轻解码负担——真正该降的是**帧率**（单位时间要解的帧数），其次分辨率，最后才是
//! 码率。早先的闭环只有一条「码率 → 帧率 → 分辨率」阶梯，解码跟不上时先把码率砍到地板，
//! 用户看到的是「画面又糊又卡」，而解码耗时一点没降。
//!
//! 判据用**解码占用率** `decode_util = decode_ms × fps / 1000`：控制器每秒回报一帧解码耗时，
//! 乘以**实测吞吐**（[`Feedback::fps`]，被控端本地统计的窗口发送帧率；没有样本才回退到生效
//! 设定值）就是「解码器被占用的时间比例」。`>= decode_budget_ratio`（0.8）且（有积压或
//! `>= 1.0`，即单帧已经解不及）即判**饱和**；连续 `decode_bound_ticks`（2）个 tick 才动作，
//! 避免单帧抖动。饱和优先于网络拥塞判定。
//!
//! **不要用设定档帧率算占用率**：档位是用户选的上限（例如 120），实际吞吐可能只有 40 帧/秒。
//! 拿上限去乘 `decode_ms` 会把占用率放大 3 倍，把“还能跑”误判成“解码器饱和”并一路降帧
//! （现场 4K120 压测：平板 20 ms/帧、实际 ~43 fps，闭环按 120 算出 2.4 ≥ 1.0，把帧率从
//! 120 乘性打到 37 再慢慢爬回——采到的是闭环自己造的锯齿，不是真实上限）。
//!
//! 网络侧另有一条辅助判据，以及三条**防误判**的硬约束：
//! - **出/收码率比**：被控端知道自己窗口内实际发出去多少（`sent_kbps`，含补丁字节），控制器
//!   回报收到多少（`recv_kbps`）。比值 `< delivery_ratio_threshold`（0.7）连续
//!   `delivery_ratio_ticks`（3）个 tick，说明链路在真实丢包/限速（RTT 可能还没抬升）。
//!   `sent_kbps` 为 `None`（无样本/样本过期）或 `recv_kbps=0` 是「无样本」哨兵，绝不触发该路径。
//! - **RTT 必须看平滑值 + 连续 tick**：控制器每秒一条心跳样本，单条样本会被事件循环抖动、
//!   中继排队尖峰抬高几十到几百毫秒。直接拿瞬时样本比基线等于把**抖动**当**拥塞**，高 RTT
//!   中继上每秒都在降码率。故判据用 EWMA（[`RTT_EWMA_ALPHA`]）平滑后的 RTT，且要连续
//!   `rtt_congestion_ticks`（2）个 tick 才判拥塞。
//! - **队列深度不能用「> 0」判积压**：解码队列（16 帧）与出站写队列（4 帧）在正常流水线下
//!   **天然非空**——60 fps 下解码器偶尔落后半帧，随机采样到 `backlog > 0` 的概率接近一半。
//!   把「队列里有 1 帧」当拥塞会让闭环**永远**在降码率（表现为会话一开就一路降，几分钟内
//!   逼近地板）。判据因此要求积压达到 `backlog_frames`（4 帧，60 fps 下约
//!   66 ms）或 `local_backlog_frames`（2 帧 = 写队列满）才算「持续积压」。
//! - **健康不要求队列精确为空**：恢复只看「没有积压信号」（≤ 上面两个阈值）。要求 `== 0`
//!   会让一条**正常接近容量**运行的链路永远判不健康，码率只降不升，卡在远低于真实容量的
//!   工作点。
//!
//! # 分辨率只由解码瓶颈下调（网络拥塞只动码率/帧率）
//!
//! 阶段 9 曾在网络路径上加过「每像素比特数（bpp）地板」：bpp 低于 0.04 就降分辨率。真机反馈
//! 证明这条规则是错的——它把「链路预算低」直接翻译成「改几何」：1080p 会话几秒内降到
//! 608p、342p，文字完全不可读。而且降分辨率是**几何变化**，要重建编码器 + 强制 IDR，恢复又
//! 排在码率、帧率之后（逐级 +10%），一旦掉下去要一分钟才爬回来。
//!
//! 对远程控制来说，**分辨率是用户第一眼看到的东西**：宁可 1080p 略糊，也不要 342p 的「清晰」。
//! 故网络拥塞只动码率与帧率；分辨率**只**在解码器真的饱和（帧率已到下限、`decode_util` 仍
//! ≥ 1）或网络阶梯到底且 `decode_ms` 越过实测阈值时下调——那是弱控制器上唯一能自救的旋钮，
//! 且对端解码能力不会因为网络变好而变强。需要更低分辨率省带宽的用户应显式选「流畅」档
//! （[`crate::screen::QualityPreset::Smooth`]，0.5 缩放）。
//!
//! # 阈值依据
//!
//! **RTT 判据是相对的**：会话内观测到的最小 RTT（[`RateController::baseline_rtt_ms`]）代表
//! 地理/路径的固定开销，只有 RTT 相对它**显著抬升**（排队时延）才说明链路开始拥塞。中继链路
//! 常年 200 ms 本身不是问题——早先的绝对判据（`rtt > 150ms` 即降）会把它永久判成拥塞，把码率
//! 压到地板、帧率压到下限，画面卡在个位数帧率。
//!
//! **已知局限**：基线只降不升。若会话早期恰好采到一个异常低的样本，此后平滑 RTT 长期高于
//! `基线 + rtt_margin_ms`，`healthy` 就永远不成立，闭环会在码率地板附近停住。暂不做自动重学
//! （抬基线会让**真实**的持续排队时延也变成常态）；真机上把码率压垮的主因是上面那两条误判
//! （队列深度、单样本抖动），先修那两条。日志里的 `rtt_smooth` 与 `baseline` 是判断这个局限
//! 是否被触发的依据。
//!
//! **0 是「尚无样本」的哨兵**（控制器在首个心跳 ack 前用 `last_rtt_ms.unwrap_or(0)` 填 0）：
//! 它不参与基线学习，也不算健康。尚未建立基线时判据退回绝对阈值。
//!
//! - [`QosParams::rtt_margin_ms`] = 80：相对基线的排队时延容限。旧值 120 加上 2 tick
//!   确认，在 20 Mbps 限速链路上允许链路里先堆 600–800 ms 才刹车。
//! - [`QosParams::delay_threshold_ms`] = 100：**绝对地板**。基线很低（同内网）时仍不允许
//!   RTT 越过它。实际判据是 `rtt > max(baseline + rtt_margin_ms, delay_threshold_ms)`。
//! - 拥塞判据用**瞬时样本连续 2 tick**（不用 0.3 的上升 EWMA）：RTT 缓升时 EWMA 会再晚
//!   1–2 秒才越过阈值；平滑值仅用于日志 / 排空队列估计，下降侧由 0.6 的非对称衰减加速恢复。
//! - 严重拥塞 / 网络拥塞的降档按「实测容量 × 排空折扣」一次收低，避免只降 20% 追不上
//!   远超容量的目标码率；发送侧若已低于按队列深度算出的排空门槛，则不再继续降档。
//! - [`QosParams::fast_margin_ms`] = 30：健康 = `rtt <= baseline + 30ms` **且**两侧队列为空。
//! - [`QosParams::decode_ms_threshold`] = 37：**控制器侧 4K 解码实测 37–58 ms**——这是
//!   「解码成为瓶颈」的判据下限。分辨率下调的**唯一**依据是它，**不是**编码耗时（1080p 编码
//!   仅 7.9/7.7 ms，根本不是瓶颈）。默认编码宽度 ≤ [`crate::video::MAX_ENCODE_WIDTH`]（1920）
//!   时 1080p 解码远低于 37 ms，故此阈值平时不触发——它是弱控制器 / 显式 4K 路径的安全阀。
//! - [`QosParams::min_bitrate_kbps`] = 200：1080p 静止帧只需几十字节到几 KB，200 kbps 在
//!   15 fps 下仍有 ~13 KB/帧预算，够日常桌面；再低画面就不可用了，故作为地板。
//! - [`QosParams::min_fps`] = 15：低于 15 fps 交互已明显顿挫。早先照搬 远程接入 的
//!   `MIN_AUTO_FPS = 5` 是把「链路真差」的地板当成了常态——被控端硬件编码 30+ fps 完全供得起，
//!   地板不该成为默认运行点。

use crate::bw::{BandwidthEstimate, TrendState};
use crate::screen::{EncodeOptions, EncodeRates};
use std::time::{Duration, Instant};

/// 尚无 RTT 基线时的**绝对**健康阈值（毫秒）。
///
/// 只在「还没收到过任何正 RTT 样本」时有意义；正常会话的首个正样本就会建立基线，此后健康判据
/// 一律相对基线。保留它是为了在无基线时仍不把 0（未知哨兵）当成健康。
const ABSOLUTE_FAST_THRESHOLD_MS: u32 = 80;

/// RTT 上升时的平滑系数（EWMA）。
///
/// 0.3 ≈ 3 个样本的时间常数。控制器每秒发一条心跳，单条样本会被事件循环抖动、中继排队
/// 尖峰抬高几十到几百毫秒；拿瞬时值比基线等于把**抖动**当**拥塞**。平滑后单条尖峰只看得到
/// 三成幅度，连续两 tick 才越过判据（见 [`QosParams::rtt_congestion_ticks`]）。
const RTT_EWMA_ALPHA: f64 = 0.3;

/// RTT 下降时的平滑系数（EWMA）：比上升快得多（0.6）。
///
/// 调低拥塞阈值（排队时延容限 80 ms）后，原来 0.3 的对称 EWMA 在 RTT 回落后要 3–4 个
/// tick 才衰减到阈值以下——期间闭环会继续降档/不回升，相当于「余温多砍一刀」。上升慢
/// 保抖动免疫，下降快让恢复和放开立即跟上。
const RTT_EWMA_ALPHA_DOWN: f64 = 0.6;

/// 触发「严重拥塞」的 RTT 绝对下限（毫秒）：一条心跳样本达到它，说明链路里此刻至少排了
/// 这么多视频。再要求它是会话基线（地理/路径固定开销）的 3 倍以上，避免高延迟中继上的
/// 正常抖动被当成严重拥塞。
///
/// 正常拥塞按每秒 ×0.8 逐级下降；但编码器的目标码率可能远高于链路真实容量（4K 原生档位
/// 起步就是 24–60 Mbps），等 5–8 个 tick 才降到容量以下时，链路里已经堆了 1–2 秒的视频。
/// 这条路径直接按控制器实测的接收码率重定目标。
const SEVERE_RTT_FLOOR_MS: u64 = 800;

/// 出/收码率比达到它、且本地写队列已满时，判「严重拥塞」。
///
/// 这是比 RTT 更早的信号：RTT 要等排队真的传到心跳才抬升，而 `sent > recv` 说明**本窗口
/// 交给传输层的字节已经多于链路送出的字节**——队列正在增长。写队列满时 1.2 倍就够；
/// 没有写队列证据时要求更高的 1.5 倍（见 `on_feedback` 的 `queue_overrun`），避免把一次
/// 关键帧造成的窗口错位误判成拥塞。
const SEVERE_SENT_OVER_RECV: f64 = 1.2;

/// 一步降档时对控制器实测收码率打的折扣（留 10% 余量，避免刚好压在容量上反复过冲）。
const SEVERE_CAPACITY_MARGIN: f64 = 0.9;

/// 传输层带宽估计（[`RateController::on_transport_estimate`]）过载时对估计值打的折扣。
///
/// 趋势线报过载说明队列**正在形成**，估计值（`est.kbps`）已接近当前可交付容量；留 10% 余量
/// 一次降到 `est.kbps × 0.9`，让队列在几百毫秒内停止增长，而不是靠多轮 ×0.8 对半砍
/// （40 Mbps → 10 Mbps 容量按 ×0.8 要 6–7 秒，期间链路里一直堆着视频）。
const TRANSPORT_CAPACITY_MARGIN: f64 = 0.9;

/// 会话刚开始、还没有任何交付样本时的「初始链路能力」估计（kbps）。
///
/// 档位码率是**上限**，不是链路承诺：4K 原生「均衡」档起步就是 24 Mbps、「高清」40 Mbps，
/// 而家用上行常见 10–20 Mbps。若第一张整屏帧按上限的 VBV 编出来（0.35 s × 24–40 Mbps ≈
/// 1–1.7 MB），链路要 1–2 秒才送完，用户连上后切第一个窗口就卡住，并且这段积压会拖累
/// 后续几秒。这里用一个保守起点（8 Mbps，封顶 10 Mbps）让首帧先探路；拿到真实活跃流量后
/// 每秒按实测交付速率 ×1.5 向上探，正常链路几秒内就回到档位上限。
///
/// 1080p 的三档上限（2/6/10 Mbps）都 ≤ 12 Mbps，因此对 1080p 会话没有实际影响。
const INITIAL_DELIVERED_PEAK_KBPS: u32 = 8_000;

/// 「从安静回到活跃」的判定间隔：距上一张整屏级变化帧超过它，才认为用户是**重新开始操作**
/// （切窗口/开文件夹），需要对这一帧做突发封顶。
///
/// 取 250 ms：30 fps 的帧间隔是 33 ms、静止保活是 66 ms，持续运动/拖窗时永远不会触发；
/// 而「每 0.5–1 秒切一次窗口」的典型节奏每次都触发。持续切换时若用更长的间隔（如 1 s），
/// 会漏掉一半切换；若完全不看间隔（每帧都封顶），低复杂度内容（滚动文字）的实测交付速率
/// 只有几百 kbps，会把目标码率永久钉在它的 1.5 倍，画质再也上不去。
const ACTIVE_RESUME_QUIET: Duration = Duration::from_millis(250);

/// 「重新开始操作」后突发封顶的**保持时长**。
///
/// 旧实现只封顶「第一帧」：切窗口时真正撑爆链路的是头 10–20 帧（整页重绘、动画首帧、
/// 编码器在场景切换后连续几帧都按完整预算出码）。只压第一帧等于没压——2026-12-16 真机
/// A/B（4K60，反复最大化/最小化浏览器）：切换后 80–100 KB/帧、60 fps ≈ 45 Mbps，持续
/// ~150 ms，链路排水 ~25 Mbps → 中继/无线里堆 150–500 ms → 平板解码队列（8 帧）整队溢出
/// → 断链等 IDR，一次切换冻结 1.4–1.6 s。
///
/// 700 ms 覆盖「切换后的整段突发」（切换动画 + 首屏重绘 + 1–2 次关键帧往返），之后码率
/// 回到 AIMD 值——持续运动（视频、拖窗）在 0.7 s 后仍能拿到档位上限的码率。
const ACTIVE_BURST_WINDOW: Duration = Duration::from_millis(700);

/// 会话起步的链路探测码率（kbps）。
///
/// 4K 原生档位的码率上限是 24–60 Mbps，而会话开始时对端上行可能是 10–20 Mbps。若一上来
/// 就按上限编码（高熵画面 30–40 Mbps），头 1–1.5 秒链路里会堆 1–2 秒的视频再被 QoS 砍回来
/// （10 Mbps 限速实测 e2e 稳定 2.6 秒）。起点统一压到 12 Mbps 探路：1080p 档位上限本来
/// ≤ 10 Mbps，不受影响；4K 在「还没观测到拥塞」的探测期按 [`RateController`] 的 ×2 快升，
/// 充足链路 2 秒内回到档位上限，慢链路则只堆几十到几百毫秒队列就收敛。
pub const STARTUP_PROBE_KBPS: u32 = 12_000;

/// 已接近上次实测交付峰值（`bitrate ≥ 峰值 × 本比例 / 100`）时的慢探因子。
///
/// 在瓶颈带宽附近还按 +10%/秒爬升，每次过冲都会把链路队列堆到几百毫秒（1 秒反馈 +
/// 平滑 + 连续 tick 确认，等闭环反应过来已经排了 1–2 秒的视频），然后被迫砍码率，
/// 形成 3–4 秒周期的锯齿与延迟尖峰。接近实测容量后改为每次只探 +3%，小幅过冲只堆
/// 几十毫秒队列、很快就能测得新容量；链路真实变快时交付峰值随之抬升，3%/秒仍能爬上去。
const NEAR_CAPACITY_RATIO_PERCENT: u32 = 90;
const NEAR_CAPACITY_INCREASE_FACTOR: f32 = 1.05;

/// 两次码率/帧率**决策**之间的最小间隔。
///
/// 1 Hz 的 `QosFeedback` 原本就是决策节拍；2026-12-16 的即时反馈在积压 ≥4 帧时
/// 每 150 ms 发一条，若每条都按一次 tick 推进 streak，持续积压会在 0.5 s 内连下
/// 4–6 次 ×0.8 降码率（40 Mbps → 200 kbps）并把帧率从 60 一路乘到 24——真机日志里
/// 每次切窗口/视频缓冲都会触发。这里让**首条**即时反馈仍能提前触发第一次降档
/// （几百毫秒内刹车），之后决策最短间隔 1 s，与 1 Hz 节拍口径一致。
const QOS_DECISION_MIN_INTERVAL: Duration = Duration::from_secs(1);

/// 两条 `on_feedback` 间隔小于它视为「短窗即时反馈」（其 recv_kbps 与上一整秒窗口
/// 不可比，不参与投递率/严重拥塞的比值判据）。
const SHORT_FEEDBACK_GAP: Duration = Duration::from_millis(500);

/// 发送侧链路预算（[`RateController::link_budget_kbps`]）的下限 / 上限（kbps）。
///
/// 预算 = 上次活跃实测交付峰值 × 1.25：慢链路（实测 ~20–25 Mbps 的 Wi-Fi 中继）自然被压在
/// ~25–31 Mbps，不会把 80–120 KB/帧的整屏突发灌进解码队列；快链路（有线 / 5G Wi-Fi 6 实测
/// 30 Mbps 以上）按实测峰值放量，上限 150 Mbps 覆盖 4K60 原生 60 Mbps 档与 4K120 的突发
/// （旧 40 Mbps 天花板会低于 60 Mbps 档的生效均值，快速整屏变化时把帧卡在预算外）。
/// 下限 4 Mbps：很小的实测峰值（打字桌面）不应把后续内容突发压到几百 kbps。
const LINK_BUDGET_MIN_KBPS: u32 = 4_000;
const LINK_BUDGET_MAX_KBPS: u32 = 150_000;

/// 控制器回报的 QoS 观测量（[`crate::session::SessionMessage::QosFeedback`] 的引擎内表示）。
///
/// 与线上变体字段一一对应，但**不依赖 `SessionMessage`**：本模块是纯状态机，可被单测直接
/// 注入伪造序列（确定性，不依赖真实时钟）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Feedback {
    /// 心跳往返（毫秒）。
    pub rtt_ms: u32,
    /// 控制器接收码率（kbps）。
    pub recv_kbps: u32,
    /// 控制器最近一帧解码耗时（毫秒）。
    pub decode_ms: u32,
    /// 控制器待解码积压（帧数）。
    pub backlog: u32,
    /// 本窗口**实测发出帧率**（被控端本地统计，不上线；`0` = 无样本 → 回退到生效设定值）。
    ///
    /// 解码占用率必须按实际吞吐算：设定档 120 fps 时实际可能只跑 40 帧/秒，
    /// 用 120 乘 `decode_ms` 会把“还能跑”误判成“解码器饱和”（见模块文档）。
    pub fps: u32,
}

/// 一次闭环决策的动作分类（供日志与断言）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QosAction {
    /// 保持当前生效值。
    Hold,
    /// 下调（码率 / 帧率 / 分辨率之一）。
    Decrease,
    /// 上调（码率 / 帧率 / 分辨率之一）。
    Increase,
}

/// AIMD 参数。全部有明确实测依据（见模块文档），抽成结构体是为了让单测注入确定性的边界。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QosParams {
    /// 延迟**绝对地板**（毫秒）：基线很低时也不允许 RTT 越过它。
    pub delay_threshold_ms: u32,
    /// 相对基线的排队时延容限（毫秒）：`rtt > baseline + 本值` 即判拥塞。
    pub rtt_margin_ms: u32,
    /// 健康容限（毫秒）：`rtt <= baseline + 本值` **且**队列空才升 10%。
    pub fast_margin_ms: u32,
    /// 解码耗时阈值（毫秒）：**网络拥塞路径**下、帧率已到下限仍拥塞、且解码耗时达到它时，
    /// 才降编码分辨率。
    pub decode_ms_threshold: u32,
    /// 解码占用率判据（0.8 = 解码器 80% 的时间在忙）：`decode_ms × fps / 1000` 达到它、
    /// 且（有积压或单帧已解不及）即判解码饱和。
    pub decode_budget_ratio: f32,
    /// 连续多少个 tick 判解码饱和才动作（防单帧抖动）。
    pub decode_bound_ticks: u32,
    /// 控制器**解码队列**算「积压」的帧数门槛。
    ///
    /// 队列深度 `> 0` 不是积压：流水线下游总有一帧在途。60 fps 下解码器落后半帧被采样到的
    /// 概率接近一半，用 `> 0` 等于随机判拥塞。4 帧 ≈ 60 fps 下 66 ms 的额外延迟。
    pub backlog_frames: u32,
    /// 被控端**出站写队列**算「积压」的帧数门槛（写队列容量是 2）。
    ///
    /// 2 = 队列满，说明 writer 真的排不上（中继限速/卡顿），不是瞬时抖动。
    /// **不要因为队列变浅就把它降到 1**：`> 0` 是正常流水线深度，按 1 帧判定会让闭环
    /// 永远在降码率（见模块文档）。
    pub local_backlog_frames: u32,
    /// RTT 判据需要的**连续** tick 数（配合 [`RTT_EWMA_ALPHA`] 平滑）。
    pub rtt_congestion_ticks: u32,
    /// 出/收码率比阈值：`recv_kbps / sent_kbps` 低于它即视为链路在丢包/限速。
    pub delivery_ratio_threshold: f32,
    /// 出/收码率比持续低于阈值的 tick 数（达到即判网络拥塞）。
    pub delivery_ratio_ticks: u32,
    /// 拥塞时码率的乘性下降因子（0.8 = 降 20%）。
    pub decrease_factor: f32,
    /// 健康时码率的加性上升因子（1.1 = 升 10%）。
    pub increase_factor: f32,
    /// 码率**远低于上限**（不足上限四分之一）时的乘性上升因子（1.5 = 升 50%）。
    ///
    /// 纯加性 +10% 从地板（200 kbps）回到 10 Mbps 要 41 个 tick（≈41 秒），期间的画面一直
    /// 是糊的。慢启动式快升让恢复落在二十秒内；越过上限的四分之一就切回 +10%，避免在
    /// **真实容量**附近（通常就在上限的 30%–60%）来回过冲——那里用 ×1.5 会形成 2 倍幅度的
    /// 码率锯齿，用户看到的是画质反复变糊变清。
    pub increase_factor_far: f32,
    /// 码率地板（kbps）。
    pub min_bitrate_kbps: u32,
    /// 自动档帧率下限。
    pub min_fps: u8,
    /// 降分辨率时缩放比例的乘性步长（0.75 = 每次降到 3/4）。
    pub scale_step: f32,
    /// 缩放比例地板。
    pub min_scale: f32,
    /// 「持续积压」判定所需的**连续** tick 数（单次抖动不算拥塞）。
    pub backlog_ticks: u32,
    /// **UI 操作**（变化面积很小）时的生效码率上限（kbps）。
    ///
    /// 打字、点菜单、终端光标这类操作每帧只有几个千分点的像素在变，整帧编码 + VBR 却会把
    /// 档位预算花完。1080p 桌面在这种场景下 1.2 Mbps 已足够清晰（按静态文本每帧几 KB 估算），
    /// 再高只是给码率控制器送填充。**帧率不在这里下调**（见 [`Self::ui_fps_cap`]）。
    pub ui_bitrate_cap_kbps: u32,
    /// **UI 操作**时的生效帧率上限。
    ///
    /// 默认 **60**（等于不额外压制；实际生效值还会被档位上限钳制）。旧默认 15 会在直连/
    /// 局域网链路上把光标、菜单、窗口拖动压成 15 fps——那是明显的顿感，而带宽上几乎没有
    /// 收益。小面积变化的字节量本来就小，真正的带宽闸门是 [`Self::ui_bitrate_cap_kbps`]。
    pub ui_fps_cap: u8,
    /// **混合**内容（介于 UI 与运动之间）时的生效码率上限（kbps）。
    pub mixed_bitrate_cap_kbps: u32,
    /// **混合**内容时的生效帧率上限。
    ///
    /// 默认 **60**（等于不额外压制），理由同 [`Self::ui_fps_cap`]。
    pub mixed_fps_cap: u8,
    /// 变化面积低于此千分比（默认 50 = 5%）视为 **UI 操作**。
    ///
    /// 320×180 网格里 5% ≈ 2880 个格点；打字/菜单的变化远小于它。
    pub ui_ratio_permille: u16,
    /// 变化面积高于此千分比（默认 200 = 20%）视为**运动/视频**（放开到档位上限）。
    pub active_ratio_permille: u16,
    /// **收紧**内容上限需要连续这么多次「更安静」的观测（升档立刻生效，降档迟滞）。
    ///
    /// 默认 2（QoS 每秒一次反馈 ≈ 2 秒）：视频刚开始就要放量，视频停了两秒才收紧。单次
    /// 静止帧（例如视频里的黑场）不该把上限压死。
    pub cap_hold_ticks: u32,
    /// 是否**启用**内容面积驱动的码率/帧率上限。**默认关闭（画质优先）**。
    ///
    /// 上限的本意是「小面积变化别花整帧预算」，但它作用在**整帧编码器**上时有致命副作用：
    /// 码率被压低后，编码器的 VBV（单帧比特上限）跟着塌，画面一变就被量化成一团
    /// （现场「切浏览器标签整页糊」）。而且它对静态画面本来就是多余的——VBR 在没有残差时
    /// 只花几 KB。因此默认只保留：档位/原生码率上限、AIMD 的**拥塞**响应（减的是链路速率，
    /// 不是质量）、以及编码器自己的 QP 地板与单帧 VBV。内容面积仍照常上报给统计角标。
    pub content_caps_enabled: bool,
}

impl Default for QosParams {
    fn default() -> Self {
        Self {
            delay_threshold_ms: 100,
            rtt_margin_ms: 80,
            fast_margin_ms: 30,
            decode_ms_threshold: 37,
            decode_budget_ratio: 0.8,
            decode_bound_ticks: 2,
            backlog_frames: 4,
            local_backlog_frames: 2,
            rtt_congestion_ticks: 2,
            delivery_ratio_threshold: 0.7,
            delivery_ratio_ticks: 2,
            decrease_factor: 0.8,
            increase_factor: 1.1,
            increase_factor_far: 1.5,
            min_bitrate_kbps: 200,
            min_fps: 15,
            scale_step: 0.75,
            min_scale: 0.25,
            backlog_ticks: 2,
            ui_bitrate_cap_kbps: 1200,
            ui_fps_cap: 60,
            mixed_bitrate_cap_kbps: 2500,
            mixed_fps_cap: 60,
            ui_ratio_permille: 50,
            active_ratio_permille: 200,
            cap_hold_ticks: 2,
            // 画质优先：内容面积只做观测量，不再钳制码率（见字段文档）。
            content_caps_enabled: false,
        }
    }
}

/// 一次决策的结果。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QosDecision {
    /// 决策后的当前生效值（≤ 档位上限）。
    pub rates: EncodeRates,
    /// 是否强制关键帧。**仅在几何变化（降分辨率）时为真**——普通码率/帧率步进绝不置位。
    pub force_keyframe: bool,
    /// 动作分类。
    pub action: QosAction,
}

/// 由**变化面积**推出的内容活跃等级（`Ord` 用于「升档立刻、降档迟滞」的比较）。
///
/// 公开它是因为被控端要把当前档位随每秒的 [`crate::session::HostStats`] 上报给控制器
/// （统计角标显示「活跃档」）。对应的线上类型是 [`crate::session::HostActivity`]——两者
/// 刻意分开：本类型是本地策略，线上类型要能序列化。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Activity {
    /// UI 操作（打字/菜单/光标）：面积 < [`QosParams::ui_ratio_permille`]。
    Ui,
    /// 介于两者之间。
    Mixed,
    /// 运动/视频：面积 > [`QosParams::active_ratio_permille`]。
    Active,
}

impl Activity {
    /// 面向 UI 的中文标签。
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Ui => "界面",
            Self::Mixed => "混合",
            Self::Active => "运动",
        }
    }
}

impl QosParams {
    /// 某一活跃等级对应的 `(码率上限, 帧率上限)`；`Active` = 不设上限（完全交给 AIMD）。
    ///
    /// [`Self::content_caps_enabled`] 为假（默认）时恒不设上限：画质优先，面积只作观测。
    fn activity_caps(&self, activity: Activity) -> (Option<u32>, Option<u8>) {
        if !self.content_caps_enabled {
            return (None, None);
        }
        match activity {
            Activity::Ui => (Some(self.ui_bitrate_cap_kbps), Some(self.ui_fps_cap)),
            Activity::Mixed => (Some(self.mixed_bitrate_cap_kbps), Some(self.mixed_fps_cap)),
            Activity::Active => (None, None),
        }
    }
}

/// 被控端侧的码率闭环控制器（AIMD）。
///
/// 每次收到控制器的 [`Feedback`] 调用一次 [`RateController::on_feedback`]，产出新的生效值。
/// 档位上限由 [`RateController::set_ceiling`] 设定（`SetQuality` / 会话初始档位）。
#[derive(Debug, Clone)]
pub struct RateController {
    /// AIMD 参数。
    params: QosParams,
    /// 当前档位上限。
    ceiling: EncodeOptions,
    /// 当前生效目标码率（kbps）。
    bitrate_kbps: u32,
    /// 当前生效帧率。
    fps: u8,
    /// 相对档位上限的分辨率降级档数（0 = 用满上限；越大分辨率越低）。
    scale_level: u32,
    /// 分辨率最多能降几档（由 `min_scale` 推出，构造时算好）。
    max_scale_level: u32,
    /// 连续「有积压」的 tick 数。
    backlog_streak: u32,
    /// 连续判「解码饱和」的 tick 数（见模块文档的「解码瓶颈与网络拥塞必须分开」）。
    decode_bound_streak: u32,
    /// 连续「出/收码率比过低」的 tick 数。
    delivery_bad_streak: u32,
    /// 连续「出码明显高于收码」（queue_overrun 候选）的可比窗口数。
    ///
    /// 无写队列证据时要求连续 2 个可比窗口，过滤启动/窗口错位造成的一次性假象
    /// （会话起步第二个反馈曾出现 sent=9818/recv=4223 被误判成严重拥塞）。
    overrun_streak: u32,
    /// 平滑后的 RTT（毫秒，EWMA）；尚无样本时为 `None`。见 [`RTT_EWMA_ALPHA`]。
    rtt_smooth_ms: Option<f64>,
    /// 连续「平滑 RTT 越过拥塞阈值」的 tick 数。
    rtt_congested_streak: u32,
    /// 上一次动作（日志/断言用）。
    last_action: QosAction,
    /// 会话内观测到的**最小** RTT（毫秒），作为地理/路径基线；尚无真实样本时为 `None`。
    ///
    /// 只降不升：它代表链路固定开销，不应随后续排队时延抬升。RTT 为 0 是控制器「尚未采到
    /// 样本」的哨兵（见 `controller.rs` 的 `last_rtt_ms`），不参与基线更新。
    baseline_rtt_ms: Option<u32>,
    /// 当前生效的内容活跃等级（见 [`Self::observe_activity`]）。
    activity: Activity,
    /// 连续「比当前等级更安静」的观测次数（收紧上限的迟滞计数）。
    quiet_streak: u32,
    /// 内容驱动的码率上限（kbps）；`None` = 不压制（`Activity::Active`）。
    ///
    /// **只钳制 [`Self::current`] 的显示/生效值，不改 AIMD 状态**（`bitrate_kbps`）：面积一
    /// 变大就能立刻回到 AIMD 已经爬到/降到的水平，不必重新爬坡。
    content_cap_kbps: Option<u32>,
    /// 内容驱动的帧率上限；语义同 [`Self::content_cap_kbps`]。
    content_cap_fps: Option<u8>,
    /// 最近一次**活跃期间**实测交付速率（kbps）的衰减峰值，用于「重新开始操作」第一帧的突发保护。
    ///
    /// 补丁模式/静止桌面会让 AIMD 长时间停在档位上限（闭环暂停或没有字节可送），此时链路
    /// 真实容量可能远低于上限。用户一切窗口，第一张整屏帧按上限的 VBV 编出来，链路要花
    /// 几百毫秒到一秒送完——这就是「切窗口卡一下」。这一帧用峰值给码率封顶，就不会远超链路；
    /// 峰值随每秒反馈更新（实测峰值含 50% 余量；初始估计用更紧的 25%），链路变快时会逐次向上探。
    delivered_peak_kbps: Option<u32>,
    /// 上一张整屏级变化帧的时刻（见 [`ACTIVE_RESUME_QUIET`]）。
    last_active_at: Option<Instant>,
    /// 突发封顶：`(码率上限 kbps, 截止时刻)`。只改生效码率（[`Self::effective_bitrate_kbps`] /
    /// [`Self::keyframe_bitrate_kbps`]），不动 AIMD 的 `bitrate_kbps`，到期自动失效。
    burst_cap: Option<(u32, Instant)>,
    /// [`Self::delivered_peak_kbps`] 是否已经来自真实活跃流量（而不是初始估计）。
    ///
    /// 初始估计用更紧的 1.25 倍封顶（首帧只是探针）；实测峰值用 1.5 倍，给 AIMD 留出向上
    /// 爬的空间，避免低复杂度内容把目标码率钉在交付速率附近。
    delivered_peak_measured: bool,
    /// 下一次允许做码率/帧率决策的时刻（见 [`QOS_DECISION_MIN_INTERVAL`]）。
    next_decision_at: Option<Instant>,
    /// 上一次 `on_feedback_at` 的时刻（识别短窗即时反馈，见 [`SHORT_FEEDBACK_GAP`]）。
    last_feedback_at: Option<Instant>,
    /// 最近一次反馈的心跳 RTT（毫秒；0 = 无样本）。
    last_rtt_ms: Option<u32>,
    /// 是否已经观测过**链路容量证据**（RTT 抬升 / 投递率差 / 严重拥塞）。
    ///
    /// 观测到之前，码率爬升是在「探路」：按 ×2 快升（[`Self::start_capacity_probe`] 起步
    /// 12 Mbps → 24 → 档位上限），不能在 90% 实测峰值处就慢探——此时的「峰值」只是自己
    /// 刚发出去的速率（`recv ≤ sent`），慢探会把自己永久钉在探测起点。
    /// 观测到之后才启用「接近实测峰值只 +5%」的防过冲逻辑。
    capacity_known: bool,
    /// 最近一次反馈时链路是否处于「网络压力」状态（RTT 抬升/投递率差/写侧积压）。
    ///
    /// 用于发送侧链路预算（[`crate::controlled`] 的 `apply_rate_budget`）：健康链路上
    /// 预算至少给到「当前生效码率 × 1.25」，避免实测峰值被预算自身压低后形成 4–10 Mbps
    /// 的自我强化低点；一旦出现网络压力则收紧到实测交付峰值（×1.0），不再允许超发。
    network_pressure: bool,
    /// 单测/旧调用路径的逻辑时钟：每次 [`Self::on_feedback`] 前进 1 s。
    sim_clock: Instant,
    /// 内容上限的**面积倍数**（千分比，1080p = 1000）。
    ///
    /// 面积上限的语义是「只改了一小块，别为整帧花光预算」。但同样的**比例**面积在更高
    /// 分辨率上是更多像素：1080p 的 1.2 Mbps 到 4K 只剩四分之一的每像素比特，文字会被
    /// 量化糊。所以按编码像素数把上限等比放大（由被控端在几何变化时设置，见
    /// [`crate::controlled`] 的 `content_area_permille`）。
    content_area_permille: u32,
}

impl RateController {
    /// 以某个档位上限起步（生效值 = 上限）。
    #[must_use]
    pub fn new(ceiling: EncodeOptions) -> Self {
        Self::with_params(ceiling, QosParams::default())
    }

    /// 以指定参数构造（单测注入确定性边界）。
    #[must_use]
    pub fn with_params(ceiling: EncodeOptions, params: QosParams) -> Self {
        let max_scale_level = max_level_for(ceiling.scale, params.scale_step, params.min_scale);
        Self {
            params,
            ceiling,
            bitrate_kbps: ceiling.target_bitrate_kbps,
            fps: ceiling.max_fps,
            scale_level: 0,
            max_scale_level,
            backlog_streak: 0,
            decode_bound_streak: 0,
            delivery_bad_streak: 0,
            overrun_streak: 0,
            rtt_smooth_ms: None,
            rtt_congested_streak: 0,
            last_action: QosAction::Hold,
            baseline_rtt_ms: None,
            activity: Activity::Active,
            quiet_streak: 0,
            content_cap_kbps: None,
            content_cap_fps: None,
            delivered_peak_kbps: Some(INITIAL_DELIVERED_PEAK_KBPS),
            last_active_at: None,
            burst_cap: None,
            delivered_peak_measured: false,
            next_decision_at: None,
            last_feedback_at: None,
            last_rtt_ms: None,
            capacity_known: false,
            network_pressure: false,
            sim_clock: Instant::now(),
            content_area_permille: 1000,
        }
    }

    /// 当前档位上限。
    #[must_use]
    pub fn ceiling(&self) -> EncodeOptions {
        self.ceiling
    }

    /// 当前生效值（AIMD 值再按**内容上限**钳制，且不越过档位上限）。
    #[must_use]
    pub fn current(&self) -> EncodeRates {
        EncodeRates {
            bitrate_kbps: self.effective_bitrate_kbps(),
            fps: self.effective_fps(),
            scale: self.effective_scale(),
        }
    }

    /// 会话起步用保守码率探路（见 [`STARTUP_PROBE_KBPS`]）。
    ///
    /// 只压低 AIMD 起始值，不改档位上限；链路充足时探测期（[`Self::capacity_known`] 为假）
    /// 按 ×2 快升（过半后 ×1.5），几秒内回到档位上限；慢链路上第一秒只按 12 Mbps 编码，
    /// 不会先灌满队列。
    pub fn start_capacity_probe(&mut self, probe_kbps: u32) {
        let probe = probe_kbps
            .max(self.params.min_bitrate_kbps)
            .min(self.ceiling.target_bitrate_kbps);
        if probe < self.bitrate_kbps {
            self.bitrate_kbps = probe;
        }
        self.capacity_known = false;
    }

    /// 是否已观测到链路容量证据（仅日志/断言用）。
    #[must_use]
    pub fn capacity_known(&self) -> bool {
        self.capacity_known
    }

    /// 观测一帧的**变化面积**（千分比），据此收紧/放开内容驱动的码率/帧率上限。
    ///
    /// # 为什么面积驱动
    ///
    /// 整帧编码 + VBR 码率控制器的预算与「画面变了多少」无关：打字只改几十个像素，编码器
    /// 照样把档位预算花完（Intel QSV 的 CBR 甚至插填充）。变化面积是**本地免费**的信号
    /// （GPU 变化检测本来就在算），按它分三档给生效值加一个上限，UI 操作就能显著降字节，
    /// 拖窗/滚动/视频仍能放开到档位上限。
    ///
    /// # 升快降慢
    ///
    /// **升档（要求更高码率）立刻生效**：视频/拖窗一开始就要放量，晚一秒用户就看到糊。
    /// **降档（收紧上限）要连续 [`QosParams::cap_hold_ticks`] 次**「更安静」的观测：视频里的
    /// 单个静止帧（黑场、暂停画面）不该把上限压死；视频真正停了约两秒后才收紧。
    ///
    /// # 为什么不进线上结构
    ///
    /// `changed_permille` 是被控端**本地**采集层的读数，`QosFeedback` 是控制器的网络反馈，
    /// 两者方向与来源都不同。把它塞进 `QosFeedback` 会改动线上结构（`SESSION_PROTO_VERSION`
    /// 与所有旧客户端），而本特性完全不需要跨端信息。
    ///
    /// **不置关键帧、不重建编码器**：上限只改 [`Self::current`] 的码率/帧率生效值，走既有的
    /// 在线重配置（`set_bitrate` / `set_fps`），`scale` 与 `force_keyframe` 一概不动。
    pub fn observe_activity(&mut self, changed_permille: u16) {
        let observed = self.activity_of(changed_permille);

        if observed >= self.activity {
            // 升档或持平：立刻生效（视频刚开始就要放量）。
            self.activity = observed;
            self.quiet_streak = 0;
        } else {
            // 降档（收紧上限）：连续安静够久才生效。
            self.quiet_streak = self.quiet_streak.saturating_add(1);
            if self.quiet_streak >= self.params.cap_hold_ticks.max(1) {
                self.activity = observed;
                self.quiet_streak = 0;
            }
        }

        self.recompute_content_caps();
    }

    /// 按当前活跃等级 + 编码面积重算内容上限（两处调用点共用，避免口径漂移）。
    fn recompute_content_caps(&mut self) {
        let (cap_kbps, cap_fps) = self.params.activity_caps(self.activity);
        self.content_cap_kbps =
            cap_kbps.map(|kbps| kbps.saturating_mul(self.content_area_permille) / 1000);
        // 帧率上限与分辨率无关，不按面积放大。
        self.content_cap_fps = cap_fps;
    }

    /// 设置编码**面积倍数**（千分比，1080p = 1000），把内容上限等比放大到该分辨率。
    ///
    /// 被控端在编码几何确定/变化时调用（`scale` 降级也会改变尺寸）。取值钳到
    /// `[1000, 4000]`：小于 1080p 不需要放宽，大于 4K 的桌面已不在支持范围。
    /// 面积变化会立刻按当前活跃等级重算上限——几何变化本来就要重建编码器并插关键帧，
    /// 不存在「只改上限」的时机问题。
    pub fn set_content_area_permille(&mut self, permille: u32) {
        let permille = permille.clamp(1000, 4000);
        if self.content_area_permille == permille {
            return;
        }
        self.content_area_permille = permille;
        self.recompute_content_caps();
    }

    /// 当前面积倍数（千分比）。仅用于日志/断言。
    #[must_use]
    pub fn content_area_permille(&self) -> u32 {
        self.content_area_permille
    }

    /// 变化面积 → 活跃等级。三档边界见 [`QosParams::ui_ratio_permille`] /
    /// [`QosParams::active_ratio_permille`]。
    fn activity_of(&self, changed_permille: u16) -> Activity {
        if changed_permille < self.params.ui_ratio_permille {
            Activity::Ui
        } else if changed_permille > self.params.active_ratio_permille {
            Activity::Active
        } else {
            Activity::Mixed
        }
    }

    /// 逐帧观测变化面积，**只晋升**活跃等级（不参与降档迟滞）。
    ///
    /// `observe_activity` 由 1 Hz 的 `QosFeedback` 驱动；只用它做升档会让「安静 2 秒 →
    /// 开始拖窗/切窗口」的第一秒仍卡在 UI 档（1.2 Mbps 码率上限），用户看到的就是每次开始
    /// 操作都先顿一下。变化面积是本地、逐帧可得的信号，升档必须立刻生效。
    ///
    /// **只升不降**：降档仍由 `observe_activity` 按 [`QosParams::cap_hold_ticks`] 迟滞处理，
    /// 所以单个 Active 帧不会被立刻收回，单个静止帧也不会把上限压死。
    pub fn promote_activity(&mut self, changed_permille: u16) {
        let observed = self.activity_of(changed_permille);
        if observed > self.activity {
            self.activity = observed;
            self.quiet_streak = 0;
            self.recompute_content_caps();
        }
        // **重新开始操作时的突发保护**：距上一张整屏级变化帧超过 [`ACTIVE_RESUME_QUIET`]
        // （补丁模式/静止桌面后切窗口、开文件夹）时，把接下来 [`ACTIVE_BURST_WINDOW`] 内的
        // 生效码率压到「上次活跃期间实测交付速率 × 1.5（初始估计 × 1.25）」以内。
        // 只改生效值、不动 AIMD 状态；窗口内再次 Active 帧不会续期（窗口从切换那一刻起算）。
        // 持续运动/连续切换不触发——否则低复杂度内容的实测交付速率会把目标码率永久钉住
        // （滚动文字实测 1–3 Mbps）。
        if observed == Activity::Active {
            let now = Instant::now();
            let resumed = self
                .last_active_at
                .is_none_or(|at| now.saturating_duration_since(at) >= ACTIVE_RESUME_QUIET);
            self.last_active_at = Some(now);
            if resumed {
                if let Some(peak) = self.delivered_peak_kbps {
                    let factor = if self.delivered_peak_measured { 3 } else { 5 };
                    let divisor = if self.delivered_peak_measured { 2 } else { 4 };
                    let raw_cap =
                        (peak.saturating_mul(factor) / divisor).max(self.params.min_bitrate_kbps);
                    // 下限：档位上限的 3/4。冷启动静止桌面（尚无实测峰值，初始估计 8 Mbps →
                    // 首帧封顶 10 Mbps）或上一次活跃只是滚动文字（实测峰值 2–5 Mbps）时，
                    // 裸峰值封顶会把 40 Mbps 档的首次开浏览器/整屏重绘压到 10–18 Mbps 达
                    // 700 ms：编码预算随之跳帧、自适应 QP 误判为高熵超预算而升到 29+，
                    // 用户看到一次明显卡顿 + 模糊。压到 3/4 仍能削掉最尖的整屏突发（配合
                    // 150 ms-1 s 的即时 QoS 反馈与编码预算收紧），不再把正常出码腰斩。
                    let floor_cap = self.ceiling.target_bitrate_kbps.saturating_mul(3) / 4;
                    let cap = raw_cap.max(floor_cap).max(self.params.min_bitrate_kbps);
                    if cap < self.bitrate_kbps {
                        self.burst_cap = Some((cap, now + ACTIVE_BURST_WINDOW));
                    }
                }
            }
        }
    }

    /// 当前生效的突发封顶（kbps）；窗口过期时为 `None`。仅用于日志/断言。
    #[must_use]
    pub fn burst_cap_kbps(&self) -> Option<u32> {
        self.burst_cap
            .filter(|(_, until)| Instant::now() < *until)
            .map(|(cap, _)| cap)
    }

    /// 发送侧**链路预算**（kbps）：出码令牌桶的速率上限（见 `controlled.rs` 的 `EncodeBudget`）。
    ///
    /// 取「上次活跃期间实测交付峰值 × 1.25」，钳在 [`LINK_BUDGET_MIN_KBPS`]..=[`LINK_BUDGET_MAX_KBPS`]。
    /// 尚未有实测样本时用保守初始峰值（[`INITIAL_DELIVERED_PEAK_KBPS`]）。峰值只在活跃流量下
    /// 采样、补丁/静止期间保留，所以它记住的正是「上一次活跃时这条链路跑出过多少」。
    #[must_use]
    pub fn link_budget_kbps(&self) -> u32 {
        let peak = self
            .delivered_peak_kbps
            .unwrap_or(INITIAL_DELIVERED_PEAK_KBPS);
        peak.saturating_add(peak / 4)
            .clamp(LINK_BUDGET_MIN_KBPS, LINK_BUDGET_MAX_KBPS)
    }

    /// 最近一次反馈时链路是否处于网络压力状态（见 [`Self::network_pressure`]）。
    #[must_use]
    pub fn network_pressure(&self) -> bool {
        self.network_pressure
    }

    /// 网络有压力时的发送预算：实测交付峰值本身（不再 ×1.25 加余量），钳在预算上下限。
    #[must_use]
    pub fn constrained_budget_kbps(&self) -> u32 {
        let peak = self
            .delivered_peak_kbps
            .unwrap_or(INITIAL_DELIVERED_PEAK_KBPS);
        peak.clamp(LINK_BUDGET_MIN_KBPS, LINK_BUDGET_MAX_KBPS)
    }

    /// 把 AIMD 码率再按（仍有效的）突发封顶钳一次。
    fn burst_capped(&self, kbps: u32) -> u32 {
        match self.burst_cap_kbps() {
            Some(cap) => kbps.min(cap),
            None => kbps,
        }
    }

    /// 开/关内容面积上限（见 [`QosParams::content_caps_enabled`]）。
    ///
    /// 被控端按**编码器类型**决定：VP9 走 CBR，静止画面也会把目标码率灌满，需要这层上限；
    /// H.264（NVENC/QSV 峰值受限 VBR）没有残差时只发几 KB，上限只会压低 VBV 单帧预算、
    /// 让画面一变就糊，故关闭。
    pub fn set_content_caps_enabled(&mut self, enabled: bool) {
        if self.params.content_caps_enabled == enabled {
            return;
        }
        self.params.content_caps_enabled = enabled;
        self.recompute_content_caps();
    }

    /// 当前是否启用内容面积上限。仅用于日志/断言。
    #[must_use]
    pub fn content_caps_enabled(&self) -> bool {
        self.params.content_caps_enabled
    }

    /// 当前**内容驱动**的码率上限（kbps）；`None` = 不压制。仅用于日志/断言。
    #[must_use]
    pub fn content_cap_kbps(&self) -> Option<u32> {
        self.content_cap_kbps
    }

    /// 当前**内容驱动**的帧率上限；`None` = 不压制。仅用于日志/断言。
    #[must_use]
    pub fn content_cap_fps(&self) -> Option<u8> {
        self.content_cap_fps
    }

    /// **关键帧**应使用的目标码率（kbps）：AIMD 值，**不受内容面积上限钳制**。
    ///
    /// 面积上限的语义是「只改了一小块，别为整帧花光预算」，这只对 **P 帧**成立：
    /// 关键帧要编码整幅画面，按 UI 档的 1.2 Mbps 编 1080p 时，VBV 只允许几 KB，
    /// 文本必然糊成一团。更糟的是静态画面的 P 帧几乎没有残差，关键帧糊掉的细节**永远
    /// 补不回来**，只能等下一次内容变化——用户看到的就是「静止一会儿字突然完全看不清」。
    ///
    /// 因此关键帧取 AIMD 的 `bitrate_kbps`：它仍 ≤ 档位上限、仍随真实拥塞下调，只跳过
    /// `content_cap_kbps` 这一层。发送侧的大帧 pacing 也用这个值——pacing 描述的是**链路
    /// 速率**，按 1.2 Mbps 摊开一个关键帧只会白加延迟。
    #[must_use]
    pub fn keyframe_bitrate_kbps(&self) -> u32 {
        // 关键帧是切换瞬间最大的一笔突发：突发封顶对 IDR 同样生效（否则 4K 40 Mbps 档一张
        // IDR 可到 200–400 KB，链路要 100+ ms 才写得完）。封顶过期即回到 AIMD 码率。
        self.burst_capped(self.bitrate_kbps)
    }

    /// 当前生效的内容活跃等级（[`Self::observe_activity`] 的结果，含迟滞）。
    ///
    /// 被控端每秒把它映射成 [`crate::session::HostActivity`] 上报给控制器（统计角标
    /// 显示「活跃档」）。它只描述**内容**，不是拥塞判据。
    #[must_use]
    pub fn activity(&self) -> Activity {
        self.activity
    }

    /// 上一次动作。
    #[must_use]
    pub fn last_action(&self) -> QosAction {
        self.last_action
    }

    /// 会话内观测到的最小 RTT（地理/路径基线）；尚无真实样本时为 `None`。
    #[must_use]
    pub fn baseline_rtt_ms(&self) -> Option<u32> {
        self.baseline_rtt_ms
    }

    /// EWMA 平滑后的 RTT（毫秒）；尚无真实样本时为 `None`。仅用于日志/断言。
    #[must_use]
    pub fn smoothed_rtt_ms(&self) -> Option<f64> {
        self.rtt_smooth_ms
    }

    /// 切换档位上限并**重置**闭环（生效值回到新上限）。
    ///
    /// `SetQuality` 走这里：换档位是用户显式意图，闭环的降级历史不应带到新档位。调用方随后
    /// 强制一个关键帧（编码尺寸可能变化）。
    pub fn set_ceiling(&mut self, ceiling: EncodeOptions) {
        self.ceiling = ceiling;
        self.max_scale_level =
            max_level_for(ceiling.scale, self.params.scale_step, self.params.min_scale);
        self.bitrate_kbps = ceiling.target_bitrate_kbps;
        self.fps = ceiling.max_fps;
        self.scale_level = 0;
        self.backlog_streak = 0;
        self.decode_bound_streak = 0;
        self.delivery_bad_streak = 0;
        self.overrun_streak = 0;
        self.rtt_congested_streak = 0;
        self.burst_cap = None;
        self.next_decision_at = None;
        self.network_pressure = false;
        self.last_action = QosAction::Hold;
    }

    /// 只改帧率**上限**（控制器显式选择 30 / 60），码率 / 缩放 / 闭环历史一概不动。
    ///
    /// 与 [`Self::set_ceiling`] 的区别：换画质档位是「换一整套上限」，而帧率选择只覆盖
    /// `max_fps`——用户选了 60 之后再把画质切到「流畅」，帧率仍应是 60（调用方在 `SetQuality`
    /// 之后重新应用本方法，见 `controlled.rs`）。
    ///
    /// `fps` 被钳到 `[min_fps, 120]`；当前生效帧率同步到新上限（用户显式意图，重置到上限），
    /// 下一次 QoS 反馈再按网络状况在它之下调整。**不改编码器**：调用方走在线重配置。
    pub fn set_frame_rate_ceiling(&mut self, fps: u8) {
        let fps = fps.clamp(self.params.min_fps.max(1), 120);
        self.ceiling.max_fps = fps;
        self.fps = fps;
    }

    /// 处理一次反馈，产出新的生效值。
    ///
    /// `local_backlog` 是被控端**本地**出站队列的积压帧数（编码任务的输出队列）；与反馈里的
    /// 控制器侧积压一起参与判定。
    ///
    /// `sent_kbps` 是被控端本窗口**实际交给画面队列**的码率（视频与补丁字节之和）。
    /// `None` = **没有可信样本**（尚未采样，或样本已过期——例如补丁模式下编码任务的出码
    /// 读数被冻结）：此时绝不走投递率判据，否则会拿两个不可比的窗口算出假丢包并降码率。
    /// `Some` 时才与控制器回报的 `recv_kbps` 一起算**投递率**——RTT 还没抬升时，投递率是
    /// 唯一能看出链路在丢包/限速的信号。
    pub fn on_feedback(
        &mut self,
        fb: Feedback,
        local_backlog: u32,
        sent_kbps: Option<u32>,
    ) -> QosDecision {
        // 旧调用/单测路径：逻辑时钟每次前进 1 s，保持「每个 on_feedback 即一个 1 Hz 节拍」。
        self.sim_clock += Duration::from_secs(1);
        let now = self.sim_clock;
        self.on_feedback_at(fb, local_backlog, sent_kbps, now)
    }

    /// 带时间戳的反馈处理（生产路径传入 `Instant::now()`）。
    ///
    /// `now` 用于两个时间口径：短窗即时反馈识别（[`SHORT_FEEDBACK_GAP`]）与决策节流
    /// （[`QOS_DECISION_MIN_INTERVAL`]）。
    #[expect(
        clippy::too_many_lines,
        reason = "与旧 on_feedback 相同的共享中间量流程，仅新增时间口径"
    )]
    pub fn on_feedback_at(
        &mut self,
        fb: Feedback,
        local_backlog: u32,
        sent_kbps: Option<u32>,
        now: Instant,
    ) -> QosDecision {
        let short_feedback = self
            .last_feedback_at
            .is_some_and(|at| now.saturating_duration_since(at) < SHORT_FEEDBACK_GAP);
        // 会话首条反馈：两端的发送/接收统计窗口起点不同（控制器从首帧到达才开窗、被控端
        // 从首帧发出就开窗），`sent_kbps` 与 `recv_kbps` 不可比——按短窗反馈同等处理，
        // 不参与投递率与 queue_overrun 判据（4K60 首条反馈 sent=7085/recv=4054 曾被误判成
        // 严重拥塞，把 18 Mbps 目标一步砍到 3.6 Mbps，健康链路白花 ~10 秒才爬回来）。
        let first_feedback = self.last_feedback_at.is_none();
        self.last_feedback_at = Some(now);
        if fb.rtt_ms > 0 {
            self.last_rtt_ms = Some(fb.rtt_ms);
        }
        // 会话内最小 RTT = 地理/路径基线（只降不升）。RTT 为 0 是控制器「尚无样本」的哨兵，
        // 不能让它把基线永久钉在 0（否则真实链路再也判不成健康、也永远相对基线上涨）。
        if fb.rtt_ms > 0 {
            self.baseline_rtt_ms = Some(
                self.baseline_rtt_ms
                    .map_or(fb.rtt_ms, |old| old.min(fb.rtt_ms)),
            );
            // 平滑 RTT：单条样本的抖动不该被当成排队时延（见 [`RTT_EWMA_ALPHA`]）。
            let sample = f64::from(fb.rtt_ms);
            self.rtt_smooth_ms = Some(match self.rtt_smooth_ms {
                Some(prev) => {
                    let alpha = if sample > prev {
                        RTT_EWMA_ALPHA
                    } else {
                        RTT_EWMA_ALPHA_DOWN
                    };
                    prev * (1.0 - alpha) + sample * alpha
                }
                None => sample,
            });
        }

        // 积压必须达到**队列门槛**才算：队列非空是流水线的常态，不是拥塞（见模块文档）。
        let decode_backlog = fb.backlog >= self.params.backlog_frames;
        let backed_up = decode_backlog || local_backlog >= self.params.local_backlog_frames;
        if backed_up {
            self.backlog_streak = self.backlog_streak.saturating_add(1);
        } else {
            self.backlog_streak = 0;
        }

        // 解码占用率：`decode_ms × fps / 1000` = 解码器忙于解码的时间比例。
        // `decode_ms == 0` 是「尚无解码样本」哨兵（首帧前），不参与饱和判定。
        // fps 用**本窗口实测发出帧率**（`fb.fps`）；没有样本（0）才回退到生效设定值。
        let fps = if fb.fps > 0 {
            fb.fps
        } else {
            u32::from(self.current().fps)
        }
        .max(1);
        let decode_util = f64::from(fb.decode_ms) * f64::from(fps) / 1000.0;
        let saturated = fb.decode_ms > 0
            && decode_util >= f64::from(self.params.decode_budget_ratio)
            && (decode_backlog || decode_util >= 1.0);
        if saturated {
            self.decode_bound_streak = self.decode_bound_streak.saturating_add(1);
        } else {
            self.decode_bound_streak = 0;
        }

        // 投递率：`recv/sent` 持续低于阈值 = 链路在丢/限。`sent_kbps` 为 `None`（无样本/
        // 样本过期）或任一侧过低都是「无样本」哨兵，绝不触发（否则会话刚开始、静止画面、
        // 补丁模式冻结的旧值都会把闭环误判成丢包）。
        let delivery_bad = sent_kbps.is_some_and(|sent| {
            sent >= 100
                && fb.recv_kbps > 0
                && f64::from(fb.recv_kbps) / f64::from(sent)
                    < f64::from(self.params.delivery_ratio_threshold)
        });
        // 短窗即时反馈 / 首条反馈的 recv_kbps 与 sent_kbps 窗口不可比：不计入也不清零
        // 投递率 streak，等下一个 1 s 节拍再判。
        if !short_feedback && !first_feedback {
            if delivery_bad {
                self.delivery_bad_streak = self.delivery_bad_streak.saturating_add(1);
            } else {
                self.delivery_bad_streak = 0;
            }
        }
        let delivery_bad_sustained = self.delivery_bad_streak >= self.params.delivery_ratio_ticks;

        // 交付速率峰值（见 [`Self::delivered_peak_kbps`]）：只在确实有量时采样，并把样本钳到
        // `sent`——同一个窗口里不可能「收得比发得多」，钳掉窗口错位造成的虚高。5%/tick 衰减
        // 让很久以前的峰值逐渐失效，但补丁模式里 `on_feedback` 被跳过，峰值会原样保留到下次
        // 活跃（这正是我们要记住的「上一次活跃时的链路能力」）。
        if let Some(sent) = sent_kbps {
            if sent >= 500 && fb.recv_kbps > 0 {
                let sample = fb.recv_kbps.min(sent);
                let previous = self.delivered_peak_kbps.unwrap_or(0);
                // 只有本次确实在往峰值附近发（≥ 峰值 80%）却收得少，才认为容量下降了并衰减；
                // 发送远低于峰值（QoS 刚降过档/正在慢探）时峰值只是没被检验，不是被推翻——
                // 若照旧 5%/tick 衰减，峰值会追着当前码率往下掉，闭环永远爬不回真实容量
                // （20 Mbps 链路实测会在 ~10 Mbps 停住）。
                let decayed = if sent.saturating_mul(100) >= previous.saturating_mul(80) {
                    previous.saturating_mul(19) / 20
                } else {
                    previous
                };
                self.delivered_peak_kbps = Some(decayed.max(sample));
                self.delivered_peak_measured = true;
            }
        }

        // 拥塞 = 平滑 RTT 相对基线显著抬升 **或** 持续积压 **或** 投递率持续过低。
        // 尚无基线时退回绝对地板。绝对地板保证基线很低时仍不允许高延迟。
        let congestion_threshold =
            self.baseline_rtt_ms
                .map_or(self.params.delay_threshold_ms, |baseline| {
                    baseline
                        .saturating_add(self.params.rtt_margin_ms)
                        .max(self.params.delay_threshold_ms)
                });
        // 用**瞬时样本**比阈值，并要求连续 `rtt_congestion_ticks` 个 tick。
        //
        // 旧实现用 EWMA（上升 α=0.3）：限速链路上队列从 120→200→350→520 ms 缓慢爬升时，
        // 平滑值要到第 3–4 秒才越过阈值（120 ms 样本把 4ms 基线只拉到 39 ms），等闭环
        // 刹车时链路已堆 600 ms（10 Mbps 限速实测）。瞬时样本 + 连续 2 tick 已能滤掉单条
        // 抖动尖峰（实测抖动链路 100/260 交替永远凑不出连续 2 次），却能在第二个明显
        // 抬升的样本就刹车。单条异常尖峰仍不会被当成拥塞（第 1 条只攒 streak）。
        let rtt_over = fb.rtt_ms > 0 && fb.rtt_ms > congestion_threshold;
        if rtt_over {
            self.rtt_congested_streak = self.rtt_congested_streak.saturating_add(1);
        } else {
            self.rtt_congested_streak = 0;
        }
        let rtt_congested = self.rtt_congested_streak >= self.params.rtt_congestion_ticks;
        let congested = rtt_congested
            || self.backlog_streak >= self.params.backlog_ticks
            || delivery_bad_sustained;
        // **严重拥塞**（见 [`SEVERE_RTT_FLOOR_MS`] / [`SEVERE_SENT_OVER_RECV`]）：排队已经以秒计，
        // 或本窗口交出去的字节已明显多于链路送出的字节。正常阶梯每秒 ×0.8 要 5–8 秒才追上
        // 一个远超容量的目标码率，这段时间链路里堆满视频——用户看到的就是「切窗口后卡一两秒」。
        //
        // RTT 判据用**瞬时样本**而不是 EWMA：平滑值在队列排空后还会余温好几秒，期间继续
        // 「严重降档」会把码率一路砍到地板（实测 24 Mbps → 300 kbps）。一条 ≥800 ms 的
        // 心跳样本本身就是「此刻链路里至少排了 800 ms」的直接证据，不需要再平滑。
        let severe_rtt = fb.rtt_ms > 0
            && fb.rtt_ms >= u32::try_from(SEVERE_RTT_FLOOR_MS).unwrap_or(u32::MAX)
            && u64::from(fb.rtt_ms)
                >= u64::from(self.baseline_rtt_ms.unwrap_or(0)).saturating_mul(3);
        // 短窗反馈 / 首条反馈的 recv 与 sent 窗口不可比，不据此判严重拥塞（RTT 判据不受影响）。
        // 无写队列证据的「出码 ≥ 1.3×收码」还要求连续两个可比窗口：启动期两端统计窗口
        // 错位会出现一次性 2× 差值（4K60 起步实测 sent=9818/recv=4223），不能一刀砍半。
        let comparable_window = !short_feedback && !first_feedback;
        let mut overrun_with_backlog = false;
        let mut overrun_bare = false;
        if comparable_window {
            if let Some(sent) = sent_kbps {
                if sent >= 1_000 && fb.recv_kbps > 0 {
                    overrun_with_backlog = local_backlog >= self.params.local_backlog_frames
                        && f64::from(sent) >= f64::from(fb.recv_kbps) * SEVERE_SENT_OVER_RECV;
                    overrun_bare = sent >= 3_000
                        && fb.recv_kbps >= 1_000
                        && f64::from(sent) >= f64::from(fb.recv_kbps) * 1.3;
                }
            }
            if overrun_with_backlog || overrun_bare {
                self.overrun_streak = self.overrun_streak.saturating_add(1);
            } else {
                self.overrun_streak = 0;
            }
        }
        let queue_overrun = overrun_with_backlog || (overrun_bare && self.overrun_streak >= 2);
        let severe = severe_rtt || queue_overrun;
        // 发送侧**已经在排空旧队列**：本窗口实测交给链路（`sent_kbps`，上一整秒窗口）已低于
        // 控制器实测收到（`recv_kbps`）的 98%。
        //
        // 严重拥塞/RTT 抬升代表的是**过去**一段时间的排队，反馈要 1 秒才到；若收到它时
        // 发送已经低于交付容量，队列正在缩短，再砍一刀只会把码率腰斩（20 Mbps 链路实测：
        // 40M→18M 后每秒继续对半砍，5 秒掉到 1.4 Mbps，画面糊且帧率恢复要十几秒）。
        // 窗口口径不可比（短窗即时反馈）或任一侧无样本时不判。
        // 「排空」必须足够快才压制降档：队列 `queue_ms` 越长，发送侧就得比容量低越多。
        // 只要求 `sent < recv` 是错的——5 Mbps 链路实测 `sent=4.1M / recv=5.0M` 仅比容量
        // 低 18%，1–2 秒的队列要排十几秒；这里要求发送速率 ≤ 容量 × (1 - 0.4×queue/1600ms)，
        // 例如队列 1.7 s 时需 ≤ 60% 容量才算「正在快速排空」。
        let queue_ms_est = u64::from(
            fb.rtt_ms
                .saturating_sub(self.baseline_rtt_ms.unwrap_or(fb.rtt_ms)),
        );
        let need_ratio_percent = 100_u64
            .saturating_sub(queue_ms_est.min(1_600) * 40 / 1_600)
            .max(60);
        let draining = matches!(
            (sent_kbps, fb.recv_kbps),
            (Some(sent), recv) if sent >= 100
                && recv >= 100
                && u64::from(sent) * 100 <= u64::from(recv) * need_ratio_percent
        );
        // 健康 = RTT 贴着基线（无基线时按绝对阈值）**且**两侧队列都没到积压门槛，**且**解码
        // 未饱和、投递率未恶化。
        // `rtt_ms == 0` 是未知哨兵：既不算拥塞，也绝不能算健康（否则会一边「无样本」一边升码率）。
        // 注意用 `healthy_rtt`（瞬时样本）而不是 `rtt_congested` 取反：中间地带（平滑值已过
        // 门槛但还没攒够 tick）不升也不降。
        let healthy_rtt = fb.rtt_ms > 0
            && !self
                .rtt_smooth_ms
                .is_some_and(|rtt| rtt > f64::from(congestion_threshold))
            && self
                .baseline_rtt_ms
                .map_or(fb.rtt_ms < ABSOLUTE_FAST_THRESHOLD_MS, |baseline| {
                    fb.rtt_ms <= baseline.saturating_add(self.params.fast_margin_ms)
                });
        let healthy = healthy_rtt && !backed_up && !saturated && !delivery_bad;
        // 网络压力（只描述链路/发送侧，不含解码饱和）：用于发送侧预算是否允许按「生效码率
        // × 1.25」下限放量。RTT 平滑值一旦越过拥塞阈值即视为有压力（不等连续 tick）。
        let rtt_over_threshold = rtt_over;
        self.network_pressure = rtt_over_threshold
            || congested
            || delivery_bad
            || severe_rtt
            || queue_overrun
            || local_backlog >= self.params.local_backlog_frames;
        // 只要出现过链路侧的压力证据（RTT 抬升 / 投递率差 / 严重拥塞），就说明这条链路
        // 容量有限，之后按实测峰值做保守慢探，不再盲目 ×2。
        if rtt_over_threshold
            || delivery_bad
            || severe_rtt
            || queue_overrun
            || local_backlog >= self.params.local_backlog_frames
        {
            self.capacity_known = true;
        }

        // 决策节流：距上一次码率/帧率决策不足 [`QOS_DECISION_MIN_INTERVAL`] 时只更新
        // streak、不动作（即时反馈用于提前触发**第一次**降档，不允许 150 ms 连砍）。
        if self.next_decision_at.is_some_and(|deadline| now < deadline) {
            self.last_action = QosAction::Hold;
            return self.decision(false);
        }
        // 顺序：解码饱和优先。它说明瓶颈在控制器解码器，降码率只会让画面更糊而不减轻解码负担。
        // 排空期（`draining`）只禁止继续降档，不阻止健康回升：发送略低于交付容量是
        // 正常运行点，RTT 回落后该升就升（否则会在容量附近卡死）。
        let decision = if self.decode_bound_streak >= self.params.decode_bound_ticks {
            self.decide_decrease_decode()
        } else if severe && !draining {
            // 排队时延估计：心跳 RTT 相对基线的抬升 ≈ 当前链路里排着的字节要排空的时间。
            let queue_ms = fb
                .rtt_ms
                .saturating_sub(self.baseline_rtt_ms.unwrap_or(fb.rtt_ms));
            self.decide_decrease_severe(fb.recv_kbps, fb.decode_ms, queue_ms)
        } else if congested && !draining {
            // 平滑 RTT 相对基线的抬升 ≈ 链路里排着的字节需要排空的时间。
            let smoothed_queue_ms = self.rtt_smooth_ms.map_or(0.0, |rtt| {
                (rtt - f64::from(self.baseline_rtt_ms.unwrap_or(0))).max(0.0)
            });
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "排队时延为有界非负值，取整后落在 u32 内"
            )]
            let smoothed_queue_ms = smoothed_queue_ms.min(f64::from(u32::MAX)) as u32;
            self.decide_decrease_network(
                fb.decode_ms,
                fb.recv_kbps,
                smoothed_queue_ms,
                rtt_congested,
            )
        } else if healthy {
            self.decide_increase()
        } else {
            // 中间地带（含排空等 RTT 回落）：既不降也不升。
            self.last_action = QosAction::Hold;
            self.decision(false)
        };
        if decision.action == QosAction::Decrease {
            // 只在**降档**后进入冷却：下一次降档至少间隔 [`QOS_DECISION_MIN_INTERVAL`]，
            // 防即时反馈连砍。升档（只可能来自 1 Hz 节拍的健康反馈，即时反馈必然带积压）
            // 不设冷却——否则下一秒真正出现拥塞时会被「距上次升档不足 1 秒」的节拍抖动
            // 挡成 Hold，白等 1–2 秒（20 Mbps 限速实测即如此，队列一路堆到 1.3 秒）。
            self.next_decision_at = Some(now + QOS_DECISION_MIN_INTERVAL);
        }
        decision
    }

    /// 处理一次**传输层带宽估计**（[`BandwidthEstimate`]，见 [`crate::bw`]），产出新的生效值。
    ///
    /// 这是 QoS 的第二个入口：旧入口 [`Self::on_feedback_at`] 每秒一条 `QosFeedback`，而延迟
    /// 梯度（GCC Trendline 简化版）在队列**刚开始累积**时就能报过载，比心跳 RTT 抬升早几百
    /// 毫秒到几秒。本入口把「排队正在形成」直接翻译成**一次到位**的码率收敛，而不是靠多轮
    /// ×0.8 对半砍（2026-12-16 限速链路：首秒 40 Mbps 出码堆 1 s 队列，收敛 3–5 s）。
    ///
    /// # 语义（返回的 [`QosDecision`] 与 `on_feedback_at` 一致）
    ///
    /// - **共享冷却**：与 `on_feedback_at` 共用同一个 `next_decision_at`
    ///   （[`QOS_DECISION_MIN_INTERVAL`]，1 s）。冷却期内两个入口一律 `Hold`——旧入口刚降过
    ///   档时新入口不能补刀，新入口降过档时旧入口的严重拥塞/解码饱和路径也被同一道闸挡住，
    ///   不存在两套冷却各自为政。
    /// - **过载**（[`TrendState::Overuse`]）：一次降到 `est.kbps × 0.9`
    ///   （[`TRANSPORT_CAPACITY_MARGIN`]），钳在
    ///   `[min_bitrate_kbps, ceiling.target_bitrate_kbps]`；仅当结果确实低于当前 AIMD 码率时
    ///   才动作并进入冷却。`est.kbps == 0`（尚无有效样本）视为无估计，不动作。
    /// - **正常/排空**（`Normal` / `Underuse`）：复用既有的健康回升路径（[`Self::decide_increase`]
    ///   的码率 → 帧率加性/比例爬坡），同样受上面那把冷却闸约束。**不恢复分辨率**：几何变化
    ///   只由 `on_feedback_at` 的既有路径负责，本入口绝不置 `force_keyframe`。
    /// - 只写 AIMD 状态（`bitrate_kbps` / `fps`）、`last_action` 与共享冷却时刻；不重建编码器、
    ///   不动内容上限（只影响 `current()` 的生效值）、`delivered_peak_kbps` / `capacity_known`
    ///   等容量探测状态一概不动。
    pub fn on_transport_estimate(&mut self, est: &BandwidthEstimate, now: Instant) -> QosDecision {
        // 共享冷却：与 `on_feedback_at` 同一个 `next_decision_at`。
        if self.next_decision_at.is_some_and(|deadline| now < deadline) {
            self.last_action = QosAction::Hold;
            return self.decision(false);
        }
        if est.state == TrendState::Overuse {
            return self.decide_transport_decrease(est.kbps, now);
        }
        if est.kbps == 0 {
            // 尚无有效估计（Normal 是默认态）：没有证据就不动。
            self.last_action = QosAction::Hold;
            return self.decision(false);
        }
        // Normal / Underuse：复用既有回升路径；不允许恢复分辨率（不置 force_keyframe）。
        self.decide_increase_impl(false)
    }

    /// 传输层估计报**过载**时的一步降档：`est.kbps × 0.9`，钳到地板与档位上限之间。
    ///
    /// 只动码率、不置关键帧、不动帧率/分辨率（与 [`Self::decide_decrease_severe`] 同一条
    /// 「网络拥塞只动码率」原则）；降档后进入共享冷却（[`QOS_DECISION_MIN_INTERVAL`]）。
    fn decide_transport_decrease(&mut self, est_kbps: u32, now: Instant) -> QosDecision {
        if est_kbps == 0 {
            self.last_action = QosAction::Hold;
            return self.decision(false);
        }
        let raw = f64::from(est_kbps) * TRANSPORT_CAPACITY_MARGIN;
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "估计值为有界正数，折扣后取整仍落在 u32 内"
        )]
        let scaled = raw.round() as u32;
        let target = scaled.max(self.params.min_bitrate_kbps).min(
            self.ceiling
                .target_bitrate_kbps
                .max(self.params.min_bitrate_kbps),
        );
        if target >= self.bitrate_kbps {
            // 估计值已经不低于当前码率（或已在档位上限）：无需再降，也不进入冷却。
            self.last_action = QosAction::Hold;
            return self.decision(false);
        }
        self.bitrate_kbps = target;
        self.last_action = QosAction::Decrease;
        self.next_decision_at = Some(now + QOS_DECISION_MIN_INTERVAL);
        self.decision(false)
    }

    /// 解码瓶颈路径：**先降帧率**（直接减轻单位时间的解码量），再降分辨率，最后才砍码率。
    ///
    /// 与网络拥塞路径相反：这里砍码率对解码耗时几乎没有帮助（解码成本主要由像素数与帧数决定），
    /// 只会让画面先糊掉。码率只作为最后的地板兜底。
    fn decide_decrease_decode(&mut self) -> QosDecision {
        let mut force_keyframe = false;
        if self.fps > self.params.min_fps {
            // 1) 降帧率：每秒少解几帧，解码占用率立刻下降。
            //
            // **乘性下降（×3/4）而不是 -1**：解码饱和是「现在就解不动」，从 60 降到 15
            // 如果每 tick 只减 1，要 45 秒才收敛，期间画面一直在积压/丢帧。乘性下降
            // 5 个 tick 就能从 60 落到 15，与网络路径的降级节奏接近。
            let target = (u32::from(self.fps) * 3 / 4).max(u32::from(self.params.min_fps));
            #[expect(
                clippy::cast_possible_truncation,
                reason = "目标帧率被钳在 [min_fps, 当前 fps] 之间，落在 u8 内"
            )]
            {
                self.fps = target as u8;
            }
            self.last_action = QosAction::Decrease;
        } else if self.scale_level < self.max_scale_level {
            // 2) 帧率已到下限：降编码分辨率（几何变化 → 重建 + 强制 IDR）。
            self.scale_level += 1;
            force_keyframe = true;
            self.last_action = QosAction::Decrease;
        } else {
            // 3) 分辨率也用尽：码率再降 10%（地板）——聊胜于无，但不越过最小码率。
            let target = self.scaled_bitrate(0.9);
            if target < self.bitrate_kbps {
                self.bitrate_kbps = target;
                self.last_action = QosAction::Decrease;
            } else {
                self.last_action = QosAction::Hold;
            }
        }
        self.decision(force_keyframe)
    }

    /// 严重拥塞路径：一步把目标码率压到「当前的一半」与「实测收码率 × 0.9」中较小者。
    ///
    /// 为什么不只按 `recv_kbps`：控制器的统计窗口可能因为事件循环延迟而短于 1 秒，窗口里
    /// 恰好排空了一段积压时 `recv_kbps` 会**高于**链路真实容量。取「当前一半」作为上界，
    /// 保证即使读数偏高也只降一半；连续两个 tick 都严重时最多降到 1/4。
    ///
    /// 只动码率，不动帧率/分辨率：这条路径的病因是「字节太多」，降帧率不减少总字节
    /// （VBR 会把预算摊到更少的帧上），改几何更要重建编码器 + 强制 IDR。**码率已经在地板**
    /// 时退回正常网络阶梯（继续降帧率），否则 200 kbps × 60 fps 的画面比 15 fps 更没法看。
    fn decide_decrease_severe(
        &mut self,
        recv_kbps: u32,
        decode_ms: u32,
        queue_ms: u32,
    ) -> QosDecision {
        let current = self.bitrate_kbps;
        let mut target = self.scaled_bitrate(0.5);
        if recv_kbps >= self.params.min_bitrate_kbps {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "收码率是有界正数，折扣后取整仍落在 u32 内"
            )]
            let measured = (f64::from(recv_kbps) * SEVERE_CAPACITY_MARGIN).round() as u32;
            // **排空加速**：心跳 RTT 相对基线抬升的 `queue_ms` ≈ 链路里已排着的字节排空
            // 所需时间。只把目标定在容量 × 0.9 时，链路里已经堆的 1–2 s 队列只能靠
            // 10% 的余量慢慢排（20 Mbps 限速链路实测要 5–6 秒，画面像慢放）；这里按队列
            // 深度额外压低发送速率，最低压到实测容量的 50%（留半幅余量给画面可用），
            // 让积压 1–2 秒内排空，随后健康反馈会按 ×1.5 快升回到容量附近。
            let drain = (f64::from(queue_ms.min(1_600)) / 1_600.0 * 0.6).clamp(0.0, 0.6);
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "容量为有界正数，折扣后取整仍落在 u32 内"
            )]
            let drain_capacity = (f64::from(measured) * (1.0 - drain)).round() as u32;
            target = target.min(
                drain_capacity
                    .max(self.params.min_bitrate_kbps)
                    .max(measured / 2),
            );
        }
        if target >= current {
            // 码率已经降不下去：交给正常阶梯（帧率 → 分辨率）。
            return self.decide_decrease_network(decode_ms, recv_kbps, queue_ms, true);
        }
        self.bitrate_kbps = target;
        self.last_action = QosAction::Decrease;
        self.decision(false)
    }

    /// 网络拥塞路径：码率 → 帧率 → 分辨率，**每一级都有门槛**。
    ///
    /// 网络拥塞**绝不**因为「码率相对像素显得不够」就改几何：分辨率是用户第一眼的观感，
    /// 而且改几何要重建编码器 + 强制 IDR、恢复极慢（见模块文档「分辨率只由解码瓶颈下调」）。
    /// 只有在码率、帧率都到地板**且**对端解码耗时确实越过实测阈值时，才用分辨率当最后的兜底。
    fn decide_decrease_network(
        &mut self,
        decode_ms: u32,
        recv_kbps: u32,
        queue_ms: u32,
        capacity_limited: bool,
    ) -> QosDecision {
        let mut force_keyframe = false;
        // 1) 码率降 20%，地板 `min_bitrate_kbps`。
        let mut target = self.scaled_bitrate(self.params.decrease_factor);
        // RTT 拥塞（队列在涨）且控制器给了收码率样本：按「实测容量 × 排空折扣」收一步，
        // 而不是只降 20%——20 Mbps 链路上从 24 Mbps 每秒 ×0.8 要 4–5 秒才追到容量，
        // 这段时间链路里的 1–2 秒队列一直排不空（10 Mbps 限速实测 e2e 卡在 0.9–2.5 秒）。
        if capacity_limited && recv_kbps >= self.params.min_bitrate_kbps {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "收码率是有界正数，折扣后取整仍落在 u32 内"
            )]
            let measured = (f64::from(recv_kbps) * SEVERE_CAPACITY_MARGIN).round() as u32;
            let drain = (f64::from(queue_ms.min(1_600)) / 1_600.0 * 0.6).clamp(0.0, 0.6);
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "容量为有界正数，折扣后取整仍落在 u32 内"
            )]
            let drained = (f64::from(measured) * (1.0 - drain)).round() as u32;
            let cap = drained.max(self.params.min_bitrate_kbps).max(measured / 2);
            target = target.min(cap);
        }
        if target < self.bitrate_kbps {
            self.bitrate_kbps = target;
            self.last_action = QosAction::Decrease;
        } else if self.fps > self.params.min_fps {
            // 2) 码率已在地板：降帧率。
            self.fps -= 1;
            self.last_action = QosAction::Decrease;
        } else if decode_ms >= self.params.decode_ms_threshold
            && self.scale_level < self.max_scale_level
        {
            // 3) 帧率也在地板、且**解码**是瓶颈（依据 4K 解码实测 37–58 ms）：降编码分辨率。
            //    这是唯一的「大幅下调」，几何变化 → 重建编码器 + 强制 IDR。
            self.scale_level += 1;
            force_keyframe = true;
            self.last_action = QosAction::Decrease;
        } else {
            self.last_action = QosAction::Hold;
        }
        self.decision(force_keyframe)
    }

    /// 健康路径：码率 → 帧率 → 分辨率，逐级回升。
    ///
    /// 码率**远低于上限**（不足上限四分之一）时乘性快升（[`QosParams::increase_factor_far`]），
    /// 越过四分之一后切回加性 +10%。纯加性从地板（200 kbps）爬回 10 Mbps 要 41 秒，而分辨率
    /// 恢复又排在码率、帧率之后——用户看到的就是「掉下去一分钟才回来」。快升阶段的过冲由
    /// 拥塞判据的连续 tick 确认兜住。
    fn decide_increase(&mut self) -> QosDecision {
        self.decide_increase_impl(true)
    }

    /// [`Self::decide_increase`] 的实现；`allow_scale_recovery` 为假时只回升码率 / 帧率，
    /// 不恢复分辨率（传输层估计入口用：该入口不得置 `force_keyframe` 或改几何）。
    fn decide_increase_impl(&mut self, allow_scale_recovery: bool) -> QosDecision {
        let mut force_keyframe = false;
        if self.bitrate_kbps < self.ceiling.target_bitrate_kbps {
            let peak = self
                .delivered_peak_kbps
                .filter(|peak| *peak > 0)
                .unwrap_or(INITIAL_DELIVERED_PEAK_KBPS);
            let ratio_percent = (u64::from(self.bitrate_kbps) * 100 / u64::from(peak)).min(1000);
            // 队列已经开始形成（平滑 RTT 比基线高 15 ms 以上、但还没到拥塞阈值）：不再按
            // 探测期快升，改用接近容量的 +5% 慢探。20 Mbps 链路上爬到 27 Mbps 后若继续
            // ×1.5→40，编码器平均码率会冲到 28 Mbps，一秒钟就堆 400–600 ms 队列（实测
            // p95 497 ms）；看到排队时延就收油，只探到 28 Mbps。
            //
            // 必须看**平滑** RTT 而不是上一条瞬时样本：4K 整屏切换/滚动时事件循环偶发
            // 30–40 ms 抖动，单条心跳 RTT 抬高 20–35 ms 就会把探测期钉死在 +5%/s（实测
            // 4K60 切换场景目标码率卡在 25–27 Mbps 四秒不涨，链路预算始终低于内容需求）。
            let probe_queueing = self
                .rtt_smooth_ms
                .zip(self.baseline_rtt_ms)
                .is_some_and(|(rtt, base)| rtt > f64::from(base) + 15.0);
            let factor = if probe_queueing {
                NEAR_CAPACITY_INCREASE_FACTOR
            } else if !self.capacity_known {
                // 探测期（还没见过拥塞证据）：低于档位一半按 ×2 快升（12→24→48），越过
                // 一半后收小到 ×1.5（48→60）。4K 原生 60 Mbps 档从 12 Mbps 爬满由 5 tick
                // 压到 3 tick；24 Mbps 这一拍低于旧序列的 27 Mbps，20 Mbps 链路上仍有
                // 一个反馈周期刹车，不会重演 27→40 的过冲。
                if self.bitrate_kbps.saturating_mul(2) >= self.ceiling.target_bitrate_kbps {
                    1.5
                } else {
                    2.0
                }
            } else if self.bitrate_kbps.saturating_mul(4) < self.ceiling.target_bitrate_kbps
                || ratio_percent < 50
            {
                self.params.increase_factor_far
            } else if ratio_percent < 80 {
                1.2
            } else if ratio_percent < u64::from(NEAR_CAPACITY_RATIO_PERCENT) {
                self.params.increase_factor
            } else {
                NEAR_CAPACITY_INCREASE_FACTOR
            };
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "码率为有界正数，乘后取整仍落在 u32 内"
            )]
            let next = (f64::from(self.bitrate_kbps) * f64::from(factor)).round() as u32;
            self.bitrate_kbps = next
                .max(self.params.min_bitrate_kbps)
                .min(self.ceiling.target_bitrate_kbps);
            self.last_action = QosAction::Increase;
        } else if self.fps < self.ceiling.max_fps {
            // 与解码瓶颈的 ×3/4 下降**对称**：每秒 ×5/4（至少 +1，封顶档位上限）。
            // 旧的 +1/tick 从 37 爬回 50 要 13 秒，而掉下去只要 1 秒——锯齿均值被拉低一大截。
            let target = (u32::from(self.fps) * 5 / 4)
                .max(u32::from(self.fps) + 1)
                .min(u32::from(self.ceiling.max_fps));
            #[expect(
                clippy::cast_possible_truncation,
                reason = "目标帧率被钳在 [min_fps, ceiling.max_fps] 之间，落在 u8 内"
            )]
            {
                self.fps = target as u8;
            }
            self.last_action = QosAction::Increase;
        } else if allow_scale_recovery && self.scale_level > 0 {
            self.scale_level -= 1;
            force_keyframe = true;
            self.last_action = QosAction::Increase;
        } else {
            self.last_action = QosAction::Hold;
        }
        self.decision(force_keyframe)
    }

    /// 按因子缩放当前码率并钳到 `[min_bitrate_kbps, ceiling.target_bitrate_kbps]`。
    ///
    /// 用 `round` 而非 `ceil`/`floor`：乘性因子里 `0.8`/`1.1` 都是二进制不可精确表示的小数，
    /// `ceil` 会把 `2560 × 1.1 = 2816.0000000000005` 抬成 2817（虚增 10.04%），四舍五入把这类
    /// 浮点毛刺抹平。
    fn scaled_bitrate(&self, factor: f32) -> u32 {
        let raw = f64::from(self.bitrate_kbps) * f64::from(factor);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "码率为有界正数，取整后落在 u32 内"
        )]
        let scaled = raw.round() as u32;
        scaled
            .max(self.params.min_bitrate_kbps)
            .min(self.ceiling.target_bitrate_kbps)
    }

    /// 当前生效的缩放比例（由 `scale_level` 推出，钳在 `[min_scale, ceiling.scale]`）。
    fn effective_scale(&self) -> f32 {
        let scale = self.ceiling.scale
            * self
                .params
                .scale_step
                .powi(i32::try_from(self.scale_level).unwrap_or(i32::MAX));
        scale.clamp(
            self.params.min_scale.min(self.ceiling.scale),
            self.ceiling.scale,
        )
    }

    /// AIMD 码率再按内容上限钳制；上限本身不越过档位上限，也不低于地板。
    ///
    /// 只影响返回值：`self.bitrate_kbps` 是 AIMD 的长期状态，面积变大时直接恢复。
    fn effective_bitrate_kbps(&self) -> u32 {
        let ceiling_kbps = self
            .ceiling
            .target_bitrate_kbps
            .max(self.params.min_bitrate_kbps);
        let cap = self
            .content_cap_kbps
            .unwrap_or(ceiling_kbps)
            .clamp(self.params.min_bitrate_kbps, ceiling_kbps);
        self.burst_capped(self.bitrate_kbps.min(cap))
    }

    /// AIMD 帧率再按内容上限钳制，并夹到 `[min_fps, ceiling.max_fps]`。
    fn effective_fps(&self) -> u8 {
        let min_fps = self.params.min_fps.max(1);
        let ceiling_fps = self.ceiling.max_fps.max(min_fps);
        let cap = self
            .content_cap_fps
            .unwrap_or(ceiling_fps)
            .clamp(min_fps, ceiling_fps);
        self.fps.min(cap).clamp(min_fps, ceiling_fps)
    }

    /// 测试专用：把「上一张整屏级变化帧」的时刻往回拨，模拟一段安静期。
    #[cfg(test)]
    fn set_last_active_ago(&mut self, ago: Duration) {
        self.last_active_at = Some(Instant::now().checked_sub(ago).unwrap_or_else(Instant::now));
    }

    /// 测试专用：让突发封顶立刻过期（模拟 [`ACTIVE_BURST_WINDOW`] 结束）。
    #[cfg(test)]
    fn expire_burst_cap(&mut self) {
        self.burst_cap = None;
    }

    /// 组装决策结果。
    fn decision(&self, force_keyframe: bool) -> QosDecision {
        QosDecision {
            rates: self.current(),
            force_keyframe,
            action: self.last_action,
        }
    }
}

/// 求 `ceiling_scale * step^L >= min_scale` 的最大整数 `L`（上限 16，防御性封顶）。
fn max_level_for(ceiling_scale: f32, step: f32, min_scale: f32) -> u32 {
    if step >= 1.0 || ceiling_scale <= min_scale {
        return 0;
    }
    let mut level = 0u32;
    while level < 16 {
        let next = ceiling_scale * step.powi(i32::try_from(level + 1).unwrap_or(0));
        if next < min_scale {
            break;
        }
        level += 1;
    }
    level
}

#[cfg(test)]
mod tests;

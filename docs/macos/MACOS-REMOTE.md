# macOS 远程控制对齐（设计 / 交付说明）

> 目标：把 Windows 被控端已有的远程桌面能力对齐到 macOS 14+：硬件 H.264/H.265 编解码、
> 流式采集与脏矩形补丁、远端光标形状、系统音频转发，以及无人值守（登录界面）能力。
>
> 线上协议**不改**：`SESSION_PROTO_VERSION` 保持 12，`ControlMessage` 不变。macOS 只是
> 新增平台实现，引擎（`crates/remote`）已有的协商、QoS、补丁、音频状态机全部复用。

## 1. 与 Windows 的对应关系

| 能力 | Windows | macOS 新增 |
|---|---|---|
| 硬件 H.264/H.265 编码 | NVENC / Intel·AMD MFT（`crates/win-video`） | `crates/mac-video`（VideoToolbox `VTCompressionSession`） |
| 硬件解码 | `MSH264DecoderMFT` / `MSH265DecoderMFT` | `crates/mac-video`（`VTDecompressionSession`） |
| 采集 | WGC（优先）/ DXGI（回退） | `crates/mac-capture`（ScreenCaptureKit，macOS 14 最低） |
| 静止不编码 / 脏矩形 | `capture/change.rs` + `capture/patches.rs` | `mac-video::change` + `mac-capture` 的补丁采集 |
| 远端光标形状 | `GetCursorInfo` + `IDC_*` 比对 | `NSCursor` 系统光标比对 |
| 系统声音 | WASAPI loopback + Opus（`crates/win-audio`） | `crates/mac-audio`（SCK 系统音频 + AudioQueue + Opus） |
| 无人值守 | SYSTEM 服务 + 安全桌面 | 见 `MACOS-UNATTENDED.md`（平台能力边界单独论证） |

引擎侧适配点：

- `crates/client-gui/src/remote/mac_video.rs`：把 `mac-video` 的编/解码器包装成
  `VideoEncoderFactory` / `VideoDecoderFactory`，接入
  `hardware_factories_with_decoders()`。
- `crates/client-gui/src/remote/mac_capture.rs`：把 `mac-capture` 包装成 `ScreenSource`
  （`capture` / `capture_patches` / `cursor_shape` / `capture_info`），接入
  `gui_platform_handles()`。
- `crates/client-gui/src/remote/mac_audio.rs`：把 `mac-audio` 包装成 `AudioSource` /
  `AudioSink`，接入 `audio_endpoints()`。

## 2. 分期与验收

**当前状态（2026-12-19）**：阶段 A/B/C、**GPU 零拷贝**、**P1 登录窗口只读 agent** 与
**采集/编解码热路径减负（W3-3）** 已完成；`mac-video` 48 + `mac-capture` 7 个纯逻辑测试通过
（Windows host 实跑；`mac-audio` 本轮未改动，其单测见 CI）；`mac-capture` / `mac-video`
（含测试目标）的 aarch64-apple-darwin 交叉 clippy `--all-targets -D warnings` 通过；
三个 macOS crate 与 `client-gui`（含真实 `opus` 模块）的 aarch64-apple-darwin 交叉 clippy
均通过（见 3.1 的本机 ABI 桩做法）。**本轮新增的 macOS-only 改动只做过交叉编译与逻辑
审查，运行期行为与耗时待真机按 §2.6 复测**。真正链接 Apple 框架/VT/SCK/libopus 的构建与
运行期行为仍只能在 Mac 或 CI 上验证。登录窗口**输入**仍未实现（平台不可行，见阶段 D）。

### 阶段 A：VideoToolbox 硬件编解码（已完成）

产物：`crates/mac-video`

- H.264 / H.265 编码与解码，4:2:0 NV12，BT.709 limited（与 Windows / wgpu 着色器一致）。
- 在线改码率/帧率：`VTSessionSetProperty`，**不重建、不插 IDR**（QoS 闭环每秒调用）。
- 关键帧：`kVTEncodeFrameOptionKey_ForceKeyFrame`；`MaxKeyFrameInterval` 设大，避免周期性 IDR。
- 输出 AVCC → Annex B；关键帧前置 SPS/PPS(/VPS)。
- 质量地板：`MaxAllowedFrameQP = 20`（对齐 Windows `MAX_QP`）。
- **异步流水线（原生 4K 的关键）**：VT 的单帧「提交 → 等完成」延迟（真机 4K **~35 ms**，
  与码率/QP/H.264·H.265 无关）只有 ~28 fps。`submit_only` + `next_packet` 提交本帧、取回
  最老一帧后：4K **H.265 ~47 fps（深度 1）**、4K **H.264 ~33 fps（深度 2）**、1080p ~188 fps。
  深度由 `pipeline_depth()` 自适应；IDR 仍走精确同步路径（先丢掉在途 P 帧），起流水时
  返回空包；**在途帧每帧新建输入/转换缓冲，绝不复用**。
- 纯逻辑模块（Annex B / 颜色 / 变化检测）在 Windows 上可直接单测。

验收：
- `cargo test -p rust-tunnel-mac-video --lib`（任意平台）
- `cargo check -p rust-tunnel-mac-video --target aarch64-apple-darwin`（类型检查）
- 真 Mac：`mac-video-probe` 编解码往返、1080p/4K 耗时、硬件标志、HEVC。

### 阶段 B：ScreenCaptureKit 采集 + 补丁 + 光标（已完成，真机待验）

产物：`crates/mac-capture`、`client-gui` 的 `ScreenSource` 适配

- `SCStream` 持续采集：CVPixelBuffer/IOSurface（BGRA），多显示器。
- 变化检测 320×180 网格，`changed` / `changed_permille`；静止时跳过编码。
- **GPU 零拷贝**：`SCStreamConfiguration.width/height` **建流时就按 `max_encode_width`
  输出**（GPU 内缩放：默认 1920、原生分辨率 3840），`capture_gpu` 给出的 `CVPixelBuffer`
  通常已等于编码尺寸，`VtEncoder::encode_pixel_buffer` **零拷贝直通**；编码宽度上限变化
  （如 codec 回退到 VP9）会重建采集流。不要退回「采集 4K、每帧再做一次
  `VTPixelTransferSession` 缩到 1080p」：真机（M4 + 4K TV）实测多付 ~3 ms/帧。
- 变化检测走 SCK 的 `SCStreamFrameInfoDirtyRects` 附件（有则用），否则用复用的
  `VTPixelTransferSession` 缩到 **320×180**，只锁约 225 KB；补丁路径按矩形
  `scale_bgra_region_strided` 只读脏区间，不再拷整帧。
- GPU 失败/不可用时回退 CPU `capture()`；`CaptureInfo.gpu_capture` 按最近一帧如实上报。
- 脏矩形：网格 → 连通域 → 合并 → 目标坐标 NV12 补丁；进入 H.264/H.265 补丁模式。
- `NSCursor.currentSystemCursor` 形状映射（协议 v9 的 `CursorShape`）。
- `capture_info` 只读**快照**（`MacCaptureScreen::telemetry`），不再抢采集锁——会话循环
  每秒内联读一次，而采集任务在锁内最多阻塞一个 `FRAME_WAIT`（20 ms）。
- **`displays()` 用 CoreGraphics 同步枚举**（`CGGetActiveDisplayList` + `CGDisplayBounds`）：
  引擎每 5 秒在 `select!` 里内联调用；SCK 的 `SCShareableContent` 枚举实测 **70–80 ms**，
  会把输入注入/采集节拍每 5 秒冻住一次（Windows 的 `EnumDisplayMonitors` 是亚毫秒）。
  首次调用 ~35 ms（建立显示列表，一次性），之后 **~0.13 ms**；**不查 TCC**（预检本身
  每次也要几十毫秒），缺权限由采集路径报错。
- **原生分辨率按采集像素算码率与补丁尺寸**：`DisplayInfo` 是输入映射用的**逻辑点**
  （4K 屏 1920×1080），采集像素是 3840×2160。适配层实现
  `ScreenSource::encode_pixels()` 返回 `display_physical_size`（2 秒缓存）；引擎据此给
  原生 4K 档位码率 ×4、补丁目标帧缓冲用同一尺寸，否则补丁每拍「尺寸不符，回到全帧」。

验收：真 Mac 上 1080p/4K 帧率、静止带宽、补丁模式进出门槛、双显示器坐标。

#### 阶段 B 热路径减负（W3-3，交叉编译通过、待真机验证）

目标：把每帧都会发生的**堆分配、整块清零、重复拷贝**从采集/编解码稳态路径上拿掉；不改
协议、不改像素/颜色口径、不改补丁矩形语义（仍由 320×180 网格推导，与 Windows/CPU 路径
逐像素一致）。

| 位置 | 改动 | 省掉什么 |
|---|---|---|
| `mac-video::change` | `ChangeDetector` 两块亮度网格缓冲交替复用；新增 `observe_report`（只要报告、不克隆网格）与 `observe_in_place`（原地刷新网格、零分配）；`downsample_luma_into` 复用输出缓冲 + 切片 `chunks_exact(4)` 累加 | 原来每帧 `downsample_luma` 分配 57.6 KB + 克隆网格 57.6 KB + 覆盖旧 `Vec` |
| `mac-capture::sck` | 零脏矩形快路径返回无网格结果（不再 `DirtyGrid::empty()`）；变化检测在**锁定的 320×180 目标缓冲上直接比较**（`bytesPerRow` 紧包时零拷贝，带填充才抽进复用暂存）；`Shared::store` 把旧 `CVPixelBuffer` 的释放挪出槽锁；补丁提取的临时 BGRA 跨矩形复用；`copy_bgra` 用 `pack_rows_into` 不再先清零整帧 | 静止快路径每帧 57.6 KB 分配 + 清零；变化帧 225 KB 目标拷贝；每补丁矩形的 BGRA 分配；CPU 整帧路径 8/33 MB 零初始化 |
| `mac-capture::geometry` | 新增 `scale_bgra_region_strided_into`：预计算列覆盖区间、行内 `chunks_exact(4)` 累加、输出缓冲复用 | 旧实现每个目标像素重算 `sx0/sx1` 并做 4 次逐通道边界检查 |
| `mac-video::color` | `bgra_to_nv12` 一趟同时算 Y 与 UV（每个 2×2 块只读一次源像素）；`scale_bgra_box` 预计算列区间 + 切片累加；新增 `pack_rows_into` / `pack_rows`（带行填充平面抽紧：紧包时整块拷贝、不预先清零） | NV12 转换两遍读源；CPU 缩放每像素重算列区间；行填充拷贝的逐行边界检查与零初始化 |
| `mac-video::vt_decoder` | 解码输出 Y/UV 平面改用 `color::pack_rows` 拷出 | 4K 每帧 `vec![0; n]` 的 12.4 MB 零初始化 + 逐行 `copy_nonoverlapping`；现在紧包 `pitch == width` 时一次整块拷贝 |
| `mac-video::vt_encoder` / `annexb` | 编码回调把 Annex B **追加**进「4 字节长度前缀占位 + 码流」帧缓冲（`avcc_to_annex_b_into`）；关键帧参数集仍前置，字节布局与旧实现逐位一致 | 每帧一次临时 Annex B `Vec` 分配 + 整段复制 |
| `mac-video` 测试门禁 | `lib.rs` 加 `cfg_attr(test, allow(...))`（与 `mac-capture` 同口径），`--all-targets -D warnings` 也覆盖测试代码 | 测试样板触发 pedantic deny |

**评估后不做（需真机佐证或收益不划算）**：

- SCK 直接输出 NV12（`SCWindow`/`SCStreamConfiguration.pixelFormat` 改成 `420v`）：当前 BGRA
  帧由 VideoToolbox 内部转 4:2:0 且已是零拷贝直通；`SCStreamConfiguration` 支持的像素格式
  与 limited/full 颜色口径必须在真机确认，改错会出现黑位发灰且只在真机可见。本轮不动格式。
- 用 `SCStreamFrameInfoDirtyRects` 的矩形直接生成补丁：矩形单位/对齐（偶数）、面积预算、
  与控制端持久帧缓冲的坐标映射尚无真机数据；当前只把「零脏矩形」作为平台权威信号（快路径），
  非零时仍走 320×180 网格，保持两条路径一致。
- 虚拟显示器（macOS `CGVirtualDisplay`）与真机首次 SCK 授权交互不在本轮范围（见 §2.6 末尾）。

本机真机读数（M4 + Mi TV 4K，`capture-probe`，release）：`list` 第 2 次起 **0.13 ms**
（改前每拍 70–80 ms）；`gpu 4 1920` 采集 **~3.4–4.1 ms/帧**、VT 编码 **~13 ms/帧**
（H.264/H.265 接近），每帧 ~16–17 ms；4K 原生用流水线（`stream`）：H.265 深度 1
**~47 fps**、H.264 深度 2 **~33 fps**（同步路径只有 ~28 fps）；4K 采集 ~4.6 ms/帧。
4K 原生会话的档位码率按采集像素 ×4（Balanced 24 Mbps / Hd 40 Mbps）：被控端
`remote_allow_native_resolution`（允许对端请求原生 4K，缺省允许）配合控制端显式
选择「原生」画质档后可按 3840 宽编码，4K 面板上开启后现在也能跑满 30 fps。

### 阶段 C：系统音频（已完成，真机待验）

产物：`crates/mac-audio`

- SCK 系统音频（`capturesAudio`，排除本进程）→ 48 kHz 立体声 → Opus 96 kbps / 20 ms。
- AudioQueue 播放：抖动缓冲 60–120 ms、欠载自适应、Opus PLC。
- 能力/原因经既有 `AudioStatus` 上报；隐私开关沿用既有语义。
- **构建依赖**：`audiopus_sys` 默认用 CMake 构建 vendored libopus（macOS runner 自带
  CMake，本地 Mac 需 `brew install cmake`）。若机器上有 Homebrew 的静态 libopus，
  `pkg-config` 会优先命中；发布构建可设 `OPUS_NO_PKG=1` 强制用 vendored 源码以保证可复现。

验收：真 Mac 上音画同步、设备切换、权限拒绝路径、长时间抖动统计。

### 阶段 D：无人值守（登录界面）

完整论证见 [`MACOS-UNATTENDED.md`](MACOS-UNATTENDED.md)。**结论（2026-11-21）：**

- **锁屏（用户已登录）**：采集 + 注入都可用，是最可靠的无人值守形态（P0）。
  - **显示器唤醒**：锁屏后显示器空闲熄灭时 SCK 不产帧（首帧等待超时）。会话首次采集
    （`MacCaptureScreen::with_capture`）会调用 `crates/mac-capture/src/power.rs` 的
    `DisplayAwakeGuard`：`IOPMAssertionDeclareUserActivity(kIOPMUserActiveRemote)` 点亮
    显示器并持有 `PreventUserIdleDisplaySleep` 断言保持常亮，`release_capture`（会话结束）
    释放断言、恢复系统原有空闲休眠。
- **登录窗口画面**：**可以**，但必须由 `/Library/LaunchAgents` 的 LoginWindow agent
  （`LimitLoadToSessionType=[Aqua, LoginWindow]`，以 root 运行）采集，且需要
  **macOS 14.4+** 的 ScreenCaptureKit；root LaunchDaemon 够不着 WindowServer。
- **登录窗口输入**：**不可行/不可承诺**。没有公开 API，实测 `CGEventPost` 被 WindowServer
  丢弃；只能作为实验路径，或绕道 macOS 自带屏幕共享的 RFB（P2）。
- **FileVault 开机解锁**：平台外，第三方代码不运行。
- **长期无人值守的闸门**：Sequoia 起屏幕录制需要周期性重新确认，登录窗口没人能点；
  唯一正规解法是 Apple 审批的 `com.apple.developer.persistent-content-capture`
  （「远程桌面」权限）。没有它就只能做到「锁屏可控 + 登录窗口只读（需人工点一次授权）」。
- 推荐路线：P0 锁屏 → P1 登录窗口只读 + 登录交接 → P2 RFB 输入桥 → P3 entitlement/公证 pkg。
- **P1 已实现**：`--install-login-agent` / `--login-agent`，即 LoginWindow LaunchAgent + 只读
  协议策略 + root-only helper/config；安装、验证、安全与限制见
  [`MACOS-LOGIN-AGENT.md`](MACOS-LOGIN-AGENT.md)。**登录窗口输入仍未实现**（平台不可行）。

## 2.5 真机验收清单（本机 Windows 无法验证的部分）

| 模块 | 检查项 |
|---|---|
| `mac-video` | `is_hardware()` 是否如实；H.265 在 Intel/Apple Silicon 上的可用性；1080p/4K 每帧耗时；首帧是否能落在 2s 超时内；在线改码率/帧率**不插 IDR**；解码输出是否宏块对齐（1080→1088 需按 clean aperture 裁剪）；BT.709 limited 的黑/白端点；patch NV12 与 VT 全帧的颜色一致性 |
| `mac-capture` | 屏幕录制权限首次弹框与拒绝路径；SCK 实际帧率（60fps 配置 vs 引擎 30/60 采集）；静止画面 `changed=false`；补丁模式进/出门槛；多显示器切换与坐标；空闲自动停流（录屏指示熄灭）；`NSCursor` 形状映射 |
| GPU 零拷贝 | 1080p+1920 上限时确实走直通（源 32BGRA、尺寸相等，无整帧 CPU 拷贝）；4K 时 `VTPixelTransferSession` 缩放后的颜色/文字边缘与耗时；`SCStreamFrameInfoDirtyRects` 是否真的存在且静止为空；补丁按脏矩形读回的耗时与边缘接缝；GPU/CPU 回退时 `CaptureInfo.gpu_capture` 如实翻转；HEVC 会话同一路径 |
| 登录窗口 agent | `--install-login-agent` 后文件属主/权限；注销到 LoginWindow 后 `launchctl print loginwindow/com.rust-tunnel.loginagent`；控制器只能选「仅观看」、完全控制/文件传输被拒；登录后 agent 退出、GUI 接管同一客户端名；屏幕录制授权状态 |
| `mac-audio` | SCK 系统音频的 ASBD（应为 48 kHz/32-bit float；44.1k 会被拒绝并写 `last_error`）；AudioQueue 设备延迟；拔耳机/切设备重建；欠载/PLC 计数与听感；与画面的音画同步 |
| 整体 | 两端 0.28.0 互控；macOS 作为控制端解码 Windows H.264/H.265；macOS 作为被控端被 Windows 控制；`RUST_TUNNEL_DISABLE_H265/HWCODEC` 排障开关 |

## 2.6 性能验收项（待真机验证）

> 阈值口径与 Windows 侧既有真机记录对齐（`docs/windows/WINDOWS-REMOTE-PERF.md` 的 4K60
> 回环实测、`docs/remote/REMOTE-LATENCY-REVIEW.md` §4 的 LAN 验收、`docs/remote/PERF-OPTIMIZATION-PLAN.md`
> 的 SLO：静止码率 < 50 kbps）。**本轮（2026-12-19）只能在本机做交叉编译与纯逻辑单测，
> 下表全部需要在真 Mac 上复测并回填实测值**；"本轮改动"列注明该期望是否受本轮优化影响。

| # | 项目 | 场景 / 测量方式 | 期望阈值 | 本轮改动状态 |
|---|---|---|---|---|
| P1 | LAN 1080p30 端到端延迟 | 真机双机局域网直连（或 `loopback_bench --no-window` 同口径），默认档 H.264 30 fps，`HostStats` 的 `e2e_ms` 每秒分位 | p50 **< 50 ms**、p95 **< 100 ms**；无 ≥ 500 ms 冻结；0 丢包 | 引擎侧未改；采集/编码耗时下降应使 p50/p95 不劣于上一轮 |
| P2 | 1080p 采集 + 编码每帧耗时 | `capture-probe gpu 10 1920`（30 fps 节拍、每帧强制编码） | 采集均值 **≤ 5 ms/帧**（上一轮真机 3.4–4.1）；编码均值 **≤ 15 ms/帧**（上一轮 ~13）；`hardware=true` | 本轮改 `sck::observe_gpu_*` / `ChangeDetector`：省 225 KB 拷贝 + 稳态 2 次 57.6 KB 分配/帧；交叉编译通过、待真机验证 |
| P3 | 4K 原生采集 + 流水线吞吐上限 | `capture-probe stream 180 3840`（`RT_VT_CODEC=h265` 与 `h264` 各一次）；`xfer 10 3840`；`enc 10 3840` | 4K H.265 流水线 **≥ 47 fps**（深度 1）；4K H.264（深度 2）**≥ 33 fps**；`xfer` 均值 **≤ 3 ms/帧**；首帧 **≤ 2 s**；`gpu 10 3840` 采集 ≤ 6 ms/帧（上一轮 ~4.6） | `stream`/`enc` 走同一零拷贝直通路径；本轮只省了变化检测/补丁侧开销，待真机确认不回退 |
| P4 | 4K60 稳态会话（被控端 + 控制端） | Apple Silicon 被控端 4K60 H.265 动画/高熵视频（同 Windows 文档场景），会话统计 `HostStats`/`ControllerStats` 的 `enc`、`dec` p50/p95 与平均 fps | 稳态平均 **≥ 50 fps**（唯一帧全部送出）；编码 p50 **≤ 7 ms** / p95 **≤ 9 ms**；解码 p50 **≤ 12 ms** / p95 **≤ 14 ms**（Windows NVENC+DXVA 实测 10–14 ms 对照）；0 丢包、0 ≥ 500 ms 冻结 | `vt_decoder::copy_nv12` 去 12.4 MB/帧零初始化（紧包整块拷贝）；交叉编译通过、待真机验证 |
| P5 | 静止不编码 / 静止码率 | 静止桌面 60 s：`capture-probe bench 10`（「有变化 %」与补丁「保活」计数）+ 会话 `HostStats` 出站 `out_kbps`/`out_bytes`（引擎 250 ms 保活另计） | `changed=false` 拍 **≥ 95%**；稳态出站 **< 50 kbps**；`changed_permille` 恒 0；`CaptureInfo.no_new_frame` 不异常增长 | 零脏矩形快路径去掉 57.6 KB 分配/帧（`ChangeOutcome::platform_unchanged` / `observe_report`）；交叉编译通过、待真机验证 |
| P6 | 变化面积 `changed_permille` 口径 | `capture-probe bench` 与会话统计：静止、终端光标闪烁/打字、滚动网页、拖窗、全屏视频 | 静止 **0‰**；光标/单字 **1–20‰**；拖窗/滚动 **> 200‰**（越过补丁退出线）；与 Windows 同量级（引擎分档 5% / 20%） | 判据与网格未变（`PIXEL_DELTA=3`、320×180、亮度差 \|Δ\|=3 不触发 / 4 触发已有单测钉住）；待真机对照 |
| P7 | 补丁模式进出门槛与带宽 | 低活跃（编辑器打字 10 s）vs 高活跃（拖窗/滚动/视频 10 s）：会话 `PatchMode`/`patches` 速率、`changed_permille`、`capture-probe bench` 的补丁平均 KB | 低活跃进入补丁：面积 **≤ 全帧 20%**、矩形 **≤ 16 块**、单拍 NV12 字节 **≤ 全帧 20%**；高活跃自动退回全帧并强制关键帧；补丁平均采集耗时 **≤ 全帧路径** | `capture_patches` 原地刷新网格、临时 BGRA 复用、区域缩放预计算列区间（`geometry.rs` 已有逐字节等价单测）；交叉编译通过、待真机验证 |
| P8 | 补丁边缘 / 颜色一致性 / GPU 判定 | 真机会话截图与 `capture-probe bench` 对照；观察 `CaptureInfo.gpu_capture`；检查 `SCStreamFrameInfoDirtyRects` 在静止帧是否为**空数组** | 补丁区域无接缝/偏色（BT.709 limited：黑 16、白 235）；`capture_gpu` 成功时 `gpu_capture=true`、CPU 回退时 false；附件存在且静止为空数组时走快路径，否则自动退化为 320×180 比较（不崩、不误报静止） | 快路径与退化路径均已实现（逻辑审查）；`DirtyRects` 附件行为、紧包/带填充两条比较分支（`bytesPerRow` 实测）**待真机确认** |
| P9 | 系统音频延迟与音画同步 | 被控端播放节奏音/对白，`mac-audio-probe` + 会话 `audio_hold_ms`/`av_skew_ms` | LAN 音频端到端 p50 **< 80 ms**；稳态与切设备后 \|音画偏差\| **< 40 ms**；欠载/PLC 计数可解释 | 阶段 C 本轮未改；待真机 |
| P10 | 空闲自动停流 | 会话断开后等 > 5 s：观察「正在录屏」指示；再用 `capture-probe list` 确认；重连后测首帧 | 5 s 内 `stopCapture` 完成、指示熄灭、采集线程退出（无僵尸线程）；重连首帧 **≤ 2 s** | 阶段 B 既有行为，本轮未改（`Shared::store` 释放挪出锁不改变停流语义）；待真机 |
| P11 | 24 h 长稳（macOS 被控端） | 24 h 动/静/切分辨率/采集流重建循环；会话 `HostStats` 每分钟采 `rss_mb`/`threads`/`capture_us` p95/`no_new_frame` | RSS 无单调增长（斜率 ≈ 0）；线程数稳定；`capture_us` p95 无逐时抬升；无 ≥ 500 ms 冻结 | 本轮移除稳态每帧分配（网格/暂存/22.5 万字节拷贝），预期正向；**待真机** |

**本轮验证边界（如实）**：
- 纯逻辑改动（`mac-video::color` / `change` / `annexb`、`mac-capture::geometry`）在 Windows
  host 实跑单测通过：`cargo test -p rust-tunnel-mac-video -p rust-tunnel-mac-capture --lib
  --target x86_64-pc-windows-gnu`（48 + 7 通过），并由 `cargo clippy ... --all-targets
  --target aarch64-apple-darwin -- -D warnings` 门禁覆盖测试代码。
- macOS-only 改动（`mac-capture::sck` 的锁定直读/暂存复用/释放移出锁、`mac-video::vt_decoder`
  的平面拷贝、`vt_encoder` 的帧缓冲拼接）**仅交叉编译与逻辑审查通过**，上表 P1–P8、P11
  中涉及它们的耗时、像素与附件行为必须真机复测；`mac-video-probe` 的首帧亮度平均绝对误差
  应与上一轮记录同量级（验证解码平面拷贝路径未变）。
- **不在本轮范围**：虚拟显示器（macOS `CGVirtualDisplay` 需系统扩展/签名与真机权限，
  Windows `IddCx` 同样需签名驱动）、真机「屏幕录制」首次授权交互（必须由用户在系统设置
  人工点一次，见 §4 与 §2.5 清单）。

## 3. 构建与验证

- **本机（Windows）交叉类型检查**：仓库外准备一个 zig 垫片（`CC_aarch64_apple_darwin` /
  `AR_aarch64_apple_darwin` 指向 `zig cc -target aarch64-macos` 的包装脚本），然后：
  ```bash
  CC_aarch64_apple_darwin=... AR_aarch64_apple_darwin=... \
    cargo check -p rust-tunnel-mac-video -p rust-tunnel-mac-capture \
                -p rust-tunnel-mac-audio --no-default-features \
                --target aarch64-apple-darwin
  ```
  `cargo check` 不链接；**不要**对 Apple target 跑 build/test。
  **边界**：直接用这条命令检查 `client-gui` 会停在 `mac-notification-sys` 的
  `#import <Cocoa/Cocoa.h>`；`mac-audio` 默认 feature 会停在 `audiopus_sys` 的 CMake
  交叉构建。两者都有绕法（见 3.1），绕过后 `client-gui` 也能完整类型检查。
- **CI**：`.github/workflows/ci.yml` 的 `macos-check` 在 `macos-latest` 上编译全部 macOS
  crate（含 `client-gui` 与带 Opus 的完整 `mac-audio`），并运行三个 crate 的纯逻辑单测。
- **部署目标**：CI 与 `release-client-gui-macos.yml` 的 `build-gui-macos` job 都设了
  `MACOSX_DEPLOYMENT_TARGET=14.0`。本地 Mac 构建也应显式设置，否则默认 11.0 与
  ScreenCaptureKit（12.3+）链接会冲突。

### 3.1 本机完整类型检查（Windows，无需 Apple SDK）

`client-gui` 的 macOS 目标有两个 C 依赖会挡住 `cargo check`：`mac-notification-sys`
（要 `Cocoa/Cocoa.h`）与 `audiopus_sys`（CMake 交叉构建）。用两个**仓库外**的本地 patch
可以绕过它们、只验证 Rust 类型与 lint（不链接、不改变提交）：

1. 复制 `mac-notification-sys` 到仓库外，把 `build.rs` 换成空的 `fn main() {}`；
2. 写一个同 ABI 声明的 `audiopus_sys` 桩（`OpusEncoder`/`OpusDecoder` 不透明类型、
   6 个 `opus_*` 函数、4 个常量、`static` feature；不需要 build.rs）；
3. 运行（注意**不要**设 `DOCS_RS=1`——它会让 vendored `shiguredo_libvpx` 输出空绑定）：

```bash
CC_aarch64_apple_darwin=<zig> AR_aarch64_apple_darwin=<zigar> \
cargo clippy -p rust-tunnel-client-gui --target aarch64-apple-darwin \
  --config 'patch.crates-io.mac-notification-sys.path="<仓库外副本>"' \
  --config 'patch.crates-io.audiopus_sys.path="<仓库外桩>"' -- -D warnings
```

这会真正编译 `mac_video.rs` / `mac_capture.rs` / `mac_audio.rs` 与 `mac-audio` 的 `opus.rs`。
**跑完务必 `git checkout -- Cargo.lock` 再 `cargo metadata`**：CLI patch 会把 lock 里的
这两个包改写成无 `source` 的 path 条目。

**仍然没有覆盖**：Apple 框架/VideoToolbox/ScreenCaptureKit/AudioQueue 的链接与运行期行为、
真实 libopus 的 CMake 构建、`mac-notification-sys` 的 Objective-C 编译。这些由 macOS CI
与真机探针负责。
- **真机验收**：每个 crate 的 `src/bin/*-probe`（`mac-video-probe` / `capture-probe` /
  `mac-audio-probe`）。

## 4. 权限（macOS TCC）

| 能力 | 系统授权 |
|---|---|
| 屏幕采集 | 屏幕录制（Screen Recording） |
| 输入注入 | 辅助功能（Accessibility） |
| 系统音频 | 屏幕录制（SCK 音频同属该授权） |
| 锁屏 | 无（`CGSession -suspend`） |

已有 `macos::permissions()` 探测；新增能力必须沿用同一套 UI 提示与设置跳转，不能静默失败。

**授权只能由用户在系统设置里完成**：系统没有脚本一键授权（`tccutil` 只支持 reset，
TCC.db 受 SIP 保护，PPPC 不能预授 Screen Recording，见 `MACOS-UNATTENDED.md` §1.4）。

- 用 `scripts/bundle-macos.sh` 打包成固定 bundle id（`com.rust-tunnel.client`）的 `.app`：
  程序会**自动出现在**「屏幕录制」/「辅助功能」列表里，用户只需拨开关。本地开发：
  ```bash
  GUI_BIN=target/debug/rust-tunnel-client-gui VERSION=v0.28.0 SKIP_DMG=1 \
    bash scripts/bundle-macos.sh
  open dist/RustTunnel.app
  ```
- 界面上的「请求授权」按钮会触发系统弹窗（屏幕录制走 `CGRequestScreenCaptureAccess`，
  辅助功能走 `AXIsProcessTrustedWithOptions` + `kAXTrustedCheckOptionPrompt`）；
  之前拒绝过时系统不会重复弹，需用旁边的「打开系统设置」手动打开。
- 本地开发也可以把权限授给启动它的终端（responsible process），之后重建二进制不用
  重新选择——但这是 TCC 对 responsible process 的归属，不是 `.app` 身份。
- 跨重建保留授权需要稳定签名身份：ad-hoc 签名的 cdhash 每次都变，TCC 记录会失效；
  用 `security find-identity -v -p codesigning` 选一个身份后设置
  `MACOS_SIGN_IDENTITY="<身份名>"`（打包脚本会用它签名）。

## 5. 版本与发布

- 数据面协议不变（v12），0.27.x 与新版本可互控。
- 功能完成时把 `crates/client` / `client-gui` / `win-platform` / `win-service` 同步抬到
  0.28.0，并让 `v0.28.0` 与 `gui-v0.28.0`（或 `gui-win-v0.28.0` / `gui-mac-v0.28.0`）指向同一版本。
- 服务端 `MIN_REMOTE_CLIENT_VERSION` 无需变动（macOS 能力不影响控制面门控）。

### GitHub CI 签名（自签 + Secrets）

`release-client-gui-macos.yml` 的 `build-gui-macos` 支持用本机自签证书签名发布产物：

- 需要的 3 个仓库 secrets：`MACOS_SIGN_P12_BASE64`（p12 的 base64）、
  `MACOS_SIGN_P12_PASSWORD`（p12 密码）、`MACOS_SIGN_IDENTITY`（身份名，本项目是
  `RustTunnel Local Signing`）。
- 本机导出（用强密码）：

  ```bash
  # 从登录钥匙串导出身份（会提示输入 p12 密码）
  security export -t identities -f pkcs12 \
    -k "$HOME/Library/Keychains/login.keychain-db" -o /tmp/rusttunnel-signing.p12
  base64 -i /tmp/rusttunnel-signing.p12 | tr -d '\n' | pbcopy
  ```

  也可以从已有的 p12 用 `openssl pkcs12 -in old.p12 -nodes` 转出后重新加密。
- workflow 行为：有 secret 时导入临时钥匙串，签名 **`.app` 和裸二进制**；没有 secret
  时回退 ad-hoc（本地/无 secret 仓库不受影响）。
- **自更新 caveat**：macOS GUI 自更新是把下载的裸二进制 rename 进
  `.app/Contents/MacOS/`，所以裸二进制必须用同一证书签，**并且显式传
  `--identifier com.rust-tunnel.client`**——否则 `codesign` 默认拿文件名当 identifier，
  与 `.app` 的 designated requirement（`identifier "com.rust-tunnel.client"`）对不上，
  更新后 TCC 授权仍会失效。替换后 bundle 封印（`_CodeSignature/CodeResources`）也会
  失效，`codesign --verify --deep` 会报错，但 TCC 按主执行文件签名匹配；更干净的做法是
  以后改成整包 `.app` 更新。
- 安全：p12 是私钥，只放 repo secret（或被保护环境的 secret），绝不提交；自签只适合
  内部/尝鲜，公开分发建议 Developer ID + 公证。
- DR 稳定性：`identifier "com.rust-tunnel.client" and certificate leaf =
  H"8f8c776aa8b36141a5b9876097436bf4e632dddb"`，同一证书重建不会失效。

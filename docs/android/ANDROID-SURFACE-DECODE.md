# 安卓硬解 Surface 输出改造 · 落地实施清单

> 目标：把 Android 端 MediaCodec 输出从 **ByteBuffer 拷贝** 切到 **Surface 零拷贝**（4K60 实测硬解上限 38.2 fps → 97.6 fps，见 §0），
> 并且**在此之后仍保留脏矩形局部更新（`RegionUpdate` 补丁）能力**。
>
> 三家分章调研底稿：`.tmp-host/spec/part-a-decode.md`（解码接入）、`part-b-render.md`（GL 管线）、`part-c-timing.md`（时序/背压）。
> 本文件是三章冲突项的**裁定结果**与**唯一执行依据**；与底稿冲突时以本文件为准。

---

## 0. 结论与依据（先看这一段）

| 事实 | 证据 |
|---|---|
| 现状瓶颈不是解码算力，是 ByteBuffer 输出模式：4K NV12 12.4 MB/帧、60 fps 需 ~746 MB/s 的 CPU 拷贝+上传 | `.tmp-host/decbench` 在小米 M367FC 实测：ByteBuffer 逐帧同步 4K60 HEVC **38.2 fps**；Surface 零拷贝 **97.6 fps**，流水线 **203.9 fps** |
| 4K 必须 H.265：H.264 逐帧同步只有 25.2 fps | 同上实测 + 设备 `media_codecs_performance.xml` 中 H.264 认证上限 1920×1088 |
| 补丁模式**不出视频帧**，与整帧互斥 | `crates/remote/src/controlled.rs:982`「脏矩形补丁（不出视频帧，只发 `RegionUpdate`）」 |
| 补丁必然排在它的**基准整帧**之后（先 IDR、确认入队、再放补丁） | `controlled.rs:78-125`、`patch_mode_enters_only_after_base_frame_and_abandons_on_timeout`（约 9695 行）；`controller.rs` 测试 `patch_is_delivered_after_the_full_frame_it_builds_on`（约 4159 行） |
| 补丁载荷是紧包 NV12 矩形，语义是**对基底整矩形替换** | `screen.rs:430-441` `ScreenPatch`；`DecodedNv12::apply_patches`（`screen.rs:226-239`）「先全验再原地写」 |

**因此改造的核心问题只有一个**：Surface 模式下基准整帧只存在于 `SurfaceTexture` 的 OES 纹理里、不可寻址写；
必须让它在第一批补丁到达时变成一张**可被矩形覆写的持久纹理**。答案见 §1.2 方案 S3。

---

## 1. 目标架构

### 1.1 两张 Surface（关键区分）

| Surface | 谁创建 | 用途 |
|---|---|---|
| **显示 Surface**（现有） | SurfaceView → Kotlin → `nativeSetSurface` → `NativeWindow::from_surface` | EGL 窗口 surface，GL 画到这里上屏 |
| **解码 Surface**（新增） | **Rust 渲染线程**：GL 上下文 current 时 `glGenTextures`(OES) → JNI `new SurfaceTexture(texId)` → `new Surface(st)` → `ANativeWindow_fromSurface` | 交给 `AMediaCodec_configure(surface=...)`，解码帧直接进 SurfaceTexture |

两者生命周期**解耦**：旋转/退后台只重建显示 Surface（EGLSurface），**不销毁**解码 Surface/解码器（修正 A8 与 C7 冲突，见 D5）。

### 1.2 数据流

```
T_net ─ Packet/Region ─▶ DecodeQueue(4) ─▶ decode_loop（controller.rs，串行）
                                              │ Region ──▶ sink.on_patch ──┐            ┌──────────────▶ T_render ("rt-render")
                                              ▼                            │            │  pop FIFO:
                                    spawn_blocking { dec.decode() }        ▼            │   Patch{base_gen}   → 校验 base_gen
                                              │                     RenderHandle.push_*  │     == current_gen → [首次? OES 快照进 RGBA8 合成纹理]
                                              │                     （同一 FIFO，保序）  │     → CPU NV12→RGBA 写矩形 → 上屏
                                              ├─ Surface 模式：drain 分支                   │
                                              │   credit.wait(20ms)?                       │   SurfaceFrame{gen} → updateTexImage()
                                              │     ├─ 有信用: releaseOutputBuffer(idx,true)│        → 立刻归还 credit → OES 直贴 → 上屏
                                              │     │          产出哨兵帧 → on_frame ───────┼──────▶ │        current_gen=gen, composite_gen=None
                                              │     └─ 超时:   releaseOutputBuffer(idx,false)│
                                              │               （丢输出，不请求关键帧）         │
                                              └─ ByteBuffer 模式（回退）：原样，on_frame → FullNv12
```

### 1.3 补丁保留机制：**惰性 FBO 快照（lazy relay）**

平时（视频模式）OES 直贴上屏，**零额外 GPU pass**。收到第一批补丁（`base_gen == current_gen` 且 `composite_gen != Some(current_gen)`）时：

1. 把当前 OES 整张内容 blit 进一张**持久 `GL_RGBA8` 合成纹理**（尺寸恒等于编码尺寸 `frame.width×frame.height`）——这一步就是"把基准帧变成可写基底"；
2. 之后每批补丁：CPU 侧把矩形 NV12 按 BT.709 limited 转成 RGBA，`glTexSubImage2D` 写入合成纹理的 `(x, y, w, h)` 子区域；
3. 上屏：复用现有 RGBA 路径 `gl.draw()`（含 `contain_rect` 黑边适配）；
4. 新整帧到来（`SurfaceFrame{gen}`）：`current_gen=gen`、`composite_gen=None`，合成纹理**作废但不立即清**，回 OES 直贴；下一批补丁因代数不符自动整张重快照覆盖，旧补丁像素自然消失。

效果：补丁语义（叠在上一帧之上、先全验再全写、无基底/尺寸不符丢弃并告警）**一条不改**，只换"底图从哪来、写进去是什么格式"。

### 1.4 分歧裁定表（三章互相打架的地方，照此执行）

| # | 分歧 | 裁定 | 理由 |
|---|---|---|---|
| D1 | 帧就绪谁来触发：A = 哨兵帧走消息；B/C = 加 Java `onFrameAvailable` 监听 + 原子标志唤醒 | **A**：不加 `FrameSignal`/`nativeFrameAvailable`，不用 `onFrameAvailable` 回调 | 解码器每帧都会产出哨兵 `DecodedFrame`（`rgba=[] nv12=None`）→ `on_frame` → `RenderMsg`，与补丁天然同 FIFO 保序；`updateTexImage` 本就只能在渲染线程调，回调只做唤醒是多余的一跳线程与一处 JNI 注册风险（B9.3、C10.1 因此直接消失） |
| D2 | 补丁怎么写进合成纹理：B = scratch 纹理 + 第三套 FBO 着色器（`VS_ES3_FLIP` + `FS_NV12_PATCH`，y 翻转两处）；C = CPU `NV12→RGBA` + `glTexSubImage2D` | **C** | 省掉 scratch Y/UV 两张纹理 + 一套 ES3 着色器 + 每矩形一次 FBO draw + 第二处 y 翻转陷阱（B6 需要专门论证 FBO 视口 y 与纹理 t 轴同向）；补丁面积小、30 fps 冷路径，CPU 转换（约 0.3 ms/MP）可忽略；且与快照路径共用同一张 `Texture`/`draw()` |
| D3 | 合成纹理用 GPU 快照还是回读像素种子 | **GPU FBO 快照** | `glReadPixels` 回读 4K 33 MB + CPU 颜色二次转换，有边界色差与 20 ms 级卡顿 |
| D4 | 代数命名与归属：B = `epoch` 在渲染线程自增；C = `gen` 在 `push_frame` 时取号 + 补丁带 `base_gen` | **C** | `push_frame`/`push_patch` 由 `decode_loop` 同一线程串行调用，`base_gen` 精确等于"紧邻其前交付的全帧"；能区分"过期补丁（丢弃即可）"与"无基底（要请求关键帧）" |
| D5 | 解码 Surface 生命周期：A = `release_surface` 就 `slot.uninstall()` 强制解码器重建；C = 不重建 | **C** | 解码 Surface 是独立 SurfaceTexture，旋转/切前后台不必连坐解码器（否则每次旋转 = 一次 teardown + 关键帧） |
| D6 | 是否给 `DecodedVideoFrame`/`DecodedFrame` 加 `pub surface: bool`、给 `SessionStats::Decode` 加 `present_ms/present_dropped`、改 `decode_ms` 口径（C5 整列） | **P1 全部不做**；哨兵用 `DecodedFrame::is_surface_frame()` 判定，渲染统计先只打 log | C5 的属性会波及 `client-gui`、Kotlin `ControllerState.kt`/`StatsRecorder.kt` CSV 契约、e2e 测试；和"切 Surface"本身正交。列为 §7 的 P2 |
| D7 | Surface 模式下 `MAX_QUEUED_FRAMES` 降不降 | **不降（保持 16）** | credit=1 保证任意时刻最多 1 条 `SurfaceFrame` 在途（见 §2.3），帧队列在 Surface 路径下不可能堆积 |
| D8 | 是否要 CAS/锐化 pass（B 给了完整 GLSL） | **不做** | `android-jni` 现状没有任何 CAS/FSR（那是 `client-gui` 的 `nv12_renderer.rs`）；B9.7 已列为后续独立需求 |
| D9 | `refresh_requested → 请求关键帧`（C6/C8 的 `FrameSink::take_render_request`） | **P1 不做**；保留 C 的判定逻辑但只记 log + `refresh_requested` 标志（暂不消费） | 需要给 `FrameSink` 加方法、`decode_loop` 加 200 ms tick，属时序优化第二轮；P1 的恢复路径已够：渲染恢复后下一个 IDR/整帧自愈 |
| D10 | credit 等待超时 | **20 ms**（不是 C 的 8 ms） | credit=1 时解码一帧被显示节拍钳到 1 帧/刷新周期；8 ms < 16.7 ms 会在稳态 60 fps 下持续误丢；20 ms 略大于 1 个刷新周期，稳态不丢、渲染卡顿 >20 ms 才丢（符合"延迟有界 1 帧"） |
| D11 | `check_output_epoch` 轮询频率 | 每 `decode()` 入口一次（A4.2） | `__system_property_get` 微秒级；翻转开关后一个帧周期内生效（teardown + Err → 控制器重建 + 关键帧） |
| D12 | `DecodeShared`/`SessionStats` 的 `decode_ms` 口径 | P1 不改（仍是 `decode()` 耗时）；改为 P2 | 同上 D6 |

---

## 2. 不变量（实现时逐条自检）

- **I1 基底唯一性**：补丁模式下的唯一真源是 `GL_RGBA8` 合成纹理，其内容 = 一次 OES 快照 + 之后按序的矩形写入；不存在第二份合成缓冲。
- **I2 代数匹配才应用**：`base_gen == current_gen` 才写补丁；`base_gen < current_gen` 静默丢（过期）；`base_gen > current_gen || base_gen == 0` 丢弃 + `tracing::warn`（下一个整帧自愈）。
- **I3 一帧一信用**：`releaseOutputBuffer(true)` 之前必须 `credit.acquire()` 成功；`updateTexImage()` 之后**立刻** `credit.release()`（不等 draw/swap）；没有显示 Surface 时 credit 为 0，解码器 `releaseOutputBuffer(false)` 丢输出，**不** 产生哨兵帧、**不** 请求 IDR。
- **I4 校验仍用 `nv12_geom::patch_upload`**：空矩形 → `KeepAlive`；无合成纹理 / 尺寸不符 / 任一矩形非法 → 整批 `Dropped(原因)`、一字节都不写。
- **I5 尺寸口径**：合成纹理尺寸 = 编码尺寸 = `patch.width/height` = 解码器 `configure` 的逻辑宽高；`contain_rect` 只作用在最终上屏 pass。
- **I6 回退等价**：开关关闭时行为与当前版本逐字节一致（`FullNv12` 路径 + `has_base` 语义原样保留）。

---

## 3. 工作项清单（按依赖顺序执行）

> 约定：`[ ]` 待办 → `[x]` 完成。lint 约束见 `AGENTS.md`（pedantic deny、禁 `unwrap/expect/panic`、`unsafe` 必须带 `// SAFETY:`、`pub(crate)` 项写中文文档、放宽用 `#[expect(lint, reason = "中文理由")]`）。

### W1 · `crates/android-video/src/surface.rs`（新文件）

- [ ] `pub struct DecoderSurface`：跨线程槽位（渲染线程 ↔ 解码任务），`Send + Sync`。
  - 字段（`Mutex<Slot>`）：`window: Option<SurfaceTarget>`、`generation: u64`、`default_size: Option<(u32,u32)>`、`applied_size: Option<(u32,u32)>`、`leases: u32`、`credit: u32`。
  - 方法：`new() -> Arc<Self>`、`unsafe fn install(&self, window: *mut c_void) -> Option<u64>`（内部 `ANativeWindow_acquire` 一份 + `generation += 1`）、`fn uninstall(&self)`、`fn set_default_size(w,h)`、`fn pending_default_size() -> Option<(u32,u32)>`、`fn confirm_default_size(w,h)`、`fn generation() -> u64`、`fn has_leases() -> bool`、`fn acquire_lease(&self) -> Option<(SurfaceTarget, u64)>`、`fn release_lease(&self)`。
  - 信用（并入同一 `Mutex` 或独立字段）：`fn acquire_credit(&self, timeout: Duration) -> bool`（`Condvar::wait_timeout` 循环，毒化 `unwrap_or_else(PoisonError::into_inner)`）、`fn release_credit(&self)`、`fn reset_credit(&self)`（`set_surface(Some)` 时置 1）、`fn revoke_credit(&self)`（`set_surface(None)` 时置 0）。
- [ ] `struct SurfaceTarget { window: NonNull<c_void> }`：`unsafe impl Send`；`Drop` 调 `ANativeWindow_release`；`fn raw(&self) -> *mut c_void`。`#[link(name = "android")] extern "C" { ANativeWindow_acquire; ANativeWindow_release; }`（API 9+，不加 crate 依赖）。
- [ ] 开关（A6）：`surface_decode_enabled() -> bool`，优先级 `set_surface_decode(bool)` > 环境变量 `RUST_TUNNEL_ANDROID_SURFACE_DECODE` > 系统属性 `debug.rusttunnel.surface_decode`（`__system_property_get`）> 默认 **true**；值域 `0/false/off/no` 与 `1/true/on/yes`，其余忽略。
- [ ] 主机可跑单测：开关解析、install/uninstall/代次递增、lease 计数、credit acquire/release/timeout。

### W2 · `crates/android-video/src/ffi.rs`

- [ ] 模块文档（:1-22）改写为"双通路：Surface 默认 / ByteBuffer 回退（且 `AMediaCodec_getOutputImage` 不可用说明保留）"。
- [ ] `MediaCodecEngine` 新字段：`surface: Option<Arc<DecoderSurface>>`、`output: Option<OutputTarget>`（`enum DecodeMode { ByteBuffer, Surface }` + `generation` + `window: Option<SurfaceTarget>`）、`mode`、`surface_fallback: bool`。
- [ ] `configure`（:273-297）：记尺寸后 `surface.set_default_size(w,h)`（尺寸变化走原 `teardown` 逻辑不变）。
- [ ] `decode`（:303-331）入口调 `check_output_epoch()?`：开关翻转 / 代次不符 / Surface 被卸下 → `teardown()` + `Err(Encode("…输出模式/窗口变化，重建解码器"))`，由 `controller.rs:2756-2766` 现有"解码失败 → 重建 + 关键帧"路径恢复。
- [ ] `create_codec`（:351-379）：`want = surface_decode_enabled() && !self.surface_fallback`；`want` 时 `surface.acquire_lease()` 拿 `(window, gen)`：`configure_and_start(.., Some(window.raw()))` 失败 → `AMediaCodec_delete` + `release_lease` + 置 `surface_fallback=true` + 用 `None` 重建（同一实例不再试 Surface，防循环）；`want` 但槽位为空（`acquire_lease()` 返回 `None`，例如 ST 创建失败）→ 直接走 ByteBuffer。
- [ ] `configure_and_start`（:625-688）末参加 `surface: Option<*mut c_void>`：
  - `surface.is_some()` 时**不设** `KEY_COLOR_FORMAT`（Surface 模式由 codec 自选；显式 Flexible 在部分 SoC 上 configure 失败）；
  - `max-input-size / low-latency / operating-rate(60) / priority(0) / csd-0` 全部保留（输入侧仍是 ByteBuffer）；
  - **显式色彩键（仅 Surface 模式，防 OES 驱动按 BT.601/full 转）**：`AMediaFormat_setInt32` 写 `color-standard = 1`(BT709)、`color-range = 1`(LIMITED)、`color-transfer = 3`(SDR)；键名用**自声明字节串**（`b"color-standard\0"` 等），不要引用 `AMEDIAFORMAT_KEY_COLOR_*` 宏（API 28+ 导出符号，`NDK_API=21` 链接不到）。ByteBuffer 回退模式键集不变。设备忽略时无害，值见 §6 风险表第 1 行；
  - `AMediaCodec_configure(codec, fmt, window, null, 0)`。
- [ ] `drain`（:414-467）：输出处理按 `mode` 分叉——
  - Surface：`render = info.flags & BUFFER_FLAG_CODEC_CONFIG == 0`（**不能**用 `info.size` 判空，Surface 模式它常为 0）；`credit.acquire_credit(CREDIT_WAIT)` 成功 → `releaseOutputBuffer(index, true)` + 产出**哨兵帧** `DecodedVideoFrame { width: fmt_width, height: fmt_height, rgba: vec![], nv12: None }`；超时 → `releaseOutputBuffer(index, false)` + `tracing::debug!`；`releaseOutputBuffer` 返回非 `AMEDIA_OK` 报错；
  - ByteBuffer：原 `take_output` + `releaseOutputBuffer(index, false)` 原样。
- [ ] `teardown`（:603-615）：`stop/delete` 之后 `if let Some(o) = self.output.take() { if o.mode == Surface { surface.release_lease() } }`。
- [ ] `info()`（:335-342）：`name` 带 `(MediaCodec/Surface)` 或 `(MediaCodec/ByteBuffer)`——真机 logcat 一眼判定当前通路（验收 V2 用）。
- [ ] 遥测：Surface 模式 `submit_us` 不变，`output_us` = 出队 +（credit 等待 + `releaseOutputBuffer`），`color_us = 0`、`readback_us = 0`；`DecodeTimings` 文档同步（`crates/remote/src/codec.rs:118-127`）。
- [ ] `#[expect(clippy::too_many_arguments, reason = "FFI 装配：syntax/尺寸/参数集/窗口是 configure 的固有输入")]` 加在 `configure_and_start` 上。

### W3 · `crates/android-video/src/decoder.rs` + `lib.rs`

- [ ] `MediaCodecDecoderFactory` 加 `surface: Option<Arc<DecoderSurface>>` 并透传到 `MediaCodecAdapter`→`Engine::new(syntax, surface)`；非 Android 桩同签名（`_surface` 占位）。
- [ ] `lib.rs`：`pub mod surface`（或按现有风格 `mod surface; pub use`），新增 `h264_decoder_factory_with_surface(Option<Arc<DecoderSurface>>)` / `h265_…`；旧 `h264_decoder_factory()` 委托 `None`（签名不变，零波及）。

### W4 · `crates/remote`（仅修订，无逻辑改动）

- [ ] `screen.rs` `DecodedFrame` 加 `pub fn is_surface_frame(&self) -> bool { self.nv12.is_none() && self.rgba.is_empty() }` + 文档（说明只可能来自 Android Surface 模式，新消费方不要再用 `nv12.is_some()` 判硬解）。
- [ ] `controller.rs` `decode_loop`（约 2686-2749）：**不改**，确认哨兵帧能走通 `on_frame`（`controller.rs:2741`）。加一条单测：`sink` 收到 `is_surface_frame()` 的帧仍清 `awaiting_keyframe`。
- [ ] `controlled.rs` 文档（:80-124）：补一行"控制器侧 Surface 模式下补丁暂停/QoS 逻辑不因 `decode_ms` 变化受影响"。

### W5 · `crates/android-jni/src/render/surface_tex.rs`（新文件）

- [ ] `pub(crate) struct JniSurfaceTexture { texture: GlobalRef, surface: GlobalRef }`（`android.graphics.SurfaceTexture` + `android.view.Surface`）。
  - `create(vm: &JavaVM, tex_id: i32) -> Result<(Self, NativeWindow), String>`：**必须在渲染线程且 GL 上下文 current 时调**；`new_object("android/graphics/SurfaceTexture", "(I)V", [Int(tex_id)])` → `new_object("android/view/Surface", "(Landroid/graphics/SurfaceTexture;)V", …)` → `NativeWindow::from_surface(env.get_native_interface(), surface.as_raw())` → 两个 `new_global_ref`。
  - `update_tex_image(&self, env: &mut JNIEnv) `：`updateTexImage()V`，失败只 `warn!`。
  - `get_transform_matrix(&self, env) -> Option<[f32; 16]>`：`getTransformMatrix([F)V`，传 `jfloatArray` 长度 16（`env.new_float_array(16)` + `set_float_array_region` / `get_float_array_region`）。
  - `set_default_buffer_size(&self, env, w: i32, h: i32)`、`release(&self, env)`（`release()V`）。
- [ ] 注意 `updateTexImage`/`getTransformMatrix` 都只在渲染线程且 context current 时调用；JNI 局部引用用完即弃（不要攒 `JObject` 跨调用）。

### W6 · `crates/android-jni/src/render/mod.rs`

- [ ] `RenderMsg` 新增：`SurfaceFrame { width: u32, height: u32, gen: u64 }`（无像素，`MsgKind::Frame`，淘汰日志同 `Full*`）；`Patch` 改为携带 `base_gen`：`Patch { base_gen: u64, patch: Box<DecodedPatch> }`。`FullRgba`/`FullNv12` 保留作回退。
- [ ] `RenderHandle` 新增 `frame_gen: AtomicU64`：
  - `push_frame(frame)`：`frame.is_surface_frame()` → `gen = frame_gen.fetch_add(1, AcqRel) + 1` → `SurfaceFrame{width:frame.width, height:frame.height, gen}`；否则原 `FullNv12`/`FullRgba` 分支。
  - `push_patch(patch)`：`base_gen = frame_gen.load(Acquire)` → `Patch{base_gen, patch}`。
- [ ] `Renderer` 新字段：`decoder: DecoderOutput { slot: Arc<DecoderSurface>, bridge: Arc<JniBridge>, live: Option<(JniSurfaceTexture, OesTexture, NativeWindow)>, retired: Vec<(JniSurfaceTexture, OesTexture, NativeWindow)> }`、`current_gen: u64`、`composite_gen: Option<u64>`、`last_patch_drop: Option<&'static str>`（现有）。
- [ ] `spawn(slot: Arc<DecoderSurface>, bridge: Arc<JniBridge>)`（改签名，`jni_api.rs:150` 同步）。
- [ ] `set_surface(Some(window))`：建 EGL/GL 后 `ensure_decoder_surface()`（建 OES 纹理 → `JniSurfaceTexture::create` → `slot.install(window)`；`slot.reset_credit()`；若 OES 已有内容则重绘一次 OES 直贴）；`set_surface(None)`：`release_surface()` 只销毁 EGLSurface，**不** `uninstall`/不销毁 OES/合成纹理（D5），但 `slot.revoke_credit()`（I3）。
- [ ] `ensure_decoder_surface()` 失败（无 JNIEnv/OES 纹理/ST 创建失败）→ 只 `warn!`，槽位为空 → 解码器自然落 ByteBuffer（I6）。
- [ ] `poll_decoder_housekeeping()`（每轮消息前调）：`pending_default_size()` → `set_default_buffer_size` + `confirm_default_size`；`!slot.has_leases()` 时回收 `retired`（`st.release()` + `gl.delete_external_texture(tex)` + drop window）。
- [ ] `draw_frame`：`SurfaceFrame{width,height,gen}` → `surface_tex.update_tex_image()`（先取帧）→ `gl.set_oes_size(w,h)`（尺寸变化则 `composite_gen=None` 并重建合成纹理）→ `slot.release_credit()`（**立刻**，I3）→ `current_gen = gen; composite_gen = None` → `contain_rect(w,h,surface_w,surface_h)` → `gl.present_oes(surface_size, rect)` → `swap_buffers`。无 EGLSurface / 无 live ST → 直接返回（但 `release_credit` 仍要调，否则 credit 卡死——**注意顺序：先 update+release，再判 surface 尺寸**）。
- [ ] `draw_patch(base_gen, patch)`（Surface 分支，替换现 `draw_patch` 的 `apply_nv12_patches` 调用）：
  1. `base_gen == 0 || base_gen > current_gen` → `warn` + 返回（自愈靠下一个整帧）；
  2. `base_gen < current_gen` → 静默丢弃（`trace!`）；
  3. `composite_gen != Some(current_gen)` → `update_tex_image()`（若已有新帧则一并前进代数？**否**：只做快照，不改 `current_gen`；若 `updateTexImage` 真取到了新帧，说明存在未处理的新整帧，此时保守放弃本批补丁并 `warn`（下批重来））→ `gl.snapshot_oes_to_composite()` 成功则 `composite_gen = Some(current_gen)`，失败 `Dropped`；
  4. `gl.apply_patch_to_composite(patch)`（W7）→ `Applied` → `gl.present_composite(surface_size, rect)` → `swap_buffers`；`KeepAlive` → 返回；`Dropped(reason)` → 沿用现有"同一原因只 warn 一次"节流。
- [ ] `teardown`（线程退出）：`slot.uninstall()`；`retired` 里未回收的直接 `release()` + 删纹理；再删 GL 对象。

### W7 · `crates/android-jni/src/render/gl.rs`

- [ ] 常量 `const TEXTURE_EXTERNAL_OES: u32 = 0x8D65;`（glow 0.16 未导出，`bind_texture` 的 target 形参是 `u32` 可直接传）。
- [ ] 新增 `OesTexture { handle: glow::Texture, width: u32, height: u32 }`；`Gl::create_external_texture() -> Result<OesTexture, String>`（`tex_image_2d` 不可用于 OES：**只需 `bind_texture` + `tex_parameter` LINEAR/CLAMP_TO_EDGE，不调 `tex_image_2d`**）；`delete_external_texture`。
- [ ] 新增 OES 两个着色器（GLSL ES 3.00，`#extension GL_OES_EGL_image_external_essl3 : require`）—— 先用 B5 的 `VS_ES3` + `FS_OES_COPY`，`present_oes` 直接复用同一个程序不接 CAS：
  - VS：`#version 300 es / in vec2 a_pos; in vec2 a_uv; out vec2 v_uv; void main(){ gl_Position = vec4(a_pos, 0.0, 1.0); v_uv = a_uv; }`（常规上屏）
  - VS_FLIP：`gl_Position = vec4(a_pos.x, -a_pos.y, 0.0, 1.0);`（写 FBO 用，保证合成纹理 row0 = 画面顶行，与 `draw()`/`upload()` 的 v=0=顶部约定一致）
  - FS_OES：`uniform highp samplerExternalOES u_tex; uniform mat4 u_tex_matrix; vec2 uv = vec2(v_uv.x, 1.0 - v_uv.y); vec2 t = (u_tex_matrix * vec4(uv,0.0,1.0)).xy; o_color = vec4(texture(u_tex, t).rgb, 1.0);`
  - 编译/链接失败 → `surface_path = false`（后续全部走旧路径），只 warn 一次。
- [ ] 合成纹理：**复用现有 `Texture` + `ensure_texture`**（RGBA8/LINEAR/CLAMP_TO_EDGE，`gl.rs:460-507`），额外挂一个 `fbo: glow::Framebuffer`：`create_framebuffer` → `bind_framebuffer` → `framebuffer_texture_2d(FRAMEBUFFER, COLOR_ATTACHMENT0, TEXTURE_2D, Some(tex), 0)` → `draw_buffers(&[COLOR_ATTACHMENT0])` → `check_framebuffer_status(FRAMEBUFFER) == FRAMEBUFFER_COMPLETE`；不完整则删并返回 false（Surface 路径禁用，补丁改丢弃）。
- [ ] `Gl::snapshot_oes_to_composite(&mut self, oes: &OesTexture, matrix: &[f32;16]) -> bool`：尺寸不符先重建合成纹理 → `bind_framebuffer(Some(fbo))` → `viewport(0,0,w,h)` → `disable(BLEND)` → `use_program(oes)` → `bind_texture(TEXTURE_EXTERNAL_OES, Some(oes.handle))` + `tex_matrix` → `draw_arrays(TRIANGLE_STRIP, 0, 4)` → `bind_framebuffer(None)` → 恢复 `viewport` 由调用方 `present_composite` 重设。
- [ ] `Gl::apply_patch_to_composite(&mut self, patch: &DecodedPatch) -> PatchOutcome`：
  - `rects.is_empty()` → `KeepAlive`；
  - 无合成纹理 / `patch.width/height != 合成纹理尺寸` / 任一 `nv12_geom::patch_upload(patch.width, patch.height, rect).is_none()` → `Dropped(reason)`（不碰 GL）；
  - 每矩形：`let (y_src, uv_src) = split(patch.nv12, w*h)`；转成 RGBA `Vec<u8>`（W8 的纯函数，按 `src.width/height` 内联 `UNPACK_ALIGNMENT=1`）；`bind_texture(TEXTURE_2D, Some(composite.tex))` + `tex_sub_image_2d(TEXTURE_2D, 0, x, y, w, h, RGBA, UNSIGNED_BYTE, PixelUnpackData::Slice(Some(&rgba)))`。整批成功返回 `Applied`。
- [ ] `Gl::present_oes(&self, surface_size, rect)` / `Gl::present_composite(&self, surface_size, rect)`：`begin_frame` 清黑边 → `viewport(rect)` → OES 程序或现有 `RGBA` 程序（`draw`）→ `draw_arrays`。
- [ ] `destroy`（:710-729）删合成纹理的 FBO/纹理、OES 程序与纹理。
- [ ] 保留 `upload/upload_nv12/apply_nv12_patches/draw_nv12/draw/invalidate_nv12/nv12_dimensions` 全部原样（回退路径与 VP9）。

### W8 · 纯函数：`nv12_rect_to_rgba`（放 `crates/android-jni/src/nv12_geom.rs` 或新 `nv12_rgba.rs`）

- [ ] `pub(crate) fn nv12_rect_to_rgba(nv12: &[u8], width: usize, height: usize) -> Option<Vec<u8>>`：紧包 NV12（Y 平面 `w*h` + 交织 UV `w*h/2`）→ RGBA8（`w*h*4`），公式与现 `NV12_FRAGMENT_SHADER`（`gl.rs:58-73`）**逐项一致**：BT.709 limited，`y=(Y-16)/219`、`u=(U-128)/224`、`v=(V-128)/224`、`r=y+1.5748v`、`g=y-0.1873u-0.4681v`、`b=y+1.8556u`，`clamp(0,1)` 后 `*255` 四舍五入，`a=255`。尺寸奇数/长度为 0/不符 → `None`。
- [ ] 单测：尺寸非法返回 `None`；纯色（Y=16 黑 → 0,0,0；Y=235 白 → 255）；与 `NV12_FRAGMENT_SHADER` 公式逐行对照的固定向量；`w*h*3/2` 长度校验。

### W9 · `crates/android-jni/src/sink.rs`

- [ ] 文档（:1-10）改："整帧（CPU NV12/RGBA 或 Surface 哨兵）与补丁同一条 FIFO，严格同序"。
- [ ] `on_frame`（:94-104）逻辑**不变**（`FrameInfo::note` + `render.push_frame`；路由已在 W6 的 `push_frame` 内）。`on_patch` 不变。`supports_patches()` 保持 `true`（**不许**因为切 Surface 而关闭，否则等于砍掉局部更新）。

### W10 · `crates/android-jni/src/jni_api.rs` / `bridge.rs` / `handle.rs`

- [ ] `JniBridge` 加 `pub(crate) fn vm(&self) -> &JavaVM { &self.vm }`。
- [ ] `nativeStart`（:137-189）：`let decoder_surface = DecoderSurface::new();` → 工厂用 `*_with_surface(Some(Arc::clone(&decoder_surface)))` → `render::spawn(Arc::clone(&decoder_surface), Arc::clone(&bridge))`；`HostSlot` 存 `Arc<DecoderSurface>`（`nativeSetSurfaceDecode` 可选实现用）。
- [ ] 可选 JNI：`nativeSetSurfaceDecode(handle, enabled: Boolean)` → `rust_tunnel_android_video::surface::set_surface_decode(enabled != 0)`（下一个 `decode()` 生效，靠 W2 的 `check_output_epoch`）。
- [ ] **`HostSlot::shutdown`（handle.rs:127-155）顺序修正**（A8）：改为
  1. `take(host)` + `take(runtime)` → `runtime.block_on(host.stop())`（解码任务退出、所有 `MediaCodec` teardown、lease 归还归零、`pending_default_size` 不再变化）；
  2. `render.shutdown(); render.close(); join(render_thread)`（此时 `retired` 可安全 `release()`，不会出现"codec 还持有已被 release 的 SurfaceTexture"）。
  3. `runtime.shutdown_timeout(...)`。mirror task abort 位置不变（在 1 之前）。
  - 失败模式：`host.stop()` 若卡住会拖住收尾 → 给 `block_on` 之外保留现有超时策略（`RUNTIME_SHUTDOWN_TIMEOUT`）即可，不做额外超时包装。
- [ ] `android/JNI_CONTRACT.md` §2/§6：补 `nativeSetSurfaceDecode`（若做）；说明渲染线程内部会 attach JNI 创建 `SurfaceTexture/Surface`（不需要 Kotlin 改动）；`SurfaceTexture` 由原生侧创建/释放，Kotlin 的 `SurfaceHolder.Callback` 契约不变。

### W11 · 编译修复与 lint

- [ ] `crates/android-jni/Cargo.toml`：无需新增依赖（`jni`/`ndk`/`khronos-egl`/`glow` 已在 android 目标）。
- [ ] `cargo check --workspace`（host 上 android 目标代码不编译 → 用交叉检查见 V1）。
- [ ] `glow` 0.16 API 注意：`create_framebuffer/ bind_framebuffer / framebuffer_texture_2d / check_framebuffer_status / draw_buffers / tex_sub_image_2d / uniform_matrix_4_f32_slice` 都在 `glow::HasContext`；`PixelUnpackData::Slice(Some(&[u8]))`。

---

## 4. 关键代码骨架（合并三章后的最终形态）

```rust
// ---- android-video/src/ffi.rs · drain() 输出分支 ----
let produced = if self.mode == DecodeMode::Surface {
    let is_config = info.flags & BUFFER_FLAG_CODEC_CONFIG != 0;
    if is_config {
        // SAFETY: frame_index 来自 dequeueOutputBuffer；配置缓冲不渲染。
        unsafe { AMediaCodec_releaseOutputBuffer(codec, frame_index, false) };
        None
    } else {
        let slot = self.surface.as_ref();
        let credited = slot.is_some_and(|s| s.acquire_credit(CREDIT_WAIT));
        // SAFETY: 同上；render=true 把帧排进 SurfaceTexture 的 BufferQueue（仅当有信用）。
        let status = unsafe { AMediaCodec_releaseOutputBuffer(codec, frame_index, credited) };
        if status != AMEDIA_OK {
            return Err(RemoteError::Encode(format!("MediaCodec releaseOutputBuffer 失败：status={status}")));
        }
        if credited { None } else { tracing::trace!("无渲染信用，丢弃输出帧"); None }
        // credited 时产出哨兵帧（见下）
    }
} else { /* 原 take_output + releaseOutputBuffer(false) */ };
```

> 注：上面 `credited` 分支要产出哨兵帧（`render.then(|| DecodedVideoFrame{.., rgba: vec![], nv12: None})`），为了可读性把它写成 `let produced = if credited { Some(sentinel()) } else { None }` 的形式，与 A4.2 一致；哨兵帧只会在 `credited == true` 时产生，`on_frame` 只在有信用时被调用。

```rust
// ---- android-jni/src/render/mod.rs · 代数 + 补丁分支 ----
pub(crate) fn push_frame(&self, frame: DecodedFrame) {
    let msg = if frame.is_surface_frame() {
        let gen = self.frame_gen.fetch_add(1, Ordering::AcqRel) + 1;
        RenderMsg::SurfaceFrame { width: frame.width, height: frame.height, gen }
    } else if frame.nv12.is_some() {
        RenderMsg::FullNv12(Box::new(frame))
    } else {
        RenderMsg::FullRgba(Box::new(frame))
    };
    self.queue.push(msg);
}
pub(crate) fn push_patch(&self, patch: DecodedPatch) {
    let base_gen = self.frame_gen.load(Ordering::Acquire);
    self.queue.push(RenderMsg::Patch { base_gen, patch: Box::new(patch) });
}

fn draw_patch(&mut self, base_gen: u64, patch: &DecodedPatch) {
    if base_gen == 0 || base_gen > self.current_gen {
        tracing::warn!("补丁无基底（base_gen={base_gen} current={}），等下一个整帧", self.current_gen);
        return;
    }
    if base_gen < self.current_gen { tracing::trace!("过期补丁丢弃"); return; }
    let (Some(egl), Some(gl), Some(sink)) = (self.egl.as_ref(), self.gl.as_mut(), self.surface.as_mut()) else { return; };
    let Some((sw, sh)) = egl.surface_size() else { return; };
    if self.composite_gen != Some(self.current_gen) {
        let matrix = match sink.update_tex_image_and_matrix() { Some(m) => m, None => return };
        if !gl.snapshot_oes_to_composite(sink, &matrix) { self.warn_patch_drop("OES 快照失败"); return; }
        self.composite_gen = Some(self.current_gen);
    }
    match gl.apply_patch_to_composite(patch) {
        gl::PatchOutcome::Applied => { self.last_patch_drop = None; }
        gl::PatchOutcome::KeepAlive => { self.last_patch_drop = None; return; }
        gl::PatchOutcome::Dropped(r) => { self.warn_patch_drop(r); return; }
    }
    let Some((w, h)) = gl.composite_dimensions() else { return; };
    let Some(rect) = contain_rect(w, h, sw, sh) else { return; };
    if gl.present_composite((sw, sh), rect).is_ok() { let _ = egl.swap_buffers(); }
}
```

---

## 5. 验收标准（可执行）

### V1 构建与单测

```bash
cargo clippy -p rust-tunnel-android-video -p rust-tunnel-android-jni --all-targets -- -D warnings
cargo test -p rust-tunnel-android-video --lib        # 含 surface::tests
cargo test -p rust-tunnel-android-jni --lib          # 含 nv12_rect_to_rgba / render 状态机
cargo test -p rust-tunnel-remote --lib controller    # patch_is_delivered_after_the_full_frame_it_builds_on 等
cargo ndk -t arm64-v8a --platform 21 build -p rust-tunnel-android-jni   # 不得引入 API 29+ 符号
```
- 判据：全绿；`cargo ndk` 链接成功。

### V2 通路判定（真机，`adb logcat -s rust-tunnel`）

- [ ] 会话启动后出现 `解码输出 SurfaceTexture 已就绪（tex_id=…）`、`info().name` 含 `(MediaCodec/Surface)`。
- [ ] `adb shell setprop debug.rusttunnel.surface_decode 0` 后 1 秒内重建，名称变 `(MediaCodec/ByteBuffer)`，无 `Surface 输出 configure 失败`；置 `1` 切回；置空恢复默认。
- [ ] `setprop … 0` 时 `0000` 与改造前数据同档（对照 `.tmp-host/post2-4k60.csv`）。

### V3 性能（4K60 HEVC）

- [ ] 对端 4K60 H.265，60 秒压测：`StatsRecorder` CSV 稳态 fps 中位数 **≥ 55**（对照：改造前 4K60 逐帧同步 38.2 fps；1080p60 现状 50.9 fps 不掉）。
- [ ] `controller_decode_slow` 中 `color_us=0`、`readback_us=0`；`submit_us + output_us` 明显低于改造前（4K 25 ms/帧 档）。
- [ ] `decode_backlog` 稳定 0–1，不持续增长；`decode_dropped=0`。

### V4 补丁保留（本任务的硬要求）

- [ ] 静止 4K 桌面进入补丁模式（`decode_patches` 持续增长、`RegionUpdate` 计数上涨），logcat **无** `丢弃补丁` 刷屏。
- [ ] 局部更新可见：移动鼠标/输入文字/拖窗口/滚网页，屏幕上**只有变化矩形在刷新**（对比：若退化为全帧，fps/码率与本帧率会明显不同于补丁态；也可临时在 `apply_patch_to_composite` 打 `trace!` 计数）。
- [ ] 补丁画面正确：无错块、无残影、无上下颠倒/左右镜像、矩形边界无 1px 错位线。
- [ ] 连续进出补丁模式 20 次（等冷却）与补丁中 rebase（请求关键帧）后仍正确。
- [ ] **截图对比**：同一静态内容分别在视频模式（OES 直贴）与补丁模式（快照 + 若干补丁后）`adb exec-out screencap -p`，逐像素比对：整体 RMS 很小；补丁矩形四周 2px 带内**无亮/暗接缝**（有接缝 = 两套 YUV→RGB 不一致或坐标错位）。
- [ ] 色域：显示 `.tmp-host/pad_4k_test.png` 类灰阶/渐变图，视频模式与 ByteBuffer 回退路径整体亮度/黑白电平一致（黑是 0 不是 16 的灰）；纯色区切纯色补丁，补丁块与周围基底色值差 ≤ ±1。

### V5 生命周期

- [ ] 会话中退后台 10 s 回前台 ×3、旋转 ×3：无 tombstone；**旋转不产生关键帧风暴**（D5：解码器不重建；`keyframe_requests` 不因旋转增长）；回前台画面自动恢复。
- [ ] `nativeStop` 后日志见 `渲染线程已退出`、无 JNI 异常/泄漏告警（`SurfaceTexture.release` 在 codec teardown 之后）。

### V6 1080p60 不回归

- [ ] 帧率/延迟不劣于改造前（1080p60 现状 p50 ~19 ms/50.9 fps 档）；无翻转/裁剪错位（1088 宏块对齐由 ST 变换矩阵兜底，V4 截图同时验证）。

---

## 6. 风险与未决（执行中必须在真机确认的）

| 风险 | 触发条件 | 缓解 / 判定 |
|---|---|---|
| **OES 驱动色彩转换 ≠ BT.709 limited**（最大色彩风险） | 解码器未设 color aspects/设备忽略 → 按 BT.601 或 full range 转，视频模式与补丁模式出现色差/接缝 | V4 第 5 项实测；已在 W2 的 `configure_and_start` 显式写 `color-standard/color-range/color-transfer` 三个键（自声明字节串，兼容 API 21）；若设备仍忽略而偏色，再把补丁着色器矩阵按实测对齐（W8 一处），不影响架构 |
| **OES 方向/裁剪** | `SurfaceTexture` 变换矩阵与 `VS_ES3_FLIP` 的组合推演存在两处翻转（快照 pass、上屏 pass），纯纸面易反 | 用纯色不对称测试图（左上红、右上绿）上真机一次判定；若反了只改 `FS_OES` 的 `1.0 - v_uv.y` 或 VS flip 其一。W7 写完后先做这一项，别等全链路 |
| `updateTexImage` 在无新缓冲时的行为/返回值 | 补丁批到达时做幂等 `updateTexImage` | 若抛异常/误消费：改为只在 `SurfaceFrame` 处理时调一次，`draw_patch` 依赖 `composite_gen` 判定（此时不会有新帧，逻辑等价） |
| 渲染线程卡顿 → 输出被丢（`releaseOutputBuffer(false)`） | 卡顿 > 20 ms | 丢的是已解码输出、DPB 完好，后续 P 帧照常；自愈靠下一个整帧。P2 再加 `refresh_requested → 关键帧` |
| `__system_property_get` 弃用 | NDK r29 deprecated（bionic 仍导出） | 链接失败就退回"环境变量 + JNI setter"，`resolve_switch` 已隔离 |
| shutdown 顺序改了之后的行为 | 先 `host.stop()` 可能比先停渲染多等一会儿 | 若 `host.stop()` 卡住，先保留现状顺序但让 `retired` 强制 `release()` 并 `warn`；正常路径必须走新顺序 |
| 多 handle | 进程内多个 `nativeStart` | `DecoderSurface` 每会话一份；`set_surface_decode` 为进程级原子（符合当前单宿主用法） |

---

## 7. 后续可选（P2，本次不做，记录以免遗忘）

- `SessionStats::Decode` 加 `present_ms`（`SurfaceFrame` 入队→`swap` 返回）与 `present_dropped`（无信用丢弃数）；`state_json.rs` → `ControllerState.kt` → `StatsRecorder.kt` CSV **末尾追加列**。
- `decode_ms` 改口径为 `queueInputBuffer → releaseOutputBuffer` 时延（`DecodeTimings.pipeline_us`），QoS 阈值 37 ms 不动。
- `FrameSink::take_render_request()` + `decode_loop` 200 ms `render_tick`：补丁无基底/长停顿后主动请求关键帧。
- CAS/放大锐化 pass（对齐 `client-gui` 的 `CAS_SHARPEN_DEFAULT_PERCENT=42` 与 1:1 门限）。
- 8 bit 色带若在暗部渐变可见 → 合成纹理升级 `RGB10_A2`（先试后回退 RGBA8）。

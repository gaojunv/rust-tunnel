# Android JNI 契约（M1a）

Rust 侧：`crates/android-jni`（cdylib，产物 `libandroid_jni.so`）
Kotlin 侧：`android/app`，包名 `com.rusttunnel.controller`

两侧**必须**按本文件实现；任何一方改签名都要同步改这里。

## 1. 线程与生命周期

- Kotlin 在 `Application.onCreate` 里 `System.loadLibrary("android_jni")`。
- Kotlin 必须先创建一个进程级 Tokio runtime（Rust 侧的 `nativeStart` 会在其中创建宿主），
  或直接调用 `nativeStart`，由 Rust 自己创建并持有 runtime（推荐，见下）。
- `nativeStart` 返回的 `Long` 是**不透明句柄**；`0` 表示失败（失败原因经 `onError` 回调）。
- `nativeStop(handle)` 之后句柄失效，不可再用。
- 渲染 surface 可能被创建/销毁多次（旋转、退到后台），必须支持 `nativeSetSurface(null)` 后再设置新 surface。

## 2. JNI 方法（`com.rusttunnel.controller.NativeBridge`，全部 `@JvmStatic external`）

| 方法 | 说明 |
|---|---|
| `nativeStart(server, token, clientName, downloadDir, tls, tlsInsecure): Long` | 启动控制通道 + 引擎；`server` 形如 `host:port`；`downloadDir` 必须是应用私有目录 |
| `nativeStop(handle)` | 停止并释放 |
| `nativeSetSurface(handle, surface: Surface?)` | 设置/清除渲染目标（ANativeWindow） |
| `nativeSetSurfaceDecode(handle, enabled: Boolean)` | 强制开/关硬解 Surface 零拷贝输出（进程级开关，下一次 `decode()` 生效；默认开，关闭即回退 ByteBuffer） |
| `nativeConnect(handle, targetClient: String, mode: Int)` | `mode`: 0=Control，1=ViewOnly，2=FileTransfer |
| `nativeCancelSession(handle)` | 取消当前**焦点**会话（多开时只断这一条，其余会话保持运行） |
| `nativeFocusSession(handle, sessionId: String)` | 切换焦点会话（多开：画面与工具条跟随该会话；会话不存在时静默忽略） |
| `nativeAbortSession(handle, sessionId: String)` | 只断开指定会话（不影响其它会话；会话不存在时幂等忽略） |
| `nativeListDir(handle, path: String)` | 列出被控端共享目录（`path` 为空串时视为虚拟根 `/`）；结果不直接返回，经状态 JSON 的 `remote_dir` / `remote_entries`（§5）推回 |
| `nativeDownloadFile(handle, path: String)` | 下载被控端文件到 `nativeStart` 的 `downloadDir`；路径为空等参数错误经 `onError` 上报（不抛 Java 异常），进度见 §5 `transfers` / `transfer_note` |
| `nativeUploadFile(handle, localPath: String, remotePath: String)` | 上传本机文件到被控端共享目录（`remotePath` 是含文件名的远端虚拟路径）；参数非法经 `onError` 上报（不抛 Java 异常），进度见 §5 `transfers` / `transfer_note` |
| `nativeCancelTransfer(handle, id: Long)` | 取消一次在途传输（`id` 取自状态 JSON 的 `transfers[].id`；负数静默忽略） |
| `nativeSendMouseMove(handle, x: Float, y: Float, display: Int)` | 远端像素坐标 |
| `nativeSendMouseButton(handle, button: Int, pressed: Boolean, display: Int)` | `button`: 0=左，1=右，2=中 |
| `nativeSendWheel(handle, dx: Float, dy: Float)` | 滚轮增量（一格 = 1.0） |
| `nativeSendKey(handle, code: Int, pressed: Boolean, modifiers: Int)` | `code` 是协议 v5 键位码；`modifiers` 位图见 §4 |
| `nativeMapKey(androidKeyCode: Int): Int` | 把 Android `KeyEvent.getKeyCode()` 转成协议键位码；不支持返回 `-1`（**纯函数，不需要 handle**） |
| `nativeModifiers(androidMetaState: Int): Int` | 把 Android `KeyEvent.getMetaState()` 转成协议 modifiers 位图 |
| `nativeSendText(handle, text: String)` | 走 `keycode::TEXT` 遗留通路（被控端 `KEYEVENTF_UNICODE`），软键盘只对非 ASCII 文本兜底用（正常 ASCII 走 `nativeSendKey` 原始按键，由被控端输入法上屏） |
| `nativeSetQuality(handle, preset: Int)` | 0=Balanced，1=Smooth，2=Hd |
| `nativeSetFrameRate(handle, fps: Int)` | 15..=60 |
| `nativeSelectDisplay(handle, display: Int)` | 切换显示器 |
| `nativeSendClipboard(handle, text: String)` | 写远端剪贴板 |
| `nativeRequestClipboard(handle)` | 请求远端剪贴板 |
| `nativeLockScreen(handle)` | 锁定远端 |
| `nativeSnapshot(handle): String` | 当前状态 JSON（字段见 §5） |
| `nativeSetAudioEnabled(handle, enabled: Boolean)` | 请求被控端启停声音转发；`false` 同时是本地静音（停止采集并立即清空播放缓冲） |
| `nativeSetAudioEnabledFor(handle, sessionId: String, enabled: Boolean)` | 按会话 id 启停声音转发（不依赖当前焦点；多开切焦点时把非焦点会话逐一静音，避免全局 `AudioSink` 混音；会话不存在时静默忽略） |
| `nativeSetPreferH265(handle, enabled: Boolean)` | 设置控制端是否优先请求 H.265/HEVC（引擎 `controller_prefer_h265`，只对下一次会话生效）；关闭后 `CodecOffer` 只声明 H.264 + VP9（`h265=false`、`h265_444=false`），被控端按协商规则选 H.264。默认开启 |
| `nativeSetPrefer444(handle, enabled: Boolean)` | 设置是否向被控端声明 HEVC 4:4:4 解码能力（`CodecOffer.h265_444`，只对下一次会话生效，需「优先 H.265」开启）；关闭时即使设备支持也不声明，协商回退 VP9 4:4:4 或 H.265 4:2:0 |
| `nativeH265444Supported(): Boolean` | 纯能力查询（不需要 handle）：本机 MediaCodec 真实解码内置 HEVC 4:4:4 探测码流的结果，进程内缓存；首次调用会创建一次解码器，建议在 IO 线程调用 |

所有方法都允许在任意线程调用；Rust 内部只做入队/转发，不做阻塞操作。

## 3. 回调（Rust → Kotlin，`com.rusttunnel.controller.NativeEvents` 的静态方法）

Rust 在 `nativeStart` 时缓存 `JavaVM` + 全局引用，回调都在 Rust 的引擎线程上触发；
Kotlin 侧必须自己 `runOnUiThread`。

| 方法 | 说明 |
|---|---|
| `onState(json: String)` | 控制通道/会话状态变化（结构见 §5），节流后可每秒多次 |
| `onFrameInfo(width: Int, height: Int, display: Int)` | 远端画面逻辑尺寸变化（用于把触摸坐标映射到远端像素） |
| `onDisplays(json: String)` | 显示器列表 `[{"id":28510623,"width":3840,"height":2160,"primary":true}]`。**`id` 是平台定义的不透明值**（Windows 为 xcap 的 HMONITOR 句柄），不是 0 基下标；当前显示器必须按 `id` 精确匹配，不能假定从 0 开始 |
| `onClipboard(text: String)` | 远端剪贴板内容 |
| `onCursor(shape: Int)` | 光标形状（协议 v9 判别式：0=Arrow…）；`-1` 表示未知 |
| `onSessionEnded(reason: String)` | 会话结束原因 |
| `onError(message: String)` | 可恢复/不可恢复错误提示 |
| `onAudioPacket(seq: Long, data: ByteArray)` | 被控端转发的 Opus 编码包（48 kHz 立体声、20 ms/帧、96 kbps；约 50 次/秒）。引擎线程调用，Kotlin 只能入队，解码/播放在独立线程 |
| `onAudioStatus(available: Boolean, enabled: Boolean, reason: String?)` | 被控端音频能力/启停状态变化（`reason` 为不可用原因，可为 `null`） |

## 4. 输入编码

- 键位码表：从 `crates/client-gui/src/remote/mod.rs` 的 `keycode` 常量抽取到
  `crates/android-jni/src/keycode.rs`（Android 的 `KeyEvent.getKeyCode()` 映射到同一空间）。
- `modifiers` 位：**必须与桌面 `crates/client-gui/src/remote/mod.rs` 的 `modifier` 模块逐位一致**——
  `ALT=1<<0`、`CTRL=1<<1`、`SHIFT=1<<2`、`META=1<<3`（即 `ALT=0x01/CTRL=0x02/SHIFT=0x04/META=0x08`）。
  Kotlin 侧不需要自己拼这个位图，直接调 `nativeModifiers(metaState)`。
- 触摸 → 鼠标的**默认手势**（Kotlin 实现，坐标先换算成远端像素）：
  - 单指轻点：左键按下+抬起
  - 单指拖动：左键拖动
  - 长按：右键点击
  - 双指上下滑动：滚轮
  - 双指轻点：右键点击
  - 双指捏合：本机缩放/平移（不发给远端）

## 5. 状态 JSON（`nativeSnapshot` / `onState`）

最小字段集（后续可加，Kotlin 必须忽略未知字段）：

```json
{
  "connection": "connecting|connected|disconnected|rejected",
  "session": "none|awaiting_approval|connecting|active|ended",
  "target": "home-pc",
  "reason": null,
  "remote_width": 1920,
  "remote_height": 1080,
  "display": 28510623,
  "fps": 24,
  "target_fps": 30,
  "kbps": 2400,
  "path": "relay|direct|punch",
  "audio_available": false,
  "error": null,
  "mode": "control|view_only|file_transfer",
  "remote_dir": "/docs",
  "remote_entries": [
    {"name": "report.pdf", "path": "/docs/report.pdf", "is_dir": false, "size": 123456, "modified_ms": 1700000123456}
  ],
  "transfers": [
    {"id": 7, "name": "report.pdf", "direction": "download", "done": 1024, "total": 123456}
  ],
  "transfer_note": null,
  "sessions": [
    {
      "session_id": "abc123",
      "peer_name": "home-pc",
      "peer_client": "HOME-PC",
      "role": "controller",
      "mode": "control",
      "state": "active",
      "started_at_ms": 1766000000000,
      "latency_ms": 12,
      "transport": "direct",
      "focused": true
    }
  ]
}
```

- `remote_width/remote_height` 是**编码帧**尺寸（可能小于显示器物理像素），只用于
  contain 渲染几何；输入坐标必须按 `onDisplays` 的显示器尺寸换算（见 §6）。
- `display` 是当前显示器的不透明 id（与 `onDisplays` 同一套）。**会话初期可能是 0**
  （引擎默认值、尚未选择），Kotlin 必须以 `onDisplays` 为准，不要用不在列表里的 id 查尺寸。
- `fps` 是**实测上屏更新帧率**（本秒解码完成交给 sink 的整帧数 + 已应用补丁批数，帧/秒；
  无样本为 0），不是控制器设置的帧率上限；后者单独放在 `target_fps`（30 / 60）。工具条
  帧率选中态必须用 `target_fps` 同步，不能用会在每一秒跳动的实测 `fps`。
- `mode`：当前会话模式 `control|view_only|file_transfer`，与 `nativeConnect` 的
  `mode`（0/1/2）对应；**无活跃会话时为 `null`**。会话模式以本字段为准，不要按用户最后
  一次选择的模式在本地猜。
- `remote_dir`：文件浏览器当前虚拟路径（`/` 分隔；默认空串 = 尚未浏览）。由
  `nativeListDir` 发起后随 `onState` 更新。
- `remote_entries`：当前目录项数组（无目录数据时为空数组 `[]`），每项
  `{"name": String, "path": String, "is_dir": bool, "size": u64, "modified_ms": u64}`。
  `path` 是相对共享根的虚拟路径（已含目录前缀）；目录项 `is_dir == true` 且 `size == 0`；
  `size` 单位字节；`modified_ms` 是毫秒时间戳（取不到为 0）。
- `transfers`：在途/刚结束的传输进度数组（通常 0 或 1 项），每项
  `{"id": Long, "name": String, "direction": "download|upload", "done": u64, "total": u64}`。
  `done` / `total` 单位字节，`total == 0` 表示总大小未知；`id` 传给 `nativeCancelTransfer`。
- `transfer_note`：最近一次传输结果提示（`String`：成功时的本地落盘路径 / 远端路径，或
  失败原因）；无提示时为 `null`。
- `sessions`：**全部活动会话摘要**数组（多开；无会话时为空数组 `[]`），按 `started_at_ms`
  升序。每项 `{"session_id": String, "peer_name": String, "peer_client": String,
  "role": "controller"|"controlled", "mode": "control"|"view_only"|"file_transfer",
  "state": "negotiating"|"connecting"|"active"|"ended", "started_at_ms": u64,
  "latency_ms": u32|null, "transport": "direct"|"relay"|"punch"|null, "focused": bool}`。
  `focused == true` 的那一条就是当前焦点会话；顶层 `session` / `target` / `mode` /
  `session_id` / `remote_dir` / `transfers` 等会话级字段与读数仍全部指向焦点会话。
  `peer_client` 是发起连接时用的目标客户端名（被控会话为空串）；`latency_ms` /
  `transport` 无样本或数据面未建立时为 `null`。
- 多开：`nativeConnect` 不再中止已有会话（可同时连多台，新会话成为焦点）；切焦点用
  `nativeFocusSession`，只断某一条用 `nativeAbortSession`。画面只有焦点会话上屏，其余会话
  的帧只消费解码缓冲、不上屏不回调。

## 5.1 音频（控制器播放被控端声音）

- 传输：被控端 Windows WASAPI loopback → Opus（48 kHz / 立体声 / 20 ms / 96 kbps）→ `Lane::Audio`；
  控制器引擎经 `AudioSink::on_packet` 交给 Android 的 `AndroidAudioSink`（`crates/android-jni/src/audio.rs`），
  再以 `onAudioPacket(seq, data)` 回调 Kotlin。
- 解码与播放（Kotlin `audio/RemoteAudioPlayer.kt`）：`MediaCodec("audio/opus")`（配置 csd-0 =
  最小 OpusHead）→ PCM → `AudioTrack`（USAGE_MEDIA / MUSIC、80 ms 缓冲、`WRITE_BLOCKING`）。
  `onAudioPacket` 只入队；播放线程起播前预缓冲 3 包（≤60 ms），队列上限 80 包（1.6 s，超出丢最旧），
  1.5 s 无新包自动释放解码器与 AudioTrack。
- 启停：`ControllerConfig::with_audio_sink` 注入后引擎默认自动请求转发声音（会话收到
  `AudioStatus{available:true}` 即发 `SetAudioEnabled{true}`）；用户开关走 `nativeSetAudioEnabled`，
  走引擎 `RemoteManager::set_audio_enabled`（同时写偏好位，下一会话沿用）。本地静音还会立即
  `RemoteAudioPlayer.stop()` 丢弃已缓冲包。
- 多开收敛：引擎的 `AudioSink` 是全局的，多开时只有**焦点会话**出声。Kotlin 在焦点变化时
  （`HostController.onState`）用 `nativeSetAudioEnabledFor` 把 `sessions` 里其余会话逐一静音，再用
  `nativeSetAudioEnabled(_soundEnabled)` 按用户当前开关恢复新焦点；切焦点时同时停播旧缓冲。
- 状态：`audio_available` 仍在状态 JSON（§5）里，工具栏「声音」按钮在不可用时置灰；统计卡片
  「音频」显示 不可用 / 播放中 / 已静音。日志标签 `rt_audio`（每 2 s：解码帧数、输出字节、队列深度、
  欠载、累计收/丢包、PCM RMS dBFS、AudioTrack 状态）。

## 6. 渲染

- Rust 的 `FrameSink::on_frame` 在 VP9 会话里拿到整帧 RGBA8；在 H.264/H.265 回退通路里拿到
  **紧包 NV12**（`DecodedFrame::nv12`，Y `w*h` + 交织 UV `w*h/2`）；在 H.264/H.265 默认的
  **Surface 零拷贝通路**里拿到不带像素的**占位帧**（`DecodedFrame::is_surface_frame()`，
  像素已由解码器直接写入原生侧创建的 `SurfaceTexture`，`SurfaceTexture` 由渲染线程
  创建/消费/释放，Kotlin 无需改动，`SurfaceHolder.Callback` 契约不变）。
- Rust 用 EGL + GLES 直接渲染到 `nativeSetSurface` 给的 `ANativeWindow`：
  - EGL 上下文**优先 GLES3**（`EGL_OPENGL_ES3_BIT`），失败回退 GLES2 并记日志；
    NV12 平面纹理（`GL_R8` / `GL_RG8`）只在 GLES3 下可用，GLES2 时 NV12 帧会被跳过。
  - 创建 EGLDisplay/EGLContext/EGLSurface（`eglCreateWindowSurface`）。
  - RGBA：每帧 `glTexSubImage2D` 上传，绘制全屏矩形，`eglSwapBuffers`。
  - NV12：维护一张持久合成缓冲（Y + UV 两张平面纹理，尺寸 = 远端编码尺寸）；整帧替换全部
    内容，着色器按 BT.709 limited 转 RGB 后上屏。
  - 等比 contain 适配；尺寸变化时 `eglMakeCurrent` 不变、重建纹理。
  - `nativeSetSurface(null)` 时销毁 EGLSurface；新 surface 到来时重建。
- 渲染线程由 Rust 拥有（持有一个专用线程 + `EGL_NO_CONTEXT` 初始化的主线程无关上下文）；
  `on_frame` / `on_patch` 只把消息投进**同一条有界 FIFO**（整帧容量 16、补丁容量 32，
  满则丢最旧；控制消息永不淘汰），**绝不阻塞引擎**。
- 触摸映射分两步：先用 `onFrameInfo` 的尺寸 + SurfaceView 的显示矩形算 contain 画面内的
  **比例**，再乘 `onDisplays` 里**所选显示器的物理像素尺寸**得到 `nativeSendMouseMove` 的
  坐标。**不能用帧尺寸当输入坐标**：画质降档 / 高 DPI / 主机未开原生分辨率时帧尺寸比
  显示器小（如 1920×1080 vs 3840×2160），注入端按显示器全局坐标落点，整体会偏移。

### 6.1 脏矩形补丁（协议 v6 `RegionUpdate`）

- `FrameSink::on_patch` 收到的是**已解压**的紧包 NV12 矩形（`ScreenPatch`：`x`/`y`/`width`/
  `height` 全偶数，`nv12` 长度 `w*h*3/2`），必须**叠加在上一次 `on_frame` 的整帧之上**；
  两者经同一条 FIFO，顺序与引擎解码队列一致。
- 补丁上传：Y 平面写到 `(x, y)`、宽高 `(w, h)`、源行宽 `w`；UV 平面写到 `(x/2, y/2)`、
  目标宽高 `(w/2, h/2)`、源行宽仍是 `w` 字节（交织 `U,V` 对）。
- 没有基底帧、目标尺寸不符或几何非法时**整批丢弃**并记 warning（引擎侧会在尺寸不符时
  请求关键帧，下一个整帧自愈）；空矩形 = 保活，不重绘。

## 7. M1b（后续工作）

- 渲染侧的 NV12 着色器与脏矩形补丁合成**已完成**（见 §6.1）。
- 仍待接线：
  - `MediaCodec` 硬件解码 `VideoDecoderApi` 实现（H.264/H.265 → NV12），经
    `ControllerConfig::with_h264_decoder` / `with_h265_decoder` / `with_prefer_h265`
    注入（`crates/controller-core` 已支持）；
  - Kotlin 侧画质/编码偏好开关。
- 音频 `AudioSink`（AAudio + Opus）仍未实现。

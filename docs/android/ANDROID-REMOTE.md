# Android 平板远程控制器（控制端 / 真机测试）

> 目标：把 Android 平板作为 **rust-tunnel 远程控制端**，连接服务端后控制内网里的
> Windows GUI 客户端。平板**只控制、不被控**（不开放任何本机被控端口）。
>
> **线上协议不变**：数据面 `SESSION_PROTO_VERSION = 12`，与桌面端同版本；控制通道
> `protocol_version = 2`。Android 侧没有修改 `crates/remote`，因此 Windows 被控端
> 不需要为 Android 端做任何协议升级，但数据面要求两端同为 **v12**（Windows 客户端
> 0.24.0 及以上）。
>
> 已验证设备：小米平板 9 Pro Max（M367FC），Android 17 / SDK 37，2272×3408 @ 400 dpi，
> arm64，无线 ADB。被控端：Windows（示例 hostname `HOME-PC`），GUI 客户端
> `allow_remote = Auto`。
>
> **验证状态（2026-12-13）**：控制器代码、构建脚本与测试脚本已就绪；本文档中的真机
> 性能数字留空，待按 §5 测试矩阵在目标平板上实测后补充。

## 1. 组成

| 层 | 位置 | 职责 |
|---|---|---|
| Kotlin / Compose UI | `android/app`（包名 `com.rusttunnel.controller`） | 设备列表、配置、会话页、输入手势、工具条 |
| JNI 桥 + 渲染 | `crates/android-jni`（`libandroid_jni.so`） | JNI 方法、EGL/GLES 渲染线程、NV12 补丁合成、键码映射、状态 JSON |
| 无头控制器宿主 | `crates/controller-core` | 控制通道重连、远程控制引擎、状态聚合 |
| 硬解 | `crates/android-video` | MediaCodec `video/avc` / `video/hevc` → 紧包 NV12 |

- 两侧唯一接口真源：`android/JNI_CONTRACT.md`。任何签名改动都要同步 Kotlin、Rust 与契约。
- 渲染由 Rust 持有专用 EGL/GLES 线程；Kotlin 只负责 `SurfaceView` 生命周期与触摸坐标换算。
- VP9 走软件解码（默认回退路径）；H.264 / H.265 在本机 MediaCodec **创建式探测**成功时
  才向被控端声明，协商顺序 `H.265 → H.264 → VP9`。

## 2. 环境与构建

### 2.1 工具链

本机（Windows + Git Bash）默认目录布局（与 `scripts/build-android-apk.sh` 一致，可覆盖）：

| 变量 | 默认值 |
|---|---|
| `JAVA_HOME` | `/c/Android/jdk17`（JDK 17） |
| `ANDROID_HOME` / `ANDROID_SDK_ROOT` | `/c/Android/Sdk` |
| `ANDROID_NDK_HOME` | `/c/Android/Sdk/ndk/29.0.14206865` |

Gradle 工程：wrapper 8.11.1、AGP 8.10.1、Kotlin 2.1.20、`compileSdk = 36`、
`targetSdk = 36`、`minSdk = 26`、`abiFilters = arm64-v8a, x86_64`。

前置（缺一不可）：

- `cargo-ndk`：`cargo install cargo-ndk`
- Rust targets：`rustup target add aarch64-linux-android x86_64-linux-android`
- `rustup component add llvm-tools`（libvpx 的 build.rs 用 `llvm-nm` / `llvm-objcopy`）
- 构建机上的 `git` / `make` / `perl`；x86_64 目标另需 `nasm` 或 `yasm`
  （libvpx 的 x86 汇编是 NASM 语法；只编 arm64 也建议先装好，避免默认双 ABI 构建失败）
- NDK / 工程路径不要含空格

### 2.2 构建 APK

```bash
# 真机性能测试推荐：Rust 用 release，Gradle 仍打 debug 签名包（可直接 adb install -r）
PROFILE=release GRADLE_TASK=assembleDebug bash scripts/build-android-apk.sh
```

流程：`cargo ndk` 交叉编译 `crates/android-jni` → 把 `libandroid_jni.so` 复制到
`android/app/src/main/jniLibs/<abi>/` → `./gradlew assembleDebug`。

- 默认（`PROFILE=debug`）产物：`android/app/build/outputs/apk/debug/app-debug.apk`。
- **首次构建很慢**：`libvpx` 没有 Android 预编译包，会从源码构建（vendored v1.16.0）。
  之后走 Cargo 缓存。
- `SKIP_NATIVE=1`：跳过 cargo-ndk，直接复用 `jniLibs/` 里已有的 `.so`，只跑 Gradle
  （改 Kotlin/UI 时最快）。
- `STRIP=0`：保留原生符号（需要 `llvm-addr2line` 定位原生崩溃时用）；默认 `STRIP=1`
  会把 `.so` 从 ~105 MB 裁到 ~19 MB。
- 只编某个 ABI / 只编 Rust：见 `scripts/build-android-libvpx.sh` 的用法。

产物体积异常或原生库看起来是旧版本时，先确认 APK 里确实有当前 ABI 的库：

```bash
unzip -l android/app/build/outputs/apk/debug/app-debug.apk | grep lib/arm64-v8a/libandroid_jni.so
```

### 2.3 无线 ADB 配对 / 连接

Android 11+ 的「开发者选项 → 无线调试」会分别给出**配对端口**与**连接端口**，两者不同：

```bash
# 1) 首次配对（平板端会弹配对码）
adb pair 192.168.1.50:37123
# 也可一次给全：adb pair 192.168.1.50:37123 123456

# 2) 配对成功后连接（端口是无线调试页面的「IP 地址和端口」）
adb connect 192.168.1.50:5555
adb devices -l
```

- 之后重启 adb 服务通常只需 `adb connect`，不需要重新配对。
- 设备可能以 **mDNS serial** 出现（如 `adb-<序列号>-<随机串>._adb-tls-connect._tcp`），
  也可能以 `IP:port` 出现。多设备时用 `SERIAL=` 显式指定，例如：

```bash
SERIAL=adb-XXXXXX-YYYYYY._adb-tls-connect._tcp bash scripts/android-adb-test.sh logcat 200
```

- Windows 上 mDNS 发现不一定可用；直接用 `IP:port` 最稳。
- 平板与电脑必须在同一局域网；VPN / 代理 / 访客网络常导致 ADB 掉线。

## 3. 使用

### 3.1 配置页

| 字段 | 说明 |
|---|---|
| 服务器地址 | `host:port`，服务端控制通道端口（示例 `192.168.1.10:3000`，以服务端实际监听为准） |
| 客户端 token | 服务端 Web 管理里的 `client_token` / 接入口令 |
| 客户端名 | **每台平板必须唯一**。服务端按客户端名唯一标识，同名客户端会互相踢下线 |
| 使用 TLS | 默认开启；控制通道加密 |
| 不安全模式 | 默认开启，接受自签名证书（服务端默认自签，建议保持开启） |
| 启动时自动启动 | 默认开启（`Prefs.autoStart`）。配置齐全时冷启动自动拉起宿主 |

宿主运行中，服务器 / token / 客户端名 / TLS 字段会锁定；要修改先「停止宿主」。
底部「启动宿主 / 停止宿主」控制进程级控制通道；旋转屏幕、切前后台都不会重建宿主
（句柄挂在 `Application` 上）。

### 3.2 自动启动行为

- App **冷启动**时，若配置完整且 `autoStart = true`，会在 IO 线程自动启动宿主并注册到
  服务端（`HostController.autoStartIfConfigured`）。
- 用户在配置页**手动停止**后，本次进程内不再自动拉起（`suppressAutoStart`），需要手动点
  「启动宿主」。
- 自动启动**只拉起宿主，不自动连接任何被控设备**；连接仍由用户在设备列表里点选。
- 宿主运行在应用进程内（没有前台服务）。长时间无人值守时，系统的极端省电策略可能回收
  进程；长稳测试建议保持前台，或把 App 加入电池优化白名单。

### 3.3 设备列表与连接

- 顶部渐变主卡是控制通道状态的唯一出口（`connecting` / `connected` / 失败原因），同时显示
  服务器地址与本机客户端名摘要；宽屏下左侧为导航栏 + 设备列表，右侧为选中设备详情，
  紧凑屏为单页流（顶部品牌栏右侧进入刷新 / 设置）。
- 「在线设备」列表来自服务端推送；每项显示平台图标、展示名、平台胶囊与显示器数。
- 点一项发起会话：被控端默认会弹「远程接入请求」，**需要被控端用户点「允许」**；
  等待确认 / 建立数据面期间设备页整体切换为进度视图（目标名 + 状态 + 取消连接）。
- 被控端必须：已上线、在「远程」里打开「允许被远程控制」、与你连同一台服务端。
- 服务端未启用 远程接入会合/中继时，列表会一直为空（界面会提示 capability 为 false）。
- 数据面路径自动选择：打洞（`punch`）→ 直连（`direct`）→ 中继（`relay`），状态栏与统计
  卡片会如实显示。

### 3.4 会话页控制条

顶部状态胶囊：断开按钮、目标名、路径 / fps / 延迟与记录标识。底部浮动控制坞（6 秒无操作
自动隐藏，点屏幕上/下边缘或「工具栏」小胶囊唤出；宽屏单行，紧凑屏两行）：

| 控件 | 行为 |
|---|---|
| 输入模式 | 触控 / 触控板 / 锁定（分段控件，立即生效并持久化） |
| 画质 | 流畅 / 均衡 / 高清（`nativeSetQuality` 0=Balanced、1=Smooth、2=Hd；宽屏直接显示，紧凑屏收进「画面」菜单） |
| 帧率 | 30 / 60 fps（`nativeSetFrameRate`，被控端在线重配置，不重建编码器；同上） |
| 显示器 | 下拉选择（多显示器时；紧凑屏同样收进「画面」菜单） |
| 键盘 | 显示 / 隐藏软键盘（被控端输入法模式：平板输入法只逐字出英文字符，按原始按键发给远端，由被控端输入法组合上屏） |
| 剪贴板 | 下拉菜单：发送本机剪贴板到远端 / 拉取远端剪贴板到本机；后半段是编辑快捷键——粘贴到远端（先同步本机剪贴板再发 ⌘/Ctrl+V）、复制远端所选（发 ⌘/Ctrl+C 并拉取远端剪贴板到本机）、全选（⌘/Ctrl+A）、撤销（⌘/Ctrl+Z）、切换大小写（Caps Lock）。快捷键按被控端平台自动选 ⌘（macOS）或 Ctrl（Windows/Linux） |
| 锁屏 | 锁定远端屏幕（需二次确认；GUI 被控端锁屏后可能无法继续采集画面） |
| 统计 | 开合统计 HUD（首屏延迟 / 实测帧率 / 码率三块指标砖 + 右对齐摘要行，可展开链路 / 被控端 / 解码详细遥测）；实测帧率 = 本秒解出的整帧 + 已应用补丁批，不是工具条设置的帧率上限（上限显示在「本端 / 解码」的「帧率上限」行） |
| 更多 | 输入灵敏度（0.7× / 1.0× / 1.4×）、重置缩放（缩放 > 100% 时可点）、性能记录（每秒写一行 CSV 到应用外部私有目录，见 §5.4）、操作手势说明 |

统计 HUD（右上角玻璃卡片，点标题栏折叠 / 展开）：头部图标 + 记录中徽标 + 会话时长；
首屏三块指标砖为延迟（<60 ms 绿 / <150 ms 琥珀 / 其余红）、实测帧率、码率；下方摘要
行对齐展示路径、编码（vp9/h264/h265）、画面尺寸（编码帧）、显示器（编号 / 总数 / 物理
尺寸 / 缩放）、输入模式、光标形状、音频能力。「展开详细遥测」在卡片内滚动展开三组
面板（每行两对标签-值）：链路（延迟 / 抖动 / 解码 / 端到端 / 上屏 / 丢帧 / 收包 / 补丁 /
积压 / 重传 / 乱序）、被控端（采集 / 编码器 / GPU 采集与编码 / 原生分辨率 / 耗时 / 帧率 /
码率 / 关键帧 / 变化面积 / 补丁模式 / 队列）、本端·解码（解码后端 / 硬件解码 / 编码帧 /
显示尺寸 / 缩放 / 输入 / 光标 / 音频）。矮屏下内容区按视口高度限高滚动，不遮住底部
控制坞。**「画面」与「显示器尺寸」不同时**说明主机把画面压缩编码了（画质降档 / 高
DPI / 未开原生分辨率），此时触摸坐标仍按显示器尺寸换算，落点不会偏移。

会话内确认弹窗（断开 / 锁定远端屏幕）与手势说明统一使用 `RtDialog`：24dp 圆角、
图标砖 + 标题、正文弱色，按钮右对齐（「取消」在左、危险操作主按钮用错误色在右）；
手势说明在弹窗内限高滚动，以分组小标题 + 圆点列出。

### 3.5 输入模式与手势

输入模式持久化在 `Prefs.inputMode`（`touch` / `trackpad` / `lock`，默认 `touch`）。
触控板/锁定的灵敏度 `Prefs.trackpadSensitivity`（0.5–2.5，默认 1.0）。

**触控（Touch，默认）**

| 手势 | 远端动作 |
|---|---|
| 单指点按 | 左键点按 |
| 单指拖动 | 左键拖动 |
| 长按 | 右键点按 |
| 双指上下滑 | 滚轮 |
| 双指轻点 | 右键点按 |
| 双指捏合 | **本机**缩放 / 平移（不发给远端） |

**触控板（Trackpad）**：整屏作为相对触控板；物理鼠标仍按绝对位置工作。

| 手势 | 远端动作 |
|---|---|
| 单指拖动 | 移动虚拟光标 |
| 单指点按 | 左键 |
| 长按 | 右键 |
| 双指点按 | 右键 |
| 双指拖动 | 滚轮 |
| 三指点按 | 中键 |

**指针锁定（Lock）**：外接鼠标 `requestPointerCapture()` 做相对移动；`Esc` 或工具条退出；
触摸仍按绝对位置工作。失焦 / 切页 / 会话结束会释放捕获并回收按键状态。

**物理鼠标 / 触控板**（三种模式下都可用）：

- 悬停移动（`onHoverEvent`）
- 左 / 右 / 中键：按 `event.buttonState` 逐键同步（AOSP 触控板对任意键先发
  `ACTION_DOWN`（键在 `buttonState`、`actionButton=0`）再发 `ACTION_BUTTON_PRESS`，不能把
  `ACTION_DOWN` 一律当左键，否则右键会多出一次左键）
- 竖向与横向滚轮：`onGenericMotionEvent` 的 `ACTION_SCROLL`（`AXIS_VSCROLL`/`AXIS_HSCROLL`），
  触控板来源不做黑边丢弃
- 触控板双指滑动：AOSP `TouchpadInputMapper` / `GestureConverter` 会发带
  `classification = TWO_FINGER_SWIPE` 的单指假手势（`ACTION_DOWN/MOVE/UP`，值在
  `AXIS_GESTURE_SCROLL_X/Y_DISTANCE`，显示像素、增量、已按系统自然滚动取好方向），
  在鼠标/触摸分支之前拦截并折算成整格滚轮

> 坐标按渲染画面的 contain 矩形先算**画面内比例**，再乘**所选显示器的物理像素尺寸**
> （`onDisplays` 的 width/height，即注入端使用的坐标系）。编码帧尺寸（`onFrameInfo`）只用于
> 计算 contain 几何——高 DPI、画质降档或主机未开原生分辨率时两者差一个缩放因子，混用会让
> 远端鼠标落点整体偏移。落在黑边时不发送移动。

### 3.6 物理键盘与软键盘

- **物理键盘**：会话建立后，未映射的键交还系统，已映射的键按协议键位码直通（含修饰键、
  Caps Lock 与长按自动重复）。中文输入由**远端输入法**完成，平板只负责按键。
- **软键盘（被控端输入法）**：`RemoteTextInputView` 用明文密码变体
  （`TYPE_TEXT_VARIATION_VISIBLE_PASSWORD`）让平板输入法关闭拼音组合与候选、逐字提交 ASCII 字符；
  这些字符按 US 布局还原成「协议键位码（+ Shift）」点按发给远端，拼音组合与候选框都在**被控端**
  画面上显示，由被控端输入法上屏（空格/数字/回车/退格同样走原始按键）。
  `setComposingText` 仍做增量转发兜底（个别输入法无视密码变体会继续组合）；非 ASCII 文本
  （输入法硬上屏的中文、emoji、粘贴）才回退到 `sendText` 的 Unicode 注入。
- 返回键永远留给系统/Compose（用于弹出断开确认）。

## 4. 已知限制

- **NumLock / PrintScreen** 没有协议键位码，无法透传。**CapsLock** 已支持：物理键盘的
  Caps 键按协议键位码 16（`keycode::CAPS_LOCK`）透传；软键盘没有 Caps 键，用工具条「剪贴板」
  菜单里的「切换大小写（Caps Lock）」项。软键盘打大写字母本身仍按 Shift + 字母组合发送。
- **Ctrl+Alt+Del** 无法注入（Windows 安全注意序列不允许普通注入）。
- 触控板 / 锁定模式的相对移动是**本机虚拟光标累加**，远端 OS 不参与指针加速曲线。
- **非 Windows 被控端未验证**（Linux / macOS 被控端尚未做真机验收）。
- **音频播放**：已支持（见 §10）；依赖设备自带 `MediaCodec("audio/opus")` 解码器（Android
  6+ 标准配置一般都有，缺失时日志 `rt_audio` 会报异常并保持静音）与 `AudioTrack` 输出。
  没有 libopus PLC：丢包/断流时靠 AudioTrack 缓冲自然抹平。
- H.265 依赖平板 MediaCodec 是否真有 HEVC 解码器；探测失败会自动回 H.264 / VP9。
- 宿主没有前台服务，极端省电策略下后台进程可能被回收。

## 5. 测试

### 5.1 测试脚本

`scripts/android-adb-test.sh` 封装了常用 adb 操作，所有针对设备的调用都自动带
`-s "$SERIAL"`。

```bash
# 一次性环境
export ADB="C:/Android/Sdk/platform-tools/adb.exe"   # 可选；不设则自动查找
export SERIAL="192.168.1.50:5555"                    # 多设备时建议显式指定

bash scripts/android-adb-test.sh connect 192.168.1.50:5555
bash scripts/android-adb-test.sh install             # 默认 app-debug.apk，-r 覆盖
bash scripts/android-adb-test.sh launch
bash scripts/android-adb-test.sh screenshot shot-01.png
bash scripts/android-adb-test.sh logcat 800
bash scripts/android-adb-test.sh stats               # → ./android-stats/*.csv
bash scripts/android-adb-test.sh meminfo
bash scripts/android-adb-test.sh gfxinfo
bash scripts/android-adb-test.sh top
bash scripts/android-adb-test.sh key HOME
bash scripts/android-adb-test.sh key KEYCODE_VOLUME_UP
bash scripts/android-adb-test.sh text "hello world"  # 空格自动转 %s，仅单行 ASCII
bash scripts/android-adb-test.sh all                 # install + launch + screenshot + logcat + stats
```

| 子命令 | 说明 |
|---|---|
| `connect [IP:PORT]` | `adb connect` 并列出设备（省略地址则只列出） |
| `install [APK]` | 安装 APK（默认 debug 产物，`-r` 覆盖） |
| `launch` / `stop` | 启动 / force-stop 应用 |
| `screenshot [OUT]` | 截图（默认 `screenshot-<时间戳>.png`） |
| `logcat [LINES]` | 过滤 `rust_tunnel` / `android_jni` / `MediaCodec` / `AndroidRuntime`（默认 400 行） |
| `stats` | 拉取性能 CSV 到 `./android-stats/` |
| `meminfo` / `gfxinfo` / `top` | 内存 / 渲染 / CPU 快照 |
| `key <KEYCODE>` / `text <STRING>` | 注入按键 / 文本 |
| `all` | 串行执行安装、启动、截图、日志、CSV |
| `help` | 打印用法 |

### 5.2 测试矩阵

| 类别 | 用例 |
|---|---|
| 输入 · 键盘 | 字母/数字/标点、Shift 组合、Ctrl/Cmd 组合、方向/Home/End、F1–F12、长按重复、中文输入法上屏 |
| 输入 · 鼠标 | 左/右/中键、触控板右键不夹杂左键、左键拖动、竖向/横向滚轮、触控板双指滑动滚动、悬停移动、光标形状跟随（I 型/手型/缩放） |
| 输入 · 坐标 | 在**非 1080p 显示器**（2K/4K）上：触摸/悬停的落点与画面内容对齐，画面四角都能点到；统计卡片「画面」≠「显示器尺寸」时仍对齐 |
| 输入 · 触控 | 单指点按/拖动、长按右键、双指滚动、双指轻点右键、双指捏合本机缩放 |
| 输入 · 触控板 | 单指移动、点按左键、长按/双指点按右键、双指拖动滚轮、三指点按中键、灵敏度 0.5/1.0/2.5 |
| 输入 · 锁定 | 外接鼠标相对移动、Esc 退出、失焦释放、触摸仍绝对 |
| 输入 · 滚轮方向 | 实体鼠标滚轮向上 → 远端内容向上滚（与 Windows 一致）；横向滚轮向右倾 → 向右滚 |
| 输入 · 软键盘 | 被控端输入法模式：按字母键 → 远端输入法出现拼音组合与候选框、空格/数字选词、退格/回车正常；切英文仍逐字上屏；非 ASCII 粘贴走文本注入 |
| 画质 | 1080p / 4K、H.264 / H.265 / VP9、30 / 60 fps、流畅/均衡/高清三档 |
| 性能 | fps、kbps、延迟（ms）、路径（direct/punch/relay）、`top` CPU、`meminfo` 内存 |
| 稳定性 | 连续 20–30 分钟、前后台切换、横竖屏、锁屏/解锁平板、断网重连、重连被控端 |

### 5.3 记录表模板

| 场景 | 路径 | 编码 | 分辨率 | fps | kbps | 延迟(ms) | 备注 |
|---|---|---|---|---|---|---|---|
| 静态桌面 | direct | h264 | 1920×1080 | 30 |  |  |  |
| 拖动窗口 | punch | h265 | 1920×1080 | 60 |  |  |  |
| 视频播放 | relay | h265 | 3840×2160 | 60 |  |  |  |
| 全屏滚动 | direct | h264 | 3840×2160 | 60 |  |  |  |
| 20 分钟长稳 |  |  |  |  |  |  |  |

> 数据来源：会话页统计卡片 + `scripts/android-adb-test.sh stats` 拉取的 CSV。
> 记录前用 `PROFILE=release` 构建，debug Rust 的帧率和延迟没有参考价值。

### 5.4 性能 CSV

会话页打开「性能记录」后，每秒写一行到：

```
/sdcard/Android/data/com.rusttunnel.controller/files/stats/session-<时间戳>.csv
```

列定义（前 8 列顺序固定，压力测试字段追加在后）：

```
timestamp_iso,fps,kbps,latency_ms,path,codec,display,input_mode,...（压测列见 StatsRecorder.kt）
```

- `timestamp_iso`：本机时间（ISO-8601）。
- `fps`：**实测上屏更新帧率**（本秒解码完成交给 sink 的整帧数 `decode_frames` + 已应用
  补丁批数 `decode_patches`，帧/秒）。控制器设置的帧率上限单独记在末尾 `target_fps`。
- `kbps`：本秒收到的画面载荷码率（全帧 + 补丁，kbps）。
- `latency_ms`：心跳 RTT（EMA 平滑），不是端到端延迟；端到端见 `e2e_ms`。
- `path`：`direct` / `punch` / `relay`。
- `codec`：`vp9` / `h264` / `h265`。
- `input_mode`：`touch` / `trackpad` / `lock`。
- 后段压测列：`decode_*` 为本端解码侧（`decode_frames` / `decode_patches` 都是每秒计数，
  `decode_dropped` 为因队列满/等 IDR 丢弃的帧数）；`host_*` 为被控端整机遥测；`encode_*`
  在被控端编码事件不可用时从 `host_*` 回退填充（Android 控制器总是走回退），`present_ms`
  为最近一帧/补丁「投递给 sink → swap 返回」耗时。

拉取：`bash scripts/android-adb-test.sh stats`（落到 `./android-stats/`），或手工
`adb pull /sdcard/Android/data/com.rusttunnel.controller/files/stats/ ./android-stats/`。

### 5.5 H.265 前提

H.265 由**控制端请求**、**被控端具备能力**共同决定（被控端不再有 `prefer_h265` 开关）：

1. **控制端请求 H.265**：桌面 GUI 在 设置 → 远程 →「画面与编码（控制端）」的
   「优先 H.265/HEVC」（或会话设置弹窗「画面」组，默认开启，下次连接生效）；
   Android 控制器侧 `prefer_h265` 默认为 `true`。只有控制端请求且本端解码器可用，
   才会在 `CodecOffer` 里声明 `h265` / `h265_444`。
2. **被控端（Windows / macOS）**具备可用的 HEVC 硬件编码器（NVENC / QSV / MF 等），
   否则自动回 H.264。无人值守实例无需配置（旧 `host.toml` 的 `prefer_h265` 已废弃）。
3. **Android 平板**有可用的 HEVC 解码器：`crates/android-video` 用
   `AMediaCodec_createDecoderByType("video/hevc")` 做**创建式探测**，能建出来才会在
   `CodecOffer` 里声明 H.265；建不出来自动回 H.264。

确认方式：会话统计卡片「编码」显示 `h265` 即生效；显示 `h264` / `vp9` 说明有一端不满足。

## 6. 排障

### 6.1 原生库未加载

配置页出现红色「原生库未加载」卡片，或 logcat 里有 `UnsatisfiedLinkError`：

1. 确认 APK 里有对应 ABI 的库（见 §2.2 的 `unzip -l`）。设备是 arm64，必须有
   `lib/arm64-v8a/libandroid_jni.so`。
2. 用 `scripts/build-android-apk.sh` 正常构建，而不是只跑 `SKIP_NATIVE=1`（后者要求
   `jniLibs/` 里已经有 `.so`）。
3. 看具体原因：

```bash
bash scripts/android-adb-test.sh logcat 800
adb logcat -d | grep -iE 'android_jni|UnsatisfiedLink|dlopen'
```

### 6.2 无线 ADB 断连

```bash
adb devices -l          # 看 offline / unauthorized
adb kill-server && adb start-server
adb connect <IP:5555>
```

- 平板与电脑需同一局域网；VPN / 代理 / 访客网络会导致掉线。
- 首次连接要 `adb pair`，日常重连只需 `adb connect`；配对端口与连接端口不同。
- 多设备时脚本自动取第一个 `device`，不确定就用 `SERIAL=` 指定。

### 6.3 App 闪退 / 异常

```bash
# 脚本已过滤 Rust 与 AndroidRuntime 关键字
bash scripts/android-adb-test.sh logcat 1000

# 只看崩溃栈
adb logcat -d -v time | grep -A 40 'FATAL EXCEPTION'
```

- Rust 侧日志 tag 为 `rust_tunnel`（经 logcat writer 输出），可看到控制通道、协商、
  MediaCodec 探测结果。
- 原生崩溃定位：用 `STRIP=0` 重新构建，再用 NDK 的 `llvm-addr2line` 解析地址。

### 6.4 性能 CSV 拉不到

- 先确认会话页「性能记录」已打开，并跑了几秒。
- 远端目录：`adb shell ls -1 /sdcard/Android/data/com.rusttunnel.controller/files/stats`。
- 拉取：`bash scripts/android-adb-test.sh stats`；目录落到本机 `./android-stats/`。
- 若目录为空，多为未开启记录或会话尚未进入 `active`。

## 7. 2026-12-13 真机测试记录

设备：小米平板 9 Pro Max（M367FC，Android 17 / SDK 37，2272×3408@400dpi，arm64）；
被控端：Windows 11 + RTX 5070 Ti（GUI 0.27.0，`allow_remote=true`，接入确认=自动接受）；
服务端：`www.gaojun.top:8080`；数据面：**局域网直连（Direct）**。

### 7.1 实测性能（1920×1080，H.264 4:2:0，30 fps）

性能 CSV 连续 10 秒：

```text
timestamp_iso,fps,kbps,latency_ms,path,codec,display,input_mode
2026-12-13T13:09:25.612Z,30,6343,9,direct,h264,0,touch
2026-12-13T13:09:26.615Z,30,5940,8,direct,h264,0,touch
2026-12-13T13:09:27.617Z,30,5737,12,direct,h264,0,touch
2026-12-13T13:09:28.619Z,30,6699,11,direct,h264,0,touch
2026-12-13T13:09:29.620Z,30,6000,10,direct,h264,0,touch
2026-12-13T13:09:30.622Z,30,6399,9,direct,h264,0,touch
2026-12-13T13:09:31.624Z,30,6061,8,direct,h264,0,touch
2026-12-13T13:09:32.625Z,30,5932,7,direct,h264,0,touch
2026-12-13T13:09:33.627Z,30,5887,6,direct,h264,0,touch
2026-12-13T13:09:34.629Z,30,5755,7,direct,h264,0,touch
```

> 注：此次历史记录的 `fps` 列仍为控制器设定的帧率上限（30）；现行版本该列改为实测上屏
> 更新帧率，设定上限移到 `target_fps` 列。

结论：30 fps 稳定，5.7–6.7 Mbps，端到端 6–12 ms；主机侧 `encode_width=1920`、
`encode_ms≈4`、出站队列深度 0。

### 7.2 输入验证

- 鼠标/触摸点击：在平板点远端 GUI 的「远程」标签，画面从「日志」切到「远程」，
  说明坐标映射与左键注入正确。
- 物理键盘：`adb shell input keyevent H E L L O` 打进了远端记事本的「另存为」
  文件名框（`hello.txt`），随后 `KEYCODE_ESCAPE` 取消；字母/符号/Esc 通路有效。
- **Win/Meta 键被 Android 系统消费**（会打开平板应用抽屉，不会转发到远端）；
  NumLock / PrintScreen / Ctrl+Alt+Del 同样无法透传（见 §4）。
- 触控板/锁定模式的控制条已就位；由于测试中会话被网络波动打断，物理触控板的
  悬停/左右中键/滚轮仍建议按 §5.2 手工过一遍。

### 7.3 稳定性问题与结论

1. **4K 原生分辨率会把平板解码压垮**：控制端选「原生」画质档且被控端允许
   （`remote_allow_native_resolution=true`）时编码 3840×2160，平板 MediaCodec
   `decode_ms≈45`、出站队列满，主机 5 秒收不到会话 ack 后主动结束
   （`对端心跳超时 last_ack_ms≈5s`）。被控端关掉 `remote_allow_native_resolution`
   （或控制端不选「原生」档）回到 1920×1080 后恢复稳定。
   **Android 控制器建议固定 1080p**；不要在平板会话里开原生 4K。
2. **App 切后台会结束会话**：按 Meta 键打开平板应用抽屉后，控制器侧 ack 停止，
   主机 5 秒后结束会话。使用时应保持会话页在前台。
3. **控制通道会随平板 Wi-Fi 漫游断开**：平板和 PC 虽连同一个 SSID，但 BSSID
   不同（mesh 两个节点）；平板的控制通道 TCP 会间歇断开，主机侧表现为会话 ack
   超时。建议把平板固定到 PC 所在 AP、关闭路由器的 AP/客户端隔离，或把 PC 接网线。
4. **会合服务 登记缺失**：曾出现控制器 `PunchHoleRequest` 被服务端以 `IdNotExist`
   拒绝（主机在 会合服务 的对端表里不存在），打洞和中继都失败。在服务端 远程控制页面
   关闭再重开（重启 会合服务）后恢复。若再次出现，先查服务端 远程接入 在线列表里
   是否能看到主机 ID。
5. **aTrust 会单向阻断入站**：本机卸载 Sangfor aTrust 前，PC→平板 ping 通、平板→PC
   TCP 超时；卸载后平板→PC TCP 直连恢复。若重装/策略变化，优先检查 aTrust 过滤驱动
   （可能需要重启彻底卸载）。

### 7.4 本次根据测试做的 UI 调整

- 控制条最大宽度 1000dp → **1340dp**，1363dp 平板上「锁屏/统计/重置缩放/更多」
  不再被裁掉（实测 1340dp 时最后一项「更多」右边缘 3216px，屏幕宽 3408px，仍有余量）。
- 统计卡片最大宽度 **380dp**，不再横跨整屏遮挡远端画面。
- 工具栏自动隐藏 4s → **6s**，减少测试/操作时误隐藏。

## 8. 2026-12-16 切窗口卡顿排查与优化（4K60，最小化/最大化浏览器）

场景：4K60（H.265 / NVENC，`quality=2` 原生分辨率），Windows 桌面用 Edge 最大化显示 4K 动画页
（`anim120.html`），每 2.0 s 最大化 / 1.3 s 最小化循环 30 s，双端日志：被控端逐帧
`latency: controlled` / `controlled_wire`（`.tmp-host/local/instance.log`），控制器
`latency: controller*`（logcat `rust-tunnel`）。被控端为无头实例（`--instance`，`host.toml`
`latency_log=true`），路径 relay（本机中继）。

### 8.1 瓶颈定位（改前基线）

- 稳态 4K60 动画本身没问题：60 fps、10–16 Mbps、解码 8–9 ms/帧、e2e p50 ~34 ms、0 丢帧。
- 问题只在**窗口切换瞬间**：整屏重绘在 QP 地板（20）下连出 5–10 帧 80–120 KB 的 P 帧
  （44–48 Mbps 瞬时突发，最小化时 ~1 MB / 190 ms），超过链路排水（实测 ~13–25 Mbps）→
  被控端 `write_us` 阻塞 30–70 ms、中继/无线里堆 150–500 ms → 平板 `DecodeQueue(8)` 整队溢出
  （`controller_drop reason=queue_full flushed=8`）→ 参考链断 → 等 IDR。
- 等待被**关键帧去重窗口**放大：被控端 `KEYFRAME_DEDUP_WINDOW=1200 ms` 把丢帧后的请求以
  `since_written_ms=Some(345..818)` 连续吸收（那张 IDR 是丢帧**之前**写出的），IDR 要
  1.4–1.6 s 才到 → 用户看到每次切窗口**冻结 1.4–1.6 s**（基线 8 次事件中 4 次 >1.3 s，
  总计丢 308 帧）。

### 8.2 优化

1. `KEYFRAME_DEDUP_WINDOW` 1200 → **200 ms**（`crates/remote/src/controlled.rs`）：只吸收与刚写出
   IDR 抢跑的重复请求；在途 IDR 仍由 `IdrTracker::in_flight` 精确覆盖；IDR 风暴交给控制器侧
   `KeyframeGate` 的指数退避（400→2400 ms）。
2. 编码前**链路预算令牌桶** `EncodeBudget`（`controlled.rs`，50 ms 突发额度；关键帧/强制帧不设限）：
   预算为负时跳过可选帧（不编码，不破坏参考链）；预算速率 `RateController::link_budget_kbps()`
   = 上次活跃交付峰值 × 1.25，钳在 4–24 Mbps（`qos.rs`）。
3. 「安静 → 活跃」的突发封顶从**只压一帧**改为持续 `ACTIVE_BURST_WINDOW = 700 ms`
   （`qos.rs`，只钳生效码率/关键帧码率，不改 AIMD 状态）。

### 8.3 复测（同一场景，30 s，三轮）

| 轮次 | 丢帧总数 | queue_full 事件 | 冻结时长 ms | e2e 中位/最大 | 活跃秒 收 fps |
|---|---|---|---|---|---|
| 基线（改前） | 308 | 8 | 127,129,144,**1375,1416,1428,1603,1603** | 56 / 150 ms | 42.2 |
| 迭代 1（去重 200ms + 突发封顶 700ms） | 180 | 14 | 133…231（14 次），起点 571 | 30 / 216 ms | 42.5 |
| **迭代 2（+ 链路预算令牌桶）** | **1** | **1**（建连瞬间，64 ms） | — | **35 / 161 ms** | 39.7 |
| 迭代 2 复测 | **0** | **0** | — | 27 / 113 ms | 39.4 |

- 稳态 4K60 全屏动画 30 s：56–59 fps、11–13 Mbps、e2e p50 ~29 ms、33 s 内仅 1 次 212 ms 抖断。
- 4K60 全屏**高熵视频**（4K120 片源降 60 帧）：受链路 ~21–24 Mbps 排水限制，预算内约
  19 fps、e2e 56–170 ms、0 丢帧——这是 QP 地板 20 下 4K60 视频需要 ~48 Mbps 的物理限制，
  不属于本次切窗口问题；要 60 fps 需放宽 QP 或提高预算上限（当前封顶 24 Mbps）。
- 已知未改：补丁模式在动画静默期进入、窗口还原时以 `no_patches` 退出并把重入冷却翻到
  20 s（静止桌面在冷却期内退回 15 fps 整帧保活，约 1–2 Mbps）；不影响流畅度，留作后续。

## 9. 2026-12-16 第二轮：P0/P1 优化（迟到帧跳过呈现、自适应 QP、即时 QoS 反馈、上屏埋点）

同 §8 场景（4K60 H.265 / NVENC，平板 M367FC，路径 Relay，无头被控实例 `--instance`）。

### 9.1 改动

**P0-1 解码队列积压只解码不上屏**
- `DECODE_QUEUE` 8 → **24**（60 fps 下 400 ms 传输突发吸收；`controller.rs`）。
- 新增 `FrameSink::on_frame_stale`（`screen.rs`，默认退化为 `on_frame`）：解码队列积压 ≥2 帧
  （`STALE_SKIP_BACKLOG`）时，迟到帧仍**照常解码**（H.264/H.265 线性参考链不能跳过解码），
  但不再上屏；有补丁排队时仍照常呈现。
- 安卓 `AndroidFrameSink::on_frame_stale` → `RenderHandle::push_frame_stale`：Surface 帧以
  `RenderMsg::SurfaceFrame { fresh: false }` 投递，渲染线程 `updateTexImage` 后归还渲染信用
  但不 draw/swap（不推进 `current_gen`，后续补丁基底校验自然失配丢弃）；CPU 整帧直接丢弃。

**P0-2 写任务音频积压裁剪**
- 写任务 `writer_loop` 的 audio 分支在队列积压 ≥4 包（`AUDIO_STALE_BACKLOG`，≥80 ms）时只写
  最新一包、丢弃更旧的包（播放侧 Opus PLC 抹平）；≤3 包时照常按序写。单条字节流分帧不能
  真正插队（整帧字节必须连续），这一步把大画面帧占住写任务后的音频延迟上界从 160 ms 降到
  ≤20 ms + 单帧写时间，且不累积陈旧语音。

**P0-3 高熵 4K60 自适应 QP + 链路预算上调**
- NVENC `AdaptiveQp`（`win-video/src/nvenc/encoder.rs`）：每 `fps/4` 帧窗口比较「实际帧均字节
  vs 目标均值码率每帧预算（`vbr_average(peak)/8/fps`）」：>1.25× 则 QP 上限 +3（封顶 40），
  <0.6× 则 -2（回到 `crate::max_qp()` 地板 20），中间带不动；经 `nvEncReconfigureEncoder`
  在线生效（不重建、不插 IDR），失败回滚旧配置。
- `LINK_BUDGET_MAX_KBPS` 24 → **40 Mbps**（仍为 `实测交付峰值 × 1.25`，慢链路自然被压在
  25–31 Mbps，快链路不被固定 24 Mbps 天花板锁死）。

**P1-4 即时 QoS 反馈**
- 控制器主循环在视频入队前/后积压达到 4 帧（`URGENT_BACKLOG_FRAMES`）时，不等 1 s 节拍额外
  发一条 `QosFeedback`（自带当前 `backlog` 与短窗 `recv_kbps`，间隔 ≥150 ms）。被控端按每条
  反馈推进 streak，连续两条压力反馈即可在数百毫秒内触发拥塞降码率；1 s 统计/上报口径不变。

**P1-5 上屏延迟埋点**
- 安卓渲染线程在 `eglSwapBuffers` 返回后记录「投递 sink → swap 返回」耗时，
  `state_json.present_ms` → `ControllerState.presentMs` → CSV 新列 `present_ms`。

**P1-6 补丁模式冷却**
- `PatchExitReason::NoPatches` 不再参与指数退避（不改 `holdoff_backoff`），冷却固定为
  基础值 5 s（既不是旧的可翻到 20 s，也不是 0 —— 无冷却时 60 fps 下 8 个安静拍仅 ~133 ms，
  实测出现 3 秒内进入/退出 10 次、每秒 3 张 IDR 的抖动循环，见 §9.3）。

**P1-7 编码/采集 A/B**
- 新增 `RUST_TUNNEL_NVENC_MULTIPASS=0|off` 关闭 NVENC 两遍（四分之一分辨率）编码；A/B 实测
  编码耗时 6.6–6.7 ms → 5.1 ms（−1.5 ms），画质未做主观对比，默认仍保持两遍。
- 采集阶段实测 `cap_us` p50 1.5 ms / `cap_wait_us` p50 0.02 ms，不是瓶颈，未改采集节拍。

### 9.2 复测结果（30 s，除注明）

| 场景 | 指标 | 改前（§8 it2） | 本轮 |
|---|---|---|---|
| toggle 4K60（最大化/最小化浏览器） | 丢帧 | 0–1 | **0**（两次运行均 0） |
| | e2e 最大 | 113–161 ms | **74–81 ms** |
| | jitter 最大 | 59 ms | **23–52 ms** |
| 稳态动画 4K60 | fps / 丢帧 | 55–59 / 1 次 212 ms 事件 | **56.3 / 0，e2e 中位 24 最大 34 ms** |
| 4K60 高熵视频 | fps | **19**（24 Mbps 封顶跳帧） | **58–59**（25–28 Mbps，QP 20→23→26） |
| | e2e 中位/最大 | 56–170 ms | **15–20 / 60–72 ms** |
| present_ms（应用侧） | 中位/最大 | 未测 | 1–2 / 13 ms（swap 非阻塞，不含 SurfaceFlinger 合成） |

### 9.3 现场记录与遗留

- toggle 中即时反馈实际触发：日志可见 `backlog=4` 的 `QoS 调整 Hold/Decrease`，随后 1 s 内
  出现 `Decrease`（旧版只能等 1 s tick）。
- `NoPatches` 若完全不设冷却会产生百毫秒级「进入→next tick 判不适合→退出」抖动循环并
  每秒白付 3 张 IDR（首版实测），故最终为固定 5 s 冷却。
- 自适应 QP 在切窗口动画期会升到 32–40（每次 +3，回落每次 -2）：换窗口后的静止期约 1–2 s
  内回到 20；若希望桌面文字始终锐利可把 `ADAPTIVE_QP_CAP` 降到 30 左右（会牺牲高熵视频帧率）。
- 单字节流上音频/控制帧无法插进大画面帧内部（协议分帧约束），P0-2 是裁剪陈旧包而非真正
  抢占；彻底解决需要独立数据面连接或分片协议。

## 10. 2026-12-16 安卓控制端支持播放远端声音

### 10.1 通路

- **被控端（已有）**：Windows WASAPI loopback → Opus（48 kHz / 立体声 / 20 ms / 96 kbps）→
  `Lane::Audio`；由控制端 `SetAudioEnabled{true}` 驱动启停（`host.toml` 的 `audio` 必须为
  `true`，桌面 GUI 默认允许）。
- **引擎（已有，Android 接线）**：`controller-core` 的 `ControllerConfig` 新增
  `audio_sink: Option<Arc<dyn AudioSink>>` 与 `with_audio_sink`；`manager_config` 在原样透传
  `audio_sink` 的同时把 `audio_enabled` 置为「是否有播放器」——有播放器时会话收到
  `AudioStatus{available:true}` 即自动发 `SetAudioEnabled{true}`。
- **JNI（`crates/android-jni`）**：
  - 新增 `audio.rs`：`AndroidAudioSink` 实现 `AudioSink`，`on_packet` 调
    `NativeEvents.onAudioPacket(seq, byte[])`（`(J[B)V`），`on_status` 调
    `NativeEvents.onAudioStatus(available, enabled, reason)`（`(ZZLjava/lang/String;)V`）；
  - `nativeStart` 里把 `AndroidAudioSink` 注入 `ControllerConfig`；
  - 新增 `NativeBridge.nativeSetAudioEnabled(handle, enabled)`（`ControllerCommands::set_audio_enabled`）。
- **Kotlin**：
  - 新增 `audio/RemoteAudioPlayer.kt`：`MediaCodec("audio/opus")`（csd-0 = 19 字节 OpusHead，
    csd-1/2 各 8 字节零）+ `AudioTrack`（USAGE_MEDIA / MUSIC、80 ms 缓冲、`WRITE_BLOCKING`）；
    `onAudioPacket` 只入队并唤醒播放线程；起播预缓冲 3 包（≤60 ms），队列上限 80 包
    （1.6 s，超出丢最旧），停顿 ≥250 ms 重新预缓冲，1.5 s 无新包自动释放解码器与
    AudioTrack（下个包到来再启动）；`stop()` 立即清队列并让线程退出。
  - `HostController`：`soundEnabled` StateFlow（默认 `Prefs.audioEnabled = true`，与桌面
    `remote_audio_enabled` 默认一致）；`start()` 拿到句柄后立即把持久化开关同步给引擎；
    `setAudioEnabled` 写偏好 + 下发引擎 + 静音时 `RemoteAudioPlayer.stop()`；停止宿主或会话
    离开 active 时也停止播放器。
  - UI：底部工具条新增「声音 / 静音」按钮（`audio_available=false` 时置灰），统计卡片
    「音频」显示 不可用 / 播放中 / 已静音。
  - 日志标签 `rt_audio`：每 2 s 输出解码帧数、输出字节、队列深度、欠载增量、累计收/丢包、
    PCM RMS（dBFS）与 `AudioTrack.playState`。

### 10.2 真机验证（M367FC / Android 16 / SDK 37，本地中继，无头被控实例 `audio=true`）

- 被控端播放 440 Hz 测试音（`ffplay tone440.wav`），平板 4K60 会话 15 s 与 40 s 各一轮：

```text
I/rt_audio: 远端音频状态：available=true enabled=false reason=-
I/rt_audio: 远端音频状态：available=true enabled=true reason=-
I/rt_audio: Opus 解码器已启动（c2.android.opus.decoder）
I/rt_audio: 音频输出格式：48000Hz/2ch/encoding=2 track=true
I/rt_audio: 播放中：解码+100 输出+375KB 队列=0 欠载+0 累计收包=203 丢包=0 RMS=688(-33.5dBFS) state=3
...（每 2 s 一行；40 s 累计解码 2167 帧 / 0 丢包 / 0 欠载）
I/rt_audio: 音频播放线程退出（解码=2167 丢包=0 欠载=0）
```

- 50 包/s（20 ms/帧），`state=3` 即 `AudioTrack.PLAYSTATE_PLAYING`，RMS 稳定 688
  （−33.5 dBFS，对应测试音音量），解码/输出连续无欠载；会话结束后约 1.5 s 线程自行释放。
- **静音偏好路径**：把 `Prefs` 的 `audio_enabled` 置 `false` 后建会话，日志只有
  `available=true enabled=false`，被控端未出现「音频采集已启动」——静音时不下发
  `SetAudioEnabled{true}`、不采集、不占带宽。
- 说明：平板当时前台是另一个应用（ToDesk），所以没有自动点按验证工具条按钮本身；按钮接线
  经 Gradle 编译，开关逻辑与偏好/引擎下发路径分别由上述两轮日志覆盖。

## 11. 2026-12-20 4K120 极端高速画面（每帧 >50% 像素变化）测试与优化

**场景**：平板 M367FC（2272×3408@120 Hz）控制端，Windows 被控端（RTX 5070 Ti，无头 `--instance`，
H.265 / NVENC，native 3840×2160，quality=2，60 Mbps 档），路径 relay（本机服务端 + 中继）。
负载为确定性极端滚动页 `extreme_scroll.html`：每帧纵向位移 1300 px（>4K 高度的 60%），
被控端实测 `changed_permille` 608–856‰（**每帧 61%–86% 像素变化**，比 B 站首页高速滑动更极端）；
另测最大化/最小化切换与 `anim120.html`。Rust 侧用 **release**（Gradle debug 签名包），
debug Rust 的基线数据无效（首轮误用 debug APK 只有 ~7–30 fps）。

### 11.1 基线（改前）

| 场景（4K120 H.265） | 上屏 fps | 收包/解码 | 关键问题 |
|---|---|---|---|
| 极端滚动（>60%/帧变化） | 20–59，均 ~27–43 | 65–134 pkts/s，`decode_ms` 11.5–12.6 ms | 解码 12.6 ms/帧（~80 fps 能力）；积压峰值 23–35；e2e 均 124 / max 320 ms；上屏帧数远低于收包数 |
| 4K120 低熵动画 | 20–79，均 ~50 | 81 pkts/s，`decode_ms` 10–12 ms | `PresentThrottle` 在 backlog≥2 时每 4 帧才上屏一次；QoS 在 66↔120 锯齿 |
| 最大化/最小化切换 | 周期尖峰 | — | 同上，切换后 100–250 ms 延迟 |

根因（Android 侧）：
1. `crates/android-video/src/ffi.rs` 把 MediaCodec `operating-rate` 与输入 PTS 步长**写死 60 fps**；
   4K120 档位被 SoC 按 60 fps 档调度，H.265 单帧解码 p50 12.6 ms（H.264 约 9.9 ms）。
2. `crates/remote/src/controller.rs` 呈现节流阈值 `STALE_BACKLOG_MIN=2`（60 fps 的 33 ms）在 120 fps
   下只相当于 16 ms 待解队列；被控端 QoS 每秒换档造成 2–10 帧临时积压时，解码其实正常、却每 3–4 帧
   才上屏一次（上屏 22–52 fps，收包/解码 80–94 fps），并让 QoS 的实测吞吐读数偏低而继续冲高 fps。

### 11.2 改动（本端/控制器侧，4 个文件）

- `crates/remote/src/codec.rs`：`VideoDecoderApi::set_frame_rate(fps)` 默认空操作；`crates/remote/src/controller.rs`
  新增 `DecodeJob::SetFrameRate(u32)`（控制类、不入截断），`ControllerCommand::SetFrameRate` 同时投给解码任务，
  新解码器 configure 前也按当前目标帧率设置。
- `crates/android-video/src/ffi.rs` / `decoder.rs`：`MediaCodecEngine` 保存目标帧率，`operating-rate`
  按它动态填写、输入 PTS 步长 = `1_000_000 / fps`；运行中帧率变化时拆掉旧实例并让下一帧走既有
  「解码失败 → 等关键帧重建」路径用新帧率重建。
- `crates/remote/src/controller.rs`：呈现节流积压阈值只在 `target_fps > 60` 时按目标帧率折算成
  **≈80 ms 待解队列**（120 fps ≈ 10 帧，60 fps 及以下保持旧 `STALE_BACKLOG_MIN=2`）；必须用目标帧率
  而不是相邻采集时间戳差（后者受 QoS 换档抖动影响会掉到 2–3 帧）。

### 11.3 复测（release APK，10–12 s）

| 场景 | 指标 | 改前 | 改后 |
|---|---|---|---|
| 极端滚动 4K120 H.265 | 上屏 fps | 20–59（均 27–43） | **66–94**（稳态 88–94；被控 QoS 按解码占用率回落后 66–68） |
| | 收包/被控 fps | 65–134 / — | 66–95 / 59–94 |
| | `decode_ms` | 11.5–12.6 ms | **均 9.6，6–12 ms** |
| | e2e | 均 124 / max 320 ms | **均 58.8 / max 100 ms** |
| | 丢帧 / 积压峰值 | 3 次/s（max 43）/ 35 | **0 / 9** |
| | 变化面积 | 608–857‰ | 608–856‰ |
| 最大化/最小化切换（极端页） | 上屏 fps | 周期 100–250 ms 延迟尖峰 | 活跃段 **90–116 fps**，e2e 22–82 ms |
| 4K120 低熵动画 | 上屏 fps / e2e | 20–79 / 均 86，max 199 ms | **均 82、max 104 / 均 52、max 119 ms** |

- H.264 对照：4K120 同内容解码约 9.9 ms（与 H.265 接近），但码率 60–94 Mbps 显著高于 H.265 的
  25–50 Mbps，极端场景更容易打满链路；**4K120 仍应优先 H.265**。
- 回环 `loopback_bench` 实测本机 H.265 4K120 极端页编码 118 fps、enc 4.7 ms、出码 44–48 Mbps，
  说明主机编码器本身不是瓶颈；被控实例里的 `encode_ms` 9–16 ms 主要是链路/对端背压。
- **残余瓶颈**：平板硬件 MediaCodec 解 4K H.265 约 9–10 ms/帧（能力 ~100–105 fps），120 fps 需要
  ≤8.33 ms/帧，物理上不足以全帧率解 4K120 高熵画面；当前被控 QoS 的解码占用率预算（0.8）把目标帧率
  稳定在可持续的 ~75–95 fps，优先保证 0 丢帧、e2e 30–100 ms、画面连续，而不是冲高 120 后周期性积压
  300–400 ms。要真 4K120 全帧率需更低解码耗时（更小分辨率/码率或不同解码器）或允许有界丢帧。
- 验证：`rust-tunnel-remote --lib` 650 passed / 2 ignored；`rust-tunnel-android-video --lib` 36 passed；
  `clippy -D warnings`、`rustfmt --check` 通过。

## 2026-12-23：Android 解码等待放宽 + 帧率变更不再拆解码器（4K60 HEVC 偶发掉帧）

真机（小米 M367FC 2272×3408@120Hz，Android 17，平板 `quality=原生`、`frame_rate=60`、`prefer_h265=true`）
远程播放 B 站 4K60 掉帧测试视频（被控端 3840×2160 HEVC 60fps）。

- **A（旧版）**：`c2.xring.hevc.decoder` 4K HEVC 9.6 ms/帧；`CREDIT_WAIT=20ms` + `OUTPUT_WAIT_US=20ms`
  把解码长尾/渲染慢一拍判成「无信用/没输出」丢帧：MediaCodec `Drop` 3–7 帧/39 s；改帧率设置触发
  「目标帧率变更，重建解码器」等 IDR（e2e 184 ms、丢 1 帧）。
- **改动（最终）**：
  - `android-video/surface.rs`：渲染信用保持 **1**（严格单缓冲），`CREDIT_WAIT` 20 → **100 ms**
    （挂死兜底，正常由 `Condvar` 事件唤醒；渲染慢时等而不是丢帧）。
  - `android-video/ffi.rs`：`OUTPUT_WAIT_US` 20 → **100 ms**（只抬上限，正常帧出图即返回）。
  - `android-video/ffi.rs::set_frame_rate`：删除 `fps_changed_reset` 拆机路径，只更新 PTS 步长
    （`operating-rate` 下次重建生效），不再因切帧率档位冻结等 IDR。
- **踩坑（B 试验，已回退）**：曾把 `CREDIT_CAPACITY` 设为 2（双缓冲允许解码领先一帧）换零丢帧，
  MediaCodec Drop 虽然也清零，但真机 4K60 稳态到帧从 59 掉到 57–58、逐秒波动 51–60、e2e 均值
  +3 ms（`SurfaceTexture.updateTexImage` 可能覆盖已排队旧帧 + 多一帧在途）。改为单缓冲 + 100 ms 等待（C）。
- **实测对比**（稳态播放秒；A=旧版 22 s，B=信用 2 为 55 s，C=最终单缓冲 40 s）：

| 指标 | A 旧版 | B 信用=2 | C 最终（信用=1 + 100 ms） |
|---|---|---|---|
| 到帧 packets/s | 56–61（均 59.0） | 49–59（均 57.5，波动大） | **55–60（多数 59–60）** |
| MediaCodec `Drop` | 7 帧/39 s | 0 帧/55 s | **0 帧/35 s（7 个 5 s 窗全 0）** |
| 等待关键帧丢帧 | 1 | 0 | 0 |
| 解码器重建 | 1（帧率变更） | 0 | 0 |
| `dec` 均值 | 9.65 ms | 8.95 ms | 8.8–9.0 ms |
| e2e 均值 | 34.7 ms | 37.4–39.1 ms | 32–39 ms（高码率段 38–45） |

- 验证：`cargo test -p rust-tunnel-android-video --lib` 37 passed；APK 安装真机重测。

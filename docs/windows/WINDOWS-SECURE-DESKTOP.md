# Windows 无人值守被控端（安全桌面）

从别的机器远程控制一台 Windows 时，**Windows 自己的锁屏/登录界面点不动**。
这不是本项目的 bug，也不是权限不够——本文说明根因、当前进度、以及**现在就能做的
真机验证**（阶段 0 探针）。

---

## 1. 症状与根因

**症状**：锁屏（或停在登录界面）时，控制器能看到画面、鼠标能移动、其它界面也能点，
唯独登录界面点不动；被控端日志里刷「输入注入失败」。

**根因是三层，缺一不可**：

| 层 | 拦住了什么 |
|---|---|
| **桌面 ACL** | 锁屏时输入桌面是 `WinSta0\Winlogon`，它的安全描述符只放行极少数账号（含 `LocalSystem`）——**Administrators 不在名单里** |
| **UIPI** | `LogonUI` 跑在 System 完整性级别，低完整性的进程发不进消息 |
| **会话隔离** | 服务在会话 0，用户在会话 1+；不显式指定会话就永远够不着 |

所以 **「以管理员身份运行」无效**：Administrators 既不在 Winlogon 桌面的 ACL 名单上，
完整性级别（High）也低于 System。

**唯一正路**是像 远程接入 / TeamViewer 那样：装一个 **SYSTEM 服务**，由它把工作进程
拉进**控制台会话**，让那个进程自己 `OpenInputDesktop` + `SetThreadDesktop` 挂到当时的
输入桌面上。

---

## 2. 当前进度：阶段 0（探针）+ 阶段 1（服务本体）

**服务本体已经落地**（阶段 1）：`--run`（不带 `--probe`）现在会监督一个真正的客户端实例。

```
SCM ──启动──> rust-tunnel-client-gui.exe --service-run    (SYSTEM / 会话 0)
                    │  同一个 exe：GUI / 服务主机 / 无头实例合一，不再有独立的服务程序
                    │  等控制台会话 → 取令牌（B: winlogon 主令牌 / A: 自持 + TokenSessionId）
                    │  → CreateProcessAsUserW(lpDesktop="winsta0\default") + KILL_ON_JOB_CLOSE 作业对象
                    │  监督：退出即退避重启（1→2→5→15→30→60 秒封顶）；
                    │        SESSIONCHANGE 里会话**真的变了**才重建（锁屏/解锁不重建）
                    ▼
              rust-tunnel-client-gui.exe --instance         (控制台会话 / SYSTEM 完整性)
                    │  无头：不起 eframe / 托盘 / 窗口，只跑控制通道 + 远程引擎
                    │  采集与注入跟随输入桌面；配置来自 %ProgramData%\rust-tunnel\host.toml
                    │  Default 桌面 → WGC/DXGI + GPU 零拷贝；Winlogon/Screen-saver → GDI BitBlt
                    ▼
              服务端 ──> 控制器
```

> **采集路径（混合，2026-11-16）**：实例不再全程走 GDI `BitBlt`。输入桌面是
> `Default`（已登录、未锁屏）时，采集走 `win-video` 的 WGC（优先）/ DXGI，
> 4K 采集纹理由 VideoProcessor 一步转 NV12 + 缩到 1920，直接交给 QSV/NVENC；
> 只有 `Winlogon`（锁屏/登录）与 `Screen-saver`（安全桌面）才回退 `win-platform`
> 的 BitBlt。分流与会话锁存在 `crates/client-gui/src/remote/win_hybrid.rs` 与
> `instance_gpu.rs`；任何失败都 fail-open 回 BitBlt，不会永久关闭进程级 GPU。
> 遥测会如实显示最近一帧的后端（`采集方式` / `采集耗时` / `GPU 零拷贝（采集）`）。
> 现场需要**强制回 BitBlt** 时，给实例进程设 `RUST_TUNNEL_DISABLE_GPU_CAPTURE=1`
> （服务模式下写进服务环境/重启服务；它会同时关掉 GPU 纹理与 WGC 的 CPU 回读）。
>
> **登录后自动升级（2026-11-21）**：会话在登录界面建立时只有 BitBlt，但「桌面不对」
> 不再等于「整个会话放弃 GPU」。用户登录回到 `Default` 后，引擎经
> `ScreenSource::gpu_capture_ready` 把**同一场会话**切到 WGC/DXGI + GPU 纹理
> （编码任务在首张 GPU 帧上丢弃按 CPU 输入建好的编码器、重建并强制 IDR）；
> **真实失败与平台不支持仍然永久锁死**，只有「只是没机会试」才恢复。
>
> **安全桌面实验开关 `RUST_TUNNEL_SECURE_DXGI`（默认关）**：置任意非空且非 `0`
> 的值后，挂在 `Winlogon`/`Screen-saver` 上的 worker 会**机会主义地**试 DXGI
> Desktop Duplication（**CPU 回读，没有零拷贝**）以替代 GDI BitBlt。能否成功取决于
> 驱动/系统（公开实现里有人成功、也有人一律 `ACCESS_DENIED`）；打开/采集失败 2 秒
> 后重试，连续失败 3 次即在本 worker 内放弃并回 BitBlt，遥测的「采集方式」会如实显示
> `DXGI` 或 `BitBlt`。**尚未在真机上验证**，默认关闭。

**开启它（一个程序 + 一个开关）**：

发布页的 `rust-tunnel-client-gui-windows-x86_64.zip` 只需要一个
`rust-tunnel-client-gui.exe`：GUI、服务主机（`--service-run`）与无头实例（`--instance`）
就是同一个程序，**不再需要**额外的 `rust-tunnel-client-service.exe`。

1. 双击 `rust-tunnel-client-gui.exe`，先在「设置 › 连接」里填好服务器地址与客户端 token 并保存；
2. 打开「设置 › 无人值守」，打开 **「启用无人值守模式」** 开关；
3. 在弹出的 UAC 上点「是」。

开关会在**一次提权**里完成：停旧服务 → 把当前 exe 复制到
`%ProgramFiles%\rust-tunnel\rust-tunnel-client-gui.exe` 并加固 exe 目录 DACL → 用当前客户端
配置生成 `%ProgramData%\rust-tunnel\host.toml` → 注册服务（`ImagePath` 指向该副本、参数固定为
`--service-run`，AUTO_START）→ 启动并确认真的在跑。不需要手工写配置文件，也不需要单独下载服务
程序。关闭同一个开关（再点一次 UAC「是」）会停服务并删除登记，本窗口随即重新接管客户端身份。

> 无人值守下 `approval` 必须是 `Auto`：后台实例是无头的，没有人能点确认弹窗，`Confirm`
> 会让所有接入请求在 45 秒后超时被拒。GUI 在策略为 `Confirm` 时会在开关下方给出警告。
>
> **审批策略等配置是开启时的快照**：之后要在 GUI 里改（例如切到 `Auto`），关闭开关再重新
> 开启即可生成新的 `host.toml`（不需要手工编辑文件）。
>
> `host.toml` 含客户端 token（服务端全局 token），所以它落在
> `%ProgramData%\rust-tunnel\` 且该目录 DACL 收敛到「仅 SYSTEM + Administrators、无继承」。

**命令行等价物**（管理员；保留给排障/自动化）：

```
rust-tunnel-client-gui.exe --unattended-install --host-config "<准备好的 host.toml>"
rust-tunnel-client-gui.exe --unattended-uninstall
```

旧的独立 `rust-tunnel-client-service.exe` 与 `--probe*` 仍在 `crates/win-service` 里保留
（兼容旧命令行与阶段 0 真机探针），新部署不需要它。

### 阶段 0 的探针（仍在，闸门至今没跑过）

阶段 0 唯一要回答的两个问题（**没有任何本机替代品**，只能上真机）：

1. SYSTEM 令牌能不能把进程**拉进控制台会话**？
2. 在那个会话的 Winlogon 桌面上，`SendInput` **到底落不落地**？

**闸门现在的含义变了，务必读清**：原先写的是「探针显示 Winlogon 桌面上 `SendInput`
生效，**才继续写阶段 1 的编排代码**」。阶段 1 的编排**已经写完了**——它是**刻意并行**
推进的（见下），所以那句话已经不成立。闸门现在的含义是：

> 探针结论为「生效」，才**对外声称登录页/锁屏那一半可用**。

**为什么可以并行**：两个问题里**只有登录页**依赖这道闸门。任务管理器是**默认桌面**上的
问题（只是完整性为 high，实例以 SYSTEM 运行即 ≥ high），它的编排独立成立——所以闸门
即使失败也不会白做。

**闸门未通过时的备选**：`SendSAS`，或退回到「文档化限制 + 让机器不锁屏」。**SAS
（Ctrl+Alt+Del）屏是硬边界**，注入不了，不要对外承诺「完全接管登录」。

---

## 3. 怎么拿到 exe

它**不在**常规客户端下载里，要单独构建。两条路：

1. **CI**：触发 `release-client-gui-windows.yml`（打一个 `gui-win-v*` tag，或手动
   `workflow_dispatch` 并填 `version`；旧的 `gui-v*` tag 仍兼容）。
   Windows/MSVC 的 `build-service` job 会额外产出 `rust-tunnel-client-service-windows-x86_64.exe`，
   落到 `${DEPLOY_PATH}/client/<version>/`（版本 = tag 去 `gui-win-` 前缀）。
   服务的构建*不*牵入 libvpx，所以走 MSVC 即可，不需要 GNU leg 那套 MSYS2 曲折。
2. **在 Windows 机器上自己编**（需要 Rust 的 MSVC 工具链）：

   ```powershell
   cargo build --release -p rust-tunnel-win-service
   # 产物：target\release\rust-tunnel-client-service.exe
   ```

下载页会把 CI 那份和客户端本体**并排**列出：平台/架构都是从文件名推出来的，
两者都解析成 windows / x86_64 / exe，**只能靠文件名区分**。

---

## 4. 真机探针：三趟

全部在**管理员**命令行里跑（要动 SCM）。报告与截图写到
`%ProgramData%\rust-tunnel\probe\`——那个目录的 DACL 收敛到 SYSTEM + Administrators，
所以**读报告也要管理员**。这是有意的：阶段 0 曾把它放在 `C:\Users\Public\rust-tunnel-probe\`，
那是个全局可写目录（本机任何用户都能预建 junction 把 SYSTEM 的写入重定向走），而报告里
含**锁屏/登录界面的截图**。

### 第 1 趟：对照组（已登录、**未**锁屏）

```powershell
rust-tunnel-client-service.exe --probe
```

**这一趟是必须的**：三趟都失败时，没有对照组就分不清「Winlogon 特有问题」还是
「这段代码本来就错」。默认桌面上注入**应当**成功。

### 第 2 趟：锁屏（闸门趟）

```powershell
rust-tunnel-client-service.exe --probe-in-service
```

敲完这条命令**立刻按 Win+L**。为什么顺序是这样：锁上之后你已经没有控制台可以敲
命令了，所以只能反过来——命令先跑起来，测试体自己**等安全桌面**（最多 60 秒）
才动手测。

它会：装服务（若未装）→ 启动服务（SYSTEM / 会话 0）→ 服务拿令牌、
`CreateProcessAsUserW` 把子实例拉进控制台会话 → 子实例等到 Winlogon 桌面 →
采集 + 注入 + 写报告 → 服务自己停下。

### 第 3 趟：登录界面（无人值守场景）

这一趟没有「能敲命令的桌面」，所以靠**服务是自动启动的**：

```powershell
# 第 2 趟已经把它装上了；直接重启机器，然后登录进来看报告
Restart-Computer
```

服务开机比 LogonUI 先起来，所以它会先**等控制台会话出现**（最多 60 秒），
再把子实例拉进去；子实例此时看到的就是登录界面。

> 装过之后**每次开机**都会自动跑一遍探针并自己停下。阶段 0 这是有意的
> （登录界面那一趟就靠它）；收尾时用 `--uninstall` 卸掉即可。

### 第 4 趟：混合采集（Default 桌面的 WGC/DXGI）

这条验的是「**实例在普通桌面上有没有用上 GPU 快路径**」，与上面三趟的注入闸门独立。

**首选：直接看实例的真实遥测**（最接近 SYSTEM 实例的条件）。装好服务、在机器**已登录且
未锁屏**时发起一次远程会话，看会话窗口右上角的统计角标：

| 项 | 期望（快路径生效） | 若仍走 BitBlt |
|---|---|---|
| 采集方式 | `WGC`（或 `DXGI`） | `BitBlt` |
| 采集耗时 | 毫秒级（GPU 纹理路径 ~3 ms；CPU 回读 4K ~31 ms） | ~40 ms（4K GDI） |
| GPU 零拷贝（采集） | `GPU` | `CPU` |
| 编码器 | `Intel QSV` / `NVENC` 等，且 `编码 GPU 输入` 为 `GPU` | `CPU` |

锁屏/登录界面期间角标回到 `BitBlt` 是**正确行为**，不是故障。

**独立探针**（在目标机有源码时）：

```powershell
cargo run --release -p rust-tunnel-win-video --bin win-video-capture-probe -- --out C:\Temp\capture-probe.txt
```

报告会先打印 **PID / 用户 / 会话 / 当前线程桌面**——这是这份报告最关键的上下文：
只有 `当前线程桌面=Default` 那趟的 WGC/DXGI 结论才适用于混合采集的快路径；
`Winlogon` / `Screen-saver` 上的失败是预期的。以管理员身份跑只能**近似** SYSTEM
实例的条件，最终以实例的真实遥测为准。探针自己声明 per-monitor DPI 感知，所以
报告里的显示器尺寸与 WGC 实际采到的像素一致（4K@150% 不会再显示成 2560×1440）。

> **HDR 桌面**：DXGI Desktop Duplication 可能拿到 `R16G16B16A16_FLOAT`，`win-video`
> 会明确失败（它只接受 BGRA8）；WGC 是首选路径，不受影响。探针报告的「强制 DXGI」
> 段会直接写出这条原因。

### 收尾

```powershell
rust-tunnel-client-service.exe --uninstall
```

---

## 5. 阶段 1 真机验收清单（探针之外）

上面的探针验的是「**注入能不能落地**」。下面这些验的是「**服务本体跑不跑得对**」，
两者互补。**一条都还没跑过**——本机是 macOS，只有你能在真 Windows 机器上做。

| # | 验什么 | 怎么验 | 通过判据 |
|---|---|---|---|
| 1 | **任务管理器可注入**（原始问题 2） | 服务运行中，从远端打开任务管理器并点击 | 按钮真的有反应。**对照**：停掉服务、GUI 以普通用户跑时，同样的点击毫无反应（UIPI 丢弃） |
| 2 | **登录页/锁屏可注入**（原始问题 1） | 锁屏或停在登录界面，从远端点击/输入 | 界面有可见反应。**依赖第 4 节的探针闸门**——闸门没过就别期待这条 |
| 3 | 锁屏↔解锁**不泄漏句柄** | 循环 ≥200 次，用任务管理器看实例进程的句柄数 | 句柄数回到基线、不单调增长。桌面跟随是**缓存**的（只在会话变化或 ≤4Hz 轮询上切换），**不是**每次操作都 `OpenInputDesktop`——那样每事件拿一个新句柄且永不释放 |
| 4 | 服务被强杀后**自愈** | `taskkill /f` 杀掉服务进程 | SCM 按 failure actions（`SC_ACTION_RESTART`×3，`--install` 已写入）在几秒内拉回来，实例随之重建 |
| 5 | **原地升级** exe | 重新跑 `--install`（它会先停服务、等实例退出） | 新 exe 生效、能力恢复。**注意**：实例运行时会**占用 exe 文件**，不先停服务就替换不了（`std::fs::copy` 会以共享冲突失败） |
| 6 | 断线/队列满时**远端不卡键** | 按住一个键，同时把网络断开或压满 | 远端**不出现**「键一直按着」。卡键是这类注入实现最经典的翻车形态 |
| 7 | 多显示器坐标（**副屏原点为负**） | 在主屏左侧再挂一个显示器，在副屏上点击 | 落点正确。注入走 `VirtualScreen::normalize_absolute` + `MOUSEEVENTF_VIRTUALDESK`，**不是** enigo 那套只按主显示器归一化、且没有 `VIRTUALDESK` 的（多显示器本来就错） |
| 8 | 注销 / 切换用户 | 注销再登录 | 实例被**重建**（控制台会话 id 变了）。**锁屏/解锁不该重建**——控制台会话没变，那条路径必须零重启 |

> **自更新（单 exe）**：开启无人值守时，后台实例自己接上更新通道，下载新 exe 后以 SYSTEM
> 身份**就地换入** `%ProgramFiles%\rust-tunnel\rust-tunnel-client-gui.exe`（改名换入，运行中的
> exe 允许被改名），随后实例退出，服务主机立刻拉起**新版本实例**——**不弹 UAC、不需要停止
> 服务、不需要手工重启**。服务主机进程本身仍是旧映像（只做监督），下次服务启动（例如重启
> 机器）自然切到新 exe。未开启无人值守时，常规 GUI 更新走 `--apply-update` 单文件替换重启。
> 不再存在「服务 exe 与 GUI exe 必须成对更新」的版本一致性问题——它们就是同一个文件。

## 6. 怎么看报告

报告有两份：控制台/子实例的一份，服务侧的一份（**它把子实例的报告原样嵌在里面**，
所以**只需要贴回 `probe-*-service.txt` 这一份**）。

### 唯一的硬判据：光标真的动了

`SendInput` 的返回值只能说「事件被收下了」，说不了「落到了这个桌面上」。
所以探针在注入前后各读一次 `GetCursorPos` 并轮询等光标到点，报告把三态**分开写**：

| 报告里的形态 | 含义 | 后续动作 |
|---|---|---|
| 生效（事件全被接受，且光标确实到达目标点） | 注入**确实**作用在这个桌面 | **闸门通过**：登录页/锁屏那一半可用 |
| 存疑：事件全被接受，但光标没动 | 事件被收下却没送到这个桌面（**最容易被误判成成功的形态**） | 闸门**未**通过；再看「输入桌面种类」那一行 |
| 失败：`SendInput` 未接受全部事件 | 多为 UIPI / 桌面 ACL 拦下 | 闸门**未**通过。注意这种形态下 `GetLastError` 常常是 **0**，只有计数能看出来 |

> **「到达目标点」带 ±1 像素容差**（`光标是否到达目标点（±1 像素）`）。归一化坐标
> 由内核换算回像素，取整约定差一点就是 1 像素——按逐像素相等判，一次**成功**的
> 注入会被记成「存疑」。容差不会让判据变松：事件真没送到时，光标停在原处，
> 离屏幕横向 7/8 处的目标点至少半个屏幕。

### 闸门那一行

`probe-*-service.txt` 的「结论」段里有一行 `安全桌面注入`，它就是要贴回来的那个结论：

- `生效 —— 闸门通过：Winlogon 桌面上注入确实落地，登录页/锁屏那一半可用`
- `未生效 —— **闸门未通过**：登录页/锁屏那一半不能声称可用`
- `本次没测出结论（模式 …）` —— 当时压根不在安全桌面上

**只有「生效」是放行信号**，而且它**必然**来自子实例自己写着 `是否安全桌面: true` 的
那一份报告：子实例等安全桌面等超时后会「到点照样在默认桌面上测」，那一趟注入也成功、
结论行也写「生效」——只是它跟 Winlogon 毫无关系。服务侧刮结论前先查 `是否安全桌面`，
查不到或为 `false` 就报「本次没测出结论」，**绝不**把默认桌面的成功当成闸门通过。

报告里还要看几行：

- `输入桌面种类` —— 必须是 `Winlogon`（锁屏/登录界面）。若是 `Default`，
  说明当时其实没锁上，或桌面枚举没走到安全桌面。
- `挂载后是否等于输入桌面` —— **必须是「是」**。`OpenInputDesktop` 成功只说明
  *拿到*了句柄，线程未必真的切过去了；这一行是挂载后重新读 `GetThreadDesktop`
  比对的结果。若为「否」，报告里的注入会被**跳过**（在错误的桌面上做出来的成功
  读数毫无意义），本次也就没有闸门结论。
- `等待安全桌面` —— 等了多久、期间见过哪些桌面名。用它可以区分
  「Win+L 没来得及」和「锁了但看不到 Winlogon」。
- `⚠ 本次鼠标判据无效` —— 出现这一行说明注入**前**光标就已经在目标点上了，
  这次「到达」什么都证明不了：把光标挪开再跑一遍。
- `平均亮度` —— 锁屏界面**不是**全黑；接近 0 通常意味着 BitBlt 采到了空桌面。
- `shot-*.bmp` —— 打开它：画面是**正的**说明采集行序对（采集侧 `biHeight` 取负），
  颜色对说明 BGRA 没被当成 RGBA。（图里的 alpha 字节被统一写成 255，所以「honor
  alpha」的看图工具不会把它显示成全透明；B/G/R 三个字节是原样的。）

### 还要人肉确认的两件事

探针只能证明事件进了 desktop；**界面真的反应了**才是最终目的。

1. 扫动时**肉眼**看到光标在屏幕上走过去了没有；
2. 锁屏/登录界面上，这次注入有没有让界面产生可见反应（密码框出现字符、
   桌面图标被选中）。

> **关于空格键**：探针里有一个「发一个空格」的实验，但**默认关闭且没有命令行开关**。
> 原因是登录界面（注销后停在的那个）上密码框本来就聚焦，空格会**直接写进密码框**，
> 把密码弄脏成「末尾多一个空格」这种极难自查的形态。阶段 0 的判据是鼠标扫动 +
> 光标确实到位，不需要它。

---

## 7. 排障

| 现象 | 看什么 |
|---|---|
| 命令报 1063 | 你手工跑了 `--run`。它只能由 SCM 启动；用 `--probe-in-service`。 |
| 报「SCM 相关的操作需要管理员权限」/ 错误码 5 | 命令行没提权。 |
| 报 183（已安装） | 服务已存在，直接再跑一次 `--probe-in-service`。 |
| 服务起来了但没写报告 | `%ProgramData%\rust-tunnel\service.log`（服务进程的 stdout 是丢的，只有这个文件）。阶段 1 起日志**不在**探针输出目录里了——那个目录全局可写。 |
| 命令等超时了 | 服务还留着：看 `%ProgramData%\rust-tunnel\service.log`，然后 `--uninstall` 收尾。 |
| `OpenInputDesktop` 失败（错误码 5）且当时**没**锁屏 | 当前会话的窗口站本身就没接上（例如纯 RDP 会话）。 |
| 报告里 `WTSGetActiveConsoleSessionId` 一直是 `0xFFFFFFFF` | 没有交互式控制台会话。等 60 秒仍如此，就是机器还没起到登录界面。 |
| `挂载后是否等于输入桌面` = 否（报告里注入被跳过） | 线程和输入桌面**不在同一个窗口站**（例如跑在会话 0 的服务上下文里，那里的窗口站是 `Service-0x0-3e7$`）。子实例必须是 `CreateProcessAsUserW` 拉进控制台会话、且 `lpDesktop` 写着 `winsta0\default` 的那种。 |
| `⚠ 本次鼠标判据无效` | 注入**前**光标就在目标点上，这次「到达目标点」证明不了任何事。把光标挪到屏幕别处，重跑这一趟。 |

---

## 8. 安全模型（阶段 1 已按此实现）

服务承载的客户端身份与今天的 GUI 是**同一个**（服务端按 name 唯一，同名会踢掉旧连接），
所以服务在跑时本机 GUI **不注册**自己的控制连接，只做面板 + 审批。

有三件事相对今天（进程退出即清空、且登录前根本控不了）是**真实的提权**，
它们是**显式、文档化的选择**，不是副作用：

1. **无人值守下的审批策略只能是 `Auto`**：锁屏时没人能点「接入确认」弹窗。
   策略写在 `host.toml` 的 `approval` 键里（`--install` **不**生成 `host.toml`，
   它由管理员手工写；那个目录的 ACL 也让普通用户改不动）。
   **`Auto` 比「持久化信任列表」更宽**：它对**任何**对端都自动放行，而不是只放行
   一份名单。实例侧**没有**信任列表这个机制——`trusted_peers` 至今仍只是 GUI 的
   内存状态（`crates/remote/src/manager.rs` 的 `RemoteUiState`），退出即清空。
2. **`host.toml` 里含客户端 token**，它是**服务端全局 token** —— 谁拿到它就能以
   这台机器的身份注册。所以那个文件要放在 `%ProgramData%` 下并设 ACL
   （仅 SYSTEM + Administrators），改动需提权。
3. **开关 / 审批策略**由控制台会话里的 GUI 直接改（不走 UAC）。
   ✅ 这些选项的受益者必须先是**同一个服务端上已注册的客户端**，且 token 本身
   不出 `%ProgramData%`。

**默认仍然是 `Confirm`**（每次询问）；`Auto` 是管理员**显式写进 `host.toml`** 的，
实例启动时会把它读出来（`instance::warn_unattended` 会如实说明这一档的取舍）。

### 阶段 0 探针的残留风险（`--probe-in-service`）

`--probe-in-service` 会注册一个 **AUTO_START 的 SYSTEM 服务**，其 `ImagePath` 指向
**`current_exe()`**——也就是你**当时所在目录**里的那个 exe。那个路径可能是用户可写的
（下载目录、共享目录、权限宽松的 `C:\temp`）。服务以 SYSTEM 运行且**自动启动**，所以
**本机任何用户替换那个 exe = 下次开机拿到 SYSTEM**（本地提权）。AUTO_START 是**有意**的
（第 3 趟「重启后看登录界面」就靠它），故命令在**安装之前**会打印一段醒目的安全提示，
列出被注册的 exe 路径。

这是**阶段 0 探针特有的**临时形态，与 `--install` 的对比很清楚：

| | `--probe-in-service`（探针） | `--install`（正式） |
|---|---|---|
| 注册的 `ImagePath` | `current_exe()`（可能用户可写） | `%ProgramFiles%\rust-tunnel\` 下的副本 |
| exe 位置校验 | 无 | `paths::is_under_program_files` 直接拒绝不在产品目录下的路径 |
| 目录 DACL | 不动 | 收敛到 SYSTEM + Administrators、无继承 |
| 启动类型 | AUTO_START（有意，见上） | AUTO_START |

探针用完请 `--uninstall` 收掉；正式部署一律走 `--install`。

**代码签名是硬前提**：今天仓库没有任何签名设施。一个往 LogonUI 注入的 SYSTEM 服务
没有签名，Defender/EDR 很可能拦掉或隔离——**阶段 0 的真机探针就要顺便验这一点**
（探针跑不起来、或服务被删掉，多半就是它）。

### 无法用代码消除的残留风险

这几条**不是待办**，是架构固有的，必须写在明面上：

1. **管理员 → SYSTEM 的提权原语**：以交互用户（管理员）身份运行的**任意**代码，都能
   借这个服务拿到 SYSTEM 等效的**输入注入**能力。这条边界**不是靠实例侧检查调用方
   身份**——`instance::run` 里没有这种检查（`token_is_elevated` / `token_integrity_level`
   目前只有 `probe.rs` 在用），它只认 `--instance` 这个 argv。真正的门在
   **安装/启动/停止服务本身就要管理员**（SCM 操作 + UAC 提示），能把实例拉起来的
   只有管理员，所以提权面是「管理员 → SYSTEM」（管理员本来就能做到）而不是
   「普通用户 → SYSTEM」。实例读的 `host.toml` 也在只有 SYSTEM + Administrators
   进得去的目录里，普通用户连 token 都拿不到。**但最后一档降不掉。**
2. **UAC 同意桌面就是 Winlogon 桌面**：代码上无法把「登录页」与「UAC 提示」区分开，
   所以「SYSTEM 实例能自动点掉 UAC 同意框」是**架构固有**的。只能靠默认关闭 +
   管理员门槛 + 审计限缩。
3. **SAS（Ctrl+Alt+Del）屏是硬边界**：注入不了。**不要对外承诺「完全接管登录」**。
4. **合成输入对应用不可区分**：System 完整性上的合成输入可能被 EDR/AV 拦截或告警
   （代码签名是硬前提，见上）。

---

## 9. 已知局限

1. **切换用户/注销会掉会话**：实例必须待在控制台会话里，会话 id 一变就得重启实例
   （锁屏/解锁**不会**——控制台会话没变，这正是本功能要覆盖的场景，路径上零重启）。
2. **未登录时无人点「接入确认」**：默认 `Confirm` 下未信任的对端会 45 秒超时被拒。
   无人值守只能靠 `host.toml` 里的 `approval = "Auto"`——它对**任何**对端都放行，
   不是一份名单（见第 8 节第 1 条）。
3. **v1 只跟控制台会话**：纯 RDP 用户不在范围内（RDP 会接管控制台会话）。
4. **不做硬件编解码**：数据面是 VP9 profile 1（4:4:4），四家厂商都没有它的硬件
   解码，这条不因本功能而改变。
5. **单 exe 形态**：服务主机、无头实例与 GUI 都是同一个 `rust-tunnel-client-gui.exe`（GNU leg 构建），不再需要两个文件。
6. **孤儿实例挡不住**：单实例互斥体由**服务**持有、且只在一次 `run_instance` 的存续期内
   持有（**实例进程自己从不取这把锁**）。所以「服务在 `CreateProcessAsUserW` 与
   `assign_to_job` 之间崩溃」「`assign_to_job` 失败」「`kill_instance` 等超时后放弃」
   这三种情况留下的实例**不被拦**，会与新实例并存、互相踢（表现就是「每隔几秒掉一次」）。
   真正的修法是让**实例自己**持有那把锁。边界写在 `instance_lock.rs` 的模块文档里。

---

## 10. 相关文件

- `crates/win-platform/` —— 平台层（可移植模块 + Windows FFI）：桌面/采集/注入/令牌/
  会话/服务控制/探针。
- `crates/win-service/` —— 服务监督器/提权助手库（编进 `rust-tunnel-client-gui.exe`）与兼容 CLI/探针 bin。
- `crates/client-gui/src/remote/win_hybrid.rs` —— 实例的混合采集（Default → WGC/DXGI +
  GPU 零拷贝，安全桌面/失败 → BitBlt）。
- `crates/client-gui/src/remote/instance_gpu.rs` —— 混合采集的纯逻辑策略（会话锁存、
  显示器 id 映射），全平台单测。
- `crates/win-video/src/bin/capture_probe.rs` —— `win-video-capture-probe`（第 4 趟的
  独立探针；打印进程身份/桌面并落盘报告）。
- `CLAUDE.md` —— 架构总览中「Windows 无人值守被控端」一节。
- `docs/remote/REMOTE-ACCESS.md` —— 远程接入服务（会合/中继）的部署与验证，与本功能相邻但独立。

# 远程接入服务（会合 / 中继）

本项目的 `rust-tunnel-server` 内置一套**自有协议的远程接入服务**：会合服务器（负责在线登记、
打洞协调、内网地址交换与 NAT 探测）与中继服务器（配对成功后做裸字节转发）。它只服务于
**rust-tunnel 自己的客户端**（GUI 客户端互控、Android 平板控制端），**不兼容任何第三方远程桌面
客户端**，也不存在「远程 ID / 服务端密钥」之类的概念。

- 实现代码：`crates/remote-access`（协议库：`frame`/`proto`/`addr`/`peer`/`relay`/`rendezvous`）
  + `crates/server/src/remote_access_runtime.rs`（绑定监听与运行）
  + `crates/server/src/mgmt/api/remote_access.rs`（管理 API）。
- 默认**关闭**；由单个开关同时控制会合与中继两侧。
- 对端身份就是**客户端名**（与客户端注册名一致，按名称寻址）；服务端不再分配数字 ID，
  客户端之间也无需填写任何 ID 或密钥。
- 线上控制帧带固定魔数 `RTRA` + 版本字节（见 `crates/remote-access/src/frame.rs`），
  与任何第三方协议不互通。

## 端口与防火墙

| 端口（默认） | 组件 | 传输 | 用途 |
|---|---|---|---|
| `21116` | 会合 | **TCP + UDP** | 注册 / 心跳 / 打洞协调 / NAT 探测（信令走 TCP，心跳与对端推送走 UDP） |
| `21116 - 1` | 会合 | **TCP + UDP** | NAT 映射类型探测（固定为会合端口减一） |
| `21117` | 中继 | **TCP** | 中继数据面（配对成功后的裸字节转发） |

要点：

- 硬件防火墙需放行默认端口：`21115/tcp+udp`、`21116/tcp+udp`、`21117/tcp`。
- `21116/udp` 是打洞能成功的关键：只放行 TCP 会导致跨 NAT 会话只能退化走中继。
- 端口可改：会合端口由 `remote_access_rendezvous_port` 配置（NAT 探测端口随之平移为
  `端口 - 1`），中继端口由 `remote_access_relay_port` 配置。
- 会合/中继监听默认绑定 `0.0.0.0`，可用 `remote_access_bind_addr` 指定绑定 IP（仅静态配置，
  改动需重启服务）。

## 如何启用

### 方式一：Web 管理页（推荐）

登录管理后台 → 左侧导航 **远程控制**（路由 `/remote-access`）→「远程接入服务」卡片：

1. 打开开关，填写「会合端口」「中继端口」（默认 `21116` / `21117`）。
2. 按需填写「中继服务器地址」「本地 IP」「网络掩码」「始终使用中继」。
3. 保存即生效（不需要重启进程）。

页面同时显示运行状态与计数徽标：`running`、`online_peers`、`relay_pairs`、`known_peers`、
`relay_total_pairs`、`rejected_total`，以及最近的绑定/启动错误横幅。

### 方式二：配置文件 / 环境变量 / CLI

TOML（`config/server.example.toml` 有同类条目）：

```toml
remote_access_enabled = true
remote_access_rendezvous_port = 21116
remote_access_relay_port = 21117
# remote_access_relay_server = "relay.example.com:21117"
remote_access_always_use_relay = false
# remote_access_local_ip = "192.168.1.10"
# remote_access_mask = "192.168.0.0/16"
# remote_access_bind_addr = "0.0.0.0"
```

环境变量：`REMOTE_ACCESS_ENABLED` / `REMOTE_ACCESS_RENDEZVOUS_PORT` /
`REMOTE_ACCESS_RELAY_PORT` / `REMOTE_ACCESS_RELAY_SERVER` / `REMOTE_ACCESS_ALWAYS_USE_RELAY` /
`REMOTE_ACCESS_LOCAL_IP` / `REMOTE_ACCESS_MASK` / `REMOTE_ACCESS_BIND_ADDR`。

CLI：`--remote-access-enabled` / `--remote-access-rendezvous-port` /
`--remote-access-relay-port` / `--remote-access-relay-server` /
`--remote-access-always-use-relay` / `--remote-access-local-ip` / `--remote-access-mask` /
`--remote-access-bind-addr`。

### 优先级与「DB 为准」

三级优先级与其他配置一致：**默认值 < 配置文件（TOML） < 环境变量 < CLI**。

但远程接入配置有一处特殊约定：**首次启动时配置只用来「播种」**，播种后立刻写入 SQLite 的
`remote_access_config` 单行表；此后**一切读取都以数据库为唯一事实来源**，改配置文件不再生效
（要改请走 Web 管理页或直接改库）。

启用时若缺少任一端口、两端口相同、中继端口等于会合端口减一、与 `ss_port`/`trojan_port`
冲突、`mask` 不是合法 IPv4 CIDR 或 `relay_server` 不是 `host:port`，启动即失败；Web 管理页
保存时会当场校验并返回 400。

## 安全模型

- **会话授权不依赖会合服务器**：服务端经加密控制通道下发一次性 `session_id` + 32 字节 `token`，
  被控端在数据面握手时校验，**TTL 60 秒且一次性**。会合服务器按设计不做身份认证，但拿不到
  token 的第三方建不起会话。
- **数据面端到端加密**：两端握手交换 X25519 临时公钥，之后所有帧走 ChaCha20-Poly1305。
  中继只是按会话 ID 对接两条 TCP 管道的明文字节通道，不持有会话密钥。
- **两层中间人防护**（`crates/remote` 内）：被控端用 token 对临时公钥做 HMAC 回执，控制器
  先验 MAC 再派生密钥；一次性 token 混入 KDF。
- **不再有服务端密钥/公钥分发**：客户端信任由控制通道（客户端 token 鉴权）与一次性会话
  token 建立，配置面没有 `key` 字段，也不提供密钥生成功能。

## 客户端互控（按客户端名）

两个 rust-tunnel GUI 客户端（或 Android 控制端）之间一键互控，用户全程不需要接触任何 ID、
公钥或服务器地址：

- **控制面走既有控制通道**：列表、授权、参数下发、会话结束全部是 `ControlMessage` 低频消息；
  `RemotePeerList` 只含已开启被控、在线且版本支持的客户端（客户端名 + 展示名 + 平台 + 显示器数）。
- **被控端默认关闭**：托盘菜单/设置里打开「允许被远程控制」后才会上报并出现在别人的列表里。
- **数据面三条路径**：跨 NAT UDP 打洞（优先）→ 同内网 TCP 直连 → 中继兜底；
  `always_use_relay` 可强制走中继。
- **打洞/直连原理**：两端启动后以客户端名向会合服务器登记在线地址；控制器按目标客户端名
  发起连接，服务端协调双方地址，两端对打（打洞失败无缝回退中继，代价最多数秒）。
- 端口转发、画面、输入、文件传输、剪贴板等会话协议细节见 `crates/remote` 注释与
  `REMOTE-LATENCY-REVIEW.md`。

## 多会话（多开）

控制端（桌面 GUI / Android 平板）可同时与多台被控电脑建立会话：每台电脑一条独立会话，画面、输入、
剪贴板、文件传输、画质档位、重连状态互不干扰；被控端仍只接受**同一时刻一个**接入会话。

- **引擎模型**（`crates/remote/src/manager.rs`）：`RemoteUiState.sessions: Vec<SessionSummary>` 按建立时间
  列出全部活动会话（`session_id` / `peer_name` / `peer_client` / `mode` / `state` / `latency_ms` /
  `transport` / `focused`）；`active` 与各会话级读数投影到**焦点会话**，指定会话的完整快照用
  `RemoteManager::snapshot_for(sid)`。`request_connect` 不再中止已有会话，重复发起会各开一条。
  焦点切换用 `focus_session(sid)`；结束单条用 `abort_session(sid)`（`abort_active` 只作用于焦点会话）。
- **每会话隔离**：独立的取消令牌、命令通道、输入缓冲、`FrameSink`（新 `install_frame_sink_factory`
  在会话创建时按 `session_id` 生成）与会话读数；统计/传输事件泵按 `session_id` 绑定，旧会话迟到事件
  不会污染新会话。焦点会话结束时自动移交给剩余会话中最近建立的一条。
- **会话句柄**：`RemoteManager::session_handle(sid)` 返回 `SessionHandle`，提供与旧单会话 API 同名同参的
  会话作用域命令（输入 / 显示器 / 画质 / 帧率 / 剪贴板 / 文件 / 锁屏 / 音频 / 路径迁移 / 断开）。
- **桌面端切换方式**：每个控制器会话各占一个独立窗口；工具条「N 台」下拉菜单、`Ctrl+Tab` /
  `Ctrl+Shift+Tab` / `Ctrl+PageDown` / `Ctrl+PageUp` / `Ctrl+1…9` 快捷键、主窗口远程页顶部「活动会话」
  条（含「全部显示 / 全部隐藏」）、以及在线客户端行的「切换 / 断开」按钮都会切到同一入口；窗口获得焦点
  时自动跟随切换焦点。
- **Android 端切换方式**：设备页顶部横向会话切换条；会话页底部工具坞「会话」按钮（多会话时显示数量徽标）
  展开会话列表覆盖层；仅文件传输模式在右上角提供入口。画面只渲染焦点会话，其余会话的帧只消费解码缓冲、
  不上屏（保持解码不断流，切回即可继续）。
- **音频**：引擎的 `AudioSink` 是全局的，多开时只有焦点会话出声——焦点变化时把其余会话静音，再按用户
  当前声音开关恢复新焦点（桌面端 `SessionViews::sync`、Android `HostController.onState` + JNI
  `nativeSetAudioEnabledFor`）。

## 管理 API

- `GET /api/remote-access`：返回配置与运行状态（`enabled`、`rendezvous_port`、`relay_port`、
  `relay_server`、`always_use_relay`、`local_ip`、`mask`、`running`、`nat_test_port`、
  `online_peers`、`known_peers`、`relay_pairs`、`last_error`、`relay_total_pairs`、`rejected_total`）。
- `POST /api/remote-access`：更新配置并即时应用（启停/改端口/改中继设置），失败不回滚已保存配置。

## 已知限制

- 会合服务器不做身份认证：客户端名可被抢占，安全边界依赖一次性 token（见上）。
- 吞吐统计只统计中继转发的字节；P2P/直连会话不经过中继，不计入其中继吞吐。
- 服务端不向客户端下发「服务器列表」配置，客户端使用自身配置的服务器地址。
- NAT 探测端口强制等于会合端口 - 1，无法单独指定。

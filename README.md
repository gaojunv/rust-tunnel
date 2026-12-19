# Rust Tunnel

**简体中文** | [English](README_EN.md)

基于 Rust 的客户端-服务器内网穿透与边缘代理平台，配有 React/TypeScript 管理界面。服务器运行在公网，通过加密控制通道将流量转发到内网客户端；同时提供 Shadowsocks / Trojan 代理、反向代理（直连与隧道后端）、嵌入式 DNS / Mesh 服务发现、ACME 自动证书、SQLite 持久化、实时可观测性、LLM 网关（含 RAG 知识库）、AI Agent 工作台，以及跨平台**远程桌面控制**与内置**远程接入会合/中继服务**（自有协议，仅服务本项目的 GUI/Android 客户端）。

## 功能特性

- **内网穿透**：加密控制通道（TLS 默认开启，自签名 Ed25519）、客户端注册与隧道复用（`ClientConnector → ClientRegistry.open_tunnel → ClientTunnelStream`）
- **反向代理**：规则化路由，`Direct` 直连 / `Client` 隧道两类后端，统一 `Connector` 抽象，支持 TCP/HTTP 与 SNI 分发
- **代理协议**：内置 Shadowsocks（AES-256-GCM / ChaCha20-Poly1305）与 Trojan（TLS 必需，SHA-224 认证，回退伪装）
- **网络基建**：嵌入式 DNS 权威（`*.tunnel.local` / `*.mesh.local`）、Mesh 服务发现、PKI/ACME 自动续签、API TLS
- **可观测性**：心跳 RTT/丢包/吞吐、质量评分 0–100 与告警阈值；流量分钟级分桶（保留 24h）+ 聚合统计；结构化日志（tracing Layer → 内存 + SQLite，分页/过滤/SSE）
- **远程桌面控制**：GUI 客户端之间互控，数据面会话协议 v12（X25519 + ChaCha20-Poly1305、P2P 打洞 / 直连 / 中继兜底、会话内路径迁移）；H.265/H.264 4:2:0 硬件编解码与 VP9 4:4:4 软件回退、脏矩形增量补丁、音频转发、文件传输、剪贴板同步、接入确认、多显示器
  - **Windows 被控端**：WGC/DXGI 采集 → GPU 零拷贝 → NVENC / Media Foundation 硬件编码，WASAPI loopback + Opus 音频；无人值守 SYSTEM 服务（`rust-tunnel-client-service`）支持锁屏/登录界面与提权窗口
  - **macOS 被控端**（14+）：ScreenCaptureKit 采集/补丁/光标、VideoToolbox 编解码、系统音频 + AudioQueue + Opus；登录窗口只读 LaunchAgent（macOS 14.4+）
  - **Android 平板控制端**：`android/`（Kotlin/Compose）+ JNI/EGL 渲染 + MediaCodec 硬解，只控制不被控
- **内置远程接入服务**：同一进程内置会合（21116 TCP+UDP，NAT 探测 21115）与中继（21117 TCP）服务，自有协议与魔数帧，客户端按客户端名寻址（无远程 ID / 服务端密钥）
- **客户端自更新**：经控制通道下发版本与 256 KiB 分片，SHA-256 校验，支持 GUI 与无人值守服务成对更新
- **LLM 网关**：OpenAI / Anthropic / Responses 三协议入口，provider / model / api-key / 用量 / model-groups（故障转移与熔断）管理，compat 工具调用改写
- **统一知识容器**：多格式提取（PDF/Word/Excel/PPT→Markdown）→ 分块 → 远端 embedding → qdrant-edge 向量 + 页面图谱双索引；后台摄入、重建、检索预览与跨源搜索
- **AI Agent 工作台**：WebSocket 回合流，ACP 主路径 + runner 回退，隧道内工具执行（shell/read/write/patch/list/search/git/code_outline/read_symbol/task 等）、审批矩阵、多角色子代理、记忆与技能、会话压缩与标题生成
- **管理面**：Axum + `rust-embed` 嵌入前端，JWT 认证，产物归档下载（client / wiki-desktop）
- **桌面端**：`crates/client-gui` 托盘客户端（winit + tray-icon + eframe/egui，状态/映射/设置/日志/远程五 Tab）
- **Wiki 桌面**：Tauri 2 打包（`wiki-desktop-ui` + `wiki-core`/`wiki-serve`），Markdown + 全文检索 + 图谱 + Codex agent 侧车

## 架构

### Cargo Workspace

根元包 `rust-tunnel` 仅托管 `tests/` e2e 测试，无实现代码；实现分布在 25 个 crate：

| crate | 说明 |
|---|---|
| `crates/common` | 协议/TLS/错误/日志/STUN/mesh 类型 + remote/update 桥接 trait |
| `crates/client` | CLI 客户端 lib + bin（控制通道、隧道转发、配置、Agent 执行器） |
| `crates/client-gui` | 桌面托盘客户端（eframe/egui）+ 远程控制平台适配 + 自更新 + 无人值守实例 + macOS 登录 agent |
| `crates/server` | 服务端装配层（`control_plane` / `mgmt` / `net` / `config` / runtime），bins：`rust-tunnel-server`、`checkdb` |
| `crates/remote` | 远程控制协议 + 引擎（会话/加密/鉴权/信令/打洞/可靠层/QoS/补丁/文件传输/路径迁移），无平台或 UI 依赖 |
| `crates/remote-access` | 内置远程接入会合/中继独立协议库（不依赖本仓其他 crate） |
| `crates/controller-core` | Android 无头控制器宿主（重连/引擎驱动/状态聚合） |
| `crates/android-jni` / `android-video` | Android JNI 桥 + EGL/GLES 渲染 / MediaCodec 硬解 |
| `crates/win-platform` / `win-service` | Windows 平台层（Win32 裸 FFI）/ 无人值守 SYSTEM 服务 bin（`rust-tunnel-client-service`） |
| `crates/win-video` / `win-audio` | Windows 采集/编解码硬件数据面 / WASAPI loopback + Opus 音频 |
| `crates/mac-video` / `mac-capture` / `mac-audio` | macOS VideoToolbox / ScreenCaptureKit / 系统音频 + AudioQueue + Opus |
| `crates/protocols` | Shadowsocks/Trojan/反向代理协议实现、共享监听、端口注册表 |
| `crates/persistence` | SQLite 访问层 |
| `crates/stats` | 统计收集与持久化 |
| `crates/pki` | 证书、ACME、SNI 解析 |
| `crates/llm` | LLM 网关（openai/anthropic/responses 适配、provider/model/key、用量、model_groups） |
| `crates/rag` | RAG 知识库（extractor/chunker/embedder/store/retriever/ingest） |
| `crates/agent` | Agent 领域（runner/tools/executor/approval/session/compact/spawner/acp_bridge/llm_bridge/roles/skill/memory/mcp） |
| `crates/wiki-core` / `wiki-serve` | Wiki 核心（Markdown/全文检索/图谱）与服务（Tauri 2 后端 + Codex agent 侧车） |

依赖单向：`common ← client`、`common ← server`、`common ← remote ← client-gui`；`win-*`/`mac-*` 平台数据面 crate **不依赖 `remote`**（避免 libvpx 被拖进服务 exe 与 MSVC 构建）。`rag` 为非默认 feature（门控 qdrant-edge 与向量索引侧）。

### 核心数据流

**内网穿透**

1. 客户端经 TLS 控制通道向服务端 `Register{protocol_version:2, name, password, version}` 注册
2. 管道路由由 Web 管理的反向代理规则定义（`kind=Direct` 直连外部，`kind=Client` 经隧道到内网）
3. `ClientConnector → ClientRegistry.open_tunnel → ClientTunnelStream` 在控制通道上搭建 `AsyncRead/Write` 流
4. 反向代理的 TCP/HTTP handler 经 `Connector` trait 统一调用，无需关心后端类型

**远程控制**

1. 服务端启用远程接入后经加密控制通道下发 `RemoteCapability`（按版本门控）
2. 控制器发起请求 → 服务端签发 `session_id` + 一次性 `token`（TTL 60s）并同时通知两端 → 被控端按接入确认策略批准/拒绝
3. 数据面经内置远程接入会合/中继建立：**P2P 打洞 → 同内网直连 → 中继兜底**，会话内可自动从中继迁移到打洞/直连
4. 会话帧按 `Lane{Control,Screen,File,Audio}` 多路复用，`Hello` 标准明文握手后进入 X25519 + ChaCha20-Poly1305 加密

## 安装 Rust

**macOS / Linux:**
```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source $HOME/.cargo/env
```
**Windows:** 下载并运行 [rustup-init.exe](https://rustup.rs/)

前端需 Node.js（建议经 nvm 安装）；Android 控制端另需 JDK 17、Android SDK/NDK（见 `docs/android/ANDROID-REMOTE.md`）。

## 编译

```bash
cargo build                      # 调试构建（默认不含 qdrant-edge）
cargo build -p rust-tunnel-server --features rag              # 含 RAG 的完整构建
cargo build -p rust-tunnel-server --features rag,embed-frontend  # 含前端嵌入（发布形态）
cargo check
cargo clippy -p rust-tunnel-server
```

前端嵌入产物由 `frontend-dist/`（gitignored）经 `rust-embed` 打入二进制：

```bash
cd frontend && npm install && npm run build
rm -rf ../frontend-dist && cp -r dist ../frontend-dist
```

## 使用方法

### 服务端

```bash
# 基本（TLS 默认开启，自签名证书自动生成）
cargo run -p rust-tunnel-server --features rag -- --bind 0.0.0.0:8080

# 指定配置与端口
./rust-tunnel-server --config /path/to/config.toml --bind 0.0.0.0:8080 --api-bind 0.0.0.0:3000

# 启用 Shadowsocks / Trojan / DNS / 反向代理 / ACME（亦可在 Web 界面或 TOML 中配置）
./rust-tunnel-server --ss-enabled true --ss-port 8388 --ss-cipher aes-256-gcm --ss-password <pwd> \
  --trojan-enabled true --trojan-port 443 --trojan-password <pwd> --trojan-fallback 127.0.0.1:80 \
  --dns-enabled true --dns-bind 0.0.0.0:53

# 启用内置远程接入会合/中继（默认端口 21116/21117，NAT 探测 21116-1）
./rust-tunnel-server --remote-access-enabled true
```

常用参数（完整见 `--help`）：

- `--config <PATH>` — TOML 配置文件
- `--bind <ADDR>` — 控制通道监听（默认 `0.0.0.0:8080`）
- `--api-bind <ADDR>` — API/Web 监听（默认 `0.0.0.0:3000`）
- `--admin-password <PWD>` / `--jwt-secret <SECRET>` / `--client-auth-token <TOKEN>`
- `--tls / --tls-cert / --tls-key` — 控制通道 TLS（默认开启，缺省自动生成 `data/tls/*`）
- `--db-path <PATH>` — SQLite 路径（默认 `./data/rust-tunnel.db`，WAL 模式）
- `--client-dist-dir / --wiki-dist-dir` — 归档只读目录（CI 落盘，下载页与客户端自更新消费）
- `--ss-enabled / --ss-port / --ss-cipher / --ss-password`
- `--trojan-enabled / --trojan-port / --trojan-password / --trojan-fallback`
- `--remote-access-enabled / --remote-access-rendezvous-port / --remote-access-relay-port / --remote-access-relay-server / --remote-access-always-use-relay / --remote-access-bind-addr`
- `--dns-enabled / --dns-bind / --dns-tunnel-domain / --dns-mesh-domain`
- `--reverse-proxy-enabled / --reverse-proxy-max-connections / --reverse-proxy-connection-timeout / --reverse-proxy-buffer-size`
- `--api-tls / --api-domain`
- `--acme-enabled / --acme-server-url / --acme-cert-dir / --acme-auto-renew / --acme-renewal-check-interval / --acme-renewal-days-before-expiry / --acme-email / --acme-tos-agreed`
- `--log <LEVEL>` — trace/debug/info/warn/error

> 产物形态以 `contrib/config.toml.template` 为部署模板（占位符在 CI 中渲染后校验）。

### 客户端（CLI）

客户端已收敛为零配置范式，不再使用 `--forward`；转发由服务端的反向代理规则定义，客户端仅需注册与隧道承载。

```bash
# 基本
cargo run -p rust-tunnel-client -- --server example.com:8080 --password <client_token> --name home-nas

# TLS 控制（默认开启，TOFU 接受自签名）
./rust-tunnel-client --server example.com:8080 --password <token> --tls true --tls-insecure true

# Mesh 与 Agent 执行器
./rust-tunnel-client --server example.com:8080 --password <token> --mesh home --mesh-name nas \
  --mesh-service db:mysql:localhost:3306 --enable-agent --agent-pty-port 45631

# 配置文件
./rust-tunnel-client --config /path/to/client.toml
```

参数：`--server <host:port>`（必填）、`--password <token>`（必填）、`--name <name>`（默认 hostname）、`--tls`/`--tls-server-name`/`--tls-insecure`、`--mesh`/`--mesh-name`/`--mesh-service`（可重复）、`--enable-agent`/`--agent-pty-port`、`--log`、`--config`。

`client.toml` 示例见 [`config/client.example.toml`](config/client.example.toml)。

### 桌面托盘客户端（GUI）

```bash
cargo run -p rust-tunnel-client-gui
```

原生托盘 + eframe（状态 / 映射 / 设置 / 日志 / 远程五 Tab），配置落地于平台标准目录（macOS `~/Library/Application Support` / Windows `%APPDATA%` / Linux `~/.config`），支持 keyring、自启动、托盘常驻。

其他启动模式：

- `--instance` — 无头被控实例（Windows 无人值守服务拉起，见 `docs/windows/WINDOWS-SECURE-DESKTOP.md`）
- `--login-agent` / `--install-login-agent` / `--uninstall-login-agent` — macOS 登录窗口只读 agent（见 `docs/macos/MACOS-LOGIN-AGENT.md`）
- `--config` / `--share <dir>` / `--download <dir>` — 指定配置、共享目录、下载目录
- `--apply-update <target>` — 内部自更新替换模式

**远程控制**：在「远程」Tab 打开「允许被远程控制」并选择接入确认策略；控制端输入对端客户端名发起连接，支持完全控制 / 仅观看 / 仅文件传输、多显示器、画质档位、H.265/H.264 硬件编解码、音频转发、剪贴板同步、放大算法（FSR1 / 双线性+CAS）、锁屏与统计角标。

**客户端自更新**：服务端扫描 `client_dist_dir` 中最高版本产物，经控制通道通告并分片下发 GUI（及 ≥0.20.0 的无人值守服务 exe），SHA-256 校验后替换重启；设置页可开关自动检查。

### 远程控制平台说明

| 平台 | 角色 | 能力 / 文档 |
|---|---|---|
| Windows | 被控端 + 控制端 | WGC/DXGI + GPU 零拷贝 + NVENC/QSV H.264/H.265 + WASAPI 音频；无人值守 SYSTEM 服务支持锁屏/登录界面，见 [`WINDOWS-SECURE-DESKTOP.md`](docs/windows/WINDOWS-SECURE-DESKTOP.md) |
| macOS 14+ | 被控端 + 控制端 | VideoToolbox + ScreenCaptureKit + 系统音频；锁屏可控，登录窗口只读 LaunchAgent，见 [`MACOS-REMOTE.md`](docs/macos/MACOS-REMOTE.md)、[`MACOS-LOGIN-AGENT.md`](docs/macos/MACOS-LOGIN-AGENT.md)、[`MACOS-UNATTENDED.md`](docs/macos/MACOS-UNATTENDED.md) |
| Windows / macOS / Linux | 控制端 | GUI 客户端；Linux 仅支持作为控制端（无被控平台层） |
| Android | 仅控制端 | Kotlin/Compose 平板控制器，MediaCodec 硬解优先，只控制不被控，见 [`ANDROID-REMOTE.md`](docs/android/ANDROID-REMOTE.md) |

### Android 平板控制端

```bash
bash scripts/build-android-apk.sh          # cargo ndk 编译 libandroid_jni.so + Gradle assembleDebug
bash scripts/android-adb-test.sh help      # 真机安装/日志/性能采集辅助
```

### 内置远程接入服务

在服务端启用 `remote_access_enabled`（或在 Web 的「远程控制」页打开）后，本项目 GUI/Android 客户端可按客户端名互相远程控制（用户无需接触任何 ID/公钥/密钥）。默认端口 21116/21117（NAT 探测 21116-1，21116 UDP 是打洞关键），配置持久化在 `remote_access_config` 表。该服务为自有协议，不兼容第三方远程桌面客户端。完整说明见 [`REMOTE-ACCESS.md`](docs/remote/REMOTE-ACCESS.md)。

### Wiki 桌面端

位于 `wiki-desktop-ui`（Tauri 2），产物由 [`release-wiki-client.yml`](.github/workflows/release-wiki-client.yml) 按 `wiki-v*` tag 构建为 macOS `.dmg` 与 Windows `.msi`/`.exe`。

## 配置

三级优先级：**CLI > 环境变量 > TOML 配置文件 > 默认值**（远程接入配置一旦落库即以 DB 为准，配置文件只做首次 seed）。

- 服务端 TOML 参考：[`config/server.example.toml`](config/server.example.toml)
- 客户端 TOML 参考：[`config/client.example.toml`](config/client.example.toml)
- 环境变量示例：[`.env.example`](.env.example)
- 部署模板：[`contrib/config.toml.template`](contrib/config.toml.template)

服务端环境变量映射（节选）：`CONTROL_ADDR`/`API_BIND`/`ADMIN_PASSWORD`/`JWT_SECRET`/`CLIENT_AUTH_TOKEN`/`TLS`/`TLS_CERT`/`TLS_KEY`/`LOG_LEVEL`/`DB_PATH`/`CLIENT_DIST_DIR`/`WIKI_DIST_DIR`/`DNS_ENABLED`/`DNS_BIND`/`DNS_TUNNEL_DOMAIN`/`DNS_MESH_DOMAIN`/`TROJAN_ENABLED`/`TROJAN_PORT`/`TROJAN_PASSWORD`/`TROJAN_FALLBACK`/`REMOTE_ACCESS_ENABLED`/`REMOTE_ACCESS_RENDEZVOUS_PORT`/`REMOTE_ACCESS_RELAY_PORT` 等，完整见 `config/server.example.toml` 与 `--help`。

客户端环境变量：`SERVER_ADDR`/`PASSWORD`/`NAME`/`TLS`/`TLS_SERVER_NAME`/`TLS_INSECURE`/`MESH_ID`/`MESH_NAME`/`MESH_SERVICES`（逗号分隔）/`LOG_LEVEL`。

数据库（SQLite，WAL）：`--db-path`（默认 `./data/rust-tunnel.db`）。表：`port_traffic`/`traffic_buckets`/`client_sessions`/`connection_quality_history`/`shadowsocks_config`/`trojan_config`/`remote_access_config`/`log_entries`/`clients`/`server_auth`/`knowledge_sources`/`knowledge_docs`/`knowledge_doc_index`/`knowledge_chunks`/`knowledge_pages`/`knowledge_page_edges`/`agent_workspaces`/`agent_sessions`/`agent_messages`/`agent_roles` 等；向量本体位于 `<db_parent>/rag/<source_id>/`，文档原文位于 `<db_parent>/knowledge_docs/<source_id>/`；向量索引仅随 `rag` feature 编译。

## Web 管理界面

启动后访问 `http://<server>:3000`（或 `--api-bind` 指定地址）：

- Dashboard / Mesh / DNS / Clients（含详情与踢下线）/ Shadowsocks / Trojan / 反向代理 / ACME / 日志 / 设置
- LLM 网关（`LLMPage`）与统一知识容器（`KnowledgePage`，向量与页面双索引）
- AI Agent 工作台（`AgentPage`，会话列表/消息流/审批弹层/@文件引用/workspace 管理与 ACP 引擎配置）
- 远程控制（`RemoteAccessPage`，远程接入会合/中继开关、端口与运行状态）
- 下载页（客户端二进制与 Wiki 桌面安装包，分区展示，只读归档目录）

技术栈：`react-router-dom v6`（`createBrowserRouter` + `ProtectedRoute`，路由级 lazy）、`@tanstack/react-query v5`、Vite（`/api` 代理到 `localhost:3000`）、`Tailwind CSS`/`Radix UI`/`Recharts`/`CodeMirror 6`/`xterm.js`/`streamdown` 等；共享组件在 `frontend/src/components/shared/`，页面在 `frontend/src/pages/`，类型在 `frontend/src/types/index.ts`，API 客户端在 `frontend/src/api/client.ts`（Axios + JWT 拦截）。

## TLS 与安全

- 控制通道 TLS 默认开启，缺省自动生成 Ed25519 自签名证书（PEM，1 年有效期）；支持 `--tls-cert`/`--tls-key` 指定自定义证书
- 客户端默认 TOFU（`--tls-insecure true`）接受自签名；可经 `--tls-server-name` 指定 SNI
- API TLS 与 ACME（`instant-acme` + `hickory-proto`）支持自动续签与 80 端口重定向
- Web JWT 认证（`--admin-password` 启用时）、客户端接入 Token（`--client-auth-token` / `server_auth` 表）、下载端点的 `?token=` 查询参数校验
- 远程控制：服务端签发一次性 `session_id` + `token`（TTL 60s）并进入密钥派生，被控端默认 `Confirm` 接入确认；会话鉴权不依赖会合服务器

## 可观测性

- 质量监控：心跳 RTT/丢包/吞吐，评分 0–100，阈值告警（警告 RTT≥200ms/丢包≥5%，严重 RTT≥500ms/丢包≥15%），历史保留内存 60 分钟、DB 24 小时
- 流量：聚合与分钟级分桶，`stats` crate 负责收集与落库，SSE 推送到前端图表
- 日志：自定义 tracing Layer 同时写入内存环与 SQLite，API 支持分页/过滤/SSE
- 远程控制：会话统计角标（编码器/采集方式/耗时/码率/关键帧/补丁/端到端延迟/丢失重传等），被控端 `HostStats` 遥测

## LLM 网关 / 知识库 / Agent

- **LLM 网关**：`POST /v1/chat/completions`、`POST /v1/messages` 与 `POST /v1/responses`，provider/model/api-key/用量/model-groups（多模型 failover 与熔断），`compat` 工具调用改写
- **知识库**：`extractor`（PDF/Word/Excel/PPT→Markdown）→ `chunker` → `embedder`（远端）→ `store`（qdrant-edge shard）→ `retriever`（检索注入）→ `ingest`（后台任务）；SSE 事件流 `GET /api/knowledge/events?token=`
- **Agent**：WebSocket `GET /api/agent/ws`（含 `notifications/ws`、`terminal/ws`），workspace/session/message 持久化，per-workspace 执行锁与 per-session 回合锁，上下文压缩与自动标题，多角色子代理（`agent_roles`，`mode=subagent|primary|all`，工具白/黑名单、模型覆盖、`@role-name` 切换），记忆/技能/MCP

## 开发

### 后端

```bash
cargo check
cargo test -p rust-tunnel-common --lib
cargo test -p rust-tunnel-client --lib
cargo test -p rust-tunnel-server --lib                 # 无 RAG，快速
cargo test -p rust-tunnel-server --lib --features rag  # 含 RAG
cargo test -p rust-tunnel-remote --lib                 # 远程控制引擎单测
cargo test -p rust-tunnel-mac-video -p rust-tunnel-mac-capture -p rust-tunnel-mac-audio --lib
cargo test -p rust-tunnel-win-platform -p rust-tunnel-win-service -p rust-tunnel-win-video -p rust-tunnel-win-audio
cargo test                                             # 根 e2e（含 rag dev-dep）
cargo test -j 2                                        # 内存受限时
cargo clippy -p rust-tunnel-server
cargo run -p rust-tunnel-server --bin checkdb          # SQLite 诊断
```

### 前端

```bash
cd frontend
npm install
npm run dev          # Vite HMR，/api → localhost:3000
npm run build        # tsc + Vite
npm run lint         # ESLint --max-warnings 0
npm test             # Vitest (jsdom)
```

### 构建缓存

```bash
du -sh target
cargo clean -p rust-tunnel-server
cargo clean
```

Lint 基线（`[workspace.lints]`）：`clippy::pedantic = deny`（`doc_markdown = allow`），`unwrap_used`/`expect_used`/`panic`/`unwrap_in_result` = deny，`missing_docs = deny`。

## API 概览

完整路由见 [`crates/server/src/mgmt/api/mod.rs`](crates/server/src/mgmt/api/mod.rs)。

- 公开：`POST /api/login`、`GET /api/health`、`GET /api/knowledge/events`（SSE，`?token=`）、`GET /api/stats/stream`、`GET /api/logs/stream`、`GET /api/agent/ws`、`GET /api/preferences` 等；下载：`GET /api/client-downloads/:version/:file`、`GET /api/wiki-downloads/:version/:file`（`?token=` 校验）
- 受保护（设置密码时需 JWT）：`POST /api/logout`、`/api/clients`、`/api/server-auth`、`/api/stats/query`、`/api/stats/summary`、`/api/shadowsocks/*`、`/api/trojan/*`、`/api/remote-access`、`/api/mesh/*`、`/api/dns/*`、`/api/logs/*`、`/api/proxy/rules`、`/api/acme/*`、`/api/llm/*`、`/api/knowledge/*`、`/api/agent/*`、`/api/preferences`、`/api/settings` 等
- LLM：`/api/llm/gateway`、`/api/llm/providers`、`/api/llm/providers/:provider_id/models`、`/api/llm/models`、`/api/llm/api-keys`、`/api/llm/usage/*`、`/api/llm/model-groups/*`，以及 `POST /v1/chat/completions`、`POST /v1/messages`、`POST /v1/responses`
- 知识容器：`/api/knowledge` CRUD、`/api/knowledge/:id/docs`、`/api/knowledge/:id/query`、`/api/knowledge/:id/pages|graph|search`、`/api/knowledge/search`
- Agent：`/api/agent/workspaces`、`/api/agent/workspaces/:id/files|fs/*|git/*|github/*|sessions`、`/api/agent/sessions/:id`（含 `/model`、`/role`、`/archive`、`/messages`、`/export`）、`/api/agent/roles`、`/api/agent/default-model`

## CI/CD

GitHub Actions（见 [`.github/workflows/`](.github/workflows/)）：

- `ci.yml`（push/PR 到 `main` / 手动）— 推送阶段门禁：`windows-tests`（MSVC 跑 win-* 单测）、`windows-gnu-typecheck`（交叉 `x86_64-pc-windows-gnu` 检查/clippy win-* 与 `client-gui`）、`macos-check`（macOS crate 纯逻辑单测、登录 agent 只读策略测试、`client-gui` 类型检查与 clippy）
- `codeql.yml` — CodeQL 静态分析
- `release-server.yml`（手动）：前端构建 → `x86_64-unknown-linux-musl` 静态编译（`--features rag,embed-frontend`）→ 渲染并校验配置模板 → SCP 二进制 + systemd 服务 + 配置 → SSH 重启
- `release-client.yml`（tag `v*` / 手动）：**仅 CLI**，四平台矩阵（Linux musl、macOS x86_64/aarch64、Windows MSVC），SCP 到 `${DEPLOY_PATH}/client/<version>/`，`finalize-client` 合并 `SHA256SUMS` 并更新 `latest` 软链
- `release-client-gui-windows.yml`（tag `gui-win-v*` / `gui-v*` / 手动）：**仅 GUI 的 Windows 平台**，Windows（GNU）GUI exe + Windows（MSVC）无人值守服务 exe + Windows 单包 zip，`finalize-windows` 只合并 Windows 条目的校验和且不更新 `latest`
- `release-client-gui-macos.yml`（tag `gui-mac-v*` / `gui-v*` / 手动）：**仅 GUI 的 macOS 平台**，arm64 `.dmg` + 裸二进制（供自更新），`finalize-macos` 只合并 macOS 条目的校验和且不更新 `latest`。两个 GUI workflow 互相独立、可单独触发/重跑，产物都落到与 CLI 相同的 `${DEPLOY_PATH}/client/<version>/`（版本 = tag 去 `gui-win-` / `gui-mac-` / `gui-` 前缀）；推 `gui-v*` 兼容旧约定，两个平台同时触发但互不阻塞
- `release-wiki-client.yml`（tag `wiki-v*` / 手动）：Tauri 2 安装包（macOS aarch64/x86_64 `.dmg` + Windows `.msi`/NSIS `.exe`），重命名为 `wiki-desktop-<os>-<arch>[-setup].<ext>` 后 SCP 到 `${DEPLOY_PATH}/wiki/<version>/`，`finalize-wiki` 生成校验和与 `latest` 软链

客户端发布版本由 `scripts/resolve-release-version.sh` 从清单自动解析，tag 与 `Cargo.toml` 版本不一致时发布失败。部署为 systemd（[`contrib/rust-tunnel-server.service`](contrib/rust-tunnel-server.service)），两类归档经 `client_dist_dir` / `wiki_dist_dir` 以绝对路径只读暴露给 Web 下载页与客户端自更新。

## 相关文档

- [`REMOTE-ACCESS.md`](docs/remote/REMOTE-ACCESS.md) — 内置远程接入服务（端口/防火墙/客户端互控与安全模型）
- [`WINDOWS-SECURE-DESKTOP.md`](docs/windows/WINDOWS-SECURE-DESKTOP.md) — Windows 无人值守被控端（SYSTEM 服务 + 安全桌面）
- [`MACOS-REMOTE.md`](docs/macos/MACOS-REMOTE.md) / [`MACOS-UNATTENDED.md`](docs/macos/MACOS-UNATTENDED.md) / [`MACOS-LOGIN-AGENT.md`](docs/macos/MACOS-LOGIN-AGENT.md) — macOS 远程控制与登录窗口 agent
- [`ANDROID-REMOTE.md`](docs/android/ANDROID-REMOTE.md) — Android 平板控制器
- [`REMOTE-LATENCY-REVIEW.md`](docs/remote/REMOTE-LATENCY-REVIEW.md) — 远程控制数据面延迟审查
- [`PUNCH-STRATEGY.md`](docs/remote/PUNCH-STRATEGY.md) — 远程直连（打洞）能力提升方案
- [`WINDOWS-REMOTE-PERF.md`](docs/windows/WINDOWS-REMOTE-PERF.md) — Windows → Windows 4K60 流畅性排查与优化
- [`ANDROID-SURFACE-DECODE.md`](docs/android/ANDROID-SURFACE-DECODE.md) — Android 硬解 Surface 零拷贝输出改造
- [`docs/README.md`](docs/README.md) — 全部专题文档索引
- [`AGENTS.md`](AGENTS.md) — 面向 AI 编码代理的项目指南（结构与约定）

## 依赖

后端（节选，完整见 [`Cargo.toml`](Cargo.toml)）：`tokio`、`axum`/`tower-http`/`hyper`、`sqlx`/`chrono`/`uuid`、`rustls`/`tokio-rustls`/`rcgen`/`webpki-roots`、`shadowsocks`、`qdrant-edge`、`tantivy`/`comrak`/`petgraph`、`portable-pty`、`agent-client-protocol`（`unstable_elicitation`）、`hickory-proto`/`hickory-resolver`/`instant-acme`、`prost`/`ed25519-dalek`、`windows-sys` 等；VP9 4:4:4 使用 vendored 并打补丁的 `vendor/shiguredo_libvpx`。前端见 [`frontend/package.json`](frontend/package.json)。

## License

[MIT](LICENSE-MIT) OR [Apache-2.0](LICENSE-APACHE) 双许可，任选其一。

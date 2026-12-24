# AGENTS.md

本文件为 AI 编码代理提供 rust-tunnel 项目的完整指南。阅读本文件前不需要任何项目背景知识。

## 项目概述

rust-tunnel 是一个基于 Rust 的**客户端-服务器内网穿透与边缘代理平台**，采用公网服务端 + 内网客户端的架构，配有 React/TypeScript 的 Web 管理界面（可嵌入服务器二进制中）。

主要能力：

- **控制通道**：v2 协议，客户端以 `name` + `password` 注册到 `ClientRegistry`，支持心跳、RTT 测量、断线自动重连。
- **反向代理**：HTTP/TCP/UDP 规则，支持 SNI 解析、TLS 终止、轮询/加权负载均衡，后端可以是直连地址或内网客户端（通过控制通道隧道）。
- **Shadowsocks / Trojan 代理**：SS 支持 AES-256-GCM / ChaCha20-Poly1305；Trojan TLS 必需、SHA-224 认证、失败回退，支持独立监听或与反向代理共享端口。
- **内置 远程接入服务**：会合服务（21115/21116 TCP+UDP）+ 中继服务（21117 TCP），独立协议实现（非链接上游 AGPL 代码），支撑原生 远程接入 客户端接入与 rust-tunnel GUI 客户端互控。详见 `docs/remote/REMOTE-ACCESS.md`。
- **远程控制**：GUI 客户端之间互相远程桌面（协议 + 引擎在 `crates/remote`），Windows（WGC/DXGI 采集、NVENC/QSV H.264/H.265、脏矩形补丁、GPU 零拷贝、音频转发）与 macOS 14+（ScreenCaptureKit + VideoToolbox + AudioQueue）双平台被控端，Windows 无人值守模式（同一个 GUI exe 内的 SYSTEM 服务主机，设置页开关）、macOS 登录窗口只读 LaunchAgent，Android 平板作为纯控制端。
- **统一统计系统（StatsCollector）**：`client` / `proxy` / `shadowsocks` / `trojan` 四类实体的流量、速率、连接数，分钟级快照持久化，API 查询/汇总/SSE 实时推送。
- **Mesh 组网**：STUN（RFC 5389）打洞、P2P 直连与中继、服务注册。
- **嵌入式权威 DNS 服务器**：`*.tunnel.local` / `*.mesh.local` 域解析。
- **ACME 证书管理**：自动签发、续期，HTTP-01 与 DNS-01 挑战（Cloudflare/Aliyun/Tencent/Custom）。
- **LLM 网关**：OpenAI / Anthropic / Responses 三协议入口，provider / model / api-key / 用量管理、model-groups 故障转移与熔断、compat 工具调用改写。
- **统一知识容器（RAG）**：多格式提取（PDF/Word/Excel/PPT→Markdown）→ 分块 → 远端 embedding → qdrant-edge 向量 + 页面图谱双索引。
- **AI Agent 工作台**：WebSocket 回合流，ACP 主路径 + 自研 runner 回退，经隧道在内网客户端执行工具（shell/read/write/patch/list/search/git/code_outline…）、审批矩阵、多角色子代理、记忆与技能。
- **客户端自更新**：经控制通道下发版本通告与 256 KiB 分片，SHA-256 校验后替换单 exe；无人值守实例就地换入后退出，服务主机自动拉起新版本实例。
- **桌面托盘客户端**：`crates/client-gui`（eframe/egui + winit + tray-icon）。
- **Wiki 桌面端**：Tauri 2（`wiki-desktop-ui` + `wiki-core`/`wiki-serve`）。
- **Android 平板控制端**：`android/`（Kotlin/Compose）+ `crates/android-jni` / `android-video` / `controller-core`。

> **历史变更**：旧版 `--forward` 端口转发已移除，客户端注册后需在 Web 管理界面创建 `backend = client` 的反向代理规则暴露内网服务；客户端 CLI 为 `--server`、`--password`、`--name`。

## 技术栈

**后端（Rust，Cargo workspace：根元包 + 25 个 crate）**

- 根元包 `rust-tunnel` 仅托管 e2e 集成测试（`tests/`）；根包 `default = ["rag"]` 仅为让集成测试默认开启 RAG feature（根包无 lib/bin）。
- 异步运行时 Tokio；二进制用 `anyhow`，库用 `thiserror`。
- 控制消息：`bincode` + 4 字节大端长度前缀帧（最大 1 MiB）；远程控制数据面帧上限 16 MiB，独立的 `Lane` 多路复用与 `SESSION_PROTO_VERSION`（当前 12）。
- API：Axum 0.7 + `axum-extra` + `tower-http`，`serde_json`，SSE / WebSocket 流。
- TLS：rustls 0.23 + tokio-rustls + rcgen（Ed25519 自签证书）；`x509-parser` / `instant-acme`（ACME）。
- 数据库：sqlx 0.8 + SQLite（WAL）。
- 配置：clap 4 + figment（TOML + 环境变量）。
- 反向代理：hyper 1 + hyper-util + hyper-rustls + reqwest。
- 远程控制：`shadowsocks`、`qdrant-edge`（`rag` feature）、`agent-client-protocol`、`portable-pty`、`prost` + `ed25519-dalek`（远程接入协议）、vendored `shiguredo_libvpx`（VP9 4:4:4，见 `vendor/`）、Windows 裸 FFI 走 `windows-sys`、macOS 平台 crate 直连系统框架。
- 其他：`hickory-proto` / `hickory-resolver`、`jsonwebtoken`、`chrono`、`uuid`。

**前端（`frontend/`）**

- React 18 + TypeScript + Vite 5。
- TanStack Query v5、react-router-dom 6（`createBrowserRouter` + `ProtectedRoute`，路由级 lazy），无全局状态库。
- Tailwind CSS + Radix UI / shadcn 风格组件；Recharts、CodeMirror 6、xterm.js、streamdown。
- Axios（JWT 拦截器，`frontend/src/api/client.ts`）。
- 测试：Vitest + Testing Library（jsdom）。

**Android（`android/`）**

- Kotlin / Jetpack Compose（包名 `com.rusttunnel.controller`），只做控制端。
- JNI 桥与 EGL/GLES 渲染在 `crates/android-jni`，硬解在 `crates/android-video`，无头宿主在 `crates/controller-core`。JNI 契约真源：`android/JNI_CONTRACT.md`。

## 构建与常用命令

### 后端

```bash
cargo build                      # 调试构建（默认 feature，不编译 qdrant-edge）
cargo build -p rust-tunnel-server --features rag                     # 含 RAG 的完整构建
cargo build -p rust-tunnel-server --features rag,embed-frontend      # 发布形态（嵌入前端）
cargo check

cargo test -p rust-tunnel-common --lib
cargo test -p rust-tunnel-client --lib
cargo test -p rust-tunnel-server --lib                 # 服务端单测（无 RAG，快速）
cargo test -p rust-tunnel-server --lib --features rag
cargo test -p rust-tunnel-remote --lib                 # 远程控制引擎单测（纯协议，秒级）
cargo test -p rust-tunnel-mac-video -p rust-tunnel-mac-capture -p rust-tunnel-mac-audio --lib
cargo test -p rust-tunnel-win-platform -p rust-tunnel-win-service -p rust-tunnel-win-video -p rust-tunnel-win-audio
cargo test                       # 根目录：e2e 集成测试（dev-dep 带 rag feature）
cargo test -j 2                  # 内存受限时

cargo clippy --tests -- -D warnings   # 工作区 lint 为 deny（见「代码风格」）
cargo fmt --all

# 运行服务器
cargo run -p rust-tunnel-server --features rag -- --bind 0.0.0.0:8080 --api-bind 0.0.0.0:3000

# 运行 CLI 客户端
cargo run -p rust-tunnel-client -- --server localhost:8080 --password <token> --name my-client

# 运行桌面托盘客户端
cargo run -p rust-tunnel-client-gui

# SQLite 诊断
cargo run -p rust-tunnel-server --bin checkdb
```

Cargo feature（`rust-tunnel-server`，默认全关）：

- `rag` — 门控 qdrant-edge 与知识容器向量索引侧（`rust-tunnel-rag`、`rust-tunnel-llm/rag`、`rust-tunnel-agent/rag`）。
- `embed-frontend` — 通过 `rust-embed` 将 `frontend-dist/` 嵌入服务器二进制；不带该 feature 时静态页面路由不生效（`crates/server/src/mgmt/api/mod.rs` 的 `#[cfg(feature = "embed-frontend")]`）。
- 发布构建使用 `--features rag,embed-frontend`。

CLI 客户端参数：`--config`、`--server`、`--name`、`--password`、`--tls`、`--tls-server-name`、`--tls-insecure`、`--mesh`、`--mesh-name`、`--mesh-service`（可重复）、`--enable-agent`、`--agent-pty-port`、`--log`。

桌面客户端（`rust-tunnel-client-gui`）启动模式：默认为 GUI；`--instance`（无头被控实例，供 Windows 服务拉起）、`--login-agent` / `--install-login-agent` / `--uninstall-login-agent`（macOS 登录窗口只读 agent）、`--config <path>`、`--share <dir>`、`--download <dir>`、`--apply-update <target>`（内部自更新模式）。完整说明见 `docs/windows/WINDOWS-SECURE-DESKTOP.md`、`docs/macos/MACOS-LOGIN-AGENT.md`。

### 前端

node/npm 通过 nvm 安装。

```bash
cd frontend
npm install
npm run dev        # Vite 开发服务器，/api 代理到 localhost:3000
npm run build      # tsc 类型检查 + Vite 构建（输出 frontend/dist/）
npm run lint       # ESLint --max-warnings 0
npm test           # vitest run（jsdom）
```

构建产物复制到仓库根 `frontend-dist/`（gitignored）：

```bash
cd frontend && npm run build && rm -rf ../frontend-dist && cp -r dist ../frontend-dist
```

### Android 平板控制端

```bash
bash scripts/build-android-apk.sh              # cargo ndk 编译 libandroid_jni.so → Gradle assembleDebug
bash scripts/android-adb-test.sh help          # 真机测试辅助（ADB 安装/日志/性能 CSV）
```

详细环境变量、JNI 契约与真机验证矩阵见 `docs/android/ANDROID-REMOTE.md`。

### 平台探针（真机排障）

- Windows：`crates/win-video/src/bin/`（`capture-probe`/`decode-probe`/`encode-mft-probe`/`e2e-probe`/`mft-gpu-probe`/`mem-probe` 等）、`crates/win-audio/src/bin/probe.rs`。
- macOS：`mac-video-probe`、`capture-probe`、`mac-audio-probe`。

### 构建缓存治理

```bash
du -sh target
cargo clean -p rust-tunnel-server   # 定点清理单个 crate
cargo clean                          # 全量清空
```

## 仓库结构与模块划分

### Cargo workspace crate 一览（`crates/`）

| 目录 | 包名 | 职责 |
|---|---|---|
| `common` | `rust-tunnel-common` | 控制协议、TLS、错误、日志、STUN、mesh 类型、PTY/remote/update 桥接 trait |
| `client` | `rust-tunnel-client` | CLI 客户端 lib + bin：控制连接、隧道转发、日志、Agent 执行器（spawn/pty/llm_proxy） |
| `client-gui` | `rust-tunnel-client-gui` | 桌面托盘客户端（eframe/egui）+ 自更新 + 无人值守（`--service-run` 服务主机 / `--instance` 无头实例 / `--unattended-*` 提权助手）+ macOS 登录 agent |
| `server` | `rust-tunnel-server` | 服务端装配层：control_plane / mgmt / net / config / runtime，bins：`rust-tunnel-server`、`checkdb` |
| `remote` | `rust-tunnel-remote` | 远程控制协议 + 引擎（会话/加密/鉴权/信令/传输/打洞/可靠层/QoS/补丁/文件传输/审批/路径迁移），无平台或 UI 依赖 |
| `remote-access` | `rust-tunnel-remote-access` | 内置 远程接入 会合服务/中继服务 协议库（frame/proto/addr/key/peer/relay/rendezvous），不依赖任何本仓 crate |
| `controller-core` | `rust-tunnel-controller-core` | Android 无头控制器宿主（重连、引擎驱动、状态聚合） |
| `android-jni` | `rust-tunnel-android-jni` | Android JNI 桥 + EGL/GLES 渲染（`libandroid_jni.so`） |
| `android-video` | `rust-tunnel-android-video` | Android MediaCodec 硬解（H.264/H.265 → NV12） |
| `win-platform` | `rust-tunnel-win-platform` | Windows 平台层：可移植模块 + Win32 裸 FFI（采集/服务/进程/令牌/桌面/会话） |
| `win-service` | `rust-tunnel-win-service` | 无人值守服务主机库（编进 `rust-tunnel-client-gui`，含监督/安装助手）+ 兼容 CLI/探针 bin |
| `win-video` | `rust-tunnel-win-video` | Windows 硬件数据面：WGC/DXGI 采集、NVENC/MFT 编码、DXVA 解码、变化检测/补丁 |
| `win-audio` | `rust-tunnel-win-audio` | Windows 音频数据面：WASAPI loopback + AudioQueue 播放 + Opus |
| `mac-video` | `rust-tunnel-mac-video` | macOS 硬件编解码（VideoToolbox）+ 纯逻辑 |
| `mac-capture` | `rust-tunnel-mac-capture` | macOS 采集（ScreenCaptureKit）+ 光标形状 + 补丁 |
| `mac-audio` | `rust-tunnel-mac-audio` | macOS 系统音频采集 + AudioQueue 播放 + Opus |
| `protocols` | `rust-tunnel-protocols` | Shadowsocks / Trojan / 反向代理实现、共享监听与端口注册表 |
| `persistence` | `rust-tunnel-persistence` | SQLite 访问层（schema + 各领域 DB 操作） |
| `stats` | `rust-tunnel-stats` | 统一统计收集与持久化 |
| `pki` | `rust-tunnel-pki` | 证书、ACME、SNI 解析 |
| `llm` | `rust-tunnel-llm` | LLM 网关（openai/anthropic/responses 适配、provider/model/key、用量、model_groups、稳压器） |
| `rag` | `rust-tunnel-rag` | RAG 知识库（extractor/chunker/embedder/store/retriever/ingest/doc_store） |
| `agent` | `rust-tunnel-agent` | Agent 领域（runner/tools/executor/approval/session/title/compact/spawner/acp_bridge/llm_bridge/roles/skill/memory/wiki/mcp） |
| `wiki-core` / `wiki-serve` | `rust-tunnel-wiki-core` / `rust-tunnel-wiki-serve` | Wiki 核心（Markdown/全文检索/图谱）与服务（Tauri 2 后端 + Codex agent 侧车） |

依赖约束（必须遵守）：

- `common ← client`、`common ← server`、`common ← remote ← client-gui`；`remote-access` 不依赖任何本仓 crate。
- `win-platform ← win-service`；`win-video`/`win-audio`/`mac-video`/`mac-capture`/`mac-audio` 均**不得依赖 `remote`**（否则 libvpx 会被拖进服务 exe / MSVC 构建失败）。
- `rag` 为非默认 feature，门控 qdrant-edge 与向量索引侧。

### `crates/server/src/` — 服务端装配层

`lib.rs` 将拆分出去的 crate 以原路径 re-export（如 `db` → `rust_tunnel_persistence`、`llm` → `rust_tunnel_llm`、`agent` → `rust_tunnel_agent`、`protocols` → `rust_tunnel_protocols`），保持旧导入路径兼容。

- `control_plane/` — 控制平面
  - `server.rs` — `run_server` 入口，监听控制连接，TLS，消息分发。
  - `state.rs` — `ServerState`：端口、连接数、统计、数据库、日志、Mesh、DNS、反向代理、ACME、动态配置、AgentState 等。
  - `client_registry.rs` — `ClientRegistry`：v2 注册、认证、踢出、`open_tunnel`、版本门控。
  - `tunnel_stream.rs` — `ClientTunnelStream`，反向代理通过客户端隧道收发数据。
  - `remote.rs` — 远程控制会话签发与响应转发（`session_id` + 一次性 token，TTL 60s）。
  - `update.rs` — 客户端自更新：扫描 `client_dist_dir`、版本与文件分片下发。
  - `port_info.rs` / `acme_config.rs` — ShadowSocks/Trojan 端口与 ACME 运行时配置。
- `mgmt/` — 管理面
  - `api/` — Axum 路由：`mod.rs`、`login`/`clients`/`stats`/`logs`/`preferences`/`settings`/`shadowsocks`/`trojan`/`reverse_proxy`/`dns`/`mesh`/`acme`/`server_auth`/`remote-access`/`llm`/`llm_relay`/`client_downloads`/`static_files`，以及子模块 `agent/`（ws、sessions、workspaces、roles、skills、memory、github）与 `knowledge/`（sources、docs、pages、query_events）。
  - `auth.rs` — JWT 中间件；`logs.rs` — tracing Layer + SQLite；`stats.rs` — 统计装饰；`dynamic_config.rs` — DB 驱动的运行时动态配置。
- `net/` — `listener.rs` 已移至 `protocols`；`mesh/`（router/relay/stun）、`dns/`（registry/zone）。
- `config/` — `cli.rs`（clap）、`file.rs`（TOML）、`merge.rs`（合并校验）、`remote_access_validation.rs`、`mod.rs`（`ServerConfig`）。
- `remote_access_runtime.rs` — 远程接入会合/中继监听绑定与运行。
- `trojan_runtime.rs` — Trojan 运行时管理（ACME 证书解析、共享/独立模式、证书热更新）。

### `crates/protocols/src/`

- `shadowsocks.rs`、`trojan.rs`、`listener.rs`、`port_registry.rs`、`tunnel_opener.rs`。
- `reverse_proxy/`：`state.rs`、`rules.rs`、`router.rs`、`connector.rs`、`tcp_proxy.rs`、`upstream.rs`、`sni_sniff.rs`、`sni_resolver.rs`、`shared_listener.rs`、`llm_dispatch.rs`、`config.rs`、`error.rs`、`mod.rs`。

### `crates/client/src/`

- `control.rs` — 控制连接、TLS、注册、心跳、消息分发；`run_client` 入口。
- `proxy.rs` — 处理 `OpenTunnel`；`config.rs` — 三级配置；`logs.rs`/`log_buffer.rs`、`reconnect.rs`、`status.rs`。
- `agent/`、`spawn.rs`、`pty.rs`、`llm_proxy.rs` — Agent 在客户端侧执行（工具、进程 spawn、PTY、LLM 代理）。

### `crates/remote/src/` — 远程控制引擎

- `session.rs`（`SESSION_PROTO_VERSION = 12`，`Lane{Control,Screen,File,Audio}`，`Hello`/`HelloAck`/`DisplayInfo` 字节形状冻结）、`crypto.rs`（X25519 + ChaCha20-Poly1305，token 进 KDF）、`auth.rs`（HMAC-SHA256 握手，8 字节长度前缀）、`signaling.rs`、`transport.rs`（`TransportPath{Direct,Relay,Punch}`）、`reliable.rs`（UDP 打洞可靠层）、`punch.rs`、`nat.rs`、`migrate.rs`（会话内路径迁移）、`controller.rs` / `controlled.rs`、`screen.rs`、`video.rs`（VP9 4:4:4）、`qos.rs`、`codec.rs`、`file.rs`、`transfer.rs`、`approval.rs`、`manager.rs`、`clock.rs`、`latency.rs`、`stats.rs`、`input_buffer.rs`。

### `crates/client-gui/src/`

- `main.rs`（启动模式解析）、`app.rs`、`tray.rs`、`tray_worker.rs`、`instance.rs`、`service_ui.rs`、`service_watch.rs`、`login_agent.rs`、`ui/`（status/mappings/settings/logs/remote/session_window/update/theme/widgets…）。
- `remote/` — 平台适配（`windows.rs`、`macos.rs`、`linux.rs`、`win_video.rs`、`win_hybrid.rs`、`win_desktop.rs`、`win_cursor.rs`、`mac_*`、`nv12_renderer.rs`、`nv12_fsr.rs`、`nv12_cas_ab.rs`、`view_scale.rs`、`audio.rs`、`clipboard_sync.rs`、`desktop_follow.rs`、`encoder_reuse.rs`、`input_queue.rs`、`reconnect.rs`）。
- `autostart.rs`、`prefs.rs`、`config_store.rs`、`notify.rs`、`preview.rs`、`mem.rs`。

### 前端结构（`frontend/src/`）

- `pages/` — AcmePage、AgentPage、ClientDetailPage、ClientsPage、DashboardPage、DnsPage、DownloadsPage、ErrorPage、KnowledgePage、LLMPage、LoginPage、LogsPage、MeshPage、NotFoundPage、ReverseProxyPage、RemoteAccessPage、SettingsPage、ShadowsocksPage、TrojanPage。
- `components/` — `ui/`（shadcn 基础）、`layout/`、`shared/`（ChartContainer、StatCard、TimeRangeSelector、MobileBottomNav）、`agent/`、`knowledge/{source,wiki}/` 及功能组件。
- `api/` — `client.ts`（Axios + JWT 拦截器）、`hooks.ts`；`types/index.ts`；路径别名 `@` → `./src`。

### 集成测试（根 `tests/`）

`tests/common/`（`TestHarness`、带 JWT 的 reqwest 封装、echo 服务、`wait_until`）与用例：`tunnel_basic`、`tunnel_reconnect`、`api_auth`、`api_preferences`、`api_sse`、`config_persist`、`stats_client`、`stats_proxy`、`stats_ss_trojan`、`trojan_domain`、`llm_gateway`、`llm_failover`、`rag_multiformat`、`agent_basic`、`agent_memory`、`agent_skill`、`acp_spawn_probe`、`opencode_mcp_probe`、`remote_session`（远程控制端到端）、`remote_access_server`（远程接入协议端到端）。

## 配置

### 参考文件

- `config/server.example.toml` — 服务器完整参考配置。
- `config/client.example.toml` — 客户端参考配置。
- `contrib/config.toml.template` — 部署模板（CI 渲染敏感占位符并校验）。
- `contrib/rust-tunnel-server.service` — systemd 单元。
- `.env.example` — 环境变量示例。

优先级（高 → 低）：**命令行参数 > 环境变量 > TOML 配置文件 > 默认值**。例外：远程接入 配置一旦落库（打开过开关）即以 DB 为唯一事实来源，配置文件只做首次 seed。

### 服务器关键配置项（`crates/server/src/config/mod.rs`）

- `control_addr`（默认 `0.0.0.0:8080`）、`api_addr`（默认 `0.0.0.0:3000`）
- `admin_password`、`jwt_secret`、`client_auth_token`
- `tls`、`tls_cert`、`tls_key`、`log`、`db_path`（默认 `./data/rust-tunnel.db`）
- `client_dist_dir`、`wiki_dist_dir` — 只读产物归档目录（下载页 + 自更新源）
- `ss_*`、`trojan_*`、`dns_*`、`reverse_proxy_*`、`api_tls`、`api_domain`、`acme_*`
- `remote_access_*` — `remote_access_enabled`、`remote_access_rendezvous_port`（默认 21116，NAT 探测 = 此值 - 1）、`remote_access_relay_port`（默认 21117）、`（已移除）`、`remote_access_relay_server`、`remote_access_always_use_relay`、`remote_access_local_ip`、`remote_access_mask`、`remote_access_bind_addr`

### 客户端关键配置项

- CLI：`server`、`password`、`name`、`tls` / `tls_server_name` / `tls_insecure`、`mesh` / `mesh_name` / `mesh_services`、`enable_agent` / `agent_pty_port`、`log`。
- GUI：配置落地平台标准目录，偏好存 `GuiPrefs`（包括远程接入确认策略 `remote_approval`、音频/剪贴板/画质/渲染器/H.265 开关等）。

## 测试

### 单元测试

位于各 crate 的 `src/` 内（`#[cfg(test)] mod tests`）。workspace lint 对生产代码启用 `unwrap_used`/`expect_used`/`panic`/`unwrap_in_result = deny`，各 crate `lib.rs` 头部用 `#![cfg_attr(test, allow(...))]` 为测试豁免。

### 集成测试（`tests/`，规范详见 `tests/README.md`）

内进程端到端测试：每个用例通过 `tokio::spawn` 启动 `run_server` + `run_client`，绑定 `127.0.0.1:0` 随机端口，独立 tempdir。

```bash
cargo test --tests                    # 全部集成测试
cargo test --test tunnel_basic        # 指定文件
```

**集成测试硬性规矩**（写新用例必须遵守）：

1. **禁止 `tokio::time::sleep`**，一律用 `common::wait_until("desc", || async { ... })`。
2. 每个 test 必须用 `tokio::time::timeout(15s, ...)` 包裹，防止 hang 阻塞 CI。
3. 不要在测试中修改产品代码来迁就断言；行为不符时先 `curl` 核对真实响应。
4. 每个 test 使用独立端口和独立 tempdir，保证可并行。
5. 对 API 响应字段的断言，先用 `curl | jq` 校对真实字段名。
6. 远程控制引擎 / 协议相关改动必须保证 `crates/remote` 的机械锁测试全部通过（线协议字节冻结、判别式稳定、vendor 补丁清单等）。

### 前端测试

`npm test`（Vitest），现有 `DashboardPage`、`AgentPage`、`KnowledgePage`、`DownloadsPage`、`RemoteAccessPage` 等测试。

## API 概览

完整路由定义见 `crates/server/src/mgmt/api/mod.rs`（Router 构建在 `run_api_server` 中）。

- 公开（无认证）：`POST /api/login`、`GET /api/health`、`GET /api/stats/stream`（SSE）、`GET /api/logs/stream`（SSE，`?token=`）、`GET /api/knowledge/events`（SSE，`?token=`）、`GET /api/agent/ws`、`GET /api/agent/notifications/ws`、`GET /api/agent/terminal/ws`、`GET /api/preferences`、产物下载 `GET /api/client-downloads/:version/:file`、`GET /api/wiki-downloads/:version/:file`（`?token=`）。
- 受保护（`admin_password` 设置时需 JWT Bearer）：
  - `/api/logout`、`/api/stats/query`、`/api/stats/summary`
  - `/api/clients`（列表/备注/删除/踢下线）、`/api/server-auth`、`/api/server-auth/rotate`
  - `/api/shadowsocks`、`/api/trojan`、`/api/remote-access`（配置与状态，密钥仅回 `key_set`）
  - `/api/mesh*`、`/api/dns/*`、`/api/logs*`、`/api/proxy/rules*`、`/api/acme/*`、`/api/settings*`、`/api/preferences`
  - `/api/llm/*`（gateway/providers/models/api-keys/usage/model-groups）+ 网关入口 `POST /v1/chat/completions`、`POST /v1/messages`、`POST /v1/responses`
  - `/api/knowledge*`（CRUD、docs、query、pages、graph、search、test-embedding）
  - `/api/agent/*`（workspaces、fs/git/github/sessions、roles、skills、memory、default-model）
  - `/api/client-downloads`、`/api/wiki-downloads`（列表，需 JWT）
- 静态前端：`/*path` → `serve_static`（仅 `embed-frontend` feature 启用时）。

## 代码风格与约定

- **Lint 基线（`[workspace.lints]`，全部 deny）**：`clippy::pedantic`、`unwrap_used`、`expect_used`、`panic`、`unwrap_in_result`、`missing_docs`（`doc_markdown` 为 allow）。新增违反必须就地修正，或用 `#[expect(lint, reason = "中文理由")]` 显式豁免。**新代码不应新增任何警告。**
- 格式化：rustfmt 默认配置，CI 不强制但提交前应 `cargo fmt --all`。
- 状态共享：`Arc<Mutex<T>>` / `tokio::sync::Mutex` / `RwLock`；控制消息分发用 `tokio::sync::mpsc`。
- 错误处理：库代码返回 `TunnelResult<T>`（thiserror），二进制入口用 `anyhow::Result`。
- 日志：统一用 `tracing`（不用 `println!`）；服务器日志经 `LogLayer` 持久化到 SQLite；客户端日志经 `LogBatch` 转发。
- 注释与文档主要使用中文；所有 `pub` 项必须有文档注释（`missing_docs = deny`）。
- 前端：ESLint `--max-warnings 0`；提交前跑 `npm run lint` 和 `npm run build`。
- **线协议向后兼容**：`ControlMessage` / `SessionMessage` 变体只追加在末尾；`Hello`/`HelloAck`/`DisplayInfo` 字节形状冻结；新 S→C 推送必须过版本门控（`MIN_REMOTE_CLIENT_VERSION` / `MIN_UPDATE_CLIENT_VERSION` 等，见 `crates/agent/src/runner/version_gate.rs`）；数据面 `SESSION_PROTO_VERSION` 两端硬相等。
- **客户端抬版**：`crates/client`、`crates/client-gui`、`crates/win-platform`、`crates/win-service` 四者版本同步抬；发布 tag 必须与清单版本一致（`scripts/resolve-release-version.sh` 校验）。
- `vendor/shiguredo_libvpx/` 为打补丁的第三方 crate（7 处 `PATCH:` 补丁），改动需同步 `crates/remote/tests/vendor_patches.rs` 机械锁。
- 设计/交付文档放 `docs/`（按主题分目录，索引见 [`docs/README.md`](docs/README.md)）：`docs/remote/REMOTE-ACCESS.md`、`docs/windows/WINDOWS-SECURE-DESKTOP.md`、`docs/macos/MACOS-REMOTE.md`、`docs/macos/MACOS-UNATTENDED.md`、`docs/macos/MACOS-LOGIN-AGENT.md`、`docs/android/ANDROID-REMOTE.md`、`docs/remote/REMOTE-LATENCY-REVIEW.md`。

## 安全注意事项

- 控制通道 **TLS 默认开启**；服务器无证书时自动生成 Ed25519 自签证书存于 `./data/tls/`。客户端默认 TOFU（`tls_insecure = true`），生产环境应使用受信证书并关闭。
- `admin_password`、`jwt_secret`、`password`、SS/Trojan 密码、`（已移除）`、LLM 提供商 Key 均为敏感配置。**不要把真实凭据提交进仓库**（`server.toml`、`client.toml`、`.env`、`data/` 已 gitignore）。
- 未设置 `jwt_secret` 时服务器自动生成，重启后旧 token 失效——预期行为。
- 远程控制：会话鉴权不依赖 会合服务（服务端签发 `session_id` + 一次性 token 进 KDF）；被控端默认 `Confirm` 接入确认；`PendingApproval` 绝不持有 token；`file.rs` 沙箱路径需语法与 canonicalize 双层校验。
- 无人值守服务以 SYSTEM 运行，登录时使用的 exe 副本必须位于仅 SYSTEM + Administrators 可写的 `%ProgramFiles%\rust-tunnel\`；`win-platform` 不得依赖 `remote`。
- 控制端口（`--bind`）与反向代理/远程暴露端口必须不同。
- 远程接入 监听端口固定为 21115/21116/21117（21116 UDP 是打洞关键），不参与 `PortRegistry`/SNI 路由。

## CI/CD 与部署

GitHub Actions（`.github/workflows/`）：

- `ci.yml` — push/PR 到 `main` + 手动：
  - `windows-tests`（windows-latest）：`cargo test -p rust-tunnel-win-platform -p rust-tunnel-win-service -p rust-tunnel-win-video -p rust-tunnel-win-audio`
  - `windows-gnu-typecheck`（ubuntu-latest）：`cargo check` + `cargo clippy -- -D warnings` 交叉到 `x86_64-pc-windows-gnu`，覆盖 win-* 与 `client-gui`（出厂 Windows GUI 即此 target）
  - `macos-check`（macos-latest）：macOS crate 纯逻辑单测、登录 agent 只读策略测试、`client-gui` 类型检查与 clippy
- `codeql.yml` — CodeQL 静态分析。
- `release-server.yml`（手动）：Node 构建前端 → `x86_64-unknown-linux-musl` 静态编译 `rust-tunnel-server --features rag,embed-frontend` → 渲染并校验 `contrib/config.toml.template` → SCP 二进制 + systemd 单元 + 配置 → SSH 重启。
- `release-client.yml`（tag `v*` / 手动）：**仅 CLI**，Linux musl / macOS x86_64+aarch64 / Windows MSVC，落到 `${DEPLOY_PATH}/client/<version>/`，合并 `SHA256SUMS` 并更新 `latest`。
- `release-client-gui-windows.yml`（tag `gui-win-v*` / `gui-v*` / 手动）：**仅 GUI 的 Windows 平台**，Windows（GNU）单 exe（+ 兼容旧客户端的独立服务 exe）+ 单包 zip，落到 `${DEPLOY_PATH}/client/<version>/`（版本 = tag 去 `gui-win-` 前缀）；不更新 `latest`。
- `release-client-gui-macos.yml`（tag `gui-mac-v*` / `gui-v*` / 手动）：**仅 GUI 的 macOS 平台**，arm64 dmg + 裸二进制（供自更新），落到同一 `${DEPLOY_PATH}/client/<version>/`（版本 = tag 去 `gui-mac-` 前缀）；不更新 `latest`。Windows 与 macOS 两个 workflow 互相独立、可分开部署/重跑；推 `gui-v*` 兼容旧约定，两个平台同时触发但互不阻塞。
- `release-wiki-client.yml`（tag `wiki-v*` / 手动）：Tauri 2 安装包（macOS dmg + Windows msi/NSIS exe）落到 `${DEPLOY_PATH}/wiki/<version>/`。

部署使用 systemd（`contrib/rust-tunnel-server.service`，工作目录 `/opt/rust-tunnel`，配置 `/etc/rust-tunnel/config.toml`）。

## 注意事项

- `frontend-dist/` 是构建产物目录，不要手动编辑。
- `data/` 中的 SQLite、TLS 证书、WAL 为运行时数据，已 gitignore。
- `CLAUDE.md` 与本文件并存（CLAUDE.md 含大量历史设计细节，但 crate 划分部分已过时：目前 25 个 crate，以本文件与 `Cargo.toml` 为准）。
- 交付/设计文档放 `docs/`（按主题分目录，索引见 [`docs/README.md`](docs/README.md)）。
- 专题文档：`docs/remote/REMOTE-ACCESS.md`（远程接入 服务与客户端互控）、`docs/windows/WINDOWS-SECURE-DESKTOP.md`（SYSTEM 服务与安全桌面）、`docs/macos/MACOS-REMOTE.md`、`docs/macos/MACOS-UNATTENDED.md`、`docs/macos/MACOS-LOGIN-AGENT.md`、`docs/android/ANDROID-REMOTE.md`、`docs/remote/REMOTE-LATENCY-REVIEW.md`。
- 开发时建议使用 worktree 隔离，并使用 subagent 进行代码开发。

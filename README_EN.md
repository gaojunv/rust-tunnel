# Rust Tunnel

[简体中文](README.md) | **English**

A Rust-based client-server intranet penetration and edge proxy platform with a React/TypeScript management UI. The server runs on the public internet and forwards traffic to intranet clients over an encrypted control channel. It also provides Shadowsocks / Trojan proxies, a reverse proxy (with direct and tunnel backends), embedded DNS / mesh service discovery, automatic ACME certificates, SQLite persistence, real-time observability, an LLM gateway (with a RAG knowledge base), an AI Agent workbench, as well as cross-platform **remote desktop control** and a built-in **remote-access rendezvous/relay service** (own protocol for this project's GUI/Android clients only).

## Features

- **Intranet penetration**: encrypted control channel (TLS on by default, self-signed Ed25519), client registration and tunnel multiplexing (`ClientConnector → ClientRegistry.open_tunnel → ClientTunnelStream`)
- **Reverse proxy**: rule-based routing with `Direct` (direct connect) and `Client` (tunnel) backends behind a unified `Connector` abstraction, supporting TCP/HTTP and SNI dispatch
- **Proxy protocols**: built-in Shadowsocks (AES-256-GCM / ChaCha20-Poly1305) and Trojan (TLS required, SHA-224 authentication, fallback camouflage)
- **Network infrastructure**: embedded authoritative DNS (`*.tunnel.local` / `*.mesh.local`), mesh service discovery, PKI/ACME auto-renewal, API TLS
- **Observability**: heartbeat-based RTT / packet loss / throughput, 0–100 quality score with alert thresholds; per-minute traffic buckets (retained 24h) plus aggregated stats; structured logs (tracing Layer → in-memory + SQLite, with pagination / filtering / SSE)
- **Remote desktop control**: GUI clients can control each other over session protocol v12 (X25519 + ChaCha20-Poly1305, P2P hole punching / direct / relay fallback, in-session path migration); H.265/H.264 4:2:0 hardware codecs with VP9 4:4:4 software fallback, dirty-rectangle incremental patches, audio forwarding, file transfer, clipboard sync, access confirmation, multi-monitor
  - **Windows host**: WGC/DXGI capture → GPU zero-copy → NVENC / Media Foundation hardware encoding, WASAPI loopback + Opus audio; unattended mode (a SYSTEM service host built into the same GUI binary, toggled in Settings) covers the lock/login screen and elevated windows
  - **macOS host** (14+): ScreenCaptureKit capture/patches/cursor, VideoToolbox codecs, system audio + AudioQueue + Opus; read-only LaunchAgent for the login window (macOS 14.4+)
  - **Android tablet controller**: `android/` (Kotlin/Compose) + JNI/EGL rendering + MediaCodec hardware decoding; controller only, never controlled
- **Built-in remote-access service**: rendezvous (21116 TCP+UDP, NAT probe 21115) and relay (21117 TCP) in the same process; own protocol with magic-prefixed frames, clients addressed by client name (no remote ID or server key)
- **Client self-update**: version announcements and 256 KiB chunks delivered over the control channel, SHA-256 verified, GUI and unattended service updated in pairs
- **LLM gateway**: OpenAI / Anthropic / Responses protocol endpoints, provider / model / api-key / usage / model-groups (failover and circuit breaking) management, `compat` tool-call rewriting
- **Unified knowledge container**: multi-format extraction (PDF/Word/Excel/PPT → Markdown) → chunking → remote embedding → dual indexing with qdrant-edge vectors + page graph; background ingestion, reindexing, retrieval preview, and cross-source search
- **AI Agent workbench**: WebSocket turn streaming, ACP primary path plus runner fallback, in-tunnel tool execution (shell / read / write / patch / list / search / git / code_outline / read_symbol / task, etc.), approval matrix, multi-role sub-agents, memory and skills, context compaction and automatic titles
- **Management UI**: Axum + `rust-embed` embedded frontend, JWT authentication, artifact archive downloads (client / wiki-desktop)
- **Desktop client**: `crates/client-gui` tray client (winit + tray-icon + eframe/egui, five tabs: Status / Mappings / Settings / Logs / Remote)
- **Wiki desktop**: packaged with Tauri 2 (`wiki-desktop-ui` + `wiki-core` / `wiki-serve`), Markdown + full-text search + graph + Codex agent sidecar

## Architecture

### Cargo Workspace

The root meta-crate `rust-tunnel` hosts only the `tests/` e2e tests and contains no implementation code; the implementation is spread across 25 crates:

| crate | description |
|---|---|
| `crates/common` | protocol / TLS / error / logging / STUN / mesh types + remote/update bridge traits |
| `crates/client` | CLI client lib + bin (control channel, tunnel forwarding, config, Agent executor) |
| `crates/client-gui` | desktop tray client (eframe/egui) + remote-control platform adapters + self-update + unattended instance + macOS login agent |
| `crates/server` | server assembly (`control_plane` / `mgmt` / `net` / `config` / runtime); bins: `rust-tunnel-server`, `checkdb` |
| `crates/remote` | remote-control protocol + engine (session / crypto / auth / signaling / punching / reliable layer / QoS / patches / file transfer / path migration), no platform or UI dependencies |
| `crates/remote-access` | built-in remote-access rendezvous/relay protocol library (independent; depends on no other workspace crate) |
| `crates/controller-core` | Android headless controller host (reconnect / engine driver / state aggregation) |
| `crates/android-jni` / `android-video` | Android JNI bridge + EGL/GLES rendering / MediaCodec hardware decoding |
| `crates/win-platform` / `win-service` | Windows platform layer (raw Win32 FFI) / unattended service host library (compiled into `rust-tunnel-client-gui`, legacy CLI kept) |
| `crates/win-video` / `win-audio` | Windows capture/codec hardware data plane / WASAPI loopback + Opus audio |
| `crates/mac-video` / `mac-capture` / `mac-audio` | macOS VideoToolbox / ScreenCaptureKit / system audio + AudioQueue + Opus |
| `crates/protocols` | Shadowsocks / Trojan / reverse-proxy implementations, shared listeners, port registry |
| `crates/persistence` | SQLite access layer |
| `crates/stats` | statistics collection and persistence |
| `crates/pki` | certificates, ACME, SNI resolution |
| `crates/llm` | LLM gateway (openai / anthropic / responses adapters, provider / model / key, usage, model_groups) |
| `crates/rag` | RAG knowledge base (extractor / chunker / embedder / store / retriever / ingest) |
| `crates/agent` | agent domain (runner / tools / executor / approval / session / compact / spawner / acp_bridge / llm_bridge / roles / skill / memory / mcp) |
| `crates/wiki-core` / `wiki-serve` | wiki core (Markdown / full-text search / graph) and service (Tauri 2 backend + Codex agent sidecar) |

Dependencies flow one way: `common ← client`, `common ← server`, `common ← remote ← client-gui`; the `win-*` / `mac-*` platform data-plane crates **must not depend on `remote`** (to keep libvpx out of the service exe and the MSVC build). `rag` is a non-default feature (gating qdrant-edge and the vector-index side).

### Core Data Flows

**Intranet penetration**

1. The client registers over the TLS control channel with `Register{protocol_version:2, name, password, version}`
2. Pipe routing is defined by reverse-proxy rules managed via the Web UI (`kind=Direct` connects directly to the outside; `kind=Client` goes through a tunnel into the intranet)
3. `ClientConnector → ClientRegistry.open_tunnel → ClientTunnelStream` builds an `AsyncRead/Write` stream over the control channel
4. The reverse proxy's TCP/HTTP handlers invoke the unified `Connector` trait without caring about the backend type

**Remote control**

1. Once remote access is enabled, the server sends `RemoteCapability` over the encrypted control channel (version-gated)
2. The controller initiates → the server issues a `session_id` + one-time `token` (TTL 60s) and notifies both ends → the host approves or rejects per its access-confirmation policy
3. The data plane connects via the built-in remote-access rendezvous/relay: **P2P hole punching → LAN direct → relay fallback**, and an active session can migrate from relay to punched/direct paths
4. Session frames are multiplexed over `Lane{Control,Screen,File,Audio}`; after the `Hello` plaintext handshake the session runs under X25519 + ChaCha20-Poly1305

## Installing Rust

**macOS / Linux:**
```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source $HOME/.cargo/env
```
**Windows:** download and run [rustup-init.exe](https://rustup.rs/)

The frontend requires Node.js (installation via nvm is recommended); the Android controller additionally requires JDK 17 and the Android SDK/NDK (see `docs/android/ANDROID-REMOTE.md`).

## Building

```bash
cargo build                      # debug build (qdrant-edge excluded by default)
cargo build -p rust-tunnel-server --features rag              # full build with RAG
cargo build -p rust-tunnel-server --features rag,embed-frontend  # with embedded frontend (release form)
cargo check
cargo clippy -p rust-tunnel-server
```

The embedded frontend artifacts are packed into the binary from `frontend-dist/` (gitignored) via `rust-embed`:

```bash
cd frontend && npm install && npm run build
rm -rf ../frontend-dist && cp -r dist ../frontend-dist
```

## Usage

### Server

```bash
# Basic (TLS on by default; self-signed certificate auto-generated)
cargo run -p rust-tunnel-server --features rag -- --bind 0.0.0.0:8080

# Custom config and ports
./rust-tunnel-server --config /path/to/config.toml --bind 0.0.0.0:8080 --api-bind 0.0.0.0:3000

# Enable Shadowsocks / Trojan / DNS / reverse proxy / ACME (also configurable in the Web UI or TOML)
./rust-tunnel-server --ss-enabled true --ss-port 8388 --ss-cipher aes-256-gcm --ss-password <pwd> \
  --trojan-enabled true --trojan-port 443 --trojan-password <pwd> --trojan-fallback 127.0.0.1:80 \
  --dns-enabled true --dns-bind 0.0.0.0:53

# Enable the built-in remote-access rendezvous/relay (default ports 21116/21117, NAT probe 21116-1)
./rust-tunnel-server --remote-access-enabled true
```

Common arguments (see `--help` for the full list):

- `--config <PATH>` — TOML config file
- `--bind <ADDR>` — control channel listener (default `0.0.0.0:8080`)
- `--api-bind <ADDR>` — API/Web listener (default `0.0.0.0:3000`)
- `--admin-password <PWD>` / `--jwt-secret <SECRET>` / `--client-auth-token <TOKEN>`
- `--tls / --tls-cert / --tls-key` — control channel TLS (on by default; `data/tls/*` auto-generated when unset)
- `--db-path <PATH>` — SQLite path (default `./data/rust-tunnel.db`, WAL mode)
- `--client-dist-dir / --wiki-dist-dir` — read-only archive directories (populated by CI, consumed by the downloads page and client self-update)
- `--ss-enabled / --ss-port / --ss-cipher / --ss-password`
- `--trojan-enabled / --trojan-port / --trojan-password / --trojan-fallback`
- `--remote-access-enabled / --remote-access-rendezvous-port / --remote-access-relay-port / --remote-access-relay-server / --remote-access-always-use-relay / --remote-access-bind-addr`
- `--dns-enabled / --dns-bind / --dns-tunnel-domain / --dns-mesh-domain`
- `--reverse-proxy-enabled / --reverse-proxy-max-connections / --reverse-proxy-connection-timeout / --reverse-proxy-buffer-size`
- `--api-tls / --api-domain`
- `--acme-enabled / --acme-server-url / --acme-cert-dir / --acme-auto-renew / --acme-renewal-check-interval / --acme-renewal-days-before-expiry / --acme-email / --acme-tos-agreed`
- `--log <LEVEL>` — trace / debug / info / warn / error

> The release form uses `contrib/config.toml.template` as the deployment template (placeholders are rendered and validated in CI).

### Client (CLI)

The client follows a zero-config paradigm and no longer uses `--forward`; forwarding is defined by the server's reverse-proxy rules, and the client only needs to register and carry tunnels.

```bash
# Basic
cargo run -p rust-tunnel-client -- --server example.com:8080 --password <client_token> --name home-nas

# TLS control (on by default; TOFU accepts self-signed certificates)
./rust-tunnel-client --server example.com:8080 --password <token> --tls true --tls-insecure true

# Mesh and Agent executor
./rust-tunnel-client --server example.com:8080 --password <token> --mesh home --mesh-name nas \
  --mesh-service db:mysql:localhost:3306 --enable-agent --agent-pty-port 45631

# Config file
./rust-tunnel-client --config /path/to/client.toml
```

Arguments: `--server <host:port>` (required), `--password <token>` (required), `--name <name>` (defaults to hostname), `--tls` / `--tls-server-name` / `--tls-insecure`, `--mesh` / `--mesh-name` / `--mesh-service` (repeatable), `--enable-agent` / `--agent-pty-port`, `--log`, `--config`.

See [`config/client.example.toml`](config/client.example.toml) for a `client.toml` example.

### Desktop Tray Client (GUI)

```bash
cargo run -p rust-tunnel-client-gui
```

Native tray + eframe with five tabs (Status / Mappings / Settings / Logs / Remote). Configuration is stored in the platform-standard directory (macOS `~/Library/Application Support` / Windows `%APPDATA%` / Linux `~/.config`), with keyring, auto-start, and tray-resident support.

Other launch modes:

- `--instance` — headless controlled instance (launched by the Windows unattended service, see `docs/windows/WINDOWS-SECURE-DESKTOP.md`)
- `--login-agent` / `--install-login-agent` / `--uninstall-login-agent` — macOS login-window read-only agent (see `docs/macos/MACOS-LOGIN-AGENT.md`)
- `--config` / `--share <dir>` / `--download <dir>` — custom config, shared directory, download directory
- `--apply-update <target>` — internal self-update replacement mode

**Remote control**: in the Remote tab enable "Allow remote control" and pick an access-confirmation policy; the controller enters the peer's client name to connect. Supports full control / view-only / file-transfer-only, multi-monitor, quality presets, H.265/H.264 hardware codecs, audio forwarding, clipboard sync, upscaling algorithms (FSR1 / bilinear+CAS), lock screen, and a stats badge.

**Client self-update**: the server scans `client_dist_dir` for the highest version, announces it over the control channel and sends GUI chunks (plus the unattended service exe for clients ≥ 0.20.0), verifies SHA-256, then replaces and restarts. The Settings page has an auto-check toggle.

### Remote Control Platforms

| Platform | Role | Capabilities / docs |
|---|---|---|
| Windows | Host + controller | WGC/DXGI + GPU zero-copy + NVENC/QSV H.264/H.265 + WASAPI audio; unattended SYSTEM service covers lock/login screens, see [`WINDOWS-SECURE-DESKTOP.md`](docs/windows/WINDOWS-SECURE-DESKTOP.md) |
| macOS 14+ | Host + controller | VideoToolbox + ScreenCaptureKit + system audio; lock screen controllable, login window read-only LaunchAgent, see [`MACOS-REMOTE.md`](docs/macos/MACOS-REMOTE.md), [`MACOS-LOGIN-AGENT.md`](docs/macos/MACOS-LOGIN-AGENT.md), [`MACOS-UNATTENDED.md`](docs/macos/MACOS-UNATTENDED.md) |
| Windows / macOS / Linux | Controller | GUI client; Linux is controller-only (no host platform layer) |
| Android | Controller only | Kotlin/Compose tablet controller, MediaCodec hardware decoding first, never controlled, see [`ANDROID-REMOTE.md`](docs/android/ANDROID-REMOTE.md) |

### Android Tablet Controller

```bash
bash scripts/build-android-apk.sh          # cargo ndk builds libandroid_jni.so + Gradle assembleDebug
bash scripts/android-adb-test.sh help      # on-device install / logs / perf collection helper
```

### Built-in Remote-Access Service

Once `remote_access_enabled` is turned on (or toggled on the Web "Remote Control" page), this project's GUI/Android clients can control each other by client name (users never touch IDs, keys or public keys). Default ports 21116/21117 (NAT probe 21116-1, 21116 UDP is essential for hole punching); configuration is persisted in `remote_access_config`. It uses an own protocol and is not compatible with third-party remote-desktop clients. See [`REMOTE-ACCESS.md`](docs/remote/REMOTE-ACCESS.md) for details.

### Wiki Desktop

Located in `wiki-desktop-ui` (Tauri 2). Artifacts are built by [`release-wiki-client.yml`](.github/workflows/release-wiki-client.yml) on `wiki-v*` tags as macOS `.dmg` and Windows `.msi` / `.exe` installers.

## Configuration

Three-level priority: **CLI > environment variables > TOML config file > defaults** (remote-access config is persisted in the DB once saved — the config file only seeds it the first time).

- Server TOML reference: [`config/server.example.toml`](config/server.example.toml)
- Client TOML reference: [`config/client.example.toml`](config/client.example.toml)
- Environment variable examples: [`.env.example`](.env.example)
- Deployment template: [`contrib/config.toml.template`](contrib/config.toml.template)

Server environment variable mapping (excerpt): `CONTROL_ADDR` / `API_BIND` / `ADMIN_PASSWORD` / `JWT_SECRET` / `CLIENT_AUTH_TOKEN` / `TLS` / `TLS_CERT` / `TLS_KEY` / `LOG_LEVEL` / `DB_PATH` / `CLIENT_DIST_DIR` / `WIKI_DIST_DIR` / `DNS_ENABLED` / `DNS_BIND` / `DNS_TUNNEL_DOMAIN` / `DNS_MESH_DOMAIN` / `TROJAN_ENABLED` / `TROJAN_PORT` / `TROJAN_PASSWORD` / `TROJAN_FALLBACK` / `REMOTE_ACCESS_ENABLED` / `REMOTE_ACCESS_RENDEZVOUS_PORT` / `REMOTE_ACCESS_RELAY_PORT`, etc. See `config/server.example.toml` and `--help` for the full list.

Client environment variables: `SERVER_ADDR` / `PASSWORD` / `NAME` / `TLS` / `TLS_SERVER_NAME` / `TLS_INSECURE` / `MESH_ID` / `MESH_NAME` / `MESH_SERVICES` (comma-separated) / `LOG_LEVEL`.

Database (SQLite, WAL): `--db-path` (default `./data/rust-tunnel.db`). Tables: `port_traffic` / `traffic_buckets` / `client_sessions` / `connection_quality_history` / `shadowsocks_config` / `trojan_config` / `remote_access_config` / `log_entries` / `clients` / `server_auth` / `knowledge_sources` / `knowledge_docs` / `knowledge_doc_index` / `knowledge_chunks` / `knowledge_pages` / `knowledge_page_edges` / `agent_workspaces` / `agent_sessions` / `agent_messages` / `agent_roles`, etc. Vector data lives under `<db_parent>/rag/<source_id>/`, and document originals under `<db_parent>/knowledge_docs/<source_id>/`; the vector index is compiled only with the `rag` feature.

## Web Management UI

After startup, visit `http://<server>:3000` (or the address given by `--api-bind`):

- Dashboard / Mesh / DNS / Clients (with details and kick-offline) / Shadowsocks / Trojan / Reverse Proxy / ACME / Logs / Settings
- LLM gateway (`LLMPage`) and unified knowledge container (`KnowledgePage`, dual vector + page indexing)
- AI Agent workbench (`AgentPage`: session list / message stream / approval popover / @file references / workspace management and ACP engine configuration)
- Remote Control (`RemoteAccessPage`: remote-access rendezvous/relay toggles, ports and runtime status)
- Downloads page (client binaries and Wiki desktop installers, shown in sections from read-only archive directories)

Tech stack: `react-router-dom v6` (`createBrowserRouter` + `ProtectedRoute`, route-level lazy loading), `@tanstack/react-query v5`, Vite (`/api` proxied to `localhost:3000`), `Tailwind CSS` / `Radix UI` / `Recharts` / `CodeMirror 6` / `xterm.js` / `streamdown`, etc. Shared components live in `frontend/src/components/shared/`, pages in `frontend/src/pages/`, types in `frontend/src/types/index.ts`, and the API client in `frontend/src/api/client.ts` (Axios + JWT interceptor).

## TLS & Security

- Control channel TLS is on by default; a self-signed Ed25519 certificate (PEM, 1-year validity) is auto-generated when unset; custom certificates are supported via `--tls-cert` / `--tls-key`
- The client accepts self-signed certificates via TOFU by default (`--tls-insecure true`); SNI can be specified with `--tls-server-name`
- API TLS and ACME (`instant-acme` + `hickory-proto`) support auto-renewal and port-80 redirection
- Web JWT authentication (enabled with `--admin-password`), client access tokens (`--client-auth-token` / `server_auth` table), and `?token=` query-parameter validation on download endpoints
- Remote control: the server issues a one-time `session_id` + `token` (TTL 60s) that feeds the key derivation, and the host defaults to `Confirm` access approval; session authentication does not depend on the rendezvous server

## Observability

- Quality monitoring: heartbeat RTT / packet loss / throughput, 0–100 score, alert thresholds (warning at RTT ≥ 200ms or loss ≥ 5%, critical at RTT ≥ 500ms or loss ≥ 15%); history retained 60 minutes in memory and 24 hours in the DB
- Traffic: aggregated and per-minute buckets; the `stats` crate handles collection and persistence, pushed to frontend charts over SSE
- Logs: a custom tracing Layer writes to both an in-memory ring and SQLite; the API supports pagination / filtering / SSE
- Remote control: in-session stats badge (encoder / capture backend / timings / bitrate / keyframes / patches / end-to-end latency / loss and retransmits), host `HostStats` telemetry

## LLM Gateway / Knowledge Base / Agent

- **LLM gateway**: `POST /v1/chat/completions`, `POST /v1/messages` and `POST /v1/responses`, provider / model / api-key / usage / model-groups (multi-model failover and circuit breaking), `compat` tool-call rewriting
- **Knowledge base**: `extractor` (PDF/Word/Excel/PPT → Markdown) → `chunker` → `embedder` (remote) → `store` (qdrant-edge shard) → `retriever` (retrieval injection) → `ingest` (background tasks); SSE event stream at `GET /api/knowledge/events?token=`
- **Agent**: WebSocket `GET /api/agent/ws` (including `notifications/ws` and `terminal/ws`), workspace / session / message persistence, per-workspace execution locks and per-session turn locks, context compaction and automatic titles, multi-role sub-agents (`agent_roles`, `mode=subagent|primary|all`, tool whitelists/blacklists, model overrides, `@role-name` switching), memory / skills / MCP

## Development

### Backend

```bash
cargo check
cargo test -p rust-tunnel-common --lib
cargo test -p rust-tunnel-client --lib
cargo test -p rust-tunnel-server --lib                 # without RAG, fast
cargo test -p rust-tunnel-server --lib --features rag  # with RAG
cargo test -p rust-tunnel-remote --lib                 # remote-control engine unit tests
cargo test -p rust-tunnel-mac-video -p rust-tunnel-mac-capture -p rust-tunnel-mac-audio --lib
cargo test -p rust-tunnel-win-platform -p rust-tunnel-win-service -p rust-tunnel-win-video -p rust-tunnel-win-audio
cargo test                                             # root e2e (rag included via dev-dep)
cargo test -j 2                                        # when memory-constrained
cargo clippy -p rust-tunnel-server
cargo run -p rust-tunnel-server --bin checkdb          # SQLite diagnostics
```

### Frontend

```bash
cd frontend
npm install
npm run dev          # Vite HMR, /api → localhost:3000
npm run build        # tsc + Vite
npm run lint         # ESLint --max-warnings 0
npm test             # Vitest (jsdom)
```

### Build Cache

```bash
du -sh target
cargo clean -p rust-tunnel-server
cargo clean
```

Lint baseline (`[workspace.lints]`): `clippy::pedantic = deny` (`doc_markdown = allow`); `unwrap_used` / `expect_used` / `panic` / `unwrap_in_result` = deny; `missing_docs = deny`.

## API Overview

See [`crates/server/src/mgmt/api/mod.rs`](crates/server/src/mgmt/api/mod.rs) for the complete route list.

- Public: `POST /api/login`, `GET /api/health`, `GET /api/knowledge/events` (SSE, `?token=`), `GET /api/stats/stream`, `GET /api/logs/stream`, `GET /api/agent/ws`, `GET /api/preferences`, etc. Downloads: `GET /api/client-downloads/:version/:file`, `GET /api/wiki-downloads/:version/:file` (validated via `?token=`)
- Protected (JWT required when a password is set): `POST /api/logout`, `/api/clients`, `/api/server-auth`, `/api/stats/query`, `/api/stats/summary`, `/api/shadowsocks/*`, `/api/trojan/*`, `/api/remote-access`, `/api/mesh/*`, `/api/dns/*`, `/api/logs/*`, `/api/proxy/rules`, `/api/acme/*`, `/api/llm/*`, `/api/knowledge/*`, `/api/agent/*`, `/api/preferences`, `/api/settings`, etc.
- LLM: `/api/llm/gateway`, `/api/llm/providers`, `/api/llm/providers/:provider_id/models`, `/api/llm/models`, `/api/llm/api-keys`, `/api/llm/usage/*`, `/api/llm/model-groups/*`, plus `POST /v1/chat/completions`, `POST /v1/messages`, `POST /v1/responses`
- Knowledge container: `/api/knowledge` CRUD, `/api/knowledge/:id/docs`, `/api/knowledge/:id/query`, `/api/knowledge/:id/pages|graph|search`, `/api/knowledge/search`
- Agent: `/api/agent/workspaces`, `/api/agent/workspaces/:id/files|fs/*|git/*|github/*|sessions`, `/api/agent/sessions/:id` (including `/model`, `/role`, `/archive`, `/messages`, `/export`), `/api/agent/roles`, `/api/agent/default-model`

## CI/CD

GitHub Actions (see [`.github/workflows/`](.github/workflows/)):

- `ci.yml` (push/PR to `main` / manual) — push-time gates: `windows-tests` (MSVC runs win-* unit tests), `windows-gnu-typecheck` (cross `x86_64-pc-windows-gnu` check/clippy for win-* and `client-gui`), `macos-check` (macOS crate pure-logic tests, login-agent read-only policy tests, `client-gui` type-check and clippy)
- `codeql.yml` — CodeQL static analysis
- `release-server.yml` (manual): frontend build → `x86_64-unknown-linux-musl` static compilation (`--features rag,embed-frontend`) → config template rendered and validated → SCP binary + systemd unit + config → SSH restart
- `release-client.yml` (tag `v*` / manual): **CLI only**, four-platform matrix (Linux musl, macOS x86_64/aarch64, Windows MSVC), SCP'd to `${DEPLOY_PATH}/client/<version>/`; `finalize-client` merges `SHA256SUMS` and updates the `latest` symlink
- `release-client-gui-windows.yml` (tag `gui-win-v*` / `gui-v*` / manual): **GUI, Windows only** — Windows (GNU) GUI exe + Windows (MSVC) unattended-service exe + Windows single zip; `finalize-windows` merges only the Windows checksum entries and does not update `latest`
- `release-client-gui-macos.yml` (tag `gui-mac-v*` / `gui-v*` / manual): **GUI, macOS only** — arm64 `.dmg` + bare binary (for self-update); `finalize-macos` merges only the macOS checksum entries and does not update `latest`. The two GUI workflows are independent and can be triggered/re-run separately; both write to the same `${DEPLOY_PATH}/client/<version>/` as the CLI (version = tag without the `gui-win-` / `gui-mac-` / `gui-` prefix). Pushing `gui-v*` keeps the old convention and triggers both platforms concurrently without blocking each other
- `release-wiki-client.yml` (tag `wiki-v*` / manual): Tauri 2 installers (macOS aarch64/x86_64 `.dmg` + Windows `.msi` / NSIS `.exe`), renamed to `wiki-desktop-<os>-<arch>[-setup].<ext>` and SCP'd to `${DEPLOY_PATH}/wiki/<version>/`; `finalize-wiki` generates checksums and the `latest` symlink

Client release versions are resolved automatically from the manifests by `scripts/resolve-release-version.sh`; a tag that does not match the `Cargo.toml` version fails the release. Deployment uses systemd ([`contrib/rust-tunnel-server.service`](contrib/rust-tunnel-server.service)); both archive directories are exposed read-only to the Web downloads page and client self-update via `client_dist_dir` / `wiki_dist_dir` as absolute paths.

## Related Documents

- [`REMOTE-ACCESS.md`](docs/remote/REMOTE-ACCESS.md) — built-in remote-access service (ports, firewall, client interop and security model)
- [`WINDOWS-SECURE-DESKTOP.md`](docs/windows/WINDOWS-SECURE-DESKTOP.md) — Windows unattended host (SYSTEM service + secure desktop)
- [`MACOS-REMOTE.md`](docs/macos/MACOS-REMOTE.md) / [`MACOS-UNATTENDED.md`](docs/macos/MACOS-UNATTENDED.md) / [`MACOS-LOGIN-AGENT.md`](docs/macos/MACOS-LOGIN-AGENT.md) — macOS remote control and login-window agent
- [`ANDROID-REMOTE.md`](docs/android/ANDROID-REMOTE.md) — Android tablet controller
- [`REMOTE-LATENCY-REVIEW.md`](docs/remote/REMOTE-LATENCY-REVIEW.md) — remote-control data-plane latency review
- [`PUNCH-STRATEGY.md`](docs/remote/PUNCH-STRATEGY.md) — remote direct-connection (hole punching) improvement plan
- [`WINDOWS-REMOTE-PERF.md`](docs/windows/WINDOWS-REMOTE-PERF.md) — Windows → Windows 4K60 smoothness investigation and optimization
- [`ANDROID-SURFACE-DECODE.md`](docs/android/ANDROID-SURFACE-DECODE.md) — Android hardware-decoder Surface zero-copy output rework
- [`docs/README.md`](docs/README.md) — index of all topic documents
- [`AGENTS.md`](AGENTS.md) — project guide for AI coding agents (structure and conventions)

## Dependencies

Backend (excerpt; see [`Cargo.toml`](Cargo.toml) for the full list): `tokio`, `axum` / `tower-http` / `hyper`, `sqlx` / `chrono` / `uuid`, `rustls` / `tokio-rustls` / `rcgen` / `webpki-roots`, `shadowsocks`, `qdrant-edge`, `tantivy` / `comrak` / `petgraph`, `portable-pty`, `agent-client-protocol` (`unstable_elicitation`), `hickory-proto` / `hickory-resolver` / `instant-acme`, `prost` / `ed25519-dalek`, `windows-sys`, etc.; VP9 4:4:4 uses the vendored and patched `vendor/shiguredo_libvpx`. For the frontend, see [`frontend/package.json`](frontend/package.json).

## License

Dual-licensed under [MIT](LICENSE-MIT) OR [Apache-2.0](LICENSE-APACHE); choose either.

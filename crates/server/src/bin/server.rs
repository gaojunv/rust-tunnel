//! rust-tunnel 服务端入口：控制面、API、DNS 与后台任务装配。
use rust_tunnel_common::{
    create_server_config, init_logging_with_layer, init_logging_with_level, load_or_generate_cert,
    TunnelError, TunnelResult,
};
use rust_tunnel_server::acme::CertificateProvider;
use rust_tunnel_server::logs::LogLayer;
use rust_tunnel_server::{api, auth, control_plane, listener, Database, ServerConfig};
use std::sync::Arc;
use tokio::sync::watch;

/// 统计速率重算间隔：5s，滑动窗口更新速率。
const STATS_RATE_INTERVAL: tokio::time::Duration = tokio::time::Duration::from_secs(5);
/// 统计快照落库与广播间隔：1 分钟，对齐 DB 分钟桶。
const STATS_FLUSH_INTERVAL: tokio::time::Duration = tokio::time::Duration::from_mins(1);
/// 统计与日志清理间隔：30 分钟，清理 7 天前的快照与 30 天日志。
const STATS_CLEANUP_INTERVAL: tokio::time::Duration = tokio::time::Duration::from_mins(30);

async fn disable_conflicting_rules_on_port(
    proxy_state: &rust_tunnel_server::reverse_proxy::ReverseProxyState,
    listen_addr: &str,
    err: &rust_tunnel_server::reverse_proxy::error::ReconcileError,
) {
    use rust_tunnel_server::reverse_proxy::error::ReconcileError as E;
    use rust_tunnel_server::reverse_proxy::{ProxyRule, RuleType};

    // Pick a set of rule ids to disable based on the failure mode.
    let rule_ids_to_disable: Vec<String> = {
        let rules = proxy_state.rules.lock().await;
        let mut on_port: Vec<&ProxyRule> = rules
            .values()
            .filter(|r| r.enabled && r.rule_type == RuleType::Http && r.listen == listen_addr)
            .collect();
        on_port.sort_by(|a, b| a.created_at.cmp(&b.created_at));

        match err {
            E::DomainConflict { .. } => {
                // Keep the oldest rule per domain, disable duplicates.
                let mut seen_domains: std::collections::HashSet<String> =
                    std::collections::HashSet::new();
                let mut victims: Vec<String> = Vec::new();
                for r in &on_port {
                    let clashes = r.domains.iter().any(|d| !seen_domains.insert(d.clone()));
                    if clashes {
                        victims.push(r.id.clone());
                    }
                }
                victims
            }
            E::TlsMismatch { .. } => {
                // Majority wins. Ties: whichever the oldest rule chose.
                let tls_on = on_port
                    .iter()
                    .filter(|r| r.tls.as_ref().is_some_and(|t| t.enabled))
                    .count();
                let tls_off = on_port.len() - tls_on;
                let keep_tls = if tls_on == tls_off {
                    on_port
                        .first()
                        .is_some_and(|r| r.tls.as_ref().is_some_and(|t| t.enabled))
                } else {
                    tls_on > tls_off
                };
                on_port
                    .iter()
                    .filter(|r| r.tls.as_ref().is_some_and(|t| t.enabled) != keep_tls)
                    .map(|r| r.id.clone())
                    .collect()
            }
            E::NoCertManager { .. } => {
                // Cert manager missing but TLS requested → disable every
                // TLS-enabled rule so the port at least serves plain-HTTP rules.
                on_port
                    .iter()
                    .filter(|r| r.tls.as_ref().is_some_and(|t| t.enabled))
                    .map(|r| r.id.clone())
                    .collect()
            }
            E::BindFailed { .. } => {
                // Bind failure is an environment issue (port already in use,
                // permission denied). Disabling rules will not help — leave
                // them alone and let the operator fix the port.
                Vec::new()
            }
        }
    };

    for id in rule_ids_to_disable {
        let rule_opt = {
            let mut rules = proxy_state.rules.lock().await;
            if let Some(r) = rules.get_mut(&id) {
                r.enabled = false;
                Some(r.clone())
            } else {
                None
            }
        };
        if let Some(r) = rule_opt {
            if let Err(e) = proxy_state.save_rule(&r).await {
                tracing::error!("Failed to disable conflicting rule {}: {}", id, e);
            } else {
                tracing::warn!(
                    "Disabled rule {} on port {} to resolve reconcile conflict",
                    id,
                    listen_addr
                );
            }
        }
    }
}

#[tokio::main]
#[allow(
    clippy::too_many_lines,
    reason = "服务端装配含 DB、ACME、DNS、反代、LLM、统计等长顺序编排，拆分会分散状态"
)]
async fn main() -> TunnelResult<()> {
    let config = ServerConfig::load().map_err(std::io::Error::other)?;
    tracing::info!("Starting rust-tunnel server on {}", config.control_addr);

    // Initialize database
    tracing::info!("Initializing database at {}", config.db_path);
    let db = Database::new(&config.db_path).await?;

    // Create shared state with database
    let mut state = control_plane::ServerState::with_db(db.clone());

    // Wire up ClientConnector to ReverseProxyState so client-kind backends work
    state.wire_up_client_connector().await;

    // Seed server_auth table: if empty, use CLI --auth-token or generate random.
    {
        let existing = db.load_server_auth().await.unwrap_or_else(|e| {
            tracing::warn!("Failed to load server_auth: {e}");
            None
        });
        match (existing, config.client_auth_token.as_deref()) {
            (Some(_), Some(_)) => {
                tracing::warn!(
                    "--auth-token / CLIENT_TOKEN provided but server_auth already set; ignoring CLI value"
                );
            }
            (Some(t), None) => {
                tracing::info!("loaded existing client token from DB (len={})", t.len());
            }
            (None, Some(cli_token)) => {
                db.save_server_auth(cli_token)
                    .await
                    .map_err(|e| std::io::Error::other(format!("save initial auth token: {e}")))?;
                tracing::info!("seeded client token from CLI/env");
            }
            (None, None) => {
                use base64::Engine;
                use rand::RngCore;
                let mut bytes = [0u8; 32];
                rand::thread_rng().fill_bytes(&mut bytes);
                let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
                db.save_server_auth(&token).await.map_err(|e| {
                    std::io::Error::other(format!("save generated auth token: {e}"))
                })?;
                tracing::info!("generated random client token; new clients must use: {token}");
            }
        }
    }

    // Load or seed dynamic config from DB
    let dynamic_config =
        rust_tunnel_server::dynamic_config::DynamicConfig::load_or_seed(&db, &config).await;
    state.set_dynamic_config(dynamic_config).await;

    // Load persisted DNS provider config from database.
    // (ACME config is handled below via AcmeFullConfig::load_or_seed.)
    if let Some(db_ref) = state.get_db() {
        if let Ok(Some(json)) = db_ref.load_server_setting("dns_provider_config").await {
            if let Ok(dns_config) =
                serde_json::from_str::<rust_tunnel_server::acme::dns::DnsProviderConfig>(&json)
            {
                *state.acme.dns_provider.write().await = Some(dns_config);
                tracing::info!("Loaded persisted DNS provider config from database");
            }
        }
    }

    // Resolve effective ACME config: DB is the runtime source of truth;
    // CLI/TOML values seed a fresh install and are ignored thereafter.
    // See docs/superpowers/specs/2026-07-16-acme-config-db-source-of-truth-design.md
    let effective_acme_config = control_plane::AcmeFullConfig::load_or_seed(&db, &config).await;
    tracing::info!(
        "ACME config resolved: enabled={}, server={}, cert_dir={}",
        effective_acme_config.enabled,
        effective_acme_config.server_url,
        effective_acme_config.cert_dir,
    );
    *state.acme.full_config.write().await = effective_acme_config.clone();

    // Set API TLS config on state (read-only, from config)
    state.tls.enabled = config.api_tls;
    state.tls.domain.clone_from(&config.api_domain);
    // 控制通道 TLS 证书路径：Trojan 无匹配 ACME 证书时回退复用
    state.tls.cert_path.clone_from(&config.tls_cert);
    state.tls.key_path.clone_from(&config.tls_key);

    // 客户端二进制归档目录（只读，供 Web 下载页扫描；空字符串视为未配置）
    if !config.client_dist_dir.trim().is_empty() {
        state.client_dist_dir = Some(std::path::PathBuf::from(&config.client_dist_dir));
    }
    // wiki 桌面端安装包归档目录（只读，供 Web 下载页扫描；空字符串视为未配置）
    if !config.wiki_dist_dir.trim().is_empty() {
        state.wiki_dist_dir = Some(std::path::PathBuf::from(&config.wiki_dist_dir));
    }

    // Initialize logging with LogStore capture (after state creation so LogStore is available)
    let log_store = state.log_store.clone();
    if let Some(store) = log_store {
        init_logging_with_layer(&config.log, LogLayer::new(store));
    } else {
        init_logging_with_level(&config.log);
    }

    // Create auth config
    let auth_config =
        auth::AuthConfig::new(config.admin_password.clone(), config.jwt_secret.clone());

    // Create DNS registry early so it's set on state before cloning for API server
    if config.dns_enabled {
        let dns_registry = rust_tunnel_server::DnsRegistry::new(
            "0.0.0.0".to_string(),
            config.dns_tunnel_domain.clone(),
            config.dns_mesh_domain.clone(),
        );

        // Set DNS registry on state so API can access it
        state.dns_registry = Some(dns_registry.clone());

        let dns_server = rust_tunnel_server::DnsServer::new(dns_registry, &config.dns_bind)
            .map_err(TunnelError::Config)?;

        tokio::spawn(async move {
            if let Err(e) = dns_server.run().await {
                tracing::error!("DNS server error: {}", e);
            }
        });

        tracing::info!("DNS server started on {}", config.dns_bind);
    }

    // Initialize ACME client if enabled
    if effective_acme_config.enabled {
        let acme_state = rust_tunnel_server::acme::AcmeState::with_db(db.clone());
        let client = rust_tunnel_server::acme::client::AcmeClient::new(
            acme_state,
            effective_acme_config.server_url.clone(),
            effective_acme_config.cert_dir.clone(),
            effective_acme_config.email.clone(),
        );

        if let Err(e) = client.initialize().await {
            tracing::warn!("Failed to initialize ACME client: {}", e);
        }

        let acme_config = control_plane::AcmeConfigInfo {
            enabled: true,
            server_url: effective_acme_config.server_url.clone(),
            cert_dir: effective_acme_config.cert_dir.clone(),
        };

        state.set_acme_client(Arc::new(client), acme_config).await;
        tracing::info!(
            "ACME client initialized (server: {}, cert_dir: {})",
            effective_acme_config.server_url,
            effective_acme_config.cert_dir
        );

        // Initialize CertificateManager
        let cert_manager = Arc::new(rust_tunnel_server::acme::manager::CertificateManager::new(
            &effective_acme_config.cert_dir,
        ));

        // Load existing certificates from disk
        if let Err(e) = cert_manager.load_from_storage().await {
            tracing::warn!("Failed to load certificates from storage: {}", e);
        }

        // Set ACME client on the certificate manager
        {
            let acme_client_guard = state.acme.client.read().await;
            if let Some(ref acme_client) = *acme_client_guard {
                cert_manager.set_acme_client(acme_client.clone()).await;
            }
        }

        // Start renewal task if auto-renew is enabled
        if effective_acme_config.auto_renew {
            let renewal_manager = cert_manager.clone();
            let interval = effective_acme_config.renewal_check_interval;
            let days_before = effective_acme_config.renewal_days_before_expiry;
            renewal_manager.start_renewal_task(interval, days_before);
            tracing::info!(
                "Certificate renewal task started (interval: {}h, days before expiry: {})",
                interval,
                days_before
            );
        }

        state.set_cert_manager(cert_manager.clone());
        tracing::info!(
            "Certificate manager initialized (cert_dir: {})",
            effective_acme_config.cert_dir
        );

        // Propagate the cert manager to ReverseProxyState so the shared
        // listener's SNI resolver and coverage queries have access to it.
        // ServerState::set_cert_manager (called above) only sets the top-level
        // cert_manager field; ReverseProxyState needs its own copy.
        if let Some(mgr) = state.acme.cert_manager.clone() {
            state.proxy_state.set_cert_manager(mgr);
        }

        // Spawn cert-event reactor: refresh proxy rule cert_status on cert changes
        {
            let mut rx = cert_manager.subscribe();
            let proxy_state = state.proxy_state.clone();
            let mgr = cert_manager.clone();
            tokio::spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(
                            rust_tunnel_server::acme::CertEvent::Issued { .. }
                            | rust_tunnel_server::acme::CertEvent::Renewed { .. }
                            | rust_tunnel_server::acme::CertEvent::Expired { .. },
                        ) => {
                            proxy_state.refresh_all_cert_status(&mgr).await;
                        }
                        Ok(rust_tunnel_server::acme::CertEvent::Error { .. })
                        | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
            tracing::info!("cert-event reactor started");
        }
    }

    // Load persisted proxy rules and reconcile HTTP listeners. Runs regardless
    // of whether ACME is enabled — plain-HTTP reverse-proxy rules must still
    // start on boot. If cert_manager is missing, TLS-enabled rules will be
    // disabled by disable_conflicting_rules_on_port's NoCertManager branch.
    if let Err(e) = state.proxy_state.load_from_db().await {
        tracing::warn!("Failed to load proxy rules from DB: {}", e);
    }

    // Initialize LLM Gateway state after proxy rules are loaded from DB.
    // This must happen before any reconcile so that Llm rules are handled.
    // 主密钥用于提供商 API Key 的落库加密（AES-256-GCM），存放于 DB 同目录。
    let llm_master_key =
        match rust_tunnel_server::llm::crypto::load_or_create_master_key(&config.db_path) {
            Ok(k) => Some(k),
            Err(e) => {
                tracing::warn!(
                "Failed to load LLM master key, provider API keys will be stored unencrypted: {}",
                e
            );
                None
            }
        };
    state
        .init_llm_state(
            state.db().cloned(),
            llm_master_key,
            // RAG 向量数据根目录：DB 同目录（VectorStore 内部再拼 rag/<kb_id>，与 Task 1 规格一致）
            std::path::Path::new(&config.db_path)
                .parent()
                .unwrap_or(std::path::Path::new(".")),
            state.dynamic_config.clone(),
        )
        .await;

    // 原文目录归一：整合前向量侧存 rag_docs/、pages 侧存 wiki_docs/，统一后
    // 两个索引共用 knowledge_docs/。必须早于任何摄入/reindex——路径函数已只认
    // 新目录，没搬过的老文档会被判为「原文缺失」。幂等，可重复启动。
    #[cfg(feature = "rag")]
    {
        let data_dir = std::path::Path::new(&config.db_path)
            .parent()
            .unwrap_or(std::path::Path::new("."))
            .to_path_buf();
        let report =
            rust_tunnel_server::llm::rag::doc_store::migrate_legacy_doc_dirs(&data_dir).await;
        if report != rust_tunnel_server::llm::rag::doc_store::MigrationReport::default() {
            tracing::info!(
                moved = report.moved,
                skipped = report.skipped,
                failed = report.failed,
                "knowledge docs directory migration finished (empty legacy roots are left in place)"
            );
        }
    }

    // RAG 启动对账：上次运行若在摄入中途崩溃/panic，doc 会永久卡在
    // pending/processing、前端无法恢复。启动时（API/控制面起服务前）统一
    // 复位为 failed，UI 可感知失败并让用户重试（reindex/上传走 CAS 抢占）。
    #[cfg(feature = "rag")]
    {
        if let Some(db) = state.db().cloned() {
            match db
                .kdoc_fail_inflight(
                    rust_tunnel_persistence::knowledge::IndexKind::Vector,
                    "interrupted by server restart",
                )
                .await
            {
                Ok(0) => {}
                Ok(n) => tracing::warn!(
                    reset = n,
                    "RAG startup reconciliation: reset stale in-flight documents to failed"
                ),
                Err(e) => tracing::warn!(error = %e, "RAG startup reconciliation failed"),
            }
            // Wiki 启动对账：同上，把卡死的 wiki doc 复位为 failed。
            match db
                .kdoc_fail_inflight(
                    rust_tunnel_persistence::knowledge::IndexKind::Pages,
                    "interrupted by server restart",
                )
                .await
            {
                Ok(0) => {}
                Ok(n) => tracing::warn!(
                    reset = n,
                    "Wiki startup reconciliation: reset stale in-flight documents to failed"
                ),
                Err(e) => tracing::warn!(error = %e, "Wiki startup reconciliation failed"),
            }
        }
    }

    // LLM 网关初始化后，把主密钥解密器注入 ACP 桥：provider API Key 落库加密
    // 时（配置了主密钥即默认生产路径），agent 的 LLM 代理请求须在服务端解密
    // 后才能调上游；不注入则 decrypt_field(None, ...) 失败、所有请求 502。
    // rag feature 下把 AI 记忆体运行时合并进同一次 take→链式配置→回填（严禁
    // 二次 VectorStore::new——双 EdgeShard 对同一目录各自 flush 会竞态 panic，
    // 必须克隆 LlmState.rag_store 同一实例）。注意要在任何 state.clone() 之前
    // 完成，确保所有后续克隆共享注入后的桥。
    {
        let llm_state_opt = state.llm_state.read().await.clone();
        if let Some(llm_state) = llm_state_opt {
            let llm_cipher = llm_state.cipher.clone();
            let agent_state = state
                .agent_state
                .take()
                .map(|a| a.with_acp_cipher(llm_cipher));
            // 无 rag feature 时本条 cfg 掉，`agent_state` 直接走下方回填，无 mut。
            #[cfg(feature = "rag")]
            let agent_state = agent_state.map(|a| {
                if let Some(db) = state.db().cloned() {
                    let memory_state = rust_tunnel_server::agent::memory::MemoryState::new(
                        db.clone(),
                        llm_state.rag_store.clone(),
                        llm_state.cipher.clone(),
                        (*llm_state).clone(),
                    );
                    tracing::info!("AI memory runtime injected into agent state");
                    a.with_memory(memory_state).with_wiki(
                        rust_tunnel_server::agent::wiki::WikiState::new(db, (*llm_state).clone()),
                    )
                } else {
                    tracing::warn!("no database; AI memory runtime not injected");
                    a
                }
            });
            if let Some(agent_state) = agent_state {
                state.agent_state = Some(agent_state);
            }
        }
    }

    // LLM 网关初始化后，把网关入口（LlmState + 内部 API key）注入 ACP 桥。
    // agent LLM 代理请求直接函数调用网关 handler，走网关全管线（模型组、
    // 格式转换、用量、RAG 等），与外部 HTTP 流量共享同一条代码路径。
    // 缺注 = 全部 502。
    {
        use rust_tunnel_server::agent::llm_bridge::LlmGatewayEndpoint;
        use rust_tunnel_server::llm::auth::generate_api_key;

        let llm_state_opt = state.llm_state.read().await.clone();

        if let Some(llm_state) = llm_state_opt {
            // 创建/复用内部 API key（稳定的 id，幂等 INSERT OR REPLACE 模式）。
            // 用 raw key hash 存 DB，明文只保留在内存中传给 llm_bridge。
            let (raw_key, key_hash, key_prefix) = generate_api_key();
            if let Some(db) = state.db() {
                // 先删旧 key 再插入（简化幂等）
                let _ = db.llm_delete_api_key("__acp_internal__").await;
                if let Err(e) = db
                    .llm_save_api_key(
                        "__acp_internal__",
                        &key_hash,
                        &key_prefix,
                        "ACP Internal",
                        None,
                    )
                    .await
                {
                    tracing::warn!("Failed to save ACP internal API key: {e}");
                }
            }
            let gateway = LlmGatewayEndpoint {
                llm_state,
                api_key: raw_key,
            };
            if let Some(agent_state) = state.agent_state.take() {
                state.agent_state = Some(agent_state.with_llm_gateway(gateway));
            }
            tracing::info!("ACP bridge injected with LLM gateway endpoint");
        } else {
            tracing::info!("No LLM gateway configured, ACP LLM proxy will return 502");
        }
    }

    {
        let addrs = state.proxy_state.distinct_http_listen_addrs().await;
        for addr in addrs {
            match state.proxy_state.reconcile_http_listener(&addr).await {
                Ok(()) => {}
                Err(e) => {
                    tracing::warn!(
                        "Startup reconcile failed for {}: {}. Attempting fallback.",
                        addr,
                        e
                    );
                    disable_conflicting_rules_on_port(&state.proxy_state, &addr, &e).await;
                    if let Err(e2) = state.proxy_state.reconcile_http_listener(&addr).await {
                        tracing::error!(
                            "Retry reconcile still failed for {}: {}. Port left offline.",
                            addr,
                            e2
                        );
                    }
                }
            }
        }
    }

    // Split config for control and API servers
    let control_config = config.clone();
    let api_addr = config.api_addr.clone();
    let control_state = state.clone();
    let api_state = state.clone();

    // Create a watch channel for control channel TLS if TLS is enabled
    let control_tls_rx = if config.tls {
        let cert_pair = load_or_generate_cert(&config.tls_cert, &config.tls_key).map_err(|e| {
            std::io::Error::other(format!(
                "Failed to load TLS certificates for control channel: {e}"
            ))
        })?;
        let tls_config = create_server_config(cert_pair).map_err(|e| {
            std::io::Error::other(format!(
                "Failed to create TLS config for control channel: {e}"
            ))
        })?;

        let (tls_config_tx, tls_config_rx) = watch::channel(tls_config);

        // If a cert_manager exists, subscribe to cert events and update the watch channel
        if let Some(ref cert_manager) = state.acme.cert_manager {
            let mut cert_rx = cert_manager.subscribe();
            let tx = tls_config_tx.clone();
            let cert_manager_clone = cert_manager.clone();
            tokio::spawn(async move {
                use rust_tunnel_server::acme::manager::CertEvent;
                loop {
                    match cert_rx.recv().await {
                        Ok(event) => match event {
                            CertEvent::Renewed { ref domain }
                            | CertEvent::Issued { ref domain } => {
                                tracing::info!(
                                    "Certificate event for control channel: {:?} for {}",
                                    event,
                                    domain
                                );
                                if let Some(new_config) =
                                    cert_manager_clone.get_tls_server_config(domain).await
                                {
                                    if let Err(e) = tx.send(new_config) {
                                        tracing::error!(
                                            "Failed to update control channel TLS config: {}",
                                            e
                                        );
                                    }
                                }
                            }
                            _ => {}
                        },
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            tracing::warn!("Cert event subscriber lagged by {} messages", n);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            tracing::info!(
                                "Cert event channel closed, stopping control channel TLS config updater"
                            );
                            break;
                        }
                    }
                }
            });
        }

        Some(tls_config_rx)
    } else {
        None
    };

    // Spawn control server
    tokio::spawn(async move {
        if let Err(e) =
            control_plane::run_server(control_config, control_state, control_tls_rx).await
        {
            tracing::error!("Control server error: {}", e);
        }
    });

    // Start Shadowsocks if enabled in dynamic config
    {
        let dc = state.dynamic_config.read().await;
        if let Some(ref ss) = dc.ss {
            if ss.enabled {
                let state_clone = state.clone();
                let ss_port = ss.port;
                let ss_cipher = ss.cipher.clone();
                let ss_password = ss.password.clone();
                tracing::info!(
                    "Starting Shadowsocks listener on port {}, cipher {}",
                    ss_port,
                    ss_cipher
                );
                drop(dc); // Release the read lock before spawning

                // Register abort handle so API updates can stop this listener
                let (abort_tx, abort_rx) = tokio::sync::watch::channel(false);
                {
                    let mut abort = state.proxy_ports.ss_listener_abort.write().await;
                    *abort = Some(abort_tx);
                }

                tokio::spawn(async move {
                    let collector = state_clone.stats_collector.clone();
                    let registry: std::sync::Arc<dyn rust_tunnel_protocols::PortRegistry> =
                        std::sync::Arc::new(state_clone);
                    if let Err(e) = listener::start_shadowsocks_listener_with_abort(
                        registry,
                        collector,
                        ss_port,
                        ss_cipher,
                        ss_password,
                        abort_rx,
                    )
                    .await
                    {
                        tracing::error!("Shadowsocks listener error: {}", e);
                    }
                });
            }
        }
    }

    // Start Trojan if enabled in dynamic config
    {
        let tj = {
            let dc = state.dynamic_config.read().await;
            dc.trojan.clone()
        };
        if let Some(ref tj) = tj {
            if let Err(e) =
                rust_tunnel_server::trojan_runtime::apply_trojan_config(&state, tj).await
            {
                tracing::error!("Trojan 启动失败: {}", e);
            }
        }
    }

    // 绑定地址是基础设施级设置（换网卡/内网隔离），只走静态配置，不进 DB/API；
    // 每次启动覆盖一次，Web UI 保存路径与启动路径因此共用同一地址。
    // 无条件写入：即使 远程接入 当前 disabled，后续 API 保存也依赖它。
    if let Some(addr) = &config.remote_access_bind_addr {
        *state.proxy_ports.remote_access_bind_addr.write().await = addr.clone();
    }

    // Start 远程接入 (signal_server rendezvous + relay_server relay) if enabled in dynamic config
    {
        let rd = {
            let dc = state.dynamic_config.read().await;
            dc.remote_access.clone()
        };
        if let Some(ref rd) = rd {
            if rd.enabled {
                if let Err(e) =
                    rust_tunnel_server::remote_access_runtime::apply_remote_access_config(
                        &state, rd,
                    )
                    .await
                {
                    tracing::error!("远程接入 启动失败: {}", e);
                }
            }
        }
    }

    // Spawn API server
    let api_tls_config = if config.api_tls {
        if let Some(ref cert_manager) = state.acme.cert_manager {
            // Try to get certificate for API domain
            if let Some(ref domain) = config.api_domain {
                if let Some(cfg) = cert_manager.get_tls_server_config(domain).await {
                    tracing::info!(
                        "API server TLS enabled with ACME certificate for domain: {}",
                        domain
                    );
                    Some(cfg)
                } else {
                    tracing::warn!("No ACME certificate found for API domain '{}', API server will run without TLS", domain);
                    None
                }
            } else {
                tracing::warn!(
                    "API TLS enabled but no api_domain configured, API server will run without TLS"
                );
                None
            }
        } else {
            tracing::warn!(
                "API TLS enabled but ACME not configured, API server will run without TLS"
            );
            None
        }
    } else {
        None
    };
    tokio::spawn(async move {
        if let Err(e) = api::run_api_server(api_addr, api_state, auth_config, api_tls_config).await
        {
            tracing::error!("API server error: {}", e);
        }
    });

    // ── StatsCollector background tasks ──
    let sc = state.stats_collector.clone();

    // Task: rate recalculation every 5 seconds
    let sc_rates = sc.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(STATS_RATE_INTERVAL);
        loop {
            interval.tick().await;
            sc_rates.tick_rates();
        }
    });

    // Task: flush snapshots to DB + broadcast every 60 seconds
    let sc_flush = sc.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(STATS_FLUSH_INTERVAL);
        loop {
            interval.tick().await;
            sc_flush.flush().await;
        }
    });

    // Task: cleanup old stats snapshots every 30 minutes
    let db_for_stats_cleanup = db.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(STATS_CLEANUP_INTERVAL);
        loop {
            interval.tick().await;
            let seven_days_ago = chrono::Utc::now() - chrono::Duration::days(7);
            if let Err(e) = db_for_stats_cleanup
                .cleanup_old_stats_snapshots(seven_days_ago)
                .await
            {
                tracing::warn!("Failed to cleanup old stats snapshots: {}", e);
            }
            // LLM 用量日志保留 30 天
            let thirty_days_ago = chrono::Utc::now() - chrono::Duration::days(30);
            if let Err(e) = db_for_stats_cleanup
                .cleanup_old_llm_usage_logs(thirty_days_ago)
                .await
            {
                tracing::warn!("Failed to cleanup old LLM usage logs: {}", e);
            }
        }
    });

    // Start periodic cleanup of old data (every hour)
    let db_for_cleanup = db.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(tokio::time::Duration::from_hours(1));
        loop {
            interval.tick().await;
            // Remove logs older than 7 days
            let seven_days_ago = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| i64::try_from(d.as_micros()).unwrap_or(i64::MAX))
                - 7 * 24 * 3600 * 1_000_000i64;
            if let Err(e) = db_for_cleanup.cleanup_old_logs(seven_days_ago).await {
                tracing::warn!("Failed to cleanup old logs: {}", e);
            }
        }
    });

    // Wait for Ctrl+C
    tokio::signal::ctrl_c().await?;
    tracing::info!("Shutting down...");

    Ok(())
}

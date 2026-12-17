//! 远程接入（会合/中继）配置 API。

use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};

use super::ApiState;
use crate::config::remote_access_validation::{
    validate_remote_access_config, RemoteAccessValidationInput,
};
use crate::dynamic_config::RemoteAccessConfig;
use crate::remote_access_runtime::nat_test_port;

/// 未配置远程接入时 GET 展示的缺省会合端口。
const DEFAULT_RENDEZVOUS_PORT: u16 = 21116;
/// 未配置远程接入时 GET 展示的缺省中继端口。
const DEFAULT_RELAY_PORT: u16 = 21117;

/// `GET /api/remote-access`：读取远程接入配置 + 运行状态。
pub async fn get_remote_access_config(
    State(state): State<ApiState>,
) -> Json<super::dto::RemoteAccessConfig> {
    let cfg = {
        let dc = state.server_state.dynamic_config.read().await;
        dc.remote_access.clone()
    };
    let rt = state
        .server_state
        .proxy_ports
        .remote_access_runtime
        .read()
        .await;
    // 未配置（表里无行）时给一份 enabled=false 的缺省视图，字段仍按契约填满。
    let (enabled, rendezvous_port, relay_port, relay_server, always_use_relay, local_ip, mask) =
        match cfg {
            Some(c) => (
                c.enabled,
                c.rendezvous_port,
                c.relay_port,
                c.relay_server,
                c.always_use_relay,
                c.local_ip,
                c.mask,
            ),
            None => (
                false,
                DEFAULT_RENDEZVOUS_PORT,
                DEFAULT_RELAY_PORT,
                String::new(),
                false,
                String::new(),
                String::new(),
            ),
        };
    Json(super::dto::RemoteAccessConfig {
        enabled,
        rendezvous_port,
        relay_port,
        relay_server,
        always_use_relay,
        local_ip,
        mask,
        running: rt.listening,
        nat_test_port: nat_test_port(rendezvous_port),
        online_peers: rt.online_peers,
        known_peers: rt.known_peers,
        relay_pairs: rt.relay_pairs,
        last_error: rt.last_error.clone(),
        relay_total_pairs: rt.relay_total_pairs,
        rejected_total: rt.rejected_total,
    })
}

/// 校验后的 `POST /api/remote-access` 入参。
struct ParsedUpdate {
    enabled: bool,
    rendezvous_port: u16,
    relay_port: u16,
    relay_server: String,
    always_use_relay: bool,
    local_ip: String,
    mask: String,
}

/// 解析一个端口字段；缺失或越界返回 400 中文错误。
fn parse_port_field(
    payload: &serde_json::Value,
    field: &str,
    min: u16,
) -> Result<u16, (StatusCode, String)> {
    match payload[field].as_u64() {
        Some(p) if p >= u64::from(min) && p <= 65535 => Ok(u16::try_from(p).unwrap_or(u16::MAX)),
        _ => Err((
            StatusCode::BAD_REQUEST,
            format!("{field} 无效（需在 {min}..=65535）"),
        )),
    }
}

/// 解析并校验 POST 入参；可选字段留空时保留 `existing` 的原值。
fn parse_update(
    payload: &serde_json::Value,
    existing: Option<&RemoteAccessConfig>,
) -> Result<ParsedUpdate, (StatusCode, String)> {
    let enabled = payload["enabled"].as_bool().unwrap_or(false);
    let rendezvous_port = parse_port_field(payload, "rendezvous_port", 2)?;
    let relay_port = parse_port_field(payload, "relay_port", 1)?;

    let relay_server = match payload["relay_server"].as_str() {
        Some(s) => s.trim().to_string(),
        None => existing.map(|c| c.relay_server.clone()).unwrap_or_default(),
    };

    let local_ip = match payload["local_ip"].as_str() {
        Some(s) => s.trim().to_string(),
        None => existing.map(|c| c.local_ip.clone()).unwrap_or_default(),
    };
    let mask = match payload["mask"].as_str() {
        Some(s) => s.trim().to_string(),
        None => existing.map(|c| c.mask.clone()).unwrap_or_default(),
    };
    let always_use_relay = payload["always_use_relay"]
        .as_bool()
        .unwrap_or_else(|| existing.is_some_and(|c| c.always_use_relay));

    let parsed = ParsedUpdate {
        enabled,
        rendezvous_port,
        relay_port,
        relay_server,
        always_use_relay,
        local_ip,
        mask,
    };
    validate_remote_access_config(&RemoteAccessValidationInput {
        enabled: parsed.enabled,
        rendezvous_port: Some(parsed.rendezvous_port),
        relay_port: Some(parsed.relay_port),
        relay_server: &parsed.relay_server,
        mask: &parsed.mask,
        other_ports: &[],
    })
    .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;

    Ok(parsed)
}

/// `POST /api/remote-access`：更新配置并应用监听（启停/改端口）。
pub async fn update_remote_access_config(
    State(state): State<ApiState>,
    Json(payload): Json<serde_json::Value>,
) -> impl IntoResponse {
    let existing = {
        let dc = state.server_state.dynamic_config.read().await;
        dc.remote_access.clone()
    };
    let parsed = match parse_update(&payload, existing.as_ref()) {
        Ok(p) => p,
        Err(e) => return e.into_response(),
    };

    // 跨服务端口冲突校验：与 SS/Trojan 的运行时 live 端口表比对。
    let other_ports: Vec<(u16, &str)> = {
        let mut v: Vec<(u16, &str)> = Vec::new();
        for port in state.server_state.proxy_ports.get_shadowsocks_ports().await {
            v.push((port, "Shadowsocks"));
        }
        for port in state.server_state.proxy_ports.get_trojan_ports().await {
            v.push((port, "Trojan"));
        }
        v
    };
    if let Err(e) = validate_remote_access_config(&RemoteAccessValidationInput {
        enabled: parsed.enabled,
        rendezvous_port: Some(parsed.rendezvous_port),
        relay_port: Some(parsed.relay_port),
        relay_server: &parsed.relay_server,
        mask: &parsed.mask,
        other_ports: &other_ports,
    }) {
        return (StatusCode::BAD_REQUEST, e.to_string()).into_response();
    }

    // Save to DB（单行表整行替换）
    if let Some(db) = state.server_state.db() {
        if let Err(e) = db
            .save_remote_access_config(
                parsed.enabled,
                parsed.rendezvous_port,
                parsed.relay_port,
                &parsed.relay_server,
                parsed.always_use_relay,
                &parsed.local_ip,
                &parsed.mask,
            )
            .await
        {
            return (StatusCode::INTERNAL_SERVER_ERROR, format!("DB error: {e}")).into_response();
        }
    }

    // Update in-memory config
    let new_cfg = RemoteAccessConfig {
        enabled: parsed.enabled,
        rendezvous_port: parsed.rendezvous_port,
        relay_port: parsed.relay_port,
        relay_server: parsed.relay_server,
        always_use_relay: parsed.always_use_relay,
        local_ip: parsed.local_ip,
        mask: parsed.mask,
    };
    {
        let mut dc = state.server_state.dynamic_config.write().await;
        dc.remote_access = Some(new_cfg.clone());
    }

    // Handle listener lifecycle。失败不回滚 DB/内存配置，错误由 last_error 回传界面。
    if let Err(e) =
        crate::remote_access_runtime::apply_remote_access_config(&state.server_state, &new_cfg)
            .await
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to apply remote-access config: {e}"),
        )
            .into_response();
    }

    Json(serde_json::json!({
        "status": "ok",
        "enabled": parsed.enabled,
        "rendezvous_port": parsed.rendezvous_port,
        "relay_port": parsed.relay_port,
    }))
    .into_response()
}

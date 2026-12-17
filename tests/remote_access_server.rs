//! 集成测试：内置远程接入服务（会合 + 中继）的黑盒 e2e。
//!
//! 覆盖装配后的链路：`POST /api/remote-access` → 运行时绑定监听 → 真实套接字 /
//! 管理 API。协议仅为本项目自有协议（魔数帧 `RTRA`），按客户端名寻址，没有远程 ID /
//! 服务端密钥。

#[path = "common/mod.rs"]
mod common;

use bytes::BytesMut;
use common::api_client::ApiClient;
use common::harness::{HarnessOpts, TestHarness};
use reqwest::StatusCode;
use rust_tunnel_remote_access::proto::{
    decode_datagram, encode_datagram, rendezvous_message, ProstMessage, RegisterPeer,
    RendezvousMessage, TestNatRequest, TestNatResponse,
};
use std::collections::HashSet;
use std::net::{TcpListener as StdTcpListener, UdpSocket as StdUdpSocket};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tokio::net::{TcpStream, UdpSocket};

/// 远程接入管理 API 路由。
const REMOTE_ACCESS_PATH: &str = "/api/remote-access";

/// 一次测试独占的端口三元组（会合 / NAT 探测由 -1 推导 / 中继）。
struct RemoteAccessPorts {
    rendezvous: u16,
    relay: u16,
}

impl RemoteAccessPorts {
    /// NAT 探测端口：由会合端口推导（-1）。
    fn nat(&self) -> u16 {
        self.rendezvous - 1
    }
}

fn used_ports() -> &'static Mutex<HashSet<u16>> {
    static USED: OnceLock<Mutex<HashSet<u16>>> = OnceLock::new();
    USED.get_or_init(|| Mutex::new(HashSet::new()))
}

fn next_rand(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

fn seed() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0x9E37_79B9_7F4A_7C15, |d| d.as_nanos() as u64);
    nanos
        ^ (u64::from(std::process::id())).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ 0x1234_5678_9ABC_DEF0
}

/// 分配「会合端口 P + NAT 端口 P-1 + 中继端口 Q」三元组，确保五个探测套接字全空闲。
fn alloc_ports() -> RemoteAccessPorts {
    let mut used = used_ports().lock().expect("端口集合锁");
    let mut state = seed();
    for _ in 0..20_000 {
        let rendezvous = u16::try_from(20_000 + next_rand(&mut state) % 12_000).expect("取模范围");
        let relay = u16::try_from(20_000 + next_rand(&mut state) % 12_000).expect("取模范围");
        if rendezvous < 3 || relay == rendezvous || relay == rendezvous - 1 {
            continue;
        }
        let nat = rendezvous - 1;
        if used.contains(&rendezvous) || used.contains(&nat) || used.contains(&relay) {
            continue;
        }
        let probes = (
            StdTcpListener::bind(("0.0.0.0", rendezvous)),
            StdUdpSocket::bind(("0.0.0.0", rendezvous)),
            StdTcpListener::bind(("0.0.0.0", nat)),
            StdUdpSocket::bind(("0.0.0.0", nat)),
            StdTcpListener::bind(("0.0.0.0", relay)),
        );
        if let (Ok(t_rp), Ok(u_rp), Ok(t_nat), Ok(u_nat), Ok(t_relay)) = probes {
            drop((t_rp, u_rp, t_nat, u_nat, t_relay));
            used.insert(rendezvous);
            used.insert(nat);
            used.insert(relay);
            return RemoteAccessPorts { rendezvous, relay };
        }
    }
    panic!("在 20000..32000 内找不到空闲的远程接入端口三元组");
}

async fn post_raw(api: &ApiClient, body: serde_json::Value) -> (StatusCode, String) {
    let resp = reqwest::Client::new()
        .post(format!("{}{REMOTE_ACCESS_PATH}", api.base()))
        .json(&body)
        .send()
        .await
        .expect("POST /api/remote-access 发送");
    let status = resp.status();
    let body = resp.text().await.expect("POST /api/remote-access 读体");
    (status, body)
}

async fn get_json(api: &ApiClient) -> serde_json::Value {
    let resp = reqwest::Client::new()
        .get(format!("{}{REMOTE_ACCESS_PATH}", api.base()))
        .send()
        .await
        .expect("GET /api/remote-access 发送");
    assert!(resp.status().is_success(), "GET 应成功: {}", resp.status());
    resp.json().await.expect("GET 响应应为 JSON")
}

async fn enable(api: &ApiClient, ports: &RemoteAccessPorts) {
    let (status, resp) = post_raw(
        api,
        serde_json::json!({
            "enabled": true,
            "rendezvous_port": ports.rendezvous,
            "relay_port": ports.relay,
        }),
    )
    .await;
    assert!(
        status.is_success(),
        "开启远程接入应成功，实得 {status}: {resp}"
    );
}

async fn tcp_open(port: u16) -> bool {
    matches!(
        tokio::time::timeout(
            Duration::from_millis(300),
            TcpStream::connect(("127.0.0.1", port))
        )
        .await,
        Ok(Ok(_))
    )
}

/// 等监听就绪 / 停用后释放（运行时在后台任务中绑定）。
async fn wait_tcp(port: u16, want: bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if tcp_open(port).await == want {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "等待 127.0.0.1:{port} {} 超时",
            if want { "监听" } else { "关闭" }
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn api_enable_starts_listeners_and_disable_stops_them() {
    let harness = TestHarness::spawn(HarnessOpts::default()).await;
    let api = ApiClient::new(harness.api_base.clone());
    let ports = alloc_ports();

    let before = get_json(&api).await;
    assert_eq!(before["enabled"], false);
    assert_eq!(before["running"], false);
    assert!(before["key"].is_null(), "响应不得再出现密钥字段");
    assert!(before["key_set"].is_null(), "响应不得再出现 key_set 字段");

    enable(&api, &ports).await;
    wait_tcp(ports.rendezvous, true).await;
    wait_tcp(ports.nat(), true).await;
    wait_tcp(ports.relay, true).await;

    let after = get_json(&api).await;
    assert_eq!(after["enabled"], true);
    assert_eq!(after["running"], true);
    assert_eq!(after["rendezvous_port"], ports.rendezvous);
    assert_eq!(after["relay_port"], ports.relay);

    let (status, resp) = post_raw(
        &api,
        serde_json::json!({
            "enabled": false,
            "rendezvous_port": ports.rendezvous,
            "relay_port": ports.relay,
        }),
    )
    .await;
    assert!(status.is_success(), "停用应成功: {status}: {resp}");
    wait_tcp(ports.rendezvous, false).await;
    wait_tcp(ports.relay, false).await;
}

#[tokio::test]
async fn invalid_port_combinations_are_rejected() {
    let harness = TestHarness::spawn(HarnessOpts::default()).await;
    let api = ApiClient::new(harness.api_base.clone());
    let ports = alloc_ports();

    // 两端口相同
    let (status, _) = post_raw(
        &api,
        serde_json::json!({
            "enabled": true,
            "rendezvous_port": ports.rendezvous,
            "relay_port": ports.rendezvous,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // 中继端口等于 NAT 探测端口（会合端口 - 1）
    let (status, _) = post_raw(
        &api,
        serde_json::json!({
            "enabled": true,
            "rendezvous_port": ports.rendezvous,
            "relay_port": ports.rendezvous - 1,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn udp_heartbeat_and_nat_probe_use_own_wire_protocol() {
    let harness = TestHarness::spawn(HarnessOpts::default()).await;
    let api = ApiClient::new(harness.api_base.clone());
    let ports = alloc_ports();
    enable(&api, &ports).await;
    wait_tcp(ports.rendezvous, true).await;

    let sock = UdpSocket::bind("127.0.0.1:0").await.expect("UDP bind");
    let server: std::net::SocketAddr = format!("127.0.0.1:{}", ports.rendezvous)
        .parse()
        .expect("addr");
    let heartbeat =
        RendezvousMessage::with(rendezvous_message::Union::RegisterPeer(RegisterPeer {
            id: "home-nas".to_owned(),
            serial: 1,
        }));
    sock.send_to(&encode_datagram(&heartbeat), server)
        .await
        .expect("发送心跳");

    let mut buf = vec![0u8; 4096];
    let (len, _) = tokio::time::timeout(Duration::from_secs(3), sock.recv_from(&mut buf))
        .await
        .expect("等待心跳应答超时")
        .expect("收心跳应答");
    let reply = decode_datagram(&buf[..len]).expect("应答应为自有协议魔数帧");
    assert!(matches!(
        reply.union,
        Some(rendezvous_message::Union::RegisterPeerResponse(_))
    ));

    // 不带魔数的裸 protobuf（旧第三方协议）必须被静默丢弃。
    let legacy =
        RendezvousMessage::with(rendezvous_message::Union::TestNatRequest(TestNatRequest {
            serial: 9,
        }))
        .encode_to_vec();
    sock.send_to(&legacy, server).await.expect("发送裸包");
    let got = tokio::time::timeout(Duration::from_millis(300), sock.recv_from(&mut buf)).await;
    assert!(got.is_err(), "无魔数帧不应得到应答");

    // 带魔数的 NAT 探测应返回观测到的源端口。
    let probe =
        RendezvousMessage::with(rendezvous_message::Union::TestNatRequest(TestNatRequest {
            serial: 7,
        }));
    sock.send_to(&encode_datagram(&probe), server)
        .await
        .expect("发送 NAT 探测");
    let (len, _) = tokio::time::timeout(Duration::from_secs(3), sock.recv_from(&mut buf))
        .await
        .expect("等待 NAT 探测应答超时")
        .expect("收 NAT 应答");
    let reply = decode_datagram(&buf[..len]).expect("NAT 应答应为自有协议魔数帧");
    match reply.union {
        Some(rendezvous_message::Union::TestNatResponse(TestNatResponse { port })) => {
            assert_eq!(
                u16::try_from(port).ok(),
                Some(sock.local_addr().expect("local").port())
            );
        }
        other => panic!("期望 TestNatResponse，实得 {other:?}"),
    }
    // 避免未使用导入告警（BytesMut 预留给后续帧流测试）。
    let _ = BytesMut::new();
}

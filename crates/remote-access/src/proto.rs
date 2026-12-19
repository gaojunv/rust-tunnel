//! 远程接入会合/中继控制消息（线协议）。
//!
//! 这是本项目的自有协议：所有控制消息包在带魔数头的帧里（见 [`crate::frame`]），
//! 消息体用 `prost` 编码。对端身份统一使用**客户端名**，没有独立数字 ID，
//! 也没有服务端密钥/公钥签名体系——会话授权由控制通道下发的一次性 token 承担。

pub use prost::Message as ProstMessage;

/// 注册/心跳：客户端声明自己的客户端名。
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct RegisterPeer {
    /// 客户端名。
    #[prost(string, tag = "1")]
    pub id: ::prost::alloc::string::String,
    /// 保留序号字段（当前恒为 0）。
    #[prost(int32, tag = "2")]
    pub serial: i32,
}

/// 注册/心跳的应答。
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct RegisterPeerResponse {}

/// 客户端的 NAT 类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, ::prost::Enumeration)]
#[repr(i32)]
pub enum NatType {
    /// 未知/未判定。
    UnknownNat = 0,
    /// 非对称 NAT：打洞通常可行。
    Asymmetric = 1,
    /// 对称 NAT：打洞通常失败，需要中继。
    Symmetric = 2,
}

/// 打洞候选地址（客户端自报；服务端只做转发与截断）。
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct Candidate {
    /// 客户端内候选序号（仅本端用于调试，对端忽略）。
    #[prost(uint32, tag = "1")]
    pub id: u32,
    /// 候选类型：0=host(LAN) 1=server-reflexive 2=mapped(UPnP/PCP) 3=predicted 4=relay。
    #[prost(uint32, tag = "2")]
    pub kind: u32,
    /// 传输协议：0=UDP 1=TCP。
    #[prost(uint32, tag = "3")]
    pub proto: u32,
    /// 地址（用 addr::encode 编码的 SocketAddr）。
    #[prost(bytes = "vec", tag = "4")]
    pub addr: Vec<u8>,
    /// 优先级，数值越小越优先。
    #[prost(uint32, tag = "5")]
    pub priority: u32,
    /// 候选代际（客户端刷新时递增；服务端只透传）。
    #[prost(uint32, tag = "6")]
    pub generation: u32,
}

/// A 端发起的打洞请求。
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct PunchHoleRequest {
    /// 目标客户端名。
    #[prost(string, tag = "1")]
    pub id: ::prost::alloc::string::String,
    /// 请求方的 NAT 类型。
    #[prost(enumeration = "NatType", tag = "2")]
    pub nat_type: i32,
    /// 客户端版本号。
    #[prost(string, tag = "6")]
    pub version: ::prost::alloc::string::String,
    /// 客户端自报的公网 UDP 端口，供对端打洞。
    #[prost(int32, tag = "7")]
    pub udp_port: i32,
    /// 强制走中继（跳过打洞）。
    #[prost(bool, tag = "8")]
    pub force_relay: bool,
    /// IPv6 套接字地址候选。
    #[prost(bytes = "vec", tag = "10")]
    pub socket_addr_v6: Vec<u8>,
    /// 请求方自己的客户端名：供服务端查它**由心跳观测到的登记 UDP 映射**，作为反向打洞目标。
    ///
    /// 老客户端不填（空串）：服务端退回按来源 IP 匹配唯一在线对端；仍找不到才用 `udp_port`。
    #[prost(string, tag = "11")]
    pub requester_id: ::prost::alloc::string::String,
    /// 请求方自报的打洞候选地址列表（服务端截断后转发给目标端；旧服务端忽略）。
    #[prost(message, repeated, tag = "12")]
    pub candidates: Vec<Candidate>,
    /// 为 true 时服务端忽略同内网分支、强制下发 `PunchHole`（其余字段的计算方式不变）。
    #[prost(bool, tag = "13")]
    pub force_punch: bool,
}

/// 服务端下发给被控端（B 端）的打洞通知。
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct PunchHole {
    /// 请求方（A 端）的套接字地址。
    #[prost(bytes = "vec", tag = "1")]
    pub socket_addr: Vec<u8>,
    /// 建议使用的中继服务器地址。
    #[prost(string, tag = "2")]
    pub relay_server: ::prost::alloc::string::String,
    /// 请求方 NAT 类型。
    #[prost(enumeration = "NatType", tag = "3")]
    pub nat_type: i32,
    /// 请求方打洞端口：新服务端填请求方**登记的 UDP 映射端口**（心跳观测，恒新鲜），
    /// 老服务端/查不到时才是客户端自报值。反向打洞优先用它（见 `requester_udp_addr`）。
    #[prost(int32, tag = "4")]
    pub udp_port: i32,
    /// 强制中继。
    #[prost(bool, tag = "5")]
    pub force_relay: bool,
    /// 请求方 IPv6 候选。
    #[prost(bytes = "vec", tag = "7")]
    pub socket_addr_v6: Vec<u8>,
    /// 请求方在服务端登记的完整 UDP 映射地址（编码地址）；空 = 服务端没有登记记录。
    ///
    /// 与 `socket_addr` 不同：后者是信令 TCP 源地址（必须原样回显用于路由），本字段是
    /// **真正能被打洞打通的 UDP 映射**，可跨多出口（IP 与信令源地址不同）使用。
    #[prost(bytes = "vec", tag = "8")]
    pub requester_udp_addr: Vec<u8>,
    /// 请求方自报的打洞候选地址（服务端截断后转发；末尾可能追加请求方的 TCP 端点候选）。
    #[prost(message, repeated, tag = "9")]
    pub requester_candidates: Vec<Candidate>,
}

/// NAT 类型探测请求。
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct TestNatRequest {
    /// 请求序号，原样回显。
    #[prost(int32, tag = "1")]
    pub serial: i32,
}

/// NAT 类型探测应答：回报服务端观察到的源端口与完整源地址。
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct TestNatResponse {
    /// 服务端观察到的客户端源端口。
    #[prost(int32, tag = "1")]
    pub port: i32,
    /// 服务端观察到的完整源地址（`addr::encode` 编码；旧客户端忽略）。
    #[prost(bytes = "vec", tag = "2")]
    pub addr: Vec<u8>,
}

/// 被控端（B 端）回给服务端的打洞结果，由服务端转交给请求方。
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct PunchHoleSent {
    /// 被控端的套接字地址（回显请求方地址，用于路由应答）。
    #[prost(bytes = "vec", tag = "1")]
    pub socket_addr: Vec<u8>,
    /// 被控端客户端名。
    #[prost(string, tag = "2")]
    pub id: ::prost::alloc::string::String,
    /// 被控端建议的中继服务器。
    #[prost(string, tag = "3")]
    pub relay_server: ::prost::alloc::string::String,
    /// 被控端 NAT 类型。
    #[prost(enumeration = "NatType", tag = "4")]
    pub nat_type: i32,
    /// 被控端版本号。
    #[prost(string, tag = "5")]
    pub version: ::prost::alloc::string::String,
    /// IPv6 候选。
    #[prost(bytes = "vec", tag = "7")]
    pub socket_addr_v6: Vec<u8>,
    /// 被控端自报的打洞候选地址（服务端截断后转发；旧服务端忽略）。
    #[prost(message, repeated, tag = "8")]
    pub candidates: Vec<Candidate>,
}

/// 服务端对打洞请求的应答。
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct PunchHoleResponse {
    /// 目标端地址（已编码）；打洞成功前为空。
    #[prost(bytes = "vec", tag = "1")]
    pub socket_addr: Vec<u8>,
    /// 失败原因。
    #[prost(enumeration = "punch_hole_response::Failure", tag = "3")]
    pub failure: i32,
    /// 建议的中继服务器。
    #[prost(string, tag = "4")]
    pub relay_server: ::prost::alloc::string::String,
    /// 目标端 NAT 类型，或「双方在同一内网」标记。
    #[prost(oneof = "punch_hole_response::Union", tags = "5, 6")]
    pub union: ::core::option::Option<punch_hole_response::Union>,
    /// 其它失败原因的自由文本。
    #[prost(string, tag = "7")]
    pub other_failure: ::prost::alloc::string::String,
    /// 目标端是否走 UDP。
    #[prost(bool, tag = "9")]
    pub is_udp: bool,
    /// IPv6 地址候选。
    #[prost(bytes = "vec", tag = "11")]
    pub socket_addr_v6: Vec<u8>,
    /// 目标端自报的打洞候选地址（服务端截断后转发；末尾可能追加目标端的 TCP 端点候选）。
    #[prost(message, repeated, tag = "12")]
    pub peer_candidates: Vec<Candidate>,
}

/// [`PunchHoleResponse`] 的 oneof 分支与失败枚举。
pub mod punch_hole_response {
    /// 应答携带的互斥信息：NAT 类型或同内网标记。
    #[derive(Clone, PartialEq, ::prost::Oneof)]
    pub enum Union {
        /// 目标端 NAT 类型。
        #[prost(enumeration = "super::NatType", tag = "5")]
        NatType(i32),
        /// 双方处于同一内网（应改用本地地址直连）。
        #[prost(bool, tag = "6")]
        IsLocal(bool),
    }

    /// 打洞失败原因。
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, ::prost::Enumeration)]
    #[repr(i32)]
    pub enum Failure {
        /// 目标不存在。
        IdNotExist = 0,
        /// 目标离线。
        Offline = 2,
    }
}

/// 请求本地地址：同内网场景下改由服务端回传双方内网地址。
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct FetchLocalAddr {
    /// 请求方套接字地址。
    #[prost(bytes = "vec", tag = "1")]
    pub socket_addr: Vec<u8>,
    /// 中继服务器。
    #[prost(string, tag = "2")]
    pub relay_server: ::prost::alloc::string::String,
    /// IPv6 地址候选。
    #[prost(bytes = "vec", tag = "3")]
    pub socket_addr_v6: Vec<u8>,
}

/// 本地地址应答。
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct LocalAddr {
    /// 请求方自己的公网地址。
    #[prost(bytes = "vec", tag = "1")]
    pub socket_addr: Vec<u8>,
    /// 被控端的内网地址。
    #[prost(bytes = "vec", tag = "2")]
    pub local_addr: Vec<u8>,
    /// 中继服务器。
    #[prost(string, tag = "3")]
    pub relay_server: ::prost::alloc::string::String,
    /// 对端客户端名。
    #[prost(string, tag = "4")]
    pub id: ::prost::alloc::string::String,
    /// 对端版本。
    #[prost(string, tag = "5")]
    pub version: ::prost::alloc::string::String,
    /// IPv6 地址候选。
    #[prost(bytes = "vec", tag = "6")]
    pub socket_addr_v6: Vec<u8>,
}

/// 向中继服务器申请配对（中继数据面的唯一控制消息）。
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct RequestRelay {
    /// 本端客户端名。
    #[prost(string, tag = "1")]
    pub id: ::prost::alloc::string::String,
    /// 配对令牌：两端以相同 `uuid` 相认（会话 ID）。
    #[prost(string, tag = "2")]
    pub uuid: ::prost::alloc::string::String,
    /// 本端套接字地址。
    #[prost(bytes = "vec", tag = "3")]
    pub socket_addr: Vec<u8>,
    /// 中继服务器地址。
    #[prost(string, tag = "4")]
    pub relay_server: ::prost::alloc::string::String,
    /// 是否加密。
    #[prost(bool, tag = "5")]
    pub secure: bool,
}

/// 中继服务器的配对应答。
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct RelayResponse {
    /// 对端地址。
    #[prost(bytes = "vec", tag = "1")]
    pub socket_addr: Vec<u8>,
    /// 配对令牌。
    #[prost(string, tag = "2")]
    pub uuid: ::prost::alloc::string::String,
    /// 中继服务器。
    #[prost(string, tag = "3")]
    pub relay_server: ::prost::alloc::string::String,
    /// 配对成功时携带的对端客户端名。
    #[prost(oneof = "relay_response::Union", tags = "4")]
    pub union: ::core::option::Option<relay_response::Union>,
    /// 拒绝原因。
    #[prost(string, tag = "6")]
    pub refuse_reason: ::prost::alloc::string::String,
    /// 对端版本。
    #[prost(string, tag = "7")]
    pub version: ::prost::alloc::string::String,
    /// IPv6 地址候选。
    #[prost(bytes = "vec", tag = "10")]
    pub socket_addr_v6: Vec<u8>,
}

/// [`RelayResponse`] 的 oneof 分支。
pub mod relay_response {
    /// 配对成功时携带的对端标识。
    #[derive(Clone, PartialEq, ::prost::Oneof)]
    pub enum Union {
        /// 对端客户端名。
        #[prost(string, tag = "4")]
        Id(::prost::alloc::string::String),
    }
}

/// 批量查询在线状态。
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct OnlineRequest {
    /// 查询方客户端名。
    #[prost(string, tag = "1")]
    pub id: ::prost::alloc::string::String,
    /// 待查询的客户端名列表。
    #[prost(string, repeated, tag = "2")]
    pub peers: ::prost::alloc::vec::Vec<::prost::alloc::string::String>,
}

/// 在线状态应答：位图顺序与 [`OnlineRequest::peers`] 一一对应。
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct OnlineResponse {
    /// 紧凑状态位图。
    #[prost(bytes = "vec", tag = "1")]
    pub states: Vec<u8>,
}

/// 客户端经 TCP 信令连接登记自己的 TCP 打洞端点（服务端以该连接源地址为准）。
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct RegisterTcpEndpoint {
    /// 客户端名。
    #[prost(string, tag = "1")]
    pub id: ::prost::alloc::string::String,
}

/// TCP 端点登记应答：回报服务端观测到的公网 TCP 地址（`addr::encode` 编码）。
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct RegisterTcpEndpointResponse {
    /// 服务端观测到的 TCP 源地址（`addr::encode` 编码）。
    #[prost(bytes = "vec", tag = "1")]
    pub addr: Vec<u8>,
}

/// 会合/中继服务端的统一控制消息信封。
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct RendezvousMessage {
    /// 消息体。
    #[prost(
        oneof = "rendezvous_message::Union",
        tags = "6, 7, 8, 9, 10, 11, 12, 13, 18, 19, 20, 21, 23, 24, 25, 26"
    )]
    pub union: ::core::option::Option<rendezvous_message::Union>,
}

/// [`RendezvousMessage`] 的消息体枚举。
pub mod rendezvous_message {
    /// 所有可用的控制消息变体。
    #[derive(Clone, PartialEq, ::prost::Oneof)]
    pub enum Union {
        /// 注册/心跳。
        #[prost(message, tag = "6")]
        RegisterPeer(super::RegisterPeer),
        /// 注册/心跳应答。
        #[prost(message, tag = "7")]
        RegisterPeerResponse(super::RegisterPeerResponse),
        /// 打洞请求（A → 服务端）。
        #[prost(message, tag = "8")]
        PunchHoleRequest(super::PunchHoleRequest),
        /// 打洞通知（服务端 → B）。
        #[prost(message, tag = "9")]
        PunchHole(super::PunchHole),
        /// 打洞结果（B → 服务端）。
        #[prost(message, tag = "10")]
        PunchHoleSent(super::PunchHoleSent),
        /// 打洞应答（服务端 → A）。
        #[prost(message, tag = "11")]
        PunchHoleResponse(super::PunchHoleResponse),
        /// 请求本地地址。
        #[prost(message, tag = "12")]
        FetchLocalAddr(super::FetchLocalAddr),
        /// 本地地址应答。
        #[prost(message, tag = "13")]
        LocalAddr(super::LocalAddr),
        /// 中继配对请求。
        #[prost(message, tag = "18")]
        RequestRelay(super::RequestRelay),
        /// 中继配对应答。
        #[prost(message, tag = "19")]
        RelayResponse(super::RelayResponse),
        /// NAT 类型探测请求。
        #[prost(message, tag = "20")]
        TestNatRequest(super::TestNatRequest),
        /// NAT 类型探测应答。
        #[prost(message, tag = "21")]
        TestNatResponse(super::TestNatResponse),
        /// 在线状态查询。
        #[prost(message, tag = "23")]
        OnlineRequest(super::OnlineRequest),
        /// 在线状态应答。
        #[prost(message, tag = "24")]
        OnlineResponse(super::OnlineResponse),
        /// TCP 打洞端点登记（客户端 → 服务端）。
        #[prost(message, tag = "25")]
        RegisterTcpEndpoint(super::RegisterTcpEndpoint),
        /// TCP 打洞端点登记应答（服务端 → 客户端）。
        #[prost(message, tag = "26")]
        RegisterTcpEndpointResponse(super::RegisterTcpEndpointResponse),
    }
}

impl RendezvousMessage {
    /// 用单个消息体包装成信封。
    #[must_use]
    pub fn with(union: rendezvous_message::Union) -> Self {
        Self { union: Some(union) }
    }
}

/// 把控制消息编码为 UDP 数据报载荷（魔数 + 版本 + 消息体）。
#[must_use]
pub fn encode_datagram(msg: &RendezvousMessage) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + msg.encoded_len());
    out.extend_from_slice(&crate::frame::WIRE_MAGIC);
    out.push(crate::frame::WIRE_VERSION);
    msg.encode_to_vec_into(&mut out);
    out
}

/// 解码 UDP 数据报载荷；魔数/版本不符或消息体非法时返回 `None`。
#[must_use]
pub fn decode_datagram(bytes: &[u8]) -> Option<RendezvousMessage> {
    if bytes.len() < 5
        || bytes[..4] != crate::frame::WIRE_MAGIC
        || bytes[4] != crate::frame::WIRE_VERSION
    {
        return None;
    }
    <RendezvousMessage as ProstMessage>::decode(&bytes[5..]).ok()
}

trait EncodeInto {
    fn encode_to_vec_into(&self, out: &mut Vec<u8>);
}

impl EncodeInto for RendezvousMessage {
    fn encode_to_vec_into(&self, out: &mut Vec<u8>) {
        let encoded = self.encode_to_vec();
        out.extend_from_slice(&encoded);
    }
}

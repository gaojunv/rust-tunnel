//! 连接与传输基础：把「一条双向字节流」建起来（中继 / 同内网直连 / NAT 打洞），
//! 以及跑在其上的可靠层、拥塞与发送节奏控制（QoS / 带宽估计 / FEC / 分片 / 路径迁移）。
//!
//! 本组只关心「字节怎么走、怎么走得稳、怎么走得快」，不涉及会话消息语义或音画编解码；
//! 成员模块经 crate 根的同名别名对外暴露，路径与平铺时代保持一致。

pub mod bw;
pub(crate) mod candidate;
pub mod chunk;
pub(crate) mod chunk_stream;
pub mod fec;
pub(crate) mod mapped;
pub(crate) mod migrate;
pub(crate) mod nat;
pub(crate) mod punch;
pub mod qos;
pub(crate) mod reliable;
pub mod signaling;
pub(crate) mod tcp_punch;
pub mod transport;

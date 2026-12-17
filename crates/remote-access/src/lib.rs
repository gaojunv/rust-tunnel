// 测试代码豁免 panic 风险 lint（生产代码仍告警）
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

//! 远程接入服务（会合 + 中继）。
//!
//! 本 crate 提供 rust-tunnel 自有远程控制数据面的服务端组件：
//!
//! - [`peer`]：在线客户端登记表（以客户端名为标识）
//! - [`frame`]：自有控制帧编解码（魔数头 `RTRA` + 版本 + 长度前缀）
//! - [`proto`]：控制消息定义（`prost` 编码）
//! - [`addr`]：控制消息里传套接字地址的编解码
//! - [`relay`]：中继服务器（按会话 ID 配对后裸字节转发）
//! - [`rendezvous`]：会合服务器（注册、心跳、打洞协调、内网直连地址交换、NAT 探测）
//!
//! 会话鉴权不依赖会合服务器：服务端经控制通道下发一次性 token，两端在数据面握手时校验。
//! 本协议与任何第三方远程桌面协议不互通。

pub mod addr;
pub mod frame;
pub mod peer;
pub mod proto;
pub mod relay;
pub mod rendezvous;

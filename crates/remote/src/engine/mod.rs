//! 会话引擎：会话帧协议与握手（[`session`]）、握手鉴权（[`auth`]）、数据面加密
//! （[`crypto`]）、出站优先级队列（[`outbound`]）、控制器/被控端会话循环
//! （[`controller`] / [`controlled`]），以及输入缓冲、延迟观测、时钟与统计等会话内支撑设施。
//!
//! 本组是远程控制的核心状态机；成员模块经 crate 根的同名别名对外暴露，
//! 路径与平铺时代保持一致。

pub mod auth;
pub mod clock;
pub mod controlled;
pub mod controller;
pub mod crypto;
pub(crate) mod input_buffer;
pub mod latency;
pub(crate) mod outbound;
pub mod session;
pub mod stats;

//! 应用编排与文件：面向 `crates/client-gui` / 服务端控制面的门面（[`manager`]）、
//! 被控端接入确认（[`approval`]）、沙箱文件服务（[`file`]）与会话内文件传输状态机
//! （[`transfer`]）。
//!
//! 本组把引擎能力编排成上层可调用的入口；成员模块经 crate 根的同名别名对外暴露，
//! 路径与平铺时代保持一致。

pub mod approval;
pub mod file;
pub mod manager;
pub mod transfer;

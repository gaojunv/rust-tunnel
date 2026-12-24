//! Windows 无人值守被控端的平台层与**服务主机**（库形态）。
//!
//! # 为什么改成库
//!
//! 以前这是一个独立 exe（`rust-tunnel-client-service.exe`），GUI 要额外安装它才能开启
//! 无人值守；用户看到的是「两个程序」。现在服务主机直接编进 GUI 客户端本体：
//! `rust-tunnel-client-gui.exe --service-run` 就是 SCM 拉起的 SYSTEM 服务，
//! 它再用 `CreateProcessAsUserW` 拉起同一个 exe 的 `--instance` 作为无头实例。
//!
//! 模块划分保持不变：
//! - [`args`] —— 旧的独立服务 exe 命令行解析（保留给探针/兼容 CLI）
//! - [`supervise`] —— 监督策略的**纯逻辑**（会话变化 → 是否重建、退避阶梯、实例命令行），
//!   无平台分支，任何平台都有单测
//! - `host`（仅 Windows）—— 控制台工具 / 服务进程 / 子实例三条路径，以及给 GUI 的
//!   单文件安装、卸载与 `--service-run` 入口

#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]

pub mod args;
pub mod supervise;

#[cfg(windows)]
pub mod host;

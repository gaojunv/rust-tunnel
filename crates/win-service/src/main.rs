// 测试代码豁免 panic 风险 lint（生产代码仍告警）。
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, clippy::panic))]
//! `rust-tunnel-client-service`（兼容命令）与旧探针入口。
//!
//! 无人值守被控端已并入 `rust-tunnel-client-gui.exe`（`--service-run` /
//! `--unattended-install` / `--unattended-uninstall`），本 bin 只为兼容旧命令行与
//! 阶段 0 真机探针保留；核心逻辑在 [`rust_tunnel_win_service`] 库里。

#[cfg(windows)]
fn main() {
    rust_tunnel_win_service::host::main();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("本程序只在 Windows 上有意义（无人值守被控端）。");
    eprintln!("命令一览：\n");
    eprintln!("{}", rust_tunnel_win_service::args::USAGE);
    std::process::exit(2);
}

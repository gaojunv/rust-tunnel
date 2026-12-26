# vendor/eframe（eframe 0.31.1 + 本地补丁）

- 来源：crates.io `eframe 0.31.1`（`eframe-0.31.1/src`、`Cargo.toml`、`data/`；MIT OR Apache-2.0）
- 根 `Cargo.toml` 的 `[patch.crates-io]` 把 `eframe` 指到这里。

## 补丁

| 位置 | 改动 |
|---|---|
| `src/native/run.rs` 的 `check_redraw_requests` | 到期重绘项全部处理完且**没有后续排程**时把 `ControlFlow` 设回 `Wait`（原实现只在 `Some(next)` 时覆盖 `ControlFlow::Poll`）。 |
| 新增 `src/native/macos_fullscreen.rs`，替换 wgpu/glow 集成中的 `update_viewport_info` 与 `process_viewport_commands` 调用 | macOS 上把 `ViewportCommand::Fullscreen` 改为 winit 简单全屏（`WindowExtMacOS::set_simple_fullscreen`，并先 `set_borderless_game(true)`），不再走 AppKit 原生 `toggleFullScreen:`；`ViewportInfo::fullscreen` 同步反映 `simple_fullscreen()`。 |

## 为什么

Windows 上窗口隐藏（`ViewportCommand::Visible(false)`，主窗口 × 隐藏到托盘）后
`window.request_redraw()` 不再产生 `RedrawRequested`（隐藏窗口收不到 WM_PAINT）。
隐藏前最后一帧排的 `request_repaint_after`（主窗口每帧末尾的 600 ms 保底重绘）
到期时，`check_redraw_requests` 先 `set_control_flow(Poll)` 再 `request_redraw()`，
`windows_next_repaint_times` 被清空、没东西再改回 `Wait` —— winit 事件循环从此
空转，一个线程恒定 100% CPU（20 核机器上任务管理器显示 ~25%），直到窗口重新显示。

0.31.x 没有后续修复版（0.31.1 是最后一个 0.31）；升 0.32+ 带 egui API 大改。
升级 eframe 时可删掉本目录并移除 `[patch.crates-io]` 里的 `eframe` 条目——先确认
上游 `check_redraw_requests` 已修，否则把上面的 `else if any_due { Wait }` 重新移植。

## macOS 全屏为何改用简单全屏

`RustTunnel.app` 的 Info.plist 设置 `LSUIElement=true`（托盘常驻、无 Dock 图标，Accessory
激活策略）。这类应用调 AppKit 原生 `toggleFullScreen:` 会静默失败：winit 内部状态记成全屏，
窗口帧却完全不变（表现为应用切到全屏 HUD、窗口仍是原尺寸，退出全屏也无变化）。winit 的
`set_simple_fullscreen` 不新建 Space，直接把窗口帧铺满 `screen.frame()`（覆盖菜单栏/程序坞）
并隐藏标题栏与菜单栏/程序坞，托盘应用可用；退出时按保存的原始帧/样式还原。补丁只在
macOS 生效，Windows/Linux 路径不变。

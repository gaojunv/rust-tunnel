# vendor/eframe（eframe 0.31.1 + 本地补丁）

- 来源：crates.io `eframe 0.31.1`（`eframe-0.31.1/src`、`Cargo.toml`、`data/`；MIT OR Apache-2.0）
- 根 `Cargo.toml` 的 `[patch.crates-io]` 把 `eframe` 指到这里。

## 补丁

| 位置 | 改动 |
|---|---|
| `src/native/run.rs` 的 `check_redraw_requests` | 到期重绘项全部处理完且**没有后续排程**时把 `ControlFlow` 设回 `Wait`（原实现只在 `Some(next)` 时覆盖 `ControlFlow::Poll`）。 |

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

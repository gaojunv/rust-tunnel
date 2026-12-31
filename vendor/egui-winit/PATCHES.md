# vendor/egui-winit（egui-winit 0.31.1 + 本地补丁）

- 来源：crates.io `egui-winit 0.31.1`（`src`、`Cargo.toml`、`README.md`；MIT OR Apache-2.0）
- 根 `Cargo.toml` 的 `[patch.crates-io]` 把 `egui-winit` 指到这里。

## 补丁

| 位置 | 改动 |
|---|---|
| `src/lib.rs` `on_keyboard_input` 的 `is_paste_command` 分支 | 不再要求本地剪贴板有非空文本：`self.clipboard.get()` 拿不到（空 / 图片 / 文件列表 / 读取失败）时也给 `Event::Paste(String::new())`。 |

## 为什么

上游在 Ctrl/Cmd+V 命中剪贴板快捷键时**直接 return**——不发 `Event::Key`，只有在
**本机**剪贴板确有非空文本时才补一条 `Event::Paste`。远程控制会话（client-gui
`remote/view.rs::capture_input`）正是靠 `Event::Copy/Cut/Paste` 反推并往远端合成
`Ctrl+C/X/V`：本机剪贴板没有文本（刚开机、上次复制的是文件/图片、被别的进程占用）时
Ctrl+V 被整条吞掉，远端永远收不到。表现为「在远端里复制 → 在远端里粘贴」没反应
（远端的剪贴板其实已经有内容，只是粘贴键没发过去）。

空串 `Paste("")` 对全局的本地 `TextEdit` 是无害 no-op（插入零个字符），不改变控制器
本地的粘贴语义；非空路径保持上游行为（只多了 `\r\n` → `\n` 归一化不变）。

升级 egui 0.32+ 时先确认上游是否已改为无条件产出 `Paste`（或另有非剪贴板来源的粘贴
信号），否则把这一处重新移植（`crates/remote/tests/vendor_patches.rs` 有机械锁）。

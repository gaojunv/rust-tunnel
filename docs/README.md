# 文档索引

仓库根目录只保留标准入口文件：[`README.md`](../README.md)、[`README_EN.md`](../README_EN.md)、[`AGENTS.md`](../AGENTS.md)、[`CLAUDE.md`](../CLAUDE.md)、[`SECURITY.md`](../SECURITY.md)。
其余专题文档按主题放在 `docs/` 下：

## 远程接入与数据面（`remote/`）

| 文档 | 内容 |
|---|---|
| [`remote/REMOTE-ACCESS.md`](remote/REMOTE-ACCESS.md) | 内置远程接入服务（会合 21115/21116 + 中继 21117）：协议、部署、防火墙、客户端互控与安全模型 |
| [`remote/PUNCH-STRATEGY.md`](remote/PUNCH-STRATEGY.md) | 远程直连（打洞）能力提升方案：多候选、多协议、并行探测、中继先行的 ICE-lite 路线 |
| [`remote/REMOTE-LATENCY-REVIEW.md`](remote/REMOTE-LATENCY-REVIEW.md) | 远程控制数据面延迟审查（Windows → Windows） |
| [`remote/PERF-OPTIMIZATION-PLAN.md`](remote/PERF-OPTIMIZATION-PLAN.md) | 全链路性能优化方案：延迟、CPU/GPU/内存占用、弱网与极端网络稳定性（对标 ToDesk / UU 远程等） |

## Windows（`windows/`）

| 文档 | 内容 |
|---|---|
| [`windows/WINDOWS-SECURE-DESKTOP.md`](windows/WINDOWS-SECURE-DESKTOP.md) | Windows 无人值守被控端：SYSTEM 服务 + 安全桌面（根因、架构、部署、真机验收清单） |
| [`windows/WINDOWS-REMOTE-PERF.md`](windows/WINDOWS-REMOTE-PERF.md) | Windows → Windows 4K60 流畅性排查与优化 |

## macOS（`macos/`）

| 文档 | 内容 |
|---|---|
| [`macos/MACOS-REMOTE.md`](macos/MACOS-REMOTE.md) | macOS 14+ 远程控制对齐：采集、硬编解码、脏矩形补丁、音频转发、无人值守 |
| [`macos/MACOS-UNATTENDED.md`](macos/MACOS-UNATTENDED.md) | macOS 无人值守被控端可行性研究（登录窗口能力边界与分阶段架构） |
| [`macos/MACOS-LOGIN-AGENT.md`](macos/MACOS-LOGIN-AGENT.md) | macOS 登录窗口只读 agent（P1）：安装、验证与限制 |

## Android（`android/`）

| 文档 | 内容 |
|---|---|
| [`android/ANDROID-REMOTE.md`](android/ANDROID-REMOTE.md) | Android 平板远程控制器：环境变量、JNI 契约与真机验证矩阵 |
| [`android/ANDROID-SURFACE-DECODE.md`](android/ANDROID-SURFACE-DECODE.md) | 安卓硬解 Surface 零拷贝输出改造实施清单 |

## 维护约定

- 新增专题文档按主题归入 `docs/<topic>/`，并更新本索引。
- 其他文档/代码引用这里的文档时，使用仓库根相对路径（如 `docs/windows/WINDOWS-SECURE-DESKTOP.md`）；同一目录内的文档之间可用相对链接。

# 远程直连（打洞）能力提升方案

> 目标：把远程控制数据面的 P2P 直连成功率尽可能拉高，覆盖家用 CGNAT、企业网络（无 IPv6 / UDP 受限 / 对称 NAT）、手机热点等复杂场景；直连不可得时也不牺牲首帧速度与稳定性。
>
> 结论先行：**当前实现是"单套接字 + 粗分类硬门禁 + 串行尝试"的极简 UDP 打洞；要覆盖复杂网络，需要升级为"多候选、多协议、并行探测、中继先行、后台升级"的 ICE-lite 架构**，并补齐 TCP 同时打开（ToDesk 的 P2P TCP 同类能力）与路由器端口映射。

---

## 1. 现状诊断

### 1.1 当前链路（代码事实）

- 每个客户端一条 IPv4 UDP 套接字（`0.0.0.0:0`）+ 可选一条 IPv6 UDP 套接字；TCP 直连监听两个（`crates/remote/src/signaling.rs::new`）。
- 构造时做一次 NAT 分类：同一套接字向会合服务的 `rendezvous_port` 与 `rendezvous_port - 1` 各发一次 `TestNatRequest`，比较服务端观测到的源端口（`probe_nat` / `nat.rs::classify`）。
- 控制器建立（`establish`，`signaling.rs:1346`）严格串行：
  `signal_punch`（最长 3s）→ IPv6 打洞（3s）→ IPv4 打洞（3s）→ `RequestRelay` + 连中继。
- 被控端建立（`establish_controlled`）：打洞 `accept`（3s）、同内网 TCP 直连、中继推送三者竞争；`punch_enabled` 要求 `nat_class != Symmetric` 且本端有 IPv6 或非对称。
- 收到 `PunchHole` 的被控端向请求方登记地址反打裸探测 3s（`punch::punch_back` / `spawn_punch_hole_reply`）。
- 对称 NAT 是三处**硬否决**：`NatCache::should_punch`、`establish_controlled::punch_enabled`、`migrate_controller`。
- 打洞失败按"对端名"缓存 10 分钟（`NAT_FAILURE_TTL`）；中继会话 30s 后才开始尝试会话内迁移，最多 5 次。

### 1.2 关键短板（按影响排序）

| # | 短板 | 代码位置 | 影响 |
|---|---|---|---|
| 1 | **对称 NAT 一刀切，根本不试** | `nat.rs:91`、`signaling.rs:1267`、`signaling.rs:1096` | 移动热点 / 企业出口一旦被判 `Symmetric`，控制器零探测直接回中继；被控端也不接受打洞。而 ToDesk 等在同样网络下能通，多靠 TCP 同时打开 / 多端口 / IPv6 等旁路 |
| 2 | **分类只看"同一 IP 的两个端口"** | `nat.rs:57`、`signaling.rs:1705` | 只能识别 APDM（地址+端口相关映射），识别不了 ADM（地址相关映射）；也完全不测过滤行为。误判/漏判都直接喂给硬否决 |
| 3 | **反向打洞窗口与控制器时序错位** | `signaling.rs:1377-1390`、`punch.rs:46` | 被控端 `punch_back` 只持续 `PUNCH_BUDGET=3s`（从收到 `PunchHole` 起算）；控制器却先试 v6 3s 再试 v4 3s。等控制器开打 v4，被控端的反打窗口往往已关，v4 打洞白白失败 |
| 4 | **控制器打洞阻塞在中继之前** | `signaling.rs:1355-1418` | 最坏 3+3+3=9s 才连中继，首帧体验差；且打洞失败后 10 分钟内同一对端直接不试（`NatCache`），只剩 30s 后的迁移兜底 |
| 5 | **单套接字、单映射、单候选** | `signaling.rs:658-688` | 没有多端口并发/端口预测的余地；只会交换"服务端观测到的一个 v4 地址 + 一个全局 v6 地址"，没有局域网 host 候选、UPnP/PCP 映射候选 |
| 6 | **无 TCP P2P** | `remote/` 全模块 | UDP 被企业防火墙拦、或双方都是严格对称 NAT 时，只剩 TCP 中继。ToDesk 状态分类里有 `P2P TCP`，正是补这一档 |
| 7 | **无路由器端口映射** | — | 家用单层 NAT 场景本可直接拿到稳定公网映射（UPnP IGD / NAT-PMP / PCP），却仍靠打洞碰运气 |
| 8 | **同公网 IP 被判定"同内网"，缺失 UDP 兜底** | `rendezvous.rs::handle_punch_hole_request`（`same_intranet`） | 两台机器在不同私网、共用同一个 CGNAT 出口 IP 时，服务端只回 `FetchLocalAddr`，局域网直连必失败，也不会尝试 UDP 打洞（hairpin / 公网回环） |
| 9 | **失败缓存键只有对端名，无网络指纹** | `nat.rs:74` | 换 Wi-Fi / 切热点后旧失败记录仍生效 10 分钟 |
| 10 | **缺可观测性** | `signaling.rs` 里多为 `debug!` | 没有结构化的候选/尝试/结果记录，无法量化优化效果，也无法向用户解释"为什么走中继" |

### 1.3 它如何解释我们遇到的三个现象

- **家里 ↔ 公司**：公司侧无 IPv6；若公司出口按目的地址/端口分配映射（APDM），当前分类会判 `Symmetric` 并直接跳过打洞（短板 1）；即使漏判成 Cone，也会撞上短板 3 的时序错位（反打窗口已关）→ 家里 NAT 丢弃公司 SYN → 公司"收不到握手应答"。
- **平板走手机热点 ↔ 家和公司**：移动网络 CGNAT 通常就是 APDM，且没有/很少有可用的映射保持，短板 1 直接判死；平板即使有 IPv6，对端公司没有 IPv6 也没用。
- **ToDesk 同样网络能 P2P**：其公开的连接状态至少区分 `P2P`（UDP 打洞）、`P2P TCP`（TCP 直连）、`TCP 中转`、`UDP 中转`、`RUDP 中转`。它在 UDP 打洞之外还有 TCP 直连路径与多路径选择；我们只有单套接字 UDP 打洞 + TCP 中继。

---

## 2. 可借鉴的成熟机制

| 来源 | 核心机制 | 我们采用的点 |
|---|---|---|
| **ToDesk**（闭源，按公开状态分类推断） | P2P(UDP) / P2P TCP / TCP 中转 / UDP 中转 / RUDP 中转；按网络情况自动选路 | 多传输并行尝试；补 **TCP P2P**；中继永远可用 |
| **WebRTC ICE**（RFC 8445 / Trickle ICE RFC 8838） | 候选收集（host / srflx / prflx / relay）→ 交换 → 并行连通性检查（Ta 节流、触发式检查、角色/提名）→ 对端反射候选（prflx） | 候选模型、并行检查、优先 v6、收到即学 prflx、按优先级排序 |
| **STUN**（RFC 8489 / NAT 行为发现 RFC 5780） | 同一套接字向多个目的 IP/端口探测，区分 EIM/ADM/APDM；过滤类型测试 | NAT 画像只作**排序提示**，绝不作为硬门禁 |
| **RFC 4787 / 6888（CGNAT）** | 映射与过滤行为分类；CGNAT 要求 | 理解"端口受限 cone 为什么要先出包开窗"；多端口预测的边界 |
| **Tailscale** | 多端点发现 + ping/pong 多路径探测 + DERP 中继托底 + 直连成功后无缝升级 | **中继先行、首帧不等打洞**；后台升级到 P2P |
| **ZeroTier / frp xtcp / Natter** | 多路径、UDP 打洞、端口预测/生日攻击 | 小规模端口预测（多套接字 + 邻近端口窗口），不做大范围扫描 |
| **UPnP IGD / NAT-PMP (RFC 6886) / PCP (RFC 6887)** | 本机主动向网关申请公网端口映射 | 单层 NAT 直接获得可入站映射候选 |
| **TCP Simultaneous Open**（RFC 793；Ford et al.《Peer-to-Peer Communication Across NAT》） | 双方 bind 同一本地端口、同时 `connect` 对方公网端点，SYN 交叉后直接 ESTABLISHED | TCP P2P 打洞；同时补 `relay` 端口之外的 TCP 443 备选 |

不照搬的部分：不做 SDP/DTLS/ICE Full 的完整栈、不新增一套加密（继续用一次性 token + `conn_id` / 既有 AEAD 会话层），只在现有会合协议上做轻量 ICE-lite 扩展。

---

## 3. 目标架构

### 3.1 五段流水线

```
┌──────────────────────── 会话开始 ────────────────────────┐
│                                                         │
│ ① 中继先行（并行）        ② 候选收集                      │
│   RequestRelay + 连中继     - host(v4/v6)                 │
│   立刻有可用字节流           - srflx(v4，多套接字)          │
│                             - IPv6(全部全局地址)           │
│                             - UPnP/PCP/NAT-PMP 映射        │
│                             - 局域网 host（同内网）          │
│                                    │                    │
│                                    ▼                    │
│ ③ 候选交换（经会合服务，兼容旧字段/旧客户端）                  │
│                                    │                    │
│                                    ▼                    │
│ ④ 并发连通性检查（ICE-lite）                               │
│    每个本地套接字 × 每个远端候选：按优先级并行发探测（带 token 校验） │
│    命中即形成可用路径；先命中者升级为数据面                     │
│                                    │                    │
│                                    ▼                    │
│ ⑤ 保活 / 重试 / 网络变化重启     ← 路径变更 → 会话内无缝迁移      │
│                                                         │
│ 任何时刻：中继路径始终可用；直连成功则升级；直连失败不阻塞首帧      │
└─────────────────────────────────────────────────────────┘
```

### 3.2 五条原则

1. **分类只排序，不做否决**：`Symmetric` 只降低优先级、缩短预算，不再"零尝试"。
2. **中继先行、P2P 后台竞速**：用户首帧不等打洞；直连通了通过现有 v12 迁移切换（界面徽标 `中继 → P2P`）。
3. **多候选、多套接字、多协议并行**：不把成功率押在单一路径上。
4. **向后兼容**：旧字段保持填充，新能力走新字段 + 版本协商；新旧混跑降级到今天的行为。
5. **可观测**：每次建立输出结构化摘要（候选、策略、耗时、结果、原因），用于灰度与持续调参。

---

## 4. 详细设计

### 4.1 候选模型与多套接字池

**候选类型**（每条含 id / 协议 UDP|TCP / 地址 / 优先级 / 所属本地套接字 / 代际 generation）：

| 类型 | 来源 | 用途 |
|---|---|---|
| `Host` | 本机全部网卡 IPv4/IPv6（排除回环、链路本地） | 同局域网最快；多网卡（有线 + 无线）覆盖 |
| `ServerReflexive` | 会合服务/STUN 观测到的公网映射 | 跨 NAT 打洞主候选 |
| `Mapped` | UPnP IGD / NAT-PMP / PCP 申请的公网端口 | 单层 NAT 直接入站，不受过滤类型限制 |
| `PeerReflexive` | 检查过程中从对端数据报观测到的地址 | 发现"我打出去用的真实映射"（对称 NAT 下尤为重要） |
| `Predicted` | 根据多套接字映射规律推算的邻近端口 | 对称 NAT 端口预测（见 4.5） |
| `Relay` | 服务端中继 | 永远可用的兜底 |

**多套接字池**（关键改动）：

- 主套接字 1 条 + 辅助套接字 N 条（建议 N=3，可配，上限 8；移动端 2）。每条绑定独立本地端口，分别登记到会合服务以获取各自的公网映射。
- 所有套接字由 `SocketPool` 持有；每条都有独立的 `recv_from` 分发任务，路由结果带 `(socket_id, from)`。
- `DatagramSender` 需要支持"按本地套接字发送"：收到 SYN/探测的套接字必须用**同一条**回包，否则 NAT 映射对不上（现有 `DualStackLink` 只按目标地址族选套接字，不够）。
- `PunchRegistry::route` 携带 `socket_id`；`reliable::connect/accept` 记录选中路径的本地套接字，`Conn` 回包固定走它。
- 辅助套接字的映射同时是端口预测的样本（见 4.5）。

**改动价值**：多套接字既提供多组独立公网映射（多一次命中机会），也是生日/端口预测与 TCP 打洞的基础。

### 4.2 信令协议扩展（向后兼容）

现有 `PunchHoleRequest / PunchHole / PunchHoleSent / PunchHoleResponse` 的旧字段继续按原语义填充（`socket_addr`、`udp_port`、`requester_udp_addr`、`socket_addr_v6`），保证旧客户端/旧服务端互操作。新增：

```proto
message Candidate {
  uint32 id = 1;
  uint32 kind = 2;      // host / srflx / mapped / predicted / relay
  uint32 proto = 3;     // 0 = UDP, 1 = TCP
  bytes  addr = 4;      // 复用 addr::encode
  uint32 priority = 5;  // 数值越小越优先
  uint32 generation = 6;
  uint32 socket_id = 7; // 仅本端候选有意义，对端忽略
}
// PunchHoleRequest 追加 repeated Candidate candidates、uint32 caps 位图
// PunchHole     追加 repeated Candidate requester_candidates
// PunchHoleSent 追加 repeated Candidate candidates
// PunchHoleResponse 追加 repeated Candidate peer_candidates
```

- **能力协商**：用 `caps` 位图或 `version` 判别；对端不支持时只用旧字段（退化路径）。
- **服务端职责**：保存每条在线客户端最近一次候选列表（按 generation 覆盖，设 TTL 与条数上限，例如 ≤16 条）；`PunchHole` 下发请求方候选，`PunchHoleSent` 把被控端候选回填给 `PunchHoleResponse`。服务端只做转发/存根，不信任客户端自报的反射地址——必要时用数据报源地址为每条 `RegisterPeer`（带 `socket_id`）盖章。
- **无需 Trickle**：候选收集（本地枚举 + 4 条套接字探测 + UPnP）可在 ~500–1000ms 内完成，v1 一次交换即可；若探测超时则先发现有的候选，后续在重试轮次补充（相当于两轮 trickle）。
- **同内网兼容**：保留 `FetchLocalAddr / LocalAddr`；同时服务端在 `same_intranet` 时也继续下发打洞候选（或由客户端 `allow_punch` 重试），解决"同公网 IP 不同内网"只能走局域网直连的缺陷。

### 4.3 ICE-lite 连通性检查

**角色与目标**：控制器为 controlling 方（发起提名），被控端为 controlled 方；双向都发探测（开窗必须双方都出包）。

**检查流程**：
1. 双方拿到对端候选列表后，按优先级建立"候选对"：本地族匹配的每个 `(本地套接字, 远端候选)`，排序规则：IPv6 全局 > 同局域网 host > 映射端口(Mapped) > srflx（按 RTT/历史成功加权）> predicted。
2. 用现有可靠层探测帧（或新增 `CHECK/CHECK-OK` 帧类型）并行发探测：前 1s 每 100ms 一轮，之后 250ms/500ms 退避；单个候选对预算 3–5s，整体打洞窗口 6–10s（在后台跑，不阻塞中继首帧）。**探测消息要能被对端鉴权**：`conn_id` 由 token 派生；可再带一次 attempt nonce 的 HMAC，防伪造/放大（响应包不大于请求包）。
3. **收到即学 prflx**：任一端从某个源地址收到合法探测，就把该地址作为对端 `PeerReflexive` 候选加入，并立即用**收到该包的本端套接字**回包。这能纠正"对端登记地址过期/多出口"问题（当前 `reliable::connect/accept` 已有雏形，但只支持一条套接字）。
4. **双向确认**：填选"收到对端回包"的候选对（控制器提名）；被控端在一轮窗口内对所有到达的 SYN/CHECK 都应答（不能像现在 `accept` 收到第一条 SYN 就退出），直到确认某一对完成双向握手或窗口结束。
5. **胜者建流**：先完成握手的候选对建立 `ReliableStream`（沿用现有 SYN/SYN-ACK 与 `conn_id`）；同一会话其他候选立即停发。若打洞窗口结束时中继已在跑，由迁移任务接管升级。

**与现有可靠层的关系**：优先复用 `SegmentHeader`（RTP1）与 `connect/accept`，把"发往单一目标"改成"向一组 `(socket_id, addr)` 发"。若现有 `accept` 的"首 SYN 即返回"语义影响多候选并发，则扩展为"check 阶段可多次应答，提名后固定一对"。

### 4.4 NAT 行为画像（只做提示）

在启动期和每 5 分钟（或网络变化时）采集一次，异步刷新，不阻塞会话：

- **映射行为**：
  - 同一套接字向会合服务两个端口（现状）→ 识别 APDM。
  - 若能提供**第二个公网 IP**（服务端多 IP、或可配置公共 STUN 列表，如小米/腾讯/Google/Cloudflare STUN），再向第二个 IP 发一次 → 区分 EIM / ADM / APDM。
  - 多个套接字分别观测映射 → 判断端口分配是"连续/可预测"还是"随机"。
- **过滤行为（可选）**：服务端配合做"回包源端口/源 IP 变化"测试（RFC 5780 思路）：客户端从某套接字发探测后，服务端换一个端口（以及若有多 IP 则换 IP）回包，观察客户端是否收到。需要新增会合服务侧的小测试消息，仅用于排序。
- **存储**：`NatProfile { mapping, filtering, predictable, sampled_at, network_fingerprint }`，仅进程内；缓存键改为 `(peer_name, local_network_fingerprint)`，TTL 缩短为 1–2 分钟（或成功即清、失败冷却）。

**用途**：
- 排序与预算：EIM + 端口受限 → 标准双向打洞（最优先，短预算 3s）；APDM 可预测 → 先多端口预测；APDM 随机 → UDP 低预算 + TCP P2P 并行；UDP 被封 → 直接 TCP P2P。
- 绝不再用分类直接拒绝尝试。

### 4.5 对称 NAT 与端口预测（有界版）

目标：在 APDM / 对称 NAT 下争取一部分本可成功的场景，而不是硬碰硬全扫。

- **多映射样本**：K 条本地套接字（如 4 条）分别换取服务端观测端口 `p1..pK`，连同对端候选一起交换。
- **小规模交叉探测**：双方从每条本地套接字向对端每条候选/predicted 端口发包（K×K，建议 ≤32 对），按 ICE 节奏打 2–3 轮。
- **邻近窗口**：若检测到映射端口呈连续分配（如 `p, p+1, p+2...`），对端在 `p` 附近的窗口（例如 ±8）内额外探测少量端口。
- **限制**：总探测包数 ≤64、速率 ≤50 包/秒；不做大范围端口扫描（不学 Natter 的全端口策略）。不可预测的随机对称 NAT 仍会失败，由 TCP P2P / 中继兜底。
- **成功判定**：照常以收到合法 SYN-ACK/CHECK-OK 且带正确 `conn_id` 为准；探测包无法伪造会话。

### 4.6 IPv6：并行优先，不做 v4 串行前置

- 收集**所有**全局 IPv6（当前只取排序第一的一条；多前缀/多网卡/临时地址都可作为候选；仍排除 link-local、6to4、Teredo）。
- IPv6 检查与 IPv4 **同时开始**，不再"v6 等满 3s 再 v4"（这是短板 3 的直接修复）。
- IPv6 不受 IPv4 NAT 分类门禁；双方都有全局 v6 时优先提名 v6。
- 移动热点 / 移动网络通常有 IPv6 而 IPv4 是严格 CGNAT，这条能直接救平板热点场景（前提是对端也有 v6；公司没有 v6 时仍需 4.5 / 4.7）。

### 4.7 TCP P2P（同时打开）—— 对标 ToDesk 的 P2P TCP

适用：UDP 被企业网络封禁、双方 APDM 且端口不可预测、或 UDP 打洞连续失败后的备用路径。

**设计草案**：
1. **端点登记**：客户端启动时保留一个 TCP 探测端点（本地固定端口 `L`，向会合服务 TCP 端口发起连接以让服务端观测公网 TCP 映射 `ip:port`），服务端通过候选交换把这个 TCP 候选给对端（新增 `proto = TCP` 候选）。需要保持映射时周期性续连。
2. **同时打开**：双方在约定时间窗内，用 `SO_REUSEADDR` 绑定本地端口 `L`，一方（或双方）同时 `bind + connect(对端 TCP 候选)` 并保留监听能力（平台差异见下）；收到对端 SYN 后按 TCP 同时打开流程进入 ESTABLISHED。
3. **鉴权**：建连后先交换一次性 token 派生的前导 MAC（复用 `migration_hello_key` 思路，新增 TCP punch 域分隔标签），校验失败直接关闭；校验通过后把这条裸 TCP 流交给会话层（与 `Direct/Relay` 同级的流式路径；UI 标注 `P2P TCP`）。
4. **回退与竞速**：与 UDP 检查并行启动，有独立短预算（如 3–5s）；任一胜出即用；都失败则留在中继。TCP 尝试不阻塞 UDP 与中继。
5. **平台差异化**：
   - Windows：`SO_REUSEADDR` 语义宽松，需实测"已绑定端口上的同时 connect/listen"；
   - Linux/Android：`SO_REUSEPORT`/`SO_REUSEADDR` 行为不同；可能需要 `bind` 后 `listen` + 另起 socket 同端口 `connect`；
   - macOS：与 BSD 一致。
   - **先做 2–3 天平台可行性 spike**（三端最小 PoC）再排期。
6. **备选端口**：企业网络也常只放行 443；会合/中继/TCP 打洞端点可考虑增加 443 监听（服务端已有 Web 管理端口时可复用或独立），作为配置项。

### 4.8 路由器端口映射（UPnP IGD / NAT-PMP / PCP）

- 客户端启动与网络变化时，向本地网关申请把 UDP 主套接字（及可选 TCP 探测端口）映射到一个外部端口，租约续期，退出时清理。
- 拿到映射后：通过会合服务/STUN 确认外部 IP；若外部 IP 是私网（双层 NAT / CGNAT），把 `Mapped` 候选标为低优先级（可能仍对同 CGNAT 内有效），不浪费时间。
- 隐私与安全：默认仅在远程功能开启时映射；只映射 P2P 专用端口；提供开关；随客户端退出删除映射。
- 依赖选择：优先评估成熟 crate（如 `igd-next`、`portmapper` 类），否则手写精简 SSDP+SOAP 与 NAT-PMP/PCP（UDP 单包协议，工作量不大）。
- 平台：Windows/macOS/Linux 桌面端全量；Android 因 Wi-Fi 组播/省电限制可只做探测降级，不影响 UDP 打洞。

### 4.9 中继先行 + 无缝升级（首帧体验 + 打洞时间窗双赢）

- **控制器**：`establish` 一开始就并行启动 `RequestRelay + connect_relay` 和直接路径探测；谁先可用谁先承载会话。若中继先成，会话立即开始（首帧不等 3+3+3s），后台继续打洞；成功则走现有 v12 会话迁移（承载无感切换，UI 路径更新为 `P2P`）。
- **被控端**：保持三路竞争；可给中继结果一个短"直连宽限"（如 500ms–1s，可配）再提交，以便低延迟直连直接赢；否则先中继、后台迁移。
- **迁移节奏**：中继建立后首次直连尝试由 30s 提前到 1–3s，后续 5/10/20/40s… 并允许更多次（如 10 次）；每次尝试复用 4.3 的完整候选检查而不是单点 UDP；迁移的预算与重试不写回 `NatCache`。
- **失败不惩罚**：会话内一次直连失败不清空中继；不中断当前数据流。

### 4.10 保活、重试与网络变化

- **心跳/映射保鲜**：`RegisterPeer` 从 15s 缩短到 5–10s（含多套接字）；打洞前先刷新一次公网端口；直接路径每 15–25s 发保活探测，避免 NAT 绑定过期导致"用着用着退化"。
- **网络指纹**：按本机默认路由/网卡 IP 生成指纹；指纹变化时重启候选收集、清空该网络下的失败缓存、重新登记、触发迁移重试。
- **失败缓存**：TTL 从 10 分钟降为 1–2 分钟上限，且只用于降低优先级/缩短预算，不再完全禁止新会话尝试；迁移路径不查缓存。
- **重连**：断线重连复用同一套候选与并行检查（复用 `Session` 的 token 派生新 conn_id/attempt）。

### 4.11 可观测性与诊断

- **结构化摘要**：每次会话建立输出一行 info 日志（两端各自记录）：
  `punch outcome=p2p|relay|tcp strategy=udp4_srflx local_nat=EIM/APDF peer_nat=... candidates=N attempts=M elapsed=xxxms reason=...`
- **会话统计字段**：`nat profile`、候选数量、每策略尝试次数/结果、首帧路径与最终路径、升级耗时。管理端/客户端"连接诊断"面板可展示。
- **计数器与验收指标**：按网络对（家庭/公司/热点）统计 P2P 率、中继率、首帧耗时、升级耗时；这些数据用于后续调参（Ta、预算、候选上限）。
- **原因码**：给"走中继"一个明确原因（如 `symmetric_unpredictable`、`udp_blocked`、`only_relay_allowed`），方便用户和排障。

---

## 5. 场景 × 策略矩阵

| 本地 \ 对端 | 公网/全锥 | 端口受限 cone（同映射） | 对称 NAT 可预测 | 对称 NAT 随机 | UDP 被封 | 仅 IPv6 |
|---|---|---|---|---|---|---|
| 公网/全锥 | 直接双向 | 双向打洞 | 预测/多套接字 | 靠对端 TCP P2P / 中继 | TCP P2P | IPv6 |
| 端口受限 cone | 双向打洞 | 双向打洞（当前方案，修时序后已能通） | 预测；对端 APDM 时本端单映射受限，成功率低 | 低（TCP P2P/中继） | TCP P2P | IPv6 |
| 对称 NAT 可预测 | 预测 | 预测（弱） | 低（双 APDM 需靠预测+TCP） | 极低（中继） | TCP P2P | IPv6 |
| 对称 NAT 随机 | 预测/低 | 极低 | 极低 | 中继 | 中继 | IPv6 |
| 同一公网 IP 不同内网 | 局域网直连失败后走 UDP hairpin 打洞（修复同内网误判） | 同左 | 预测 | 中继 | TCP P2P | IPv6 |
| 单层家庭 NAT + UPnP | 直接入站（Mapped 候选），无需打洞 | 同左 | 同左 | 同左 | TCP P2P | — |

> 说明：表中"成功率低/极低"的场景，靠中继保证功能可用；优化目标是让原本只能中继的人群里尽可能多的人升到 P2P，而不是承诺 100% 穿透所有 NAT。

---

## 6. 代码落点

| 文件/模块 | 改动 |
|---|---|
| `crates/remote-access/src/proto.rs` | 新增 `Candidate` 消息与 `PunchHoleRequest/PunchHole/PunchHoleSent/PunchHoleResponse` 候选列表字段、`caps`；可能新增 TCP 候选/检查所需字段；保持旧字段语义不变 |
| `crates/remote-access/src/rendezvous.rs` | 候选列表存根与转发；`same_intranet` 时同时保留打洞路径（或新增 allow_punch 行为）；扩展 TestNat 支持多套接字/过滤测试（可选） |
| `crates/remote-access/src/peer.rs` | 每条 peer 存候选列表/代际/TTL/上限；按 `RegisterPeer` 扩展字段更新反射地址 |
| `crates/remote/src/nat.rs` | `NatProfile`（映射/过滤/可预测/网络指纹）；缓存键与 TTL 调整；去掉硬否决语义 |
| `crates/remote/src/punch.rs` | SocketPool 与按套接字发送/接收；检查帧节奏（初始 burst + 退避）；多候选探测；保活 |
| `crates/remote/src/signaling.rs` | 候选收集（host/v6/srflx/multi-socket）、候选交换、并行检查与提名、中继先行、同内网兜底、迁移改造 |
| `crates/remote/src/reliable.rs` | `connect/accept` 支持多候选与多套接字；accept 可在检查窗口多次应答；prflx 地址锁存与按套接字回包 |
| `crates/remote/src/migrate.rs` / `manager.rs` | 中继后快速启动迁移、增加重试次数、结构化诊断/统计、路径类型（TCP P2P）展示 |
| 新模块 `remote/src/mapped.rs` / `tcp_punch.rs` | UPnP IGD / NAT-PMP / PCP；TCP 同时打开与鉴权前导 |
| `crates/server/src/remote_access_runtime.rs` / config | 可选第二探测 IP/端口配置、TCP 候选支持、服务端候选存根上限；无需改数据面转发 |
| `crates/client-gui` / `controller-core` / Android | 诊断面板展示、开关（如 `p2p_transports`、`tcp_p2p`、`upnp`）；Android 侧平台能力验证 |
| `tests/` | 候选交换/多套接字/预测/NAT 矩阵集成测试；`remote_access_server.rs` 扩展 |

---

## 7. 分阶段实施计划

> 估算为粗略人日（含单测，不含跨部门联调等待）。建议按阶段交付，每阶段都可独立上线、可回滚。

### Phase 0：可观测性与低风险修复（约 4–6 人日）— 先做，立刻见效
- 增加结构化打洞诊断日志/统计字段（4.11）。
- 修复时序错位：被控端反打窗口覆盖整个打洞尝试期（不再固定 3s）；控制器 IPv6 与 IPv4 并行（或重叠），不再串行各等 3s。
- 移除"对称 NAT 零尝试"：改为短预算试一轮（如 1.5s）后再回退；`NatCache` 缩短 TTL、键加网络指纹。
- 迁移首次尝试从 30s 提前到 3s。
- **验收**：现有场景不退化；日志能区分"没打/打失败/被 NAT 丢"；同网络下中继首帧等待明显缩短（目标 ≤2s 进入会话）。

### Phase 1：中继先行 + 后台升级（约 4–6 人日）
- 控制器建立改为中继与直连并行竞速；中继先成则先承载，直连成功走 v12 迁移升级；被控端加短宽限（可配）。
- 迁移/重试节奏与预算重排（见 4.9/4.10）。
- **验收**：任何网络组合首帧不再被 3+3+3s 阻塞；直连可用时 5–10s 内徽标切到 P2P；迁移切换不影响画面/输入。

### Phase 2：ICE-lite 核心（约 12–18 人日）— 主菜
- 候选模型 + 多套接字池 + 每套接字收发路由（4.1）。
- 协议候选交换（4.2）+ 服务端存根/转发（向后兼容、老客户端降级）。
- 并行连通性检查、prflx、提名、检查节奏（4.3）。
- IPv6 全部地址与并行优先；同公网 IP 不同内网的 UDP 兜底。
- 失败缓存与保活、网络指纹（4.10）。
- **验收**：单测覆盖候选排序/套接字路由/协议兼容；实验室 NAT 矩阵下 EIM、端口受限、v6 场景 P2P 成功率不降反升；旧客户端连新服务端、新客户端连旧服务端都正常。

### Phase 3：NAT 画像 + 端口预测（约 5–8 人日）
- RFC 5780 风格映射/过滤画像（可选第二探测 IP / STUN 列表）；多套接字映射样本与可预测性检测。
- 有界交叉探测与邻近端口窗口（4.5）。
- **验收**：分类准确度用矩阵测试；对对称 NAT 可预测样本有可量化提升；不可预测样本快速失败不拖慢中继/迁移；探测包数与速率在限额内。

### Phase 4：TCP P2P（同时打开）（约 8–12 人日 + 2–3 人日平台 spike）
- 先做 Windows/Linux/macOS 三端同时打开最小 PoC（验证 `SO_REUSEADDR` 可行性）。
- TCP 端点登记与候选交换；同时打开；token 鉴权前导；接入会话层与 UI 标注 `P2P TCP`。
- 可选 TCP 443 备选端口。
- **验收**：UDP 被封或 APDM 随机的模拟矩阵下，具备条件的 NAT 组合能建立 TCP P2P；不成功时不影响中继与 UDP 路径；无端口冲突/连接泄漏。

### Phase 5：路由器端口映射（约 5–8 人日）
- UPnP IGD / NAT-PMP / PCP 映射、租约续期、清理、双层 NAT 判定、开关。
- **验收**：单层 NAT 路由器下可直接以 Mapped 候选入站，成功率应接近 100%；退出后映射清理；无路由器/禁用时静默跳过。

### Phase 6：测试矩阵、灰度与调参（持续，约 5–8 人日）
- 实验室 NAT 矩阵（Linux netns/iptables 或专用 NAT 模拟器）自动化；真实现场（家/公司/手机热点）验证；灰度开关与回滚预案；基于观测数据调 Ta/预算/候选上限。
- **总估算**：约 35–55 人日（不含跨团队硬件/网络环境准备）。

**建议节奏**：先做 Phase 0 + Phase 1（1–2 周内可上线，立刻改善体验并拿到数据），再投入 Phase 2 核心；Phase 3/4/5 按现场缺口取舍（当前案例最痛的是对称 NAT/热点与公司 UDP 受限，Phase 4 优先级应高于 Phase 5）。

---

## 8. 测试与验证计划

### 8.1 自动化
- 单测：候选优先级排序；多套接字路由（收到哪个套接字就从哪个回）；NAT 画像分类表驱动；缓存键/TTL；协议字段编解码与旧版兼容。
- 集成（`tests/`）：
  - 服务端候选存根/转发、旧客户端缺字段回落；
  - 双端候选交换后并行检查、提名、建流；检查窗口内 accept 多应答；
  - 迁移：中继先行 → 直连成功后切换（复用现有迁移单测扩展）。
- 服务端 `tests/remote_access_server.rs`：旧字段与新字段混用的兼容回归。

### 8.2 NAT 矩阵实验室（建议 Docker/netns + iptables 模拟）
按映射（EIM / ADM / APDM）× 过滤（全锥 / 地址受限 / 端口受限）× 传输（UDP 放行 / UDP 封禁 / 仅 IPv6）× 拓扑（单层 / 双层 CGNAT / 同公网 IP 不同内网）跑两端建立，统计成功率与耗时。CI 里至少跑核心组合的冒烟，完整矩阵本地/夜间跑。

### 8.3 现场真机验证
- 家庭（CGNAT + 端口受限 cone + 公网 v6）↔ 公司（无 v6，分别测 UDP 正常 / UDP 受限 / 对称出口）；
- 平板走手机热点 ↔ 家 / 公司；
- 单层 NAT + 开/关 UPnP 路由器；
- 目标：现场用例从"全中继"变为"至少一条直连路径"，且首帧不慢于现状。

### 8.4 验收指标
- 各矩阵组合的 P2P（UDP/TCP）成功率；中继不可用场景的直连可达性；
- 首帧进入会话耗时；直连升级耗时；路径切换失败率/会话中断率；
- 老版本客户端兼容回归 100% 通过；`cargo test` / `cargo clippy --tests -- -D warnings` 清洁。

---

## 9. 风险、兼容性与安全

| 风险 | 说明/缓解 |
|---|---|
| 协议/版本兼容 | 新字段只追加，旧字段始终填充；能力位图协商；服务端先上、客户端后上；旧客户端走原逻辑 |
| 服务端放大攻击/存储膨胀 | 候选列表条数/TTL 上限；UDP 检查应答不大于请求；候选只是提示，真正建流必须通过 token 派生的 `conn_id` 校验；限速与丢包静默 |
| 端口预测滥用 | 严格包数/速率上限，不做全端口扫描，不做反射放大 |
| Windows/Android TCP 同时打开差异 | 先做平台 spike；失败时静默降级；保留 443 备选；不影响 UDP/中继 |
| UPnP 安全与兼容 | 仅映射专用端口、可关闭、退出清理；不信任网关返回的外部 IP，用 STUN/服务端二次确认 |
| 多套接字耗电/资源 | 桌面 4 条、移动 2 条；空闲时只保留主套接字；会话结束回收辅助套接字 |
| 迁移切换丢失/卡顿 | 复用已有 v12 冻结/提交协议与单测；迁移保持"失败无害"；增加切换指标 |
| 工程复杂度 | 分阶段、开关控制、每阶段可独立回滚；先保中继功能与首帧体验，再逐项提升 P2P 率 |

---

## 10. 明确不做（本方案范围外）

- 完整 WebRTC/ICE Full + SDP/DTLS（与现有自定义可靠层/加密重复且复杂度过高）；
- 类似 Natter 的全端口扫描式 NAT 穿透（噪音大、易被 ISP 封禁）；
- 通用 HTTP/SOCKS 代理隧道穿越（如需，另做独立议题）；
- 改变现有安全模型（一次性 token + `conn_id` + 会话 AEAD 不变；新路径复用同一鉴权思路）。

---

## 附录：参考

- RFC 8445（ICE）、RFC 8838（Trickle ICE）、RFC 8489（STUN）、RFC 5780（NAT 行为发现）
- RFC 4787（NAT UDP 要求）、RFC 6888（CGNAT 要求）
- RFC 6886（NAT-PMP）、RFC 6887（PCP）、UPnP IGD v2
- RFC 793（TCP，同时打开）；Ford, Srisuresh, Kegel, *Peer-to-Peer Communication Across Network Address Translators* (2005)
- 项目内：`REMOTE-ACCESS.md`、`crates/remote/src/{nat,punch,signaling,reliable,migrate}.rs`、`crates/remote-access/src/{proto,rendezvous,peer}.rs`

---

## 11. 实施状态（2026-12-19，分支 `feat/punch-strategy`）

P0–P6 的首版实现已完成，代码已通过远程模块单测与相关依赖 crate 编译检查。

### 已完成清单

| 阶段 | 落地内容 | 主要文件 |
|---|---|---|
| P0 | 结构化 `info!` 打洞诊断日志；反向打洞窗口扩到 8s（`PUNCH_BACK_WINDOW`）；取消对称 NAT 硬否决（仅 120s 冷却）；失败缓存键加网络指纹；迁移首试 3s | `signaling.rs`、`nat.rs`、`migrate.rs` |
| P1 | 控制器中继先行（直连先跑 400ms 后中继起跑，中继接管首帧、直连后台迁移升级）；被控端中继到达后给直连 600ms 宽限；迁移退避 5/10/20/40/60s、最多 8 次 | `signaling.rs`、`migrate.rs`、`prefs.rs` |
| P2 | 多 IPv4 UDP 套接字池（生产 3 条，各自独立路由表 + demux）；候选协议扩展（`Candidate`、候选列表、`TestNatResponse.addr`、`force_punch`）；服务端候选转发与截断；多候选并行检查（`connect_multi`/`accept_any`）；IPv6 并行优先；同公网 IP `force_punch` UDP 兜底 | `candidate.rs`、`signaling.rs`、`reliable.rs`、`proto.rs`、`rendezvous.rs`、`peer.rs` |
| P3 | `NatProfile`（映射行为 + 可预测性 + 观测端口）；有界端口预测（仅对端多条 srflx 或本端 APDM/可预测时，±2 邻域、上限 8）；`NatCache` 短 TTL + 网络指纹 | `nat.rs`、`candidate.rs`、`signaling.rs` |
| P4 | TCP P2P 同时打开模块（`TcpPuncher`，`SO_REUSEADDR` + listener/connect 竞速）；会合服务 `RegisterTcpEndpoint`（观测并下发 TCP 公网端点候选）；客户端后台登记保活 + 候选内 TCP 目标尝试（路径记为 `Direct`）；默认开启，`RUST_TUNNEL_TCP_P2P=0` 可关 | `tcp_punch.rs`、`proto.rs`、`peer.rs`、`rendezvous.rs`、`signaling.rs` |
| P5 | UPnP IGD（SSDP + SOAP）/ NAT-PMP / PCP 精简实现，按总预算 1.5s 申请 UDP 端口映射并加入 `Mapped` 候选；**按需生命周期**（`session_net`）：仅在远程会话尝试接入（`PunchHole`）/ 本端 `establish`·`migrate` 期间申请并登记 TCP 打洞端点，最后一个会话流断开即撤销映射并停止 TCP 端点登记（失败后 5 分钟冷却，避免无 UPnP 网关反复等满预算） | `mapped.rs`、`session_net.rs`、`signaling.rs` |
| P6 | 新增单测：多候选/多套接字/中继先行/候选编解码/协议转发/截断/TCP 端点/NAT 画像/端口预测/UPnP-PCP 解析/TCP 同时打开；`remote` 477 passed，`remote-access` 21 passed；改动文件 clippy 干净 | `signaling.rs` 测试、`reliable.rs`、`nat.rs`、`candidate.rs`、`mapped.rs`、`tcp_punch.rs`、`rendezvous.rs`、`peer.rs` |

### 已知边界与后续验证

- **真实网络验证**：TCP P2P 同时打开、UPnP/PCP 映射依赖具体网络设备，已做模块单测/回环测试但需在家宽、公司网、手机热点实机复测；如遇 NAT 不支持 TCP 同时打开，会静默回退 UDP/中继。
- **UPnP/PCP**：不解析系统路由表（网关 IP 来自 SSDP 来源）；不做映射续期（租约 3600s 兜底），**退出/传输销毁时主动清理**（UPnP `DeletePortMapping`、NAT-PMP/PCP lifetime=0；传输销毁走异步撤销，进程退出由 `atexit` 钩子同步撤销）；PCP 仅最小 MAP 子集；双层 NAT 下映射外部地址可能仍不可达，暂未做公网性二次校验。
- **端口预测**：仅在看到对端多条 IPv4 UDP srflx 或本端 APDM/可预测时启用，严格有界（±2、最多 8 个预测目标）；不可预测的随机对称 NAT 仍走 TCP P2P/中继。
- **网络指纹**：当前在构造传输时计算本机 host IPv4 哈希，作为失败缓存键的一部分；尚未做到运行中网卡切换自动重建传输。
- **服务端**：需同步升级服务端（新字段/新消息向后兼容，旧客户端不受影响）才能让候选交换与 TCP 端点候选生效。

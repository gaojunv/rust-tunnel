use super::*;

/// 是否启用脏矩形补丁模式。**当前关闭**：远程桌面始终走整帧视频，不再进入补丁模式。
///
/// 保留状态机与相关代码只为可回退/单测；生产路径在能力判定处直接短路。
pub(super) const PATCH_MODE_ENABLED: bool = false;

/// 进入补丁模式的**变化面积**门槛（千分比，3%）：低于它才算「安静」。
///
/// 与 [`PATCH_EXIT_PERMILLE`] 分开是**迟滞**：进入要求连续多次低活跃，退出只要一次高活跃。
/// 共用同一个值会在门槛附近来回抖，每次抖动都要多一次全帧基准帧往返，正好抵消补丁的收益。
pub(super) const PATCH_ENTER_PERMILLE: u16 = 30;

/// 退出补丁模式的**变化面积**门槛（千分比，8%）：超过它立刻回到全帧。
pub(super) const PATCH_EXIT_PERMILLE: u16 = 80;

/// 连续多少个**低活跃**采集才请求进入补丁模式（迟滞）。
///
/// **8 拍**。进入判据只吃**视频采集**的结果，而静止桌面上的视频帧几乎全是
/// [`UNCHANGED_RESEND_INTERVAL`]（现为 66 ms ≈ 15 fps）的保活补编，所以一拍 ≈ 66 ms：
/// 8 拍 ≈ **0.53 s** 的连续安静。
///
/// 历史取值必须连着当时的保活节奏看，否则会误读：
/// - 3 拍（更早）在 30 fps 下只有 ≈100 ms，任何一次短暂停顿都被当成静止桌面——真机 64 秒
///   进入 **21 次**、31 张 IDR 占 **43%** 字节，正是「退出 → 整帧 → 再进入 → 再整帧」的
///   正反馈；
/// - 15 拍（上一次改动）在**旧的 250 ms 保活**下，被控端每秒遥测只有 **3–14 fps**（`fps=4`
///   占多数），于是要 **2–4 秒**连续安静才进得去；而补丁模式 e2e 是 5 ms、整帧是 166 ms，
///   这段等待完全是白付的——真机补丁占比因此从 28% 掉到 2%。
/// - 现在保活是 66 ms、静止桌面 ≈15 fps，8 拍 ≈0.53 s：既不会把一次 100 ms 级的停顿当静止，
///   也不会让静止桌面白等几秒。
///
/// **为什么现在敢把门槛从 15 降回 8**：旧值是对「打断 = 退出 + 冷却」的补偿——关键帧请求
/// 一来就退出补丁模式并进入 10–20 s 冷却（真机 5 次进入里有 3 次是 `keyframe_request`，
/// 存活 38/203/292 ms，补丁占比因此从 28% 崩到 2%）。现在打断只重设基准、留在补丁模式
/// （见 [`PatchMode::base_pending`]），误进一次的代价从「一张 IDR + 最长 20 s 冷却」降到
/// 「一张 IDR，然后继续用补丁」，门槛就不必再靠「多等几秒」兜底了。
///
/// **不要用「把基准 IDR 改小」来解决误进**：基准帧必须是整幅重编的 IDR（补丁只覆盖
/// 变化矩形，静态区域长期沿用这一帧，糊了就永不自我修复）。
pub(super) const PATCH_ENTER_TICKS: u32 = 8;

/// 补丁模式下空补丁（保活）的最大间隔。
///
/// 控制器侧有「长时间无帧」看门狗；补丁模式下没有视频帧，空 `RegionUpdate` 就是它的心跳。
pub(super) const PATCH_KEEPALIVE: Duration = Duration::from_millis(250);

/// 补丁模式的**固定**采集间隔（30 fps）。
///
/// 补丁本身很小（几 KB），带宽由 [`PatchMode::admit_patch_bytes`] 的窗口兜底，所以帧率不必
/// 跟着视频档位走。反过来，**不能**取 `max(生效帧率间隔, 33ms)`：进入补丁模式时内容上限通常
/// 已经收紧到 UI 档（15 fps → 66 ms），取 max 仍是 66 ms，补丁节拍与「用户操作 → 检测到大
/// 变化 → 退出补丁模式」的延迟都会被拖慢一倍，而这正是本模式要消除的顿挫。
pub(super) const PATCH_MAX_INTERVAL: Duration = Duration::from_millis(33);

/// 脏矩形 NV12 的 zstd 压缩级别。
///
/// level 1 的编码速度远快于采集节拍，单块几 KB，收益却很明显（桌面文本/色块高度可压）。
pub(super) const PATCH_ZSTD_LEVEL: i32 = 1;

/// 单条 `RegionUpdate` 的压缩后**总字节**上限（32 KiB）。
///
/// 单条越大，控制端的解压/合成尖峰越明显；取 32 KiB 之后，一个「面积不大但内容复杂」的
/// 脏矩形可以被**拆成若干横条**分多条消息发出，而不是像以前那样一旦超过整批上限就退回全帧。
/// 拆批的理由见 [`PATCH_MAX_TICK_BYTES`]。
pub(super) const PATCH_MESSAGE_MAX_BYTES: usize = 32 * 1024;

/// 单拍（一次采集）最多发多少条 `RegionUpdate`。
///
/// 超过它说明这一拍的变化量已经大到补丁不比整帧划算，直接回全帧。
pub(super) const PATCH_MAX_MESSAGES_PER_TICK: usize = 8;

/// 单拍（一次采集）补丁的压缩后**总字节**上限（256 KiB = 8 × 32 KiB）。
///
/// 它同时是「窗口预算」的天花板：补丁窗口兜底最多允许 `PATCH_MAX_BUDGET_KBPS`（2000 kbps）
/// × 1s ≈ 250 KB，更大的单拍批本来就会被 `PatchMode::admit_patch_bytes` 拒绝。
///
/// **为什么从旧的单批 64 KiB 抬到这里**：真机日志里「一个面积不大但内容复杂的脏矩形压缩后
/// 超过 64 KiB」会让补丁模式退出 → 发一整帧 → 0.2 s 后又进入（进入前还要再发一整帧基准帧）
/// → 再次超预算，形成 200–700 ms 的整帧循环，正是角标抖动与卡顿的来源。现在单条消息仍有
/// 32 KiB 上限（控制端不吃尖峰），单拍总量只约束「一次 UI 变化」的规模。
///
/// 拆出来的多条消息是同一条画面 FIFO 上的**独立帧**，控制器按到达顺序**逐条**合成，所以
/// 首块在约「32 KiB / 链路速率」后就能显示，不必等整批发完——这正是它能替代「退回全帧」
/// 的原因（整帧要等编码完成且整帧送达才可见）。
pub(super) const PATCH_MAX_TICK_BYTES: usize = PATCH_MESSAGE_MAX_BYTES * PATCH_MAX_MESSAGES_PER_TICK;

/// 补丁暂存区允许滞留的**最长时间**（500 ms）。
///
/// 真机日志（Windows → Windows、QSV 1080p@30、会话码率 10 Mbps、路径 Punch）里，一帧
/// 232–246 KB 的 IDR 从入队到写完要 190+ ms（32 KiB/块、块间 26 ms 的 pacing）。画面队列只有
/// [`crate::outbound::SCREEN_QUEUE`] 两深，所以「刚进补丁模式」的头几百毫秒里排在前面的基准 IDR 必然占满队列
/// ——这是**瞬态**，不是写侧跟不上。旧实现在第一条补丁投不进去时就退出补丁模式并强制 IDR，
/// 于是每次进入补丁模式都立刻产出又一个 ~240 KB 的 IDR（现场：0.8 秒 4 个）。
///
/// 500 ms ≈ 2.6 个这样的 IDR 写出时间，足以吸收「基准 IDR + 退出的 P 帧」这类正常排队；超过
/// 它就说明补丁真的在被持续丢弃，继续攒只会让控制端画面越来越旧，回全帧重来更划算。
pub(super) const PATCH_STAGING_MAX_AGE: Duration = Duration::from_millis(500);

/// 补丁暂存区允许滞留的**最大字节数**（256 KiB = 一个满配补丁拍）。
///
/// 与 [`PATCH_STAGING_MAX_AGE`] 是两道互补的闸门：时间管「陈旧」，字节管「内存与迟到量」。
/// 取单拍上限（[`PATCH_MAX_TICK_BYTES`]）而不是更多拍：攒下两拍以上的补丁再发出去，控制端
/// 看到的就是几百毫秒前的画面，已经不如直接回一帧全帧。单拍本身不会超限，所以「空暂存区
/// 接一拍」永远成功——超限只可能来自「之前几拍一直没投出去」。
pub(super) const PATCH_STAGING_MAX_BYTES: usize = PATCH_MAX_TICK_BYTES;

/// 暂存区里的一条画面消息（补丁或空保活）。
pub(super) struct StagedScreen {
    /// 已装好的线上帧（`RegionUpdate`）。
    pub(super) frame: SessionFrame,
    /// 这条消息的补丁载荷字节数（`rects` 的 `data` 总和；空保活为 0）。
    pub(super) bytes: usize,
    /// 是否是所在补丁批的**首条**。
    ///
    /// 它只服务一件事：区分「整批还没发」与「半批已发出、其余仍滞留」。前者退出补丁模式后
    /// 直接丢弃是安全的（下一帧全帧整体覆盖控制端缓冲）；后者控制端合成缓冲**缺块**，
    /// 退出必须强制一帧完整 IDR 才能修复。
    pub(super) batch_start: bool,
    /// 进入暂存区的时刻（滞留时长按**头部**这条算）。
    pub(super) staged_at: std::time::Instant,
}

/// 补丁出站的有界暂存区（语义与 file 档的 `file_staging` 相同，见 [`OutboundQueues`]）。
///
/// 主循环绝不能在补丁投递上 `.await`（那会把输入注入/心跳/采集节拍一起卡住），而画面队列
/// 又只有 [`crate::outbound::SCREEN_QUEUE`] 深。满队列时把**整拍**补丁先放这里、下一拍再 `try` 补投，
/// 是「不阻塞」与「补丁绝不丢」之间唯一成立的组合：
/// - 补丁丢了，控制端合成缓冲会永久缺一块（直到下一个 IDR），所以不能像视频帧那样在背压出口
///   直接放弃；
/// - 反过来，攒得太久说明写侧真的跟不上，这时退出补丁模式 + 全帧（必要时 IDR）比继续攒好。
///
/// 整批入区是**原子**的（先算总字节再决定），所以暂存区里不会出现「某批只进了一半」的中间态；
/// 半批只可能来自**投递**过程（`drain` 投到一半队满），由 [`PatchStaging::partial`] 识别。
#[derive(Default)]
pub(super) struct PatchStaging {
    pub(super) frames: VecDeque<StagedScreen>,
    pub(super) bytes: usize,
}

impl PatchStaging {
    pub(super) fn new() -> Self {
        Self::default()
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub(super) fn bytes(&self) -> usize {
        self.bytes
    }

    /// 把**一整拍**补丁放进暂存区；返回 `false` 表示装不下（调用方应退出补丁模式）。
    ///
    /// 先按整批总量判定再入区，故不会出现「半批进暂存区」：要么整批都在，要么一条都没进。
    pub(super) fn push_batch(&mut self, messages: Vec<SessionMessage>, now: std::time::Instant) -> bool {
        let batch_bytes = messages.iter().fold(0_usize, |acc, msg| {
            acc.saturating_add(usize::try_from(region_update_bytes(msg)).unwrap_or(usize::MAX))
        });
        if self.bytes.saturating_add(batch_bytes) > PATCH_STAGING_MAX_BYTES {
            return false;
        }
        for (index, msg) in messages.into_iter().enumerate() {
            let bytes = usize::try_from(region_update_bytes(&msg)).unwrap_or(usize::MAX);
            self.frames.push_back(StagedScreen {
                frame: SessionFrame::screen(msg),
                bytes,
                batch_start: index == 0,
                staged_at: now,
            });
        }
        self.bytes = self.bytes.saturating_add(batch_bytes);
        true
    }

    /// **非阻塞**地按 FIFO 补投；队满即停、剩余留到下一拍。返回本轮投出的条数。
    ///
    /// `try_send(frame, bytes)` 返回 `Ok(None)` = 已入队；`Ok(Some(frame))` = 队列已满，
    /// 帧原样还回来（保持 FIFO，绝不重建、绝不丢）。这里保持严格 FIFO：后面的消息绝不会
    /// 越过前面没投出去的，所以控制端收到的补丁顺序永远是采集顺序。
    ///
    /// # Errors
    /// 写任务已结束（链路断开）时返回错误，暂存区一并清空。
    pub(super) fn drain<F>(&mut self, mut try_send: F) -> RemoteResult<usize>
    where
        F: FnMut(SessionFrame, u64) -> RemoteResult<Option<SessionFrame>>,
    {
        let mut sent = 0;
        while let Some(staged) = self.frames.pop_front() {
            let StagedScreen {
                frame,
                bytes,
                batch_start,
                staged_at,
            } = staged;
            match try_send(frame, u64::try_from(bytes).unwrap_or(u64::MAX)) {
                Ok(None) => {
                    self.bytes = self.bytes.saturating_sub(bytes);
                    sent += 1;
                }
                Ok(Some(frame)) => {
                    self.frames.push_front(StagedScreen {
                        frame,
                        bytes,
                        batch_start,
                        staged_at,
                    });
                    break;
                }
                Err(err) => {
                    self.clear();
                    return Err(err);
                }
            }
        }
        Ok(sent)
    }

    /// 暂存区头部是否是**半批**（同批更早的横条已经投出、其余仍滞留）。
    ///
    /// 头部的 `batch_start == false` 等价于「这一批的首条已经离开暂存区」，也就是控制端的
    /// 合成缓冲已经吃到了这批的一部分。整批都在暂存区时返回 `false`。
    pub(super) fn partial(&self) -> bool {
        self.frames
            .front()
            .is_some_and(|staged| !staged.batch_start)
    }

    /// 头部这条滞留是否已超龄（见 [`PATCH_STAGING_MAX_AGE`]）。
    pub(super) fn over_age(&self, now: std::time::Instant) -> bool {
        self.frames.front().is_some_and(|staged| {
            now.saturating_duration_since(staged.staged_at) >= PATCH_STAGING_MAX_AGE
        })
    }

    pub(super) fn clear(&mut self) {
        self.frames.clear();
        self.bytes = 0;
    }
}

/// 退出补丁模式后的**基础重入冷却**（5 秒）。
///
/// 退出原因（超预算、活跃度回升、装不下）往往下一拍就消失；没有冷却时连续
/// [`PATCH_ENTER_TICKS`] 个安静拍就会重新进入，而进入前必须把一整帧基准帧写进
/// 队列——「退出 → 全帧 → 再进入 → 再全帧」因此会变成正反馈。
///
/// **为什么偏偏是 5 秒**（用真机字节数算的，`lt3/att1.log`）：静止桌面的整帧路径是
/// 4 fps × 每帧 2.6–22 KB（均值 ≈11 KB）≈ **44 KB/s**，5 秒 ≈ **220 KB**——正好与一次
/// 进入的基准 IDR（同批日志平均 223 KB）同量级。5 秒因此是「多等」与「多付一张 IDR」的
/// **盈亏平衡点**：再短就为抖动反复付 IDR，再长就让静止桌面在 166 ms 的整帧路径上白待。
///
/// 冷却只对**自抖动**生效（见 [`PatchExitReason::penalizes_reentry`]）：被控制器关键帧
/// 请求打断已经不再退出（见 [`PatchMode::begin_rebase`]），显示器/画质切换也不该连坐。
///
/// **为什么不只是一个固定值**：真机上「用户每隔几秒碰一下鼠标/键盘」的桌面会让补丁模式
/// 反复进入又立刻退出，每次固定 5 秒冷却仍会每 5 秒付一张基准 IDR。所以冷却按上一次补丁
/// 模式的**存活时长**指数退避（见 [`PatchMode::exit`]）：短命会话 5 → 10 → 20 秒，长命
/// 会话（≥ 2 × [`PATCH_SHORT_SESSION`]）归零回到 5 秒。
pub(super) const PATCH_REENTRY_HOLDOFF: Duration = Duration::from_secs(5);

/// 重入冷却指数退避的**上限**（20 秒）。
///
/// 封顶的理由：退避只是「别让抖动正反馈」，不是想把补丁模式关掉。桌面真的安静下来之后，
/// 用户最迟 20 秒内应回到补丁模式（补丁态的 e2e 实测 5 ms），再长就会让静止桌面长期停在
/// 整帧编码的带宽开销上。
pub(super) const PATCH_REENTRY_HOLDOFF_MAX: Duration = Duration::from_secs(20);

/// 「短命补丁会话」的判定阈值（2 秒）。
///
/// 存活短于它说明这次进入几乎立刻被打断（用户还在间歇操作，桌面并未真正静止），下一次
/// 冷却翻倍；存活达到它的 2 倍（4 秒）才说明桌面确实静下来了，退避归零。
pub(super) const PATCH_SHORT_SESSION: Duration = Duration::from_secs(2);

/// 补丁出码的**窗口长度**（带宽保护）。
pub(super) const PATCH_BANDWIDTH_WINDOW: Duration = Duration::from_secs(1);

/// 补丁出码允许超过当前生效码率的倍数。
///
/// 补丁模式下 QoS 闭环是暂停的（控制器未解码视频，反馈是陈旧值），所以必须自己兜住带宽：
/// 窗口内补丁出码超过 `有效码率 × 本倍数` 就回全帧。2× 给短促的 UI 突发留余量，又不会让
/// 「一个对话框 + 光标闪烁」把链路打满。
pub(super) const PATCH_BANDWIDTH_FACTOR: u32 = 2;

/// 补丁窗口的码率地板（kbps）：档位目标很低时也允许一点突发。
pub(super) const PATCH_MIN_BUDGET_KBPS: u32 = 500;

/// 补丁窗口的码率**上限**（kbps）。
///
/// 补丁模式可能在 QoS 的内容上限收紧之前就进入（连续 [`PATCH_ENTER_TICKS`] 拍低活跃
/// ≈500 ms，而面积上限要 2 个 1s 的反馈 tick）。若直接拿 `rate.current()` 的 6/10 Mbps
/// 当预算，补丁窗口的兜底就形同虚设。2 Mbps 对「UI 小面积变化」足够宽裕，超过它就说明该
/// 走全帧了。
pub(super) const PATCH_MAX_BUDGET_KBPS: u32 = 2000;

/// 等基准帧真正写出的上限。
///
/// 出站队列被背压卡住时基准帧可能迟迟发不出去；不能无限等（否则画面在补丁模式入口处停住）。
/// 超时就放弃本次进入，留在全帧视频路径，下次连续安静再试。
pub(super) const PATCH_BASE_TIMEOUT: Duration = Duration::from_secs(1);

/// 画面编码模式（见模块文档的「脏矩形补丁模式」）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ScreenMode {
    /// 全帧视频（编码器出帧）。
    Video,
    /// 脏矩形补丁（不出视频帧，只发 `RegionUpdate`）。
    Patches,
}

/// 退出补丁模式的原因（**只用于日志**，不参与任何判据）。
///
/// 真机日志（info 级）里原先只有「进入脏矩形补丁模式」一条，退出只有个别分支打 `debug!`，
/// 现场只能靠 IDR 间隔反推「为什么又退出了」。这些字符串是排查入口：哪一个闸门在频繁
/// 触发（`activity`？`staging_age`？`keyframe_request`？）直接决定该调哪个常量。
///
/// 取值稳定、简短，便于 grep/统计；`Display` 与 [`Self::as_str`] 同值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PatchExitReason {
    /// 画面活跃度回升（超过 [`PATCH_EXIT_PERMILLE`]）。
    Activity,
    /// 脏矩形数量超过 [`MAX_REGION_RECTS`]。
    Rects,
    /// 补丁出码超过窗口预算，或单拍装不进预算。
    Budget,
    /// 补丁暂存区已满（写侧持续跟不上）。
    StagingFull,
    /// 补丁在暂存区滞留超过 [`PATCH_STAGING_MAX_AGE`]。
    StagingAge,
    /// 补丁采集本拍未产出补丁（平台判定不适合补丁）。
    ///
    /// 典型场景是**用户把窗口还原/切回来**：画面一次性大面积变化，平台判定不适合出补丁。
    /// 这是「内容回来了」而不是自抖动——不计冷却、不翻退避（见 [`Self::penalizes_reentry`]），
    /// 否则一次窗口还原会把静止桌面的重入冷却打到 20 s，期间退回 15 fps 整帧保活（1–2 Mbps）。
    NoPatches,
    /// 补丁尺寸与当前编码尺寸不符（几何已变）。
    SizeMismatch,
    /// 补丁模式内重设基准帧（发一张 IDR 重建控制器那块合成缓冲）迟迟写不出去。
    RebaseTimeout,
    /// 切显示器/改画质/显示器热插拔等几何或参考链重建。
    Reconfigure,
    /// 编码任务运行时回退到 VP9（见 [`EncodeFallback`]）：VP9 解码输出是 RGBA，补丁模式依赖
    /// NV12 合成缓冲，必须退出。**非自抖动**（与 [`Self::Reconfigure`] 一样不计冷却）。
    CodecChanged,
}

impl PatchExitReason {
    /// 日志里使用的稳定字符串。
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Activity => "activity",
            Self::Rects => "rects",
            Self::Budget => "budget",
            Self::StagingFull => "staging_full",
            Self::StagingAge => "staging_age",
            Self::NoPatches => "no_patches",
            Self::SizeMismatch => "size_mismatch",
            Self::RebaseTimeout => "rebase_timeout",
            Self::Reconfigure => "reconfigure",
            Self::CodecChanged => "codec_changed",
        }
    }

    /// 这次退出该不该让**重入冷却**指数退避（见 [`PATCH_REENTRY_HOLDOFF`]）。
    ///
    /// 退避的语义是「刚进去就被打断，说明桌面没那么静，下次多等一会」。真机日志
    /// （`lt3/att1.log`）里 5 次退出的存活是 38 / 203 / 292 / 326 / 1042 ms，其中 3 次是
    /// `keyframe_request`——那是**控制器**要 IDR，被控端补丁模式并没有抖动，把冷却翻到
    /// 20 s 等于用控制器侧的故障惩罚静止桌面（补丁占比 28% → 2% 的直接原因）。
    ///
    /// 所以只有「内容自己抖」的退出才退避：
    /// - [`Self::Activity`] / [`Self::Rects`] / [`Self::Budget`]：用户间歇操作，进出会循环；
    /// - [`Self::StagingFull`] / [`Self::StagingAge`]：写侧跟不上，刚进去就退出，进去也没用。
    ///
    /// [`Self::NoPatches`] **不算**：它是「本拍不适合补丁」（窗口还原/大面积重绘），退出后
    /// 重新进入本来就要连续 [`PATCH_ENTER_TICKS`] 个安静拍，已自带迟滞；再罚 5–20 s 冷却只会
    /// 让静止桌面长期停在 15 fps 整帧保活上（2026-12-16 切窗口压测里观测到）。
    ///
    /// 几何/参考链重建（[`Self::Reconfigure`] / [`Self::SizeMismatch`] / [`Self::RebaseTimeout`]）
    /// 或 codec 运行时回退（[`Self::CodecChanged`]）不是自抖动：前者是用户主动换显示器/画质，
    /// 后者是编码器创建失败后的一次性降级，恢复后应当立刻能再进（`exit` 对它们连冷却都不设）。
    pub(super) const fn penalizes_reentry(self) -> bool {
        matches!(
            self,
            Self::Activity | Self::Rects | Self::Budget | Self::StagingFull | Self::StagingAge
        )
    }
}

impl std::fmt::Display for PatchExitReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 补丁模式的状态机（纯逻辑，便于单测锁定进入/退出判据）。
///
/// 时刻用 [`std::time::Instant`]（不是 tokio 的）：它只在本端做「过了多久」的比较，
/// 不参与任何定时器，测试因此可以直接构造时刻、不必推进虚拟时钟。
pub(super) struct PatchMode {
    /// 当前模式。
    pub(super) mode: ScreenMode,
    /// 连续「低活跃采集」的次数。
    pub(super) enter_streak: u32,
    /// 正在等一张**全帧基准**写出，以及它是怎么来的（进入 / 模式内重设）。
    ///
    /// 两种来源合用一个槽位，是因为它们的不变量完全相同（都必须等 `base_frame_sent`，
    /// 都受 [`PATCH_BASE_TIMEOUT`] 约束，超时都必须回到一致的状态），差别只在成功/超时之后
    /// 落到哪个模式、以及是否动 `entered_at`。旧实现只有一个布尔，于是「控制器要 IDR」只能
    /// 走 [`Self::exit`]——那会把补丁模式整个拆掉并进冷却（真机回归的直接原因）。
    pub(super) base_pending: Option<BaseKind>,
    /// 等待基准帧的截止时刻。
    pub(super) base_deadline: Option<std::time::Instant>,
    /// 上一次真正发出 `RegionUpdate` 的时刻（空补丁保活用）。
    pub(super) last_patch_sent: Option<std::time::Instant>,
    /// 补丁出码统计窗口的起点（进入补丁模式时重置）。
    pub(super) patch_window_start: std::time::Instant,
    /// 本窗口内已发出的补丁字节数。
    pub(super) patch_window_bytes: u64,
    /// 重入冷却的截止时刻（见 [`PATCH_REENTRY_HOLDOFF`]）：`None` = 不在冷却期。
    pub(super) holdoff_until: Option<std::time::Instant>,
    /// 本次补丁模式的进入时刻（算存活时长，驱动冷却退避）。`None` = 没进过/已退出。
    pub(super) entered_at: Option<std::time::Instant>,
    /// 最近一次**真正退出**补丁模式的时刻（`None` = 本会话还没退出过）。
    ///
    /// 只服务一件事：退出后的 [`PERIODIC_KEYFRAME_INTERVAL`] 兜底不该立刻命中。补丁模式里
    /// 编码器根本不出帧，`last_keyframe_us` 会一路陈旧——一次 30 s 的补丁会话之后，退出后
    /// 的第一拍就会看到一个「10 秒没关键帧」的假信号，白插一张 200–400 KB 的 IDR（而参考链
    /// 完好，第一帧 P 帧就够）。
    pub(super) exited_at: Option<std::time::Instant>,
    /// 下一次退出后要用的重入冷却（基础 [`PATCH_REENTRY_HOLDOFF`]，短命会话翻倍，上限
    /// [`PATCH_REENTRY_HOLDOFF_MAX`]）。
    pub(super) holdoff_backoff: Duration,
}

/// 正在等的那张全帧基准是怎么来的（见 [`PatchMode::base_pending`]）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BaseKind {
    /// 连续安静后从视频模式**进入**补丁模式（成功后 `mode = Patches` 并记存活起点）。
    Enter,
    /// 已经在补丁模式里，因控制器 `RequestKeyframe` 需要一张新的 IDR 当基准。
    /// 成功后**留在**补丁模式、不动 `entered_at`、不进冷却。
    Rebase,
}

/// [`PatchMode::poll_base`] 的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BaseOutcome {
    /// 基准帧写进画面队列，已进入补丁模式。
    Entered,
    /// 基准帧写进画面队列，补丁模式**继续**（控制器要的那张 IDR 已上路）。
    Rebased,
    /// 进入超时：留在视频模式，连续计数清零。
    EntryAbandoned,
    /// 重设超时：基准帧迟迟写不出去，调用方应 [`exit_patch_mode`] 回全帧。
    RebaseAbandoned,
}

impl PatchMode {
    pub(super) fn new() -> Self {
        Self {
            mode: ScreenMode::Video,
            enter_streak: 0,
            base_pending: None,
            base_deadline: None,
            last_patch_sent: None,
            patch_window_start: std::time::Instant::now(),
            patch_window_bytes: 0,
            holdoff_until: None,
            entered_at: None,
            exited_at: None,
            holdoff_backoff: PATCH_REENTRY_HOLDOFF,
        }
    }

    /// 记录一批补丁的**出码字节**，并在窗口到点时判断是否超预算。
    ///
    /// 返回 `false` 表示这一批不该发：要么上一窗口的补丁码率超过 `budget_kbps`，要么单批
    /// 本身就超过一个窗口的预算（后者防止一个巨大的补丁批把链路瞬时打满）。补丁模式下
    /// QoS 闭环是暂停的，这里是唯一的带宽兜底。
    pub(super) fn admit_patch_bytes(&mut self, bytes: u64, now: std::time::Instant, budget_kbps: u32) -> bool {
        let elapsed = now.duration_since(self.patch_window_start);
        if elapsed >= PATCH_BANDWIDTH_WINDOW {
            let kbps = kbps_from_bytes(self.patch_window_bytes, elapsed);
            if kbps > budget_kbps {
                return false;
            }
            self.patch_window_start = now;
            self.patch_window_bytes = 0;
        }
        let budget_bytes = u64::from(budget_kbps).saturating_mul(1000) / 8;
        if bytes > budget_bytes {
            return false;
        }
        self.patch_window_bytes = self.patch_window_bytes.saturating_add(bytes);
        true
    }

    /// 当前是否处于补丁模式（**状态**，含「正在重设基准」的短暂间隙）。
    pub(super) fn is_patches(&self) -> bool {
        self.mode == ScreenMode::Patches
    }

    /// 本拍采集是否该走**补丁**路径。
    ///
    /// 与 [`Self::is_patches`] 不同：正在等一张新的全帧基准（[`BaseKind::Rebase`]）时，
    /// 补丁模式本身还在（QoS 仍暂停、`HostStats.patch_mode` 仍为真），但采集必须切回**全帧**
    /// ——基准帧只能由编码器产出。若继续采补丁，会产出一批「比基准更旧」的矩形：它们的
    /// `capture_ts` 早于基准帧的采集时刻，排在基准之后到达就会把新画面盖回旧内容。
    pub(super) fn captures_patches(&self) -> bool {
        self.is_patches() && self.base_pending.is_none()
    }

    /// 最近一次退出补丁模式是否发生在 `window` 之内（供周期 IDR 兜底判「刚离开补丁模式」）。
    pub(super) fn recently_exited(&self, window: Duration, now: std::time::Instant) -> bool {
        self.exited_at
            .is_some_and(|at| now.saturating_duration_since(at) < window)
    }

    /// 用一次**视频**采集的变化面积推进进入判据。
    ///
    /// 返回 `true` 表示本帧必须作为**基准全帧**：调用方据此置 `force_keyframe` / `force_encode`
    /// 并清 `base_frame_sent`（见模块文档的「顺序」约束）。
    ///
    /// 基准帧是 **IDR** 而不是 P 帧：补丁模式只覆盖变化矩形，剩下的静态区域会被长期沿用，
    /// 所以基底一旦是糊的（例如刚切过浏览器标签、整页重绘那帧被单帧预算压过），整页就会
    /// **一直**糊着不再自愈——补丁模式期间编码器根本不跑，intra refresh 也停了。进补丁模式
    /// 时付一个关键帧（RDP 换桌面时也是这么做的）换「基底一定是整幅重编的」，是这里的取舍。
    pub(super) fn observe_video(&mut self, changed_permille: u16, now: std::time::Instant) -> bool {
        // 重入冷却：刚退出补丁模式的一段时间内连续安静也**不**重新进入。冷却期内把连续计数
        // 清零，冷却结束后重新从 0 开始累计（见 [`PATCH_REENTRY_HOLDOFF`]）。
        if let Some(until) = self.holdoff_until {
            if now < until {
                self.enter_streak = 0;
                return false;
            }
            self.holdoff_until = None;
        }
        // 已经在等基准帧（进入或重设）：不重复触发（否则每帧都会重置截止时刻）。
        if self.base_pending.is_some() {
            return false;
        }
        if changed_permille <= PATCH_ENTER_PERMILLE {
            self.enter_streak = self.enter_streak.saturating_add(1);
        } else {
            self.enter_streak = 0;
        }
        if self.enter_streak < PATCH_ENTER_TICKS {
            return false;
        }
        self.base_pending = Some(BaseKind::Enter);
        self.base_deadline = Some(now + PATCH_BASE_TIMEOUT);
        true
    }

    /// 补丁模式内**重设基准**：等一张新的 IDR 写出，然后留在补丁模式。
    ///
    /// 控制器发 `RequestKeyframe` 的语义是「我那块持久 NV12 缓冲已经不可信」——它要的正是一张
    /// 整幅重编的 IDR，而这张 IDR 恰恰就是补丁模式要求的**合法基准**。旧实现把它当退出信号
    /// （`exit_patch_mode(KeyframeRequest)` + 10–20 s 冷却），于是「控制器要 IDR」变成「补丁
    /// 模式消失」，真机 5 次进入里 3 次这么被打断，补丁占比从 28% 掉到 2%。
    ///
    /// 重设期间：采集切回全帧（[`Self::captures_patches`] 变假）、补丁暂存区由调用方清空、
    /// 到达的补丁采集结果丢弃——它们都**早于**基准帧的采集时刻，内容已包含在基准里。
    /// 已经在等基准（`Enter` 或又一次 `Rebase`）时返回 `false`：那张基准本来就是 IDR。
    pub(super) fn begin_rebase(&mut self, now: std::time::Instant) -> bool {
        if !self.is_patches() || self.base_pending.is_some() {
            return false;
        }
        self.base_pending = Some(BaseKind::Rebase);
        self.base_deadline = Some(now + PATCH_BASE_TIMEOUT);
        true
    }

    /// 在采集节拍上推进「等基准帧」的状态。
    pub(super) fn poll_base(&mut self, base_sent: bool, now: std::time::Instant) -> Option<BaseOutcome> {
        let kind = self.base_pending?;
        if base_sent {
            self.base_pending = None;
            self.base_deadline = None;
            // 基准帧刚写出：保活与带宽窗口都从这里起算。
            self.last_patch_sent = Some(now);
            self.patch_window_start = now;
            self.patch_window_bytes = 0;
            return Some(match kind {
                BaseKind::Enter => {
                    self.mode = ScreenMode::Patches;
                    // 存活时长只在**真正进入**时起算；重设基准不该把一次长命会话重置成
                    // 「刚进去」（那会让下一次退出的冷却退避判错）。
                    self.entered_at = Some(now);
                    BaseOutcome::Entered
                }
                BaseKind::Rebase => BaseOutcome::Rebased,
            });
        }
        if self.base_deadline.is_some_and(|deadline| now >= deadline) {
            self.base_pending = None;
            self.base_deadline = None;
            return Some(match kind {
                BaseKind::Enter => {
                    self.enter_streak = 0;
                    BaseOutcome::EntryAbandoned
                }
                BaseKind::Rebase => BaseOutcome::RebaseAbandoned,
            });
        }
        None
    }

    /// 退出补丁模式并清掉进入判据的历史（几何/参考已失效，需要重新积累）。
    ///
    /// `now` 由调用方传入（而不是内部取 `Instant::now()`）：单测要能直接构造时刻验证冷却，
    /// 不必真的等待 [`PATCH_REENTRY_HOLDOFF`]。
    ///
    /// 冷却按上一次补丁模式的**存活时长**指数退避（见 [`PATCH_SHORT_SESSION`]）：短命会话
    /// 翻倍（5 → 10 → 20 秒，[`PATCH_REENTRY_HOLDOFF_MAX`] 封顶），长命会话归零回基础值。
    /// 真机上「用户每隔几秒碰一下鼠标/键盘」的桌面正是「每 3 秒一张基准 IDR」的来源，固定
    /// 冷却挡不住这种抖动。**退避只对自抖动生效**（[`PatchExitReason::penalizes_reentry`]）：
    /// 被控制器关键帧请求打断、用户切显示器/画质都不该让静止桌面被罚站 20 秒。
    ///
    /// 退出原因在这里统一记一条 `info!`（与「进入脏矩形补丁模式」对称）：调用点只负责给出
    /// [`PatchExitReason`]，不必各打各的日志——现场日志（info 级）里原先什么都看不到，只能
    /// 靠 IDR 间隔反推。只有**真的在补丁模式里**才记（几何重建等也会调用本函数，那时没有
    /// 「退出」可言）。
    pub(super) fn exit(&mut self, reason: PatchExitReason, now: std::time::Instant) {
        let dwell = self
            .entered_at
            .take()
            .map(|at| now.saturating_duration_since(at));
        let was_patches = self.mode == ScreenMode::Patches;
        if reason.penalizes_reentry() {
            if let Some(dwell) = dwell {
                if dwell < PATCH_SHORT_SESSION {
                    // 进去不到两秒就被内容自己打断：桌面并没真的静下来，下一次冷却翻倍。
                    self.holdoff_backoff = self
                        .holdoff_backoff
                        .saturating_mul(2)
                        .min(PATCH_REENTRY_HOLDOFF_MAX);
                } else if dwell >= PATCH_SHORT_SESSION * 2 {
                    // 撑过两倍阈值：这次进入确实有收益，退避归零。
                    self.holdoff_backoff = PATCH_REENTRY_HOLDOFF;
                }
            }
        } else if dwell.is_some_and(|dwell| dwell >= PATCH_SHORT_SESSION * 2) {
            // 非自抖动的退出也可能是「这次进入确实有收益」：照样允许退避回落，只是绝不上调。
            self.holdoff_backoff = PATCH_REENTRY_HOLDOFF;
        }
        self.mode = ScreenMode::Video;
        self.enter_streak = 0;
        self.base_pending = None;
        self.base_deadline = None;
        // 冷却只对自抖动生效：几何/参考链重建退出后没必要再罚站 5 秒——重新进入本来就要
        // 连续 [`PATCH_ENTER_TICKS`] 个安静拍，那已经是迟滞了。
        //
        // [`PatchExitReason::NoPatches`] 单独处理：给**固定基础冷却**（不翻退避、不吃
        // `holdoff_backoff`）。它常见于「窗口还原/大面积重绘」，不该像自抖动那样被罚到
        // 20 s；但若完全不留冷却，60 fps 采集下 8 个安静拍只要 ~133 ms，会变成「进入 →
        // 下一拍平台判不适合 → 退出 → 再进入」的百毫秒级抖动循环，每次进入还白付一张基准
        // IDR（2026-12-16 真机日志：3 秒内连续进入/退出 10 次、每秒 3 张 IDR）。固定 5 s
        // 既有足够迟滞，也远短于旧的 20 s 锁死。
        let holdoff = if reason == PatchExitReason::NoPatches {
            PATCH_REENTRY_HOLDOFF
        } else if reason.penalizes_reentry() {
            self.holdoff_backoff
        } else {
            Duration::ZERO
        };
        self.holdoff_until = (holdoff > Duration::ZERO).then(|| now + holdoff);
        if was_patches {
            // 周期 IDR 兜底的滞后水位：见 [`Self::recently_exited`]。
            self.exited_at = Some(now);
            let dwell_ms = dwell.map_or(0, |dwell| {
                u64::try_from(dwell.as_millis()).unwrap_or(u64::MAX)
            });
            info!(
                reason = reason.as_str(),
                dwell_ms,
                holdoff_ms = u64::try_from(holdoff.as_millis()).unwrap_or(u64::MAX),
                penalized = reason.penalizes_reentry(),
                "退出脏矩形补丁模式"
            );
        }
    }
}

/// 退出补丁模式：回到全帧视频，并让采集节拍**立刻**到期（先把用户操作的那一帧抓上来）。
///
/// **不在这里强制关键帧**：补丁不碰参考链，退出后的第一帧 P 帧就能被正确解码。
/// 调用方只在参考链/几何真的失效时（`RequestKeyframe`、切显示器、改缩放）额外置
/// `force_keyframe`。无条件插 IDR 会让每次切窗口/开文件夹都付出一个 150–400 KB 的尖峰。
///
/// 退出同时丢弃暂存区（见 [`PatchStaging`]）并开启重入冷却（[`PATCH_REENTRY_HOLDOFF`]，
/// 按存活时长指数退避），避免「退出 → 整帧 → 立刻再进入 → 再整帧」的抖动正反馈。暂存区
/// 必须在退出时清掉：里面是**旧**画面的补丁，若让它们排到退出后的全帧之后，控制端会把旧
/// 内容盖到新画面上。
///
/// 已发出的**半批**横条由调用方判断（[`PatchStaging::partial`]）并另行强制关键帧——那时
/// 控制端合成缓冲缺块，只有完整 IDR 能修复。
pub(super) fn exit_patch_mode(
    mode: &mut PatchMode,
    staging: &mut PatchStaging,
    force_encode: &mut bool,
    last_changed_permille: &mut u16,
    capture_tick: &mut CapturePacer,
    next_capture_at: &mut Instant,
    reason: PatchExitReason,
) {
    mode.exit(reason, std::time::Instant::now());
    staging.clear();
    *force_encode = true;
    // 面积未知/刚发生大变化：保守给满面积，别让下一次 1Hz 反馈拿补丁模式里的旧值
    // 把内容上限压回 UI 档（15 fps / 1.2 Mbps）。
    *last_changed_permille = 1000;
    // 立刻抓一帧，并把 `next_capture_at` 一起锚到现在；否则它仍停在未来，下一次输入
    // 提前采集会因为 `target < next_capture_at` 反过来把这个「立刻」推迟。
    schedule_capture(capture_tick, next_capture_at, Instant::now());
}

/// 补丁模式内**重设基准**：发一张 IDR 全帧、留在补丁模式（不退出、不进冷却）。
///
/// 触发点是控制器 `RequestKeyframe`：它那块持久 NV12 合成缓冲已不可信，要的是一张整幅重编
/// 的 IDR——而这张 IDR 恰好满足补丁模式对「基准必须是 IDR」的要求（补丁只覆盖变化矩形，
/// 静态区域会长期沿用基准，基底糊了就永不自我修复）。所以正确动作是「换基底、继续补丁」，
/// 而不是「退出补丁 + 冷却 + 回整帧」，后者把控制器侧的一次故障放大成 10–20 s 的整帧窗口
/// （真机：5 次进入里 3 次被 `keyframe_request` 打断，存活 38/203/292 ms，补丁占比 2%）。
///
/// 三件必须一起做的事：
/// - **清暂存区**：里面是重设之前那批补丁，排到新基准之后会把旧内容盖到新画面上；
/// - **采一帧新的全帧**（`force_keyframe` + `force_encode` + 立刻到期）：基准必须是这一秒的
///   画面，不能复用通道里在途的旧帧；
/// - **清 `base_frame_sent`**：它是「基准已进画面队列」的信号，必须在请求发出前复位，否则
///   一个陈旧的 `true` 会让 [`PatchMode::poll_base`] 当场判定重设完成、补丁立刻恢复。
///
/// 顺序不变量与进入时完全相同：补丁与新基准走**同一条画面 FIFO**，`poll_base` 只在编码任务
/// 确认基准帧**进入出站队列**之后才让 `captures_patches()` 重新为真，所以之后的 `RegionUpdate`
/// 必然排在它后面。
///
/// 返回 `false` 表示没有发起重设（不在补丁模式，或已经在等一张基准帧——那张本来就是 IDR）。
pub(super) fn rebase_patch_base(
    mode: &mut PatchMode,
    staging: &mut PatchStaging,
    force_keyframe: &mut bool,
    force_encode: &mut bool,
    base_frame_sent: &AtomicBool,
    capture_tick: &mut CapturePacer,
    next_capture_at: &mut Instant,
) -> bool {
    if !mode.begin_rebase(std::time::Instant::now()) {
        return false;
    }
    staging.clear();
    *force_keyframe = true;
    *force_encode = true;
    base_frame_sent.store(false, Ordering::Relaxed);
    schedule_capture(capture_tick, next_capture_at, Instant::now());
    true
}

/// 把补丁暂存区按 FIFO 补投进画面队列（**非阻塞**，队满即停）。
///
/// 两条副作用只在**真正入队之后**发生，与旧实现按条投递时一致：
/// - `last_patch_sent` 是补丁保活（空 `RegionUpdate`）的水位，只有发出去才算数；
/// - `meter` 是 QoS 投递率口径，只有真正交给画面队列的字节才计入。
///
/// # Errors
/// 写任务已结束（链路断开）时返回错误。
pub(super) fn drain_patch_staging(
    staging: &mut PatchStaging,
    queues: &OutboundQueues,
    mode: &mut PatchMode,
    meter: &ScreenSendMeter,
) -> RemoteResult<usize> {
    staging.drain(|frame, bytes| {
        match queues.try_enqueue_screen_or_return(frame)? {
            None => {
                mode.last_patch_sent = Some(std::time::Instant::now());
                meter.add_bytes(bytes);
                Ok(None)
            }
            // 队满：把帧原样还回去，暂存区保序留到下一拍。
            Some(frame) => Ok(Some(frame)),
        }
    })
}

/// 一段已编码（压缩或原始）的横向条块，坐标是**目标帧缓冲**坐标系。
pub(super) struct EncodedRegion {
    pub(super) x: u32,
    pub(super) y: u32,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) flags: u8,
    pub(super) data: Vec<u8>,
}

/// 压缩一段紧包 NV12：压缩后**确实更小**才用 [`REGION_FLAG_ZSTD`]，否则存原始（极小块的
/// zstd 帧头开销比省下的字节还多）。
pub(super) fn encode_nv12(compressor: &mut zstd::bulk::Compressor<'static>, nv12: &[u8]) -> (u8, Vec<u8>) {
    match compressor
        .compress(nv12)
        .ok()
        .filter(|data| data.len() < nv12.len())
    {
        Some(data) => (REGION_FLAG_ZSTD, data),
        None => (0u8, nv12.to_vec()),
    }
}

/// 从矩形的紧包 NV12 里取一段**横向条带**：`[y0, y1)` 行（两个端点都是偶数）的 Y 平面 +
/// 对应的 UV 行。
///
/// 布局是 `Y(width*height) ‖ UV(width*height/2)`、无行填充（见 [`ScreenPatch`]），所以：
/// - Y：`y0*width .. y1*width`
/// - UV 每行 `width` 字节、共 `height/2` 行，起始偏移 `width*height + (y0/2)*width`
///
/// 输出长度固定为 `width*(y1-y0)*3/2`。源缓冲长度不符时返回 `None`（宁可回全帧，也不读越界）。
pub(super) fn nv12_band(rect: &ScreenPatch, y0: u32, y1: u32) -> Option<Vec<u8>> {
    let width = usize::try_from(rect.width).ok()?;
    let height = usize::try_from(rect.height).ok()?;
    let expected = width.checked_mul(height)?.checked_mul(3)? / 2;
    if rect.nv12.len() != expected {
        return None;
    }
    let top = usize::try_from(y0).ok()?;
    let bottom = usize::try_from(y1).ok()?;
    let y_start = top.checked_mul(width)?;
    let y_end = bottom.checked_mul(width)?;
    let uv_base = width.checked_mul(height)?;
    let uv_start = uv_base.checked_add(top.checked_div(2)?.checked_mul(width)?)?;
    let uv_end = uv_base.checked_add(bottom.checked_div(2)?.checked_mul(width)?)?;
    let mut band = Vec::with_capacity((y_end - y_start) + (uv_end - uv_start));
    band.extend_from_slice(rect.nv12.get(y_start..y_end)?);
    band.extend_from_slice(rect.nv12.get(uv_start..uv_end)?);
    Some(band)
}

/// 编码矩形 `[y0, y1)` 这一段行；超出单条消息上限时按高度二分递归，直到每段都装得下。
///
/// 切点取 `(span / 2) & !1`：**两个半区的高度都是偶数**（`y0` 本身是偶数，故子段的起点也
/// 是偶数），且都至少 2 行。所有递归产出的条带按顺序首尾相接、**无缝且无重叠**地覆盖原矩形。
pub(super) fn encode_region_range(
    compressor: &mut zstd::bulk::Compressor<'static>,
    rect: &ScreenPatch,
    y0: u32,
    y1: u32,
    max_bytes: usize,
    out: &mut Vec<EncodedRegion>,
) -> Option<()> {
    let (flags, data) = if y0 == 0 && y1 == rect.height {
        encode_nv12(compressor, &rect.nv12)
    } else {
        let band = nv12_band(rect, y0, y1)?;
        encode_nv12(compressor, &band)
    };
    if data.len() <= max_bytes {
        out.push(EncodedRegion {
            x: rect.x,
            y: rect.y.checked_add(y0)?,
            width: rect.width,
            height: y1 - y0,
            flags,
            data,
        });
        return Some(());
    }
    // 放不下：按高度二分。2 行仍超上限时无法再拆——宽 ≤ 3840 时 2 行 NV12 ≤ 11520 B，
    // 不可能发生；真发生说明输入几何异常，交给调用方回全帧。
    let span = y1 - y0;
    if span < 4 {
        return None;
    }
    let mid = y0 + ((span / 2) & !1);
    encode_region_range(compressor, rect, y0, mid, max_bytes, out)?;
    encode_region_range(compressor, rect, mid, y1, max_bytes, out)
}

/// 把一批采集到的脏矩形装成**任意条** `RegionUpdate`（生产路径，单条上限
/// [`PATCH_MESSAGE_MAX_BYTES`]）。
///
/// 拆批/装箱逻辑见 [`build_region_updates_with_cap`]。
pub(super) fn build_region_updates(
    compressor: &mut zstd::bulk::Compressor<'static>,
    display: u32,
    patches: &CapturedPatches,
    capture_ts_us: u64,
) -> Option<Vec<SessionMessage>> {
    build_region_updates_with_cap(
        compressor,
        display,
        patches,
        capture_ts_us,
        PATCH_MESSAGE_MAX_BYTES,
    )
}

/// 把一批采集到的脏矩形装成**任意条** `RegionUpdate`。
///
/// 每个矩形独立压缩；单个矩形编码后超过 `message_max_bytes` 时按行拆成若干横条
/// （见 [`encode_region_range`]），再按顺序装箱：每条消息的总字节不超过
/// `message_max_bytes`、矩形数不超过 [`MAX_REGION_RECTS`]。
///
/// `message_max_bytes` 做成参数只为了单测能用很小的上限触发拆分（不必构造几十 KB 的
/// 随机数据）；生产路径见 [`build_region_updates`]。
///
/// 返回 `None` 只代表**真的装不下**：矩形数超过 [`MAX_REGION_RECTS`]、单拍总量超过
/// [`PATCH_MAX_TICK_BYTES`]、或消息条数超过 [`PATCH_MAX_MESSAGES_PER_TICK`]。调用方据此回
/// 全帧。空矩形列表仍然产出一条空消息（保活语义不变）。
///
/// `capture_ts_us` 是本批采集完成的时刻，原样写进每条消息供控制器算端到端延迟。
pub(super) fn build_region_updates_with_cap(
    compressor: &mut zstd::bulk::Compressor<'static>,
    display: u32,
    patches: &CapturedPatches,
    capture_ts_us: u64,
    message_max_bytes: usize,
) -> Option<Vec<SessionMessage>> {
    if patches.rects.len() > MAX_REGION_RECTS {
        return None;
    }
    if patches.rects.is_empty() {
        return Some(vec![SessionMessage::RegionUpdate {
            display,
            width: patches.width,
            height: patches.height,
            rects: Vec::new(),
            capture_ts_us,
        }]);
    }

    // 1) 逐矩形编码；超限的按行拆成横条，直到每段都 ≤ 单条消息上限。
    let mut encoded = Vec::new();
    for rect in &patches.rects {
        // `ScreenPatch` 的契约是偶数几何；不合契约就回全帧，不硬拆（拆出来会错位）。
        if rect.width == 0
            || rect.height == 0
            || !rect.width.is_multiple_of(2)
            || !rect.height.is_multiple_of(2)
        {
            return None;
        }
        encode_region_range(
            compressor,
            rect,
            0,
            rect.height,
            message_max_bytes,
            &mut encoded,
        )?;
    }

    // 2) 按顺序装箱：尽量把条块塞进同一条消息，装不下就开下一条。
    let mut messages: Vec<SessionMessage> = Vec::new();
    let mut rects: Vec<RegionRect> = Vec::new();
    let mut message_bytes = 0usize;
    let mut tick_bytes = 0usize;
    for region in encoded {
        let len = region.data.len();
        if len > message_max_bytes {
            return None;
        }
        if !rects.is_empty()
            && (message_bytes.saturating_add(len) > message_max_bytes
                || rects.len() >= MAX_REGION_RECTS)
        {
            messages.push(SessionMessage::RegionUpdate {
                display,
                width: patches.width,
                height: patches.height,
                rects: std::mem::take(&mut rects),
                capture_ts_us,
            });
            if messages.len() > PATCH_MAX_MESSAGES_PER_TICK {
                return None;
            }
            message_bytes = 0;
        }
        message_bytes = message_bytes.saturating_add(len);
        tick_bytes = tick_bytes.saturating_add(len);
        if tick_bytes > PATCH_MAX_TICK_BYTES {
            return None;
        }
        rects.push(RegionRect {
            x: region.x,
            y: region.y,
            width: region.width,
            height: region.height,
            flags: region.flags,
            data: region.data,
        });
    }
    if !rects.is_empty() {
        messages.push(SessionMessage::RegionUpdate {
            display,
            width: patches.width,
            height: patches.height,
            rects,
            capture_ts_us,
        });
    }
    if messages.len() > PATCH_MAX_MESSAGES_PER_TICK {
        return None;
    }
    Some(messages)
}

/// 一条 `RegionUpdate` 的压缩后总字节数（带宽窗口统计用）。
pub(super) fn region_update_bytes(msg: &SessionMessage) -> u64 {
    match msg {
        SessionMessage::RegionUpdate { rects, .. } => rects.iter().fold(0_u64, |acc, rect| {
            acc.saturating_add(u64::try_from(rect.data.len()).unwrap_or(u64::MAX))
        }),
        _ => 0,
    }
}

/// 消费一拍**补丁模式**采集结果：尺寸/活跃度/矩形数闸门、带宽预算、暂存区入队与补薄。
///
/// 逻辑自 `run_controlled_inner` 的 `CapturePayload::Patches` 分支原样搬出：退出补丁模式的
/// 每个判据、日志文案与顺序、半批横条的强制关键帧去重、`drain_patch_staging` 的即时补投
/// 都保持不变。返回错误只表示出站写任务已结束（链路断开）。
///
/// # Errors
/// 写任务已结束（`drain_patch_staging` 报错）时返回该错误，调用方结束会话。
#[expect(
    clippy::too_many_arguments,
    reason = "补丁拍要同时驱动补丁状态机/暂存区/带宽预算/采集节拍并读取主循环画面与队列上下文"
)]
#[expect(
    clippy::too_many_lines,
    reason = "补丁拍的模式切换、尺寸/活跃度/矩形数/预算/暂存区闸门与正常入队是一条连续的决策链"
)]
pub(super) fn handle_patch_capture(
    patches: Option<PatchBatch>,
    capture_us: u64,
    screen_mode: &mut PatchMode,
    patch_staging: &mut PatchStaging,
    force_encode: &mut bool,
    force_keyframe: &mut bool,
    last_changed_permille: &mut u16,
    capture_tick: &mut CapturePacer,
    next_capture_at: &mut Instant,
    rate: &mut RateController,
    encode: &mut EncodeRates,
    queues: &OutboundQueues,
    screen_send_meter: &ScreenSendMeter,
    displays: &[DisplayInfo],
    screen: &Arc<dyn ScreenSource>,
    display_id: u32,
    max_encode_width: u32,
    idr_tracker: &IdrTracker,
) -> RemoteResult<()> {
    if !screen_mode.captures_patches() {
        // 两种情形都丢掉，且都是**安全**的：
        // - 已经不在补丁模式：切模式之后才回来的在途采集；
        // - 正在重设基准（`RequestKeyframe`）：这批矩形的采集时刻
        //   早于即将发出的 IDR，其内容已包含在那张整帧里，排在基准
        //   之后到达只会把新画面盖回旧内容。
        // 补丁「绝不静默丢弃」针对的是**补丁模式中**的补丁；这里是
        // 有意的、由一张完整全帧兜底的作废，故记 debug 即可。
        debug!(capture_us, "丢弃补丁模式之外的补丁采集结果");
        return Ok(());
    }
    let Some(batch) = patches else {
        // 补丁采集返回 None：本拍不适合补丁（活跃度/矩形数超限、
        // 检测不可用……），立刻回全帧。参考链没断，第一帧 P 帧即可。
        debug!("补丁采集未产出补丁，返回全帧视频");
        exit_patch_mode(
            screen_mode,
            patch_staging,
            force_encode,
            last_changed_permille,
            capture_tick,
            next_capture_at,
            PatchExitReason::NoPatches,
        );
        return Ok(());
    };
    let PatchBatch {
        width,
        height,
        changed_permille,
        rect_count,
        empty,
        messages,
        bytes,
    } = batch;
    // 目标帧缓冲尺寸必须与当前编码尺寸一致：显示器分辨率或缩放变了
    // （`SetQuality` / QoS 降分辨率）时控制器那块持久缓冲已作废。
    let (want_w, want_h) = displays
        .iter()
        .find(|d| d.id == display_id)
        .map_or((0, 0), |d| {
            let (width, height) = screen
                .encode_pixels(d.id)
                .unwrap_or((d.width, d.height));
            encode_target_dims(width, height, encode.scale, max_encode_width)
        });
    if width != want_w || height != want_h {
        warn!(
            got_w = width,
            got_h = height,
            want_w,
            want_h,
            "补丁尺寸与编码尺寸不符，回到全帧"
        );
        // 尺寸不符 = 几何变化：参考链与控制器合成缓冲都作废，
        // 退出后必须重发 IDR。
        exit_patch_mode(
            screen_mode,
            patch_staging,
            force_encode,
            last_changed_permille,
            capture_tick,
            next_capture_at,
            PatchExitReason::SizeMismatch,
        );
        *force_keyframe = true;
    } else if changed_permille > PATCH_EXIT_PERMILLE {
        debug!(changed_permille, "画面活跃度回升，退出补丁模式");
        // 只是画面变忙：参考链完好，退出后的第一帧 P 帧即可。
        exit_patch_mode(
            screen_mode,
            patch_staging,
            force_encode,
            last_changed_permille,
            capture_tick,
            next_capture_at,
            PatchExitReason::Activity,
        );
    } else if rect_count > MAX_REGION_RECTS {
        warn!(rects = rect_count, "脏矩形过多，退出补丁模式");
        exit_patch_mode(
            screen_mode,
            patch_staging,
            force_encode,
            last_changed_permille,
            capture_tick,
            next_capture_at,
            PatchExitReason::Rects,
        );
    } else {
        *last_changed_permille = changed_permille;
        // 补丁模式下 QoS 闭环暂停，但逐帧升档仍然有效：只要补丁
        // 报告的面积跨过 Mixed/Active 边界，退出后的全帧帧率就
        // 已经放开（降档仍归 1 Hz 反馈的迟滞）。
        refresh_activity(
            rate,
            encode,
            queues,
            capture_tick,
            next_capture_at,
            screen_mode.mode,
            *last_changed_permille,
        );
        // 空矩形 = 本拍没有变化：只在保活间隔到点时发一条空
        // `RegionUpdate`（控制器侧的「长时间无帧」看门狗靠它）。
        let keepalive_due = screen_mode
            .last_patch_sent
            .is_none_or(|at| at.elapsed() >= PATCH_KEEPALIVE);
        if empty && !keepalive_due {
            debug!(capture_us, "补丁无变化且未到保活间隔，跳过");
        } else if let Some(messages) = messages {
            // 压缩已在采集任务里完成；这里只做带宽预算与入队。
            // 带宽兜底按**单拍总量**只判一次：补丁模式下 QoS
            // 闭环暂停，若一个窗口的补丁出码超过「有效码率 × 2」
            // 就回全帧——H.264 整帧在同样字节下至少是正常码流，
            // 继续发补丁只会更糟。
            let budget_kbps = rate
                .current()
                .bitrate_kbps
                .max(PATCH_MIN_BUDGET_KBPS)
                .saturating_mul(PATCH_BANDWIDTH_FACTOR)
                .min(PATCH_MAX_BUDGET_KBPS);
            if screen_mode.admit_patch_bytes(bytes, std::time::Instant::now(), budget_kbps) {
                let count = messages.len();
                // 整拍补丁**整批**进暂存区，而不是逐条 try 投递：
                // 队列满时不会留下「本批只发了一半」的中间态。
                //
                // 为什么不能像旧实现那样「投不进去就退出补丁模式」：
                // 画面队列只有 [`crate::outbound::SCREEN_QUEUE`] 两深，刚进补丁模式
                // 时排在前面的基准 IDR 还在写（真机 ~240 KB / 190+
                // ms），第一条必然投不进去；退出又强制一个 IDR，于是
                // 「进入 → 5 ms 后 abort → 再打 IDR」自激。
                if patch_staging.push_batch(messages, std::time::Instant::now()) {
                    debug!(
                        capture_us,
                        messages = count,
                        rects = rect_count,
                        bytes,
                        staged_bytes = patch_staging.bytes(),
                        "补丁已进暂存区"
                    );
                    // 队列通常有空位：立刻补投一次，不必等下一拍
                    // （否则每条补丁白等最多一个采集周期）。
                    let drained = drain_patch_staging(
                        patch_staging,
                        queues,
                        screen_mode,
                        screen_send_meter,
                    )?;
                    if drained < count {
                        debug!(
                            drained,
                            pending = count - drained,
                            "画面队列暂无空位，补丁留在暂存区等下一拍"
                        );
                    }
                } else {
                    // 暂存区都装不下 = 写侧已经连续一整段没消化。
                    // 这**才是**真的跟不上：退回全帧（必要时 IDR）。
                    warn!(
                        bytes,
                        staged_bytes = patch_staging.bytes(),
                        rects = rect_count,
                        "补丁暂存区已满，写侧持续跟不上，退出补丁模式"
                    );
                    let partial = patch_staging.partial();
                    exit_patch_mode(
                        screen_mode,
                        patch_staging,
                        force_encode,
                        last_changed_permille,
                        capture_tick,
                        next_capture_at,
                        PatchExitReason::StagingFull,
                    );
                    // 半批已发出：控制端合成缓冲缺块，必须一帧完整
                    // IDR。它与控制器自己的 `RequestKeyframe` 走
                    // **同一道去重闸门**（见 [`KEYFRAME_DEDUP_WINDOW`]）。
                    if partial
                        && !keyframe_request_is_redundant(
                            *force_keyframe,
                            idr_tracker.in_flight(),
                            idr_tracker.last_written_us(),
                            crate::clock::now_us(),
                        )
                    {
                        *force_keyframe = true;
                    }
                }
            } else {
                warn!(
                    bytes,
                    budget_kbps,
                    "补丁出码超过窗口预算，退出补丁模式"
                );
                exit_patch_mode(
                    screen_mode,
                    patch_staging,
                    force_encode,
                    last_changed_permille,
                    capture_tick,
                    next_capture_at,
                    PatchExitReason::Budget,
                );
            }
        } else {
            warn!(
                capture_us,
                messages = 0,
                rects = rect_count,
                "补丁无法装入单拍预算，退出补丁模式"
            );
            exit_patch_mode(
                screen_mode,
                patch_staging,
                force_encode,
                last_changed_permille,
                capture_tick,
                next_capture_at,
                PatchExitReason::Budget,
            );
        }
    }
    Ok(())
}

/// 处理控制器 `RequestKeyframe`：去重吸收重复请求，补丁模式下重设基准（留在补丁模式），
/// 否则置 `force_keyframe`。
///
/// 逻辑自 `run_controlled_inner` 的 `RequestKeyframe` 分支原样搬出（含日志字段）。
#[expect(
    clippy::too_many_arguments,
    reason = "关键帧请求要对照当前显示器/在途 IDR/补丁状态，并驱动补丁重设与采集节拍"
)]
pub(super) fn handle_keyframe_request(
    display: u32,
    display_id: u32,
    force_keyframe: &mut bool,
    idr_tracker: &IdrTracker,
    screen_mode: &mut PatchMode,
    patch_staging: &mut PatchStaging,
    force_encode: &mut bool,
    base_frame_sent: &AtomicBool,
    capture_tick: &mut CapturePacer,
    next_capture_at: &mut Instant,
) {
    // 控制器解码失败/丢弃了参考帧时的恢复请求。它要的就是一张整幅重编的
    // IDR：在补丁模式下这张 IDR 同时是**新的合法基准**，所以动作是
    // 「换基底、继续补丁」，**不是**退出补丁模式（见 [`rebase_patch_base`]
    // 与 [`PatchMode::begin_rebase`]：旧实现退出 + 10–20 s 冷却，把控制器
    // 侧的一次故障放大成整帧窗口，真机补丁占比因此从 28% 掉到 2%）。
    //
    // **同一个 IDR 不连打**（`display` 也必须匹配：请求别的显示器与当前
    // 参考链无关）：控制器侧一次丢帧事件会连发 2–4 次请求（实测间隔
    // 421–800 ms，见 [`KEYFRAME_DEDUP_WINDOW`]），而一张 IDR 从编码到
    // 写完要 190–281 ms、控制器解码还要 61 ms 均值 / 516 ms 峰值。已有
    // IDR 在途、或有待发的 IDR、或刚写出不到窗口，一律吸收——但**必须
    // 记一条日志**：现场看不到的话，「控制器一直在请求、画面却不动」
    // 与「请求被吞了」两种情况无法区分。
    if display != display_id {
        // `display` 会与 `tracing::display` 撞名（见 `SelectDisplay` 分支
        // 的同款处理），字段值改用一个别名。
        let requested = display;
        debug!(
            requested,
            current = display_id,
            "忽略非当前显示器的关键帧请求"
        );
    } else if keyframe_request_is_redundant(
        *force_keyframe,
        idr_tracker.in_flight(),
        idr_tracker.last_written_us(),
        crate::clock::now_us(),
    ) {
        let since_written_ms = {
            let last = idr_tracker.last_written_us();
            let now = crate::clock::now_us();
            if last == 0 {
                None
            } else {
                Some(now.saturating_sub(last) / 1000)
            }
        };
        info!(
            in_flight = idr_tracker.in_flight(),
            force_keyframe = *force_keyframe,
            since_written_ms = ?since_written_ms,
            window_ms = u64::try_from(KEYFRAME_DEDUP_WINDOW.as_millis()).unwrap_or(u64::MAX),
            "去重：已有 IDR 在途/待发或刚写出，吸收重复的关键帧请求"
        );
    } else if screen_mode.is_patches() {
        // 补丁模式：发一张 IDR 当**新基准**，然后留在补丁模式。
        if rebase_patch_base(
            screen_mode,
            patch_staging,
            force_keyframe,
            force_encode,
            base_frame_sent,
            capture_tick,
            next_capture_at,
        ) {
            info!("补丁模式下收到关键帧请求：发一张 IDR 重建基准并留在补丁模式");
        } else {
            // 已经在等基准帧（进入或上一次重设）：那张本来就是 IDR。
            debug!("已在等待基准帧，关键帧请求由在途 IDR 满足");
        }
    } else {
        *force_keyframe = true;
    }
}

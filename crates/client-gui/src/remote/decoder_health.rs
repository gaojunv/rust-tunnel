//! 解码器健康表：DXVA 硬件解码失败后的进程级降级与候选回退（纯逻辑 + 单测）。
//!
//! # 为什么需要它
//!
//! Windows 控制器默认用 Media Foundation + DXVA 硬件解码（[`super::win_video`]）。真机上
//! DXVA 初始化可能失败（驱动/适配器不兼容、被其他进程占满等），此时 win-video 的 `Auto`
//! 会**静默回退**系统内存软件解码并照常返回成功——下一次控制器重建解码器时又会重新尝试
//! DXVA、再付出一次初始化/回读失败代价；若 DXVA 半坏（能初始化但解码报错），控制器会陷入
//! 「重建 → 配置 → 解码失败 → 再重建」的循环。本表把这些健康信号记下来，在冷却期内让下一次
//! `configure` 直接请求软件解码（跳过注定失败的 DXVA 尝试），冷却期结束后自动回到默认
//! `Auto` 重试——即「全部失败再回到原默认」。
//!
//! # 决策（纯逻辑，时间戳由调用方注入，便于单测）
//!
//! - 正常首选 [`DecodeBackend::Dxva`]：传给 win-video 的是 `Auto`，适配器候选排序
//!   （独显优先 → 其他 GPU → 软件兜底，`RUST_TUNNEL_DXVA_VENDOR` 覆盖）由 win-video 内部完成。
//! - 以下信号把 DXVA 记为降级（冷却期 [`DEGRADE_COOLDOWN`]）：
//!   1. 工厂 `create()` 在 [`REBUILD_WINDOW`] 内被调用 ≥ [`REBUILD_THRESHOLD`] 次：控制器在
//!      创建、配置、解码任意一步失败后都会丢弃实例并重建，密集重建即为反复失败；
//!   2. `configure()` 以 `Auto` 请求失败，或返回成功但实际 `path()` 落到软件解码
//!      （win-video 的静默回退）；
//!   3. `Dxva` 解码器在 [`DECODE_ERROR_WINDOW`] 内解码报错 ≥ [`DECODE_ERROR_THRESHOLD`] 次。
//! - 降级期间 `preferred_backend` 返回 [`DecodeBackend::Software`]（`configure` 直接以
//!   `Software` 创建，不再碰 DXVA）；冷却期结束后的第一次查询自动清除降级并报告「已恢复」。
//! - 若软件解码也配置失败：立刻清空降级表，下一次回到默认候选（DXVA 优先）。
//!
//! # 适配器级跳过的现状
//!
//! win-video 的 `decode::dxva::create_device()` 自行枚举并排序适配器，**没有**「排除某适配器 /
//! 传入候选列表」的入参；本 crate 不能越界改 win-video，故当前物理上只能做到**后端粒度**
//! （DXVA ↔ 软件）降级。适配器粒度（GPU 独显 → 其他 GPU → 软件）的排序与跳过已按既有策略
//! 实现为 [`rank_decode_candidates`]，目前用于降级日志里列出「剩余候选」供现场判断；待
//! win-video 提供排除/指定适配器的接口后，同一函数即可直接产出候选顺序，无需重写策略。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use rust_tunnel_win_video::codec::CodecKind;
use rust_tunnel_win_video::d3d11::VENDOR_INTEL;

/// 判定「短时间内反复重建」的时间窗。
const REBUILD_WINDOW: Duration = Duration::from_secs(10);
/// 时间窗内 `create()` 次数达到该值即把 DXVA 记为降级。
const REBUILD_THRESHOLD: usize = 3;
/// 降级冷却期：到期后自动回到默认候选重新尝试 DXVA。
const DEGRADE_COOLDOWN: Duration = Duration::from_secs(60);
/// 判定「DXVA 解码连续报错」的时间窗。
const DECODE_ERROR_WINDOW: Duration = Duration::from_secs(10);
/// 时间窗内 DXVA 解码报错达到该值即把 DXVA 记为降级。
const DECODE_ERROR_THRESHOLD: usize = 2;

/// 控制器侧解码后端（本轮 `configure` 请求的候选）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DecodeBackend {
    /// 默认：把 `H264HardwarePreference::Auto` 交给 win-video（DXVA 优先、失败内部回退软件）。
    #[default]
    Dxva,
    /// 明确请求 `H264HardwarePreference::Software`（降级期间跳过 DXVA 初始化）。
    Software,
}

/// 解码器实际走到的数据通路（来自 [`rust_tunnel_win_video::decode::MfVideoDecoder::path`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObservedPath {
    /// 实际走了 DXVA/D3D11 硬件解码（附适配器名，win-video 未必总能给出）。
    Dxva(Option<String>),
    /// 实际走了系统内存软件解码。
    Software,
}

/// 健康表产生的事件（调用方负责打 info/warn 日志；日志字段全部内联，GUI 日志层会丢 tracing 字段）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HealthEvent {
    /// DXVA 被降级：下一次 `configure` 直接走软件解码，冷却期后重试。
    DxvaDegraded {
        /// 触发降级的原因（可直接进日志的完整中文描述）。
        reason: String,
        /// 最近一次观测到的 DXVA 适配器名（未知为 `None`）。
        adapter: Option<String>,
    },
    /// 降级期间软件解码也配置失败：清空降级表，回到默认候选（DXVA 优先）。
    ResetToDefault {
        /// 软件解码配置失败的错误文本。
        error: String,
    },
}

impl DecodeBackend {
    /// 日志/原因里的中文短名。
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Dxva => "DXVA",
            Self::Software => "软件解码",
        }
    }
}

/// 单个 codec 的健康状态（锁内）。
#[derive(Debug, Default)]
struct CodecHealth {
    /// 降级信息：`(冷却截止时刻, 原因, 触发降级时的适配器名)`。
    degraded: Option<(Instant, String, Option<String>)>,
    /// 最近一次 DXVA 成功时观测到的适配器名（用于降级归因与日志）。
    adapter: Option<String>,
    /// 最近的 `factory.create()` 时刻（滑动窗口内的密集重建信号）。
    creates: VecDeque<Instant>,
    /// 最近的 DXVA 解码报错时刻。
    decode_errors: VecDeque<Instant>,
}

impl CodecHealth {
    /// 清掉过期的降级记录；返回是否刚刚解除（冷却期结束）。
    fn expire(&mut self, now: Instant) -> bool {
        match &self.degraded {
            Some((until, ..)) if now >= *until => {
                self.degraded = None;
                true
            }
            _ => false,
        }
    }

    /// 移除滑动窗口之外的旧时刻。
    fn prune(queue: &mut VecDeque<Instant>, now: Instant, window: Duration) {
        while let Some(&front) = queue.front() {
            if now.saturating_duration_since(front) > window {
                let _ = queue.pop_front();
            } else {
                break;
            }
        }
    }

    /// 标记 DXVA 降级；已在降级中或冷却期尚未结束时返回 `false`（不重复产事件）。
    fn degrade(&mut self, now: Instant, reason: String) -> bool {
        let was_active = matches!(&self.degraded, Some((until, ..)) if now < *until);
        if was_active {
            return false;
        }
        let adapter = self.adapter.clone();
        self.degraded = Some((now + DEGRADE_COOLDOWN, reason, adapter));
        true
    }

    /// 观测到真实 DXVA 通路时的状态更新（记录适配器、清除降级）。
    fn note_dxva_ready(&mut self, adapter: Option<String>) {
        if adapter.is_some() {
            self.adapter = adapter;
        }
        self.degraded = None;
        self.decode_errors.clear();
    }
}

/// 进程级（或测试独立构造的）解码器健康表。
#[derive(Debug)]
pub struct DecoderHealth {
    /// 两个 codec 各自一份状态（H.264 / H.265 独立降级，互不牵连）。
    slots: Mutex<[CodecHealth; 2]>,
}

impl DecoderHealth {
    /// 空健康表（全部为默认候选 `Dxva`）。
    #[must_use]
    pub fn new() -> Self {
        Self {
            slots: Mutex::new([CodecHealth::default(), CodecHealth::default()]),
        }
    }

    /// 进程级共享健康表（所有解码器工厂共用，跨会话保留降级结论）。
    #[must_use]
    pub fn global() -> Arc<Self> {
        static GLOBAL: OnceLock<Arc<DecoderHealth>> = OnceLock::new();
        Arc::clone(GLOBAL.get_or_init(|| Arc::new(Self::new())))
    }

    /// 取某个 codec 的状态槽。
    fn with_slot<R>(&self, codec: CodecKind, f: impl FnOnce(&mut CodecHealth) -> R) -> R {
        let index = match codec {
            CodecKind::H264 => 0,
            CodecKind::H265 => 1,
        };
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        f(&mut slots[index])
    }

    /// 本轮 `configure` 应请求的后端，以及是否刚从冷却期恢复（用于打一条恢复日志）。
    ///
    /// 冷却期结束后自动清降级：默认候选（DXVA 优先）重新生效。
    #[must_use]
    pub fn preferred_backend(&self, codec: CodecKind, now: Instant) -> (DecodeBackend, bool) {
        self.with_slot(codec, |slot| {
            let recovered = slot.expire(now);
            let backend = if slot.degraded.is_some() {
                DecodeBackend::Software
            } else {
                DecodeBackend::Dxva
            };
            (backend, recovered)
        })
    }

    /// 记录一次 `factory.create()`；窗口内密集重建达到阈值时把 DXVA 记为降级。
    #[must_use]
    pub fn record_create(&self, codec: CodecKind, now: Instant) -> Option<HealthEvent> {
        self.with_slot(codec, |slot| {
            let _ = slot.expire(now);
            CodecHealth::prune(&mut slot.creates, now, REBUILD_WINDOW);
            slot.creates.push_back(now);
            if slot.degraded.is_some() || slot.creates.len() < REBUILD_THRESHOLD {
                return None;
            }
            let reason = format!(
                "解码器在 {} 秒内被重建 {} 次（配置/解码反复失败）",
                REBUILD_WINDOW.as_secs(),
                slot.creates.len()
            );
            let adapter = slot.adapter.clone();
            if !slot.degrade(now, reason.clone()) {
                return None;
            }
            Some(HealthEvent::DxvaDegraded { reason, adapter })
        })
    }

    /// 记录一次 `configure()` 失败（`requested` 是本次实际请求的后端）。
    ///
    /// - 请求 `Dxva` 却失败 → DXVA 记为降级；
    /// - 请求 `Software`（已在降级中）仍失败 → 清空降级表回到默认候选。
    #[must_use]
    pub fn record_configure_failure(
        &self,
        codec: CodecKind,
        now: Instant,
        requested: DecodeBackend,
        error: &str,
    ) -> Option<HealthEvent> {
        self.with_slot(codec, |slot| {
            let _ = slot.expire(now);
            match requested {
                DecodeBackend::Dxva => {
                    let reason = format!("{} 配置失败：{error}", DecodeBackend::Dxva.label());
                    let adapter = slot.adapter.clone();
                    slot.degrade(now, reason.clone())
                        .then_some(HealthEvent::DxvaDegraded { reason, adapter })
                }
                DecodeBackend::Software => {
                    slot.degraded = None;
                    Some(HealthEvent::ResetToDefault {
                        error: error.to_owned(),
                    })
                }
            }
        })
    }

    /// 记录一次 `configure()` 成功及实际数据通路。
    ///
    /// `requested == Dxva` 却观测到 [`ObservedPath::Software`] 视为 DXVA 不可用（win-video 在
    /// `Auto` 下静默回退软件）→ 把 DXVA 记为降级；`requested == Software` 时观测到软件是预期
    /// 结果，不动健康表。
    #[must_use]
    pub fn record_configure_success(
        &self,
        codec: CodecKind,
        now: Instant,
        requested: DecodeBackend,
        actual: &ObservedPath,
    ) -> Option<HealthEvent> {
        self.with_slot(codec, |slot| match actual {
            ObservedPath::Dxva(adapter) => {
                slot.note_dxva_ready(adapter.clone());
                None
            }
            ObservedPath::Software => {
                if requested == DecodeBackend::Software {
                    return None;
                }
                let reason = "请求 DXVA（Auto）但实际回退到软件解码（DXVA 初始化失败）".to_owned();
                let adapter = slot.adapter.clone();
                slot.degrade(now, reason.clone())
                    .then_some(HealthEvent::DxvaDegraded { reason, adapter })
            }
        })
    }

    /// 记录一次解码报错；归因到 DXVA 且窗口内达到阈值时把 DXVA 记为降级。
    ///
    /// 控制器遇到解码错误会丢弃解码器并在下一个关键帧重建，因此解码错误也会同时体现在
    /// [`Self::record_create`] 的重建频次里；这里保留显式信号，让降级不必等重建次数凑满。
    #[must_use]
    pub fn record_decode_failure(
        &self,
        codec: CodecKind,
        now: Instant,
        backend: DecodeBackend,
    ) -> Option<HealthEvent> {
        self.with_slot(codec, |slot| {
            let _ = slot.expire(now);
            if backend != DecodeBackend::Dxva {
                return None;
            }
            CodecHealth::prune(&mut slot.decode_errors, now, DECODE_ERROR_WINDOW);
            slot.decode_errors.push_back(now);
            if slot.degraded.is_some() || slot.decode_errors.len() < DECODE_ERROR_THRESHOLD {
                return None;
            }
            let reason = format!(
                "DXVA 解码器在 {} 秒内报错 {} 次",
                DECODE_ERROR_WINDOW.as_secs(),
                slot.decode_errors.len()
            );
            let adapter = slot.adapter.clone();
            slot.degrade(now, reason.clone())
                .then_some(HealthEvent::DxvaDegraded { reason, adapter })
        })
    }

    /// 当前健康状态快照（诊断/单测；会先清理过期的降级记录）。
    #[must_use]
    pub fn snapshot(&self, codec: CodecKind, now: Instant) -> CodecHealthSnapshot {
        self.with_slot(codec, |slot| {
            let _ = slot.expire(now);
            let degraded_reason = slot.degraded.as_ref().map(|(_, reason, _)| reason.clone());
            CodecHealthSnapshot {
                preferred: if slot.degraded.is_some() {
                    DecodeBackend::Software
                } else {
                    DecodeBackend::Dxva
                },
                degraded_reason,
            }
        })
    }
}

impl Default for DecoderHealth {
    fn default() -> Self {
        Self::new()
    }
}

/// [`DecoderHealth::snapshot`] 的只读快照（当前首选后端与降级原因）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodecHealthSnapshot {
    /// 当前首选后端。
    pub preferred: DecodeBackend,
    /// 降级原因（未降级为 `None`）。
    pub degraded_reason: Option<String>,
}

/// 适配器候选（与 win-video 的 `d3d11::AdapterInfo` 字段对应，纯数据便于单测）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterCandidate {
    /// DXGI 枚举序号。
    pub index: u32,
    /// 适配器名称（降级表按它匹配排除）。
    pub name: String,
    /// PCI 厂商 ID。
    pub vendor_id: u32,
    /// 专用显存字节数。
    pub dedicated_video_memory: u64,
    /// 是否软件适配器（WARP，不参与硬件候选）。
    pub software: bool,
}

/// 一次解码尝试的候选（硬件适配器或软件兜底）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeCandidate {
    /// 硬件解码候选（DXVA/D3D11 绑定到该适配器）。
    Hardware(AdapterCandidate),
    /// 系统内存软件解码兜底（永远排在最后）。
    Software,
}

/// 按既有策略给解码候选排序，并跳过 `degraded_adapters` 中列出的适配器。
///
/// 排序与 win-video `decode::dxva::create_device` 一致：**非 Intel 适配器（独显）优先**、
/// 同档按专用显存从大到小；Intel 核显垫底；软件适配器（WARP）不进入硬件候选；最后追加
/// [`DecodeCandidate::Software`] 作为兜底。`degraded_adapters` 按适配器名精确匹配排除。
#[must_use]
pub fn rank_decode_candidates(
    adapters: &[AdapterCandidate],
    degraded_adapters: &[String],
) -> Vec<DecodeCandidate> {
    let mut hardware: Vec<&AdapterCandidate> = adapters
        .iter()
        .filter(|adapter| !adapter.software && !degraded_adapters.contains(&adapter.name))
        .collect();
    hardware.sort_by_key(|adapter| {
        (
            adapter.vendor_id == VENDOR_INTEL,
            std::cmp::Reverse(adapter.dedicated_video_memory),
            adapter.index,
        )
    });
    let mut candidates: Vec<DecodeCandidate> = hardware
        .into_iter()
        .cloned()
        .map(DecodeCandidate::Hardware)
        .collect();
    candidates.push(DecodeCandidate::Software);
    candidates
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    /// 基准时刻 + `secs` 秒。
    fn at(base: Instant, secs: f64) -> Instant {
        base + Duration::from_secs_f64(secs)
    }

    /// 正常路径：默认 DXVA；真实 DXVA 成功后不会降级。
    #[test]
    fn default_prefers_dxva() {
        let health = DecoderHealth::new();
        let t0 = Instant::now();
        assert_eq!(
            health.preferred_backend(CodecKind::H264, t0),
            (DecodeBackend::Dxva, false)
        );
        assert_eq!(
            health.record_configure_success(
                CodecKind::H264,
                t0,
                DecodeBackend::Dxva,
                &ObservedPath::Dxva(Some("NVIDIA GeForce RTX 4070".to_owned())),
            ),
            None
        );
        let snap = health.snapshot(CodecKind::H264, t0);
        assert_eq!(snap.preferred, DecodeBackend::Dxva);
        assert!(snap.degraded_reason.is_none());
    }

    /// 请求 Auto 却落到软件通路（DXVA 静默回退）→ 立刻降级 DXVA，冷却期内首选软件。
    #[test]
    fn silent_software_fallback_degrades_dxva() {
        let health = DecoderHealth::new();
        let t0 = Instant::now();
        let event = health
            .record_configure_success(
                CodecKind::H264,
                t0,
                DecodeBackend::Dxva,
                &ObservedPath::Software,
            )
            .unwrap();
        assert!(matches!(event, HealthEvent::DxvaDegraded { .. }));
        assert_eq!(
            health.preferred_backend(CodecKind::H264, at(t0, 1.0)),
            (DecodeBackend::Software, false)
        );
        // 降级中再次「请求软件、得到软件」是预期结果，不重复产事件、不延长冷却。
        assert_eq!(
            health.record_configure_success(
                CodecKind::H264,
                at(t0, 2.0),
                DecodeBackend::Software,
                &ObservedPath::Software,
            ),
            None
        );
        // H.265 独立降级，不受 H.264 影响。
        assert_eq!(
            health.preferred_backend(CodecKind::H265, at(t0, 2.0)),
            (DecodeBackend::Dxva, false)
        );
    }

    /// 冷却期（60 秒）结束后自动回到默认 DXVA 并报告「已恢复」；恢复后再次成功即清掉原因。
    #[test]
    fn degrade_expires_after_cooldown() {
        let health = DecoderHealth::new();
        let t0 = Instant::now();
        health
            .record_configure_success(
                CodecKind::H264,
                t0,
                DecodeBackend::Dxva,
                &ObservedPath::Software,
            )
            .unwrap();
        assert_eq!(
            health.preferred_backend(CodecKind::H264, at(t0, 59.9)),
            (DecodeBackend::Software, false)
        );
        assert_eq!(
            health.preferred_backend(CodecKind::H264, at(t0, 60.0)),
            (DecodeBackend::Dxva, true)
        );
        // 恢复后再查不会重复报「已恢复」。
        assert_eq!(
            health.preferred_backend(CodecKind::H264, at(t0, 61.0)),
            (DecodeBackend::Dxva, false)
        );
        // 若恢复后 DXVA 又静默回退软件，可再次降级。
        let again = health.record_configure_success(
            CodecKind::H264,
            at(t0, 62.0),
            DecodeBackend::Dxva,
            &ObservedPath::Software,
        );
        assert!(matches!(again, Some(HealthEvent::DxvaDegraded { .. })));
    }

    /// 降级期间软件解码也配置失败：清空降级表，下一次回到默认 DXVA（全部失败回到原默认）。
    #[test]
    fn software_failure_resets_to_default() {
        let health = DecoderHealth::new();
        let t0 = Instant::now();
        health
            .record_configure_success(
                CodecKind::H264,
                t0,
                DecodeBackend::Dxva,
                &ObservedPath::Software,
            )
            .unwrap();
        assert_eq!(
            health.preferred_backend(CodecKind::H264, at(t0, 1.0)).0,
            DecodeBackend::Software
        );
        let event = health
            .record_configure_failure(
                CodecKind::H264,
                at(t0, 1.0),
                DecodeBackend::Software,
                "software mft failed",
            )
            .unwrap();
        assert!(matches!(event, HealthEvent::ResetToDefault { .. }));
        assert_eq!(
            health.preferred_backend(CodecKind::H264, at(t0, 1.1)),
            (DecodeBackend::Dxva, false)
        );
        assert!(health
            .snapshot(CodecKind::H264, at(t0, 1.1))
            .degraded_reason
            .is_none());
    }

    /// 请求 Auto 的配置失败 → 降级 DXVA。
    #[test]
    fn configure_failure_degrades_dxva() {
        let health = DecoderHealth::new();
        let t0 = Instant::now();
        let event = health
            .record_configure_failure(CodecKind::H265, t0, DecodeBackend::Dxva, "mft init failed")
            .unwrap();
        match event {
            HealthEvent::DxvaDegraded { reason, .. } => {
                assert!(
                    reason.contains("mft init failed"),
                    "原因应包含原始错误：{reason}"
                );
            }
            other => panic!("期望 DxvaDegraded，实际 {other:?}"),
        }
        assert_eq!(
            health.preferred_backend(CodecKind::H265, at(t0, 1.0)).0,
            DecodeBackend::Software
        );
    }

    /// 10 秒窗口内重建 3 次才降级；间隔拉长到 10 秒外则不计入同一窗口。
    #[test]
    fn repeated_rebuilds_degrade_after_threshold() {
        let health = DecoderHealth::new();
        let t0 = Instant::now();
        assert_eq!(health.record_create(CodecKind::H264, at(t0, 0.0)), None);
        assert_eq!(health.record_create(CodecKind::H264, at(t0, 1.0)), None);
        let event = health.record_create(CodecKind::H264, at(t0, 2.0)).unwrap();
        assert!(matches!(event, HealthEvent::DxvaDegraded { .. }));
        // 已降级后继续重建不再重复产事件（避免日志刷屏）。
        assert_eq!(health.record_create(CodecKind::H264, at(t0, 3.0)), None);
        assert_eq!(
            health.preferred_backend(CodecKind::H264, at(t0, 3.0)).0,
            DecodeBackend::Software
        );

        // 独立健康表：三次 create 跨度超过 10 秒 → 窗口滑出，不降级。
        let spaced = DecoderHealth::new();
        assert_eq!(spaced.record_create(CodecKind::H264, at(t0, 0.0)), None);
        assert_eq!(spaced.record_create(CodecKind::H264, at(t0, 6.0)), None);
        assert_eq!(spaced.record_create(CodecKind::H264, at(t0, 12.0)), None);
        assert_eq!(
            spaced.preferred_backend(CodecKind::H264, at(t0, 12.0)).0,
            DecodeBackend::Dxva
        );
    }

    /// DXVA 解码 10 秒内报错 2 次 → 降级；软件通路报错不计入 DXVA 降级。
    #[test]
    fn decode_failures_degrade_dxva() {
        let health = DecoderHealth::new();
        let t0 = Instant::now();
        assert_eq!(
            health.record_decode_failure(CodecKind::H264, t0, DecodeBackend::Software),
            None
        );
        assert_eq!(
            health.record_decode_failure(CodecKind::H264, at(t0, 1.0), DecodeBackend::Dxva),
            None
        );
        let event = health
            .record_decode_failure(CodecKind::H264, at(t0, 2.0), DecodeBackend::Dxva)
            .unwrap();
        assert!(matches!(event, HealthEvent::DxvaDegraded { .. }));
        assert_eq!(
            health.preferred_backend(CodecKind::H264, at(t0, 2.0)).0,
            DecodeBackend::Software
        );
    }

    /// 降级记录会带上最近一次观测到的适配器名，便于日志定位。
    #[test]
    fn degrade_event_carries_last_adapter() {
        let health = DecoderHealth::new();
        let t0 = Instant::now();
        assert_eq!(
            health.record_configure_success(
                CodecKind::H264,
                t0,
                DecodeBackend::Dxva,
                &ObservedPath::Dxva(Some("AMD Radeon RX 7900".to_owned())),
            ),
            None
        );
        let event = health
            .record_configure_success(
                CodecKind::H264,
                at(t0, 1.0),
                DecodeBackend::Dxva,
                &ObservedPath::Software,
            )
            .unwrap();
        match event {
            HealthEvent::DxvaDegraded { adapter, .. } => {
                assert_eq!(adapter.as_deref(), Some("AMD Radeon RX 7900"));
            }
            other => panic!("期望 DxvaDegraded，实际 {other:?}"),
        }
        assert_eq!(
            health.snapshot(CodecKind::H264, at(t0, 1.0)).preferred,
            DecodeBackend::Software
        );
    }

    /// 候选排序：非 Intel 独显优先、同档显存大在前、Intel 垫底；WARP 不进硬件候选；
    /// 降级适配器被跳过；软件兜底永远在最后（即使硬件全部降级）。
    #[test]
    fn candidate_ranking_skips_degraded_and_puts_software_last() {
        let adapters = vec![
            AdapterCandidate {
                index: 0,
                name: "Intel UHD 770".to_owned(),
                vendor_id: VENDOR_INTEL,
                dedicated_video_memory: 128 << 20,
                software: false,
            },
            AdapterCandidate {
                index: 1,
                name: "NVIDIA RTX 4070".to_owned(),
                vendor_id: rust_tunnel_win_video::d3d11::VENDOR_NVIDIA,
                dedicated_video_memory: 12 << 30,
                software: false,
            },
            AdapterCandidate {
                index: 2,
                name: "Microsoft Basic Render Driver".to_owned(),
                vendor_id: 0x1414,
                dedicated_video_memory: 0,
                software: true,
            },
            AdapterCandidate {
                index: 3,
                name: "AMD RX 6600".to_owned(),
                vendor_id: rust_tunnel_win_video::d3d11::VENDOR_AMD,
                dedicated_video_memory: 8 << 30,
                software: false,
            },
        ];
        let order: Vec<String> = rank_decode_candidates(&adapters, &[])
            .into_iter()
            .map(|candidate| match candidate {
                DecodeCandidate::Hardware(adapter) => adapter.name,
                DecodeCandidate::Software => "software".to_owned(),
            })
            .collect();
        assert_eq!(
            order,
            vec![
                "NVIDIA RTX 4070",
                "AMD RX 6600",
                "Intel UHD 770",
                "software",
            ]
        );

        // 跳过降级的独显 → 下一候选（AMD）顶上，软件仍垫底。
        let degraded = vec!["NVIDIA RTX 4070".to_owned()];
        let order: Vec<String> = rank_decode_candidates(&adapters, &degraded)
            .into_iter()
            .map(|candidate| match candidate {
                DecodeCandidate::Hardware(adapter) => adapter.name,
                DecodeCandidate::Software => "software".to_owned(),
            })
            .collect();
        assert_eq!(order, vec!["AMD RX 6600", "Intel UHD 770", "software"]);

        // 硬件全部降级 → 只剩软件兜底。
        let all_degraded: Vec<String> = adapters
            .iter()
            .filter(|adapter| !adapter.software)
            .map(|adapter| adapter.name.clone())
            .collect();
        assert_eq!(
            rank_decode_candidates(&adapters, &all_degraded),
            vec![DecodeCandidate::Software]
        );
    }
}

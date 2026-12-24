//! Windows 远程控制数据面的硬件加速层。
//!
//! 本 crate 只做两件与平台强绑定的事：
//!
//! 1. **采集**：`Windows.Graphics.Capture`（WGC）优先，失败回退 DXGI Desktop
//!    Duplication；两者都不可用时由调用方回退到既有的 GDI `BitBlt`（安全桌面/
//!    Windows 登录界面只有 BitBlt 能用）。
//! 2. **编码**：NVENC **H.264 / H.265**（默认 4:2:0 NV12；可选 8-bit 4:4:4 —— H.264 High
//!    4:4:4 Predictive / HEVC Format Range Extensions，见 [`nvenc::EncoderConfig::four_four_four`]），
//!    运行期加载 `nvEncodeAPI64.dll`；无 NVIDIA 时可用 Media Foundation 硬件 H.264/H.265 编码 MFT。
//!
//! 它**不依赖** `rust-tunnel-remote`，也不定义会话协议；`client-gui` 把这里的
//! [`NvencEncoder`](nvenc::NvencEncoder) 与采集源适配成 remote 的编码/采集 trait。
//!
//! # 色度格式（4:2:0 默认 / 可选 4:4:4）
//!
//! 默认 H.264 High 与 H.265 Main 都是 8-bit 4:2:0（输入 BGRA/RGBA，驱动内部转 NV12，
//! 颜色按 BT.709 limited range 打 VUI 标签；`CodecKind` 只区分码流语法）。
//!
//! `EncoderConfig::four_four_four = true` 时改用 8-bit 4:4:4 profile（HEVC Format Range
//! Extensions / H.264 High 4:4:4 Predictive）：输入仍可是 BGRA/RGBA，驱动内部转 YUV 4:4:4
//! （实测 NVENC 13.1 接受 `ARGB`/`ABGR` 输入）。**解码侧**：HEVC 4:4:4 由 Windows
//! `HEVCVideoExtension` MFT 解出 AYUV（`STREAM_CHANGE` 后唯一可用输出），本 crate 的
//! [`decode::MfVideoDecoder`] 自动转成 RGBA；H.264 High 4:4:4 暂无系统 MFT 可解，控制器
//! 不应声明支持。
//!
//! # 编译面
//!
//! 非 Windows 平台只编译一个空壳（`cargo test` / CI 的 macOS、Linux 任务不受
//! 影响）。所有真实实现都在 `#[cfg(windows)]` 下。

#![cfg_attr(
    not(windows),
    allow(
        unused_crate_dependencies,
        reason = "Windows-only crate：非 Windows 平台没有依赖使用点"
    )
)]

#[cfg(windows)]
pub mod capture;
/// 编码标准（H.264 / H.265），不依赖 Windows API。
pub mod codec;
#[cfg(windows)]
mod copy_pool;
#[cfg(windows)]
pub mod d3d11;
#[cfg(windows)]
pub mod decode;
#[cfg(windows)]
pub mod mft_encoder;
#[cfg(windows)]
pub mod nvenc;
/// 纯像素工具（BGRA→RGBA、盒式下采样），不依赖 Windows API。
#[cfg(windows)]
pub mod pixels;
#[cfg(windows)]
pub mod probe;
/// GPU 纹理缩放（BGRA → BGRA，VideoProcessor），供 NVENC 零拷贝直通缩放使用。
#[cfg(windows)]
pub mod scale;

/// 逐像素大循环按行并行时的 worker 数（1 = 单线程）。
///
/// 规则：
/// - 输出像素少于 512×512（约 0.26 M，覆盖 480p 以下）时单线程；
/// - 否则取 `available_parallelism().min(4)`；
/// - 再按 `rows` 收敛，保证每个 worker 至少约 64 行（或行对），避免为几行
///   去 spawn 线程。
#[cfg(windows)]
pub(crate) fn worker_count(pixels: usize, rows: usize) -> usize {
    /// 低于该像素数不值得起线程。
    const PARALLEL_MIN_PIXELS: usize = 512 * 512;
    /// 最多 4 个 worker：编码/解码任务本身已在线程池线程上，再多会与主循环抢核。
    const MAX_WORKERS: usize = 4;
    /// 每个 worker 至少处理的输出行（行对）数。
    const MIN_ROWS_PER_WORKER: usize = 64;

    if pixels < PARALLEL_MIN_PIXELS {
        return 1;
    }
    let cpus = std::thread::available_parallelism()
        .map_or(1, std::num::NonZero::get)
        .min(MAX_WORKERS);
    cpus.min((rows / MIN_ROWS_PER_WORKER).max(1))
}

/// 桌面文字编码的 **QP 上限**（画质地板），H.264 4:2:0 的取值范围 `0..=51`。
///
/// 20 ≈ H.264 的「视觉近无损」区间：文字笔画、1 像素表格线都能保住；22 已能看出边缘
/// 略软，26 在 4K 文本上明显发虚，30 以上出现成块的量化痕迹。**这是画质的下限**——
/// 编码器可以为了守住它临时超出目标码率（单帧上限仍由 VBV 约束），这正是 RDP
/// RemoteFX/Parsec 一类实现的做法：按 QP 保证质量，码率只当预算。
pub(crate) const MAX_QP: u32 = 20;

/// QP 上限的环境变量覆盖名（真机 A/B 用，改完重启 GUI 即可，不需要重新编译）。
pub(crate) const MAX_QP_ENV: &str = "RUST_TUNNEL_MAX_QP";

/// 本次进程使用的 QP 上限（见 [`MAX_QP`]）。
pub(crate) fn max_qp() -> u32 {
    parse_max_qp(std::env::var(MAX_QP_ENV).ok().as_deref())
}

/// 解析 QP 上限：缺省/非法/越界（`1..=51` 之外）一律回落到 [`MAX_QP`]。
pub(crate) fn parse_max_qp(raw: Option<&str>) -> u32 {
    raw.and_then(|value| value.trim().parse::<u32>().ok())
        .filter(|qp| (1..=51).contains(qp))
        .unwrap_or(MAX_QP)
}

/// NVENC 两遍编码（四分之一分辨率）开关的环境变量名：设 `0`/`off` 强制关闭，设 `1`/`on`
/// 强制开启（跳过下面的像素吞吐预算），不设则按预算自动决定。
pub(crate) const NVENC_MULTIPASS_ENV: &str = "RUST_TUNNEL_NVENC_MULTIPASS";

/// 两遍编码默认开启的像素吞吐上限：1080p30 等效（像素/秒）。
///
/// 两遍（四分之一分辨率第一遍分析 + 第二遍编码）显著抬高 NVENC 的 Video Encode 引擎占用，
/// 而它的收益（桌面文本的比特分配）在低吞吐时最明显。默认只在 `fps × 宽 × 高` 不超过
/// 1080p30 时启用：1080p30 及以下保持现状；1080p60 档（高清）、2K60 与 4K 各档改为单遍，
/// GPU 编码占用大致减半。需要强制时用 [`NVENC_MULTIPASS_ENV`]。
pub(crate) const MULTIPASS_MAX_PIXELS_PER_SEC: u64 = 1920 * 1080 * 30;

/// 解析 [`NVENC_MULTIPASS_ENV`]：`Some(true)` 强制开、`Some(false)` 强制关、`None` = 未设置
/// 或无法识别（走自动预算）。
pub(crate) fn parse_multipass_override(raw: Option<&str>) -> Option<bool> {
    let value = raw?.trim();
    if value.is_empty() {
        return None;
    }
    if value == "0" || value.eq_ignore_ascii_case("off") || value.eq_ignore_ascii_case("false") {
        Some(false)
    } else if value == "1" || value.eq_ignore_ascii_case("on") || value.eq_ignore_ascii_case("true")
    {
        Some(true)
    } else {
        None
    }
}

/// 按像素吞吐预算决定是否启用两遍编码（不含环境变量覆盖）：不超过
/// [`MULTIPASS_MAX_PIXELS_PER_SEC`] 才启用。
pub(crate) fn multipass_by_budget(fps: u32, width: u32, height: u32) -> bool {
    let pixels_per_sec = u64::from(fps.max(1)) * u64::from(width) * u64::from(height);
    pixels_per_sec <= MULTIPASS_MAX_PIXELS_PER_SEC
}

/// 本次进程/本次编码器创建是否启用 NVENC 四分之一分辨率两遍编码。
///
/// 环境变量未设置时按像素吞吐预算自动决定（见 [`multipass_by_budget`]）。
pub(crate) fn nvenc_multipass_enabled(fps: u32, width: u32, height: u32) -> bool {
    parse_multipass_override(std::env::var(NVENC_MULTIPASS_ENV).ok().as_deref())
        .unwrap_or_else(|| multipass_by_budget(fps, width, height))
}

/// 本 crate 的错误类型。
#[cfg(windows)]
#[derive(Debug, thiserror::Error)]
pub enum WinVideoError {
    /// NVENC 驱动/API 错误。
    #[error("NVENC: {0}")]
    Nvenc(String),
    /// 屏幕采集错误。
    #[error("采集: {0}")]
    Capture(String),
    /// 采集源持续收不到新帧（显示器被关闭/拔掉、捕获会话失效）。
    ///
    /// 与普通 [`WinVideoError::Capture`] 的区别在于**可恢复**：调用方应丢弃当前
    /// 采集源（下次采集重新打开），期间可复用上一帧；绝不能据此永久禁用 GPU 路径。
    #[error("采集停滞: {0}")]
    DisplayStalled(String),
    /// 配置/参数错误（不是驱动或系统调用失败）。
    #[error("配置: {0}")]
    Config(String),
    /// H.264 解码错误（Media Foundation 的 HRESULT 或码流格式问题）。
    #[error("解码: {0}")]
    Decode(String),
    /// H.264 编码错误（Media Foundation 的 HRESULT 或码流格式问题）。
    #[error("编码: {0}")]
    Encode(String),
    /// Win32/WinRT 错误。
    #[error("Windows API: {0}")]
    Windows(#[from] windows::core::Error),
}

#[cfg(all(windows, test))]
mod tests {
    use super::{multipass_by_budget, parse_max_qp, parse_multipass_override, MAX_QP};

    /// 两遍编码的默认预算：1080p30 及以下开，1080p60 / 4K 各档关；高帧率一律关。
    #[test]
    fn multipass_budget_follows_pixel_rate() {
        assert!(multipass_by_budget(30, 1920, 1080), "1080p30 在预算内");
        assert!(multipass_by_budget(20, 1920, 1080), "低于预算");
        assert!(multipass_by_budget(60, 1280, 720), "720p60 ≈ 0.67× 预算");
        assert!(!multipass_by_budget(60, 1920, 1080), "1080p60 超预算");
        assert!(!multipass_by_budget(30, 3840, 2160), "4K30 超预算");
        assert!(!multipass_by_budget(60, 3840, 2160), "4K60 超预算");
        assert!(
            multipass_by_budget(0, 1920, 1080),
            "fps=0 按 1 兜底，不除零"
        );
    }

    /// 环境变量覆盖：`0/off/false` 关、`1/on/true` 开、空/其它回落到自动。
    #[test]
    fn multipass_override_parses_both_directions() {
        assert_eq!(parse_multipass_override(None), None);
        assert_eq!(parse_multipass_override(Some("")), None);
        assert_eq!(parse_multipass_override(Some("maybe")), None);
        assert_eq!(parse_multipass_override(Some("0")), Some(false));
        assert_eq!(parse_multipass_override(Some("off")), Some(false));
        assert_eq!(parse_multipass_override(Some("FALSE")), Some(false));
        assert_eq!(parse_multipass_override(Some("1")), Some(true));
        assert_eq!(parse_multipass_override(Some("on")), Some(true));
        assert_eq!(parse_multipass_override(Some(" True ")), Some(true));
    }

    /// QP 上限的环境变量解析：缺省/非法/越界都回落到 [`MAX_QP`]，合法值原样采用。
    #[test]
    fn max_qp_parsing_is_bounded() {
        assert_eq!(parse_max_qp(None), MAX_QP);
        assert_eq!(parse_max_qp(Some("")), MAX_QP);
        assert_eq!(parse_max_qp(Some("abc")), MAX_QP);
        assert_eq!(parse_max_qp(Some("0")), MAX_QP, "0 不是合法 QP");
        assert_eq!(parse_max_qp(Some("52")), MAX_QP, "H.264 QP 上限是 51");
        assert_eq!(parse_max_qp(Some(" 20 ")), 20);
        assert_eq!(parse_max_qp(Some("51")), 51);
    }
}

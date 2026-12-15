//! `win-video-capture-probe`：真机采集探针。
//!
//! 打印显示器列表，用 [`capture::open_best`]（WGC → DXGI）连续采 10 帧并统计
//! 耗时，把第一帧写成 32 位 BMP（负高度 = 自顶向下），最后分别强制尝试 DXGI
//! 与 WGC，便于对比两个后端在本机上的可用性。
//!
//! `--dxgi` / `--legacy-dxgi` / `--wgc` 可把主源固定到某个后端：HDR 桌面在普通
//! 用户会话里 `DuplicateOutput1` 通常直接给 BGRA8，只有 legacy `DuplicateOutput`
//! （无人值守实例在 SYSTEM 下的实际路径）才会给 FP16——验证 HDR→SDR 色调映射
//! 必须用 `--legacy-dxgi`。报告里的「桌面=HDR(...)」「HDR 转换 n 帧」与末尾的
//! 合成 FP16 自检分别是显示器状态、转换路径生效与否的证据。
//!
//! # 为什么先打印进程身份
//!
//! 无人值守实例的混合采集只在**普通桌面（`Default`）**上用 WGC/DXGI；锁屏/登录界面
//! （`Winlogon`）仍走 BitBlt。所以同一条探针在「SYSTEM + 控制台会话 + Default」与
//! 「普通用户 + 桌面」下跑出来的结论含义不同——报告里必须能看出**是什么身份、在哪个
//! 桌面**上测的，否则把 Winlogon 上的失败当成 Default 不可用，或反过来。
//!
//! # 报告落盘
//!
//! 除了 stdout，同时写一份文本报告（默认
//! `%ProgramData%\rust-tunnel\probe\capture-probe-<时间戳>.txt`，不可写时退回临时目录）。
//! 以 SYSTEM 身份被服务拉起时 stdout 没人看得到，文件才是现场能带走的证据。可用
//! `--out <路径>` 指定位置。

#[cfg(windows)]
use rust_tunnel_win_video::capture::{self, CaptureSource, CapturedFrame, MonitorInfo};
#[cfg(windows)]
use rust_tunnel_win_video::WinVideoError;
#[cfg(windows)]
use std::collections::hash_map::DefaultHasher;
#[cfg(windows)]
use std::fmt;
#[cfg(windows)]
use std::hash::{Hash, Hasher};
#[cfg(windows)]
use std::io::Write as _;
#[cfg(windows)]
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
#[cfg(windows)]
use windows::core::Interface as _;
#[cfg(windows)]
use windows::Win32::Foundation::HANDLE;
#[cfg(windows)]
use windows::Win32::Graphics::Direct3D11::{ID3D11Texture2D, D3D11_TEXTURE2D_DESC};
#[cfg(windows)]
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709, DXGI_COLOR_SPACE_TYPE,
};
#[cfg(windows)]
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput6};
#[cfg(windows)]
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
#[cfg(windows)]
use windows::Win32::System::StationsAndDesktops::{
    GetThreadDesktop, GetUserObjectInformationW, UOI_NAME,
};
#[cfg(windows)]
use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
#[cfg(windows)]
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

/// 连续采集的帧数。
#[cfg(windows)]
const FRAME_COUNT: usize = 10;

/// 探针主源用哪个采集后端。
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ForcedBackend {
    /// `open_best`：WGC 优先，失败回退 DXGI。
    Auto,
    /// 强制 WGC（排障 WGC 主路径用）。
    Wgc,
    /// 强制 DXGI（验证 HDR→SDR 色调映射等 DXGI 专有路径用）。
    Dxgi,
    /// 强制 DXGI 的 legacy 模式（跳过 `DuplicateOutput1`）：无人值守实例在 HDR
    /// 桌面上就走这条路径并拿到 FP16，用来复现并验证色调映射。
    DxgiLegacy,
}

#[cfg(windows)]
fn main() {
    let (out, backend, remaining) = match parse_args(std::env::args().skip(1)) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };
    if let Err(err) = run(out, backend, remaining) {
        eprintln!("采集探针失败: {err}");
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("win-video-capture-probe 只能在 Windows 上运行");
}

/// 解析参数：接受 `--out <路径>`、`--dxgi`、`--legacy-dxgi`、`--wgc` 与 `--help`。
///
/// 本二进制是诊断工具，参数写错时宁可报错也不要静默忽略——静默忽略会让现场
/// 「以为指定了报告路径，实际写到了默认位置」。
#[cfg(windows)]
fn parse_args(
    args: impl IntoIterator<Item = String>,
) -> Result<(Option<PathBuf>, ForcedBackend, Vec<String>), String> {
    let mut out = None;
    let mut backend = ForcedBackend::Auto;
    let mut remaining = Vec::new();
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--out" => {
                let Some(path) = iter.next() else {
                    return Err("--out 需要一个路径参数".to_owned());
                };
                out = Some(PathBuf::from(path));
            }
            // 现场验证 HDR 桌面时 WGC 往往可用（普通用户进程），auto 会直接走 WGC、
            // 根本碰不到 DXGI。`--dxgi` 让同一个探针覆盖 DXGI + HDR 色调映射。
            "--dxgi" => backend = ForcedBackend::Dxgi,
            // 复现无人值守实例（SYSTEM）在 HDR 桌面上的路径：`DuplicateOutput1`
            // 失败回退 `DuplicateOutput`，拿到 FP16 纹理。
            "--legacy-dxgi" => backend = ForcedBackend::DxgiLegacy,
            "--wgc" => backend = ForcedBackend::Wgc,
            "--help" | "-h" => {
                return Err(
                    "用法：win-video-capture-probe [--out <报告路径>] [--dxgi|--legacy-dxgi|--wgc]"
                        .to_owned(),
                );
            }
            other => remaining.push(other.to_owned()),
        }
    }
    if !remaining.is_empty() {
        return Err(format!(
            "不认识的参数：{}\n用法：win-video-capture-probe [--out <报告路径>] [--dxgi|--legacy-dxgi|--wgc]",
            remaining.join(" ")
        ));
    }
    Ok((out, backend, remaining))
}

/// 探针报告：stdout + 可选的落盘文件。
#[cfg(windows)]
struct Report {
    /// 已经输出过的内容（写文件用）。
    lines: String,
    /// 落盘路径；`None` 表示只打印（连默认目录都建不出来）。
    path: Option<PathBuf>,
}

#[cfg(windows)]
impl Report {
    /// 建报告：优先用 `--out`，否则落到 `%ProgramData%\rust-tunnel\probe\`。
    fn new(requested: Option<PathBuf>) -> Self {
        let path = requested.or_else(default_report_path);
        Self {
            lines: String::new(),
            path,
        }
    }

    /// 输出一行（同时写 stdout 与内存缓冲）。
    fn line(&mut self, args: fmt::Arguments<'_>) {
        println!("{args}");
        self.lines.push_str(&args.to_string());
        self.lines.push('\n');
    }

    /// 把缓冲写盘；失败只提示，不让探针本身失败（stdout 已经打印过）。
    fn finish(&self) {
        let Some(path) = &self.path else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match std::fs::File::create(path).and_then(|mut file| file.write_all(self.lines.as_bytes()))
        {
            Ok(()) => println!("\n报告已写入: {}", path.display()),
            Err(err) => println!("\n报告写入失败（{}）: {err}", path.display()),
        }
    }
}

/// 把 `report!` 宏展开成一行输出。
#[cfg(windows)]
macro_rules! report {
    ($report:expr, $($arg:tt)*) => {
        $report.line(format_args!($($arg)*))
    };
}

/// 默认报告路径：`%ProgramData%\rust-tunnel\probe\capture-probe-<秒级时间戳>.txt`。
///
/// 目录不可写（极少数受限环境）时退回临时目录；两者都拿不到时返回 `None`（只打印）。
#[cfg(windows)]
fn default_report_path() -> Option<PathBuf> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let file_name = format!("capture-probe-{stamp}.txt");
    let base = std::env::var_os("ProgramData")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join("rust-tunnel")
        .join("probe");
    if std::fs::create_dir_all(&base).is_ok() {
        // **只建目录成功 ≠ 可写**：目录可能已存在但当前用户没有写权限（尤其在
        // 以受限令牌/%ProgramData% 被收紧的机器上）。写一个探针文件再删，失败就
        // 走临时目录；否则报告会在 `finish()` 里静默写不出去。
        let writable = base.join(format!(".write-test-{}", std::process::id()));
        if std::fs::write(&writable, b"").is_ok() {
            let _ = std::fs::remove_file(&writable);
            return Some(base.join(file_name));
        }
    }
    let fallback = std::env::temp_dir().join("rust-tunnel").join("probe");
    std::fs::create_dir_all(&fallback)
        .ok()
        .map(|()| fallback.join(file_name))
}

#[cfg(windows)]
fn run(
    out: Option<PathBuf>,
    backend: ForcedBackend,
    _remaining: Vec<String>,
) -> Result<(), WinVideoError> {
    let mut report = Report::new(out);
    // **失败也要落盘**：探针最常见的用法就是在测试体失败时拿报告看原因（例如
    // Winlogon 上 WGC 打不开）。若这里用 `?` 直接返回，身份/显示器那几行就随
    // `report` 一起丢了。
    let result = run_and_report(&mut report, backend);
    report.finish();
    result
}

#[cfg(windows)]
fn run_and_report(report: &mut Report, backend: ForcedBackend) -> Result<(), WinVideoError> {
    // 必须在枚举显示器与打开采集源之前：否则 150% 缩放的 4K 屏会被
    // `GetMonitorInfoW` 报成 2560x1440，而 WGC 实际采到 3840x2160。
    // 实例进程在 `run_app` 入口已经做过同一次声明，探针单独跑时必须自己补。
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    report_identity(report);

    let monitors = capture::enumerate_monitors()?;
    print_monitors(report, &monitors);

    let monitor = monitors
        .iter()
        .find(|m| m.is_primary)
        .or_else(|| monitors.first())
        .ok_or_else(|| WinVideoError::Config("没有可用显示器".to_owned()))?;

    report!(report, "\n== 打开采集源 ==");
    let mut source = match backend {
        ForcedBackend::Auto => capture::open_best(monitor)?,
        ForcedBackend::Wgc => capture::open_wgc(monitor)?,
        ForcedBackend::Dxgi => capture::open_dxgi(monitor)?,
        ForcedBackend::DxgiLegacy => capture::open_dxgi_legacy(monitor)?,
    };
    report!(
        report,
        "  目标显示器: [{}] {} {}x{}",
        monitor.index,
        monitor.device_name,
        monitor.width,
        monitor.height
    );
    report!(report, "  选择方式: {backend:?}");
    report!(report, "  实际后端: {}", source.backend());

    // GPU 纹理先采：首次 `AcquireNextFrame` 最多等 2 秒，静止桌面也能拿到一帧；
    // 放在 CPU 10 帧之后会被「已有 CPU 帧」的 10 ms 轮询超时挡住（静态画面必超时）。
    report!(report, "\n== GPU 纹理采集（不落 CPU，阶段 2a）==");
    probe_gpu_textures(report, source.as_mut());

    report!(report, "\n== 连续采集 {FRAME_COUNT} 帧 ==");
    let (durations, first_frame) = collect_frames(report, source.as_mut());
    print_timings(report, &durations);

    report!(report, "\n== 写入 BMP ==");
    match &first_frame {
        Some(frame) => write_bmp_report(report, frame)?,
        None => report!(report, "  没有可写的帧"),
    }

    // 合成 FP16 → BGRA8 自检：桌面没有 HDR 内容时 DWM 可能直接给 BGRA8，采不到
    // FP16，这一步用同一份生产转换器在真 GPU 上验证色调映射本身。
    report!(report, "\n== HDR→SDR 转换自检（合成 4K FP16 scRGB）==");
    match capture::hdr_self_test() {
        Ok(test) => {
            let verdict = if test.white_g >= 200 && test.black_g <= 16 {
                "通过"
            } else {
                "异常（白/黑像素不在 sRGB 白/黑附近，色调映射可能没生效）"
            };
            report!(
                report,
                "  4K 单帧（转换+GPU 同步）中位 {:.2} ms，白={} 黑={} → {verdict}",
                test.median_ms,
                test.white_g,
                test.black_g
            );
        }
        Err(err) => report!(report, "  不可用: {err}"),
    }

    // 先释放首个采集源，再做两个后端的独立可用性对比，避免同时占用多个会话。
    drop(source);
    probe_forced_backends(report, monitor);
    Ok(())
}

/// 打印进程身份：PID / 用户 / 会话 / 当前线程桌面。
///
/// 桌面名是这份报告最关键的上下文：`Default` 上 WGC/DXGI 的结论才适用于混合采集的
/// 快路径；`Winlogon` / `Screen-saver` 上失败是**预期**，不构成「GPU 不可用」的结论。
#[cfg(windows)]
fn report_identity(report: &mut Report) {
    let pid = unsafe { GetCurrentProcessId() };
    let mut session_id = 0_u32;
    let session = match unsafe { ProcessIdToSessionId(pid, &raw mut session_id) } {
        Ok(()) => session_id.to_string(),
        Err(err) => format!("未知（{err}）"),
    };
    let desktop = current_thread_desktop_name().unwrap_or_else(|| "未知".to_owned());
    let user = std::env::var("USERNAME").unwrap_or_else(|_| "未知".to_owned());
    report!(report, "== 进程身份 ==");
    report!(
        report,
        "  PID={pid} 用户={user} 会话={session} 当前线程桌面={desktop}"
    );
    if std::env::var_os("RUST_TUNNEL_DISABLE_GPU_CAPTURE").is_some() {
        report!(
            report,
            "  ⚠ 已设置 RUST_TUNNEL_DISABLE_GPU_CAPTURE（不影响本探针，但会影响被控端混合采集）"
        );
    }
}

/// 当前线程挂载的桌面名（`Default` / `Winlogon` / `Screen-saver` …）。
#[cfg(windows)]
fn current_thread_desktop_name() -> Option<String> {
    let thread_id = unsafe { GetCurrentThreadId() };
    let desktop = unsafe { GetThreadDesktop(thread_id) }.ok()?;
    // 桌面名最长 256 个 UTF-16 单元；`GetUserObjectInformationW` 会在需要时回填长度。
    let mut buffer = [0_u16; 256];
    let mut needed = 0_u32;
    unsafe {
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(buffer.as_mut_ptr().cast()),
            u32::try_from(buffer.len() * std::mem::size_of::<u16>()).ok()?,
            Some(&raw mut needed),
        )
    }
    .ok()?;
    let len = buffer
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..len]))
}

/// 打印显示器列表。
///
/// 额外打印每块显示器的 DXGI 输出色彩空间：`G2084/PQ` 或 scRGB 都说明输出处于
/// HDR 模式。**注意**：HDR 输出不等于复制层一定是 FP16——桌面上只有 SDR 内容时
/// `DuplicateOutput` 仍可能给 BGRA8，所以报告里另有「HDR 转换 n 帧」与合成 FP16
/// 自检来区分「HDR 路径生效」与「当前桌面本来就没走 FP16」。
#[cfg(windows)]
fn print_monitors(report: &mut Report, monitors: &[MonitorInfo]) {
    report!(report, "== 显示器（{} 块）==", monitors.len());
    for monitor in monitors {
        let space = desktop_color_space(monitor.hmonitor);
        let mode = describe_color_space(space);
        report!(
            report,
            "  [{}] HMONITOR={:?} 位置=({}, {}) 尺寸={}x{} 主屏={} 设备={} 桌面={mode} 色彩空间={space:?}",
            monitor.index,
            monitor.hmonitor,
            monitor.left,
            monitor.top,
            monitor.width,
            monitor.height,
            monitor.is_primary,
            monitor.device_name
        );
        // SDR 白点是 HDR 远端画面亮度的基准：scRGB 1.0 = 80 nits，而 Windows
        // 把 SDR 内容抬到 SDRWhiteLevel/1000（常见 2–4 倍）。转换器按它缩放，
        // 这里是现场读数；HDR 关闭时可能查不到或为 1.0。
        match capture::sdr_white_level(&monitor.device_name) {
            Some((raw, scale)) => report!(
                report,
                "      SDR 白点: 原始 {raw}（{:.0} nits）→ 缩放 ×{scale:.3}（1.0 才做缩放）",
                f64::from(raw) * 0.08,
            ),
            None => report!(
                report,
                "      SDR 白点: 查询失败（HDR 转换将只做 sRGB 传输函数）"
            ),
        }
        // 转换器每 5 s 在采集线程上复查一次，耗时必须足够小（毫秒级）。
        let started = Instant::now();
        let mut samples = Vec::new();
        for _ in 0..10 {
            let t = Instant::now();
            let _ = capture::sdr_white_level(&monitor.device_name);
            samples.push(t.elapsed());
        }
        if let Some(median) = median(&samples) {
            report!(
                report,
                "      SDR 白点查询耗时: 中位 {:.3} ms（10 次，含首次 {:.2} ms）",
                median.as_secs_f64() * 1000.0,
                started.elapsed().as_secs_f64() * 1000.0 / 10.0,
            );
        }
    }
}

/// 把 DXGI 输出色彩空间翻译成「桌面是不是 HDR」。
///
/// Desktop Duplication 在**任何** HDR 桌面（scRGB 或 HDR10 输出）上都给
/// `R16G16B16A16_FLOAT`，所以两个 HDR 分支都标注出来；HDR10 输出（G2084/PQ）
/// 在复制层同样是线性 scRGB，转换参数不变。
#[cfg(windows)]
fn describe_color_space(space: Option<DXGI_COLOR_SPACE_TYPE>) -> &'static str {
    match space {
        None => "未知",
        Some(space) if space == DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709 => "HDR(scRGB)",
        // 12 = RGB_FULL_G2084_NONE_P2020、14 = RGB_STUDIO_G2084_NONE_P2020。
        Some(space) if space.0 == 12 || space.0 == 14 => "HDR(HDR10)",
        Some(_) => "SDR",
    }
}

/// 查询 HMONITOR 对应 DXGI 输出的桌面色彩空间（`IDXGIOutput6::GetDesc1`）。
#[cfg(windows)]
fn desktop_color_space(
    hmonitor: windows::Win32::Graphics::Gdi::HMONITOR,
) -> Option<DXGI_COLOR_SPACE_TYPE> {
    // SAFETY: 无参数，返回新建的 COM 对象。
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
    for index in 0.. {
        // SAFETY: 枚举到末尾返回 DXGI_ERROR_NOT_FOUND，是正常终止条件。
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(index) }) else {
            break;
        };
        for out_index in 0.. {
            let Ok(output) = (unsafe { adapter.EnumOutputs(out_index) }) else {
                break;
            };
            // SAFETY: `output` 是刚枚举出的有效 COM 对象。
            let desc = unsafe { output.GetDesc() }.ok()?;
            if desc.Monitor == hmonitor {
                // 老系统没有 IDXGIOutput6 时拿不到色彩空间，按未知处理。
                let output6: IDXGIOutput6 = output.cast().ok()?;
                // SAFETY: `output6` 有效；`GetDesc1` 写入栈上结构。
                let desc1 = unsafe { output6.GetDesc1() }.ok()?;
                return Some(desc1.ColorSpace);
            }
        }
    }
    None
}

/// 连续采集并打印每帧耗时，返回耗时列表与第一帧。
#[cfg(windows)]
fn collect_frames(
    report: &mut Report,
    source: &mut dyn CaptureSource,
) -> (Vec<Duration>, Option<CapturedFrame>) {
    let mut durations = Vec::with_capacity(FRAME_COUNT);
    let mut first_frame: Option<CapturedFrame> = None;
    let mut previous_hash: Option<u64> = None;
    for index in 0..FRAME_COUNT {
        let started = Instant::now();
        // 第一帧可能刚好落在「上一次 GPU 纹理探测刚取走一帧」之后，10 ms 轮询
        // 窗口里未必有合成器新帧；重试几次再判失败（否则探针会被误报成不可用）。
        let mut attempt = 0;
        let captured = loop {
            match source.capture() {
                Ok(frame) => break Ok(frame),
                Err(err) if attempt < 20 && first_frame.is_none() => {
                    attempt += 1;
                    if attempt == 20 {
                        break Err(err);
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => break Err(err),
            }
        };
        match captured {
            Ok(frame) => {
                let elapsed = started.elapsed();
                durations.push(elapsed);
                let hash = hash_bytes(&frame.bgra);
                let relation = if previous_hash == Some(hash) {
                    "与上一帧相同"
                } else {
                    "新帧"
                };
                previous_hash = Some(hash);
                report!(
                    report,
                    "  #{:02} {:>7.2} ms {}x{} {relation} hash={hash:016x}",
                    index + 1,
                    elapsed.as_secs_f64() * 1000.0,
                    frame.width,
                    frame.height
                );
                if first_frame.is_none() {
                    first_frame = Some(frame);
                }
            }
            Err(err) => {
                report!(report, "  #{:02} 采集失败: {err}", index + 1);
                break;
            }
        }
    }
    (durations, first_frame)
}

/// 打印耗时统计。
#[cfg(windows)]
fn print_timings(report: &mut Report, durations: &[Duration]) {
    if durations.is_empty() {
        report!(report, "  没有成功采集到任何帧");
        return;
    }
    let min = durations.iter().min().copied().unwrap_or_default();
    let max = durations.iter().max().copied().unwrap_or_default();
    let median = median(durations).unwrap_or_default();
    report!(
        report,
        "  中位数 {:.2} ms / 最小 {:.2} ms / 最大 {:.2} ms（成功 {} 帧）",
        median.as_secs_f64() * 1000.0,
        min.as_secs_f64() * 1000.0,
        max.as_secs_f64() * 1000.0,
        durations.len()
    );
}

/// 写 BMP 并打印路径/尺寸。
#[cfg(windows)]
fn write_bmp_report(report: &mut Report, frame: &CapturedFrame) -> Result<(), WinVideoError> {
    let path = std::env::temp_dir().join("rust-tunnel-capture-probe.bmp");
    write_bmp(&path, frame)?;
    report!(report, "  路径: {}", path.display());
    report!(
        report,
        "  尺寸: {}x{}，像素 {} 字节（32 位 BGRA，负高度 = 自顶向下）",
        frame.width,
        frame.height,
        frame.bgra.len()
    );
    Ok(())
}

/// 连续取 3 帧 GPU 纹理，打印尺寸、**格式**、适配器与耗时。
///
/// 格式一栏是 HDR 修复的关键证据：HDR 桌面在 DXGI 上源是
/// `R16G16B16A16_FLOAT`，经色调映射后交给下游的必须是 `B8G8R8A8_UNORM`。
///
/// 失败只报告、不让探针退出：静止桌面下 WGC 可能不给新帧，属于预期情况。
#[cfg(windows)]
fn probe_gpu_textures(report: &mut Report, source: &mut dyn CaptureSource) {
    match source.device() {
        Some(device) => report!(report, "  采集设备: {}", device.adapter.name),
        None => report!(report, "  采集设备: 未提供（后端不支持 GPU 纹理）"),
    }
    let mut durations = Vec::new();
    for index in 0..30 {
        let started = Instant::now();
        match source.capture_texture() {
            Ok(texture) => {
                let elapsed = started.elapsed();
                durations.push(elapsed);
                report!(
                    report,
                    "  #{:02} {:6.2} ms {}x{} 格式={:?} subresource={} adapter={}",
                    index + 1,
                    elapsed.as_secs_f64() * 1000.0,
                    texture.width,
                    texture.height,
                    texture_format(&texture.texture),
                    texture.subresource,
                    texture.device.adapter.name,
                );
            }
            Err(err) => {
                report!(
                    report,
                    "  #{:02} {:6.2} ms 不可用: {err}",
                    index + 1,
                    started.elapsed().as_secs_f64() * 1000.0
                );
                break;
            }
        }
    }
    if let Some(median) = median(&durations) {
        report!(
            report,
            "  中位数 {:.2} ms（{} 帧）",
            median.as_secs_f64() * 1000.0,
            durations.len()
        );
    }
    // HDR 帧数非零 = 本后端确实在做 FP16→BGRA8 色调映射（而不是退回 BitBlt）。
    let stats = source.stats();
    report!(
        report,
        "  累计: 无新帧 {} 次，HDR 转换 {} 帧",
        stats.no_new_frame,
        stats.hdr_frames
    );
}

/// 读取 GPU 纹理的 DXGI 格式（探针诊断用）。
#[cfg(windows)]
fn texture_format(
    texture: &ID3D11Texture2D,
) -> windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT {
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: `texture` 是采集源池里的有效纹理；`desc` 指向本栈帧。
    unsafe { texture.GetDesc(&raw mut desc) };
    desc.Format
}

/// 分别强制尝试 DXGI 与 WGC，打印可用性、首帧与 GPU 纹理结果。
#[cfg(windows)]
fn probe_forced_backends(report: &mut Report, monitor: &MonitorInfo) {
    report!(report, "\n== 强制 DXGI ==");
    match capture::open_dxgi(monitor) {
        Ok(mut source) => {
            report!(report, "  DXGI 可用，后端={}", source.backend());
            match source.capture() {
                Ok(frame) => report!(report, "  首帧 {}x{}", frame.width, frame.height),
                Err(err) => report!(report, "  首帧采集失败: {err}"),
            }
            // GPU 纹理路径单独列出来：HDR 桌面的色调映射只在这条路径上（CPU
            // 回读复用它，但耗时口径不同），必须能看到格式与耗时。
            probe_gpu_textures(report, source.as_mut());
        }
        Err(err) => report!(report, "  DXGI 不可用: {err}"),
    }

    report!(report, "\n== 强制 WGC ==");
    match capture::open_wgc(monitor) {
        Ok(mut source) => {
            report!(report, "  WGC 可用，后端={}", source.backend());
            match source.capture() {
                Ok(frame) => report!(report, "  首帧 {}x{}", frame.width, frame.height),
                Err(err) => report!(report, "  首帧采集失败: {err}"),
            }
        }
        Err(err) => report!(report, "  WGC 不可用: {err}"),
    }
}

/// 对像素做进程内哈希，用来判断相邻两帧是否字节相同（探针诊断用）。
#[cfg(windows)]
fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// 中位数（拷贝后排序）。
#[cfg(windows)]
fn median(durations: &[Duration]) -> Option<Duration> {
    if durations.is_empty() {
        return None;
    }
    let mut sorted = durations.to_vec();
    sorted.sort_unstable();
    sorted.get(sorted.len() / 2).copied()
}

/// 写 32 位 BMP：`biHeight` 取负表示自顶向下，像素按 BGRA 原样写入。
#[cfg(windows)]
fn write_bmp(path: &Path, frame: &CapturedFrame) -> Result<(), WinVideoError> {
    let width = i32::try_from(frame.width)
        .map_err(|_| WinVideoError::Config(format!("帧宽 {} 超出 BMP 范围", frame.width)))?;
    let height = i32::try_from(frame.height)
        .map_err(|_| WinVideoError::Config(format!("帧高 {} 超出 BMP 范围", frame.height)))?;
    let image_size = u32::try_from(frame.bgra.len())
        .map_err(|_| WinVideoError::Config("像素数据超过 4 GiB".to_owned()))?;
    // 14 字节文件头 + 40 字节信息头。
    let file_size = image_size
        .checked_add(54)
        .ok_or_else(|| WinVideoError::Config("BMP 文件大小溢出".to_owned()))?;

    let mut out = Vec::with_capacity(usize::try_from(file_size).unwrap_or_default());
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&file_size.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes()); // bfReserved1 + bfReserved2
    out.extend_from_slice(&54_u32.to_le_bytes()); // bfOffBits

    out.extend_from_slice(&40_u32.to_le_bytes()); // biSize
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&(-height).to_le_bytes()); // 负高度 = 自顶向下
    out.extend_from_slice(&1_u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&32_u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&0_u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&image_size.to_le_bytes());
    out.extend_from_slice(&2835_i32.to_le_bytes()); // 约 72 DPI
    out.extend_from_slice(&2835_i32.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes()); // biClrUsed
    out.extend_from_slice(&0_u32.to_le_bytes()); // biClrImportant

    out.extend_from_slice(&frame.bgra);

    std::fs::write(path, &out).map_err(|err| {
        WinVideoError::Capture(format!("写入 BMP 失败（{}）: {err}", path.display()))
    })
}

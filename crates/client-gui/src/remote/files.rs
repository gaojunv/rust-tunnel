//! 本机文件浏览（目录条目排序/截断）与传输速率估算（纯数据，便于单测）。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// 本机文件浏览器单次最多列出的条目数（超大目录只展示前若干项，避免拖慢 UI 线程）。
pub const LOCAL_PICKER_LIMIT: usize = 200;

/// 本机文件浏览器的一条目录项（纯数据；排序与渲染分离，便于单测）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalEntry {
    /// 文件 / 目录名（不含路径）。
    pub name: String,
    /// 完整本机路径。
    pub path: PathBuf,
    /// 是否为目录。
    pub is_dir: bool,
    /// 文件大小（字节；目录为 0）。
    pub size: u64,
}

/// 传输速度估算的采样间隔：不足该间隔时沿用上次估算，避免进度抖动把速度算飞。
pub(super) const TRANSFER_SAMPLE_INTERVAL: Duration = Duration::from_millis(500);

/// 单个传输的速率采样状态（`id` 对应 [`TransferProgress::id`]）。
///
/// `rate_bps` 是上一次满间隔采样的结果；`None` 表示样本还不够（刚开始或刚启动）。
#[derive(Debug, Clone)]
pub struct TransferSample {
    /// 传输 ID。
    pub id: u64,
    /// 上次采样时的已传字节。
    pub done: u64,
    /// 上次采样时刻。
    pub at: Instant,
    /// 最近一次估算的速度（字节/秒）。
    pub rate_bps: Option<f64>,
}

/// 本机用户主目录（取不到时回退到当前目录，保证文件浏览器仍可打开）。
#[must_use]
pub fn local_home_dir() -> PathBuf {
    directories::BaseDirs::new()
        .map_or_else(|| PathBuf::from("."), |base| base.home_dir().to_path_buf())
}

/// 读取本机目录并整理成可展示的条目：目录优先、名称不区分大小写排序，并截断到
/// [`LOCAL_PICKER_LIMIT`] 条。
///
/// # Errors
///
/// 目录不存在或无权限读取时返回系统错误文本（UI 直接展示给用户）。
pub fn list_local_entries(dir: &Path) -> Result<Vec<LocalEntry>, String> {
    let read_dir = std::fs::read_dir(dir).map_err(|err| err.to_string())?;
    let mut entries = Vec::new();
    for entry in read_dir.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let is_dir = file_type.is_dir();
        let name = entry.file_name().to_string_lossy().into_owned();
        // 目录不需要大小（读 metadata 可能触发额外 IO / 权限失败），文件取不到时按 0 处理。
        let size = if is_dir {
            0
        } else {
            entry.metadata().map_or(0, |meta| meta.len())
        };
        entries.push(LocalEntry {
            path: entry.path(),
            name,
            is_dir,
            size,
        });
    }
    super::sort_local_entries(&mut entries);
    entries.truncate(super::LOCAL_PICKER_LIMIT);
    Ok(entries)
}

/// 本机文件浏览器条目排序：目录优先，其次按名称不区分大小写（稳定排序）。
pub fn sort_local_entries(entries: &mut [LocalEntry]) {
    // `sort_by_cached_key` 是稳定排序，且只对每个条目计算一次小写键（避免比较时反复分配）。
    entries.sort_by_cached_key(|entry| (!entry.is_dir, entry.name.to_lowercase()));
}

//! 字体装配：系统 UI 字体优先（Windows 用 Segoe UI），再补中文字体与等宽字体。
//!
//! egui 的默认正文字体是 Ubuntu Light，放在 Win11 上明显不像系统应用。这里按平台加载
//! **系统自带的 UI 字体**：
//! - Windows：`segoeui.ttf`（正文）、`seguisb.ttf`（半粗，标题）、`consola.ttf`（等宽）、
//!   `msyh.ttc` / `msyhbd.ttc`（中文正文/粗体）；
//! - macOS：SF / Helvetica / PingFang；
//! - Linux：Noto Sans / DejaVu Sans Mono 等。
//!
//! `egui` 没有字重概念，`RichText::strong()` 只改颜色。为了真正做出 Fluent 的标题层次，
//! 这里额外注册一个 `heading` 字体家族（半粗拉丁 + 粗体中文 + 正文兜底），由
//! [`heading_family`] 返回；找不到半粗字体时回退正文家族。
//!
//! # 内存约束（macOS 启动占用）
//!
//! 中文字体集合（`PingFang.ttc` ~76 MB）本身就是几十 MB 的大文件，注册方式会直接影响
//! 启动内存，两条硬约束：
//!
//! - **每份字体文件只保留一份字节，且尽量不进匿名内存**：`FontData` 以 `Cow::Borrowed` 借用
//!   进程级缓存的 `&'static [u8]`（见 [`font_bytes`]）。若用 `FontData::from_owned`，epaint
//!   建 `ab_glyph::FontVec` 时会 `bytes.clone()` 再复制一整份，等于每份字体常驻两份。
//!   macOS 上进一步用只读 `mmap` 取得字节（见 [`mmap_readonly`]）：页是 file-backed clean
//!   页，只有实际用到的字形表页才缺页进来，系统内存吃紧时可直接回收，不占脏内存/压缩。
//! - **同一集合的字面共享字节**：粗体直接用已加载中文字体集合里的粗字面（macOS 上
//!   PingFang SC Semibold，index 11），不再额外加载第二份 50 MB 级的 `STHeiti Medium.ttc`。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use egui::{Context, FontData, FontDefinitions, FontFamily};

/// 半粗标题家族的内部名字。
const HEADING_FAMILY: &str = "heading";

/// `setup_fonts` 是否成功注册了半粗家族（`heading_family` 据此回退）。
static HAS_HEADING: OnceLock<bool> = OnceLock::new();

/// 标题字体家族：有半粗字体就用它，否则回退正文字体。
#[must_use]
pub fn heading_family() -> FontFamily {
    if *HAS_HEADING.get_or_init(|| false) {
        FontFamily::Name(HEADING_FAMILY.into())
    } else {
        FontFamily::Proportional
    }
}

/// 装配字体并写入 `ctx`。
pub fn setup_fonts(ctx: &Context) {
    let mut fonts = FontDefinitions::default();

    let latin = load_first(latin_candidates());
    let latin_semibold = load_first(latin_semibold_candidates());
    let mono = load_first(mono_candidates());
    let cjk = load_first(cjk_candidates());
    let cjk_bold = load_first(cjk_bold_candidates());

    for font in [
        latin.as_ref(),
        latin_semibold.as_ref(),
        mono.as_ref(),
        cjk.as_ref(),
        cjk_bold.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        fonts
            .font_data
            .insert(font.0.clone(), Arc::new(font.1.clone()));
    }

    // 正文：系统拉丁 → 中文 → egui 自带的 emoji / 兜底。
    let mut proportional = Vec::new();
    push_name(&mut proportional, latin.as_ref());
    push_name(&mut proportional, cjk.as_ref());
    append_default(&mut fonts, FontFamily::Proportional, proportional);

    // 等宽：系统等宽 → 中文（日志里的中文不走豆腐块）→ 兜底。
    let mut monospace = Vec::new();
    push_name(&mut monospace, mono.as_ref());
    push_name(&mut monospace, cjk.as_ref());
    append_default(&mut fonts, FontFamily::Monospace, monospace);

    // 标题：半粗拉丁 → 粗体中文 → 正文拉丁 → 中文 → emoji 兜底。
    let mut heading = Vec::new();
    push_name(&mut heading, latin_semibold.as_ref());
    push_name(&mut heading, cjk_bold.as_ref());
    push_name(&mut heading, latin.as_ref());
    push_name(&mut heading, cjk.as_ref());
    let has_heading = !heading.is_empty();
    if has_heading {
        let fallback = fonts
            .families
            .get(&FontFamily::Proportional)
            .cloned()
            .unwrap_or_default();
        heading.extend(fallback);
        fonts
            .families
            .insert(FontFamily::Name(HEADING_FAMILY.into()), heading);
    }
    let _ = HAS_HEADING.set(has_heading);

    if let Some((name, _)) = latin.as_ref() {
        tracing::info!("加载系统 UI 字体: {name}");
    }
    if let Some((name, _)) = cjk.as_ref() {
        tracing::info!("加载中文字体: {name}");
    } else {
        tracing::warn!("未找到系统中文字体，中文可能显示为方框");
    }
    ctx.set_fonts(fonts);
}

fn push_name(list: &mut Vec<String>, font: Option<&(String, FontData)>) {
    if let Some((name, _)) = font {
        if !list.contains(name) {
            list.push(name.clone());
        }
    }
}

fn append_default(fonts: &mut FontDefinitions, family: FontFamily, front: Vec<String>) {
    let fallback = fonts.families.get(&family).cloned().unwrap_or_default();
    let mut list = front;
    for name in fallback {
        if !list.contains(&name) {
            list.push(name);
        }
    }
    fonts.families.insert(family, list);
}

/// 读取并缓存字体文件字节，进程内同一路径只读一次、只留一份。
///
/// 返回值是 `&'static [u8]`：字体字节与进程同生命周期（注册进 egui 后一直挂到退出），
/// 让 `FontData` 用 `Cow::Borrowed` 借用它——epaint 的 `ab_glyph_font_from_font_data`
/// 对借用数据用 `FontRef` 直接引用，不再复制；对 owned 数据会 `bytes.clone()` 再复制
/// 一整份（macOS 的 PingFang.ttc 一份就 76 MB）。
///
/// 缓存也避免同一文件被多个候选字面重复读入（例如 latin 与 semibold 都指向 `SFNS.ttf`，
/// 中文正体与粗体共用同一份 TTC）。读不到 / 太小 / 魔数不对时缓存 `None`，下次直接跳过。
fn font_bytes(path: &str) -> Option<&'static [u8]> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<&'static [u8]>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
    *cache.entry(path.to_owned()).or_insert_with(|| {
        let bytes = map_font_file(path)?;
        if bytes.len() < 1024 || !validate_font_magic(bytes) {
            return None;
        }
        Some(bytes)
    })
}

/// 取得字体文件字节：macOS / Windows 走只读映射，其余平台（或映射失败时）`fs::read` 后
/// `Box::leak`。
///
/// Windows 不映射的代价很实在：`msyh.ttc`（19 MB）+ `msyhbd.ttc`（17 MB）+ 拉丁/等宽
/// 三份小字体共约 39 MB 会全部进**私有提交**（`fs::read` 的 `Vec` 再 `leak`，进程退出前
/// 不还）。映射后它们只是文件页缓存里的 clean 页，任务管理器「内存」与私有提交都不再计入。
fn map_font_file(path: &str) -> Option<&'static [u8]> {
    #[cfg(target_os = "macos")]
    if let Some(bytes) = mmap_readonly(path) {
        return Some(bytes);
    }
    #[cfg(target_os = "windows")]
    if let Some(bytes) = mmap_readonly_windows(path) {
        return Some(bytes);
    }
    let bytes = std::fs::read(path).ok()?;
    Some(Box::leak(bytes.into_boxed_slice()))
}

/// Windows 只读映射：`CreateFileMappingW(PAGE_READONLY)` + `MapViewOfFile(FILE_MAP_READ)`，
/// 返回与进程同生命周期的切片。
///
/// 与 macOS 的 `mmap_readonly` 同构：页是 file-backed clean 页（按需缺页、内存吃紧时系统
/// 可直接丢弃），文件句柄与映射句柄在建立视图后立刻关闭（视图本身持有 section 引用，关闭
/// 句柄不影响有效性）；有意不 `UnmapViewOfFile`（与进程同生命周期）。
#[cfg(target_os = "windows")]
fn mmap_readonly_windows(path: &str) -> Option<&'static [u8]> {
    use std::os::windows::io::AsRawHandle as _;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, MapViewOfFile, FILE_MAP_READ, PAGE_READONLY,
    };

    let file = std::fs::File::open(path).ok()?;
    let len = usize::try_from(file.metadata().ok()?.len()).ok()?;
    if len == 0 {
        return None;
    }
    let raw = file.as_raw_handle();
    // `HANDLE` 在 windows-sys 里是 `*mut c_void`；`as_raw_handle` 给的是 `*mut c_void` 的
    // 包装（RawHandle），用指针 cast 转成裸句柄。句柄所有权仍在 `file`，这里只借用。
    let handle = raw as HANDLE;
    // SAFETY: `handle` 是 `file` 持有的有效文件句柄（只读打开）；匿名映射（`lpname` 为空）、
    // `PAGE_READONLY` 只读保护、大小传 0 表示映射整个文件。
    let mapping = unsafe {
        CreateFileMappingW(
            handle,
            std::ptr::null(),
            PAGE_READONLY,
            0,
            0,
            std::ptr::null(),
        )
    };
    if mapping.is_null() {
        return None;
    }
    // SAFETY: `mapping` 是刚成功创建的映射对象句柄；偏移 0、长度 0 = 映射全文件、只读视图。
    let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 0) };
    // 视图建立后映射句柄即可关闭：视图自身持有 section 引用，句柄泄漏没有意义。
    // SAFETY: `mapping` 有效且只在此处关闭一次。
    unsafe {
        CloseHandle(mapping);
    }
    if view.Value.is_null() {
        return None;
    }
    // SAFETY: `view.Value` 是长度为 `len`（文件元数据大小）的有效只读映射首地址；不解除映射
    // （与进程同生命周期），期间地址空间不会被复用，故按 `'static` 借用是安全的。
    Some(unsafe { std::slice::from_raw_parts(view.Value.cast::<u8>(), len) })
}

/// 以只读私有映射打开字体文件，返回与进程同生命周期的切片（不解除映射）。
///
/// 字体只读不写；`MAP_PRIVATE | PROT_READ` 的页是文件页缓存里的 clean 页：按需缺页，
/// 物理内存只落在真正被 ab_glyph 访问的字形表上，内存吃紧时内核可直接丢弃、无需压缩或
/// swap。fd 在映射建立后立刻关闭（映射不依赖 fd）；映射本身与进程同生命周期，故不需要
/// `munmap`，可直接给出 `&'static [u8]`。
#[cfg(target_os = "macos")]
fn mmap_readonly(path: &str) -> Option<&'static [u8]> {
    use std::os::unix::ffi::OsStrExt as _;

    let c_path = std::ffi::CString::new(std::ffi::OsStr::new(path).as_bytes()).ok()?;
    // SAFETY: `c_path` 是以 NUL 结尾的有效 C 字符串；`open` 只读打开已有文件，不创建/不写。
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDONLY) };
    if fd < 0 {
        return None;
    }
    // SAFETY: `fd` 是上面成功打开的有效描述符；`fstat` 只写栈上出参 `st`。
    let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
    let stat_ok = unsafe { libc::fstat(fd, st.as_mut_ptr()) } == 0;
    // SAFETY: `fstat` 返回 0 时 `st` 已被完整写入；失败时只取不到的大小编码值走下面的早退。
    let size = if stat_ok {
        unsafe { st.assume_init() }.st_size
    } else {
        -1
    };
    let len = usize::try_from(size).ok().filter(|len| *len > 0);
    let Some(len) = len else {
        // SAFETY: `fd` 有效且在本函数内只关闭一次。
        unsafe { libc::close(fd) };
        return None;
    };
    // SAFETY: `fd` 有效、`len` 等于文件大小；只读私有映射，不落盘、不改文件。
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ,
            libc::MAP_PRIVATE,
            fd,
            0,
        )
    };
    // SAFETY: `fd` 有效且尚未关闭；映射建立后不再需要 fd（POSIX: mmap 后 close 映射仍有效）。
    unsafe { libc::close(fd) };
    if ptr == libc::MAP_FAILED {
        return None;
    }
    // SAFETY: `ptr` 是刚建立的 `len` 字节有效只读映射；有意不解除映射（与进程同生命周期），
    // 期间该地址空间不会被其他映射复用，故按 `'static` 借用是安全的。
    Some(unsafe { std::slice::from_raw_parts(ptr.cast::<u8>(), len) })
}

/// 按候选顺序取第一个可用的 `(路径, 字面下标)`。
fn load_first(candidates: Vec<(String, u32)>) -> Option<(String, FontData)> {
    for (path, index) in candidates {
        let Some(bytes) = font_bytes(&path) else {
            continue;
        };
        // 越界的 TTC 字面下标会让 epaint 在建字体时 panic；提前跳过、继续试下一个候选。
        if ttc_face_count(bytes).is_some_and(|count| index >= count) {
            continue;
        }
        let mut data = FontData::from_static(bytes);
        data.index = index;
        let safe = path.replace(['/', '\\', ':', '.'], "_");
        let name = format!("sys_{index}_{safe}");
        return Some((name, data));
    }
    None
}

/// TTC 集合的字面数量；非集合文件返回 `None`。
fn ttc_face_count(bytes: &[u8]) -> Option<u32> {
    if bytes.len() < 12 || &bytes[0..4] != b"ttcf" {
        return None;
    }
    Some(u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]))
}

fn validate_font_magic(bytes: &[u8]) -> bool {
    if bytes.len() < 4 {
        return false;
    }
    matches!(
        &bytes[0..4],
        b"ttcf" | b"OTTO" | b"true" | b"\x00\x01\x00\x00"
    ) || (bytes[0] == 0 && bytes[1] == 1)
}

fn latin_candidates() -> Vec<(String, u32)> {
    let mut v: Vec<(String, u32)> = Vec::new();
    #[cfg(target_os = "windows")]
    {
        v.push(("C:\\Windows\\Fonts\\segoeui.ttf".to_string(), 0));
        v.push(("C:\\Windows\\Fonts\\SegUIVar.ttf".to_string(), 0));
        v.push(("C:\\Windows\\Fonts\\tahoma.ttf".to_string(), 0));
    }
    #[cfg(target_os = "macos")]
    {
        v.push(("/System/Library/Fonts/SFNS.ttf".to_string(), 0));
        v.push(("/System/Library/Fonts/Helvetica.ttc".to_string(), 0));
        v.push(("/System/Library/Fonts/Geneva.ttf".to_string(), 0));
    }
    #[cfg(target_os = "linux")]
    {
        for p in [
            "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/TTF/DejaVuSans.ttf",
        ] {
            v.push((p.to_string(), 0));
        }
    }
    v
}

fn latin_semibold_candidates() -> Vec<(String, u32)> {
    let mut v: Vec<(String, u32)> = Vec::new();
    #[cfg(target_os = "windows")]
    {
        v.push(("C:\\Windows\\Fonts\\seguisb.ttf".to_string(), 0));
        v.push(("C:\\Windows\\Fonts\\segoeuib.ttf".to_string(), 0));
    }
    #[cfg(target_os = "macos")]
    {
        v.push(("/System/Library/Fonts/SFNS.ttf".to_string(), 0));
    }
    #[cfg(target_os = "linux")]
    {
        for p in [
            "/usr/share/fonts/truetype/noto/NotoSans-SemiBold.ttf",
            "/usr/share/fonts/truetype/noto/NotoSans-Bold.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
        ] {
            v.push((p.to_string(), 0));
        }
    }
    v
}

fn mono_candidates() -> Vec<(String, u32)> {
    let mut v: Vec<(String, u32)> = Vec::new();
    #[cfg(target_os = "windows")]
    {
        v.push(("C:\\Windows\\Fonts\\consola.ttf".to_string(), 0));
        v.push(("C:\\Windows\\Fonts\\cour.ttf".to_string(), 0));
    }
    #[cfg(target_os = "macos")]
    {
        v.push(("/System/Library/Fonts/Menlo.ttc".to_string(), 0));
        v.push(("/System/Library/Fonts/Monaco.ttf".to_string(), 0));
    }
    #[cfg(target_os = "linux")]
    {
        for p in [
            "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
            "/usr/share/fonts/truetype/noto/NotoSansMono-Regular.ttf",
        ] {
            v.push((p.to_string(), 0));
        }
    }
    v
}

fn cjk_candidates() -> Vec<(String, u32)> {
    let mut v: Vec<(String, u32)> = Vec::new();
    #[cfg(target_os = "macos")]
    {
        // PingFang.ttc 字面表：0–3 为 HK/MO/TC/SC Regular，4–7 Medium，8–11 Semibold。
        // 只用 SC 两个字面：正体取 index 3，粗体（见 `cjk_bold_candidates`）取 index 11。
        if let Some(p) = find_pingfang() {
            v.push((p, 3));
        }
        v.push(("/System/Library/Fonts/Hiragino Sans GB.ttc".to_string(), 0));
        v.push(("/System/Library/Fonts/STHeiti Light.ttc".to_string(), 1));
        v.push((
            "/System/Library/Fonts/Supplemental/Songti.ttc".to_string(),
            6,
        ));
    }
    #[cfg(target_os = "windows")]
    {
        v.push(("C:\\Windows\\Fonts\\msyh.ttc".to_string(), 0));
        v.push(("C:\\Windows\\Fonts\\msyahei.ttc".to_string(), 0));
        v.push(("C:\\Windows\\Fonts\\simhei.ttf".to_string(), 0));
        v.push(("C:\\Windows\\Fonts\\simsun.ttc".to_string(), 0));
    }
    #[cfg(target_os = "linux")]
    {
        for p in [
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/opentype/noto/NotoSansSC-Regular.otf",
            "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
            "/usr/share/fonts/truetype/noto/NotoSansSC-Regular.ttf",
            "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
            "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
            "/usr/share/fonts/truetype/arphic/uming.ttc",
        ] {
            v.push((p.to_string(), 0));
        }
    }
    if !cfg!(target_os = "macos") {
        v.push(("/System/Library/Fonts/Hiragino Sans GB.ttc".to_string(), 0));
        v.push(("/Library/Fonts/Arial Unicode.ttf".to_string(), 0));
    }
    v
}

fn cjk_bold_candidates() -> Vec<(String, u32)> {
    let mut v: Vec<(String, u32)> = Vec::new();
    #[cfg(target_os = "windows")]
    {
        v.push(("C:\\Windows\\Fonts\\msyhbd.ttc".to_string(), 0));
    }
    #[cfg(target_os = "macos")]
    {
        // 优先复用正体已加载的 PingFang.ttc 里的 SC Semibold（index 11，字面表见
        // `cjk_candidates` 的 PingFang 项）：同一文件已被 `font_bytes` 缓存，粗体不再
        // 额外加载一份 53 MB 的 STHeiti Medium.ttc。PingFang 不存在时退回同集合的
        // Hiragino W6（index 2），再不行才用 STHeiti Medium。
        if let Some(p) = find_pingfang() {
            v.push((p, 11));
        }
        v.push(("/System/Library/Fonts/Hiragino Sans GB.ttc".to_string(), 2));
        v.push(("/System/Library/Fonts/STHeiti Medium.ttc".to_string(), 1));
    }
    #[cfg(target_os = "linux")]
    {
        for p in [
            "/usr/share/fonts/opentype/noto/NotoSansCJK-Bold.ttc",
            "/usr/share/fonts/truetype/noto/NotoSansSC-Bold.otf",
            "/usr/share/fonts/truetype/wqy/wqy-microhei.ttc",
        ] {
            v.push((p.to_string(), 0));
        }
    }
    v
}

#[cfg(target_os = "macos")]
fn find_pingfang() -> Option<String> {
    let base = "/System/Library/AssetsV2/com_apple_MobileAsset_Font8";
    let entries = std::fs::read_dir(base).ok()?;
    for e in entries.flatten() {
        let p = e.path().join("AssetData/PingFang.ttc");
        if p.is_file() {
            return Some(p.to_string_lossy().to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{heading_family, ttc_face_count, validate_font_magic};

    #[test]
    fn heading_family_is_named_or_proportional() {
        // 单测不装配字体：`heading_family` 必须安全回退，不能 panic。
        let family = heading_family();
        assert!(
            family == egui::FontFamily::Proportional || matches!(family, egui::FontFamily::Name(_))
        );
    }

    #[test]
    fn accepts_common_font_magics() {
        for magic in [*b"ttcf", *b"OTTO", *b"true", [0, 1, 0, 0]] {
            assert!(super::validate_font_magic(&magic));
        }
    }

    #[test]
    fn ttc_face_count_reads_header_and_ignores_non_collections() {
        assert_eq!(ttc_face_count(b"ttcf\x00\x01\x00\x00\x00\x00\x00\x18"), Some(24));
        assert_eq!(ttc_face_count(b"\x00\x01\x00\x00"), None);
        assert_eq!(ttc_face_count(b"ttcf"), None);
    }

    /// Windows 的只读映射必须与 `fs::read` 读出逐字节一致的切片（长度、内容）。
    #[cfg(target_os = "windows")]
    #[test]
    fn windows_readonly_mapping_matches_file_contents() {
        let path = std::env::temp_dir().join(format!(
            "rust-tunnel-font-map-{}-{}.bin",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let payload: Vec<u8> = (0..4096_u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &payload).unwrap();
        let mapped = super::map_font_file(path.to_str().unwrap()).expect("应能只读映射");
        assert_eq!(mapped.len(), payload.len());
        assert_eq!(mapped, payload.as_slice());
        let _ = std::fs::remove_file(&path);
    }
}

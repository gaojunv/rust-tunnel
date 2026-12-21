use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// 带自清理的临时根目录（不引入 `tempfile` 依赖）。
struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut path = std::env::temp_dir();
        path.push(format!("rt-remote-file-{}-{tag}-{n}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn service(&self) -> FileService {
        FileService::new(self.0.clone())
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn validate_accepts_legal_paths() {
    for ok in ["", "/", "a", "a/b", "/a/b"] {
        assert!(validate_virtual_path(ok).is_ok(), "应接受 {ok:?}");
    }
}

#[test]
fn validate_rejects_illegal_paths() {
    for bad in ["..", "a/../b", "a//b", ".", "a\\b", "C:\\x", "a\0b", "//a"] {
        assert!(validate_virtual_path(bad).is_err(), "应拒绝 {bad:?}");
    }
}

/// 段尾随空格/点、全点段、段内冒号、保留设备名——每条对应一种 Windows 在系统调用层
/// 的归一化行为或 NTFS 特性。规则与平台无关，故本测试在 macOS/Linux 上同样有效。
#[test]
fn validate_rejects_windows_normalization_tricks() {
    let cases = [
        // 段尾随空格：Windows 归一化为 `..`，字面量 `..` 检查拦不住（越狱主力）。
        "a/.. /.. /evil",
        // 段尾随空格（非 `..` 形式）+ 非法段混排。
        "a/./.. ",
        // 全点段：Windows 归一化为 `.`/`..`。
        "...",
        // 尾随空段。
        "a/",
        // NTFS 备用数据流：`:` 之后是隐藏数据流。
        "x:y",
        "file.txt:secret",
        // Windows 保留设备名（含带扩展名形式、忽略大小写）。
        "con",
        "CON.txt",
        "NUL",
        "com1",
        "Lpt9.log",
    ];
    for bad in cases {
        assert!(validate_virtual_path(bad).is_err(), "应拒绝 {bad:?}");
    }
}

/// 正常名字不能被新版段级规则误伤（尤其是**段中间**的空格与点、以点开头的合法名）。
#[test]
fn validate_keeps_normal_names() {
    // 注：形如 `"a /b.txt"` 的路径第一段是 `"a "`，属**尾随空格**，按规则应拒（见上一条
    // 测试）——这里覆盖的是空格在段**中间**或段首的正常名。
    for ok in [
        "a/b.txt",
        "a b/c.txt",
        "a b.txt",
        "a.b",
        "b.txt",
        "..hidden",
        "a..b",
        " b.txt",
    ] {
        assert!(validate_virtual_path(ok).is_ok(), "不应误伤 {ok:?}");
    }
}

/// 纵深防御回归：段级规则也作用于 `canonicalize` 之后的**真实分量**。链接指向根内一个
/// 名为 `a.`（尾随点）的真实目录时，语法层放行 `"link"`，但 `resolve` 的复检会拦下它。
#[cfg(unix)]
#[test]
fn resolve_depth_check_rejects_nonconforming_canonical_component() {
    let temp = TempRoot::new("depth-check");
    let service = temp.service();
    std::fs::create_dir_all(temp.0.join("a.")).unwrap();
    std::os::unix::fs::symlink(temp.0.join("a."), temp.0.join("link")).unwrap();
    assert!(
        service.resolve("link").is_err(),
        "复检应拦下带尾随点的真实分量"
    );
}

/// 共享根**自身**的路径分量不走段级规则：根目录恰好叫 `aux`/`backup.`/含 `:` 时，整个共享
/// 目录不能被判死（段的规则是为**用户可控的虚拟路径**定的，根不是它的一部分）。
///
/// 回归用例：复检曾在整条规范路径上跑，把自己的根前缀也套了进去 → `resolve("")` 直接失败，
/// 于是 `list`、读写、上传全部挂掉。
#[cfg(unix)]
#[tokio::test]
async fn share_root_with_nonconforming_own_segments_is_usable() {
    let temp = TempRoot::new("root-segments");
    // 根自身含两类会被段规则拒绝的分量：`aux.`（Windows 保留名 + 尾随点）、`a:b`（冒号）。
    let root = temp.0.join("aux.").join("a:b");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("f.txt"), b"hi").unwrap();
    let service = FileService::new(root);

    assert!(
        service.resolve("").is_ok(),
        "共享根自身的分量不应被段级规则拒绝"
    );
    let entries = service.list("").await.expect("应能列出共享根");
    assert!(entries.iter().any(|e| e.name == "f.txt"), "根内条目应可见");

    // 根**之下**的虚拟路径分量仍受同一套规则约束（纵深防御没有被削弱）。
    assert!(
        service.resolve("con.txt").is_err(),
        "虚拟路径仍应拒绝保留名"
    );
    assert!(service.resolve("c:evil").is_err(), "虚拟路径仍应拒绝冒号");
}

#[test]
fn resolve_rejects_windows_normalization_tricks() {
    let temp = TempRoot::new("resolve-win");
    let service = temp.service();
    for bad in [
        "a/.. /.. /evil",
        "a/./.. ",
        "...",
        "a/",
        "x:y",
        "con",
        "CON.txt",
    ] {
        assert!(service.resolve(bad).is_err(), "应拒绝 {bad:?}");
    }
}

#[test]
fn resolve_maps_virtual_to_absolute() {
    let temp = TempRoot::new("resolve");
    let service = temp.service();
    std::fs::create_dir_all(temp.0.join("a/b")).unwrap();

    let canonical_root = std::fs::canonicalize(&temp.0).unwrap();
    assert_eq!(service.resolve("").unwrap(), canonical_root);
    assert_eq!(service.resolve("/").unwrap(), canonical_root);
    assert_eq!(
        service.resolve("a/b").unwrap(),
        std::fs::canonicalize(temp.0.join("a/b")).unwrap()
    );
}

#[test]
fn resolve_rejects_sandbox_escapes() {
    let temp = TempRoot::new("escape");
    let service = temp.service();
    for bad in ["..", "a/../../etc", "../outside", "a/../b"] {
        assert!(service.resolve(bad).is_err(), "应拒绝 {bad:?}");
    }
}

#[cfg(unix)]
#[test]
fn resolve_rejects_symlink_escape() {
    let temp = TempRoot::new("symlink");
    let outside = TempRoot::new("outside");
    let service = temp.service();
    std::os::unix::fs::symlink(&outside.0, temp.0.join("escape")).unwrap();

    assert!(service.resolve("escape").is_err(), "符号链接逃逸必须被拒");
}

#[cfg(unix)]
#[tokio::test]
async fn list_skips_symlink_escape() {
    let temp = TempRoot::new("list-symlink");
    let outside = TempRoot::new("list-outside");
    let service = temp.service();
    std::os::unix::fs::symlink(&outside.0, temp.0.join("escape")).unwrap();
    std::fs::write(temp.0.join("keep.txt"), b"hi").unwrap();

    let entries = service.list("").await.unwrap();
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert!(names.contains(&"keep.txt"));
    assert!(!names.contains(&"escape"), "逃逸链接不应被列出");
}

#[tokio::test]
async fn list_orders_dirs_first_and_reports_virtual_paths() {
    let temp = TempRoot::new("list-order");
    let service = temp.service();
    std::fs::create_dir_all(temp.0.join("subdir")).unwrap();
    std::fs::write(temp.0.join("zeta.txt"), b"12345").unwrap();
    std::fs::write(temp.0.join("Alpha.txt"), b"ab").unwrap();

    let entries = service.list("").await.unwrap();
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["subdir", "Alpha.txt", "zeta.txt"]);

    let subdir = &entries[0];
    assert!(subdir.is_dir);
    assert_eq!(subdir.size, 0);
    assert_eq!(subdir.path, "subdir");

    let alpha = entries.iter().find(|e| e.name == "Alpha.txt").unwrap();
    assert!(!alpha.is_dir);
    assert_eq!(alpha.size, 2);
    assert_eq!(alpha.path, "Alpha.txt");
}

#[tokio::test]
async fn list_uses_parent_virtual_prefix() {
    let temp = TempRoot::new("list-nested");
    let service = temp.service();
    std::fs::create_dir_all(temp.0.join("a/b")).unwrap();
    std::fs::write(temp.0.join("a/b/c.txt"), b"x").unwrap();

    let entries = service.list("a/b").await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].path, "a/b/c.txt");
}

/// 列表必须被预算截断，否则一条超大 `FileList` 帧会撞上 `MAX_SESSION_FRAME` 而把会话拆掉。
/// 本测试用 200 字符的长名字把每条估算抬高，几千条即可越过 **字节预算**
/// （而非条目数上限，那个要 10k 文件、太慢）。
#[tokio::test]
async fn list_truncates_to_payload_budget() {
    let temp = TempRoot::new("list-truncate");
    let service = temp.service();
    let total = 3_000usize;
    for i in 0..total {
        std::fs::write(temp.0.join(format!("{i:0>200}")), b"x").unwrap();
    }

    let entries = service.list("").await.unwrap();
    assert!(entries.len() < total, "超预算必须发生截断");
    assert!(entries.len() <= MAX_LIST_ENTRIES, "也不能越过条目数上限");

    // 截断后累计估算载荷必须落在预算内（这正是 warn! 路径也跑过了、没 panic 的证据）。
    let bytes: usize = entries
        .iter()
        .map(|e| LIST_ENTRY_FIXED_BYTES + e.name.len() + e.path.len())
        .sum();
    assert!(
        bytes <= MAX_LIST_PAYLOAD_BYTES,
        "截断后仍在预算内: {bytes} <= {MAX_LIST_PAYLOAD_BYTES}"
    );
}

#[tokio::test]
async fn open_read_returns_exact_bytes() {
    let temp = TempRoot::new("read");
    let service = temp.service();
    let payload = b"hello remote files";
    std::fs::write(temp.0.join("f.bin"), payload).unwrap();

    let (meta, mut file) = service.open_read("f.bin").await.unwrap();
    assert_eq!(meta.name, "f.bin");
    assert_eq!(meta.path, "f.bin");
    assert_eq!(meta.size, payload.len() as u64);

    let mut buf = Vec::new();
    file.read_to_end(&mut buf).await.unwrap();
    assert_eq!(buf, payload);
}

#[tokio::test]
async fn open_read_normalizes_leading_slash() {
    let temp = TempRoot::new("read-normalize");
    let service = temp.service();
    std::fs::write(temp.0.join("f.txt"), b"y").unwrap();
    let (meta, _file) = service.open_read("/f.txt").await.unwrap();
    assert_eq!(meta.path, "f.txt");
}

#[tokio::test]
async fn open_read_rejects_directory() {
    let temp = TempRoot::new("read-dir");
    let service = temp.service();
    std::fs::create_dir_all(temp.0.join("d")).unwrap();
    assert!(service.open_read("d").await.is_err());
}

#[tokio::test]
async fn open_write_creates_intermediate_dirs_and_writes() {
    let temp = TempRoot::new("write");
    let service = temp.service();
    let (meta, mut file) = service.open_write("sub/dir/f.txt", 5).await.unwrap();
    assert_eq!(meta.path, "sub/dir/f.txt");
    assert_eq!(meta.name, "f.txt");
    assert_eq!(meta.size, 5);
    file.write_all(b"hello").await.unwrap();
    file.flush().await.unwrap();
    drop(file);

    let on_disk = std::fs::read(temp.0.join("sub/dir/f.txt")).unwrap();
    assert_eq!(on_disk, b"hello");
}

#[tokio::test]
async fn open_write_rejects_escape_and_creates_nothing() {
    let temp = TempRoot::new("write-escape");
    let service = temp.service();
    assert!(service.open_write("../evil.txt", 3).await.is_err());
    assert!(!std::env::temp_dir().join("evil.txt").exists());
}

#[tokio::test]
async fn open_write_rejects_empty_path() {
    let temp = TempRoot::new("write-empty");
    let service = temp.service();
    assert!(service.open_write("", 3).await.is_err());
    assert!(service.open_write("/", 3).await.is_err());
}

#[tokio::test]
async fn open_write_rejects_existing_directory() {
    let temp = TempRoot::new("write-dir");
    let service = temp.service();
    std::fs::create_dir_all(temp.0.join("d")).unwrap();
    assert!(service.open_write("d", 3).await.is_err());
}

#[tokio::test]
async fn oversize_transfers_are_rejected() {
    let temp = TempRoot::new("oversize");
    let service = temp.service();

    assert!(service
        .open_write("big.bin", MAX_TRANSFER_BYTES + 1)
        .await
        .is_err());

    // 稀疏文件：只声明长度，不实际写 1 TiB（Windows 需先打稀疏标记，见辅助函数）。
    create_sparse_file(&temp.0.join("sparse.bin"), MAX_TRANSFER_BYTES + 1).unwrap();
    assert!(service.open_read("sparse.bin").await.is_err());
}

#[test]
fn to_virtual_round_trips_with_resolve() {
    let temp = TempRoot::new("roundtrip");
    let service = temp.service();
    std::fs::create_dir_all(temp.0.join("a/b")).unwrap();

    for virtual_path in ["", "a", "a/b"] {
        let abs = service.resolve(virtual_path).unwrap();
        let back = to_virtual(service.root(), &abs).unwrap();
        assert_eq!(back, virtual_path, "往返转换失败: {virtual_path:?}");
    }
}

#[test]
fn to_virtual_rejects_outside_path() {
    let temp = TempRoot::new("to-virtual-outside");
    let service = temp.service();
    let outside = TempRoot::new("to-virtual-outside-target");
    assert!(to_virtual(service.root(), &outside.0).is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn open_write_rejects_symlinked_parent_escape() {
    let temp = TempRoot::new("write-symlink");
    let outside = TempRoot::new("write-symlink-outside");
    let service = temp.service();
    std::os::unix::fs::symlink(&outside.0, temp.0.join("link")).unwrap();

    assert!(service.open_write("link/evil.txt", 3).await.is_err());
    assert!(!outside.0.join("evil.txt").exists(), "不得在根外落盘");
}

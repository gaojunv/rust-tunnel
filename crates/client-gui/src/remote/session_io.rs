//! 会话窗口桥的**传输层**（方案 B1 第 3 阶段）：回环 TCP 承载 IPC 消息、共享内存承载帧槽。
//!
//! - [`IpcListener`] / [`HostConn`]：主进程侧（绑定 `127.0.0.1:0`，临时端口经命令行传给子进程）；
//!   [`WindowConn`]：会话窗口子进程侧。两端都在读线程里用 [`session_ipc::read_message`] 按帧
//!   切消息、塞进 `mpsc`，UI 线程用 `try_recv` / `recv_timeout` 消费——写端是 `Mutex<TcpStream>`
//!   （帧桥的 `FrameReady` 由引擎线程直接发，状态/控制由 UI 线程发）。
//! - [`FrameRingWriter`]（主进程）/ [`FrameRingReader`]（子进程）：把 [`super::frame_bridge`] 的
//!   字节布局与三缓冲索引机绑到一块真实的共享内存区上（Windows `CreateFileMappingW` /
//!   `OpenFileMappingW` + `MapViewOfFile`；共享内存里的 `middle` 原子字位于
//!   [`MIDDLE_WORD_OFFSET`]）。
//!
//! # 为什么 IPC 用回环 TCP 而不是命名管道
//!
//! 控制面消息只有输入事件/命令/状态快照（几 KB～几十 KB），TCP 回环足够快且**不用手写
//! Windows 命名管道的重叠 IO / 消息模式**，还能在 macOS 上原样编译（共享内存目前仅 Windows
//! 实现，子进程拆分路径也只在 Windows 启用）。管道与回环一样都只在本机，安全边界同属
//! 「同用户会话」。
//!
//! # 线程模型与生命周期
//!
//! 每个连接起一条命名读线程（`session-ipc-reader`）：对端关闭时读线程退出、发送端随之丢弃，
//! 接收端 `recv_timeout` 返回 `Err(Disconnected)`——调用方据此判定子进程退出/管道断开。发送端
//! 出错（对端已关）时返回 [`IpcError`]，调用方决定是否收尾（通常直接标记桥接已断）。
//!
//! # 共享内存的读写纪律
//!
//! 帧槽是单写者（主进程引擎线程，经 [`FrameRingWriter`] 的互斥锁串行化）单读者（子进程 UI
//! 线程，[`FrameRingReader`]）；槽的交接只经 `middle` 原子字（三缓冲不变量保证写槽永不等于
//! 读者持有的槽，见 `frame_bridge` 模块文档）。共享内存句柄由系统在最后一个句柄关闭后回收
//! （`CreateFileMappingW` 匿名映射带名字：名字随最后一个句柄关闭而释放）。

use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use serde::de::DeserializeOwned;

use super::frame_bridge::{
    read_slot, write_slot, FrameKind, RegionHeader, RegionLayout, RingConsumer, RingProducer,
    SlotHeader, ALIGN, MIDDLE_WORD_OFFSET, PROTO_VERSION, SLOT_COUNT,
};
use super::session_ipc::{read_message, write_message, HostToWindow, IpcError, WindowToHost};

/// 单槽负载容量默认值（34 MiB）：够放 4K RGBA（3840×2160×4 ≈ 31.6 MiB）与任意 4K NV12
/// （约 12.4 MiB）。共享内存按页提交，未写到的页不占物理内存，所以 3 槽区域「声明大、
/// 实占小」。
pub const DEFAULT_SLOT_CAPACITY: u32 = 34 * 1024 * 1024;

// ── 回环 TCP IPC ────────────────────────────────────────────────────

/// 读线程：阻塞按帧读 `T` 并送进通道；对端关闭/读错即退出（通道随之断开）。
fn spawn_reader<T: DeserializeOwned + Send + 'static>(
    stream: TcpStream,
    wake: Option<egui::Context>,
) -> Receiver<T> {
    let (tx, rx) = mpsc::channel();
    let spawned = thread::Builder::new()
        .name("session-ipc-reader".to_owned())
        .spawn(move || {
            let mut reader = stream;
            loop {
                match read_message::<T>(&mut reader) {
                    Ok(msg) => {
                        if tx.send(msg).is_err() {
                            break; // 接收端已丢弃（窗口关闭/桥接释放）
                        }
                        if let Some(ctx) = wake.as_ref() {
                            ctx.request_repaint();
                        }
                    }
                    Err(IpcError::Io(err)) => {
                        // 对端关闭（UnexpectedEof / ConnectionReset）是正常收尾；其它 IO 错记一笔。
                        if err.kind() != io::ErrorKind::UnexpectedEof
                            && err.kind() != io::ErrorKind::ConnectionReset
                        {
                            tracing::debug!(error = %err, "会话窗口 IPC 读线程结束");
                        }
                        break;
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "会话窗口 IPC 收到非法帧，读线程退出");
                        break;
                    }
                }
            }
        });
    if let Err(err) = spawned {
        tracing::error!(error = %err, "无法创建会话窗口 IPC 读线程");
    }
    rx
}

/// 主进程侧的 IPC 监听（回环临时端口）。
pub struct IpcListener {
    listener: TcpListener,
    port: u16,
}

impl IpcListener {
    /// 绑定 `127.0.0.1:0`，返回监听器与系统分配的端口。
    ///
    /// # Errors
    /// 回环端口绑定失败时返回 [`io::Error`]。
    pub fn bind() -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        let port = listener.local_addr()?.port();
        Ok(Self { listener, port })
    }

    /// 子进程要连的回环端口。
    #[must_use]
    pub fn port(&self) -> u16 {
        self.port
    }

    /// 在 `timeout` 内等子进程连上来；超时返回 `TimedOut`。
    ///
    /// # Errors
    /// 等待超时或 accept 失败时返回 [`io::Error`]。
    pub fn accept_timeout(self, timeout: Duration) -> io::Result<HostConn> {
        self.listener.set_nonblocking(true)?;
        let deadline = Instant::now() + timeout;
        loop {
            match self.listener.accept() {
                Ok((stream, _peer)) => return HostConn::from_stream(stream),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "等待会话窗口子进程连接超时",
                        ));
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                Err(err) => return Err(err),
            }
        }
    }
}

/// 主进程侧与一个会话窗口子进程的连接。
pub struct HostConn {
    /// 写半部（`FrameReady` 可能由引擎线程发，故用互斥锁串行化写）。
    writer: Mutex<TcpStream>,
    /// 读线程送来的消息（子进程退出/断开时通道断开）；`Mutex` 使 `HostConn` 满足 `Sync`
    /// （帧通道回调持有 `Arc<HostConn>` 跨线程发 `FrameReady`）。
    rx: Mutex<Receiver<WindowToHost>>,
}

impl HostConn {
    fn from_stream(stream: TcpStream) -> io::Result<Self> {
        // Windows 上 accept 出来的套接字会**继承监听套接字的非阻塞模式**（`accept_timeout`
        // 把 listener 设为 nonblocking 以轮询超时），必须显式恢复阻塞，否则读线程立刻
        // `WouldBlock` 退出（表现为「握手成功但下一帧就断」）。
        stream.set_nonblocking(false)?;
        stream.set_nodelay(true)?;
        let read_half = stream.try_clone()?;
        let rx = spawn_reader::<WindowToHost>(read_half, None);
        Ok(Self {
            writer: Mutex::new(stream),
            rx: Mutex::new(rx),
        })
    }

    /// 发一条消息给子进程。
    ///
    /// # Errors
    /// 编码失败或对端已关闭时返回 [`IpcError`]。
    pub fn send(&self, msg: &HostToWindow) -> Result<(), IpcError> {
        let mut writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        write_message(&mut *writer, msg)
    }

    /// 非阻塞取一条子进程消息。
    ///
    /// # Errors
    /// 没有消息（`Empty`）或对端已断开（`Disconnected`）。
    pub fn try_recv(&self) -> Result<WindowToHost, TryRecvError> {
        self.rx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .try_recv()
    }

    /// 带超时取一条子进程消息。
    ///
    /// # Errors
    /// 超时（`Timeout`）或对端已断开（`Disconnected`）。
    pub fn recv_timeout(&self, timeout: Duration) -> Result<WindowToHost, RecvTimeoutError> {
        self.rx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recv_timeout(timeout)
    }
}

impl Drop for HostConn {
    fn drop(&mut self) {
        // 读线程持有 socket 的一份克隆句柄并阻塞在读上：只 drop 本结构里的句柄不会真正
        // 关闭连接（对端也看不到 EOF）。先 `shutdown(Both)` 让阻塞读立即返回、读线程退出。
        let stream = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = stream.shutdown(std::net::Shutdown::Both);
    }
}

/// 会话窗口子进程侧与主进程的连接。
pub struct WindowConn {
    /// 写半部（输入/命令从 UI 线程发，偶有其它线程，互斥即可）。
    writer: Mutex<TcpStream>,
    /// 读线程送来的消息（`Mutex` 让 `WindowConn` 满足 `Sync`：子进程的 IPC 前端要装进
    /// `Arc<dyn SessionBackend>` 跨线程共享）。
    rx: Mutex<Receiver<HostToWindow>>,
}

impl WindowConn {
    /// 连接主进程的回环端口。
    ///
    /// # Errors
    /// 连接失败或设置 socket 选项失败时返回 [`io::Error`]。
    pub fn connect(port: u16) -> io::Result<Self> {
        Self::connect_inner(port, None)
    }

    /// 同 [`Self::connect`]，但每收到一条消息就调用 `ctx.request_repaint()` 唤醒子进程 UI
    /// 重绘（会话窗口子进程用：帧到达/状态变化要立刻画出来，不能等下一次定时重绘）。
    ///
    /// # Errors
    /// 连接失败或设置 socket 选项失败时返回 [`io::Error`]。
    pub fn connect_waking(port: u16, ctx: egui::Context) -> io::Result<Self> {
        Self::connect_inner(port, Some(ctx))
    }

    fn connect_inner(port: u16, wake: Option<egui::Context>) -> io::Result<Self> {
        let stream = TcpStream::connect(SocketAddr::from(([127, 0, 0, 1], port)))?;
        stream.set_nodelay(true)?;
        let read_half = stream.try_clone()?;
        let rx = spawn_reader::<HostToWindow>(read_half, wake);
        Ok(Self {
            writer: Mutex::new(stream),
            rx: Mutex::new(rx),
        })
    }

    /// 发一条消息给主进程。
    ///
    /// # Errors
    /// 编码失败或对端已关闭时返回 [`IpcError`]。
    pub fn send(&self, msg: &WindowToHost) -> Result<(), IpcError> {
        let mut writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        write_message(&mut *writer, msg)
    }

    /// 非阻塞取一条主进程消息。
    ///
    /// # Errors
    /// 没有消息（`Empty`）或对端已断开（`Disconnected`）。
    pub fn try_recv(&self) -> Result<HostToWindow, TryRecvError> {
        self.rx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .try_recv()
    }

    /// 带超时取一条主进程消息。
    ///
    /// # Errors
    /// 超时（`Timeout`）或对端已断开（`Disconnected`）。
    pub fn recv_timeout(&self, timeout: Duration) -> Result<HostToWindow, RecvTimeoutError> {
        self.rx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recv_timeout(timeout)
    }
}

impl Drop for WindowConn {
    fn drop(&mut self) {
        // 同 `HostConn::drop`：shutdown 唤醒读线程并让对端读到 EOF。
        let stream = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = stream.shutdown(std::net::Shutdown::Both);
    }
}

// ── 共享内存区域 ────────────────────────────────────────────────────

/// 帧桥共享内存区在一端（主进程写端或子进程读端）的映射。
///
/// Windows：`CreateFileMappingW`（写端，页后备匿名映射带名字）或 `OpenFileMappingW`（读端）
/// + `MapViewOfFile`；句柄与视图随 `Drop` 释放。非 Windows 平台目前一律 `Unsupported`
/// （会话窗口子进程拆分路径仅 Windows 启用）。
#[cfg(target_os = "windows")]
pub struct ShmRegion {
    /// 视图首地址。
    base: *mut u8,
    /// 视图字节数。
    len: usize,
    /// 映射对象句柄（`Drop` 关闭）。
    mapping: windows_sys::Win32::Foundation::HANDLE,
}

// SAFETY: `ShmRegion` 只是对一块跨进程共享内存的裸指针包装；并发读写纪律由帧桥三缓冲协议
// 保证（单写者单读者、槽交接经原子字，见模块文档），不依赖 Rust 的引用别名规则跨进程生效。
#[cfg(target_os = "windows")]
unsafe impl Send for ShmRegion {}
#[cfg(target_os = "windows")]
unsafe impl Sync for ShmRegion {}

#[cfg(target_os = "windows")]
impl ShmRegion {
    /// 把名字编码成以 NUL 结尾的 UTF-16。
    fn wide(name: &str) -> Vec<u16> {
        name.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// 写端创建（或打开同名）映射并映射 `len` 字节（零初始化）。调用方负责先写区域头。
    ///
    /// # Errors
    /// 名字为空、长度超过 `u32`、`CreateFileMappingW`/`MapViewOfFile` 失败时返回 [`io::Error`]。
    pub fn create(name: &str, len: usize) -> io::Result<Self> {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Memory::{
            CreateFileMappingW, MapViewOfFile, FILE_MAP_ALL_ACCESS, PAGE_READWRITE,
        };

        if name.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "共享内存名字为空",
            ));
        }
        let len_u32 = u32::try_from(len)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "共享内存长度超出 u32"))?;
        if len_u32 == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "共享内存长度不能为 0",
            ));
        }
        let wide = Self::wide(name);
        // SAFETY: `INVALID_HANDLE_VALUE` + 非空 `wide`（NUL 结尾）= 页后备的命名共享内存；
        // 失败返回空句柄，由 `last_os_error` 报错。
        let mapping = unsafe {
            CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                std::ptr::null(),
                PAGE_READWRITE,
                0,
                len_u32,
                wide.as_ptr(),
            )
        };
        if mapping.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `mapping` 是刚成功创建的映射句柄；`len` ≤ u32::MAX。
        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, len) };
        if view.Value.is_null() {
            let err = io::Error::last_os_error();
            // SAFETY: `mapping` 有效且只关一次。
            unsafe {
                CloseHandle(mapping);
            }
            return Err(err);
        }
        Ok(Self {
            base: view.Value.cast::<u8>(),
            len,
            mapping,
        })
    }

    /// 读端打开已有同名映射并映射 `len` 字节。
    ///
    /// # Errors
    /// 映射不存在、长度非法或 `MapViewOfFile` 失败时返回 [`io::Error`]。
    pub fn open(name: &str, len: usize) -> io::Result<Self> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::Memory::{
            MapViewOfFile, OpenFileMappingW, FILE_MAP_ALL_ACCESS,
        };

        if name.is_empty() || len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "共享内存名字/长度非法",
            ));
        }
        let wide = Self::wide(name);
        // SAFETY: `wide` 以 NUL 结尾；只打开已有映射，不创建。
        let mapping = unsafe { OpenFileMappingW(FILE_MAP_ALL_ACCESS, 0, wide.as_ptr()) };
        if mapping.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `mapping` 有效；按调用方声明的长度映射（实际区域更小时系统会报错）。
        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, len) };
        if view.Value.is_null() {
            let err = io::Error::last_os_error();
            // SAFETY: `mapping` 有效且只关一次。
            unsafe {
                CloseHandle(mapping);
            }
            return Err(err);
        }
        Ok(Self {
            base: view.Value.cast::<u8>(),
            len,
            mapping,
        })
    }

    /// 视图字节数。
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// 只读切片（`start..end` 必须在视图范围内，否则退回空切片——协议层的边界校验在调用前
    /// 已由 [`RegionLayout`] 做掉，这里只做防御）。
    fn slice(&self, start: usize, end: usize) -> &[u8] {
        if start > end || end > self.len {
            return &[];
        }
        // SAFETY: 范围在视图内；返回切片借用 `self`，只要 `self` 活着视图就有效。
        unsafe { std::slice::from_raw_parts(self.base.add(start), end - start) }
    }

    /// 可写切片（调用方必须持有写槽所有权——由 [`FrameRingWriter`] 的互斥锁保证单写者）。
    ///
    /// # Safety
    /// 调用方保证该范围内不存在同时生效的 Rust 引用（写槽归生产方独占）。
    unsafe fn slice_mut(&self, start: usize, end: usize) -> &mut [u8] {
        if start > end || end > self.len {
            return &mut [];
        }
        // SAFETY: 由调用方保证独占；范围在视图内。
        unsafe { std::slice::from_raw_parts_mut(self.base.add(start), end - start) }
    }

    /// 共享内存里的 `middle` 原子字（区域头偏移 [`MIDDLE_WORD_OFFSET`]，对象存活期间有效）。
    fn middle_atomic(&self) -> &std::sync::atomic::AtomicU32 {
        // SAFETY: 偏移 36 是 4 字节对齐且落在区域头 64 字节内；共享内存生命周期与 `self` 相同。
        unsafe {
            &*self
                .base
                .add(MIDDLE_WORD_OFFSET)
                .cast::<std::sync::atomic::AtomicU32>()
        }
    }

    /// 写入区域头字节（写端在发布任何帧之前调用一次）。
    fn write_header(&self, header: &[u8; 64]) {
        // SAFETY: 区域头在视图起始 64 字节内，且写端尚未发布任何帧（无并发读者）。
        let dst = unsafe { self.slice_mut(0, 64) };
        dst.copy_from_slice(header);
    }
}

#[cfg(target_os = "windows")]
impl Drop for ShmRegion {
    fn drop(&mut self) {
        use windows_sys::Win32::System::Memory::{UnmapViewOfFile, MEMORY_MAPPED_VIEW_ADDRESS};
        // SAFETY: `base` 是本实例 MapViewOfFile 的返回值，只在这里解除映射一次；`mapping` 同理。
        unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                Value: self.base.cast(),
            });
        }
        // SAFETY: `mapping` 有效且只关闭一次。
        unsafe {
            windows_sys::Win32::Foundation::CloseHandle(self.mapping);
        }
    }
}

/// 非 Windows 平台占位：共享内存未实现，构造一律返回 `Unsupported`。
#[cfg(not(target_os = "windows"))]
pub struct ShmRegion {
    /// 占位字段（永不构造）。
    _private: (),
}

#[cfg(not(target_os = "windows"))]
impl ShmRegion {
    /// 未实现。
    ///
    /// # Errors
    /// 恒返回 `Unsupported`。
    pub fn create(_name: &str, _len: usize) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "会话窗口共享内存目前仅 Windows 实现",
        ))
    }

    /// 未实现。
    ///
    /// # Errors
    /// 恒返回 `Unsupported`。
    pub fn open(_name: &str, _len: usize) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "会话窗口共享内存目前仅 Windows 实现",
        ))
    }

    /// 视图字节数（占位恒 0）。
    #[must_use]
    pub fn len(&self) -> usize {
        0
    }
}

// ── 帧槽读写端（把帧桥协议绑到共享内存上） ──────────────────────────

/// 主进程侧帧槽写端：负责建区、写区域头，并按三缓冲索引机发布帧。
pub struct FrameRingWriter {
    /// 共享内存视图。
    region: ShmRegion,
    /// 区域布局（槽偏移由它算）。
    layout: RegionLayout,
    /// 生产方索引机（`publish` 需要 `&mut`，用互斥锁串行化多个引擎线程的写）。
    producer: Mutex<RingProducer>,
}

impl FrameRingWriter {
    /// 创建共享内存区域（`payload_capacity = DEFAULT_SLOT_CAPACITY`）并写入区域头。
    ///
    /// # Errors
    /// 布局非法或系统共享内存创建失败时返回 [`io::Error`]。
    pub fn create(name: &str) -> io::Result<Self> {
        Self::create_with_capacity(name, DEFAULT_SLOT_CAPACITY)
    }

    /// 同 [`Self::create`]，容量可指定（单测用小容量）。
    ///
    /// # Errors
    /// 布局非法或系统共享内存创建失败时返回 [`io::Error`]。
    pub fn create_with_capacity(name: &str, payload_capacity: u32) -> io::Result<Self> {
        let layout = RegionLayout::plan(super::frame_bridge::SLOT_COUNT, payload_capacity)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?;
        let region = ShmRegion::create(name, layout.total_len)?;
        let header = RegionHeader::new(&layout, super::frame_bridge::FLAG_NV12_PATCH).encode();
        region.write_header(&header);
        Ok(Self {
            region,
            layout,
            producer: Mutex::new(RingProducer::new()),
        })
    }

    /// 区域布局（随 Hello 的 `WireGeometry` 发给子进程，子进程据此打开同一块内存）。
    #[must_use]
    pub fn layout(&self) -> RegionLayout {
        self.layout
    }

    /// 写一帧并发布（把槽挂到共享 `middle` 原子字上，带新鲜标志）。返回刚写入的槽号。
    ///
    /// # Errors
    /// 槽头非法、平面长度与槽头不符、负载超过槽容量（`PayloadTooLarge`）时返回错误，
    /// 槽内容与交换位都不被改动（发布只在校验与写入全部成功之后）。
    pub fn publish_frame(
        &self,
        header: &SlotHeader,
        plane0: &[u8],
        plane1: &[u8],
    ) -> Result<u8, super::frame_bridge::BridgeError> {
        let mut producer = self.producer.lock().unwrap_or_else(PoisonError::into_inner);
        let slot = producer.slot();
        let offset = self
            .layout
            .slot_offset(slot)
            .ok_or(super::frame_bridge::BridgeError::Invalid("槽号越界"))?;
        let end = offset + self.layout.slot_stride;
        // SAFETY: 写槽归生产方独占（`producer` 互斥锁 + 三缓冲不变量），槽范围在视图内
        // （`offset + stride <= total_len`）。
        let buf = unsafe { self.region.slice_mut(offset, end) };
        write_slot(buf, header, plane0, plane1)?;
        // 写入完成后才发布（AcqRel swap）：保证拿到该槽的读者看到完整负载。
        let _next = producer.publish(self.region.middle_atomic());
        Ok(slot)
    }
}

/// 子进程侧从共享内存取到的一帧（槽头 + 两段负载的拷贝）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceivedFrame {
    /// 取到的槽号。
    pub slot: u8,
    /// 槽头元数据。
    pub header: SlotHeader,
    /// 首段负载（NV12：Y 平面；RGBA：像素）。
    pub plane0: Vec<u8>,
    /// 次段负载（NV12：UV 平面；RGBA：空）。
    pub plane1: Vec<u8>,
}

/// 会话窗口子进程侧帧槽读端：按三缓冲索引机接手最新帧并拷贝出来。
pub struct FrameRingReader {
    /// 共享内存视图。
    region: ShmRegion,
    /// 区域布局（必须与协商的几何一致）。
    layout: RegionLayout,
    /// 消费方索引机。
    consumer: RingConsumer,
}

impl FrameRingReader {
    /// 打开主进程已建好的共享内存区，并校验区域头与协商几何一致。
    ///
    /// # Errors
    /// 映射打不开、区域头非法、或头里的槽数/步长/容量/总长与 `expected` 不一致时返回
    /// [`io::Error`]（`InvalidData`）。
    pub fn open(name: &str, expected: RegionLayout) -> io::Result<Self> {
        let region = ShmRegion::open(name, expected.total_len)?;
        let head = region.slice(0, 64);
        let header = RegionHeader::decode(head)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;
        let stride_ok = usize::try_from(header.slot_stride).ok() == Some(expected.slot_stride);
        let cap_ok =
            usize::try_from(header.payload_capacity).ok() == Some(expected.payload_capacity);
        if header.slot_count != SLOT_COUNT
            || header.version != PROTO_VERSION
            || !stride_ok
            || !cap_ok
            || header.total_len != expected.total_len as u64
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "共享内存区域头与协商的几何不一致",
            ));
        }
        Ok(Self {
            region,
            layout: expected,
            consumer: RingConsumer::new(),
        })
    }

    /// 若交换位上有新帧，接手它并把槽头与两段负载拷贝出来返回；没有新帧返回 `None`。
    ///
    /// # Errors
    /// 槽头非法或负载超过槽容量（被篡改的共享内存）时返回错误。
    pub fn take_latest(
        &mut self,
    ) -> Result<Option<ReceivedFrame>, super::frame_bridge::BridgeError> {
        let middle = self.region.middle_atomic();
        let Some(slot) = self.consumer.acquire(middle) else {
            return Ok(None);
        };
        let offset = self
            .layout
            .slot_offset(slot)
            .ok_or(super::frame_bridge::BridgeError::Invalid("槽号越界"))?;
        let end = offset + self.layout.slot_stride;
        let (header, plane0, plane1) = read_slot(self.region.slice(offset, end))?;
        Ok(Some(ReceivedFrame {
            slot,
            header,
            plane0: plane0.to_vec(),
            plane1: plane1.to_vec(),
        }))
    }

    /// 反复取到没有更新帧为止，只返回最新的一帧（中间帧直接丢弃——画面只关心最新）。
    ///
    /// # Errors
    /// 任一帧槽头非法时返回错误。
    pub fn take_newest(
        &mut self,
    ) -> Result<Option<ReceivedFrame>, super::frame_bridge::BridgeError> {
        let mut newest = None;
        while let Some(frame) = self.take_latest()? {
            newest = Some(frame);
        }
        Ok(newest)
    }
}

/// 帧头种类校验的便捷函数：全帧必须带满帧矩形，补丁不得为全帧（供上层做类型分派）。
#[must_use]
pub fn is_full_frame(header: &SlotHeader) -> bool {
    matches!(header.kind, FrameKind::Nv12Full | FrameKind::Rgba8Full)
}

const _: () = {
    // 布局常量自检：下一行是编译期断言（写错了编译失败而不是运行期越界）。
    assert!(MIDDLE_WORD_OFFSET + 4 <= 64);
    assert!(ALIGN >= 64);
};

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::remote::frame_bridge::BridgeError;
    use crate::remote::session_ipc::{
        accept_hello, accept_hello_ack, host_hello, window_hello_ack, DetachReason, WireGeometry,
    };
    use rust_tunnel_remote::InputEvent;

    /// 每个用例一个唯一共享内存名字。
    fn unique_name(tag: &str) -> String {
        static COUNTER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        format!(
            "Local\\RTWB-test-{}-{}-{}",
            std::process::id(),
            tag,
            COUNTER.fetch_add(1, Ordering::Relaxed)
        )
    }

    fn small_layout() -> RegionLayout {
        RegionLayout::plan(SLOT_COUNT, 64 * 48 * 4).expect("测试布局")
    }

    #[test]
    fn tcp_ipc_handshake_and_bidirectional_messages() {
        let listener = IpcListener::bind().expect("绑定回环端口");
        let port = listener.port();
        let geo = WireGeometry::from_layout(&small_layout());

        let child = thread::spawn(move || {
            let conn = WindowConn::connect(port).expect("子进程连上主进程");
            conn.send(&window_hello_ack()).expect("发 HelloAck");
            // 等 Hello。
            let hello = conn
                .recv_timeout(Duration::from_secs(5))
                .expect("收到 Hello");
            let info = accept_hello(hello).expect("Hello 校验通过");
            assert_eq!(info.session_id, "s1");
            assert_eq!(info.title, "远程会话");
            // 发输入与命令各一条。
            conn.send(&WindowToHost::Input {
                session_id: "s1".to_owned(),
                event: InputEvent::Wheel { dx: 0, dy: 1 },
            })
            .expect("发输入");
            conn.send(&WindowToHost::Command {
                session_id: "s1".to_owned(),
                command: crate::remote::session_ipc::SessionCommand::Ping,
            })
            .expect("发命令");
            // 等 Detach 后返回（drop 连接 → 主进程读端断开）。
            let detach = conn
                .recv_timeout(Duration::from_secs(5))
                .expect("收到 Detach");
            assert!(matches!(
                detach,
                HostToWindow::Detach {
                    reason: DetachReason::SessionEnded
                }
            ));
        });

        let host = listener
            .accept_timeout(Duration::from_secs(5))
            .expect("主进程 accept");
        let ack = host
            .recv_timeout(Duration::from_secs(5))
            .expect("收到 HelloAck");
        accept_hello_ack(ack).expect("HelloAck 校验通过");
        host.send(&host_hello(geo, "s1", "远程会话"))
            .expect("发 Hello");
        let input = host.recv_timeout(Duration::from_secs(5)).expect("收到输入");
        assert!(matches!(input, WindowToHost::Input { .. }));
        let cmd = host.recv_timeout(Duration::from_secs(5)).expect("收到命令");
        assert!(matches!(cmd, WindowToHost::Command { .. }));
        host.send(&HostToWindow::Detach {
            reason: DetachReason::SessionEnded,
        })
        .expect("发 Detach");
        child.join().expect("子进程线程结束");
        // 子进程连接已关：读端在超时内报断开。
        let closed = host.recv_timeout(Duration::from_millis(500));
        assert!(
            matches!(closed, Err(RecvTimeoutError::Disconnected)),
            "对端关闭应报 Disconnected：{closed:?}"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn shm_ring_delivers_latest_frame_across_two_mappings() {
        let name = unique_name("ring");
        let writer = FrameRingWriter::create_with_capacity(&name, 64 * 48 * 4).expect("建区");
        // 同一进程再打开一份映射：等价于子进程的另一视图（同一物理页）。
        let mut reader = FrameRingReader::open(&name, writer.layout()).expect("打开映射");
        assert_eq!(reader.take_newest().expect("空读"), None, "未发布时无帧");

        // 第一帧：NV12 全帧 64×48。
        let h1 = SlotHeader::nv12_full(0, 64, 48, 1, 1000).expect("槽头");
        let y1 = vec![0x11_u8; 64 * 48];
        let uv1 = vec![0x22_u8; 64 * 24];
        let slot = writer.publish_frame(&h1, &y1, &uv1).expect("发布第一帧");
        let got = reader.take_newest().expect("读帧").expect("应取到第一帧");
        assert_eq!(got.slot, slot);
        assert_eq!(got.header, h1);
        assert_eq!(got.plane0, y1);
        assert_eq!(got.plane1, uv1);
        assert!(reader.take_newest().expect("再读").is_none(), "没有新帧");

        // 连发三帧不读：只拿到最新一帧（序号 4）。
        for seq in 2..=4_u64 {
            let h = SlotHeader::nv12_full(0, 64, 48, seq, 1000 + seq).expect("槽头");
            writer.publish_frame(&h, &y1, &uv1).expect("发布");
        }
        let newest = reader.take_newest().expect("读帧").expect("应有新帧");
        assert_eq!(newest.header.seq, 4, "最新帧胜出");
        assert!(reader.take_newest().expect("再读").is_none());

        // RGBA 全帧与补丁帧也走通。
        let rgba = SlotHeader::rgba_full(2, 32, 24, 5, 2000).expect("槽头");
        let pixels = vec![0x33_u8; 32 * 24 * 4];
        writer
            .publish_frame(&rgba, &pixels, &[])
            .expect("发布 RGBA");
        let got = reader.take_newest().expect("读帧").expect("RGBA 帧");
        assert_eq!(got.header, rgba);
        assert_eq!(got.plane0, pixels);
        assert!(got.plane1.is_empty());

        let patch = SlotHeader::nv12_patch(0, 64, 48, (16, 8, 32, 16), 6, 3000).expect("槽头");
        let py = vec![0x44_u8; 32 * 16];
        let puv = vec![0x55_u8; 32 * 8];
        writer.publish_frame(&patch, &py, &puv).expect("发布补丁");
        let got = reader.take_newest().expect("读帧").expect("补丁帧");
        assert_eq!(got.header, patch);
        assert_eq!(got.plane0, py);
        assert_eq!(got.plane1, puv);
        assert!(!is_full_frame(&got.header));

        // 负载超容量：拒绝且不发布（交换位保持没有新帧）。
        let big = SlotHeader::nv12_full(0, 128, 96, 7, 4000).expect("槽头");
        let err = writer
            .publish_frame(&big, &vec![0_u8; 128 * 96], &vec![0_u8; 128 * 48])
            .expect_err("超容量应拒绝");
        assert!(matches!(err, BridgeError::PayloadTooLarge { .. }));
        assert!(
            reader.take_newest().expect("读帧").is_none(),
            "失败不得发布"
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn shm_open_rejects_missing_region_and_mismatched_geometry() {
        let layout = small_layout();
        // 不存在的名字。
        let err = FrameRingReader::open("Local\\RTWB-does-not-exist-123456", layout)
            .map(|_| ())
            .expect_err("不存在的区域应报错");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        // 几何不一致：用另一个容量建区，按原布局去开 → InvalidData。
        let name = unique_name("mismatch");
        let _writer =
            FrameRingWriter::create_with_capacity(&name, 64 * 48 * 4 + 4096).expect("建区");
        let err = FrameRingReader::open(&name, layout)
            .map(|_| ())
            .expect_err("几何不一致应报错");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn shm_region_create_open_share_bytes_and_middle_word() {
        let name = unique_name("raw");
        let len = 4096;
        let a = ShmRegion::create(&name, len).expect("创建");
        let b = ShmRegion::open(&name, len).expect("打开");
        assert_eq!(a.len(), len);
        assert_eq!(b.len(), len);
        // 写端写一个 middle 字，读端能读到同一物理页。
        a.middle_atomic().store(0x8000_0002, Ordering::Release);
        assert_eq!(b.middle_atomic().load(Ordering::Acquire), 0x8000_0002);
        assert_eq!(MIDDLE_WORD_OFFSET, 36);
        drop(a);
        drop(b);
        // 最后一个句柄关闭后再开应失败（名字随对象释放）。
        assert!(ShmRegion::open(&name, len).is_err());
    }

    #[test]
    fn full_frame_helper_distinguishes_kinds() {
        let full = SlotHeader::nv12_full(0, 64, 48, 1, 0).expect("槽头");
        let rgba = SlotHeader::rgba_full(0, 64, 48, 1, 0).expect("槽头");
        let patch = SlotHeader::nv12_patch(0, 64, 48, (0, 0, 32, 16), 1, 0).expect("槽头");
        assert!(is_full_frame(&full));
        assert!(is_full_frame(&rgba));
        assert!(!is_full_frame(&patch));
    }
}

//! DXGI Desktop Duplication 采集后端。
//!
//! WGC 不可用时的回退路径。按 HMONITOR 找到它所属的 `IDXGIAdapter`/`IDXGIOutput`，
//! 在**同一块适配器**上建 D3D11 设备，再 `IDXGIOutput1::DuplicateOutput`。
//!
//! # 无新帧与错误恢复
//!
//! - `AcquireNextFrame` 超时（`DXGI_ERROR_WAIT_TIMEOUT`）不是致命错误：首帧最多
//!   等 [`FIRST_FRAME_TIMEOUT`]，之后每次最多等 [`NEXT_FRAME_POLL_TIMEOUT`]，超时
//!   就复用上一帧；只有在**从未采到过帧**时才报错。
//! - [`CaptureSource::capture_texture_with_change`] 把「超时/只有指针更新」如实报成
//!   [`ChangeReport::unchanged`]；拿到桌面资源后还会过一遍 [`super::change`] 的像素级检测
//!   （DXGI 的「有新帧」仍可能是内容不变的帧）。两层都通过才返回 `changed == true`，
//!   并附带变化面积。
//! - `DXGI_ERROR_ACCESS_LOST`（切换分辨率/HDR/安全桌面、显卡驱动重置等）会触发
//!   一次重建：重新枚举该 HMONITOR 的输出并 `DuplicateOutput`，然后重试一次；
//!   重试仍失败才把错误交给调用方。

use super::hdr::HdrToSdr;
use super::{
    create_pool_texture, find_output, texture_dimensions, BgraReader, CaptureBackend,
    CaptureCounters, CaptureSource, CapturedFrame, CapturedTexture, ChangeReport, DirtyGrid,
    MonitorInfo, SourceFormats, TexturePool, FIRST_FRAME_TIMEOUT, NEXT_FRAME_POLL_TIMEOUT,
};
use crate::d3d11;
use crate::WinVideoError;
use std::sync::Arc;
use windows::core::Interface as _;
use windows::Win32::Graphics::Direct3D11::{ID3D11Texture2D, D3D11_TEXTURE2D_DESC};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_TYPE, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIOutput, IDXGIOutput1, IDXGIOutput5, IDXGIOutput6, IDXGIOutputDuplication,
    IDXGIResource, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
};
use windows::Win32::Graphics::Gdi::HMONITOR;

// SAFETY: `HMONITOR` 是进程级显示器句柄（不指向线程局部数据），Win32 允许在任意
// 线程使用；其余字段（D3D11/DXGI COM 对象）本身都实现 `Send`。
unsafe impl Send for DxgiSource {}

/// DXGI Desktop Duplication 采集源。
struct DxgiSource {
    /// 设备建在显示器所属适配器上。
    d3d: Arc<d3d11::D3d11>,
    /// 当前复制会话。
    duplication: IDXGIOutputDuplication,
    /// 目标显示器，重建时用它重新匹配输出。
    hmonitor: HMONITOR,
    /// BGRA 读回器（staging 纹理缓存）。
    reader: BgraReader,
    /// 当前复制会话是否是「跳过 `DuplicateOutput1`」的 legacy 模式（重建时保持）。
    legacy: bool,
    /// 目标显示器的 GDI 设备名（`\\.\DISPLAY1`）。HDR 转换器用它查 SDR 白点：
    /// scRGB 只在 `reopen`/重建时才会重查，而 SDR 白点（「SDR 内容亮度」滑块）
    /// 在会话中可以随时变化。
    device_name: String,
    /// 目标显示器当前是否 HDR 输出（决定 `DuplicateOutput1` 请求 FP16 还是 BGRA8）。
    hdr_output: bool,
    /// 是否已提示过「HDR 输出却拿到 BGRA8」（只提示一次，避免每帧刷日志）。
    warned_hdr_bgra8: bool,
    /// 最近一次成功采集的帧。
    last: Option<CapturedFrame>,
    /// 持久 BGRA 纹理池（GPU 路径）；尺寸/格式变化时重建。
    textures: Option<TexturePool>,
    /// 像素级变化检测（GPU 路径）。DXGI 的「超时」已是很好的合成器信号，这里再兜一层：
    /// 只有指针更新、或桌面帧内容其实没变时，仍然值得跳过编码。
    change: super::change::TextureChangeTracker,
    /// 最近一次 GPU 采集结果（无新帧时返回它的克隆）。
    last_texture: Option<CapturedTexture>,
    /// 「超时 / 无新帧 / 复用上一帧」的累计次数（[`CaptureCounters::no_new_frame`]）。
    no_new_frame: u64,
    /// 经 HDR→SDR 色调映射的帧数（[`CaptureCounters::hdr_frames`]）。
    hdr_frames: u64,
    /// HDR（FP16 scRGB）→ SDR BGRA8 色调映射器；只有桌面是 HDR 时才会构造。
    ///
    /// 为什么需要它：无人值守实例（SYSTEM）用不了 WGC，回退 DXGI 后 HDR 显示器
    /// 拿到的是 `R16G16B16A16_FLOAT`（即使 `DuplicateOutput1` 请求了 BGRA8，DWM
    /// 也不做色调映射）。修复前这里直接判「格式不受支持」，实例回退 GDI `BitBlt`
    /// 实测 **~200 ms/帧、4 fps**。
    hdr: Option<HdrToSdr>,
    /// CPU 回读路径的 HDR 中间纹理（BGRA8，尺寸变化重建）。
    ///
    /// `capture()`（CPU 回读）在 HDR 桌面上同样要先做一次色调映射，否则
    /// `BgraReader` 会因 FP16 格式报错；GPU 路径不经过它。
    hdr_bgra: Option<(u32, u32, ID3D11Texture2D)>,
}

/// `AcquireNextFrame` 的一次结果（把「超时/丢失」从错误路径里分出来）。
enum Acquired {
    /// 成功拿到（可能为空的）桌面资源。
    Resource(Option<IDXGIResource>),
    /// 超时内没有新帧。
    Timeout,
    /// 复制会话失效，需要重建。
    AccessLost,
}

impl CaptureSource for DxgiSource {
    fn backend(&self) -> CaptureBackend {
        CaptureBackend::Dxgi
    }

    fn capture(&mut self) -> Result<CapturedFrame, WinVideoError> {
        match self.acquire()? {
            Acquired::Resource(resource) => self.finish_capture(resource.as_ref()),
            Acquired::Timeout => self.reuse("超时内没有新帧"),
            Acquired::AccessLost => {
                tracing::warn!("DXGI 桌面复制会话失效（ACCESS_LOST），尝试重建");
                self.rebuild()?;
                match self.acquire()? {
                    Acquired::Resource(resource) => self.finish_capture(resource.as_ref()),
                    Acquired::Timeout => self.reuse("重建后超时内没有新帧"),
                    Acquired::AccessLost => self.reuse("重建后再次 ACCESS_LOST"),
                }
            }
        }
    }

    fn capture_texture(&mut self) -> Result<CapturedTexture, WinVideoError> {
        self.capture_texture_with_dirty()
            .map(|(texture, _, _)| texture)
    }

    fn capture_texture_with_change(
        &mut self,
    ) -> Result<(CapturedTexture, ChangeReport), WinVideoError> {
        self.capture_texture_with_dirty()
            .map(|(texture, report, _)| (texture, report))
    }

    fn capture_texture_with_dirty(
        &mut self,
    ) -> Result<(CapturedTexture, ChangeReport, Option<DirtyGrid>), WinVideoError> {
        match self.acquire()? {
            Acquired::Resource(resource) => self.finish_texture(resource.as_ref()),
            // 超时复用上一帧时**不给网格**：陈旧的格点会让补丁模式覆盖错画面。
            Acquired::Timeout => self
                .reuse_texture("超时内没有新帧")
                .map(|texture| (texture, ChangeReport::unchanged(), None)),
            Acquired::AccessLost => {
                tracing::warn!("DXGI 桌面复制会话失效（ACCESS_LOST），尝试重建");
                self.rebuild()?;
                match self.acquire()? {
                    Acquired::Resource(resource) => self.finish_texture(resource.as_ref()),
                    Acquired::Timeout => self
                        .reuse_texture("重建后超时内没有新帧")
                        .map(|texture| (texture, ChangeReport::unchanged(), None)),
                    Acquired::AccessLost => self
                        .reuse_texture("重建后再次 ACCESS_LOST")
                        .map(|texture| (texture, ChangeReport::unchanged(), None)),
                }
            }
        }
    }

    fn device(&self) -> Option<Arc<d3d11::D3d11>> {
        Some(self.d3d.clone())
    }

    fn stats(&self) -> CaptureCounters {
        CaptureCounters {
            no_new_frame: self.no_new_frame,
            hdr_frames: self.hdr_frames,
        }
    }
}

impl DxgiSource {
    /// 等待并取下一帧。
    fn acquire(&mut self) -> Result<Acquired, WinVideoError> {
        let timeout = if self.last.is_some() || self.last_texture.is_some() {
            NEXT_FRAME_POLL_TIMEOUT
        } else {
            FIRST_FRAME_TIMEOUT
        };
        let timeout_ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        // SAFETY: `duplication` 有效；`info`/`resource` 都是栈上输出参数。
        match unsafe {
            self.duplication
                .AcquireNextFrame(timeout_ms, &raw mut info, &raw mut resource)
        } {
            Ok(()) => Ok(Acquired::Resource(resource)),
            Err(err) if err.code() == DXGI_ERROR_WAIT_TIMEOUT => Ok(Acquired::Timeout),
            Err(err) if err.code() == DXGI_ERROR_ACCESS_LOST => Ok(Acquired::AccessLost),
            Err(err) => Err(WinVideoError::Capture(format!(
                "AcquireNextFrame 失败: {err}"
            ))),
        }
    }

    /// 读取已获取的帧，然后无条件 `ReleaseFrame`。
    fn finish_capture(
        &mut self,
        resource: Option<&IDXGIResource>,
    ) -> Result<CapturedFrame, WinVideoError> {
        // 先读，再无条件 ReleaseFrame；读取失败也必须释放，否则下一次
        // AcquireNextFrame 会一直失败。故这里不能用 `?` 提前返回。
        //
        // `resource == None` 表示本次只有指针更新、没有新的桌面图像（或首帧尚未
        // 就绪）：不做读回，交给 `reuse` 决定复用上一帧还是报错。
        let read = match resource {
            Some(resource) => self.read_resource(resource).map(Some),
            None => Ok(None),
        };
        // SAFETY: `AcquireNextFrame` 成功后必须配对调用 `ReleaseFrame`（即使读取失败）。
        let released = unsafe { self.duplication.ReleaseFrame() };
        let frame = read?;
        if let Err(err) = released {
            return Err(WinVideoError::Capture(format!("ReleaseFrame 失败: {err}")));
        }
        match frame {
            Some(frame) => {
                self.last = Some(frame.clone());
                Ok(frame)
            }
            None => self.reuse("本次只有指针更新，没有新的桌面图像"),
        }
    }

    /// 把桌面资源读成紧凑 BGRA（不负责 `ReleaseFrame`）。
    fn read_resource(&mut self, resource: &IDXGIResource) -> Result<CapturedFrame, WinVideoError> {
        let texture: ID3D11Texture2D = resource
            .cast()
            .map_err(|err| WinVideoError::Capture(format!("桌面资源转 D3D11 纹理失败: {err}")))?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `texture` 是刚取到的有效纹理；`desc` 指向本栈帧。
        unsafe { texture.GetDesc(&raw mut desc) };
        let read = if desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT {
            // HDR 桌面：先色调映射到 BGRA8，再走既有的 BGRA 回读。这条是 CPU 路径
            // （VP9/编码器不支持 GPU 输入时的降级），每帧多一次 GPU 转换 + 回读，
            // 但远好于退回 GDI BitBlt 的 200 ms。
            let target = self.hdr_bgra_texture(desc.Width, desc.Height)?;
            self.hdr_converter()?.convert(&texture, &target)?;
            self.hdr_frames = self.hdr_frames.saturating_add(1);
            self.reader
                .read(&self.d3d.device, &self.d3d.context, &target)
        } else {
            if self.hdr_output && !self.warned_hdr_bgra8 {
                self.warned_hdr_bgra8 = true;
                tracing::warn!(
                    "HDR 输出却拿到 BGRA8 复制面，远端画面可能偏亮（DWM 未按 SDR 白点归一化）"
                );
            }
            self.reader
                .read(&self.d3d.device, &self.d3d.context, &texture)
        };
        let (width, height, bgra) = read?;
        Ok(CapturedFrame {
            width,
            height,
            bgra,
            backend: CaptureBackend::Dxgi,
        })
    }

    /// 取得（或按尺寸重建）CPU 回读路径的 HDR 中间 BGRA 纹理。
    fn hdr_bgra_texture(
        &mut self,
        width: u32,
        height: u32,
    ) -> Result<ID3D11Texture2D, WinVideoError> {
        let stale = self
            .hdr_bgra
            .as_ref()
            .is_none_or(|(cached_width, cached_height, _)| {
                *cached_width != width || *cached_height != height
            });
        if stale {
            let texture =
                create_pool_texture(&self.d3d.device, width, height, DXGI_FORMAT_B8G8R8A8_UNORM)?;
            self.hdr_bgra = Some((width, height, texture));
        }
        self.hdr_bgra
            .as_ref()
            .map(|(_, _, texture)| texture.clone())
            .ok_or_else(|| WinVideoError::Config("HDR 中间纹理缺失".to_owned()))
    }

    /// 取得（或惰性构造）HDR→SDR 转换器。
    ///
    /// 构造失败（`d3dcompiler_47.dll` 缺失或着色器编译失败）时错误会一路交给
    /// 调用方，由上层回退 GDI `BitBlt`——与修复前一致，不会把采集链路弄断。
    fn hdr_converter(&mut self) -> Result<&mut HdrToSdr, WinVideoError> {
        if self.hdr.is_none() {
            self.hdr = Some(HdrToSdr::new(&self.d3d, Some(&self.device_name))?);
        }
        self.hdr
            .as_mut()
            .ok_or_else(|| WinVideoError::Config("HDR 转换器缺失".to_owned()))
    }

    /// 读取已获取的桌面资源到池纹理，然后无条件 `ReleaseFrame`。
    ///
    /// **必须在 `ReleaseFrame` 之前完成拷贝**：DXGI 会在释放后复用那张桌面纹理。
    fn finish_texture(
        &mut self,
        resource: Option<&IDXGIResource>,
    ) -> Result<(CapturedTexture, ChangeReport, Option<DirtyGrid>), WinVideoError> {
        let copied = match resource {
            Some(resource) => self.copy_resource(resource).map(Some),
            None => Ok(None),
        };
        // SAFETY: `AcquireNextFrame` 成功后必须配对调用 `ReleaseFrame`（即使拷贝失败）。
        let released = unsafe { self.duplication.ReleaseFrame() };
        let texture = copied?;
        if let Err(err) = released {
            return Err(WinVideoError::Capture(format!("ReleaseFrame 失败: {err}")));
        }
        match texture {
            Some(texture) => {
                // 真的拷到了桌面图像，再用像素级检测确认**内容**是否变化，并拿到脏格点
                // 网格供补丁模式使用。
                let (report, grid) = self.change.changed_with_grid(&self.d3d, &texture);
                self.last_texture = Some(texture.clone());
                Ok((texture, report, grid))
            }
            // 只有指针更新、没有新的桌面图像：复用上一张，且告诉上层别编码（也没有网格）。
            None => self
                .reuse_texture("本次只有指针更新，没有新的桌面图像")
                .map(|texture| (texture, ChangeReport::unchanged(), None)),
        }
    }

    /// 把桌面资源拷贝到池纹理（不负责 `ReleaseFrame`）。
    ///
    /// SDR 桌面是 `CopyResource`；HDR 桌面（源为 FP16 scRGB）先经 [`HdrToSdr`]
    /// 色调映射到 **BGRA8** 池纹理——池按 BGRA8 建，下游（变化检测 / NVENC / MFT /
    /// wgpu 上屏）拿到的仍是与 SDR 桌面完全相同的格式。
    fn copy_resource(
        &mut self,
        resource: &IDXGIResource,
    ) -> Result<CapturedTexture, WinVideoError> {
        let source: ID3D11Texture2D = resource
            .cast()
            .map_err(|err| WinVideoError::Capture(format!("桌面资源转 D3D11 纹理失败: {err}")))?;
        let ((width, height), format) = texture_dimensions(&source, SourceFormats::AllowHdr)?;
        let hdr = format == DXGI_FORMAT_R16G16B16A16_FLOAT;
        // HDR 输出上拿到 BGRA8 意味着驱动没按请求给 FP16：这种 8 位面是「scRGB 线性
        // 直接 sRGB 编码、在 SDR 白点之前的 1.0 截断」，浅灰被抬亮、亮部压平。日志
        // 一次即可（每帧刷会淹没现场），排障时据此确认是否要绕过驱动。
        if !hdr && self.hdr_output && !self.warned_hdr_bgra8 {
            self.warned_hdr_bgra8 = true;
            tracing::warn!(
                "HDR 输出却拿到 BGRA8 复制面，远端画面可能偏亮（DWM 未按 SDR 白点归一化）"
            );
        }

        // HDR 源：池纹理按 BGRA8 建（色调映射的输出格式）；SDR 源沿用原格式
        // （可能是 `_SRGB`，`CopyResource` 要求源/目标格式一致）。
        let pool_format = if hdr {
            DXGI_FORMAT_B8G8R8A8_UNORM
        } else {
            format
        };
        if self
            .textures
            .as_ref()
            .is_none_or(|pool| !pool.matches(width, height, pool_format))
        {
            self.textures = Some(TexturePool::new(
                &self.d3d.device,
                width,
                height,
                pool_format,
            )?);
        }
        let pool = self
            .textures
            .as_ref()
            .ok_or_else(|| WinVideoError::Config("DXGI 纹理池缺失".to_owned()))?;
        let (lease, target) = pool.acquire(&self.d3d.device)?;

        if hdr {
            // 必须在 ReleaseFrame 之前完成：DXGI 释放后会复用那张桌面纹理。
            self.hdr_converter()?.convert(&source, &target)?;
            self.hdr_frames = self.hdr_frames.saturating_add(1);
        } else {
            // SAFETY: 两张纹理在同一设备上、尺寸与格式一致；拷贝在立即上下文上
            // 同步完成，必须在 ReleaseFrame 之前。
            unsafe { self.d3d.context.CopyResource(&target, &source) };
        }

        Ok(CapturedTexture {
            device: self.d3d.clone(),
            texture: target,
            subresource: 0,
            width,
            height,
            lease,
        })
    }

    /// 复用上一帧；从未采到过帧时把原因报给调用方。
    ///
    /// 真正走到「复用」时记一次 [`CaptureCounters::no_new_frame`]——桌面静止
    /// （`AcquireNextFrame` 超时 / 只有指针更新）是正常现象，不是采集失败。
    fn reuse(&mut self, reason: &str) -> Result<CapturedFrame, WinVideoError> {
        match &self.last {
            Some(frame) => {
                self.no_new_frame = self.no_new_frame.saturating_add(1);
                Ok(frame.clone())
            }
            None => Err(WinVideoError::Capture(format!(
                "DXGI: {reason}，且还没有任何已采集帧"
            ))),
        }
    }

    /// 复用上一张 GPU 纹理；从未采到过帧时把原因报给调用方。
    fn reuse_texture(&mut self, reason: &str) -> Result<CapturedTexture, WinVideoError> {
        match &self.last_texture {
            Some(texture) => {
                self.no_new_frame = self.no_new_frame.saturating_add(1);
                Ok(texture.clone())
            }
            None => Err(WinVideoError::Capture(format!(
                "DXGI: {reason}，且还没有任何已采集的 GPU 纹理"
            ))),
        }
    }

    /// 会话失效后重建 `DuplicateOutput`。
    fn rebuild(&mut self) -> Result<(), WinVideoError> {
        let matched = find_output(self.hmonitor)?;
        let dxgi_device: IDXGIDevice = self.d3d.device.cast().map_err(|err| {
            WinVideoError::Capture(format!("D3D11 设备转 IDXGIDevice 失败: {err}"))
        })?;
        self.hdr_output = output_is_hdr(&matched.output);
        self.duplication = create_duplication(&matched.output, &dxgi_device, self.legacy)
            .map_err(|err| WinVideoError::Capture(format!("重建失败: {err}")))?;
        Ok(())
    }
}

/// 创建桌面复制会话。
///
/// 优先 `IDXGIOutput5::DuplicateOutput1` 并**按显示器是否 HDR 显式请求格式**：
/// SDR 输出要 `B8G8R8A8_UNORM`；HDR 输出要 `R16G16B16A16_FLOAT`（scRGB）。HDR
/// 桌面上即使请求 BGRA8，DWM 也可能给一张「线性值直接 sRGB 编码、在 1.0 截断」
/// 的 8 位面——真机实测 SDR 128 灰变成 225、亮部压平，远端画面泛白；FP16 面带
/// 完整范围，交给 [`HdrToSdr`] 按 SDR 白点还原成 SDR。
///
/// 拿不到 `IDXGIOutput5`/`DuplicateOutput1` 失败时退回 `DuplicateOutput`：**无人
/// 值守实例（SYSTEM）在 HDR 桌面上 `DuplicateOutput1` 会失败**（真机日志回退到了
/// `DuplicateOutput`，随后拿到 FP16），探针用 `legacy` 开关复现那条路径。
/// `legacy` 为 true 时直接走 `DuplicateOutput`。
fn create_duplication(
    output: &IDXGIOutput,
    device: &IDXGIDevice,
    legacy: bool,
) -> Result<IDXGIOutputDuplication, WinVideoError> {
    if !legacy {
        match output.cast::<IDXGIOutput5>() {
            Ok(output5) => {
                // HDR 输出**必须显式要 FP16**：DWM 对 HDR 桌面也可能给 BGRA8，
                // 但那种 8 位面是「scRGB 线性值直接做 sRGB 编码、按 SDR 白点前的
                // 1.0 截断」——浅灰被抬到近白、亮部全部压平（真机实测 SDR 128 灰
                // 会变成 225），从它反推 SDR 已经丢信息。FP16 面带完整 scRGB 范围，
                // 由 HDR→SDR 转换器按 SDR 白点还原。
                let hdr = output_is_hdr(output);
                let formats: &[DXGI_FORMAT] = if hdr {
                    &[DXGI_FORMAT_R16G16B16A16_FLOAT]
                } else {
                    &[DXGI_FORMAT_B8G8R8A8_UNORM]
                };
                // SAFETY: `output5`/`device` 有效且同属一块适配器；flags 必须为 0。
                match unsafe { output5.DuplicateOutput1(device, 0, formats) } {
                    Ok(duplication) => {
                        tracing::debug!(hdr, "DXGI 复制会话已建立");
                        return Ok(duplication);
                    }
                    Err(err) => {
                        tracing::debug!(error = %err, "DuplicateOutput1 失败，回退 DuplicateOutput");
                    }
                }
            }
            Err(err) => {
                tracing::debug!(error = %err, "IDXGIOutput 不支持 IDXGIOutput5，回退 DuplicateOutput");
            }
        }
    }
    let output1: IDXGIOutput1 = output.cast().map_err(|err| {
        WinVideoError::Capture(format!("IDXGIOutput 转 IDXGIOutput1 失败: {err}"))
    })?;
    // SAFETY: `output1`/`device` 有效且同属一块适配器。
    unsafe { output1.DuplicateOutput(device) }
        .map_err(|err| WinVideoError::Capture(format!("DuplicateOutput 失败: {err}")))
}

/// 显示器当前是否处于 HDR（高级颜色）输出。
///
/// 用 DXGI 的色彩空间判断：`RGB_FULL_G10`（scRGB）与 `G2084`（HDR10/PQ）都是
/// HDR 输出；拿不到 `IDXGIOutput6` 时按 SDR 处理（只影响请求的复制格式）。
fn output_is_hdr(output: &IDXGIOutput) -> bool {
    let Ok(output6) = output.cast::<IDXGIOutput6>() else {
        return false;
    };
    // SAFETY: `output6` 有效；`GetDesc1` 只写返回结构。
    let Ok(desc) = (unsafe { output6.GetDesc1() }) else {
        return false;
    };
    is_hdr_color_space(desc.ColorSpace)
}

/// DXGI 色彩空间是否代表 HDR 桌面输出。
fn is_hdr_color_space(space: DXGI_COLOR_SPACE_TYPE) -> bool {
    space == windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709
        || space.0 == 12
        || space.0 == 14
}

/// 打开指定显示器的 DXGI Desktop Duplication 采集源。
pub(super) fn open(monitor: &MonitorInfo) -> Result<Box<dyn CaptureSource>, WinVideoError> {
    open_with(monitor, false)
}

/// 打开采集源；`legacy` 为 true 时跳过 `DuplicateOutput1`，直接用 `DuplicateOutput`。
///
/// 无人值守实例（SYSTEM）在 HDR 桌面上就会落到 legacy 路径并拿到 FP16，探针靠它
/// 复现同一条路径（见 [`create_duplication`] 的说明）。
pub(super) fn open_with(
    monitor: &MonitorInfo,
    legacy: bool,
) -> Result<Box<dyn CaptureSource>, WinVideoError> {
    let matched = find_output(monitor.hmonitor)?;
    let d3d = Arc::new(d3d11::create(Some(matched.adapter_index))?);
    let dxgi_device: IDXGIDevice = d3d
        .device
        .cast()
        .map_err(|err| WinVideoError::Capture(format!("D3D11 设备转 IDXGIDevice 失败: {err}")))?;
    let duplication = create_duplication(&matched.output, &dxgi_device, legacy)?;

    tracing::info!(
        monitor = %monitor.device_name,
        adapter = %d3d.adapter.name,
        legacy,
        "DXGI 桌面复制采集源已打开"
    );
    Ok(Box::new(DxgiSource {
        d3d,
        duplication,
        hmonitor: monitor.hmonitor,
        legacy,
        device_name: monitor.device_name.clone(),
        hdr_output: output_is_hdr(&matched.output),
        warned_hdr_bgra8: false,
        reader: BgraReader::default(),
        last: None,
        textures: None,
        change: super::change::TextureChangeTracker::new(),
        last_texture: None,
        no_new_frame: 0,
        hdr_frames: 0,
        hdr: None,
        hdr_bgra: None,
    }))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    /// HDR 色彩空间（scRGB `G10`、HDR10 `G2084`）与 SDR 的判定必须稳定：
    /// 它决定 `DuplicateOutput1` 请求 FP16 还是 BGRA8，也决定 HDR 转换器是否启用。
    #[test]
    fn hdr_color_spaces_are_detected() {
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709, DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
            DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
        };
        assert!(is_hdr_color_space(DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709));
        assert!(is_hdr_color_space(
            DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
        ));
        // 12 = RGB_FULL_G2084_NONE_P2020、14 = RGB_STUDIO_G2084_NONE_P2020。
        assert!(is_hdr_color_space(DXGI_COLOR_SPACE_TYPE(14)));
        assert!(!is_hdr_color_space(DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709));
        assert!(!is_hdr_color_space(DXGI_COLOR_SPACE_TYPE(0)));
    }
}

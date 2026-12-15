//! HDR（scRGB / FP16）桌面帧 → SDR BGRA8 的 GPU 色调映射。
//!
//! # 为什么需要它
//!
//! 无人值守实例（SYSTEM，控制台会话的 `Default` 桌面）用不了 WGC：真机日志是
//! `WGC 支持性查询失败: 指定的服务未安装 (0x80070424)`（SYSTEM 进程的 WGC 限制，
//! 不是本模块要解决的问题）。回退到 DXGI Desktop Duplication 后，**HDR 显示器**上
//! 拿到的是 `DXGI_FORMAT_R16G16B16A16_FLOAT`（scRGB：线性、每分量 16 位浮点），
//! 即使 `IDXGIOutput5::DuplicateOutput1` 显式请求了 `B8G8R8A8_UNORM` 也一样——
//! DWM 不会替调用方做 HDR→SDR 色调映射。修复前这种格式被当成「不支持的纹理格式」，
//! 整条 GPU 路径失败，实例混合采集回退 GDI `BitBlt`：真机实测采集 **~200 ms/帧**，
//! 编码 fps 只有 **4**。同一台机器的普通用户进程用 WGC 采集正常（46 ms CPU 回读），
//! 说明硬件/驱动没有问题，缺的只是这一层格式转换。
//!
//! # 为什么不用 `ID3D11VideoProcessor`（本机实测否决）
//!
//! 最初按 D3D11 视频处理器的思路实现，用 `VideoProcessorSetStreamColorSpace1` 设
//! scRGB 输入 / sRGB 输出。**本机 RTX 5070 Ti 实测不可行**：
//! `CreateVideoProcessorEnumerator` 后 `CheckVideoProcessorFormat(R16G16B16A16_FLOAT)`
//! 只返回 `OUTPUT`（`2`，缺少 `INPUT` 位），随后 `CreateVideoProcessorInputView`
//! 直接失败 `E_INVALIDARG`；`OPTIMAL_SPEED` / 逐行帧格式等组合结果相同。也就是说
//! 该驱动的视频处理器根本不接受 FP16 作为输入帧，scRGB 桌面上这条路走不通。
//!
//! 因此改为**标准 D3D11 渲染管线**：把 FP16 纹理当 SRV，全屏三角形 + 像素着色器
//! 做「线性 scRGB → gamma 编码 sRGB」写入 BGRA8 渲染目标。任何 D3D11 驱动都支持
//! 着色器，4K 一次 Draw 实测 < 1 ms，同样全程留在 GPU 上（下游 NVENC/MFT 拿到的
//! 仍是既有 BGRA8 池纹理，零拷贝语义不变）。
//!
//! # 颜色学（**SDR 白点必须按显示器实测值缩放**）
//!
//! - 输入是 scRGB：Rec.709 原色、**线性**传输函数，1.0 = **80 nits**；
//! - 输出是 sRGB：Rec.709 原色、sRGB 分段传输函数。
//!
//! 关键误区（真机踩过）：scRGB 的 1.0 是 80 nits，**不是**「SDR 白」。Windows 在
//! HDR 桌面上把 SDR 内容按「SDR 内容亮度」滑块（常见 160–300 nits）抬到
//! `SDRWhiteLevel/80` 的线性值（常见 2–4），只有超出部分才是 HDR 高光。若直接把
//! 1.0 当 SDR 白，普通窗口的浅灰背景会变成纯白、中间调整体抬亮、颜色向白压缩——
//! 远端就是用户报的「过度曝光、泛白、颜色奇怪」。
//!
//! 因此着色器先把线性值乘以 `scale = 80 / SDR白点(nits)`，再做 linear → sRGB
//! （含 0.0031308 处的分段折点）。SDR 白点由 `DISPLAYCONFIG_SDR_WHITE_LEVEL`
//! 查询（按 GDI 设备名匹配显示器，见 [`sdr_white_level`]），每
//! [`SDR_WHITE_REFRESH`] 复查一次：用户拖动滑块或切 HDR 开关后最多 5 秒生效。
//! 缩放后 >1.0 的高光被 `saturate` **硬裁剪**到白、<0 裁到黑——不是 Reinhard/ACES
//! 一类保留高光细节的色调映射。对远程桌面（文字/窗口/UI）这是正确的取舍：远端
//! 画面与 SDR 桌面一致；代价是 HDR 视频/游戏里的高光细节在远端丢失。
//!
//! 查询失败时退化为 `scale = 1.0`（等价于只做传输函数，画面偏亮），并记一次
//! debug 日志；不引入任何猜测性的常量（猜错方向会让另一种显示配置下更糟）。
//!
//! # 着色器编译
//!
//! HLSL 在运行期用 **`d3dcompiler_47.dll`（`D3DCompile`）**编译，与 NVENC 一样走
//! `libloading` 动态加载：不引入链接期依赖，DLL 缺失时整只转换器构造失败、由调用方
//! 回退 BitBlt（与修复前一致），绝不会让进程在加载阶段崩掉。编译发生在构造时，
//! 每个 DXGI 采集源一次。
//!
//! # 视图缓存
//!
//! SRV 按**源纹理裸指针**缓存、RTV 按**目标池纹理裸指针**缓存（同时持有纹理引用，
//! 指针不会悬空）：池纹理 4 张轮转，逐帧新建视图会白白吃 COM 分配开销（30 fps ×
//! 2 个视图）。做法与 [`super::change`] 的 `input_views` 一致。桌面纹理若没有
//! `SHADER_RESOURCE` 绑定位（个别驱动），首次建 SRV 失败后固定改为「先拷进自建
//! FP16 纹理再采样」，之后每帧只多一次 GPU 内部拷贝。

use crate::d3d11::D3d11;
use crate::WinVideoError;
use std::ffi::c_void;
use std::time::{Duration, Instant};
use windows::core::Interface as _;
use windows::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SDR_WHITE_LEVEL,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
};
use windows::Win32::Graphics::Direct3D::{ID3DBlob, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView,
    ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BUFFER_DESC, D3D11_COMPARISON_NEVER,
    D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_SAMPLER_DESC, D3D11_SUBRESOURCE_DATA,
    D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT, D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
    DXGI_FORMAT_R16G16B16A16_FLOAT,
};

/// 视图缓存上限。池纹理是 4 张，留一倍余量覆盖池重建前后的过渡期；超了就整表清空，
/// 避免无限增长（与 [`super::change`] 的策略一致）。
const MAX_CACHED_VIEWS: usize = 8;

/// SDR 白点的复查间隔。
///
/// 用户可能在会话中拖「SDR 内容亮度」滑块或切 HDR 开关；每次 `convert` 都查一次
/// `QueryDisplayConfig` 没必要（它要枚举全部活动路径），5 秒足够跟上用户操作。
const SDR_WHITE_REFRESH: Duration = Duration::from_secs(5);

/// 查询失败时的缩放比：只做传输函数（旧行为，画面偏亮）。
const FALLBACK_SDR_WHITE_SCALE: f32 = 1.0;

/// 是否是 HDR 桌面的 DXGI 输出格式（scRGB FP16）。
///
/// 只有这一种格式需要色调映射；`R10G10B10A2_UNORM` 等其它 HDR 输出格式在 Desktop
/// Duplication 上不会出现（DWM 只用 FP16 表达 scRGB 桌面），故不做猜测式支持。
#[must_use]
pub(super) const fn is_hdr_format(format: DXGI_FORMAT) -> bool {
    format.0 == DXGI_FORMAT_R16G16B16A16_FLOAT.0
}

/// 全屏三角形 + scRGB→sRGB 的着色器源码。
///
/// 顶点着色器用 `SV_VertexID` 生成覆盖整个视口的大三角形（无顶点缓冲、无输入布局）；
/// 像素着色器先按 `SdrWhiteScale` 把 scRGB（1.0 = 80 nits）缩放到「SDR 白 = 1.0」，
/// 再做 sRGB 传输函数（分段：≤0.0031308 线性段、以上幂函数），alpha 恒为 1。
/// 采样用线性过滤：源/目标是同尺寸，滤波方式不影响结果，只让边缘在尺寸不完全
/// 一致时也不出锯齿。
const HLSL: &str = r"
Texture2D<float4> Src : register(t0);
SamplerState Samp : register(s0);

// SdrWhiteScale = 80 / SDR 白点(nits)：scRGB 1.0 是 80 nits，而 Windows 把 SDR
// 内容按「SDR 内容亮度」抬到更高线性值（常见 2–4）。不乘它，浅灰背景会变成纯白。
cbuffer Params : register(b0) {
    float SdrWhiteScale;
    float3 Padding;
};

struct VsOut {
    float4 pos : SV_Position;
    float2 uv : TEXCOORD0;
};

VsOut vs_main(uint id : SV_VertexID) {
    float2 uv = float2((id << 1) & 2, id & 2);
    VsOut o;
    o.uv = uv;
    o.pos = float4(uv * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    return o;
}

// 线性 → sRGB 分段传输函数（IEC 61966-2-1）。
float3 linear_to_srgb(float3 c) {
    c = saturate(c);
    float3 low = c * 12.92;
    float3 high = 1.055 * pow(max(c, 1.0e-8), 1.0 / 2.4) - 0.055;
    return lerp(low, high, step(0.0031308, c));
}

float4 ps_main(VsOut i) : SV_Target {
    float3 lin = Src.Sample(Samp, i.uv).rgb * SdrWhiteScale;
    return float4(linear_to_srgb(lin), 1.0);
}
";

/// `D3DCompile` 的函数指针类型（`d3dcompiler_47.dll` 的运行期入口）。
type D3DCompileFn = unsafe extern "system" fn(
    src_data: *const c_void,
    src_size: usize,
    source_name: *const core::ffi::c_char,
    defines: *const c_void,
    include: *mut c_void,
    entry_point: *const core::ffi::c_char,
    target: *const core::ffi::c_char,
    flags1: u32,
    flags2: u32,
    code: *mut Option<ID3DBlob>,
    error_msgs: *mut Option<ID3DBlob>,
) -> i32;

/// `D3DCOMPILE_OPTIMIZATION_LEVEL3`（`d3dcompiler.h`；crate 里没有单独导出该常量）。
const D3DCOMPILE_OPTIMIZATION_LEVEL3: u32 = 0x8000;

/// scRGB（FP16）→ sRGB（BGRA8）的 GPU 色调映射器（全屏着色器）。
pub(super) struct HdrToSdr {
    /// 采集/编码共用的 D3D11 设备（视图与纹理都在它上面创建）。
    device: ID3D11Device,
    /// 立即上下文（全屏 Draw 走它）。
    context: ID3D11DeviceContext,
    /// 全屏三角形顶点着色器。
    vertex_shader: ID3D11VertexShader,
    /// 线性→sRGB 像素着色器。
    pixel_shader: ID3D11PixelShader,
    /// 线性过滤 + clamp 采样器。
    sampler: ID3D11SamplerState,
    /// 着色器参数（`SdrWhiteScale`）；缩放比变化时 `UpdateSubresource` 一次。
    params: ID3D11Buffer,
    /// 当前缩放比（`80 / SDR白点(nits)`）；1.0 表示只做传输函数。
    scale: f32,
    /// 参数缓冲是否需要上传。
    scale_dirty: bool,
    /// 目标显示器的 GDI 设备名（`\\.\DISPLAY1`），用于查询 SDR 白点；`None` = 不缩放。
    device_name: Option<String>,
    /// 缩放比被 `RUST_TUNNEL_HDR_SDR_SCALE` 锁定：不再复查（排障 A/B 用）。
    scale_locked: bool,
    /// 下一次复查 SDR 白点的时刻。
    next_refresh: Instant,
    /// 按源纹理裸指针缓存的 SRV（同时持有纹理引用，指针不会悬空）。
    src_views: Vec<(usize, ID3D11Texture2D, ID3D11ShaderResourceView)>,
    /// 按目标池纹理裸指针缓存的 RTV（同样持有纹理引用）。
    rt_views: Vec<(usize, ID3D11Texture2D, ID3D11RenderTargetView)>,
    /// 桌面纹理不能直接建 SRV 时固定为 true：先拷进自建 FP16 纹理再采样。
    copy_source: bool,
    /// 自建 FP16 中间纹理（`copy_source` 路径用；尺寸变化重建）。
    scratch: Option<(u32, u32, ID3D11Texture2D)>,
}

impl std::fmt::Debug for HdrToSdr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HdrToSdr")
            .field("copy_source", &self.copy_source)
            .finish_non_exhaustive()
    }
}

impl HdrToSdr {
    /// 在给定设备上创建转换器（编译着色器、建采样器/参数缓冲）。
    ///
    /// `device_name` 是目标显示器的 GDI 设备名（`\\.\DISPLAY1`），用于查询 SDR 白点；
    /// 传 `None`（自检/测试）时缩放比固定 1.0，只做传输函数。
    ///
    /// # Errors
    /// `d3dcompiler_47.dll` 缺失、HLSL 编译失败、着色器/采样器/缓冲创建失败时返回
    /// [`WinVideoError`]。调用方据此回退 GDI `BitBlt`（与修复前一致）。
    pub(super) fn new(device: &D3d11, device_name: Option<&str>) -> Result<Self, WinVideoError> {
        let (vs_bytes, ps_bytes) = compile_shaders()?;
        let mut vertex_shader: Option<ID3D11VertexShader> = None;
        // SAFETY: 字节码来自 D3DCompile 的 Blob，生命周期覆盖本调用；输出指针有效。
        unsafe {
            device
                .device
                .CreateVertexShader(&vs_bytes, None, Some(&raw mut vertex_shader))
        }
        .map_err(|err| WinVideoError::Config(format!("创建顶点着色器失败: {err}")))?;
        let vertex_shader = vertex_shader
            .ok_or_else(|| WinVideoError::Config("顶点着色器返回空接口".to_owned()))?;
        let mut pixel_shader: Option<ID3D11PixelShader> = None;
        // SAFETY: 同上。
        unsafe {
            device
                .device
                .CreatePixelShader(&ps_bytes, None, Some(&raw mut pixel_shader))
        }
        .map_err(|err| WinVideoError::Config(format!("创建像素着色器失败: {err}")))?;
        let pixel_shader =
            pixel_shader.ok_or_else(|| WinVideoError::Config("像素着色器返回空接口".to_owned()))?;

        let sampler_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        let mut sampler: Option<ID3D11SamplerState> = None;
        // SAFETY: `sampler_desc` 指向本栈帧；输出指针有效。
        unsafe {
            device
                .device
                .CreateSamplerState(&raw const sampler_desc, Some(&raw mut sampler))
        }
        .map_err(|err| WinVideoError::Config(format!("创建采样器失败: {err}")))?;
        let sampler =
            sampler.ok_or_else(|| WinVideoError::Config("采样器返回空接口".to_owned()))?;

        // 初始缩放比：能查到 SDR 白点就用真实值（这是画面「泛白」的根因，
        // 见模块文档）；查不到则保持 1.0 并在首次刷新时重试。
        //
        // 排障开关 `RUST_TUNNEL_HDR_SDR_SCALE`（例如 `1.0` 回到「只做传输函数」
        // 的旧行为）用来现场 A/B 验证这条缩放是否生效，不设置时完全走查询值。
        let override_scale = std::env::var("RUST_TUNNEL_HDR_SDR_SCALE")
            .ok()
            .and_then(|raw| raw.trim().parse::<f32>().ok());
        let scale = if let Some(override_scale) = override_scale {
            tracing::warn!(
                scale = override_scale,
                "RUST_TUNNEL_HDR_SDR_SCALE 覆盖 SDR 白点缩放（排障用）"
            );
            normalize_scale(override_scale)
        } else {
            device_name.and_then(sdr_white_level).map_or(
                FALLBACK_SDR_WHITE_SCALE,
                |(raw, scale)| {
                    tracing::info!(sdr_white_level = raw, scale, "HDR 桌面 SDR 白点");
                    scale
                },
            )
        };
        // 禁用复查：覆盖值不会被 5 秒后的查询悄悄改回去。
        let scale_locked = override_scale.is_some();
        let params = create_params_buffer(&device.device, scale)?;

        tracing::debug!("HDR→SDR 着色器转换器已就绪");
        Ok(Self {
            device: device.device.clone(),
            context: device.context.clone(),
            vertex_shader,
            pixel_shader,
            sampler,
            params,
            scale,
            scale_dirty: true,
            device_name: device_name.map(str::to_owned),
            scale_locked,
            next_refresh: Instant::now() + SDR_WHITE_REFRESH,
            src_views: Vec::new(),
            rt_views: Vec::new(),
            copy_source: false,
            scratch: None,
        })
    }

    /// 把 `source`（FP16 scRGB）整帧色调映射到 `target`（BGRA8 sRGB）。
    ///
    /// 转换在 GPU 上同步提交到立即上下文，调用方随后对 `target` 做 `CopyResource`
    /// / 编码都在同一上下文的顺序里，不需要额外同步。
    ///
    /// # Errors
    /// 源格式不是 FP16、目标格式/尺寸不匹配、视图创建或 Draw 失败时返回
    /// [`WinVideoError`]。
    pub(super) fn convert(
        &mut self,
        source: &ID3D11Texture2D,
        target: &ID3D11Texture2D,
    ) -> Result<(), WinVideoError> {
        let mut source_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: `source` 是调用方保证有效的纹理；`source_desc` 指向本栈帧。
        unsafe { source.GetDesc(&raw mut source_desc) };
        if !is_hdr_format(source_desc.Format) {
            return Err(WinVideoError::Config(format!(
                "HDR 色调映射的源必须是 R16G16B16A16_FLOAT，收到 {:?}",
                source_desc.Format
            )));
        }
        let mut target_desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: 同上。
        unsafe { target.GetDesc(&raw mut target_desc) };
        if target_desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM
            && target_desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        {
            return Err(WinVideoError::Config(format!(
                "HDR 色调映射的目标必须是 BGRA8，收到 {:?}",
                target_desc.Format
            )));
        }
        if (source_desc.Width, source_desc.Height) != (target_desc.Width, target_desc.Height) {
            return Err(WinVideoError::Config(format!(
                "HDR 色调映射只做同尺寸转换：源 {}x{}，目标 {}x{}",
                source_desc.Width, source_desc.Height, target_desc.Width, target_desc.Height
            )));
        }
        let (width, height) = (source_desc.Width, source_desc.Height);
        if width == 0 || height == 0 {
            return Err(WinVideoError::Config(
                "HDR 色调映射的源尺寸不能为 0".to_owned(),
            ));
        }
        self.refresh_sdr_white();

        // 桌面纹理没有 SHADER_RESOURCE 绑定位时（个别驱动），先拷进自建 FP16 纹理。
        let srv = if self.copy_source {
            self.copy_into_scratch(source, width, height)?;
            let scratch = self.scratch_texture(width, height)?;
            self.source_view(&scratch)?
        } else {
            match self.source_view(source) {
                Ok(view) => view,
                Err(err) => {
                    tracing::debug!(error = %err, "桌面纹理不能直接建 SRV，改为拷入自建 FP16 纹理");
                    self.copy_source = true;
                    self.copy_into_scratch(source, width, height)?;
                    let scratch = self.scratch_texture(width, height)?;
                    self.source_view(&scratch)?
                }
            }
        };
        let rtv = self.render_target_view(target)?;
        self.draw(width, height, &srv, &rtv);
        Ok(())
    }

    /// 提交一次全屏 Draw，然后解绑 SRV/RTV（避免与后续 `CopyResource` 目标冲突）。
    fn draw(
        &mut self,
        width: u32,
        height: u32,
        srv: &ID3D11ShaderResourceView,
        rtv: &ID3D11RenderTargetView,
    ) {
        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: u32_to_f32(width),
            Height: u32_to_f32(height),
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        // 缩放比变化（首次/用户拖 SDR 内容亮度滑块）时上传一次参数。
        if self.scale_dirty {
            let scale = self.scale;
            // SAFETY: 常量缓冲是 16 字节，`scale` 指向 4 字节有效数据；立即上下文
            // 同步拷贝，调用返回后 `scale` 可失效。
            unsafe {
                self.context.UpdateSubresource(
                    &self.params,
                    0,
                    None,
                    (&raw const scale).cast::<c_void>(),
                    0,
                    0,
                );
            }
            self.scale_dirty = false;
        }
        // SAFETY: 全部对象都由本转换器在**同一设备**上创建；立即上下文串行执行，
        // Draw 完成后立刻解绑，不把视图留给别的管线阶段。
        unsafe {
            self.context
                .OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            self.context.RSSetViewports(Some(&[viewport]));
            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            self.context.VSSetShader(&self.vertex_shader, None);
            self.context.PSSetShader(&self.pixel_shader, None);
            self.context
                .PSSetShaderResources(0, Some(&[Some(srv.clone())]));
            self.context
                .PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            self.context
                .PSSetConstantBuffers(0, Some(&[Some(self.params.clone())]));
            // 全屏三角形：3 个顶点覆盖整个视口，不读顶点缓冲。
            self.context.Draw(3, 0);
            self.context.PSSetShaderResources(0, Some(&[None]));
            self.context.PSSetConstantBuffers(0, Some(&[None]));
            self.context.OMSetRenderTargets(None, None);
        }
    }

    /// 按 [`SDR_WHITE_REFRESH`] 复查目标显示器的 SDR 白点。
    ///
    /// 查不到时保留上一次的值（首次即 `FALLBACK_SDR_WHITE_SCALE`），不猜常量。
    fn refresh_sdr_white(&mut self) {
        if self.scale_locked {
            return;
        }
        let now = Instant::now();
        if now < self.next_refresh {
            return;
        }
        self.next_refresh = now + SDR_WHITE_REFRESH;
        let Some(name) = self.device_name.as_deref() else {
            return;
        };
        let Some((raw, scale)) = sdr_white_level(name) else {
            tracing::debug!(monitor = name, "查询 SDR 白点失败，沿用当前缩放比");
            return;
        };
        if (scale - self.scale).abs() > f32::EPSILON {
            tracing::info!(
                monitor = name,
                sdr_white_level = raw,
                scale,
                old_scale = self.scale,
                "HDR 桌面 SDR 白点变化"
            );
            self.set_scale(scale);
        }
    }

    /// 设置缩放比（下一次 Draw 上传）。
    fn set_scale(&mut self, scale: f32) {
        self.scale = normalize_scale(scale);
        self.scale_dirty = true;
    }

    /// 把桌面纹理拷进自建 FP16 纹理（`copy_source` 路径）。
    fn copy_into_scratch(
        &mut self,
        source: &ID3D11Texture2D,
        width: u32,
        height: u32,
    ) -> Result<(), WinVideoError> {
        let scratch = self.scratch_texture(width, height)?;
        // SAFETY: 两张纹理同设备、同尺寸/格式；拷贝在立即上下文上同步完成。
        unsafe { self.context.CopyResource(&scratch, source) };
        Ok(())
    }

    /// 取得（或按尺寸重建）自建 FP16 中间纹理。
    fn scratch_texture(
        &mut self,
        width: u32,
        height: u32,
    ) -> Result<ID3D11Texture2D, WinVideoError> {
        let stale = self
            .scratch
            .as_ref()
            .is_none_or(|(cached_width, cached_height, _)| {
                *cached_width != width || *cached_height != height
            });
        if stale {
            let texture = super::create_pool_texture(
                &self.device,
                width,
                height,
                DXGI_FORMAT_R16G16B16A16_FLOAT,
            )?;
            self.scratch = Some((width, height, texture));
        }
        self.scratch
            .as_ref()
            .map(|(_, _, texture)| texture.clone())
            .ok_or_else(|| WinVideoError::Config("HDR 中间纹理缺失".to_owned()))
    }

    /// 取得（或创建并缓存）源纹理的 SRV。
    fn source_view(
        &mut self,
        texture: &ID3D11Texture2D,
    ) -> Result<ID3D11ShaderResourceView, WinVideoError> {
        let raw = texture.as_raw() as usize;
        if let Some((_, _, view)) = self
            .src_views
            .iter()
            .find(|(pointer, _, _)| *pointer == raw)
        {
            return Ok(view.clone());
        }
        let mut view: Option<ID3D11ShaderResourceView> = None;
        // SAFETY: `texture` 是有效 FP16 2D 纹理；null desc 表示按纹理描述建视图。
        unsafe {
            self.device
                .CreateShaderResourceView(texture, None, Some(&raw mut view))
        }
        .map_err(|err| WinVideoError::Config(format!("HDR 色调映射创建 SRV 失败: {err}")))?;
        let view = view.ok_or_else(|| WinVideoError::Config("SRV 返回空接口".to_owned()))?;
        if self.src_views.len() >= MAX_CACHED_VIEWS {
            self.src_views.clear();
        }
        // 同时持有纹理引用：缓存键是裸指针，纹理必须活到视图被移除。
        self.src_views.push((raw, texture.clone(), view.clone()));
        Ok(view)
    }

    /// 取得（或创建并缓存）目标池纹理的 RTV。
    ///
    /// 目标来自采集源池（4 张轮转），必须按纹理缓存而不是只留一个。
    fn render_target_view(
        &mut self,
        target: &ID3D11Texture2D,
    ) -> Result<ID3D11RenderTargetView, WinVideoError> {
        let raw = target.as_raw() as usize;
        if let Some((_, _, view)) = self.rt_views.iter().find(|(pointer, _, _)| *pointer == raw) {
            return Ok(view.clone());
        }
        let mut view: Option<ID3D11RenderTargetView> = None;
        // SAFETY: `target` 是有效 BGRA8 2D 纹理（池纹理带 RENDER_TARGET 绑定位）。
        unsafe {
            self.device
                .CreateRenderTargetView(target, None, Some(&raw mut view))
        }
        .map_err(|err| WinVideoError::Config(format!("HDR 色调映射创建 RTV 失败: {err}")))?;
        let view = view.ok_or_else(|| WinVideoError::Config("RTV 返回空接口".to_owned()))?;
        if self.rt_views.len() >= MAX_CACHED_VIEWS {
            self.rt_views.clear();
        }
        self.rt_views.push((raw, target.clone(), view.clone()));
        Ok(view)
    }
}

/// 创建着色器参数常量缓冲（16 字节，初值为缩放比）。
fn create_params_buffer(device: &ID3D11Device, scale: f32) -> Result<ID3D11Buffer, WinVideoError> {
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: 16,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0.cast_unsigned(),
        CPUAccessFlags: 0,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: (&raw const scale).cast(),
        SysMemPitch: 0,
        SysMemSlicePitch: 0,
    };
    let mut buffer: Option<ID3D11Buffer> = None;
    // SAFETY: `desc`/`init` 指向本栈帧，`scale` 在调用期间存活；输出指针有效。
    unsafe {
        device.CreateBuffer(
            &raw const desc,
            Some(&raw const init),
            Some(&raw mut buffer),
        )
    }
    .map_err(|err| WinVideoError::Config(format!("创建 HDR 参数缓冲失败: {err}")))?;
    buffer.ok_or_else(|| WinVideoError::Config("HDR 参数缓冲返回空接口".to_owned()))
}

/// 把缩放比收敛到物理上可能、且不会把画面反向压暗的区间。
///
/// `SDRWhiteLevel < 1000`（SDR 白不到 80 nits，极罕见）时算出的比值 >1 会整体提亮
/// 画面，反而与用户预期相反；上限固定 1.0。下限 0.05 对应 1600 nits 的 SDR 白
/// （不存在），只用来挡住 API 返回的畸形值。
fn normalize_scale(scale: f32) -> f32 {
    if scale.is_finite() {
        scale.clamp(0.05, 1.0)
    } else {
        FALLBACK_SDR_WHITE_SCALE
    }
}

/// 查询显示器当前的 SDR 白点，返回 `(原始 SDRWhiteLevel, 缩放比)`。
///
/// `device_name` 是 GDI 设备名（`\\.\DISPLAY1`），来自 `GetMonitorInfoW`；
/// 与 `DISPLAYCONFIG_SOURCE_DEVICE_NAME.viewGdiDeviceName` 逐字符匹配（忽略大小写）。
/// 名字没匹配上（虚拟显示器/别名）时退回**第一个能查到白点的活动路径**：Windows 的
/// 「SDR 内容亮度」通常是全局一致的，用它总比不做缩放更接近正确。
///
/// 原始值的单位是 **1/1000 个 80 nits 分量**（1000 = 80 nits = scRGB 1.0），所以
/// SDR 白在 scRGB 中的线性值 = `raw / 1000`，缩放比 = `1000 / raw`
/// （常见 2000–4000 → 0.5–0.25）。
///
/// 不参与生产路径以外的任何计算；采集探针用它报告现场读数。
#[must_use]
pub fn sdr_white_level(device_name: &str) -> Option<(u32, f32)> {
    let mut path_count = 0_u32;
    let mut mode_count = 0_u32;
    // SAFETY: 两个输出指针都指向本栈帧。
    if unsafe {
        GetDisplayConfigBufferSizes(
            QDC_ONLY_ACTIVE_PATHS,
            &raw mut path_count,
            &raw mut mode_count,
        )
    }
    .0 != 0
    {
        return None;
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); usize::try_from(path_count).ok()?];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); usize::try_from(mode_count).ok()?];
    // SAFETY: 缓冲按刚才查询的尺寸分配；`path_count`/`mode_count` 可被回填更小的值。
    let result = unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &raw mut path_count,
            paths.as_mut_ptr(),
            &raw mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
    };
    if result.0 != 0 {
        return None;
    }
    paths.truncate(usize::try_from(path_count).ok()?);

    let mut fallback = None;
    for path in &paths {
        let Some(matched_name) = source_device_name(path) else {
            continue;
        };
        let Some(level) = target_sdr_white_level(path) else {
            continue;
        };
        if matched_name.eq_ignore_ascii_case(device_name) {
            return Some(level);
        }
        if fallback.is_none() {
            fallback = Some(level);
        }
    }
    fallback
}

/// 取一条显示路径的 GDI 源设备名。
fn source_device_name(path: &DISPLAYCONFIG_PATH_INFO) -> Option<String> {
    let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
    source.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
    source.header.size =
        u32::try_from(std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>()).ok()?;
    source.header.adapterId = path.sourceInfo.adapterId;
    source.header.id = path.sourceInfo.id;
    // SAFETY: header 已按 `DISPLAYCONFIG_SOURCE_DEVICE_NAME` 初始化；调用只写本栈帧。
    if unsafe { DisplayConfigGetDeviceInfo(&raw mut source.header) } != 0 {
        return None;
    }
    let len = source
        .viewGdiDeviceName
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(source.viewGdiDeviceName.len());
    Some(String::from_utf16_lossy(&source.viewGdiDeviceName[..len]))
}

/// 取一条显示路径目标的 SDR 白点（原始值 + 缩放比）。
fn target_sdr_white_level(path: &DISPLAYCONFIG_PATH_INFO) -> Option<(u32, f32)> {
    let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL::default();
    white.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL;
    white.header.size = u32::try_from(std::mem::size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>()).ok()?;
    white.header.adapterId = path.targetInfo.adapterId;
    white.header.id = path.targetInfo.id;
    // SAFETY: header 已按 `DISPLAYCONFIG_SDR_WHITE_LEVEL` 初始化；调用只写本栈帧。
    if unsafe { DisplayConfigGetDeviceInfo(&raw mut white.header) } != 0 {
        return None;
    }
    let raw = white.SDRWhiteLevel;
    if raw == 0 {
        return None;
    }
    Some((raw, normalize_scale(1000.0 / u32_to_f32(raw))))
}

/// 运行期用 `d3dcompiler_47.dll` 编译 HLSL，返回 (顶点着色器字节码, 像素着色器字节码)。
///
/// 动态加载（与 NVENC 的 `nvEncodeAPI64.dll` 同一策略）：不能静态导入，否则缺 DLL
/// 的机器会在进程加载阶段直接失败；这里失败只让 HDR 转换不可用，由调用方回退。
fn compile_shaders() -> Result<(Vec<u8>, Vec<u8>), WinVideoError> {
    // SAFETY: 只是加载系统 DLL；句柄在两次编译都完成后才释放（函数指针有效性依赖它）。
    let library = unsafe { libloading::Library::new("d3dcompiler_47.dll") }
        .map_err(|err| WinVideoError::Config(format!("加载 d3dcompiler_47.dll 失败: {err}")))?;
    // SAFETY: 符号来自 D3DCompile 的公开 ABI（d3dcompiler.h）。
    let compile: libloading::Symbol<'_, D3DCompileFn> = unsafe { library.get(b"D3DCompile\0") }
        .map_err(|err| WinVideoError::Config(format!("d3dcompiler 缺少 D3DCompile: {err}")))?;
    let compile_fn: D3DCompileFn = *compile;

    let vs = compile_one(&compile_fn, "vs_main", "vs_4_0")?;
    let ps = compile_one(&compile_fn, "ps_main", "ps_4_0")?;
    Ok((vs, ps))
}

/// 编译单个入口点并取出字节码。
fn compile_one(
    compile: &D3DCompileFn,
    entry: &str,
    target: &str,
) -> Result<Vec<u8>, WinVideoError> {
    // `D3DCompile` 要 NUL 结尾的 C 字符串；参数在本函数内构造，覆盖整个调用。
    let entry_c = std::ffi::CString::new(entry)
        .map_err(|_| WinVideoError::Config(format!("入口点名含 NUL：{entry}")))?;
    let target_c = std::ffi::CString::new(target)
        .map_err(|_| WinVideoError::Config(format!("目标档位含 NUL：{target}")))?;
    let name_c = std::ffi::CString::new("hdr_to_sdr.hlsl").unwrap_or_default();
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: 源码指针/长度来自 `HLSL`；其余 null 表示无宏/无 include；输出指针指向
    // 本栈帧的 Option，`D3DCompile` 成功时写入 Blob。
    let hr = unsafe {
        compile(
            HLSL.as_ptr().cast(),
            HLSL.len(),
            name_c.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            entry_c.as_ptr(),
            target_c.as_ptr(),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &raw mut code,
            &raw mut errors,
        )
    };
    if hr < 0 {
        let message = errors
            .as_ref()
            .map_or_else(|| format!("HRESULT 0x{hr:08X}"), blob_to_string);
        return Err(WinVideoError::Config(format!(
            "编译 HDR 着色器 {entry}/{target} 失败: {message}"
        )));
    }
    let blob = code
        .as_ref()
        .ok_or_else(|| WinVideoError::Config(format!("编译器没有返回 {entry} 的字节码")))?;
    Ok(blob_to_bytes(blob))
}

/// 把 `ID3DBlob` 的内容拷成 `Vec<u8>`。
fn blob_to_bytes(blob: &ID3DBlob) -> Vec<u8> {
    // SAFETY: `blob` 有效；指针/长度由 Blob 自己保证在 Blob 存活期间可读。
    unsafe {
        let pointer = blob.GetBufferPointer().cast::<u8>();
        let length = blob.GetBufferSize();
        std::slice::from_raw_parts(pointer, length).to_vec()
    }
}

/// 把 `ID3DBlob`（编译错误信息）解码成字符串。
fn blob_to_string(blob: &ID3DBlob) -> String {
    String::from_utf8_lossy(&blob_to_bytes(blob)).into_owned()
}

/// `u32` → `f32`（视口尺寸；clippy 的溢出/精度 lint 不适用于这个有界范围）。
fn u32_to_f32(value: u32) -> f32 {
    f32::from(u16::try_from(value).unwrap_or(u16::MAX))
}

/// 探针自检的结果（见 [`hdr_self_test`]）。
#[derive(Debug, Clone, Copy)]
pub struct HdrSelfTest {
    /// 4K 单帧转换的中位耗时（毫秒）。
    pub median_ms: f64,
    /// 白帧（scRGB 1.0）中心像素的绿通道。
    pub white_g: u8,
    /// 黑帧（scRGB 0.0）中心像素的绿通道。
    pub black_g: u8,
}

/// 探针自检：用**生产转换器**把合成的 4K FP16 scRGB 纹理转成 BGRA8。
///
/// # 为什么需要它
///
/// Desktop Duplication 只有在桌面合成真的是 FP16 时才给 `R16G16B16A16_FLOAT`
/// （典型是 HDR 视频/游戏在前台时）；日常 SDR 内容即使 HDR 输出已开启，
/// `DuplicateOutput` 也可能直接给 BGRA8。探针跑在任意时刻时未必能采到 FP16，
/// 所以这里用合成纹理把**同一份 [`HdrToSdr`] 代码**在真 GPU 上跑一遍，给出
/// 「转换可用 + 4K 耗时 + 白/黑像素正确」的现场证据。
///
/// 不参与生产路径，只为探针/排障。
///
/// # Errors
/// 没有可用的 D3D11 设备、着色器编译失败、创建纹理失败或读回失败时返回错误。
pub fn hdr_self_test() -> Result<HdrSelfTest, WinVideoError> {
    /// 自检尺寸：现场就是 4K HDR 桌面。
    const WIDTH: u32 = 3840;
    /// 自检高度。
    const HEIGHT: u32 = 2160;
    /// 计时轮数（取中位数，排除首轮建视图/管线抖动的偏大值）。
    const RUNS: usize = 5;

    let device = crate::d3d11::create(None)?;
    // 自检只验证传输函数本身（synthetic 1.0 = 白），不做 SDR 白点缩放。
    let mut converter = HdrToSdr::new(&device, None)?;
    let white_source = create_self_test_source(&device.device, 0x3C00)?;
    let black_source = create_self_test_source(&device.device, 0x0000)?;
    let target =
        super::create_pool_texture(&device.device, WIDTH, HEIGHT, DXGI_FORMAT_B8G8R8A8_UNORM)?;

    let mut durations = Vec::with_capacity(RUNS);
    // 1×1 的同步点：`Draw` 是异步提交，直接计时会得到 0；拷 1 个像素到 staging
    // 再 `Map` 会等 GPU 把已排队的 Draw 做完，量到的才是真实单帧成本。
    let sync = create_sync_texture(&device.device)?;
    let sample_box = windows::Win32::Graphics::Direct3D11::D3D11_BOX {
        left: 0,
        top: 0,
        front: 0,
        right: 1,
        bottom: 1,
        back: 1,
    };
    for _ in 0..RUNS {
        let started = std::time::Instant::now();
        converter.convert(&white_source, &target)?;
        let mut mapped = windows::Win32::Graphics::Direct3D11::D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: 两张纹理同设备同格式（1×1 staging 与 BGRA8 目标）；取左上 1 像素。
        unsafe {
            device.context.CopySubresourceRegion(
                &sync,
                0,
                0,
                0,
                0,
                &target,
                0,
                Some(&raw const sample_box),
            );
            device.context.Map(
                &sync,
                0,
                windows::Win32::Graphics::Direct3D11::D3D11_MAP_READ,
                0,
                Some(&raw mut mapped),
            )?;
            device.context.Unmap(&sync, 0);
        }
        durations.push(started.elapsed());
    }
    durations.sort_unstable();
    let median = durations
        .get(durations.len() / 2)
        .copied()
        .unwrap_or_default();

    let mut reader = super::BgraReader::default();
    let white = reader.read(&device.device, &device.context, &target)?.2;
    converter.convert(&black_source, &target)?;
    let black = reader.read(&device.device, &device.context, &target)?.2;
    let center = usize::try_from((HEIGHT / 2 * WIDTH + WIDTH / 2) * 4 + 1)
        .map_err(|_| WinVideoError::Config("HDR 自检像素偏移溢出".to_owned()))?;
    let white_g = *white
        .get(center)
        .ok_or_else(|| WinVideoError::Config("HDR 自检读回缓冲过短".to_owned()))?;
    let black_g = *black
        .get(center)
        .ok_or_else(|| WinVideoError::Config("HDR 自检读回缓冲过短".to_owned()))?;
    Ok(HdrSelfTest {
        median_ms: median.as_secs_f64() * 1000.0,
        white_g,
        black_g,
    })
}

/// 创建自检用的 1×1 CPU 可读 staging 纹理（作为 Draw 的同步点）。
fn create_sync_texture(device: &ID3D11Device) -> Result<ID3D11Texture2D, WinVideoError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 1,
        Height: 1,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: windows::Win32::Graphics::Direct3D11::D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: windows::Win32::Graphics::Direct3D11::D3D11_CPU_ACCESS_READ
            .0
            .cast_unsigned(),
        MiscFlags: 0,
    };
    let mut texture: Option<ID3D11Texture2D> = None;
    // SAFETY: `desc` 合法；输出指针指向栈上 Option。
    unsafe { device.CreateTexture2D(&raw const desc, None, Some(&raw mut texture)) }
        .map_err(|err| WinVideoError::Config(format!("HDR 自检创建同步纹理失败: {err}")))?;
    texture.ok_or_else(|| WinVideoError::Config("HDR 自检同步纹理返回空".to_owned()))
}

/// 创建自检用的 4K FP16 源纹理（所有像素 = `value` 的线性值，alpha = 1.0）。
fn create_self_test_source(
    device: &ID3D11Device,
    value: u16,
) -> Result<ID3D11Texture2D, WinVideoError> {
    /// 自检宽度。
    const WIDTH: u32 = 3840;
    /// 自检高度。
    const HEIGHT: u32 = 2160;
    let mut pixels = vec![value; usize::try_from(WIDTH * HEIGHT * 4).unwrap_or(0)];
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel[3] = 0x3C00;
    }
    let desc = D3D11_TEXTURE2D_DESC {
        Width: WIDTH,
        Height: HEIGHT,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
        SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: windows::Win32::Graphics::Direct3D11::D3D11_USAGE_DEFAULT,
        BindFlags: u32::try_from(
            windows::Win32::Graphics::Direct3D11::D3D11_BIND_RENDER_TARGET.0
                | windows::Win32::Graphics::Direct3D11::D3D11_BIND_SHADER_RESOURCE.0,
        )
        .unwrap_or(0),
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let init = windows::Win32::Graphics::Direct3D11::D3D11_SUBRESOURCE_DATA {
        pSysMem: pixels.as_ptr().cast(),
        SysMemPitch: WIDTH * 8,
        SysMemSlicePitch: 0,
    };
    let mut texture: Option<ID3D11Texture2D> = None;
    // SAFETY: `desc`/`init` 指向本栈帧，`pixels` 在调用期间存活；输出指针有效。
    unsafe {
        device.CreateTexture2D(
            &raw const desc,
            Some(&raw const init),
            Some(&raw mut texture),
        )
    }
    .map_err(|err| WinVideoError::Config(format!("HDR 自检创建 FP16 纹理失败: {err}")))?;
    texture.ok_or_else(|| WinVideoError::Config("HDR 自检 CreateTexture2D 返回空".to_owned()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use std::sync::Arc;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_SUBRESOURCE_DATA,
        D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};

    /// 测试尺寸：取小一点，GPU 测试只在 CI/真机上跑，没必要用 4K。
    const WIDTH: u32 = 64;
    /// 测试高度（偶数，避免任何 4:2:0 相关假设）。
    const HEIGHT: u32 = 64;

    /// 只有 FP16 是 HDR 桌面的 DXGI 输出；BGRA8（SDR）与其它格式都不走色调映射。
    #[test]
    fn hdr_format_detection_is_exact() {
        assert!(is_hdr_format(DXGI_FORMAT_R16G16B16A16_FLOAT));
        assert!(!is_hdr_format(DXGI_FORMAT_B8G8R8A8_UNORM));
        assert!(!is_hdr_format(DXGI_FORMAT_B8G8R8A8_UNORM_SRGB));
        assert!(!is_hdr_format(DXGI_FORMAT_NV12));
    }

    /// 构造 FP16 纹理的像素数据：线性 scRGB，`value` 为 1.0 时是 SDR 白。
    ///
    /// f16 位模式直接写常量（1.0 = 0x3C00、0.0 = 0x0000），不引入 `half` 依赖。
    fn fp16_pixels(value: u16) -> Vec<u16> {
        let mut pixels =
            vec![value; usize::try_from(WIDTH * HEIGHT * 4).expect("尺寸应能放进 usize")];
        // alpha 恒为 1.0：着色器不使用它，但保持数据合法。
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel[3] = 0x3C00;
        }
        pixels
    }

    /// 创建一张 FP16 源纹理（SRV 要求有 SHADER_RESOURCE 绑定位）。
    fn create_fp16_texture(device: &ID3D11Device, pixels: &[u16]) -> Option<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: WIDTH,
            Height: HEIGHT,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: u32::try_from(D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0)
                .unwrap_or(0),
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: WIDTH * 8,
            SysMemSlicePitch: 0,
        };
        let mut texture: Option<ID3D11Texture2D> = None;
        // SAFETY: `desc`/`init` 指向本栈帧，`pixels` 在调用期间存活；输出指针有效。
        unsafe {
            device.CreateTexture2D(
                &raw const desc,
                Some(&raw const init),
                Some(&raw mut texture),
            )
        }
        .ok()?;
        texture
    }

    /// CI 的 Windows runner 可能只有 WARP：设备建不起来就跳过，不 panic。
    fn hardware_device() -> Option<Arc<D3d11>> {
        match crate::d3d11::create(None) {
            Ok(device) => Some(Arc::new(device)),
            Err(err) => {
                eprintln!("跳过 HDR 色调映射测试：没有可用的 D3D11 硬件适配器（{err}）");
                None
            }
        }
    }

    /// scRGB 的 1.0（白）必须映射成亮 BGRA，0.0（黑）必须映射成暗 BGRA。
    ///
    /// 这条锁住整个转换管线：着色器编译、SRV/RTV、Draw、linear→sRGB 编码。断言给出
    /// 明确的亮度区间（而不是只比大小），能同时抓住「转换没发生」「写错了通道」
    /// 「用错传输函数」（例如把线性 0.5 当 sRGB 输出会是 128 而不是 188）。
    #[test]
    fn scrgb_white_maps_to_bright_bgra() {
        let Some(device) = hardware_device() else {
            return;
        };
        let white_pixels = fp16_pixels(0x3C00); // 1.0
        let black_pixels = fp16_pixels(0x0000); // 0.0
        let (Some(white_source), Some(black_source)) = (
            create_fp16_texture(&device.device, &white_pixels),
            create_fp16_texture(&device.device, &black_pixels),
        ) else {
            eprintln!("跳过 HDR 色调映射测试：创建 FP16 测试纹理失败");
            return;
        };
        let Ok(mut converter) = HdrToSdr::new(&device, None) else {
            eprintln!("跳过 HDR 色调映射测试：d3dcompiler 不可用");
            return;
        };
        let Ok(target) = super::super::create_pool_texture(
            &device.device,
            WIDTH,
            HEIGHT,
            DXGI_FORMAT_B8G8R8A8_UNORM,
        ) else {
            eprintln!("跳过 HDR 色调映射测试：创建 BGRA8 目标纹理失败");
            return;
        };
        let mut reader = crate::capture::BgraReader::default();
        converter
            .convert(&white_source, &target)
            .expect("白色帧转换");
        let white = reader
            .read(&device.device, &device.context, &target)
            .expect("读回白色帧");
        converter
            .convert(&black_source, &target)
            .expect("黑色帧转换");
        let black = reader
            .read(&device.device, &device.context, &target)
            .expect("读回黑色帧");
        // 取中心像素的绿通道（BGRA 的偏移 1），避开任何边缘效应。
        let center =
            usize::try_from((HEIGHT / 2 * WIDTH + WIDTH / 2) * 4 + 1).expect("偏移应能放进 usize");
        let white_g = white.2[center];
        let black_g = black.2[center];
        assert!(
            white_g > black_g.saturating_add(64),
            "scRGB 1.0 必须明显亮于 0.0（白 {white_g}、黑 {black_g}）——色调映射可能没有生效"
        );
        assert!(
            white_g >= 200,
            "scRGB 1.0 必须接近 sRGB 白（实际 {white_g}）"
        );
        assert!(black_g <= 16, "scRGB 0.0 必须接近黑（实际 {black_g}）");
    }

    /// SDR 白点缩放必须真的进入着色器：线性 0.5 在 scale=1.0 时约 sRGB 188，
    /// 在 scale=0.5 时降到约 166；scale=2.0 会被 `normalize_scale` 收敛回 1.0
    /// （不允许反向提亮）。这条锁住「参数缓冲没绑上 / 忘了用缩放」这类回归——
    /// 画面泛白的现场就是浅灰背景直接变成纯白。
    #[test]
    fn sdr_white_scale_is_applied_to_the_shader() {
        let Some(device) = hardware_device() else {
            return;
        };
        // 0.5 的 f16 位模式是 0x3800。
        let mid_pixels = fp16_pixels(0x3800);
        let Some(source) = create_fp16_texture(&device.device, &mid_pixels) else {
            eprintln!("跳过 HDR 缩放测试：创建 FP16 测试纹理失败");
            return;
        };
        let Ok(mut converter) = HdrToSdr::new(&device, None) else {
            eprintln!("跳过 HDR 缩放测试：d3dcompiler 不可用");
            return;
        };
        let Ok(target) = super::super::create_pool_texture(
            &device.device,
            WIDTH,
            HEIGHT,
            DXGI_FORMAT_B8G8R8A8_UNORM,
        ) else {
            eprintln!("跳过 HDR 缩放测试：创建 BGRA8 目标纹理失败");
            return;
        };
        let mut reader = crate::capture::BgraReader::default();
        let center =
            usize::try_from((HEIGHT / 2 * WIDTH + WIDTH / 2) * 4 + 1).expect("偏移应能放进 usize");
        converter.convert(&source, &target).expect("线性 0.5 转换");
        let unscaled = reader
            .read(&device.device, &device.context, &target)
            .expect("读回未缩放帧")
            .2[center];
        // IEEE 61966-2-1：0.5 → 0.7354 → 187/188。
        assert!(
            (180..=193).contains(&unscaled),
            "线性 0.5 在 scale=1.0 时应约 188（实际 {unscaled}）"
        );
        converter.set_scale(0.5);
        converter
            .convert(&source, &target)
            .expect("线性 0.5 缩放转换");
        let scaled = reader
            .read(&device.device, &device.context, &target)
            .expect("读回缩放帧")
            .2[center];
        // 0.5 * 0.5 = 0.25 → sRGB ≈ 0.537 → 137。
        assert!(
            (130..=145).contains(&scaled),
            "scale=0.5 时线性 0.5 应约 137（实际 {scaled}）——参数缓冲可能没绑定"
        );
    }

    /// 缩放比只允许落在 (0, 1]，畸形值退回 1.0（只做传输函数）。
    #[test]
    fn scale_is_normalized_into_a_sane_range() {
        assert!((normalize_scale(0.4) - 0.4).abs() < f32::EPSILON);
        assert!((normalize_scale(1.0) - 1.0).abs() < f32::EPSILON);
        assert!((normalize_scale(2.5) - 1.0).abs() < f32::EPSILON);
        assert!((normalize_scale(0.0) - 0.05).abs() < f32::EPSILON);
        assert!((normalize_scale(f32::NAN) - FALLBACK_SDR_WHITE_SCALE).abs() < f32::EPSILON);
        assert!((normalize_scale(f32::INFINITY) - FALLBACK_SDR_WHITE_SCALE).abs() < f32::EPSILON);
    }
}

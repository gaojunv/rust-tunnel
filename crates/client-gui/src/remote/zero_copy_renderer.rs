//! 零拷贝直出帧的 **wgpu 着色器上屏**（[`ZeroCopyCallback`]）。
//!
//! 与 [`super::nv12_renderer::Nv12Callback`] 同一套 egui 管线约定：egui-wgpu 在调 `paint` 前
//! 已把视口设成回调 `rect`（物理像素对齐由 `paint_image` 的 `snap_to_physical` 完成）、
//! scissor 设成 clip_rect；这里只画一个覆盖视口的大三角形并按 `target_format.is_srgb()` 选
//! 片元入口（sRGB 目标输出线性值、非 sRGB 目标输出 gamma 编码值，与 egui.wgsl 一致）。
//!
//! # 纹理从哪来
//!
//! [`ZeroCopyCallback::prepare`] 调 [`super::zero_copy::import_texture`]：把 win-video 解码器
//! 导出的 D3D11 共享 BGRA8 纹理经 `wgpu::Device::create_texture_from_hal::<Dx12>` 零拷贝导入成
//! `wgpu::Texture`（`Bgra8Unorm`，不做 CPU 上传/拷贝），绑定成单纹理绑定组。
//!
//! # 放大增强（FSR1 / CAS）
//!
//! 与 NV12 路径同一套用户开关与区间约定（`sharpen` + `use_fsr` + `out_size`）：
//!
//! - **FSR1（默认）**：回调 rect 相对远端画面处于 **1.01×–4× 放大**且强度 > 0 时，走
//!   [`super::zero_copy_fsr::ZeroCopyFsr`] 的两 pass（EASU→`R8Unorm` 离屏 luma → RCAS 与基准
//!   BGRA 采样合成）；区间外回退基准单纹理着色器（不会偷偷改走 CAS）。
//! - **双线性 + CAS**：单 pass 着色器（[`ZERO_COPY_CAS_SHADER`]）对 luma 做 3×3 CAS，按
//!   `foot`（输出像素覆盖的源纹素数）在 1.11×–1.01× 之间淡入，1:1 / 缩小时逐像素等于基准。
//!   缩小时的 4-tap 盒式预滤波与基准着色器一致。
//!
//! 两种算法都只锐化亮度：色度沿用基准双线性采样（`base + (y_sharp - y_base)`），常数场输出
//! 严格不变。细节见各着色器与 [`super::zero_copy_fsr`] 的模块文档。
//!
//! # 失败回退
//!
//! 后端不是 DX12、LUID 不匹配、`OpenSharedHandle` / `Wait` 失败等任何一步出错都会
//! [`super::zero_copy::report_present_failure`]（单向锁存 + 一条 warn）并释放该帧；`paint`
//! 找不到当前帧资源就不画（保留上一帧画面，绝不 panic）。解码适配器看到失败锁存后会把解码器
//! 重建成紧包 NV12 输出，后续走既有 CPU NV12 路径（该路径有自己的 FSR/CAS）。

use std::sync::Arc;

use egui_wgpu::wgpu;

use super::nv12_fsr::fsr_active;
use super::zero_copy::{self, GpuPresentFrame};
use super::zero_copy_fsr::ZeroCopyFsr;

/// 零拷贝单纹理基准上屏的内联 WGSL（顶点阶段与 NV12 着色器相同：无顶点缓冲的大三角形）。
///
/// 采样源是解码端 VideoProcessor 转好的 **全范围 gamma 编码 BGRA8**（BT.709 limited → full
/// RGB，解码端已做完范围/矩阵转换），因此这里只做采样 + 缩放预滤波 + sRGB/线性输出二选一。
pub(crate) const ZERO_COPY_SHADER: &str = r"
struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@group(0) @binding(0) var tex: texture_2d<f32>;
@group(0) @binding(1) var samp: sampler;

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOutput {
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    var uvs = array<vec2<f32>, 3>(
        vec2<f32>(0.0, 1.0),
        vec2<f32>(2.0, 1.0),
        vec2<f32>(0.0, -1.0),
    );
    var out: VertexOutput;
    out.position = vec4<f32>(positions[index], 0.0, 1.0);
    out.uv = uvs[index];
    return out;
}

// 一个输出像素在纹理上覆盖多少纹素（放大时 < 1）。
fn footprint(uv: vec2<f32>) -> f32 {
    let dims = vec2<f32>(textureDimensions(tex));
    return max(length(dpdx(uv) * dims), length(dpdy(uv) * dims));
}

// 显式 mip 级别 0 的采样（与 NV12 着色器同款：不受统一控制流约束，可在 mix/分支里安全调用）。
fn fetch(uv: vec2<f32>) -> vec3<f32> {
    return textureSampleLevel(tex, samp, uv, 0.0).rgb;
}

// 采样 R'G'B'（全范围 gamma 编码）；缩小时按覆盖面积做 4 tap 近似盒式预滤波，避免文字发虚/闪烁。
// `foot <= 1.2`（1:1 原尺寸或放大显示——远程桌面最常见的情况）时盒式权重恒为 0：
// 旧实现无条件算 4 个额外采样再 mix，等于每个像素 5 次纹理读取；提前返回只采 1 次，
// 4K 全屏上屏的采样带宽/着色器耗时显著下降。
fn sample_rgb(uv: vec2<f32>, foot: f32) -> vec3<f32> {
    let base = fetch(uv);
    if (foot <= 1.2) {
        return base;
    }
    let dims = vec2<f32>(textureDimensions(tex));
    let step = foot * 0.25 / dims;
    let boxed = (fetch(uv + vec2<f32>(-step.x, -step.y))
        + fetch(uv + vec2<f32>(step.x, -step.y))
        + fetch(uv + vec2<f32>(-step.x, step.y))
        + fetch(uv + vec2<f32>(step.x, step.y))) * 0.25;
    return mix(base, boxed, smoothstep(1.2, 2.0, foot));
}

// 0-1 sRGB gamma → 0-1 线性（与 egui.wgsl 的 linear_from_gamma_rgb 同一条曲线）。
fn linear_from_gamma_rgb(gamma: vec3<f32>) -> vec3<f32> {
    let cutoff = gamma < vec3<f32>(0.04045);
    let lower = gamma / vec3<f32>(12.92);
    let higher = pow((gamma + vec3<f32>(0.055)) / vec3<f32>(1.055), vec3<f32>(2.4));
    return select(higher, lower, cutoff);
}

// sRGB 目标：片元输出线性值，由硬件编码。
@fragment
fn fs_linear_target(in: VertexOutput) -> @location(0) vec4<f32> {
    return vec4<f32>(linear_from_gamma_rgb(sample_rgb(in.uv, footprint(in.uv))), 1.0);
}

// 非 sRGB 目标：片元输出 gamma 编码值（egui 的约定）。
@fragment
fn fs_gamma_target(in: VertexOutput) -> @location(0) vec4<f32> {
    return vec4<f32>(sample_rgb(in.uv, footprint(in.uv)), 1.0);
}
";

/// 零拷贝单 pass CAS 锐化的内联 WGSL（`use_fsr == false` 且强度 > 0 时选用）。
///
/// 与 NV12 单 pass 的 CAS-Y 同一算法与同一过渡带：`cas_y` 只作用于 Rec.709 luma，
/// `1 - smoothstep(0.90, 0.99, foot)` 把锐化限制在放大区间（1:1 与缩小时逐像素等于基准，
/// 缩小时的基准仍带 4-tap 盒式预滤波）。色度沿用基准双线性采样，只替换亮度（DC 中性）。
pub(crate) const ZERO_COPY_CAS_SHADER: &str = r"
struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@group(0) @binding(0) var tex: texture_2d<f32>;
@group(0) @binding(1) var samp: sampler;

// 上屏参数（binding 2）：`sharpen` 是 CAS 强度，0 = 关闭。
struct Params { sharpen: f32, _pad0: f32, _pad1: f32, _pad2: f32 };
@group(0) @binding(2) var<uniform> params: Params;

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOutput {
    var positions = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(3.0, -1.0),
        vec2<f32>(-1.0, 3.0),
    );
    var uvs = array<vec2<f32>, 3>(
        vec2<f32>(0.0, 1.0),
        vec2<f32>(2.0, 1.0),
        vec2<f32>(0.0, -1.0),
    );
    var out: VertexOutput;
    out.position = vec4<f32>(positions[index], 0.0, 1.0);
    out.uv = uvs[index];
    return out;
}

// 一个输出像素在纹理上覆盖多少纹素（放大时 < 1）。
fn footprint(uv: vec2<f32>) -> f32 {
    let dims = vec2<f32>(textureDimensions(tex));
    return max(length(dpdx(uv) * dims), length(dpdy(uv) * dims));
}

fn fetch(uv: vec2<f32>) -> vec3<f32> {
    return textureSampleLevel(tex, samp, uv, 0.0).rgb;
}

fn luma(rgb: vec3<f32>) -> f32 {
    return dot(rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
}

fn luma_at(uv: vec2<f32>) -> f32 {
    return luma(fetch(uv));
}

// 基准采样：与 `ZERO_COPY_SHADER` 的 `sample_rgb` 逐行一致（含缩小盒式预滤波）。
fn sample_base(uv: vec2<f32>, foot: f32) -> vec3<f32> {
    let base = fetch(uv);
    if (foot <= 1.2) {
        return base;
    }
    let dims = vec2<f32>(textureDimensions(tex));
    let step = foot * 0.25 / dims;
    let boxed = (fetch(uv + vec2<f32>(-step.x, -step.y))
        + fetch(uv + vec2<f32>(step.x, -step.y))
        + fetch(uv + vec2<f32>(-step.x, step.y))
        + fetch(uv + vec2<f32>(step.x, step.y))) * 0.25;
    return mix(base, boxed, smoothstep(1.2, 2.0, foot));
}

// 3×3 亮度 CAS（与 nv12_renderer 的 `cas_y` 同式）；`step` 为一个输出像素在 uv 上的间距。
fn cas_y(uv: vec2<f32>, step: vec2<f32>, strength: f32) -> f32 {
    let e = luma_at(uv);
    let n = luma_at(uv + vec2(0.0, -step.y));
    let s = luma_at(uv + vec2(0.0,  step.y));
    let w = luma_at(uv + vec2(-step.x, 0.0));
    let ea = luma_at(uv + vec2( step.x, 0.0));
    let nw = luma_at(uv + vec2(-step.x, -step.y));
    let ne = luma_at(uv + vec2( step.x, -step.y));
    let sw = luma_at(uv + vec2(-step.x,  step.y));
    let se = luma_at(uv + vec2( step.x,  step.y));
    let mn = clamp(min(min(min(nw, ne), min(sw, se)), min(min(n, s), min(w, ea))), 0.0, 1.0);
    let mx = clamp(max(max(max(nw, ne), max(sw, se)), max(max(n, s), max(w, ea))), 0.0, 1.0);
    let amp  = sqrt(clamp(min(mn, 1.0 - mx) / max(mx, 1e-4), 0.0, 1.0));
    let peak = -1.0 / (8.0 - 3.0 * clamp(strength, 0.0, 1.0));
    let k = amp * peak;
    return clamp((e + k * (n + s + w + ea)) / (1.0 + 4.0 * k), 0.0, 1.0);
}

fn sample_rgb(uv: vec2<f32>, foot: f32, sharpen: f32) -> vec3<f32> {
    // 导数在进入任何条件分支前算好（统一控制流）；缩放过渡带与 NV12 路径一致。
    let ostep = fwidth(uv);
    let base = sample_base(uv, foot);
    if (sharpen <= 0.0) {
        return base;
    }
    let base_y = luma(base);
    let sharp_y = cas_y(uv, ostep, sharpen);
    let y = mix(base_y, sharp_y, 1.0 - smoothstep(0.90, 0.99, foot));
    return clamp(base + vec3<f32>(y - base_y), vec3<f32>(0.0), vec3<f32>(1.0));
}

// 0-1 sRGB gamma → 0-1 线性（与 egui.wgsl 的 linear_from_gamma_rgb 同一条曲线）。
fn linear_from_gamma_rgb(gamma: vec3<f32>) -> vec3<f32> {
    let cutoff = gamma < vec3<f32>(0.04045);
    let lower = gamma / vec3<f32>(12.92);
    let higher = pow((gamma + vec3<f32>(0.055)) / vec3<f32>(1.055), vec3<f32>(2.4));
    return select(higher, lower, cutoff);
}

// sRGB 目标：片元输出线性值，由硬件编码。
@fragment
fn fs_cas_linear_target(in: VertexOutput) -> @location(0) vec4<f32> {
    return vec4<f32>(
        linear_from_gamma_rgb(sample_rgb(in.uv, footprint(in.uv), params.sharpen)),
        1.0,
    );
}

// 非 sRGB 目标：片元输出 gamma 编码值（egui 的约定）。
@fragment
fn fs_cas_gamma_target(in: VertexOutput) -> @location(0) vec4<f32> {
    return vec4<f32>(sample_rgb(in.uv, footprint(in.uv), params.sharpen), 1.0);
}
";

/// 单 pass CAS 所需的 GPU 资源（管线、布局、16 字节 uniform 缓冲）。
struct CasResources {
    /// CAS 片元入口已按 sRGB / 非 sRGB 选定。
    pipeline: wgpu::RenderPipeline,
    /// 绑定布局：纹理 0 + 采样器 1 + uniform 2。
    layout: wgpu::BindGroupLayout,
    /// 每帧由 `prepare` 写入 `[sharpen, 0, 0, 0]`。
    params_buffer: wgpu::Buffer,
}

/// 存在 [`egui_wgpu::CallbackResources`] 里的 GPU 资源（管线、采样器、当前导入纹理的绑定组）。
struct ZeroCopyResources {
    /// 管线编译时使用的目标格式；与回调不一致时整组资源重建。
    target_format: wgpu::TextureFormat,
    /// 基准渲染管线（片元入口已按 sRGB / 非 sRGB 选定）。
    pipeline: wgpu::RenderPipeline,
    /// 基准绑定组布局（单纹理 + 采样器）。
    bind_group_layout: wgpu::BindGroupLayout,
    /// 采样器：线性过滤 + ClampToEdge（缩放交给 GPU）。
    sampler: wgpu::Sampler,
    /// 单 pass CAS 锐化的管线与 uniform。
    cas: CasResources,
    /// FSR1（EASU + RCAS）两 pass 放大增强。
    fsr: ZeroCopyFsr,
    /// 当前已导入的呈现帧（`None` = 本帧没有可画内容）。
    current: Option<CurrentFrame>,
}

/// 当前导入纹理及其各管线绑定组（按帧 `generation` 标识）。
struct CurrentFrame {
    /// 对应的 [`GpuPresentFrame::generation`]。
    generation: u64,
    /// 导入的 wgpu 纹理（保活；drop 时释放 `ID3D12Resource` 的 COM 引用）。
    _texture: wgpu::Texture,
    /// 纹理视图（绑定组内部也持有引用，FSR 绑定组按它重建，这里显式保活）。
    view: wgpu::TextureView,
    /// 基准单纹理绑定组。
    base_bind_group: wgpu::BindGroup,
    /// 单 pass CAS 绑定组（纹理 + 采样器 + 全组共享的 CAS uniform）。
    cas_bind_group: wgpu::BindGroup,
}

impl ZeroCopyResources {
    /// 创建管线、绑定组布局、采样器、uniform 与 FSR 资源（目标格式变化时整体重建）。
    fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Self {
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("zero_copy_sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::FilterMode::Nearest,
            ..wgpu::SamplerDescriptor::default()
        });

        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("zero_copy_bind_group_layout"),
            entries: &[texture_binding(0), sampler_binding(1)],
        });
        let base_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("zero_copy_shader"),
            source: wgpu::ShaderSource::Wgsl(ZERO_COPY_SHADER.into()),
        });
        let fragment_entry = if target_format.is_srgb() {
            "fs_linear_target"
        } else {
            "fs_gamma_target"
        };
        let pipeline = build_pipeline(
            device,
            &base_shader,
            &bind_group_layout,
            target_format,
            "vs_main",
            fragment_entry,
        );

        let cas_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("zero_copy_cas_bind_group_layout"),
            entries: &[
                texture_binding(0),
                sampler_binding(1),
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: std::num::NonZeroU64::new(16),
                    },
                    count: None,
                },
            ],
        });
        let cas_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("zero_copy_cas_shader"),
            source: wgpu::ShaderSource::Wgsl(ZERO_COPY_CAS_SHADER.into()),
        });
        let cas_entry = if target_format.is_srgb() {
            "fs_cas_linear_target"
        } else {
            "fs_cas_gamma_target"
        };
        let cas_pipeline = build_pipeline(
            device,
            &cas_shader,
            &cas_layout,
            target_format,
            "vs_main",
            cas_entry,
        );
        let params_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("zero_copy_cas_params"),
            size: 16,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let fsr = ZeroCopyFsr::new(device, target_format);

        Self {
            target_format,
            pipeline,
            bind_group_layout,
            sampler,
            cas: CasResources {
                pipeline: cas_pipeline,
                layout: cas_layout,
                params_buffer,
            },
            fsr,
            current: None,
        }
    }
}

/// 纹理绑定条目（过滤采样，fragment 可见）。
fn texture_binding(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

/// 采样器绑定条目（过滤采样，fragment 可见）。
fn sampler_binding(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
        count: None,
    }
}

/// 建一条全屏三角形渲染管线（固定顶点入口 + 指定片元入口，REPLACE 混合）。
fn build_pipeline(
    device: &wgpu::Device,
    shader: &wgpu::ShaderModule,
    layout: &wgpu::BindGroupLayout,
    target_format: wgpu::TextureFormat,
    vs_entry: &str,
    fs_entry: &str,
) -> wgpu::RenderPipeline {
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("zero_copy_pipeline_layout"),
        bind_group_layouts: &[layout],
        push_constant_ranges: &[],
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("zero_copy_pipeline"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some(vs_entry),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[],
        },
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            ..wgpu::PrimitiveState::default()
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(fs_entry),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: target_format,
                blend: Some(wgpu::BlendState::REPLACE),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview: None,
        cache: None,
    })
}

/// 本帧选用的放大增强模式（`prepare` 与 `paint` 各自纯函数推导，结论一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SharpenMode {
    /// 不锐化：基准单纹理上屏。
    Off,
    /// 单 pass 双线性 + CAS（`use_fsr == false` 且强度 > 0）。
    Cas,
    /// FSR1（EASU + RCAS）：默认算法，只在 1.01×–4× 放大区间启用。
    Fsr,
}

/// 一帧零拷贝 GPU 共享帧的绘制回调（`egui_wgpu::Callback` 的数据载体）。
pub struct ZeroCopyCallback {
    /// 要呈现的 GPU 帧（与 `FramePaint::Gpu` / 收件箱共享同一 `Arc`）。
    frame: Arc<GpuPresentFrame>,
    /// egui 渲染目标格式（决定片元入口与管线格式）。
    target_format: wgpu::TextureFormat,
    /// 放大锐化强度（CAS 的 `sharpness` / RCAS 的 `con`）；`0.0` = 关闭。
    sharpen: f32,
    /// 是否使用 FSR1（EASU + RCAS）算法；`false` 时用单 pass 双线性 + CAS。
    use_fsr: bool,
    /// 回调 rect 的**物理像素**尺寸（FSR 的离屏目标按它建、并据此判定放大倍率）。
    out_size: (u32, u32),
}

impl ZeroCopyCallback {
    /// 构造一帧零拷贝呈现回调（默认不做放大锐化，与早期行为逐像素一致）。
    #[must_use]
    pub fn new(frame: Arc<GpuPresentFrame>, target_format: wgpu::TextureFormat) -> Self {
        Self {
            frame,
            target_format,
            sharpen: 0.0,
            use_fsr: false,
            out_size: (0, 0),
        }
    }

    /// 设置放大锐化参数：强度（已映射到 0..1，0 = 关）、是否使用 FSR1、回调 rect 物理尺寸。
    #[must_use]
    pub fn with_sharpen(mut self, sharpen: f32, use_fsr: bool, out_size: (u32, u32)) -> Self {
        self.sharpen = sharpen;
        self.use_fsr = use_fsr;
        self.out_size = out_size;
        self
    }

    /// 本帧选用的放大增强模式（与 `prepare` / `paint` 两侧一致）。
    fn sharpen_mode(&self) -> SharpenMode {
        let (w, h) = (self.frame.width(), self.frame.height());
        if fsr_active(self.use_fsr, self.sharpen, (w, h), self.out_size) {
            SharpenMode::Fsr
        } else if !self.use_fsr && self.sharpen > 0.0 {
            SharpenMode::Cas
        } else {
            SharpenMode::Off
        }
    }
}

/// 用 `callback_resources` 里的当前导入纹理把 `frame` 画进 `render_pass`。
///
/// `fsr_on` / `cas_on` 决定选用哪条管线（由 [`ZeroCopyCallback::sharpen_mode`] 得出；未配置的
/// FSR 绑定组或未就绪资源按基准路径回退）。返回是否真的录制了绘制命令。
fn draw_frame(
    frame: &GpuPresentFrame,
    target_format: wgpu::TextureFormat,
    fsr_on: bool,
    cas_on: bool,
    render_pass: &mut wgpu::RenderPass<'static>,
    callback_resources: &egui_wgpu::CallbackResources,
) -> bool {
    let Some(resources) = callback_resources.get::<ZeroCopyResources>() else {
        return false;
    };
    if resources.target_format != target_format {
        return false;
    }
    let Some(current) = resources.current.as_ref() else {
        return false;
    };
    if current.generation != frame.generation() || frame.is_released() {
        return false;
    }
    // FSR 路径：本帧 prepare 已配置好 Present 绑定组，直接用它的管线画。
    if fsr_on {
        if let Some(bind_group) = resources.fsr.present_bind_group() {
            frame.mark_drawn();
            super::present_stats::record_paint();
            render_pass.set_pipeline(resources.fsr.present_pipeline());
            render_pass.set_bind_group(0, bind_group, &[]);
            render_pass.draw(0..3, 0..1);
            return true;
        }
    }
    let (pipeline, bind_group) = if cas_on {
        (&resources.cas.pipeline, &current.cas_bind_group)
    } else {
        (&resources.pipeline, &current.base_bind_group)
    };
    frame.mark_drawn();
    // 帧节奏埋点：与 NV12 路径同一语义（到达 → 真正录制绘制命令）。
    super::present_stats::record_paint();
    render_pass.set_pipeline(pipeline);
    render_pass.set_bind_group(0, bind_group, &[]);
    render_pass.draw(0..3, 0..1);
    true
}

impl egui_wgpu::CallbackTrait for ZeroCopyCallback {
    #[expect(
        clippy::too_many_lines,
        reason = "prepare 按顺序串起导入纹理、CAS uniform、FSR 配置/编码三条路径，写在一起更易核对顺序不变量"
    )]
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen_descriptor: &egui_wgpu::ScreenDescriptor,
        _egui_encoder: &mut wgpu::CommandEncoder,
        callback_resources: &mut egui_wgpu::CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        // 资源不存在或目标格式变了（理论上一个进程内不会变）→ 重建整组资源。
        let needs_rebuild = callback_resources
            .get::<ZeroCopyResources>()
            .is_none_or(|resources| resources.target_format != self.target_format);
        if needs_rebuild {
            callback_resources.insert(ZeroCopyResources::new(device, self.target_format));
        }
        let Some(resources) = callback_resources.get_mut::<ZeroCopyResources>() else {
            return Vec::new();
        };

        // 同一帧被重复重绘（egui 定时/鼠标重绘）不重新导入纹理；但锐化参数/回调 rect 可能
        // 变了（静止重绘时切换开关或拖窗口），所以后续的 uniform 更新与 FSR 配置/编码
        // **不能**被「同帧」短路掉。
        let reuse = resources
            .current
            .as_ref()
            .is_some_and(|current| current.generation == self.frame.generation())
            && !self.frame.is_released()
            && zero_copy::present_enabled();
        if !reuse {
            // 换帧：先丢掉旧帧的 wgpu 纹理包装（旧帧的 release 由 `upload()` / sink 负责，不在这里发）。
            resources.current = None;
            // 帧已释放（被替换/会话复位）或零拷贝已被判定不可用：不画，保留上一帧画面。
            if self.frame.is_released() || !zero_copy::present_enabled() {
                zero_copy::release_present(&self.frame);
                return Vec::new();
            }
            // 首次准备时安装 D3D12 消费端（从 wgpu 设备拿 raw ID3D12Device/ID3D12CommandQueue）。
            if !zero_copy::install_consumer(device) {
                zero_copy::report_present_failure(
                    "wgpu 渲染设备不是 DX12 后端（或 D3D12 消费端初始化失败）",
                );
                zero_copy::release_present(&self.frame);
                return Vec::new();
            }
            // 导入共享 BGRA 纹理（内部已 queue.Wait(produce_fence, produce_value)）。
            match zero_copy::import_texture(
                device,
                &self.frame,
                wgpu::TextureUsages::TEXTURE_BINDING,
            ) {
                Ok(texture) => {
                    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                    let base_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("zero_copy_bind_group"),
                        layout: &resources.bind_group_layout,
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: wgpu::BindingResource::TextureView(&view),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: wgpu::BindingResource::Sampler(&resources.sampler),
                            },
                        ],
                    });
                    let cas_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("zero_copy_cas_bind_group"),
                        layout: &resources.cas.layout,
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: wgpu::BindingResource::TextureView(&view),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: wgpu::BindingResource::Sampler(&resources.sampler),
                            },
                            wgpu::BindGroupEntry {
                                binding: 2,
                                resource: resources.cas.params_buffer.as_entire_binding(),
                            },
                        ],
                    });
                    resources.current = Some(CurrentFrame {
                        generation: self.frame.generation(),
                        _texture: texture,
                        view,
                        base_bind_group,
                        cas_bind_group,
                    });
                }
                Err(err) => {
                    // 任何导入失败：锁存失败并释放本帧（补发 release），后续帧不再画、解码器退回 NV12。
                    zero_copy::report_present_failure(&err);
                    zero_copy::release_present(&self.frame);
                    return Vec::new();
                }
            }
        }

        // 单 pass CAS 的 uniform：每帧/每次重绘都写（开关或滑杆变化立即生效）。
        let mut cas_params = [0u8; 16];
        cas_params[..4].copy_from_slice(&self.sharpen.clamp(0.0, 1.0).to_le_bytes());
        queue.write_buffer(&resources.cas.params_buffer, 0, &cas_params);

        // FSR1 路径：满足 1.01×–4× 放大区间且强度 > 0 时配置并编码 EASU pass。
        // EASU pass 编码进**独立** CommandBuffer 返回，egui-wgpu 会把它排在主 pass 之前提交，
        // 故 `paint` 里能直接采样 EASU 输出（与 NV12 路径同一机制）。
        if self.sharpen_mode() == SharpenMode::Fsr {
            let ZeroCopyResources { fsr, current, .. } = resources;
            if let Some(current) = current.as_ref() {
                let (frame_w, frame_h) = (self.frame.width(), self.frame.height());
                let ready = fsr.configure(
                    device,
                    queue,
                    &current.view,
                    current.generation,
                    (frame_w, frame_h),
                    self.out_size,
                    self.sharpen,
                );
                if ready {
                    let mut encoder =
                        device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                            label: Some("zero_copy_fsr_easu_encoder"),
                        });
                    if fsr.encode_easu(&mut encoder) {
                        return vec![encoder.finish()];
                    }
                }
            }
        }
        Vec::new()
    }

    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        callback_resources: &egui_wgpu::CallbackResources,
    ) {
        // egui-wgpu 在调用 `paint` 前已把视口/scissor 设成本回调的 rect / clip_rect。
        let mode = self.sharpen_mode();
        draw_frame(
            &self.frame,
            self.target_format,
            mode == SharpenMode::Fsr,
            mode == SharpenMode::Cas,
            render_pass,
            callback_resources,
        );
    }
}

/// 测试支撑：走与 [`ZeroCopyCallback::prepare`] / `paint` 相同的导入 + 绘制路径，把一帧画进
/// 离屏目标纹理（真机 GPU 测试用；返回是否真的录制了绘制命令）。
#[cfg(test)]
pub(crate) fn render_frame_for_test(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    encoder: &mut wgpu::CommandEncoder,
    target_view: &wgpu::TextureView,
    target_format: wgpu::TextureFormat,
    callback_resources: &mut egui_wgpu::CallbackResources,
    frame: &Arc<GpuPresentFrame>,
) -> bool {
    render_frame_for_test_with_sharpen(
        device,
        queue,
        encoder,
        target_view,
        target_format,
        callback_resources,
        frame,
        0.0,
        false,
        (frame.width(), frame.height()),
    )
}

/// 测试支撑（带放大增强参数）：`prepare` 返回的 EASU CommandBuffer 会立即提交到 `queue`，
/// 调用方随后提交 `encoder` 即可保证 EASU 先于 Present pass 执行（与 egui-wgpu 的排序等价）。
#[cfg(test)]
#[expect(
    clippy::too_many_arguments,
    reason = "测试入口把回调全部参数逐个透传，打包结构体反而增加样板"
)]
pub(crate) fn render_frame_for_test_with_sharpen(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    encoder: &mut wgpu::CommandEncoder,
    target_view: &wgpu::TextureView,
    target_format: wgpu::TextureFormat,
    callback_resources: &mut egui_wgpu::CallbackResources,
    frame: &Arc<GpuPresentFrame>,
    sharpen: f32,
    use_fsr: bool,
    out_size: (u32, u32),
) -> bool {
    let callback = ZeroCopyCallback::new(Arc::clone(frame), target_format)
        .with_sharpen(sharpen, use_fsr, out_size);
    let screen = egui_wgpu::ScreenDescriptor {
        size_in_pixels: [out_size.0.max(1), out_size.1.max(1)],
        pixels_per_point: 1.0,
    };
    let prepared = <ZeroCopyCallback as egui_wgpu::CallbackTrait>::prepare(
        &callback,
        device,
        queue,
        &screen,
        encoder,
        callback_resources,
    );
    if !prepared.is_empty() {
        queue.submit(prepared);
    }
    let render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("zero_copy_test_target"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: target_view,
            resolve_target: None,
            ops: wgpu::Operations {
                load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                store: wgpu::StoreOp::Store,
            },
        })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
    });
    let mode = callback.sharpen_mode();
    draw_frame(
        frame,
        target_format,
        mode == SharpenMode::Fsr,
        mode == SharpenMode::Cas,
        &mut render_pass.forget_lifetime(),
        callback_resources,
    )
}

#[cfg(test)]
mod tests {
    //! 只覆盖纯逻辑：内联 WGSL 的 naga 语义校验（不需要 GPU）。

    use super::*;

    /// 零拷贝着色器必须能通过 naga 的解析与语义校验（写错重载不会编译报错，而是开会话时 panic）。
    #[test]
    fn zero_copy_shader_is_valid_wgsl() {
        let module = naga::front::wgsl::parse_str(ZERO_COPY_SHADER)
            .expect("零拷贝直出着色器应能通过 WGSL 解析");
        let mut validator = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        );
        validator
            .validate(&module)
            .expect("零拷贝直出着色器应通过语义校验");
    }

    /// 单 pass CAS 着色器必须能通过 naga 的解析与语义校验。
    #[test]
    fn zero_copy_cas_shader_is_valid_wgsl() {
        let module = naga::front::wgsl::parse_str(ZERO_COPY_CAS_SHADER)
            .expect("零拷贝 CAS 着色器应能通过 WGSL 解析");
        let mut validator = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        );
        validator
            .validate(&module)
            .expect("零拷贝 CAS 着色器应通过语义校验");
    }

    /// 构造仅用于模式判定的回调（不导入纹理，`generation` 只用于语义模拟）。
    fn callback_for(
        width: u32,
        height: u32,
        sharpen: f32,
        use_fsr: bool,
        out_size: (u32, u32),
    ) -> ZeroCopyCallback {
        use crate::remote::zero_copy::{GpuFrameInfo, InboxFrame};
        let frame = Arc::new(GpuPresentFrame::new(InboxFrame {
            gpu: GpuFrameInfo {
                width,
                height,
                texture_handle: 1,
                produce_fence_handle: 1,
                produce_value: 1,
                release_fence_handle: 1,
                release_value: 1,
                slot: 0,
                decoder: 1,
            },
            decoder: 1,
            adapter_luid: None,
        }));
        ZeroCopyCallback::new(frame, wgpu::TextureFormat::Rgba8Unorm)
            .with_sharpen(sharpen, use_fsr, out_size)
    }

    /// 模式选择与 NV12 路径同口径：FSR 只在 1.01×–4× 放大区间启用，区间外回退基准
    /// （不偷偷退回 CAS）；CAS 模式由着色器按 `foot` 自行淡出到与基准逐像素一致。
    #[test]
    fn sharpen_mode_follows_range_and_algorithm_rules() {
        assert_eq!(
            callback_for(1920, 1080, 0.0, true, (3840, 2160)).sharpen_mode(),
            SharpenMode::Off,
            "强度 0 关闭"
        );
        assert_eq!(
            callback_for(1920, 1080, 0.42, true, (3840, 2160)).sharpen_mode(),
            SharpenMode::Fsr,
            "2× 放大 + FSR → FSR 路径"
        );
        assert_eq!(
            callback_for(1920, 1080, 0.42, true, (1920, 1080)).sharpen_mode(),
            SharpenMode::Off,
            "1:1 时 FSR 回退基准，不偷偷退回 CAS"
        );
        assert_eq!(
            callback_for(1920, 1080, 0.42, true, (1920 * 5, 1080 * 5)).sharpen_mode(),
            SharpenMode::Off,
            "超过 4× 回退基准"
        );
        assert_eq!(
            callback_for(1920, 1080, 0.42, false, (3840, 2160)).sharpen_mode(),
            SharpenMode::Cas,
            "CAS 模式走单 pass 锐化着色器"
        );
        assert_eq!(
            callback_for(1920, 1080, 0.42, false, (1920, 1080)).sharpen_mode(),
            SharpenMode::Cas,
            "CAS 模式 1:1 仍进单 pass 着色器（由 foot 淡出，输出等于基准）"
        );
    }
}

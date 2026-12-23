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
//! # 失败回退
//!
//! 后端不是 DX12、LUID 不匹配、`OpenSharedHandle` / `Wait` 失败等任何一步出错都会
//! [`super::zero_copy::report_present_failure`]（单向锁存 + 一条 warn）并释放该帧；`paint`
//! 找不到当前帧资源就不画（保留上一帧画面，绝不 panic）。解码适配器看到失败锁存后会把解码器
//! 重建成紧包 NV12 输出，后续走既有 CPU NV12 路径。
//!
//! # 简化点
//!
//! 零拷贝路径暂不接 FSR1 / CAS 放大锐化（NV12 路径保留）；采样器线性过滤 + 缩小时 4-tap 盒式。

use std::sync::Arc;

use egui_wgpu::wgpu;

use super::zero_copy::{self, GpuPresentFrame};

/// 单纹理上屏的内联 WGSL（顶点阶段与 NV12 着色器相同：无顶点缓冲的大三角形）。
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

/// 存在 [`egui_wgpu::CallbackResources`] 里的 GPU 资源（管线、采样器、当前导入纹理的绑定组）。
struct ZeroCopyResources {
    /// 管线编译时使用的目标格式；与回调不一致时整组资源重建。
    target_format: wgpu::TextureFormat,
    /// 渲染管线（片元入口已按 sRGB / 非 sRGB 选定）。
    pipeline: wgpu::RenderPipeline,
    /// 绑定组布局（单纹理 + 采样器）。
    bind_group_layout: wgpu::BindGroupLayout,
    /// 采样器：线性过滤 + ClampToEdge（缩放交给 GPU）。
    sampler: wgpu::Sampler,
    /// 当前已导入的呈现帧（`None` = 本帧没有可画内容）。
    current: Option<CurrentFrame>,
}

/// 当前导入纹理及其绑定组（按帧 `generation` 标识）。
struct CurrentFrame {
    /// 对应的 [`GpuPresentFrame::generation`]。
    generation: u64,
    /// 导入的 wgpu 纹理（保活；drop 时释放 `ID3D12Resource` 的 COM 引用）。
    _texture: wgpu::Texture,
    /// 纹理视图（绑定组内部也持有引用，这里显式保活）。
    _view: wgpu::TextureView,
    /// 单纹理绑定组（纹理视图 + 采样器）。
    bind_group: wgpu::BindGroup,
}

impl ZeroCopyResources {
    /// 创建管线、绑定组布局与采样器（目标格式变化时整体重建）。
    fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("zero_copy_shader"),
            source: wgpu::ShaderSource::Wgsl(ZERO_COPY_SHADER.into()),
        });
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("zero_copy_bind_group_layout"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("zero_copy_pipeline_layout"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });
        // sRGB 目标要求片元输出线性值；非 sRGB 目标要求 gamma 编码值（见 egui.wgsl）。
        let fragment_entry = if target_format.is_srgb() {
            "fs_linear_target"
        } else {
            "fs_gamma_target"
        };
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("zero_copy_pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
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
                module: &shader,
                entry_point: Some(fragment_entry),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview: None,
            cache: None,
        });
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
        Self {
            target_format,
            pipeline,
            bind_group_layout,
            sampler,
            current: None,
        }
    }
}

/// 一帧零拷贝 GPU 共享帧的绘制回调（`egui_wgpu::Callback` 的数据载体）。
pub struct ZeroCopyCallback {
    /// 要呈现的 GPU 帧（与 `FramePaint::Gpu` / 收件箱共享同一 `Arc`）。
    frame: Arc<GpuPresentFrame>,
    /// egui 渲染目标格式（决定片元入口与管线格式）。
    target_format: wgpu::TextureFormat,
}

impl ZeroCopyCallback {
    /// 构造一帧零拷贝呈现回调。
    #[must_use]
    pub fn new(frame: Arc<GpuPresentFrame>, target_format: wgpu::TextureFormat) -> Self {
        Self {
            frame,
            target_format,
        }
    }
}

/// 用 `resources` 里的当前导入纹理把 `frame` 画进 `render_pass`（`prepare` 与本文件的测试共用）。
///
/// 返回是否真的录制了绘制命令（`paint` 的调用方不需要它；测试据此判断本帧是否上屏）。
fn draw_frame(
    frame: &GpuPresentFrame,
    target_format: wgpu::TextureFormat,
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
    frame.mark_drawn();
    // 帧节奏埋点：与 NV12 路径同一语义（到达 → 真正录制绘制命令）。
    super::present_stats::record_paint();
    render_pass.set_pipeline(&resources.pipeline);
    render_pass.set_bind_group(0, &current.bind_group, &[]);
    render_pass.draw(0..3, 0..1);
    true
}

impl egui_wgpu::CallbackTrait for ZeroCopyCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        _queue: &wgpu::Queue,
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
        // 同一帧被重复重绘（egui 定时/鼠标重绘）：当前资源就是它且还没释放 → 直接复用。
        if resources
            .current
            .as_ref()
            .is_some_and(|current| current.generation == self.frame.generation())
            && !self.frame.is_released()
        {
            return Vec::new();
        }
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
        match zero_copy::import_texture(device, &self.frame, wgpu::TextureUsages::TEXTURE_BINDING) {
            Ok(texture) => {
                let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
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
                resources.current = Some(CurrentFrame {
                    generation: self.frame.generation(),
                    _texture: texture,
                    _view: view,
                    bind_group,
                });
            }
            Err(err) => {
                // 任何导入失败：锁存失败并释放本帧（补发 release），后续帧不再画、解码器退回 NV12。
                zero_copy::report_present_failure(&err);
                zero_copy::release_present(&self.frame);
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
        draw_frame(
            &self.frame,
            self.target_format,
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
    let callback = ZeroCopyCallback::new(Arc::clone(frame), target_format);
    let screen = egui_wgpu::ScreenDescriptor {
        size_in_pixels: [frame.width(), frame.height()],
        pixels_per_point: 1.0,
    };
    let _ = <ZeroCopyCallback as egui_wgpu::CallbackTrait>::prepare(
        &callback,
        device,
        queue,
        &screen,
        encoder,
        callback_resources,
    );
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
    draw_frame(
        frame,
        target_format,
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
}

//! 零拷贝直出帧的 FSR1（EASU + RCAS）放大增强（`ZeroCopyCallback` 的锐化路径）。
//!
//! # 与 NV12 路径的差异
//!
//! NV12 路径的源是 `Y`（全分辨率）+ `UV`（半分辨率）两张平面纹理，锐化只作用在 Y 上，
//! 色度继续双线性采样（见 [`super::nv12_fsr`]）。零拷贝路径的源是解码端已经转好的
//! **单张全范围 gamma 编码 BGRA8**（`Bgra8Unorm`）纹理，没有独立的亮度平面，因此这里：
//!
//! 1. 把每个采样点的 RGB 按 Rec.709 亮度系数折成 luma（`0.2126 R + 0.7152 G + 0.0722 B`），
//!    EASU/RCAS 全部只在这条 luma 上做（与 NV12 路径的定位一致：只锐化亮度，不动色度）。
//! 2. **EASU pass（离屏）**：`tex_src`(BGRA8) → `easu_tex`(R8Unorm，尺寸 = 回调 rect 的物理
//!    像素)。12-tap 方向核与边界保护（dering）与 `nv12_fsr` 的 EASU 完全相同，只是取样函数
//!    改为读 BGRA 再折算 luma。
//! 3. **Present pass（画进 egui 目标，视口 = rect）**：对 `easu_tex` 做 RCAS 得到锐化后的
//!    luma，再对 `tex_src` 做一次双线性得到基准 RGB；色度沿用基准采样，只把亮度替换为
//!    `base + (rcas_luma - base_luma)`。常数场下 RCAS 输出不变 → 与基准逐像素一致（DC 中性）。
//!
//! 放大区间判定复用 [`super::nv12_fsr::fsr_active`]（1.01×–4×、开关开、强度 > 0）；区间外由
//! 调用方回退到普通单纹理上屏，**不会**偷偷改走 CAS。
//!
//! # 许可
//!
//! EASU/RCAS 算法来自 AMD FidelityFX-FSR 1.20210629（MIT，Copyright (c) 2021 Advanced
//! Micro Devices, Inc.），本文件是自写 WGSL 移植；声明全文见同目录 `fsr1_NOTICE.txt`。

use std::num::NonZeroU64;

use egui_wgpu::wgpu;

/// EASU 着色器：对 BGRA8 源按 luma 做 12-tap 方向核放大，输出到 R8Unorm 离屏目标。
const EASU_SHADER: &str = r"
struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

// [in_w, in_h, out_w, out_h]
struct EasuParams { in_w: f32, in_h: f32, out_w: f32, out_h: f32 };

@group(0) @binding(0) var tex_src: texture_2d<f32>;
@group(0) @binding(1) var<uniform> easu_params: EasuParams;

@vertex
fn vs_easu(@builtin(vertex_index) index: u32) -> VOut {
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
    var out: VOut;
    out.pos = vec4<f32>(positions[index], 0.0, 1.0);
    out.uv = uvs[index];
    return out;
}

// 取一个源 texel（整数坐标，clamp 到边界）的 Rec.709 luma（源已是全范围 gamma 编码 RGB）。
fn load_y(p: vec2<i32>) -> f32 {
    let dims = vec2<i32>(textureDimensions(tex_src));
    let hi = max(dims - vec2<i32>(1, 1), vec2<i32>(0, 0));
    let rgb = textureLoad(tex_src, clamp(p, vec2<i32>(0, 0), hi), 0).rgb;
    return dot(rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
}

// FsrEasuSetF 的标量版：给定双线性权重 w 与五元组 (lA..lE)，返回 (dirX*w, dirY*w, lenDelta)。
fn quad_term(w: f32, lA: f32, lB: f32, lC: f32, lD: f32, lE: f32) -> vec3<f32> {
    let dc = lD - lC;
    let cb = lC - lB;
    let len_x0 = 1.0 / max(max(abs(dc), abs(cb)), 1e-8);
    let dir_x = lD - lB;
    var wxl = clamp(abs(dir_x) * len_x0, 0.0, 1.0);
    wxl *= wxl;
    let ec = lE - lC;
    let ca = lC - lA;
    let len_y0 = 1.0 / max(max(abs(ec), abs(ca)), 1e-8);
    let dir_y = lE - lA;
    var wyl = clamp(abs(dir_y) * len_y0, 0.0, 1.0);
    wyl *= wyl;
    return vec3<f32>(dir_x * w, dir_y * w, (wxl + wyl) * w);
}

// FsrEasuTapF 的标量版：返回 (luma*w, w)。
fn tap_term(
    off: vec2<f32>,
    dir: vec2<f32>,
    len2: vec2<f32>,
    lob: f32,
    clp: f32,
    luma: f32,
) -> vec2<f32> {
    var v: vec2<f32>;
    v.x = off.x * dir.x + off.y * dir.y;
    v.y = off.x * (-dir.y) + off.y * dir.x;
    v *= len2;
    var d2 = v.x * v.x + v.y * v.y;
    d2 = min(d2, clp);
    var wb = (2.0 / 5.0) * d2 - 1.0;
    var wa = lob * d2 - 1.0;
    wb *= wb;
    wa *= wa;
    wb = (25.0 / 16.0) * wb - (25.0 / 16.0 - 1.0);
    let w = wb * wa;
    return vec2<f32>(luma * w, w);
}

@fragment
fn fs_easu(in: VOut) -> @location(0) vec4<f32> {
    let in_size = vec2<f32>(easu_params.in_w, easu_params.in_h);
    let out_size = vec2<f32>(easu_params.out_w, easu_params.out_h);
    let scale = in_size / out_size;
    let pp = in.pos.xy * scale - 0.5;
    let fp = floor(pp);
    let f = pp - fp;
    let ip = vec2<i32>(fp);

    let b_l = load_y(ip + vec2<i32>(0, -1));
    let c_l = load_y(ip + vec2<i32>(1, -1));
    let e_l = load_y(ip + vec2<i32>(-1, 0));
    let f_l = load_y(ip);
    let g_l = load_y(ip + vec2<i32>(1, 0));
    let h_l = load_y(ip + vec2<i32>(2, 0));
    let i_l = load_y(ip + vec2<i32>(-1, 1));
    let j_l = load_y(ip + vec2<i32>(0, 1));
    let k_l = load_y(ip + vec2<i32>(1, 1));
    let l_l = load_y(ip + vec2<i32>(2, 1));
    let n_l = load_y(ip + vec2<i32>(0, 2));
    let o_l = load_y(ip + vec2<i32>(1, 2));

    let w_s = (1.0 - f.x) * (1.0 - f.y);
    let w_t = f.x * (1.0 - f.y);
    let w_u = (1.0 - f.x) * f.y;
    let w_v = f.x * f.y;

    var dir = vec2<f32>(0.0, 0.0);
    var len = 0.0;
    let s = quad_term(w_s, b_l, e_l, f_l, g_l, j_l);
    dir += s.xy;
    len += s.z;
    let t = quad_term(w_t, c_l, f_l, g_l, h_l, k_l);
    dir += t.xy;
    len += t.z;
    let u = quad_term(w_u, f_l, i_l, j_l, k_l, n_l);
    dir += u.xy;
    len += u.z;
    let vq = quad_term(w_v, g_l, j_l, k_l, l_l, o_l);
    dir += vq.xy;
    len += vq.z;

    let dir_r = dot(dir, dir);
    let zro = dir_r < (1.0 / 32768.0);
    let inv = inverseSqrt(max(dir_r, 1e-16));
    dir = select(dir * inv, vec2<f32>(1.0, 0.0), zro);

    let half_len = len * 0.5;
    let len_sq = half_len * half_len;
    let stretch = dot(dir, dir) / max(max(abs(dir.x), abs(dir.y)), 1e-8);
    let len2 = vec2<f32>(1.0 + (stretch - 1.0) * len_sq, 1.0 - 0.5 * len_sq);
    let lob = 0.5 + ((0.25 - 0.04) - 0.5) * len_sq;
    let clp = 1.0 / max(lob, 1e-8);

    let min4 = min(min(f_l, g_l), min(j_l, k_l));
    let max4 = max(max(f_l, g_l), max(j_l, k_l));

    var a_c = 0.0;
    var a_w = 0.0;
    let t0 = tap_term(vec2<f32>(0.0, -1.0) - f, dir, len2, lob, clp, b_l);
    a_c += t0.x;
    a_w += t0.y;
    let t1 = tap_term(vec2<f32>(1.0, -1.0) - f, dir, len2, lob, clp, c_l);
    a_c += t1.x;
    a_w += t1.y;
    let t2 = tap_term(vec2<f32>(-1.0, 1.0) - f, dir, len2, lob, clp, i_l);
    a_c += t2.x;
    a_w += t2.y;
    let t3 = tap_term(vec2<f32>(0.0, 1.0) - f, dir, len2, lob, clp, j_l);
    a_c += t3.x;
    a_w += t3.y;
    let t4 = tap_term(vec2<f32>(0.0, 0.0) - f, dir, len2, lob, clp, f_l);
    a_c += t4.x;
    a_w += t4.y;
    let t5 = tap_term(vec2<f32>(-1.0, 0.0) - f, dir, len2, lob, clp, e_l);
    a_c += t5.x;
    a_w += t5.y;
    let t6 = tap_term(vec2<f32>(1.0, 1.0) - f, dir, len2, lob, clp, k_l);
    a_c += t6.x;
    a_w += t6.y;
    let t7 = tap_term(vec2<f32>(2.0, 1.0) - f, dir, len2, lob, clp, l_l);
    a_c += t7.x;
    a_w += t7.y;
    let t8 = tap_term(vec2<f32>(2.0, 0.0) - f, dir, len2, lob, clp, h_l);
    a_c += t8.x;
    a_w += t8.y;
    let t9 = tap_term(vec2<f32>(1.0, 0.0) - f, dir, len2, lob, clp, g_l);
    a_c += t9.x;
    a_w += t9.y;
    let t10 = tap_term(vec2<f32>(1.0, 2.0) - f, dir, len2, lob, clp, o_l);
    a_c += t10.x;
    a_w += t10.y;
    let t11 = tap_term(vec2<f32>(0.0, 2.0) - f, dir, len2, lob, clp, n_l);
    a_c += t11.x;
    a_w += t11.y;

    let y = clamp(a_c / max(a_w, 1e-8), min4, max4);
    return vec4<f32>(y, y, y, 1.0);
}
";

/// Present 着色器：对 EASU 输出的 luma 做 RCAS，再与基准 BGRA 采样的色度合成。
const PRESENT_SHADER: &str = r"
struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

// [sharpness, 0, 0, 0]
struct PresentParams { sharp: f32, _a: f32, _b: f32, _c: f32 };

@group(0) @binding(0) var tex_easu: texture_2d<f32>;
@group(0) @binding(1) var tex_src: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;
@group(0) @binding(3) var<uniform> params: PresentParams;

@vertex
fn vs_present(@builtin(vertex_index) index: u32) -> VOut {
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
    var out: VOut;
    out.pos = vec4<f32>(positions[index], 0.0, 1.0);
    out.uv = uvs[index];
    return out;
}

// EASU 输出已经是 luma（[0,1]），直接读。
fn easu_load(p: vec2<i32>) -> f32 {
    let dims = vec2<i32>(textureDimensions(tex_easu));
    let hi = max(dims - vec2<i32>(1, 1), vec2<i32>(0, 0));
    return textureLoad(tex_easu, clamp(p, vec2<i32>(0, 0), hi), 0).r;
}

// FsrRcasF 的标量版（只处理 luma）。与 nv12_fsr 的 RCAS 逐行一致：`con` = 强度（0..1）。
fn rcas(ip: vec2<i32>, con: f32) -> f32 {
    let b = easu_load(ip + vec2<i32>(0, -1));
    let d = easu_load(ip + vec2<i32>(-1, 0));
    let e = easu_load(ip);
    let f = easu_load(ip + vec2<i32>(1, 0));
    let h = easu_load(ip + vec2<i32>(0, 1));
    let mn4 = min(min(b, d), min(f, h));
    let mx4 = max(max(b, d), max(f, h));
    let hit_min = min(mn4, e) / max(4.0 * mx4, 1e-8);
    let denom_h = 4.0 * mn4 - 4.0;
    let inv_h = select(1.0 / denom_h, 0.0, abs(denom_h) < 1e-8);
    let hit_max = (1.0 - max(mx4, e)) * inv_h;
    var lobe = max(-hit_min, hit_max);
    lobe = max(-0.1875, min(lobe, 0.0)) * con;
    let rcp_l = 1.0 / max(4.0 * lobe + 1.0, 1e-8);
    return (lobe * (b + d + f + h) + e) * rcp_l;
}

fn luma(rgb: vec3<f32>) -> f32 {
    return dot(rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
}

fn linear_from_gamma_rgb(gamma: vec3<f32>) -> vec3<f32> {
    let cutoff = gamma < vec3<f32>(0.04045);
    let lower = gamma / vec3<f32>(12.92);
    let higher = pow((gamma + vec3<f32>(0.055)) / vec3<f32>(1.055), vec3<f32>(2.4));
    return select(higher, lower, cutoff);
}

// 把 RCAS 后的 luma 与基准 BGRA 采样的色度合成 gamma 编码 R'G'B'。
//
// 只替换亮度：`base + (y_sharp - y_base)`。色度（base - y_base）原样保留，常数场下
// `y_sharp == y_base` → 输出严格等于 base（DC 中性）。
fn compose(in: VOut) -> vec3<f32> {
    let dims = vec2<f32>(textureDimensions(tex_easu));
    let ip = vec2<i32>(floor(in.uv * dims));
    let sharp_y = clamp(rcas(ip, params.sharp), 0.0, 1.0);
    let base = textureSampleLevel(tex_src, samp, in.uv, 0.0).rgb;
    let base_y = luma(base);
    return clamp(base + vec3<f32>(sharp_y - base_y), vec3<f32>(0.0), vec3<f32>(1.0));
}

@fragment
fn fs_fsr_gamma(in: VOut) -> @location(0) vec4<f32> {
    return vec4<f32>(compose(in), 1.0);
}

@fragment
fn fs_fsr_linear(in: VOut) -> @location(0) vec4<f32> {
    return vec4<f32>(linear_from_gamma_rgb(compose(in)), 1.0);
}
";

/// 零拷贝路径的 FSR1 GPU 资源：EASU / Present 两条管线、离屏 `easu_tex` 与绑定组。
///
/// 与 NV12 路径的 [`super::nv12_fsr::FsrRenderer`] 差异：源纹理（导入的 BGRA8 共享纹理）
/// **每帧换一张新的 `wgpu::Texture`**，所以引用源的绑定组按 `source_generation` 重建；
/// 离屏 `easu_tex` 仍只在 `out_size` 变化时重建。
pub(crate) struct ZeroCopyFsr {
    easu_pipeline: wgpu::RenderPipeline,
    present_pipeline: wgpu::RenderPipeline,
    easu_layout: wgpu::BindGroupLayout,
    present_layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    easu_params_buf: wgpu::Buffer,
    present_params_buf: wgpu::Buffer,
    /// 离屏 EASU 输出视图（纹理由视图持有，无需单独存 `Texture` 句柄）。
    easu_view: Option<wgpu::TextureView>,
    easu_bind_group: Option<wgpu::BindGroup>,
    present_bind_group: Option<wgpu::BindGroup>,
    /// 离屏纹理尺寸（变化时才重建 `easu_view`）。
    out_size: Option<(u32, u32)>,
    /// 当前绑定组引用的源帧代次（新帧 = 新导入纹理，必须重建绑定组）。
    source_generation: Option<u64>,
}

impl ZeroCopyFsr {
    /// 建立管线、布局、采样器与 uniform 缓冲（离屏纹理按 `out_size` 懒建）。
    pub(crate) fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Self {
        let easu_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("zero_copy_fsr_easu_shader"),
            source: wgpu::ShaderSource::Wgsl(EASU_SHADER.into()),
        });
        let present_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("zero_copy_fsr_present_shader"),
            source: wgpu::ShaderSource::Wgsl(PRESENT_SHADER.into()),
        });

        let easu_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("zero_copy_fsr_easu_layout"),
            entries: &[texture_entry(0), uniform_entry(1)],
        });
        let present_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("zero_copy_fsr_present_layout"),
            entries: &[
                texture_entry(0),
                texture_entry(1),
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                uniform_entry(3),
            ],
        });

        let easu_pipeline = build_pipeline(
            device,
            &easu_module,
            &easu_layout,
            wgpu::TextureFormat::R8Unorm,
            "vs_easu",
            "fs_easu",
        );
        let present_entry = if target_format.is_srgb() {
            "fs_fsr_linear"
        } else {
            "fs_fsr_gamma"
        };
        let present_pipeline = build_pipeline(
            device,
            &present_module,
            &present_layout,
            target_format,
            "vs_present",
            present_entry,
        );

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("zero_copy_fsr_sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::FilterMode::Nearest,
            ..wgpu::SamplerDescriptor::default()
        });

        let easu_params_buf = create_uniform(device, "zero_copy_fsr_easu_params");
        let present_params_buf = create_uniform(device, "zero_copy_fsr_present_params");

        Self {
            easu_pipeline,
            present_pipeline,
            easu_layout,
            present_layout,
            sampler,
            easu_params_buf,
            present_params_buf,
            easu_view: None,
            easu_bind_group: None,
            present_bind_group: None,
            out_size: None,
            source_generation: None,
        }
    }

    /// 配置本帧：必要时重建离屏纹理与绑定组，并写入 uniform。返回是否已就绪。
    #[expect(
        clippy::too_many_arguments,
        reason = "内部配置入口，参数都是本帧已知的标量/视图，打包成结构体反而更啰嗦"
    )]
    #[expect(
        clippy::cast_precision_loss,
        reason = "纹理尺寸远小于 2^24，u32→f32 精度足够（只用于写 uniform）"
    )]
    pub(crate) fn configure(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        source: &wgpu::TextureView,
        source_generation: u64,
        in_size: (u32, u32),
        out_size: (u32, u32),
        sharpen: f32,
    ) -> bool {
        let size_changed = self.out_size != Some(out_size);
        if size_changed || self.easu_view.is_none() {
            let tex = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("zero_copy_fsr_easu_tex"),
                size: wgpu::Extent3d {
                    width: out_size.0.max(1),
                    height: out_size.1.max(1),
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::R8Unorm,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            // 视图持有底层纹理（Arc），故无需再单独保存 `tex` 句柄。
            self.easu_view = Some(tex.create_view(&wgpu::TextureViewDescriptor::default()));
            self.out_size = Some(out_size);
        }

        // uniform：[in_w,in_h,out_w,out_h] 与 [sharpen,0,0,0]。
        let mut easu_bytes = [0u8; 16];
        easu_bytes[0..4].copy_from_slice(&(in_size.0 as f32).to_le_bytes());
        easu_bytes[4..8].copy_from_slice(&(in_size.1 as f32).to_le_bytes());
        easu_bytes[8..12].copy_from_slice(&(out_size.0 as f32).to_le_bytes());
        easu_bytes[12..16].copy_from_slice(&(out_size.1 as f32).to_le_bytes());
        queue.write_buffer(&self.easu_params_buf, 0, &easu_bytes);

        let mut present_bytes = [0u8; 16];
        present_bytes[0..4].copy_from_slice(&sharpen.clamp(0.0, 1.0).to_le_bytes());
        queue.write_buffer(&self.present_params_buf, 0, &present_bytes);

        let rebuild = size_changed
            || self.source_generation != Some(source_generation)
            || self.easu_bind_group.is_none()
            || self.present_bind_group.is_none();
        if rebuild {
            let Some(view) = self.easu_view.as_ref() else {
                return false;
            };
            self.easu_bind_group = Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("zero_copy_fsr_easu_bind_group"),
                layout: &self.easu_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(source),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: self.easu_params_buf.as_entire_binding(),
                    },
                ],
            }));
            self.present_bind_group = Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("zero_copy_fsr_present_bind_group"),
                layout: &self.present_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(source),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(&self.sampler),
                    },
                    wgpu::BindGroupEntry {
                        binding: 3,
                        resource: self.present_params_buf.as_entire_binding(),
                    },
                ],
            }));
            self.source_generation = Some(source_generation);
        }
        true
    }

    /// 把 EASU pass 编码进给定 encoder（清屏 + 全屏三角形）。未就绪返回 `false`。
    pub(crate) fn encode_easu(&self, encoder: &mut wgpu::CommandEncoder) -> bool {
        let (Some(view), Some(bind_group)) =
            (self.easu_view.as_ref(), self.easu_bind_group.as_ref())
        else {
            return false;
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("zero_copy_fsr_easu_pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view,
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
        pass.set_pipeline(&self.easu_pipeline);
        pass.set_bind_group(0, bind_group, &[]);
        pass.draw(0..3, 0..1);
        true
    }

    /// Present 管线（目标格式对应的 gamma / linear 入口已在创建时选定）。
    #[must_use]
    pub(crate) fn present_pipeline(&self) -> &wgpu::RenderPipeline {
        &self.present_pipeline
    }

    /// Present 绑定组（未配置时为 `None`）。
    #[must_use]
    pub(crate) fn present_bind_group(&self) -> Option<&wgpu::BindGroup> {
        self.present_bind_group.as_ref()
    }
}

/// 纹理绑定条目（过滤采样，fragment 可见）。
fn texture_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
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

/// uniform 绑定条目（16 字节，fragment 可见）。
fn uniform_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: NonZeroU64::new(16),
        },
        count: None,
    }
}

/// 建一个 16 字节的 uniform 缓冲（内容每帧由 `write_buffer` 覆盖）。
fn create_uniform(device: &wgpu::Device, label: &str) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: 16,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

/// 建一条全屏三角形渲染管线（固定顶点/片元入口，REPLACE 混合）。
fn build_pipeline(
    device: &wgpu::Device,
    module: &wgpu::ShaderModule,
    layout: &wgpu::BindGroupLayout,
    format: wgpu::TextureFormat,
    vs_entry: &str,
    fs_entry: &str,
) -> wgpu::RenderPipeline {
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("zero_copy_fsr_pipeline_layout"),
        bind_group_layouts: &[layout],
        push_constant_ranges: &[],
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("zero_copy_fsr_pipeline"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module,
            entry_point: Some(vs_entry),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            buffers: &[],
        },
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module,
            entry_point: Some(fs_entry),
            compilation_options: wgpu::PipelineCompilationOptions::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(wgpu::BlendState::REPLACE),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview: None,
        cache: None,
    })
}

#[cfg(test)]
mod tests {
    //! 只覆盖纯逻辑：两条 WGSL 的 naga 语义校验（不需要 GPU）。

    use super::*;

    /// EASU 着色器必须能通过 naga 的解析与语义校验。
    #[test]
    fn zero_copy_easu_shader_is_valid_wgsl() {
        let module = naga::front::wgsl::parse_str(EASU_SHADER).expect("零拷贝 EASU 着色器应能解析");
        let mut validator = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        );
        validator
            .validate(&module)
            .expect("零拷贝 EASU 着色器应通过语义校验");
    }

    /// Present 着色器必须能通过 naga 的解析与语义校验。
    #[test]
    fn zero_copy_present_shader_is_valid_wgsl() {
        let module =
            naga::front::wgsl::parse_str(PRESENT_SHADER).expect("零拷贝 Present 着色器应能解析");
        let mut validator = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        );
        validator
            .validate(&module)
            .expect("零拷贝 Present 着色器应通过语义校验");
    }
}

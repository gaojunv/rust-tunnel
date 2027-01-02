//! 零拷贝直出上屏的**真机 GPU 集成测试**（Windows + D3D12；本机 NVIDIA/Intel 均可跑）。
//!
//! 覆盖完整链路：软件 MFT 编码已知图案 → `MfVideoDecoder` `GpuShared` 硬件解码（8 帧，>3 个
//! slot，覆盖 slot 环复用与 release 信号）→ wgpu DX12 按 LUID 选同一块卡 → `ZeroCopyCallback`
//! 的 `prepare`（`OpenSharedHandle` + raw 队列 `Wait(produce)` + `texture_from_raw` +
//! `create_texture_from_hal`）→ 单纹理着色器全屏绘制到离屏 `Rgba8Unorm` 目标 → 读回像素与
//! 编码前图案比对 → `release_present`（被画过的帧：raw 队列上 `读状态 → COMMON` 屏障 +
//! `Signal(release)`）。
//!
//! 全程跑在工作线程里、主测试线程 5 s 超时：GPU 等待卡死（例如 release 漏发导致 slot 环
//! Wait 阻塞）只会让测试失败并打印诊断，不会永久挂住测试进程。

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout,
    clippy::too_many_lines,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::missing_panics_doc,
    clippy::indexing_slicing
)]

use std::future::Future;
use std::pin::pin;
use std::sync::mpsc;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use egui_wgpu::wgpu;
use rust_tunnel_win_video::codec::CodecKind;
use rust_tunnel_win_video::decode::{H264HardwarePreference, H264OutputMode, MfVideoDecoder};
use rust_tunnel_win_video::mft_encoder::MfVideoEncoder;

use crate::remote::zero_copy::{self, GpuFrameInfo, GpuPresentFrame, InboxFrame};
use crate::remote::zero_copy_renderer;

/// 测试画面尺寸（1080p 外的小尺寸，软件编码快、4:2:0 对齐）。
const WIDTH: u32 = 640;
/// 测试画面高度。
const HEIGHT: u32 = 360;
/// 编码帧数（≥6 才能覆盖 3-slot 环的槽位复用）。
const FRAMES: usize = 8;
/// 离屏呈现目标格式（非 sRGB → 着色器走 `fs_gamma_target`，读回字节即采样到的 R'G'B'）。
const TARGET_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

/// 测试图案（与 win-video 第一阶段互操作测试同款）：8 条竖向纯色条 + 随帧移动的白色方块。
fn test_pattern(width: u32, height: u32, frame: u32) -> Vec<u8> {
    const BARS: [(u8, u8, u8); 8] = [
        (235, 30, 30),
        (30, 200, 40),
        (40, 60, 220),
        (230, 220, 40),
        (40, 210, 220),
        (210, 50, 200),
        (240, 240, 240),
        (90, 90, 90),
    ];
    let bar_width = (width / 8).max(1);
    let span_x = width.saturating_sub(64).max(1);
    let span_y = height.saturating_sub(64).max(1);
    let block_x = (frame * 53) % span_x;
    let block_y = (frame * 29) % span_y;
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let (mut r, mut g, mut b) = BARS[((x / bar_width) as usize) % BARS.len()];
            if x >= block_x && x < block_x + 64 && y >= block_y && y < block_y + 64 {
                r = 250;
                g = 250;
                b = 250;
            }
            rgba.extend_from_slice(&[r, g, b, 255]);
        }
    }
    rgba
}

/// 极简阻塞执行器：wgpu 的 `request_device` future 通常第一次 poll 就就绪，否则让出线程重试。
fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut cx) {
            return value;
        }
        std::thread::yield_now();
    }
}

/// GPU 帧与编码前图案的 RGB 误差统计（目标纹理是 `Rgba8Unorm`，字节序就是 RGBA）。
struct ColorError {
    /// 全帧 RGB 平均绝对差。
    mean: f64,
    /// 单通道最大绝对差。
    max: u32,
    /// `alpha != 255` 的像素数。
    alpha_bad: usize,
}

fn color_error(rendered_rgba: &[u8], expected_rgba: &[u8]) -> ColorError {
    assert_eq!(
        rendered_rgba.len(),
        expected_rgba.len(),
        "读回字节数应与图案一致"
    );
    let mut sum = 0u64;
    let mut max = 0u32;
    let mut alpha_bad = 0usize;
    let mut channels = 0u64;
    for (got, want) in rendered_rgba
        .as_chunks::<4>()
        .0
        .iter()
        .zip(expected_rgba.as_chunks::<4>().0.iter())
    {
        for channel in 0..3 {
            let diff = u32::from(got[channel].abs_diff(want[channel]));
            sum += u64::from(diff);
            max = max.max(diff);
            channels += 1;
        }
        if got[3] != 255 {
            alpha_bad += 1;
        }
    }
    ColorError {
        mean: sum as f64 / channels.max(1) as f64,
        max,
        alpha_bad,
    }
}

/// 两帧渲染结果里「任一 RGB 通道差 > 24」的像素数（验证帧内容确实随帧更新）。
fn changed_pixels(previous: &[u8], current: &[u8]) -> usize {
    previous
        .as_chunks::<4>()
        .0
        .iter()
        .zip(current.as_chunks::<4>().0.iter())
        .filter(|(a, b)| {
            a[0].abs_diff(b[0]) > 24 || a[1].abs_diff(b[1]) > 24 || a[2].abs_diff(b[2]) > 24
        })
        .count()
}

/// 真机测试本体（在工作线程里跑；任何失败都以 `Err(原因)` 返回，由主线程汇报）。
fn run_gpu_test() -> Result<String, String> {
    // a) 软件 H.264 编码器生成已知画面（每帧一个 4 字节长度前缀 + Annex B 访问单元）。
    let mut encoder = MfVideoEncoder::new_software(WIDTH, HEIGHT, 30, 4000)
        .map_err(|err| format!("系统自带软件 H.264 编码器不可用: {err}"))?;
    let mut packets: Vec<Vec<u8>> = Vec::new();
    let mut patterns: Vec<Vec<u8>> = Vec::new();
    for index in 0..FRAMES {
        let rgba = test_pattern(WIDTH, HEIGHT, u32::try_from(index).unwrap_or(0));
        let packet = encoder
            .encode_rgba(&rgba, index == 0)
            .map_err(|err| format!("软件 H.264 编码第 {index} 帧失败: {err}"))?;
        if packet.data.is_empty() {
            continue;
        }
        packets.push(packet.data);
        patterns.push(rgba);
    }
    if packets.len() < 6 {
        return Err(format!(
            "编码产帧不足（{} 帧），无法覆盖 3-slot 复用",
            packets.len()
        ));
    }

    // b) DXVA 硬件解码器，GpuShared 输出模式（解码结果留在 GPU 上）。
    let mut decoder = MfVideoDecoder::new_with_codec_preference_and_output(
        WIDTH,
        HEIGHT,
        CodecKind::H264,
        H264HardwarePreference::RequireHardware,
        H264OutputMode::GpuShared,
    )
    .map_err(|err| format!("DXVA 硬件解码器（GpuShared）不可用: {err}"))?;
    let luid = decoder
        .gpu_adapter_luid()
        .ok_or_else(|| "DXVA 解码器没有给出适配器 LUID".to_owned())?;
    let adapter_name = decoder.adapter_name().unwrap_or("?").to_owned();

    // c) wgpu DX12 实例：枚举适配器，按 LUID 找与解码器同一块卡。
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends: wgpu::Backends::DX12,
        ..wgpu::InstanceDescriptor::default()
    });
    let candidates = instance.enumerate_adapters(wgpu::Backends::DX12);
    if candidates.is_empty() {
        return Err("wgpu 没枚举到任何 DX12 适配器".to_owned());
    }
    let mut diagnostic = Vec::new();
    let mut chosen = None;
    for adapter in candidates {
        let info = adapter.get_info();
        let adapter_luid = zero_copy::adapter_luid(&adapter);
        diagnostic.push(format!(
            "{} [{:?}] LUID {:?}",
            info.name, info.backend, adapter_luid
        ));
        if adapter_luid == Some(luid) {
            chosen = Some(adapter);
            break;
        }
    }
    let adapter = chosen.ok_or_else(|| {
        format!("没有与解码器 LUID {luid:#x} 匹配的 DX12 适配器（候选：{diagnostic:?}）")
    })?;
    let device_info = adapter.get_info();
    let (device, queue) = block_on(adapter.request_device(
        &wgpu::DeviceDescriptor {
            label: Some("zero_copy_gpu_test"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            memory_hints: wgpu::MemoryHints::default(),
        },
        None,
    ))
    .map_err(|err| format!("request_device（LUID {luid:#x}）失败: {err}"))?;

    // 登记上屏适配器 LUID（`ZeroCopyCallback::prepare` 依赖 `present_enabled()`）。
    zero_copy::set_present_adapter_luid(Some(luid));

    // d) 离屏呈现目标 + 回读缓冲（行距 640×4=2560 已是 256 的倍数，无需填充）。
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("zero_copy_test_target"),
        size: wgpu::Extent3d {
            width: WIDTH,
            height: HEIGHT,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: TARGET_FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let target_view = target.create_view(&wgpu::TextureViewDescriptor::default());
    let row_bytes = WIDTH * 4;
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("zero_copy_test_readback"),
        size: u64::from(row_bytes * HEIGHT),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut callback_resources = egui_wgpu::CallbackResources::default();

    // e) 逐帧：解码 → 收件箱条目 → `ZeroCopyCallback` 导入+绘制 → 读回比对 → 释放（屏障+Signal）。
    let mut gpu_frames = 0usize;
    let mut error_sum = 0.0f64;
    let mut worst_max = 0u32;
    let mut alpha_bad_total = 0usize;
    let mut previous: Option<Vec<u8>> = None;
    let mut min_changed = usize::MAX;
    let mut distinct_handles = std::collections::HashSet::new();
    let mut distinct_slots = std::collections::HashSet::new();
    let mut first_decode_us = 0u64;
    let mut first_import_us = 0u64;

    for (index, packet) in packets.iter().enumerate() {
        let decode_started = Instant::now();
        let frame = decoder
            .decode(packet)
            .map_err(|err| format!("第 {index} 帧 GpuShared 解码失败: {err}"))?;
        let decode_us = u64::try_from(decode_started.elapsed().as_micros()).unwrap_or(u64::MAX);
        let Some(frame) = frame else {
            continue;
        };
        let gpu = frame.gpu.ok_or_else(|| {
            format!(
                "第 {gpu_frames} 帧没有产出 GPU 共享帧（fallback={:?}）",
                decoder.gpu_fallback_reason()
            )
        })?;
        if gpu_frames == 0 {
            first_decode_us = decode_us;
        }
        distinct_handles.insert(gpu.texture_handle);
        distinct_slots.insert(gpu.slot);
        let expected = patterns
            .get(index)
            .ok_or_else(|| format!("第 {index} 帧缺少对应图案"))?;
        let present = Arc::new(GpuPresentFrame::new(InboxFrame {
            gpu: GpuFrameInfo {
                width: gpu.width,
                height: gpu.height,
                texture_handle: gpu.texture_handle,
                produce_fence_handle: gpu.produce_fence_handle,
                produce_value: gpu.produce_value,
                release_fence_handle: gpu.release_fence_handle,
                release_value: gpu.release_value,
                slot: gpu.slot,
                decoder: 1,
            },
            decoder: 1,
            adapter_luid: decoder.gpu_adapter_luid(),
        }));
        if (gpu.width, gpu.height) != (WIDTH, HEIGHT) {
            return Err(format!(
                "第 {gpu_frames} 帧 GPU 尺寸 {}x{} 与预期 {WIDTH}x{HEIGHT} 不符",
                gpu.width, gpu.height
            ));
        }
        // 渲染 + 拷贝回读缓冲。
        let import_started = Instant::now();
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("zero_copy_gpu_test_encoder"),
        });
        let drew = zero_copy_renderer::render_frame_for_test(
            &device,
            &queue,
            &mut encoder,
            &target_view,
            TARGET_FORMAT,
            &mut callback_resources,
            &present,
        );
        if gpu_frames == 0 {
            first_import_us =
                u64::try_from(import_started.elapsed().as_micros()).unwrap_or(u64::MAX);
        }
        if !drew {
            return Err(format!(
                "第 {gpu_frames} 帧没有录制任何绘制命令（prepare 导入失败？failed={}）",
                zero_copy::present_failed()
            ));
        }
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(row_bytes),
                    rows_per_image: Some(HEIGHT),
                },
            },
            wgpu::Extent3d {
                width: WIDTH,
                height: HEIGHT,
                depth_or_array_layers: 1,
            },
        );
        queue.submit(Some(encoder.finish()));

        // 读回像素（map_async + Wait，2 s 超时防卡死）。
        let slice = readback.slice(..);
        let (map_tx, map_rx) = mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = map_tx.send(result);
        });
        let _ = device.poll(wgpu::Maintain::Wait);
        match map_rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(())) => {}
            Ok(Err(err)) => return Err(format!("第 {gpu_frames} 帧 map_async 失败: {err}")),
            Err(_) => {
                return Err(format!(
                    "第 {gpu_frames} 帧等待 map_async 超时（GPU 卡在 Wait(produce)/绘制？）"
                ));
            }
        }
        let rendered: Vec<u8> = {
            let data = slice.get_mapped_range();
            data.to_vec()
        };
        readback.unmap();

        // 释放本帧：被画过的帧在 raw 队列上先回退 COMMON 再 Signal(release)（排在刚才 submit 之后）。
        zero_copy::release_present(&present);

        // 颜色/透明度比对。
        let error = color_error(&rendered, expected);
        println!(
            "帧 {gpu_frames} slot={} 句柄={:#x} produce={} 误差均值={:.3}/255 最大={} alpha≠255={}",
            gpu.slot, gpu.texture_handle, gpu.produce_value, error.mean, error.max, error.alpha_bad
        );
        if error.alpha_bad > 0 {
            return Err(format!(
                "第 {gpu_frames} 帧有 {} 个像素 alpha≠255（应恒为 255）",
                error.alpha_bad
            ));
        }
        if error.mean > 8.0 {
            return Err(format!(
                "第 {gpu_frames} 帧颜色平均误差 {:.3}/255 超容差（应 ≤8.0）",
                error.mean
            ));
        }
        error_sum += error.mean;
        worst_max = worst_max.max(error.max);
        alpha_bad_total += error.alpha_bad;
        if let Some(prev) = &previous {
            let changed = changed_pixels(prev, &rendered);
            min_changed = min_changed.min(changed);
            if changed < 2_000 {
                return Err(format!(
                    "第 {gpu_frames} 帧与上一帧只有 {changed} 个像素变化（白色方块 64×64 应 ≥2000）"
                ));
            }
        }
        previous = Some(rendered);
        gpu_frames += 1;
    }

    // f) 协议与覆盖度断言。
    if gpu_frames < 6 {
        return Err(format!(
            "成功帧数 {gpu_frames} 不足（至少 6 帧才能覆盖 3-slot 复用）"
        ));
    }
    if decoder.gpu_fallback_reason().is_some() {
        return Err(format!(
            "GpuShared 路径发生了降级：{:?}",
            decoder.gpu_fallback_reason()
        ));
    }
    if !decoder.hardware_buffers_seen() {
        return Err("GpuShared 路径没有收到 IMFDXGIBuffer（DXVA 未生效）".to_owned());
    }
    if distinct_handles.len() != 3 || distinct_slots.len() != 3 {
        return Err(format!(
            "应覆盖 3 个 slot / 3 张共享纹理（实际 slot={distinct_slots:?} 句柄数={}）",
            distinct_handles.len()
        ));
    }
    if alpha_bad_total != 0 {
        return Err(format!("alpha≠255 像素累计 {alpha_bad_total}"));
    }

    Ok(format!(
        "\n=== 零拷贝直出上屏真机结果 ===\n解码适配器：{adapter_name}（LUID {luid:#x}）\nwgpu 适配器：{} [{:?}]（同 LUID）\n成功帧数：{gpu_frames}（覆盖 3 slot 复用 {} 次）\n颜色误差：均值 {:.3}/255，最大 {worst_max}/255，alpha≠255 像素 0\n帧间最小变化像素数：{min_changed}\n首帧耗时：解码 {first_decode_us} us / 导入+绘制录制 {first_import_us} us\n",
        device_info.name,
        device_info.backend,
        gpu_frames.saturating_sub(3),
        error_sum / gpu_frames as f64,
    ))
}

/// 真机 GPU 测试串行锁：`zero_copy` 的消费端 / `present_enabled` 是进程级全局状态，
/// 两个真机测试并发会互相安装/争用 D3D12 消费端。
static GPU_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lock_gpu_test() -> std::sync::MutexGuard<'static, ()> {
    GPU_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// **真机 GPU 主测**：wgpu DX12 导入 win-video 解码器的共享 BGRA 纹理并着色器绘制上屏（8 帧）。
#[test]
fn zero_copy_wgpu_dx12_import_and_render_real_gpu() {
    let _guard = lock_gpu_test();
    let (tx, rx) = mpsc::channel::<Result<String, String>>();
    let spawned = std::thread::Builder::new()
        .name("zero-copy-gpu-test".to_owned())
        .spawn(move || {
            let _ = tx.send(run_gpu_test());
        });
    if let Err(err) = spawned {
        panic!("无法启动真机 GPU 测试线程：{err}");
    }
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(report)) => println!("{report}"),
        Ok(Err(err)) => panic!("真机零拷贝 GPU 测试失败：{err}"),
        Err(err) => panic!(
            "真机零拷贝 GPU 测试超时（>5 s）：可能卡在 D3D12 Wait / map_async（slot 复用 release 漏发？）: {err}"
        ),
    }
}

/// 用指定放大增强参数把 `frame` 画到 `out_size` 离屏目标并读回 RGBA 字节。
fn render_zero_copy_variant(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    callback_resources: &mut egui_wgpu::CallbackResources,
    frame: &Arc<GpuPresentFrame>,
    sharpen: f32,
    use_fsr: bool,
    out_size: (u32, u32),
) -> Result<Vec<u8>, String> {
    let (width, height) = out_size;
    let row_bytes = width * 4;
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("zero_copy_sharpen_target"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: TARGET_FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = target.create_view(&wgpu::TextureViewDescriptor::default());
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("zero_copy_sharpen_readback"),
        size: u64::from(row_bytes * height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("zero_copy_sharpen_encoder"),
    });
    let drew = zero_copy_renderer::render_frame_for_test_with_sharpen(
        device,
        queue,
        &mut encoder,
        &view,
        TARGET_FORMAT,
        callback_resources,
        frame,
        sharpen,
        use_fsr,
        out_size,
    );
    if !drew {
        return Err(format!(
            "sharpen={sharpen} use_fsr={use_fsr} out={out_size:?} 没有录制绘制命令"
        ));
    }
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture: &target,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row_bytes),
                rows_per_image: Some(height),
            },
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    queue.submit(Some(encoder.finish()));
    let slice = readback.slice(..);
    let (map_tx, map_rx) = mpsc::channel();
    slice.map_async(wgpu::MapMode::Read, move |result| {
        let _ = map_tx.send(result);
    });
    let _ = device.poll(wgpu::Maintain::Wait);
    match map_rx.recv_timeout(Duration::from_secs(2)) {
        Ok(Ok(())) => {}
        Ok(Err(err)) => return Err(format!("读回 map_async 失败: {err}")),
        Err(_) => return Err("等待读回 map_async 超时".to_owned()),
    }
    let pixels = {
        let data = slice.get_mapped_range();
        data.to_vec()
    };
    readback.unmap();
    Ok(pixels)
}

/// 任一 RGB 通道差超过 `threshold` 的像素数。
fn changed_pixels_over(a: &[u8], b: &[u8], threshold: u8) -> usize {
    a.as_chunks::<4>()
        .0
        .iter()
        .zip(b.as_chunks::<4>().0.iter())
        .filter(|(p, q)| {
            p[0].abs_diff(q[0]) > threshold
                || p[1].abs_diff(q[1]) > threshold
                || p[2].abs_diff(q[2]) > threshold
        })
        .count()
}

/// 亮度相邻差分绝对和（边缘越锐 → 能量越高）。
fn luma_gradient_energy(rgba: &[u8], width: u32, height: u32) -> f64 {
    let luma = |x: u32, y: u32| -> f64 {
        let offset = ((y * width + x) * 4) as usize;
        0.2126 * f64::from(rgba[offset])
            + 0.7152 * f64::from(rgba[offset + 1])
            + 0.0722 * f64::from(rgba[offset + 2])
    };
    let mut sum = 0.0;
    for y in 0..height {
        for x in 0..width.saturating_sub(1) {
            sum += (luma(x, y) - luma(x + 1, y)).abs();
        }
    }
    for y in 0..height.saturating_sub(1) {
        for x in 0..width {
            sum += (luma(x, y) - luma(x, y + 1)).abs();
        }
    }
    sum
}

/// 真机验证零拷贝路径的放大增强：2× 时 CAS / FSR 确实改变输出并提升边缘梯度、平场不偏色；
/// 1:1 时 CAS / FSR 都必须逐字节等于双线性基准（不进锐化 / 平滑淡出）。
fn run_sharpen_gpu_test() -> Result<String, String> {
    let mut encoder = MfVideoEncoder::new_software(WIDTH, HEIGHT, 30, 4000)
        .map_err(|err| format!("系统自带软件 H.264 编码器不可用: {err}"))?;
    let rgba = test_pattern(WIDTH, HEIGHT, 0);
    let packet = encoder
        .encode_rgba(&rgba, true)
        .map_err(|err| format!("软件 H.264 编码失败: {err}"))?;
    if packet.data.is_empty() {
        return Err("编码结果为空".to_owned());
    }
    let mut decoder = MfVideoDecoder::new_with_codec_preference_and_output(
        WIDTH,
        HEIGHT,
        CodecKind::H264,
        H264HardwarePreference::RequireHardware,
        H264OutputMode::GpuShared,
    )
    .map_err(|err| format!("DXVA 硬件解码器（GpuShared）不可用: {err}"))?;
    let luid = decoder
        .gpu_adapter_luid()
        .ok_or_else(|| "DXVA 解码器没有给出适配器 LUID".to_owned())?;
    let adapter_name = decoder.adapter_name().unwrap_or("?").to_owned();
    let decoded = decoder
        .decode(&packet.data)
        .map_err(|err| format!("首帧 GpuShared 解码失败: {err}"))?;
    let frame = decoded.ok_or_else(|| "首帧解码没有产出帧".to_owned())?;
    let gpu = frame.gpu.ok_or_else(|| {
        format!(
            "首帧没有产出 GPU 共享帧（fallback={:?}）",
            decoder.gpu_fallback_reason()
        )
    })?;

    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends: wgpu::Backends::DX12,
        ..wgpu::InstanceDescriptor::default()
    });
    let adapter = instance
        .enumerate_adapters(wgpu::Backends::DX12)
        .into_iter()
        .find(|adapter| zero_copy::adapter_luid(adapter) == Some(luid))
        .ok_or_else(|| format!("没有与解码器 LUID {luid:#x} 匹配的 DX12 适配器"))?;
    let (device, queue) = block_on(adapter.request_device(
        &wgpu::DeviceDescriptor {
            label: Some("zero_copy_sharpen_gpu_test"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            memory_hints: wgpu::MemoryHints::default(),
        },
        None,
    ))
    .map_err(|err| format!("request_device（LUID {luid:#x}）失败: {err}"))?;
    zero_copy::set_present_adapter_luid(Some(luid));

    let present = Arc::new(GpuPresentFrame::new(InboxFrame {
        gpu: GpuFrameInfo {
            width: gpu.width,
            height: gpu.height,
            texture_handle: gpu.texture_handle,
            produce_fence_handle: gpu.produce_fence_handle,
            produce_value: gpu.produce_value,
            release_fence_handle: gpu.release_fence_handle,
            release_value: gpu.release_value,
            slot: gpu.slot,
            decoder: 1,
        },
        decoder: 1,
        adapter_luid: decoder.gpu_adapter_luid(),
    }));
    let mut callback_resources = egui_wgpu::CallbackResources::default();
    let upscaled = (WIDTH * 2, HEIGHT * 2);
    let native = (WIDTH, HEIGHT);

    let plain_upscaled = render_zero_copy_variant(
        &device,
        &queue,
        &mut callback_resources,
        &present,
        0.0,
        false,
        upscaled,
    )?;
    let cas_2x = render_zero_copy_variant(
        &device,
        &queue,
        &mut callback_resources,
        &present,
        0.42,
        false,
        upscaled,
    )?;
    let fsr_2x = render_zero_copy_variant(
        &device,
        &queue,
        &mut callback_resources,
        &present,
        0.42,
        true,
        upscaled,
    )?;
    let plain_native = render_zero_copy_variant(
        &device,
        &queue,
        &mut callback_resources,
        &present,
        0.0,
        false,
        native,
    )?;
    let cas_1x = render_zero_copy_variant(
        &device,
        &queue,
        &mut callback_resources,
        &present,
        0.42,
        false,
        native,
    )?;
    let fsr_1x = render_zero_copy_variant(
        &device,
        &queue,
        &mut callback_resources,
        &present,
        0.42,
        true,
        native,
    )?;
    drop(callback_resources);
    zero_copy::release_present(&present);

    if cas_1x != plain_native {
        return Err(format!(
            "CAS 1:1 应逐字节等于双线性（差异像素 {}）",
            changed_pixels_over(&cas_1x, &plain_native, 0)
        ));
    }
    if fsr_1x != plain_native {
        return Err(format!(
            "FSR 1:1 应逐字节等于双线性（差异像素 {}）",
            changed_pixels_over(&fsr_1x, &plain_native, 0)
        ));
    }

    let cas_vs_off = changed_pixels_over(&plain_upscaled, &cas_2x, 4);
    let fsr_vs_off = changed_pixels_over(&plain_upscaled, &fsr_2x, 4);
    let cas_vs_fsr = changed_pixels_over(&fsr_2x, &cas_2x, 4);
    let energy_off = luma_gradient_energy(&plain_upscaled, upscaled.0, upscaled.1);
    let energy_cas = luma_gradient_energy(&cas_2x, upscaled.0, upscaled.1);
    let energy_fsr = luma_gradient_energy(&fsr_2x, upscaled.0, upscaled.1);
    if cas_vs_off < 1_000 {
        return Err(format!("2× CAS 只改了 {cas_vs_off} 个像素（应 ≥1000）"));
    }
    if fsr_vs_off < 1_000 {
        return Err(format!("2× FSR 只改了 {fsr_vs_off} 个像素（应 ≥1000）"));
    }
    if cas_vs_fsr < 200 {
        return Err(format!(
            "2× CAS 与 FSR 只差 {cas_vs_fsr} 个像素（应为两种算法）"
        ));
    }
    if energy_cas <= energy_off * 1.02 {
        return Err(format!(
            "2× CAS 未提升边缘梯度：双线性 {energy_off:.0} → CAS {energy_cas:.0}"
        ));
    }
    if energy_fsr <= energy_off * 1.02 {
        return Err(format!(
            "2× FSR 未提升边缘梯度：双线性 {energy_off:.0} → FSR {energy_fsr:.0}"
        ));
    }
    // 第一条色条内部（源 (40,180) → 2× 目标 (80,360)）：平场颜色不得被锐化推偏。
    let probe = ((360 * upscaled.0 + 80) * 4) as usize;
    for (name, image) in [("CAS", &cas_2x), ("FSR", &fsr_2x)] {
        for channel in 0..3 {
            let diff = plain_upscaled[probe + channel].abs_diff(image[probe + channel]);
            if diff > 4 {
                return Err(format!(
                    "2× {name} 平场颜色漂移：通道 {channel} 与双线性差 {diff}/255"
                ));
            }
        }
    }

    Ok(format!(
        "\n=== 零拷贝放大增强真机结果 ===\n解码适配器：{adapter_name}（LUID {luid:#x}）\n2× 改像素数：CAS {cas_vs_off} / FSR {fsr_vs_off}（二者互差 {cas_vs_fsr}）\n边缘梯度能量：双线性 {energy_off:.0} → CAS {energy_cas:.0} / FSR {energy_fsr:.0}\n1:1 逐字节不变：CAS 与 FSR 均与双线性完全一致\n平场颜色保持（色条内部 RGB 与双线性差 ≤4/255）\n"
    ))
}

/// **真机 GPU 放大增强测**：零拷贝路径在 2× 放大下 CAS / FSR 生效且提升边缘梯度，1:1 逐字节不变。
#[test]
fn zero_copy_sharpen_paths_real_gpu() {
    let _guard = lock_gpu_test();
    let (tx, rx) = mpsc::channel::<Result<String, String>>();
    let spawned = std::thread::Builder::new()
        .name("zero-copy-sharpen-gpu-test".to_owned())
        .spawn(move || {
            let _ = tx.send(run_sharpen_gpu_test());
        });
    if let Err(err) = spawned {
        panic!("无法启动真机 GPU 测试线程：{err}");
    }
    match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(report)) => println!("{report}"),
        Ok(Err(err)) => panic!("零拷贝放大增强真机测试失败：{err}"),
        Err(err) => panic!("零拷贝放大增强真机测试超时（>10 s）: {err}"),
    }
}

/// **真机 GPU 基准（`#[ignore]`）**：4K 全屏单次采样（常用 1:1 / 放大路径）相比旧版
/// 无条件 4 次额外采样（缩小时盒式预滤波）节省的 GPU 时间。
///
/// 运行：`cargo test -p rust-tunnel-client-gui --bin rust-tunnel-client-gui --target x86_64-pc-windows-gnu zero_copy_shader_branch_benchmark -- --ignored --nocapture`
#[test]
#[ignore = "真机 GPU 性能观察（4K 离屏渲染），手动运行"]
fn zero_copy_shader_branch_benchmark_real_gpu() {
    const W: u32 = 3840;
    const H: u32 = 2160;
    const PASSES_PER_SUBMIT: usize = 20;

    fn build(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        shader_src: &str,
    ) -> wgpu::RenderPipeline {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("bench_shader"),
            source: wgpu::ShaderSource::Wgsl(shader_src.into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("bench_layout"),
            bind_group_layouts: &[layout],
            push_constant_ranges: &[],
        });
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("bench_pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_gamma_target"),
                compilation_options: wgpu::PipelineCompilationOptions::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: Some(wgpu::BlendState::REPLACE),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview: None,
            cache: None,
        })
    }

    fn measure(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        pipeline: &wgpu::RenderPipeline,
        bind_group: &wgpu::BindGroup,
        target_view: &wgpu::TextureView,
    ) -> Duration {
        let mut best = Duration::MAX;
        for _ in 0..5 {
            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("bench_encoder"),
            });
            for _ in 0..PASSES_PER_SUBMIT {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("bench_pass"),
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
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, bind_group, &[]);
                pass.draw(0..3, 0..1);
            }
            let cmd = encoder.finish();
            let started = Instant::now();
            queue.submit(Some(cmd));
            let _ = device.poll(wgpu::Maintain::Wait);
            best = best.min(started.elapsed());
        }
        best
    }

    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends: wgpu::Backends::DX12,
        ..wgpu::InstanceDescriptor::default()
    });
    let Some(adapter) = instance
        .enumerate_adapters(wgpu::Backends::DX12)
        .into_iter()
        .find(|adapter| adapter.get_info().backend == wgpu::Backend::Dx12)
    else {
        panic!("没有可用的 DX12 适配器");
    };
    let adapter_name = adapter.get_info().name;
    let (device, queue) = block_on(adapter.request_device(
        &wgpu::DeviceDescriptor {
            label: Some("shader_bench"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            memory_hints: wgpu::MemoryHints::default(),
        },
        None,
    ))
    .expect("request_device 失败");

    let source = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("bench_source"),
        size: wgpu::Extent3d {
            width: W,
            height: H,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Bgra8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let source_view = source.create_view(&wgpu::TextureViewDescriptor::default());
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("bench_target"),
        size: wgpu::Extent3d {
            width: W,
            height: H,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let target_view = target.create_view(&wgpu::TextureViewDescriptor::default());
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("bench_bgl"),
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
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        ..wgpu::SamplerDescriptor::default()
    });
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("bench_bg"),
        layout: &layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&source_view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(&sampler),
            },
        ],
    });

    let new_shader = crate::remote::zero_copy_renderer::ZERO_COPY_SHADER;
    assert!(
        new_shader.contains("if (foot <= 1.2) {"),
        "基准依赖新着色器的提前返回分支"
    );
    let old_shader = new_shader.replace("if (foot <= 1.2) {", "if (foot < -1.0) {");
    let new_pipeline = build(&device, &layout, new_shader);
    let old_pipeline = build(&device, &layout, &old_shader);

    // 预热（管线编译/驱动缓存）。
    let _ = measure(&device, &queue, &new_pipeline, &bind_group, &target_view);
    let old = measure(&device, &queue, &old_pipeline, &bind_group, &target_view);
    let new = measure(&device, &queue, &new_pipeline, &bind_group, &target_view);
    let per_old_us = old.as_secs_f64() * 1e6 / PASSES_PER_SUBMIT as f64;
    let per_new_us = new.as_secs_f64() * 1e6 / PASSES_PER_SUBMIT as f64;
    let saved = (1.0 - per_new_us / per_old_us) * 100.0;
    println!(
        "4K 离屏上屏 {PASSES_PER_SUBMIT} 遍（{adapter_name}）：旧 5 采样 {per_old_us:.1} us/帧 → 新 1 采样 {per_new_us:.1} us/帧（节省 {saved:.1}%）"
    );
    assert!(
        per_new_us < per_old_us,
        "提前返回分支应快于无条件 4-tap（旧 {per_old_us:.1} us 新 {per_new_us:.1} us）"
    );
}

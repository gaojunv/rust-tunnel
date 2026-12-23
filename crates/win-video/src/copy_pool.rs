//! 常驻并行行拷贝池：把解码输出平面（尤其 4K NV12 12.4 MB）的分块 `memcpy` 从
//! 「每次 `std::thread::scope` 新建 3–4 条 OS 线程」改为「一次创建、跨帧复用」。
//!
//! 复现背景：`MfVideoDecoder` 的 DXVA 回读路径在 `pack_nv12` 里对 Y/UV 两个平面做并行
//! 行拷贝。原实现用 `std::thread::scope` 按帧 spawn 线程（Y/UV 各一次），1080p 单帧
//! `color_us` 实测 1.4–2.9 ms（线程创建/销毁 + 两次分发占了大头）。这里用常驻 3 条
//! worker + 调用线程参与拷贝，并且**一次任务同时拷 Y 与 UV 两个平面**（只付一次条件
//! 变量唤醒，不再每平面各醒一轮）。
//!
//! 安全契约：提交方在 [`parallel_copy_rows`] / [`parallel_copy_nv12`] 返回前等待所有分块
//! 完成，因此源/目标切片在整个拷贝期间有效；worker 只保存本次调用的裸地址，不会跨调用持有。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

/// 线程池 worker 数（不含调用线程）：调用线程 + 3 worker = 最多 4 路并行，与
/// [`crate::worker_count`] 的 `MAX_WORKERS` 一致。
const POOL_WORKERS: usize = 3;

/// 一个连续平面区域：按 `width` 字节/行拷 `rows` 行。
#[derive(Clone, Copy)]
struct PlaneRegion {
    src: usize,
    src_pitch: usize,
    top_row: usize,
    width: usize,
    rows: usize,
    dst: usize,
}

/// 一次拷贝任务（最多两个平面，NV12 的 Y + UV 共用同一次分发）。
struct CopyJob {
    planes: [PlaneRegion; 2],
    plane_count: usize,
    /// 源平面列偏移（字节；NV12 色度与亮度同为偶数偏移）。
    x: usize,
    total_rows: usize,
    rows_per_chunk: usize,
    next_row: AtomicUsize,
    remaining_chunks: AtomicUsize,
}

// SAFETY: 裸地址只指向调用栈帧上存活的 `&[u8]` / `&mut [u8]`，且调用方在
// `remaining_chunks` 归零（所有 worker 完成写入）之前不会返回。
unsafe impl Send for CopyJob {}
unsafe impl Sync for CopyJob {}

impl CopyJob {
    /// 处理所有可领的分块。
    fn run_chunks(&self) {
        loop {
            let start_row = self
                .next_row
                .fetch_add(self.rows_per_chunk, Ordering::Relaxed);
            if start_row >= self.total_rows {
                return;
            }
            let end_row = (start_row + self.rows_per_chunk).min(self.total_rows);
            for global_row in start_row..end_row {
                let plane_index =
                    usize::from(global_row >= self.planes[0].rows && self.plane_count > 1);
                let plane = &self.planes[plane_index];
                let row_in_plane = if plane_index == 0 {
                    global_row
                } else {
                    global_row - self.planes[0].rows
                };
                let absolute = plane.top_row + row_in_plane;
                let src_offset = absolute * plane.src_pitch + self.x;
                // SAFETY: 调用方已校验源范围在界内（同 `copy_rows` 的前置条件）。
                let src_line = unsafe {
                    std::slice::from_raw_parts((plane.src + src_offset) as *const u8, plane.width)
                };
                // SAFETY: 目标行区间互不重叠（每个全局行只被一个分块处理一次）。
                let dst_line = unsafe {
                    std::slice::from_raw_parts_mut(
                        (plane.dst + row_in_plane * plane.width) as *mut u8,
                        plane.width,
                    )
                };
                dst_line.copy_from_slice(src_line);
            }
            if self.remaining_chunks.fetch_sub(1, Ordering::AcqRel) == 1 {
                pool().wake_waiter();
            }
        }
    }
}

struct Pool {
    slot: Mutex<Option<Arc<CopyJob>>>,
    /// 有任务可领 / 任务全部完成的统一唤醒。
    cv: Condvar,
}

impl Pool {
    fn wake_waiter(&self) {
        let _guard = self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.cv.notify_all();
    }
}

fn pool() -> &'static Pool {
    static POOL: OnceLock<&'static Pool> = OnceLock::new();
    POOL.get_or_init(|| {
        // 堆上分配成 'static：worker 线程持有同一个 `&'static Pool`，地址不会随 OnceLock
        // 初始化过程变化（池本身与进程同寿命，无需释放）。
        let pool: &'static Pool = Box::leak(Box::new(Pool {
            slot: Mutex::new(None),
            cv: Condvar::new(),
        }));
        for index in 0..POOL_WORKERS {
            let _ = std::thread::Builder::new()
                .name(format!("winvideo-copy-{index}"))
                .spawn(move || worker_loop(pool));
        }
        pool
    })
}

fn worker_loop(pool: &'static Pool) {
    let mut guard = pool
        .slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    loop {
        let Some(job) = guard.as_ref().cloned() else {
            guard = pool
                .cv
                .wait(guard)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            continue;
        };
        drop(guard);
        job.run_chunks();
        guard = pool
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
}

/// 提交一次（单/双平面）拷贝并等待全部完成。
fn run_job(
    planes: [PlaneRegion; 2],
    plane_count: usize,
    total_rows: usize,
    workers: usize,
    x: usize,
) {
    let rows_per_chunk = total_rows.div_ceil(workers);
    let chunks = total_rows.div_ceil(rows_per_chunk.max(1));
    let job = Arc::new(CopyJob {
        planes,
        plane_count,
        x,
        total_rows,
        rows_per_chunk: rows_per_chunk.max(1),
        next_row: AtomicUsize::new(0),
        remaining_chunks: AtomicUsize::new(chunks),
    });
    let p = pool();
    {
        let mut guard = p
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(Arc::clone(&job));
        p.cv.notify_all();
    }
    // 调用线程也参与拷贝，少等一条 worker 的唤醒。
    job.run_chunks();
    let mut guard = p
        .slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while job.remaining_chunks.load(Ordering::Acquire) != 0 {
        guard =
            p.cv.wait(guard)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
    *guard = None;
}

/// 用常驻线程池并行拷贝单个平面（语义与按行 `memcpy` 完全一致，调用方先校验范围）。
pub(crate) fn parallel_copy_rows(
    src: &[u8],
    src_pitch: usize,
    x: usize,
    top_row: usize,
    width: usize,
    dst: &mut [u8],
    workers: usize,
) {
    let rows = dst.len() / width.max(1);
    if workers <= 1 || rows < workers * 2 {
        for (row, line) in dst.chunks_exact_mut(width).enumerate() {
            let start = (top_row + row) * src_pitch + x;
            line.copy_from_slice(&src[start..start + width]);
        }
        return;
    }
    let plane = PlaneRegion {
        src: src.as_ptr() as usize,
        src_pitch,
        top_row,
        width,
        rows,
        dst: dst.as_mut_ptr() as usize,
    };
    run_job([plane, plane], 1, rows, workers, x);
}

/// 一次任务同时并行拷贝 NV12 的交织 Y 平面与 UV 平面（距离 `top` 起各 `height` /
/// `height/2` 行，行宽均为 `width` 字节；`x` 为列字节偏移，需为偶数）。
///
/// 两个平面合并在同一个任务里：整帧只唤醒线程池一次，并让 4 路并行覆盖总行数
/// （1080p 1620 行 / 4K 3240 行），避免小平面（UV）单独分发时并行度不足。
#[expect(
    clippy::too_many_arguments,
    reason = "NV12 打包的两个平面各自带源切片/行距/目标切片，直接传参比临时打包结构更直观且全是热路径值"
)]
pub(crate) fn parallel_copy_nv12(
    y_src: &[u8],
    y_pitch: usize,
    uv_src: &[u8],
    uv_pitch: usize,
    x: usize,
    top: usize,
    width: usize,
    height: usize,
    dst_y: &mut [u8],
    dst_uv: &mut [u8],
    workers: usize,
) {
    let chroma_rows = height / 2;
    let total_rows = height + chroma_rows;
    if workers <= 1 || total_rows < workers * 2 {
        for row in 0..height {
            let start = (top + row) * y_pitch + x;
            dst_y[row * width..(row + 1) * width].copy_from_slice(&y_src[start..start + width]);
        }
        let uv_top = top / 2;
        for row in 0..chroma_rows {
            let start = (uv_top + row) * uv_pitch + x;
            dst_uv[row * width..(row + 1) * width].copy_from_slice(&uv_src[start..start + width]);
        }
        return;
    }
    let y_plane = PlaneRegion {
        src: y_src.as_ptr() as usize,
        src_pitch: y_pitch,
        top_row: top,
        width,
        rows: height,
        dst: dst_y.as_mut_ptr() as usize,
    };
    let uv_plane = PlaneRegion {
        src: uv_src.as_ptr() as usize,
        src_pitch: uv_pitch,
        top_row: top / 2,
        width,
        rows: chroma_rows,
        dst: dst_uv.as_mut_ptr() as usize,
    };
    run_job([y_plane, uv_plane], 2, total_rows, workers, x);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_copy_matches_sequential_for_large_plane() {
        let src_pitch = 1920 + 64;
        let width = 1920;
        let left = 16;
        let top = 8;
        let rows = 2160;
        let src: Vec<u8> = (0..src_pitch * (top + rows))
            .map(|i| u8::try_from(i % 251).unwrap_or(0))
            .collect();
        let mut got = vec![0_u8; width * rows];
        parallel_copy_rows(&src, src_pitch, left, top, width, &mut got, 4);
        let mut want = vec![0_u8; width * rows];
        for row in 0..rows {
            let start = (top + row) * src_pitch + left;
            want[row * width..(row + 1) * width].copy_from_slice(&src[start..start + width]);
        }
        assert_eq!(got, want);
    }

    #[test]
    fn parallel_copy_nv12_matches_sequential_for_both_planes() {
        let width = 1920;
        let height = 1080;
        let top = 4;
        let left = 8;
        let y_pitch = width + 64;
        let uv_pitch = width + 32;
        let y_src: Vec<u8> = (0..y_pitch * (top + height))
            .map(|i| u8::try_from(i % 241).unwrap_or(0))
            .collect();
        let uv_src: Vec<u8> = (0..uv_pitch * (top / 2 + height / 2))
            .map(|i| u8::try_from(i % 239).unwrap_or(0))
            .collect();
        let mut got_y = vec![0_u8; width * height];
        let mut got_uv = vec![0_u8; width * (height / 2)];
        parallel_copy_nv12(
            &y_src,
            y_pitch,
            &uv_src,
            uv_pitch,
            left,
            top,
            width,
            height,
            &mut got_y,
            &mut got_uv,
            4,
        );
        let mut want_y = vec![0_u8; width * height];
        for row in 0..height {
            let start = (top + row) * y_pitch + left;
            want_y[row * width..(row + 1) * width].copy_from_slice(&y_src[start..start + width]);
        }
        let mut want_uv = vec![0_u8; width * (height / 2)];
        let uv_top = top / 2;
        for row in 0..height / 2 {
            let start = (uv_top + row) * uv_pitch + left;
            want_uv[row * width..(row + 1) * width].copy_from_slice(&uv_src[start..start + width]);
        }
        assert_eq!(got_y, want_y);
        assert_eq!(got_uv, want_uv);
    }

    #[test]
    fn parallel_copy_handles_small_and_multi_call_reuse() {
        // 连续多次调用复用同一批常驻 worker（验证任务完成即清槽、无串扰）。
        for round in 0..8_u8 {
            let width = 640;
            let rows = 512;
            let src: Vec<u8> = (0..width * rows)
                .map(|i| u8::try_from(i % 251).unwrap_or(0).wrapping_add(round))
                .collect();
            let mut got = vec![0_u8; width * rows];
            parallel_copy_rows(&src, width, 0, 0, width, &mut got, 4);
            assert_eq!(got, src, "第 {round} 轮拷贝内容应一致");
        }
    }
}

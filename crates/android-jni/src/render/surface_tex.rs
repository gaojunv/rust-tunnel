//! JNI 封装 `android.graphics.SurfaceTexture` + `android.view.Surface`（两者均持全局引用）。
//!
//! 这是**解码 Surface** 的来源（独立于显示 Surface）：渲染线程在 GL 上下文 current 时用
//! `glGenTextures` 建一张 OES 纹理，再在本模块用该纹理名构造 `SurfaceTexture`，外包一层
//! `Surface` 后取 `ANativeWindow*` 交给 MediaCodec `configure`。硬解帧直接排进
//! SurfaceTexture 的 BufferQueue，`updateTexImage()` 把它取到 OES 纹理上零拷贝上屏。
//!
//! # 线程与生命周期约定
//!
//! - [`JniSurfaceTexture::create`] 与 [`JniSurfaceTexture::update_tex_image`] /
//!   [`JniSurfaceTexture::transform_matrix`] 都依赖 GL 上下文，**只能在渲染线程且上下文
//!   current 时**调用；本模块的 `JNIEnv` 由调用方传入或经 `JavaVM::get_env` 取当前线程环境。
//! - [`JniSurfaceTexture::release`] 必须在所有 MediaCodec 已 delete、解码 Surface 租约归零
//!   之后调用（否则 codec 仍持有已被释放的 BufferQueue，原生层直接崩溃）。
//! - 失败风格与 [`crate::bridge`] 一致：JNI 调用失败只记日志并清掉待处理异常，绝不让异常
//!   穿越 JNI 边界污染下一次调用；只有 `create` 把失败原因返回给调用方决定是否回退。

use jni::objects::{GlobalRef, JValue};
use jni::{JNIEnv, JavaVM};
use ndk::native_window::NativeWindow;

/// `android.graphics.SurfaceTexture` 的 JNI 类描述符（boot class，attach 的线程也可见）。
const SURFACE_TEXTURE_CLASS: &str = "android/graphics/SurfaceTexture";
/// `android.view.Surface` 的 JNI 类描述符。
const SURFACE_CLASS: &str = "android/view/Surface";
/// `getTransformMatrix([F)V` 的矩阵元素个数（4×4 列主序）。
const MATRIX_LEN: i32 = 16;

/// `android.graphics.SurfaceTexture` + 包一层的 `android.view.Surface`（均持全局引用）。
pub(crate) struct JniSurfaceTexture {
    /// `android.graphics.SurfaceTexture` 全局引用（OES 纹理的消费者端）。
    texture: GlobalRef,
    /// 包在该 SurfaceTexture 外的 `android.view.Surface` 全局引用（交给 codec 的生产端）。
    surface: GlobalRef,
}

impl JniSurfaceTexture {
    /// 构造 SurfaceTexture + Surface 并取 `ANativeWindow*`。
    ///
    /// 必须在**渲染线程**且 GL 上下文 current 时调用（`tex_id` 为该上下文的 OES 纹理名）。
    ///
    /// # Errors
    ///
    /// 取当前线程 `JNIEnv`、构造两个 Java 对象、创建全局引用或
    /// `ANativeWindow_fromSurface` 返回空时返回中文原因；此时不留下任何全局引用。
    pub(crate) fn create(vm: &JavaVM, tex_id: i32) -> Result<(Self, NativeWindow), String> {
        let mut env = vm
            .get_env()
            .map_err(|err| format!("获取当前线程 JNIEnv 失败（渲染线程未 attach？）：{err}"))?;
        let texture_obj = env
            .new_object(SURFACE_TEXTURE_CLASS, "(I)V", &[JValue::Int(tex_id)])
            .map_err(|err| {
                let _ = env.exception_clear();
                format!("创建 SurfaceTexture(tex_id={tex_id}) 失败：{err}")
            })?;
        let surface_obj = match env.new_object(
            SURFACE_CLASS,
            "(Landroid/graphics/SurfaceTexture;)V",
            &[JValue::Object(texture_obj.as_ref())],
        ) {
            Ok(surface) => surface,
            Err(err) => {
                let _ = env.exception_clear();
                // 半成品不留给 GC：立刻释放 SurfaceTexture 的 BufferQueue。
                if let Err(rel_err) = env.call_method(&texture_obj, "release", "()V", &[]) {
                    tracing::warn!("回收半成品 SurfaceTexture.release 失败：{rel_err}");
                    let _ = env.exception_clear();
                }
                return Err(format!("创建 Surface 失败：{err}"));
            }
        };
        // SAFETY: `surface_obj` 是本线程 JNIEnv 上的局部引用，在本次调用期间有效；
        // `NativeWindow::from_surface` 内部 `ANativeWindow_fromSurface` 会持有自己的引用。
        let Some(window) = (unsafe {
            NativeWindow::from_surface(env.get_native_interface(), surface_obj.as_raw())
        }) else {
            let _ = env.exception_clear();
            return Err("ANativeWindow_fromSurface 返回空".to_owned());
        };
        let texture = env.new_global_ref(&texture_obj).map_err(|err| {
            let _ = env.exception_clear();
            format!("创建 SurfaceTexture 全局引用失败：{err}")
        })?;
        let surface = env.new_global_ref(&surface_obj).map_err(|err| {
            let _ = env.exception_clear();
            format!("创建 Surface 全局引用失败：{err}")
        })?;
        Ok((Self { texture, surface }, window))
    }

    /// `updateTexImage()`：取最新一幅到 OES 纹理。`true` = 成功。
    ///
    /// 失败（含 Java 抛出异常）只记 warning、清掉异常并返回 `false`。
    pub(crate) fn update_tex_image(&self, env: &mut JNIEnv<'_>) -> bool {
        match env.call_method(self.texture.as_obj(), "updateTexImage", "()V", &[]) {
            Ok(_) => true,
            Err(err) => {
                tracing::warn!("SurfaceTexture.updateTexImage 失败：{err}");
                let _ = env.exception_clear();
                false
            }
        }
    }

    /// `getTransformMatrix([F)V`：SurfaceTexture 的纹理变换矩阵（方向/裁剪），拷贝到 `[f32; 16]`。
    ///
    /// 任一步失败返回 `None` 并清掉待处理异常。
    pub(crate) fn transform_matrix(&self, env: &mut JNIEnv<'_>) -> Option<[f32; 16]> {
        let mut buf = [0.0_f32; 16];
        let arr = match env.new_float_array(MATRIX_LEN) {
            Ok(arr) => arr,
            Err(err) => {
                tracing::warn!("分配 jfloatArray(16) 失败：{err}");
                let _ = env.exception_clear();
                return None;
            }
        };
        if let Err(err) = env.call_method(
            self.texture.as_obj(),
            "getTransformMatrix",
            "([F)V",
            &[JValue::Object(&*arr)],
        ) {
            tracing::warn!("SurfaceTexture.getTransformMatrix 失败：{err}");
            let _ = env.exception_clear();
            return None;
        }
        if let Err(err) = env.get_float_array_region(&arr, 0, &mut buf) {
            tracing::warn!("读取 SurfaceTexture 变换矩阵失败：{err}");
            let _ = env.exception_clear();
            return None;
        }
        Some(buf)
    }

    /// `setDefaultBufferSize(II)V`：设置解码器输出缓冲的默认尺寸（`configure` 时调用）。
    pub(crate) fn set_default_buffer_size(&self, env: &mut JNIEnv<'_>, width: i32, height: i32) {
        if let Err(err) = env.call_method(
            self.texture.as_obj(),
            "setDefaultBufferSize",
            "(II)V",
            &[JValue::Int(width), JValue::Int(height)],
        ) {
            tracing::warn!("SurfaceTexture.setDefaultBufferSize({width}x{height}) 失败：{err}");
            let _ = env.exception_clear();
        }
    }

    /// `release()V`（必须在所有 MediaCodec 已 delete、lease 归零之后调用）。
    ///
    /// 先释放 `Surface` 再 `SurfaceTexture.release()`：两者各自持有原生缓冲队列的一端，
    /// 只放掉全局引用不会触发 Java 侧的原生释放。
    pub(crate) fn release(&self, env: &mut JNIEnv<'_>) {
        if let Err(err) = env.call_method(self.surface.as_obj(), "release", "()V", &[]) {
            tracing::warn!("Surface.release 失败：{err}");
            let _ = env.exception_clear();
        }
        if let Err(err) = env.call_method(self.texture.as_obj(), "release", "()V", &[]) {
            tracing::warn!("SurfaceTexture.release 失败：{err}");
            let _ = env.exception_clear();
        }
    }
}

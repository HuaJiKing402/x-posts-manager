//! Android 抽帧：不引入 FFmpeg，直接调用系统 `MediaMetadataRetriever`。
//!
//! 桌面端抽帧走外部 `ffmpeg` 进程（不链接、不传染 GPL）；Android 上没有这个便利，
//! 但系统自带解码器，通过 JNI 取一帧即可，零额外体积、零额外许可。
//!
//! 时序：宿主（`x-archive-native`）在 Android 窗口创建后调用一次 [`install`]，
//! 把 `JavaVM` 与 Activity 的 `jobject` 交进来，这里保存为全局引用。
//! 抽帧本身在后台线程调用，`attach_current_thread` 负责挂载。

use jni::objects::{GlobalRef, JClass, JObject, JValue};
use jni::sys::{jobject, JavaVM as RawJavaVm};
use jni::{JNIEnv, JavaVM};
use std::path::Path;
use std::sync::OnceLock;

/// Kotlin 侧桥类。改包名要同时改 `android/.../Thumbnailer.kt` 与 AndroidManifest 的 namespace。
const BRIDGE: &str = "com.xarchive.app.Thumbnailer";
/// 系统栏安全区（状态栏 / 手势条）的 Kotlin 出口。
const INSETS: &str = "com.xarchive.app.Insets";

static VM: OnceLock<usize> = OnceLock::new();
static ACTIVITY: OnceLock<GlobalRef> = OnceLock::new();

/// 由宿主在 Android 启动时调用一次（`AndroidApp` 就绪之后、第一次抽帧之前）。
///
/// `activity` 用 `*mut c_void` 接：原生 crate 不依赖 jni，拿不到 `jobject` 这个类型，
/// `ndk_context::AndroidContext::context()` 给的正是 `*mut c_void`。
pub fn install(vm: *mut RawJavaVm, activity: *mut std::ffi::c_void) -> bool {
    let activity = activity as jobject;
    if vm.is_null() || activity.is_null() {
        util_log("Android 抽帧：JavaVM 或 Activity 为空，视频封面将退回占位");
        return false;
    }
    let _ = VM.set(vm as usize);
    // jni 0.21 的 from_raw 返回 Result：指针不合法时不再直接 panic
    let Ok(vm_ref) = (unsafe { JavaVM::from_raw(vm) }) else {
        util_log("Android 抽帧：JavaVM 指针无效");
        return false;
    };
    let Ok(env) = vm_ref.attach_current_thread() else {
        util_log("Android 抽帧：attach 当前线程失败");
        return false;
    };
    let obj = unsafe { JObject::from_raw(activity) };
    match env.new_global_ref(obj) {
        Ok(g) => {
            let _ = ACTIVITY.set(g);
            true
        }
        Err(e) => {
            util_log(&format!("Android 抽帧：保存 Activity 引用失败：{e}"));
            false
        }
    }
}

/// 桥是否已就绪。未就绪时 `thumb` 管线直接走占位，不去碰 JNI。
pub fn ready() -> bool {
    VM.get().is_some() && ACTIVITY.get().is_some()
}

/// 抽一帧并写成 JPEG。
///
/// - `time_us`：取帧时间点，建议 1_000_000（第 1 秒，避开黑场）；Kotlin 侧失败会退回第 0 帧。
/// - `max_edge`：最长边像素上限，卡片用 720 足够。
/// - 返回 true 表示文件已落盘且大于 1 KB。
pub fn frame(input: &Path, out: &Path, time_us: i64, max_edge: u32) -> bool {
    let (Some(&vm_addr), Some(activity)) = (VM.get(), ACTIVITY.get()) else {
        return false;
    };
    let Ok(vm) = (unsafe { JavaVM::from_raw(vm_addr as *mut RawJavaVm) }) else {
        return false;
    };
    let Ok(mut env) = vm.attach_current_thread() else {
        return false;
    };
    let Some(class) = load_bridge(&mut env, activity) else {
        return false;
    };

    let Ok(p) = env.new_string(input.to_string_lossy()) else {
        return false;
    };
    let Ok(o) = env.new_string(out.to_string_lossy()) else {
        return false;
    };
    let res = env.call_static_method(
        &class,
        "frame",
        "(Ljava/lang/String;Ljava/lang/String;JI)Z",
        &[
            JValue::Object(&p),
            JValue::Object(&o),
            JValue::Long(time_us),
            JValue::Int(max_edge as i32),
        ],
    );

    // 跨 JNI 的异常必须就地清掉，否则后续所有 JNI 调用都会失败
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_describe();
        let _ = env.exception_clear();
        return false;
    }
    match res {
        Ok(v) => {
            v.z().unwrap_or(false)
                && std::fs::metadata(out)
                    .map(|m| m.len() > 1024)
                    .unwrap_or(false)
        }
        Err(_) => false,
    }
}

/// 应用私有目录（`Context.getExternalFilesDir(null)`）。
///
/// Android 上 `exe_dir()` 指向只读的 `.so` 所在目录，配置与库都不能写那里，
/// 宿主必须用这个路径作为存档根目录。
pub fn files_dir() -> Option<std::path::PathBuf> {
    let (Some(&vm_addr), Some(activity)) = (VM.get(), ACTIVITY.get()) else {
        return None;
    };
    let Ok(vm) = (unsafe { JavaVM::from_raw(vm_addr as *mut RawJavaVm) }) else {
        return None;
    };
    let Ok(mut env) = vm.attach_current_thread() else {
        return None;
    };
    let file = env
        .call_method(
            activity.as_obj(),
            "getExternalFilesDir",
            "(Ljava/lang/String;)Ljava/io/File;",
            &[JValue::Object(&JObject::null())],
        )
        .ok()?
        .l()
        .ok()?;
    if file.is_null() {
        return None;
    }
    let path = env
        .call_method(&file, "getAbsolutePath", "()Ljava/lang/String;", &[])
        .ok()?
        .l()
        .ok()?;
    let jpath: jni::objects::JString = path.into();
    let text = env.get_string(&jpath).ok()?;
    Some(std::path::PathBuf::from(String::from(text)))
}

/// 取桥类的 `Class` 对象。
///
/// 不能直接 `FindClass`：抽帧发生在后台线程，`FindClass` 用的是该线程的 class loader，
/// 在 Android 上通常是系统 loader，找不到应用自己的类。走 Activity 的 `getClassLoader()`
/// 才能稳定拿到。
fn load_class<'l>(env: &mut JNIEnv<'l>, activity: &GlobalRef, name: &str) -> Option<JClass<'l>> {
    let loader = env
        .call_method(
            activity.as_obj(),
            "getClassLoader",
            "()Ljava/lang/ClassLoader;",
            &[],
        )
        .ok()?
        .l()
        .ok()?;
    let name = env.new_string(name).ok()?;
    let res = env.call_method(
        &loader,
        "loadClass",
        "(Ljava/lang/String;)Ljava/lang/Class;",
        &[JValue::Object(&name)],
    );
    // 类找不到时 loadClass 会抛 ClassNotFoundException，只要不清就一直是挂起状态，
    // 之后同一线程上的每一个 JNI 调用（NewStringUTF、CallStaticMethod…）都会失败，
    // 报错还只有一句 "Java exception was thrown"。这里必须清干净。
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
        return None;
    }
    let class = res.ok()?.l().ok()?;
    Some(JClass::from(class))
}

fn load_bridge<'l>(env: &mut JNIEnv<'l>, activity: &GlobalRef) -> Option<JClass<'l>> {
    load_class(env, activity, BRIDGE)
}

/// 系统栏安全区，单位像素：返回 `(顶部状态栏, 底部导航条)`。
///
/// 原生 Activity 的窗口是 edge-to-edge 的，系统状态栏和手势条会**压在**我们的
/// 界面之上，所以布局必须自己让出这块。首帧之前 `WindowInsets` 还没分发下去，
/// 这时返回 `None`——调用方应继续每帧询问，直到拿到非零值为止。
pub fn system_bars_px() -> Option<(f32, f32)> {
    let (Some(&vm_addr), Some(activity)) = (VM.get(), ACTIVITY.get()) else {
        return None;
    };
    let vm = (unsafe { JavaVM::from_raw(vm_addr as *mut RawJavaVm) }).ok()?;
    let mut env = vm.attach_current_thread().ok()?;
    let class = load_class(&mut env, activity, INSETS)?;
    let res = env.call_static_method(&class, "systemBars", "()[I", &[]);
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
        return None;
    }
    let obj = res.ok()?.l().ok()?;
    if obj.is_null() {
        return None;
    }
    let arr = jni::objects::JIntArray::from(obj);
    let len = env.get_array_length(&arr).ok()?;
    if len < 4 {
        return None;
    }
    let mut buf = [0i32; 4];
    env.get_int_array_region(&arr, 0, &mut buf).ok()?;
    Some((buf[1] as f32, buf[3] as f32))
}

fn util_log(msg: &str) {
    crate::util::log(msg);
}

//! 原生渲染视图：把后端解码出的画面直接画进平台原生子视图。
//!
//! 此前画面走 WebView 画布：后端编码脏矩形 → IPC → JS 解码成 ImageData →
//! 整幅 putImageData → 画布缩放贴图。链路长、每帧整屏拷贝、缩放全在软件里
//! 做，帧率与拖拽延迟都吃亏。
//!
//! 这里把「上屏」这一段搬到平台原生子视图：后端帧直接进原生绘制，
//! 绕开 WebView，也不再有整屏 ImageData 拷贝。视图盖在主窗口的 webview
//! 之上，画面矩形由前端上报（画布在视口里的位置），键盘仍走前端
//! （原生视图不抢焦点，输入法组合照旧）。
//!
//! 三平台各一个模块（macos / windows / linux），对外接口一致：
//! 建视图 → 改几何 → 提交帧 → 关闭。

pub mod frame;
pub mod scale;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{AppHandle, WebviewWindow};

use crate::desktop::{DesktopInput, Rect};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(target_os = "windows")]
use windows as platform;

/// 待上屏的脏矩形上限：超过则并成一片，避免无界增长
const MAX_PENDING_DIRTY: usize = 64;

/// 缩放模式
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ScaleMode {
    /// 适应窗口：等比缩放并居中
    #[default]
    Fit,
    /// 1:1：一个远端像素对应一个设备像素
    Actual,
}

/// 矩形（CSS 像素）
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl ViewRect {
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

/// 视图几何：画布在视口里的位置 + 远端分辨率 + 缩放模式
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Geometry {
    /// 画布（前端那块 `<canvas>`）在视口里的位置与大小
    pub canvas: ViewRect,
    /// 远端分辨率
    pub remote: (u16, u16),
    /// 缩放模式
    pub mode: ScaleMode,
    /// 设备像素比（1:1 模式下用它换算）
    pub dpr: f64,
}

impl Geometry {
    /// 画面在画布坐标系里的矩形 `(x, y, w, h)`（CSS 像素）
    ///
    /// 上报的矩形本身就是**画面矩形**：前端已按缩放模式算好画布元素的
    /// 位置与尺寸（`DesktopPane.vue` 的 `layoutCanvas`：宽高 = 远端尺寸 ×
    /// 缩放比，位置是画面在画面区里的居中偏移）。
    ///
    /// 所以这里**不能再按远端分辨率二次缩放居中**——那会让画面缩两遍、
    /// 与前端错位（实测画面被切开、内容重叠）。
    pub fn picture(&self) -> (f64, f64, f64, f64) {
        let (rw, rh) = self.remote;
        let cw = self.canvas.width.max(0.0);
        let ch = self.canvas.height.max(0.0);
        if rw == 0 || rh == 0 || cw <= 0.0 || ch <= 0.0 {
            return (0.0, 0.0, 0.0, 0.0);
        }
        (0.0, 0.0, cw, ch)
    }

    /// 画面矩形内的局部坐标（左上原点，CSS 像素）→ 远端像素
    ///
    /// 入参是**画面矩形自己**的坐标（原生视图/绘制区里的位置），既不是
    /// 画布坐标、更不是视口坐标——画面矩形在画布里的偏移由本函数自己加上。
    ///
    /// 坐标系传错会让远端指针整体偏出去：点远端的按钮、拖窗口都落在
    /// 别处（偏的量 = 画布在视口里的位置 ÷ 缩放比，通常是上百个远端像素）。
    pub fn picture_to_remote(&self, x: f64, y: f64) -> (u16, u16) {
        let (px, py, _, _) = self.picture();
        self.to_remote(px + x, py + y)
    }

    /// 画布坐标（CSS 像素）→ 远端像素
    fn to_remote(&self, x: f64, y: f64) -> (u16, u16) {
        let (rw, rh) = self.remote;
        if rw == 0 || rh == 0 {
            return (0, 0);
        }
        let (_, _, pw, ph) = self.picture();
        if pw <= 0.0 || ph <= 0.0 {
            return (0, 0);
        }
        // scale：画面矩形里一个远端像素占多少 CSS 像素
        // （画面矩形已由前端按缩放模式算好，这里按它的宽高反推）
        let scale = (pw / rw as f64).min(ph / rh as f64);
        if scale <= 0.0 {
            return (0, 0);
        }
        let rx = (x / scale).round();
        let ry = (y / scale).round();
        let rx = rx.clamp(0.0, (rw - 1) as f64) as u16;
        let ry = ry.clamp(0.0, (rh - 1) as f64) as u16;
        (rx, ry)
    }
}

/// 待上屏的画面状态
#[derive(Debug, Default)]
pub struct FrameState {
    /// 画面缓冲（远端原生分辨率）
    pub buf: frame::FrameBuffer,
    /// 最近几帧写入的矩形（平台可据此只更新局部）
    ///
    /// 累加而非覆盖：上屏前陆续到达的帧都要画，只留最后一批会漏刷。
    pub dirty: Vec<Rect>,
}

/// 视图共享状态：几何、画面、送输入的回调
pub struct Shared {
    /// 几何（画布位置、远端分辨率、缩放模式）
    pub geom: Mutex<Geometry>,
    /// 画面状态
    pub state: Mutex<FrameState>,
    /// 把原生输入事件转成远端输入
    pub input: Box<dyn Fn(DesktopInput) + Send + Sync>,
}

/// 原生视图（跨平台统一外壳）
pub struct DesktopView {
    inner: Arc<platform::PlatformView>,
    shared: Arc<Shared>,
}

impl DesktopView {
    /// 创建原生视图。**必须在主线程调用**（平台视图要挂到窗口上）。
    pub fn create(
        app: &AppHandle,
        window: &WebviewWindow,
        geom: Geometry,
        input: Box<dyn Fn(DesktopInput) + Send + Sync>,
    ) -> Result<Self, String> {
        let shared = Arc::new(Shared {
            geom: Mutex::new(geom),
            state: Mutex::new(FrameState::default()),
            input,
        });
        let inner = platform::PlatformView::create(app, window, shared.clone())?;
        Ok(Self {
            inner: Arc::new(inner),
            shared,
        })
    }

    /// 更新几何（画布移动、窗口缩放、切换缩放模式）
    pub fn set_geometry(&self, geom: Geometry) {
        {
            let mut g = self.shared.geom.lock().unwrap();
            if *g == geom {
                return;
            }
            *g = geom;
        }
        self.inner.update_geometry();
    }

    /// 当前几何
    pub fn geometry(&self) -> Geometry {
        *self.shared.geom.lock().unwrap()
    }

    /// 并入一帧画面。任意线程可调；返回画面尺寸（尺寸变化时前端要同步）。
    pub fn push_frame(&self, payload: &[u8]) -> Option<(u16, u16)> {
        let (resized, size) = {
            let mut st = self.shared.state.lock().unwrap();
            let dirty = st.buf.apply(payload)?;
            // 变化区域累加：上屏前陆续到达的帧都要画，别只留最后一批
            st.dirty.extend(dirty);
            if st.dirty.len() > MAX_PENDING_DIRTY {
                // 兜底：堆太多时并成一片，避免无界增长
                let mut union = st.dirty[0];
                for r in &st.dirty[1..] {
                    union = union.union(r);
                }
                st.dirty.clear();
                st.dirty.push(union);
            }
            let size = (st.buf.width, st.buf.height);
            let mut g = self.shared.geom.lock().unwrap();
            let resized = g.remote != size;
            g.remote = size;
            (resized, size)
        };
        if resized {
            self.inner.update_geometry();
        }
        self.inner.schedule_present();
        Some(size)
    }

    /// 补齐整幅画面
    ///
    /// 协议后端平时只发「变化区域」，新挂上来的视图手上是空的；
    /// 用会话里的整帧快照打底，之后的增量更新才接得上。
    pub fn prime(&self, snap: crate::desktop::DesktopSnapshot) {
        {
            let mut st = self.shared.state.lock().unwrap();
            if !st.buf.set_bgra(snap.width, snap.height, &snap.pixels) {
                return;
            }
            st.dirty = vec![Rect::new(0, 0, snap.width, snap.height)];
        }
        {
            let mut g = self.shared.geom.lock().unwrap();
            g.remote = (snap.width, snap.height);
        }
        self.inner.update_geometry();
        self.inner.schedule_present();
    }

    /// 取当前画面，编码成前端帧载荷（整幅 BGRA）
    ///
    /// 让位时用：原生视图退场后，画布上得有内容可显示，否则画面位置一片空白。
    pub fn snapshot_payload(&self) -> Option<Vec<u8>> {
        let st = self.shared.state.lock().unwrap();
        let (w, h) = (st.buf.width, st.buf.height);
        if w == 0 || h == 0 || st.buf.data.is_empty() {
            return None;
        }
        let mut out = Vec::with_capacity(14 + st.buf.data.len());
        out.extend_from_slice(&w.to_be_bytes());
        out.extend_from_slice(&h.to_be_bytes());
        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&0u16.to_be_bytes()); // x
        out.extend_from_slice(&0u16.to_be_bytes()); // y
        out.extend_from_slice(&w.to_be_bytes());
        out.extend_from_slice(&h.to_be_bytes());
        out.extend_from_slice(&st.buf.data);
        Some(out)
    }

    /// 关闭并从窗口移除
    pub fn close(&self) {
        self.inner.close();
    }

    /// 远端指针形状（RDP 专有）。任意线程可调。
    ///
    /// 原生视图整块盖住画布，前端那条「远端形状 → 画布 CSS cursor」的通路
    /// 到不了画面区；指针形状必须同样交给原生视图，由它设成系统光标。
    /// macOS / Linux 的原生视图还没有对应实现（行为不变）。
    pub fn set_pointer(&self, payload: &[u8]) {
        #[cfg(target_os = "windows")]
        self.inner.set_pointer(payload);
        #[cfg(not(target_os = "windows"))]
        let _ = payload;
    }
}

/// 已挂载的原生视图：后端会话 id → 视图
#[derive(Clone, Default)]
pub struct ViewRegistry {
    views: Arc<Mutex<HashMap<String, Arc<DesktopView>>>>,
    /// 后端会话 id → 帧通道
    ///
    /// 让位（浮层压在画面上，原生视图退场）时要把最后一帧送回前端画到画布上，
    /// 否则画面位置会变成一片空白。
    channels: Arc<Mutex<HashMap<String, Channel<InvokeResponseBody>>>>,
    /// 后端会话 id → 最近一次指针形状帧
    ///
    /// 指针帧可能比原生视图先到（视图要等前端把画布位置报上来才建）：
    /// 挂视图时补一次，否则画面区先是系统箭头，要等远端再换一次形状才对。
    pointers: Arc<Mutex<HashMap<String, Vec<u8>>>>,
}

impl ViewRegistry {
    pub fn insert(&self, id: String, view: Arc<DesktopView>) {
        // 先把先前收到的指针形状交给新视图，再登记
        // （登记之后 `set_pointer` 会直接打到它）
        let stored = self.pointers.lock().unwrap().get(&id).cloned();
        if let Some(payload) = stored {
            view.set_pointer(&payload);
        }
        let mut map = self.views.lock().unwrap();
        if let Some(old) = map.insert(id, view) {
            old.close();
        }
    }

    pub fn get(&self, id: &str) -> Option<Arc<DesktopView>> {
        self.views.lock().unwrap().get(id).cloned()
    }

    /// 摘下并关闭
    pub fn remove(&self, id: &str) {
        self.channels.lock().unwrap().remove(id);
        self.pointers.lock().unwrap().remove(id);
        let view = self.views.lock().unwrap().remove(id);
        if let Some(v) = view {
            v.close();
        }
    }

    /// 记下指针形状并转给已挂上的原生视图
    ///
    /// 视图还没挂上（画面还在走画布）时只记不发：挂视图时由 `insert` 补上。
    pub fn set_pointer(&self, id: &str, payload: &[u8]) {
        self.pointers
            .lock()
            .unwrap()
            .insert(id.to_string(), payload.to_vec());
        if let Some(view) = self.get(id) {
            view.set_pointer(payload);
        }
    }

    /// 记下帧通道（让位时送回最后一帧用）
    pub fn insert_channel(&self, id: String, channel: Channel<InvokeResponseBody>) {
        self.channels.lock().unwrap().insert(id, channel);
    }

    /// 取帧通道
    pub fn channel(&self, id: &str) -> Option<Channel<InvokeResponseBody>> {
        self.channels.lock().unwrap().get(id).cloned()
    }

    /// 全部关闭（应用退出）
    pub fn close_all(&self) {
        self.pointers.lock().unwrap().clear();
        let map = {
            let mut map = self.views.lock().unwrap();
            std::mem::take(&mut *map)
        };
        for (_, v) in map {
            v.close();
        }
    }
}

/// 合并调度：同一时刻只排一次上屏，避免帧来得快时把主线程队列灌满
pub(crate) struct PresentGate {
    pending: AtomicBool,
}

/// 在主线程上执行并等结果
///
/// 注意：只能在**非**主线程调用（主线程上等自己执行会死锁）。
pub fn on_main_thread<T: Send + 'static>(
    app: &AppHandle,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    app.run_on_main_thread(move || {
        let _ = tx.send(f());
    })
    .map_err(|e| format!("切换到主线程失败：{e}"))?;
    rx.recv_timeout(std::time::Duration::from_secs(5))
        .map_err(|e| format!("等待主线程执行超时：{e}"))
}

/// 滚轮是否由原生层独吞
///
/// macOS 的本地事件监视器会拦下画面区域内的滚动，不放给 webview；
/// Windows 的 `WM_MOUSEWHEEL` 只发给焦点窗口（webview），原生子窗口收不到；
/// Linux 取决于命中的是绘制区还是 webview，两条路互斥，前端照发即可。
pub fn native_wheel() -> bool {
    cfg!(target_os = "macos")
}
impl PresentGate {
    pub fn new() -> Self {
        Self {
            pending: AtomicBool::new(false),
        }
    }

    /// 抢到调度权返回 true（调用方随后在主线程执行上屏）
    pub fn acquire(&self) -> bool {
        !self.pending.swap(true, Ordering::AcqRel)
    }

    pub fn release(&self) {
        self.pending.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 几何：上报的矩形就是画面矩形（前端已按缩放模式算好）
    fn geom(canvas: ViewRect, remote: (u16, u16)) -> Geometry {
        Geometry {
            canvas,
            remote,
            mode: ScaleMode::Fit,
            dpr: 1.0,
        }
    }

    #[test]
    fn 画面矩形就是上报的矩形() {
        // 前端按适应窗口算好：1920×1080 的远端缩到 800×450 后上报
        let g = geom(ViewRect::new(0.0, 0.0, 800.0, 450.0), (1920, 1080));
        assert_eq!(g.picture(), (0.0, 0.0, 800.0, 450.0));
    }

    #[test]
    fn 缩放比由上报矩形反推() {
        // 后端不再按 mode 另算一套，缩放比跟着上报的矩形走：
        // 画面矩形就是上报的矩形，坐标换算按它的宽高反推缩放比。
        let g = geom(ViewRect::new(0.0, 0.0, 960.0, 540.0), (1920, 1080));
        let (_, _, pw, ph) = g.picture();
        let s = (pw / 1920.0).min(ph / 1080.0);
        assert!((s - 0.5).abs() < 1e-9, "缩放比应为 0.5，实际 {s}");
    }

    #[test]
    fn 上报的矩形还是画面区时按较小边取缩放比() {
        // 布局算完之前的上报（画布元素还是画面区大小）。
        // 上报的矩形**就是**画面矩形，不再二次缩放居中——
        // 二次缩放会让画面缩两遍、与前端错位（实测画面被切开、内容重叠）。
        let g = geom(ViewRect::new(0.0, 113.0, 1156.0, 620.0), (1280, 800));
        let (x, y, w, h) = g.picture();
        assert_eq!((x, y), (0.0, 0.0));
        assert_eq!(w, 1156.0);
        assert_eq!(h, 620.0);
    }

    #[test]
    fn 画布坐标换算成远端像素() {
        // 画面 800×450 对应 1920×1080 远端像素
        let g = geom(ViewRect::new(0.0, 0.0, 800.0, 450.0), (1920, 1080));
        assert_eq!(g.to_remote(0.0, 0.0), (0, 0));
        assert_eq!(g.to_remote(400.0, 225.0), (960, 540));
        // 越界夹到画面内
        assert_eq!(g.to_remote(-50.0, 0.0), (0, 0));
    }

    #[test]
    fn 一比一按上报的像素比换算() {
        // 1:1：远端 1920×1080 在 dpr=2 的屏上占 960×540 CSS 像素
        let g = geom(ViewRect::new(0.0, 0.0, 960.0, 540.0), (1920, 1080));
        assert_eq!(g.picture(), (0.0, 0.0, 960.0, 540.0));
        assert_eq!(g.picture_to_remote(480.0, 270.0), (960, 540));
    }

    #[test]
    fn 画面内坐标换算成远端像素() {
        let g = geom(ViewRect::new(0.0, 0.0, 800.0, 450.0), (1920, 1080));
        assert_eq!(g.picture_to_remote(0.0, 0.0), (0, 0));
        // 画面右下角 → 远端最后一个像素（越界夹住）
        assert_eq!(g.picture_to_remote(800.0, 450.0), (1919, 1079));
    }

    #[test]
    fn 画布在视口里的位置不影响远端坐标() {
        // 真实布局里画布不在视口原点（它在工具条下方）
        let g = geom(ViewRect::new(300.0, 113.0, 800.0, 450.0), (1920, 1080));
        // 远端坐标只按画面矩形自身算：把视口偏移混进来就整体偏出去
        assert_eq!(g.picture_to_remote(0.0, 0.0), (0, 0));
        assert_eq!(g.picture_to_remote(400.0, 225.0), (960, 540));
    }
}

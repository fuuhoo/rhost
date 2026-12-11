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

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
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
    /// 与前端画布的算法一致：适应窗口按较小边等比缩放并居中；
    /// 1:1 按设备像素比放大（画布按 dpr 分辨率铺，远端一像素对一设备像素）。
    pub fn picture(&self) -> (f64, f64, f64, f64) {
        let (rw, rh) = self.remote;
        let cw = self.canvas.width.max(0.0);
        let ch = self.canvas.height.max(0.0);
        if rw == 0 || rh == 0 || cw <= 0.0 || ch <= 0.0 {
            return (0.0, 0.0, 0.0, 0.0);
        }
        let dpr = if self.dpr > 0.0 { self.dpr } else { 1.0 };
        let (pw, ph) = match self.mode {
            ScaleMode::Fit => {
                let s = (cw / rw as f64).min(ch / rh as f64);
                (rw as f64 * s, rh as f64 * s)
            }
            ScaleMode::Actual => (rw as f64 / dpr, rh as f64 / dpr),
        };
        ((cw - pw) / 2.0, (ch - ph) / 2.0, pw, ph)
    }

    /// 画布坐标（CSS 像素）→ 远端像素
    pub fn to_remote(&self, x: f64, y: f64) -> (u16, u16) {
        let (rw, rh) = self.remote;
        if rw == 0 || rh == 0 {
            return (0, 0);
        }
        let dpr = if self.dpr > 0.0 { self.dpr } else { 1.0 };
        let (px, py, _, _) = self.picture();
        // scale：一个远端像素占多少 CSS 像素
        let scale = match self.mode {
            ScaleMode::Fit => {
                let s = (self.canvas.width / rw as f64).min(self.canvas.height / rh as f64);
                if s <= 0.0 {
                    return (0, 0);
                }
                s
            }
            // 1:1：画面按设备像素铺，一个远端像素只占 1/dpr 个 CSS 像素
            ScaleMode::Actual => 1.0 / dpr,
        };
        let rx = ((x - px) / scale).round();
        let ry = ((y - py) / scale).round();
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
            if !st.buf.set_rgba(snap.width, snap.height, &snap.pixels) {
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

    /// 关闭并从窗口移除
    pub fn close(&self) {
        self.inner.close();
    }
}

/// 已挂载的原生视图：后端会话 id → 视图
#[derive(Clone, Default)]
pub struct ViewRegistry {
    views: Arc<Mutex<HashMap<String, Arc<DesktopView>>>>,
}

impl ViewRegistry {
    pub fn insert(&self, id: String, view: Arc<DesktopView>) {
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
        let view = self.views.lock().unwrap().remove(id);
        if let Some(v) = view {
            v.close();
        }
    }

    /// 全部关闭（应用退出）
    pub fn close_all(&self) {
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

    fn geom(mode: ScaleMode, dpr: f64) -> Geometry {
        Geometry {
            canvas: ViewRect::new(0.0, 0.0, 800.0, 600.0),
            remote: (1920, 1080),
            mode,
            dpr,
        }
    }

    #[test]
    fn 适应窗口按较小边等比缩放并居中() {
        let g = geom(ScaleMode::Fit, 1.0);
        let (x, y, w, h) = g.picture();
        assert_eq!(w, 800.0);
        assert_eq!(h, 450.0);
        assert_eq!(x, 0.0);
        assert_eq!(y, 75.0);
    }

    #[test]
    fn 一比一按设备像素比放大() {
        let g = geom(ScaleMode::Actual, 2.0);
        let (_, _, w, h) = g.picture();
        assert_eq!(w, 960.0);
        assert_eq!(h, 540.0);
    }

    #[test]
    fn 画布坐标换算成远端像素() {
        let g = geom(ScaleMode::Fit, 1.0);
        // 画面左上角 (0, 75)，宽 800 对应 1920 远端像素
        assert_eq!(g.to_remote(0.0, 75.0), (0, 0));
        assert_eq!(g.to_remote(400.0, 300.0), (960, 540));
        // 越界夹到画面内
        assert_eq!(g.to_remote(-50.0, 75.0), (0, 0));
    }

    #[test]
    fn 一比一模式换算按设备像素比() {
        let g = geom(ScaleMode::Actual, 2.0);
        // 画面 960×540 CSS 像素居中，左上角 (-80, 30)
        let (x, y, _, _) = g.picture();
        let (rx, ry) = g.to_remote(x, y);
        assert_eq!((rx, ry), (0, 0));
        let (rx, ry) = g.to_remote(x + 480.0, y + 270.0);
        assert_eq!((rx, ry), (960, 540));
    }
}

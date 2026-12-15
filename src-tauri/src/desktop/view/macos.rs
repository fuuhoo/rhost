//! macOS 原生渲染：NSView 盖在 WKWebView 之上，CALayer 直接贴 CGImage。
//!
//! 视图挂在窗口的 contentView（wry 的 `WryWebViewParent`）里，是 webview 的
//! 兄弟视图、后加的，因此在上面。画面矩形按前端上报的画布位置换算成
//! AppKit 坐标（左下原点）。
//!
//! 鼠标走 `NSEvent` 的本地监视器：命中画面矩形的事件被吞掉并转成远端输入，
//! 画面之外的事件照旧交给 webview。键盘不进原生层——窗口的第一响应者仍是
//! webview（wry 建好时 `makeFirstResponder(webview)`），输入法的组合照旧。
//!
//! AppKit 对象只能在主线程用，所以视图本体放在主线程的线程局部表里；
//! 跨线程传的是 id。

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use block2::RcBlock;
use core_graphics::color_space::CGColorSpace;
use core_graphics::data_provider::CGDataProvider;
use core_graphics::image::{CGImage, CGImageAlphaInfo, CGImageByteOrderInfo};
use foreign_types_shared::ForeignType;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSEvent, NSEventMask, NSEventType, NSView, NSWindow};
use objc2_core_foundation::{CGPoint, CGSize};
use objc2_foundation::NSRect;
use objc2_quartz_core::kCAGravityResize;
use tauri::{AppHandle, WebviewWindow};

use crate::desktop::DesktopInput;

use super::{PresentGate, Shared};

/// BGRA + 跳过首字节的 alpha：内存字节序 B,G,R,X
const BITMAP_INFO: u32 = (CGImageByteOrderInfo::CGImageByteOrder32Little as u32)
    | (CGImageAlphaInfo::CGImageAlphaNoneSkipFirst as u32);

/// 视图 id
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// 主线程上的视图状态
struct ViewState {
    /// 盖在 webview 之上的视图
    view: Retained<NSView>,
    /// 鼠标事件监视器
    monitor: Option<Retained<AnyObject>>,
    /// 设备 RGB 色彩空间：建视图时创建一次，别每帧新建
    color_space: CGColorSpace,
}

thread_local! {
    static VIEWS: RefCell<HashMap<u64, ViewState>> = RefCell::new(HashMap::new());
}

/// 平台原生视图
pub struct PlatformView {
    app: AppHandle,
    shared: Arc<Shared>,
    /// 主线程表里的 id
    id: u64,
    /// 上屏调度闸门
    gate: PresentGate,
    /// 当前按下的鼠标键位掩码
    buttons: Arc<Mutex<u8>>,
}

impl PlatformView {
    /// 创建视图（主线程）
    pub fn create(
        app: &AppHandle,
        window: &WebviewWindow,
        shared: Arc<Shared>,
    ) -> Result<Self, String> {
        let mtm = MainThreadMarker::new().ok_or("原生视图只能在主线程创建")?;
        let ns_ptr = window.ns_window().map_err(|e| e.to_string())?;
        // SAFETY: Tauri 给的是本进程 NSWindow 指针
        let ns_window: &NSWindow = unsafe { &*(ns_ptr as *const NSWindow) };
        let content = ns_window.contentView().ok_or("窗口缺少 contentView")?;

        // 鼠标移动事件：NSWindow 默认不生成（acceptsMouseMovedEvents=false），
        // 不开这个，鼠标在远端画面上移动时本机根本收不到 MouseMoved，
        // 远端指针就不跟着走（只有按住拖动时才有移动事件）。
        ns_window.setAcceptsMouseMovedEvents(true);

        let view = NSView::initWithFrame(
            NSView::alloc(mtm),
            NSRect::new(CGPoint::new(0.0, 0.0), CGSize::new(1.0, 1.0)),
        );
        view.setWantsLayer(true);
        content.addSubview(&view);

        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let buttons = Arc::new(Mutex::new(0u8));
        VIEWS.with(|map| {
            map.borrow_mut().insert(
                id,
                ViewState {
                    view,
                    monitor: None,
                    color_space: CGColorSpace::create_device_rgb(),
                },
            );
        });

        let this = Self {
            app: app.clone(),
            shared: shared.clone(),
            id,
            gate: PresentGate::new(),
            buttons,
        };
        this.install_monitor();
        this.apply_geometry();
        Ok(this)
    }

    /// 更新画面矩形（主线程）
    pub fn update_geometry(self: &Arc<Self>) {
        let this = self.clone();
        let _ = self.app.run_on_main_thread(move || {
            this.apply_geometry();
        });
    }

    /// 排队上屏
    pub fn schedule_present(self: &Arc<Self>) {
        if !self.gate.acquire() {
            return;
        }
        let this = self.clone();
        let _ = self.app.run_on_main_thread(move || {
            this.gate.release();
            this.present();
        });
    }

    /// 关闭：撤掉监视器并把视图从窗口摘掉
    pub fn close(&self) {
        let id = self.id;
        let app = self.app.clone();
        let _ = app.run_on_main_thread(move || {
            VIEWS.with(|map| {
                let mut map = map.borrow_mut();
                if let Some(mut st) = map.remove(&id) {
                    if let Some(monitor) = st.monitor.take() {
                        unsafe {
                            NSEvent::removeMonitor(&monitor);
                        }
                    }
                    st.view.removeFromSuperview();
                }
            });
        });
    }

    /// 按当前几何重设视图位置与大小
    fn apply_geometry(&self) {
        let geom = *self.shared.geom.lock().unwrap();
        let (px, py, pw, ph) = geom.picture();
        VIEWS.with(|map| {
            let mut map = map.borrow_mut();
            let Some(st) = map.get_mut(&self.id) else {
                return;
            };
            if pw <= 0.0 || ph <= 0.0 {
                st.view.setHidden(true);
                return;
            }
            st.view.setHidden(false);
            // 视口坐标（左上原点）→ contentView 坐标（左下原点）
            let content_h = unsafe { st.view.superview() }
                .map(|s| s.bounds().size.height)
                .unwrap_or(0.0);
            let left = geom.canvas.x + px;
            let top = geom.canvas.y + py;
            let frame = NSRect::new(
                CGPoint::new(left, content_h - top - ph),
                CGSize::new(pw, ph),
            );
            st.view.setFrame(frame);
            if let Some(layer) = st.view.layer() {
                unsafe {
                    layer.setContentsGravity(kCAGravityResize);
                }
                let scale = st
                    .view
                    .window()
                    .map(|w| w.backingScaleFactor())
                    .unwrap_or(1.0);
                layer.setContentsScale(scale);
            }
        });
    }

    /// 把最新一帧贴到 layer 上（主线程）
    fn present(&self) {
        let (w, h, data) = {
            let st = self.shared.state.lock().unwrap();
            (st.buf.width, st.buf.height, st.buf.data.clone())
        };
        if w == 0 || h == 0 || data.is_empty() {
            return;
        }
        let Some(color_space) = VIEWS.with(|map| map.borrow().get(&self.id).map(|st| st.color_space.clone())) else {
            return;
        };
        let provider = CGDataProvider::from_buffer(Arc::new(data));
        let image = CGImage::new(
            w as usize,
            h as usize,
            8,
            32,
            w as usize * 4,
            &color_space,
            BITMAP_INFO,
            &provider,
            true,
            0,
        );
        VIEWS.with(|map| {
            let map = map.borrow();
            let Some(st) = map.get(&self.id) else {
                return;
            };
            let Some(layer) = st.view.layer() else {
                return;
            };
            // SAFETY: CGImage 是 CF 对象，CALayer.contents 接受任意对象指针
            let obj: &AnyObject = unsafe { &*(image.as_ptr() as *const AnyObject) };
            unsafe {
                layer.setContents(Some(obj));
            }
        });
    }

    /// 装鼠标事件监视器：画面矩形内的事件转成远端输入，其余放行
    fn install_monitor(&self) {
        let mask = NSEventMask::LeftMouseDown
            | NSEventMask::LeftMouseUp
            | NSEventMask::LeftMouseDragged
            | NSEventMask::RightMouseDown
            | NSEventMask::RightMouseUp
            | NSEventMask::RightMouseDragged
            | NSEventMask::OtherMouseDown
            | NSEventMask::OtherMouseUp
            | NSEventMask::MouseMoved
            | NSEventMask::ScrollWheel;
        let shared = self.shared.clone();
        let buttons = self.buttons.clone();
        let id = self.id;
        let handler: RcBlock<dyn Fn(std::ptr::NonNull<NSEvent>) -> *mut NSEvent> =
            RcBlock::new(move |event: std::ptr::NonNull<NSEvent>| -> *mut NSEvent {
                // SAFETY: 监视器回调收到的是有效事件指针
                let ev = unsafe { &*event.as_ptr() };
                let Some((rx, ry)) = hit_remote(&shared, id, ev) else {
                    return event.as_ptr(); // 画面之外：放行
                };
                let ty = ev.r#type().0;
                match ty {
                    x if x == NSEventType::LeftMouseDown.0 => {
                        *buttons.lock().unwrap() |= 1;
                    }
                    x if x == NSEventType::LeftMouseUp.0 => {
                        *buttons.lock().unwrap() &= !1;
                    }
                    x if x == NSEventType::RightMouseDown.0 => {
                        *buttons.lock().unwrap() |= 4;
                    }
                    x if x == NSEventType::RightMouseUp.0 => {
                        *buttons.lock().unwrap() &= !4;
                    }
                    x if x == NSEventType::OtherMouseDown.0 => {
                        *buttons.lock().unwrap() |= 2;
                    }
                    x if x == NSEventType::OtherMouseUp.0 => {
                        *buttons.lock().unwrap() &= !2;
                    }
                    _ => {}
                }
                if ty == NSEventType::ScrollWheel.0 {
                    // macOS 的正滚动是向上，与浏览器 deltaY 方向相反
                    let dy = ev.scrollingDeltaY();
                    let dx = ev.scrollingDeltaX();
                    let dy = if dy > 0.0 {
                        -1
                    } else if dy < 0.0 {
                        1
                    } else {
                        0
                    };
                    let dx = if dx > 0.0 {
                        -1
                    } else if dx < 0.0 {
                        1
                    } else {
                        0
                    };
                    if dy != 0 || dx != 0 {
                        (shared.input)(DesktopInput::Wheel {
                            x: rx,
                            y: ry,
                            dx,
                            dy,
                        });
                    }
                } else {
                    let mask = *buttons.lock().unwrap();
                    (shared.input)(DesktopInput::Pointer {
                        x: rx,
                        y: ry,
                        buttons: mask,
                    });
                }
                std::ptr::null_mut() // 吞掉：不让 webview 再处理一次
            });
        let monitor =
            unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(mask, &handler) };
        VIEWS.with(|map| {
            if let Some(st) = map.borrow_mut().get_mut(&id) {
                st.monitor = monitor;
            }
        });
    }
}

/// 命中画面矩形时返回远端像素坐标，否则 None
fn hit_remote(shared: &Arc<Shared>, id: u64, ev: &NSEvent) -> Option<(u16, u16)> {
    let geom = *shared.geom.lock().unwrap();
    let (_, _, pw, ph) = geom.picture();
    if pw <= 0.0 || ph <= 0.0 {
        return None;
    }
    // 视图本体：窗口坐标 → 视图坐标交给 AppKit 自己换算，
    // 手算容易漏掉标题栏之类的偏移（overlay 标题栏时两者原点还不同）
    let view = VIEWS.with(|map| map.borrow().get(&id).map(|st| st.view.clone()))?;
    // 事件位置：窗口坐标（左下原点）
    let pos = ev.locationInWindow();
    // 窗口坐标 → 视图坐标（视图自己的左下原点）
    let local = view.convertPoint_fromView(pos, None);
    let local_x = local.x;
    // 视图坐标换成左上原点，与画面坐标一致
    let local_y = ph - local.y;
    if local_x < 0.0 || local_y < 0.0 || local_x > pw || local_y > ph {
        return None;
    }
    // 视图盖住的正是画面矩形：视图内坐标就是画面矩形内的局部坐标。
    // 注意别把画布在视口里的位置也算进去——那是视口坐标，
    // 混进来会让远端指针整体偏出去（点哪儿都不对）。
    Some(geom.picture_to_remote(local_x, local_y))
}

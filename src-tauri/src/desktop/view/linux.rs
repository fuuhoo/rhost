//! Linux 原生渲染：GtkOverlay 叠一层绘制区，用 cairo 贴远端画面。
//!
//! webview 原本直接放在窗口的 `default_vbox` 里；这里把它挪进一个
//! `GtkOverlay`，绘制区作为 overlay 子控件盖在上面。绘制区不抢焦点
//! （`set_can_focus(false)`），键盘仍由 webview 处理。
//!
//! 画面缓冲是 BGRA，正好对上 cairo 的 `FORMAT_RGB24`（小端下内存字节序
//! B,G,R,X），不用再转通道。
//!
//! GTK 控件只能在主线程用，而且不是 `Send`/`Sync`：控件本体放在主线程的
//! 线程局部表里，跨线程传的只是 id（与 macOS 同一套做法）。这样
//! `PlatformView` 本身可以安全地被 `Arc` 共享。

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use cairo::{Format, ImageSurface};
use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;
use tauri::{AppHandle, WebviewWindow};

use crate::desktop::DesktopInput;

use super::{PresentGate, Shared};

/// 视图 id
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// 主线程上的 GTK 控件
struct ViewState {
    /// 盖在 webview 之上的绘制区
    area: gtk::DrawingArea,
    /// 装着 webview 的 overlay
    overlay: gtk::Overlay,
    /// 窗口的默认 vbox（关掉时把 webview 放回去）
    vbox: gtk::Box,
    /// 原 webview 控件
    webview: gtk::Widget,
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
    /// 当前按下的鼠标键位掩码
    buttons: Arc<Mutex<u8>>,
    gate: PresentGate,
}

impl PlatformView {
    /// 创建视图（主线程）
    pub fn create(
        app: &AppHandle,
        window: &WebviewWindow,
        shared: Arc<Shared>,
    ) -> Result<Self, String> {
        let vbox = window.default_vbox().map_err(|e| e.to_string())?;
        // webview 是 vbox 的直接子控件：把它挪进 overlay，绘制区盖在上面
        let webview = vbox
            .children()
            .into_iter()
            .find(|w| w.downcast_ref::<webkit2gtk::WebView>().is_some())
            .ok_or("窗口里找不到 webview 控件")?;
        vbox.remove(&webview);

        let overlay = gtk::Overlay::new();
        overlay.add(&webview);
        let area = gtk::DrawingArea::new();
        area.set_can_focus(false);
        area.add_events(
            gdk::EventMask::BUTTON_PRESS_MASK
                | gdk::EventMask::BUTTON_RELEASE_MASK
                | gdk::EventMask::POINTER_MOTION_MASK
                | gdk::EventMask::SCROLL_MASK,
        );
        area.set_halign(gtk::Align::Start);
        area.set_valign(gtk::Align::Start);
        overlay.add_overlay(&area);
        // overlay 要撑满 vbox，否则绘制区拿不到高度
        vbox.pack_start(&overlay, true, true, 0);

        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let buttons = Arc::new(Mutex::new(0u8));
        VIEWS.with(|map| {
            map.borrow_mut().insert(
                id,
                ViewState {
                    area: area.clone(),
                    overlay: overlay.clone(),
                    vbox: vbox.clone(),
                    webview: webview.clone(),
                },
            );
        });

        let this = Self {
            app: app.clone(),
            shared: shared.clone(),
            id,
            buttons,
            gate: PresentGate::new(),
        };
        this.connect_draw(&area);
        this.connect_input(&area);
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
            VIEWS.with(|map| {
                let area = map.borrow().get(&this.id).map(|st| st.area.clone());
                if let Some(area) = area {
                    area.queue_draw();
                }
            });
        });
    }

    /// 关闭：把 webview 放回 vbox，移除绘制区
    pub fn close(&self) {
        let id = self.id;
        let app = self.app.clone();
        let _ = app.run_on_main_thread(move || {
            VIEWS.with(|map| {
                let mut map = map.borrow_mut();
                let Some(st) = map.remove(&id) else {
                    return;
                };
                // 绘制区摘掉
                st.area.unparent();
                // webview 从 overlay 里拿出来，放回 vbox
                st.overlay.remove(&st.webview);
                st.vbox.remove(&st.overlay);
                st.vbox.pack_start(&st.webview, true, true, 0);
            });
        });
    }

    /// 按当前几何设定绘制区的位置与大小
    fn apply_geometry(&self) {
        let geom = *self.shared.geom.lock().unwrap();
        let (px, py, pw, ph) = geom.picture();
        VIEWS.with(|map| {
            let map = map.borrow();
            let Some(st) = map.get(&self.id) else {
                return;
            };
            if pw <= 0.0 || ph <= 0.0 {
                st.area.set_size_request(1, 1);
                st.area.hide();
                return;
            }
            st.area.show();
            st.area
                .set_size_request(pw.round().max(1.0) as i32, ph.round().max(1.0) as i32);
            st.area
                .set_margin_start((geom.canvas.x + px).round() as i32);
            st.area
                .set_margin_top((geom.canvas.y + py).round() as i32);
        });
    }

    /// 绘制：把远端画面按绘制区大小缩放贴上去
    fn connect_draw(&self, area: &gtk::DrawingArea) {
        let shared = self.shared.clone();
        area.connect_draw(move |area, cr| {
            let pw = area.allocated_width() as f64;
            let ph = area.allocated_height() as f64;
            let st = shared.state.lock().unwrap();
            let w = st.buf.width;
            let h = st.buf.height;
            if w == 0 || h == 0 || pw <= 0.0 || ph <= 0.0 {
                return glib::Propagation::Proceed;
            }
            // 借用缓冲里的像素直接建 surface（不拷贝），画完即释放
            let surface = unsafe {
                ImageSurface::create_for_data_unsafe(
                    st.buf.data.as_ptr() as *mut u8,
                    Format::Rgb24,
                    w as i32,
                    h as i32,
                    w as i32 * 4,
                )
            };
            let Ok(surface) = surface else {
                return glib::Propagation::Proceed;
            };
            let _ = cr.save();
            let _ = cr.scale(pw / w as f64, ph / h as f64);
            let _ = cr.set_source_surface(&surface, 0.0, 0.0);
            let _ = cr.paint();
            let _ = cr.restore();
            glib::Propagation::Proceed
        });
    }

    /// 鼠标与滚轮：转成远端输入
    fn connect_input(&self, area: &gtk::DrawingArea) {
        let shared = self.shared.clone();
        let buttons = self.buttons.clone();

        {
            let shared = shared.clone();
            let buttons = buttons.clone();
            area.connect_button_press_event(move |_, event| {
                let button = event.button();
                let mut mask = *buttons.lock().unwrap();
                match button {
                    1 => mask |= 1,
                    2 => mask |= 2,
                    3 => mask |= 4,
                    _ => {}
                }
                *buttons.lock().unwrap() = mask;
                let (x, y) = event.position();
                send_pointer(&shared, &buttons, x, y);
                glib::Propagation::Stop
            });
        }
        {
            let shared = shared.clone();
            let buttons = buttons.clone();
            area.connect_button_release_event(move |_, event| {
                let button = event.button();
                let mut mask = *buttons.lock().unwrap();
                match button {
                    1 => mask &= !1,
                    2 => mask &= !2,
                    3 => mask &= !4,
                    _ => {}
                }
                *buttons.lock().unwrap() = mask;
                let (x, y) = event.position();
                send_pointer(&shared, &buttons, x, y);
                glib::Propagation::Stop
            });
        }
        {
            let shared = shared.clone();
            let buttons = buttons.clone();
            area.connect_motion_notify_event(move |_, event| {
                let (x, y) = event.position();
                send_pointer(&shared, &buttons, x, y);
                glib::Propagation::Proceed
            });
        }
        {
            let shared = shared.clone();
            area.connect_scroll_event(move |_, event| {
                let geom = *shared.geom.lock().unwrap();
                let (px, py, _, _) = geom.picture();
                let (x, y) = event.position();
                let (rx, ry) = geom.to_remote(geom.canvas.x + px + x, geom.canvas.y + py + y);
                let (dx, dy) = match event.direction() {
                    gdk::ScrollDirection::Up => (0, -1),
                    gdk::ScrollDirection::Down => (0, 1),
                    gdk::ScrollDirection::Left => (-1, 0),
                    gdk::ScrollDirection::Right => (1, 0),
                    gdk::ScrollDirection::Smooth => {
                        let (_, delta) = event.delta();
                        (
                            0,
                            if delta > 0.0 {
                                1
                            } else if delta < 0.0 {
                                -1
                            } else {
                                0
                            },
                        )
                    }
                    _ => (0, 0),
                };
                if dx != 0 || dy != 0 {
                    (shared.input)(DesktopInput::Wheel {
                        x: rx,
                        y: ry,
                        dx,
                        dy,
                    });
                }
                glib::Propagation::Stop
            });
        }
    }
}

/// 绘制区坐标 → 远端像素，并发一次指针事件
fn send_pointer(shared: &Arc<Shared>, buttons: &Arc<Mutex<u8>>, x: f64, y: f64) {
    let geom = *shared.geom.lock().unwrap();
    let (px, py, _, _) = geom.picture();
    let (rx, ry) = geom.to_remote(geom.canvas.x + px + x, geom.canvas.y + py + y);
    let mask = *buttons.lock().unwrap();
    (shared.input)(DesktopInput::Pointer {
        x: rx,
        y: ry,
        buttons: mask,
    });
}

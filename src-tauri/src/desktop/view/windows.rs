//! Windows 原生渲染：自绘子窗口盖在 WebView2 容器之上。
//!
//! 画面缓冲放在 DIB section 里（内存 BGRA，与解码结果同序，直接整块拷），
//! 上屏时用 `StretchDIBits` 缩放到窗口客户区——缩放交给 GDI 的 HALFTONE，
//! 比在 Rust 里自己重采样快得多。
//!
//! 子窗口带 `WS_EX_NOACTIVATE`：不抢焦点，键盘仍由 webview 处理
//! （输入法组合照旧）；鼠标事件在窗口过程里转成远端输入。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use tauri::{AppHandle, WebviewWindow};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, CreateDIBSection, DIB_RGB_COLORS, EndPaint,
    GetDC, HALFTONE, HBITMAP, HDC, InvalidateRect, PAINTSTRUCT, RGBQUAD, ReleaseDC, SRCCOPY,
    SetStretchBltMode, StretchDIBits,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, HWND_TOP, RegisterClassExW,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos, WM_ERASEBKGND,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP, WNDCLASSEXW, WS_CHILD, WS_CLIPCHILDREN,
    WS_EX_NOACTIVATE,
};
use windows::core::{PCWSTR, w};

use crate::desktop::DesktopInput;

use super::{PresentGate, Shared};

const CLASS_NAME: PCWSTR = w!("RhostDesktopView");

/// DIB 像素指针：只在 UI 线程访问
struct Bits(*mut u8);
unsafe impl Send for Bits {}
unsafe impl Sync for Bits {}

/// 窗口句柄：只在 UI 线程访问
struct Win(HWND);
unsafe impl Send for Win {}
unsafe impl Sync for Win {}
impl Win {
    /// 取原始句柄（整体捕获 `Win` 才不会把里面的裸指针单独捕获走）
    fn raw(&self) -> HWND {
        self.0
    }
}

impl Clone for Win {
    fn clone(&self) -> Self {
        Win(self.0)
    }
}

/// 位图句柄：只在 UI 线程访问
struct Bmp(HBITMAP);
unsafe impl Send for Bmp {}
unsafe impl Sync for Bmp {}

/// DIB（远端原生分辨率的 BGRA 位图）
struct Dib {
    bitmap: Bmp,
    bits: Bits,
    info: BITMAPINFO,
    width: i32,
    height: i32,
}

impl Dib {
    /// 按远端分辨率重建 DIB
    fn create(hdc: windows::Win32::Graphics::Gdi::HDC, width: u16, height: u16) -> Option<Self> {
        let w = width as i32;
        let h = height as i32;
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                // 负高度 = 自上而下，与解码出来的行序一致
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                biSizeImage: (w * h * 4) as u32,
                biXPelsPerMeter: 0,
                biYPelsPerMeter: 0,
                biClrUsed: 0,
                biClrImportant: 0,
            },
            bmiColors: [RGBQUAD::default(); 1],
        };
        let mut bits: *mut core::ffi::c_void = core::ptr::null_mut();
        let bitmap = unsafe {
            CreateDIBSection(Some(hdc), &mut info, DIB_RGB_COLORS, &mut bits, None, 0).ok()?
        };
        if bits.is_null() {
            return None;
        }
        // 新建的位图是不透明的：把 alpha 通道置满，避免 GDI 按 alpha 合成
        let ptr = bits as *mut u8;
        for i in (3..(w * h * 4) as usize).step_by(4) {
            unsafe { *ptr.add(i) = 255 };
        }
        Some(Self {
            bitmap: Bmp(bitmap),
            bits: Bits(ptr),
            info,
            width: w,
            height: h,
        })
    }
}

/// 窗口过程要用的状态
struct Inner {
    shared: Arc<Shared>,
    dib: Mutex<Option<Dib>>,
    /// 当前按下的鼠标键位掩码
    buttons: Mutex<u8>,
    gate: PresentGate,
    app: AppHandle,
    /// 视图在窗口客户区里的位置（物理像素）
    rect: Mutex<(i32, i32, i32, i32)>,
}

/// HWND → 状态
fn registry() -> &'static Mutex<HashMap<isize, Arc<Inner>>> {
    static REG: OnceLock<Mutex<HashMap<isize, Arc<Inner>>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 平台原生视图
pub struct PlatformView {
    app: AppHandle,
    shared: Arc<Shared>,
    hwnd: Win,
    inner: Arc<Inner>,
    gate: PresentGate,
}

impl PlatformView {
    /// 创建视图（UI 线程）
    pub fn create(
        app: &AppHandle,
        window: &WebviewWindow,
        shared: Arc<Shared>,
    ) -> Result<Self, String> {
        let parent = window.hwnd().map_err(|e| e.to_string())?;
        register_class();
        let inner = Arc::new(Inner {
            shared: shared.clone(),
            dib: Mutex::new(None),
            buttons: Mutex::new(0),
            gate: PresentGate::new(),
            app: app.clone(),
            rect: Mutex::new((0, 0, 0, 0)),
        });
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE,
                CLASS_NAME,
                PCWSTR::null(),
                WS_CHILD | WS_CLIPCHILDREN | windows::Win32::UI::WindowsAndMessaging::WS_VISIBLE,
                0,
                0,
                1,
                1,
                Some(parent),
                None,
                None,
                None,
            )
            .map_err(|e| e.to_string())?
        };
        registry()
            .lock()
            .unwrap()
            .insert(hwnd.0 as isize, inner.clone());
        let this = Self {
            app: app.clone(),
            shared,
            hwnd: Win(hwnd),
            inner,
            gate: PresentGate::new(),
        };
        this.apply_geometry();
        Ok(this)
    }

    /// 更新画面矩形（UI 线程）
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

    /// 关闭
    pub fn close(&self) {
        registry().lock().unwrap().remove(&(self.hwnd.0.0 as isize));
        let hwnd = self.hwnd.clone();
        let _ = self.app.run_on_main_thread(move || {
            let _ = unsafe { DestroyWindow(hwnd.raw()) };
        });
    }

    /// 按当前几何重设窗口位置与大小
    fn apply_geometry(&self) {
        let geom = *self.shared.geom.lock().unwrap();
        let (px, py, pw, ph) = geom.picture();
        let dpr = if geom.dpr > 0.0 { geom.dpr } else { 1.0 };
        if pw <= 0.0 || ph <= 0.0 {
            let _ = unsafe {
                SetWindowPos(
                    self.hwnd.0,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOMOVE | SWP_NOZORDER,
                )
            };
            return;
        }
        let x = ((geom.canvas.x + px) * dpr).round() as i32;
        let y = ((geom.canvas.y + py) * dpr).round() as i32;
        let w = (pw * dpr).round().max(1.0) as i32;
        let h = (ph * dpr).round().max(1.0) as i32;
        *self.inner.rect.lock().unwrap() = (x, y, w, h);
        let _ = unsafe {
            SetWindowPos(
                self.hwnd.0,
                Some(HWND_TOP),
                x,
                y,
                w,
                h,
                windows::Win32::UI::WindowsAndMessaging::SWP_NOACTIVATE,
            )
        };
    }

    /// 把最新一帧搬进 DIB 并请求重画（UI 线程）
    fn present(&self) {
        let st = self.shared.state.lock().unwrap();
        let w = st.buf.width;
        let h = st.buf.height;
        if w == 0 || h == 0 {
            return;
        }
        let dirty = st.dirty.clone();
        let data = &st.buf.data;
        {
            let mut guard = self.inner.dib.lock().unwrap();
            let need_new = guard
                .as_ref()
                .map(|d| d.width != w as i32 || d.height != h as i32)
                .unwrap_or(true);
            if need_new {
                let hdc = unsafe { GetDC(Some(self.hwnd.0)) };
                let created = Dib::create(hdc, w, h);
                if !hdc.is_invalid() {
                    unsafe {
                        ReleaseDC(Some(self.hwnd.0), hdc);
                    }
                }
                let Some(new_dib) = created else {
                    return;
                };
                *guard = Some(new_dib);
            }
            let dib = guard.as_mut().unwrap();
            if dirty.is_empty() {
                // 整幅重画（DIB 刚建好或远端换了分辨率）
                let need = (w as usize) * (h as usize) * 4;
                unsafe {
                    std::ptr::copy_nonoverlapping(data.as_ptr(), dib.bits.0, need.min(data.len()));
                }
            } else {
                // DIB 与源缓冲同尺寸同布局：按同样的偏移逐行拷
                for r in &dirty {
                    if r.is_empty() || (r.x + r.w) > w || (r.y + r.h) > h {
                        continue;
                    }
                    for row in 0..r.h as usize {
                        let off = ((r.y as usize + row) * w as usize + r.x as usize) * 4;
                        unsafe {
                            std::ptr::copy_nonoverlapping(
                                data.as_ptr().add(off),
                                dib.bits.0.add(off),
                                r.w as usize * 4,
                            );
                        }
                    }
                }
            }
        }
        drop(st);
        let _ = unsafe { InvalidateRect(Some(self.hwnd.0), None, false) };
    }
}

/// 注册窗口类（只注册一次）
fn register_class() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: windows::Win32::UI::WindowsAndMessaging::CS_HREDRAW
                | windows::Win32::UI::WindowsAndMessaging::CS_VREDRAW,
            lpfnWndProc: Some(window_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: unsafe {
                windows::Win32::System::LibraryLoader::GetModuleHandleW(PCWSTR::null())
                    .map(|h| h.into())
                    .unwrap_or_default()
            },
            hIcon: Default::default(),
            hCursor: Default::default(),
            hbrBackground: Default::default(),
            lpszMenuName: PCWSTR::null(),
            lpszClassName: CLASS_NAME,
            hIconSm: Default::default(),
        };
        unsafe {
            RegisterClassExW(&class);
        }
    });
}

/// 窗口过程
unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let inner = registry().lock().unwrap().get(&(hwnd.0 as isize)).cloned();
    let Some(inner) = inner else {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    };
    match msg {
        WM_PAINT => {
            paint(hwnd, &inner);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_MOUSEMOVE => {
            send_pointer(&inner, lparam);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            *inner.buttons.lock().unwrap() |= 1;
            send_pointer(&inner, lparam);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            *inner.buttons.lock().unwrap() &= !1;
            send_pointer(&inner, lparam);
            LRESULT(0)
        }
        WM_RBUTTONDOWN => {
            *inner.buttons.lock().unwrap() |= 4;
            send_pointer(&inner, lparam);
            LRESULT(0)
        }
        WM_RBUTTONUP => {
            *inner.buttons.lock().unwrap() &= !4;
            send_pointer(&inner, lparam);
            LRESULT(0)
        }
        WM_MBUTTONDOWN => {
            *inner.buttons.lock().unwrap() |= 2;
            send_pointer(&inner, lparam);
            LRESULT(0)
        }
        WM_MBUTTONUP => {
            *inner.buttons.lock().unwrap() &= !2;
            send_pointer(&inner, lparam);
            LRESULT(0)
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as i32;
            let (x, y) = client_xy(lparam);
            if let Some((rx, ry)) = to_remote(&inner, x, y) {
                let (dx, dy) = if msg == WM_MOUSEWHEEL {
                    (0, -delta.signum())
                } else {
                    (-delta.signum(), 0)
                };
                (inner.shared.input)(DesktopInput::Wheel {
                    x: rx,
                    y: ry,
                    dx,
                    dy,
                });
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// 客户区坐标（像素）
fn client_xy(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam.0 & 0xffff) as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xffff) as i16 as i32;
    (x, y)
}

/// 客户区坐标 → 远端像素
fn to_remote(inner: &Arc<Inner>, x: i32, y: i32) -> Option<(u16, u16)> {
    let geom = *inner.shared.geom.lock().unwrap();
    let dpr = if geom.dpr > 0.0 { geom.dpr } else { 1.0 };
    let (px, py, _, _) = geom.picture();
    let canvas_x = geom.canvas.x + px + x as f64 / dpr;
    let canvas_y = geom.canvas.y + py + y as f64 / dpr;
    Some(geom.to_remote(canvas_x, canvas_y))
}

/// 发一次指针事件
fn send_pointer(inner: &Arc<Inner>, lparam: LPARAM) {
    let (x, y) = client_xy(lparam);
    let Some((rx, ry)) = to_remote(inner, x, y) else {
        return;
    };
    let buttons = *inner.buttons.lock().unwrap();
    (inner.shared.input)(DesktopInput::Pointer {
        x: rx,
        y: ry,
        buttons,
    });
}

/// 把 DIB 缩放贴到窗口上
fn paint(hwnd: HWND, inner: &Arc<Inner>) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
    let mut rect = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rect);
    }
    let dib = inner.dib.lock().unwrap();
    if let Some(dib) = dib.as_ref() {
        unsafe {
            SetStretchBltMode(hdc, HALFTONE);
            StretchDIBits(
                hdc,
                0,
                0,
                rect.right - rect.left,
                rect.bottom - rect.top,
                0,
                0,
                dib.width,
                dib.height,
                Some(dib.bits.0 as *const core::ffi::c_void),
                &dib.info,
                DIB_RGB_COLORS,
                SRCCOPY,
            );
        }
    }
    unsafe {
        let _ = EndPaint(hwnd, &ps);
    }
}

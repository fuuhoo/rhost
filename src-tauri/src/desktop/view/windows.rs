//! Windows 原生渲染：画面画在一个**独立的顶层弹窗**里（owner = 主窗口）。
//!
//! 画面缓冲放在 DIB section 里（内存 BGRA，与解码结果同序，直接整块拷），
//! 上屏时用 `StretchDIBits` 缩放到窗口客户区——缩放交给 GDI 的 HALFTONE，
//! 比在 Rust 里自己重采样快得多。
//!
//! **为什么是顶层弹窗而不是主窗口的子窗口**：Windows 上 WebView2 是一条独立的
//! DirectComposition 合成链（`Chrome_WidgetWin_0` → `Chrome_RenderWidgetHostHWND`
//! → `Intermediate D3D Window`），它整块叠在窗口的 GDI 内容之上，
//! **兄弟窗口的 Z 序对它无效**——画面画在子窗口上照样被遮住（实测：画纯绿块，
//! 屏幕上仍是黑的）。顶层弹窗不在那条合成链里，DWM 按普通窗口合成，
//! `owned` 窗口天然排在 owner 之上，画面就稳稳盖在界面之上。
//!
//! 弹窗带 `WS_EX_NOACTIVATE`：不抢焦点，键盘仍由 webview 处理（输入法组合照旧）；
//! 鼠标事件在窗口过程里转成远端输入。滚轮例外——`WM_MOUSEWHEEL` 只发给焦点
//! 窗口（webview），弹窗收不到，用低层鼠标钩子补上（见 `install_wheel_hook`）。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use tauri::{AppHandle, WebviewWindow};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, ClientToScreen, COLORONCOLOR,
    CreateDIBSection, DIB_RGB_COLORS, DeleteObject, EndPaint, GetDC, HALFTONE, HBITMAP, HGDIOBJ,
    InvalidateRect, PAINTSTRUCT, RGBQUAD, ReleaseDC, SRCCOPY, STRETCH_BLT_MODE, SetStretchBltMode,
    StretchDIBits,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, HC_ACTION, MSLLHOOKSTRUCT,
    RegisterClassExW, SetWindowPos, SetWindowsHookExW, ShowWindow, SWP_NOACTIVATE, SWP_NOZORDER,
    SW_HIDE, SW_SHOWNOACTIVATE, WH_MOUSE_LL, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT,
    WM_RBUTTONDOWN, WM_RBUTTONUP, WNDCLASSEXW, WS_CLIPCHILDREN, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use crate::desktop::{DesktopInput, Rect};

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

impl Drop for Bmp {
    /// 释放 GDI 位图句柄
    ///
    /// 远端每次换分辨率都会重建一张 DIB，旧的那张不释放就成了一直漏的句柄
    /// （GDI 句柄配额很有限，几十次换分辨率就能把进程的配额吃光）。
    /// 这个句柄只是 `StretchDIBits` 的载体，从不 `SelectObject` 进 DC，
    /// 所以随时可以安全删掉。
    fn drop(&mut self) {
        let _ = unsafe { DeleteObject(HGDIOBJ::from(self.0)) };
    }
}

/// DIB（远端原生分辨率的 BGRA 位图）
struct Dib {
    /// 位图句柄：像素指针 `bits` 指向的就是它分配的内存，
    /// 句柄必须一直活着（DIB 内存随句柄释放），所以这里只持有不读。
    _bitmap: Bmp,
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
            _bitmap: Bmp(bitmap),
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
    /// 视图在屏幕上的位置（物理像素）
    rect: Mutex<(i32, i32, i32, i32)>,
    /// 主窗口句柄（owner）：画面弹窗跟着它走
    ///
    /// 用 `Win` 包一层：裸 `HWND` 内部是 `*mut c_void`，不是 Send/Sync，
    /// 放进 `Inner`（要跨线程共享）会编译不过。
    owner: Win,
    /// 画面弹窗句柄（顶层窗口）
    hwnd: Mutex<Option<Win>>,
    /// 上屏次数（诊断用：前几次会打日志）
    presents: std::sync::atomic::AtomicUsize,
    /// 上屏耗时累计（诊断用：每 60 次打一条平均耗时）
    blit_ms: std::sync::atomic::AtomicU64,
}

impl Inner {
    /// 按当前几何重设画面弹窗的位置与大小（UI 线程）
    fn apply_geometry(&self) {
        let geom = *self.shared.geom.lock().unwrap();
        let (px, py, pw, ph) = geom.picture();
        let dpr = if geom.dpr > 0.0 { geom.dpr } else { 1.0 };
        let Some(hwnd) = self.hwnd.lock().unwrap().clone() else {
            return;
        };
        if pw <= 0.0 || ph <= 0.0 {
            // 隐藏：矩形置零 = 让原生视图退场（浮层让位、切走工作台）。
            // 必须真的把窗口藏起来——只挪位置不生效，窗口会浮在页面上。
            let _ = unsafe { ShowWindow(hwnd.raw(), SW_HIDE) };
            return;
        }
        // 画面弹窗是**顶层窗口**，坐标是屏幕坐标：
        // 主窗口客户区原点（屏幕）+ 画布矩形（CSS → 设备像素）
        let mut origin = POINT::default();
        unsafe {
            let _ = ClientToScreen(self.owner.raw(), &mut origin);
        }
        let x = origin.x + ((geom.canvas.x + px) * dpr).round() as i32;
        let y = origin.y + ((geom.canvas.y + py) * dpr).round() as i32;
        let w = (pw * dpr).round().max(1.0) as i32;
        let h = (ph * dpr).round().max(1.0) as i32;
        *self.rect.lock().unwrap() = (x, y, w, h);
        let _ = unsafe { ShowWindow(hwnd.raw(), SW_SHOWNOACTIVATE) };
        let _ = unsafe {
            SetWindowPos(
                hwnd.raw(),
                // owned 窗口本来就排在 owner 之上，这里用 None 不动 Z 序，
                // 免得把别的应用也顶上来
                None,
                x,
                y,
                w,
                h,
                SWP_NOACTIVATE | SWP_NOZORDER,
            )
        };
    }
}

/// HWND → 状态
fn registry() -> &'static Mutex<HashMap<isize, Arc<Inner>>> {
    static REG: OnceLock<Mutex<HashMap<isize, Arc<Inner>>>> = OnceLock::new();
    REG.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 低层鼠标钩子：把滚轮转成远端输入
///
/// `WM_MOUSEWHEEL` 只发给**焦点窗口**（webview）。画面弹窗不抢焦点
/// （`WS_EX_NOACTIVATE`），也就收不到滚轮；前端画布又盖在弹窗底下收不到事件，
/// 于是滚轮在 Windows 上会失效。低层钩子（`WH_MOUSE_LL`）能拿到全局滚轮，
/// 这里按光标位置判断落在哪个画面弹窗上，转成远端事件。
///
/// 装一次即可（全局、跨线程），回调按光标位置找目标。
unsafe extern "system" fn wheel_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        let msg = (wparam.0 & 0xffff) as u32;
        if msg == WM_MOUSEWHEEL || msg == WM_MOUSEHWHEEL {
            // SAFETY: 低层钩子的 lparam 指向 MSLLHOOKSTRUCT（系统保证有效到回调返回）
            let data = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            let delta = ((data.mouseData >> 16) as i16) as i32;
            // 光标在屏幕上的位置 → 落在哪个画面弹窗里
            let pt = POINT {
                x: data.pt.x,
                y: data.pt.y,
            };
            if let Some(inner) = inner_at_point(pt) {
                let rect = *inner.rect.lock().unwrap();
                // 屏幕坐标 → 弹窗客户区坐标
                let lx = pt.x - rect.0;
                let ly = pt.y - rect.1;
                if let Some((rx, ry)) = to_remote(&inner, lx, ly) {
                    let (dx, dy) = if msg == WM_MOUSEWHEEL {
                        (0, -delta.signum())
                    } else {
                        (-delta.signum(), 0)
                    };
                    if dx != 0 || dy != 0 {
                        (inner.shared.input)(DesktopInput::Wheel { x: rx, y: ry, dx, dy });
                    }
                }
            }
        }
    }
    // 不拦截：继续传给原来的接收方
    LRESULT(0)
}

/// 找到覆盖该屏幕坐标的画面弹窗
fn inner_at_point(pt: POINT) -> Option<Arc<Inner>> {
    let map = registry().lock().unwrap();
    for inner in map.values() {
        let rect = *inner.rect.lock().unwrap();
        if rect.2 <= 0 || rect.3 <= 0 {
            continue;
        }
        if pt.x >= rect.0 && pt.x < rect.0 + rect.2 && pt.y >= rect.1 && pt.y < rect.1 + rect.3 {
            return Some(inner.clone());
        }
    }
    None
}

/// 安装低层鼠标钩子（只需装一次）
fn install_wheel_hook() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        unsafe {
            match SetWindowsHookExW(WH_MOUSE_LL, Some(wheel_hook), None, 0) {
                Ok(_) => log::info!("已安装低层鼠标钩子（画面区滚轮转远端）"),
                Err(e) => log::warn!("安装低层鼠标钩子失败，画面区滚轮可能不可用：{e}"),
            }
        }
    });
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
        let owner = window.hwnd().map_err(|e| e.to_string())?;
        register_class();
        // 滚轮：WM_MOUSEWHEEL 只发给焦点窗口（webview），画面弹窗收不到，
        // 前端画布又盖在弹窗底下 → 用低层鼠标钩子补上。
        install_wheel_hook();
        let inner = Arc::new(Inner {
            shared: shared.clone(),
            dib: Mutex::new(None),
            buttons: Mutex::new(0),
            rect: Mutex::new((0, 0, 0, 0)),
            presents: std::sync::atomic::AtomicUsize::new(0),
            blit_ms: std::sync::atomic::AtomicU64::new(0),
            owner: Win(owner),
            hwnd: Mutex::new(None),
        });
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                CLASS_NAME,
                PCWSTR::null(),
                WS_POPUP | WS_CLIPCHILDREN,
                0,
                0,
                1,
                1,
                // WS_POPUP 的这个参数是 **owner**：owned 窗口永远在 owner 之上，
                // owner 最小化时它跟着隐藏，也不进任务栏/Alt-Tab。
                Some(owner),
                None,
                // 必须带上注册窗口类的模块句柄：否则系统去「系统模块」里找类，
                // 自定义类找不到，建窗直接失败（原生视图挂不上，画面只能走画布兜底）
                Some(module_instance()),
                None,
            )
            .map_err(|e| e.to_string())?
        };
        registry()
            .lock()
            .unwrap()
            .insert(hwnd.0 as isize, inner.clone());
        *inner.hwnd.lock().unwrap() = Some(Win(hwnd));
        let this = Self {
            app: app.clone(),
            shared,
            hwnd: Win(hwnd),
            inner: inner.clone(),
            gate: PresentGate::new(),
        };
        this.inner.apply_geometry();
        // 画面弹窗是独立顶层窗口，主窗口移动/缩放时要跟着走。
        // 订阅主窗口的移动与缩放事件，重新摆一次位置。
        let inner2 = inner.clone();
        let app2 = app.clone();
        window.on_window_event(move |ev| match ev {
            tauri::WindowEvent::Moved(_) | tauri::WindowEvent::Resized(_) => {
                let inner3 = inner2.clone();
                let _ = app2.run_on_main_thread(move || {
                    inner3.apply_geometry();
                });
            }
            _ => {}
        });
        Ok(this)
    }

    /// 更新画面矩形（UI 线程）
    pub fn update_geometry(self: &Arc<Self>) {
        let inner = self.inner.clone();
        let _ = self.app.run_on_main_thread(move || {
            inner.apply_geometry();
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

    /// 把最新一帧搬进 DIB，并把变化的那几块直接画到窗口上（UI 线程）
    ///
    /// 之前是「整幅失效 + 整幅 StretchDIBits」：每来一小块变化就把整张画面
    /// 重新缩放一遍，几十块变化就是几十次全屏拉伸——画面于是「一格一格」地刷。
    /// 现在只重画变化的那几块（对标 motty 的「一次呈现」）。
    fn present(&self) {
        let mut st = self.shared.state.lock().unwrap();
        let w = st.buf.width;
        let h = st.buf.height;
        if w == 0 || h == 0 {
            return;
        }
        let mut guard = self.inner.dib.lock().unwrap();
        let need_new = guard
            .as_ref()
            .map(|d| d.width != w as i32 || d.height != h as i32)
            .unwrap_or(true);
        // DIB 刚建好（远端换了分辨率）：整幅重画
        let mut full = false;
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
            full = true;
        }
        let dib = guard.as_mut().unwrap();
        // 出队这一批变化区域（已并进 DIB）：出队后不再重复画
        let dirty = std::mem::take(&mut st.dirty);
        let data = &st.buf.data;
        if full {
            let need = (w as usize) * (h as usize) * 4;
            unsafe {
                std::ptr::copy_nonoverlapping(data.as_ptr(), dib.bits.0, need.min(data.len()));
            }
        } else if !dirty.is_empty() {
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
        if full || !dirty.is_empty() {
            // 上屏耗时：贴图在主线程上做，太慢会直接把帧率压下来
            let t0 = std::time::Instant::now();
            self.blit(dib, &dirty, full);
            let ms = t0.elapsed().as_millis() as u64;
            self.inner
                .blit_ms
                .fetch_add(ms, std::sync::atomic::Ordering::Relaxed);
        }
        // 前几次上屏打一条日志：画面多大、脏块几个、客户区多大
        let n = self
            .inner
            .presents
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if n < 5 {
            log::info!(
                "原生视图上屏 #{n}：画面 {}x{} 脏块 {} 块 整幅={}",
                w,
                h,
                dirty.len(),
                full
            );
        }
        // 每 60 次打一条平均上屏耗时（诊断用）
        if (n + 1) % 60 == 0 {
            let total = self
                .inner
                .blit_ms
                .swap(0, std::sync::atomic::Ordering::Relaxed);
            log::info!("原生上屏耗时：最近 60 次平均 {:.1}ms", total as f64 / 60.0);
        }
    }

    /// 把画面贴到窗口客户区
    ///
    /// **总是整幅贴一次**，不逐块各贴各的：
    ///
    /// 逐块缩放会出「方块」——GDI 的 HALFTONE 抖动图案按**目标矩形**锚定，
    /// 每块各自缩放时图案相位不同，块边界就出现可见色差（实测整幅与分贴
    /// 相差 298 万个像素分量、最大差 254）。整幅一次贴就没有块、也没有接缝。
    ///
    /// 整幅重画为什么是对的：DIB 是**累积**的（每块变化都并进去），
    /// 它始终是当前完整画面，整幅贴出来不会缺块。
    ///
    /// 缩放模式按缩放比挑：
    /// - **接近 1:1**（远端分辨率就是画面区的物理像素，最常见）：
    ///   `COLORONCOLOR`，整幅约 0.02ms，没有抖动噪声；
    /// - **差得远**（需要明显缩放）：`HALFTONE`——GDI 里唯一的平滑缩放模式，
    ///   最近邻放大 1.2 倍会把文字变成马赛克。代价是整幅约 28ms，
    ///   所以根治办法是让远端按画面区大小渲染（见前端的分辨率策略）。
    fn blit(&self, dib: &Dib, _dirty: &[Rect], _full: bool) {
        let mut rect = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd.0, &mut rect);
        }
        let cw = (rect.right - rect.left).max(0) as i32;
        let ch = (rect.bottom - rect.top).max(0) as i32;
        if cw <= 0 || ch <= 0 || dib.width <= 0 || dib.height <= 0 {
            return;
        }
        let hdc = unsafe { GetDC(Some(self.hwnd.0)) };
        if hdc.is_invalid() {
            // 拿不到窗口 DC（窗口正在销毁等）：退回整幅重画，让 WM_PAINT 处理
            let _ = unsafe { InvalidateRect(Some(self.hwnd.0), None, false) };
            return;
        }
        // 缩放比：画面区物理像素 ÷ 远端分辨率
        let mode = stretch_mode(dib.width, dib.height, cw, ch);
        unsafe {
            SetStretchBltMode(hdc, mode);
            let _ = StretchDIBits(
                hdc,
                0,
                0,
                cw,
                ch,
                0,
                0,
                dib.width,
                dib.height,
                Some(dib.bits.0 as *const core::ffi::c_void),
                &dib.info,
                DIB_RGB_COLORS,
                SRCCOPY,
            );
            let _ = ReleaseDC(Some(self.hwnd.0), hdc);
        }
    }
}

/// 窗口类所属的模块句柄
///
/// `CreateWindowExW` 要按「类名 + 模块」找窗口类；模块传空时系统只去系统模块里找，
/// 自定义类根本找不到（建窗失败，原生渲染视图挂不上，画面只能退回画布兜底）。
///
/// `HINSTANCE` 内部是裸指针，不是 `Sync`，不能塞进静态变量——每次现取即可
/// （GetModuleHandleW 只是一次查表，开销可忽略）。
fn module_instance() -> HINSTANCE {
    unsafe {
        windows::Win32::System::LibraryLoader::GetModuleHandleW(PCWSTR::null())
            .map(|h| h.into())
            .unwrap_or_default()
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
            hInstance: module_instance().into(),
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
    // 子窗口盖住的正是画面矩形：子窗口内坐标（设备像素）→ 远端像素
    Some(geom.picture_to_remote(x as f64 / dpr, y as f64 / dpr))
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

/// 挑缩放模式
///
/// - **接近 1:1**（远端分辨率就是画面区的物理像素，最常见）：`COLORONCOLOR`。
///   不放大就不需要插值，整幅约 0.02ms，也没有抖动噪声。
/// - **差得远**（需要明显缩放）：`HALFTONE`——GDI 里唯一的平滑缩放模式，
///   最近邻放大 1.2 倍会把文字变成马赛克。代价是整幅约 28ms，
///   所以根治办法是让远端按画面区大小渲染（见前端的分辨率策略）。
///
/// 只看缩放比，不看内容：远近端尺寸的比例落在 ±2% 内就当作 1:1。
fn stretch_mode(dib_w: i32, dib_h: i32, cw: i32, ch: i32) -> STRETCH_BLT_MODE {
    if dib_w <= 0 || dib_h <= 0 || cw <= 0 || ch <= 0 {
        return HALFTONE;
    }
    let sx = cw as f64 / dib_w as f64;
    let sy = ch as f64 / dib_h as f64;
    if (sx - 1.0).abs() <= 0.02 && (sy - 1.0).abs() <= 0.02 {
        COLORONCOLOR
    } else {
        HALFTONE
    }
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
        let mode = stretch_mode(
            dib.width,
            dib.height,
            rect.right - rect.left,
            rect.bottom - rect.top,
        );
        unsafe {
            SetStretchBltMode(hdc, mode);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 完全一对一用最近邻() {
        assert_eq!(stretch_mode(1920, 1080, 1920, 1080), COLORONCOLOR);
    }

    #[test]
    fn 差在两成以内仍算一对一() {
        // ±2% 以内当作 1:1：最近邻没有抖动噪声，也最快
        assert_eq!(stretch_mode(1000, 1000, 1018, 982), COLORONCOLOR);
        assert_eq!(stretch_mode(1000, 1000, 982, 1018), COLORONCOLOR);
    }

    #[test]
    fn 差过两成改用半色调() {
        assert_eq!(stretch_mode(1000, 1000, 1030, 1000), HALFTONE);
        assert_eq!(stretch_mode(1000, 1000, 970, 1000), HALFTONE);
        // 明显放大/缩小都要平滑，否则文字变马赛克
        assert_eq!(stretch_mode(1280, 800, 1800, 982), HALFTONE);
        assert_eq!(stretch_mode(1920, 1080, 960, 540), HALFTONE);
    }

    #[test]
    fn 一个方向一对一另一个方向不算() {
        // 宽高比不一致时按整幅缩放，不能一边最近邻一边插值
        assert_eq!(stretch_mode(1000, 1000, 1000, 1200), HALFTONE);
    }

    #[test]
    fn 尺寸非法时退回半色调() {
        assert_eq!(stretch_mode(0, 0, 100, 100), HALFTONE);
        assert_eq!(stretch_mode(100, 100, 0, 0), HALFTONE);
    }
}

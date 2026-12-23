//! Windows 原生渲染：画面画在一个**独立的顶层弹窗**里（owner = 主窗口）。
//!
//! 画面缓冲放在 DIB section 里（内存 BGRA，与解码结果同序，直接整块拷），
//! 上屏时用 `StretchDIBits` 缩放到窗口客户区；需要明显缩放时先在 Rust 里
//! 多线程双线性缩到缓存 DIB 再 1:1 贴（GDI 的 HALFTONE 整幅约 28ms 太慢）。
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
use windows::Win32::Foundation::{HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, ClientToScreen, COLORONCOLOR, CreateBitmap,
    CreateDIBSection, DIB_RGB_COLORS, DeleteObject, EndPaint, GetDC, HALFTONE, HBITMAP, HDC,
    HGDIOBJ, InvalidateRect, PAINTSTRUCT, RGBQUAD, ReleaseDC, SRCCOPY, STRETCH_BLT_MODE,
    SetStretchBltMode, StretchDIBits,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::CF_HDROP;
use windows::Win32::UI::Shell::{DROPFILES, DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIconIndirect, CreateWindowExW, DefWindowProcW, DestroyCursor, DestroyWindow,
    GetClientRect, GetCursorPos, HCURSOR, HTCLIENT, HC_ACTION, ICONINFO, IDC_ARROW, LoadCursorW,
    MSLLHOOKSTRUCT, RegisterClassExW, SetCursor, SetWindowPos, SetWindowsHookExW, ShowWindow,
    SWP_NOACTIVATE, SWP_NOZORDER, SW_HIDE, SW_SHOWNOACTIVATE, WH_MOUSE_LL, WM_DROPFILES,
    WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEACTIVATE,
    WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_RBUTTONDOWN, WM_RBUTTONUP,
    WM_SETCURSOR, MA_NOACTIVATE, WNDCLASSEXW, WS_CLIPCHILDREN, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_POPUP,
};
use windows::core::{PCWSTR, w};

use crate::desktop::DesktopInput;

use super::scale::Sampler;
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
    /// 按给定像素尺寸建一张 BGRA DIB
    ///
    /// 尺寸用 i32（`BITMAPINFOHEADER` 本来就是 i32）：参数曾是 u16，调用方
    /// 把客户区宽高 `as u16` 截断后、缓冲切片却按未截断的尺寸构造——客户区
    /// 任一边超过 65535 时会越界写。这里统一校验尺寸并做 checked 乘法。
    fn create(hdc: HDC, width: i32, height: i32) -> Option<Self> {
        if width <= 0 || height <= 0 {
            return None;
        }
        let w = width;
        let h = height;
        let bytes = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                // 负高度 = 自上而下，与解码出来的行序一致
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                biSizeImage: bytes.min(u32::MAX as usize) as u32,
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
        for i in (3..bytes).step_by(4) {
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

/* ============================================================
 *  缩放画面：双线性缩到客户区大小的缓存 DIB
 *
 *  GDI 的 HALFTONE 整幅缩放要 ~28ms，每帧堵死 UI 线程；这里用 Rust
 *  双线性缩放（多线程按行拆，1~2ms），再 1:1 SRCCOPY 贴到窗口。
 * ============================================================ */

/// 缩放后的客户区画面缓存
///
/// DIB 按「只增不减」复用（不够时带余量扩容）：拖动窗口时客户区尺寸每帧
/// 都在变，每次都 `CreateDIBSection` 新建几 MB 的 DIB 再灌一遍 alpha 太贵。
/// 缩放结果只写每行前 `dst` 个像素，行跨度是这张 DIB 自己的宽度。
struct Scaled {
    dib: Dib,
    /// 源画面尺寸 → 客户区尺寸的采样表；尺寸变化时重建
    sampler: Option<super::scale::Sampler>,
}

/* ============================================================
 *  远端指针形状 → 系统光标
 *
 *  原生画面弹窗整块盖住画布，前端那条「远端形状 → canvas 的 CSS cursor」
 *  通路到不了画面区；加上窗口类没设类光标（`hCursor` 为 NULL）、窗口过程
 *  也不回 `WM_SETCURSOR`，鼠标进画面区时系统会**保留上一个窗口的形状**
 *  （实测：从「画质」按钮进来一直是手形，过一会才恢复）。
 *
 *  这里把 RDP 的指针形状帧接过来：解析 → 按画面缩放比缩放 → `CreateIconIndirect`
 *  做成 `HCURSOR`，由 `WM_SETCURSOR` 设上去。
 * ============================================================ */

/// 远端指针形状（已解析，尚未建成 `HCURSOR`）
///
/// `rgba` 是**直通（非预乘）alpha 的 RGBA**，自上而下逐行排列。
/// 客户端没开 `with_pointer_software_rendering`，协议栈按
/// `PointerBitmapTarget::Accelerated` 解码（`ironrdp-graphics/pointer.rs`：
/// 只有 Software 才预乘），所以 RGB 可以直接用，不必反预乘——Windows 的
/// 32 位光标 DIB 要的也正是直通 alpha。
#[derive(Debug, Clone, PartialEq, Eq)]
struct PointerShape {
    width: u16,
    height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
    rgba: Vec<u8>,
}

/// 远端指针形状帧：`[kind:u8][w:u16][h:u16][hx:u16][hy:u16][RGBA...]`（大端）
///
/// 返回 `(kind, 位图)`：kind 0 系统默认、1 隐藏时不带位图，只有 2 带。
fn parse_pointer(payload: &[u8]) -> Option<(u8, Option<PointerShape>)> {
    if payload.len() < 9 {
        return None;
    }
    let kind = payload[0];
    let width = u16::from_be_bytes([payload[1], payload[2]]);
    let height = u16::from_be_bytes([payload[3], payload[4]]);
    let hotspot_x = u16::from_be_bytes([payload[5], payload[6]]);
    let hotspot_y = u16::from_be_bytes([payload[7], payload[8]]);
    if kind != 2 {
        return Some((kind, None));
    }
    // 远端指针上限 384×384（MS-RDPBCGR）：超出的头只当中毒帧丢掉
    if width == 0 || height == 0 || width > 384 || height > 384 {
        return None;
    }
    let need = width as usize * height as usize * 4;
    if payload.len() < 9 + need {
        return None;
    }
    Some((
        kind,
        Some(PointerShape {
            width,
            height,
            hotspot_x,
            hotspot_y,
            rgba: payload[9..9 + need].to_vec(),
        }),
    ))
}

/// 按画面缩放比缩位图（最近邻），热点同比缩放
///
/// 1:1 是常态（远端按画面区的物理像素渲染），缩放比 1 时原样返回。
/// 适应窗口 / 切换缩放模式时不缩放，光标就会明显比画面里的东西大一圈小一圈。
fn scale_pointer(shape: &PointerShape, scale: f64) -> PointerShape {
    let scale = scale.clamp(0.25, 4.0);
    if (scale - 1.0).abs() <= 0.02 {
        return shape.clone();
    }
    let sw = shape.width as usize;
    let sh = shape.height as usize;
    let w = ((sw as f64 * scale).round() as usize).clamp(1, 384);
    let h = ((sh as f64 * scale).round() as usize).clamp(1, 384);
    let mut rgba = vec![0u8; w * h * 4];
    for y in 0..h {
        let sy = (y * sh / h).min(sh - 1);
        for x in 0..w {
            let sx = (x * sw / w).min(sw - 1);
            let si = (sy * sw + sx) * 4;
            let di = (y * w + x) * 4;
            rgba[di..di + 4].copy_from_slice(&shape.rgba[si..si + 4]);
        }
    }
    PointerShape {
        width: w as u16,
        height: h as u16,
        // 热点跟着缩放，且不许越界（越界的光标点下去会偏出去）
        hotspot_x: ((shape.hotspot_x as f64 * scale).round() as u16).min(w as u16 - 1),
        hotspot_y: ((shape.hotspot_y as f64 * scale).round() as u16).min(h as u16 - 1),
        rgba,
    }
}

/// 光标句柄：销毁要在换下来之后（见 `CursorState::want` 的 retired）
struct Cur(HCURSOR);
unsafe impl Send for Cur {}
unsafe impl Sync for Cur {}

impl Drop for Cur {
    fn drop(&mut self) {
        let _ = unsafe { DestroyCursor(self.0) };
    }
}

/// 此刻该用的光标
enum Want {
    /// 系统箭头（远端没给形状 / 说用默认）
    Arrow,
    /// 不显示（远端隐藏指针，画面里自己画了，或远端根本不出指针）
    Hidden,
    /// 远端自绘的形状
    Custom(HCURSOR),
}

/// 光标状态
///
/// 形状来自网络线程（`feed`），`HCURSOR` 只在 UI 线程建与用；
/// 两者共用一把锁：句柄被换掉时，不能让仍在 `SetCursor` 的那次拿到野句柄。
struct CursorState {
    /// 远端报告的 kind：0 系统默认 / 1 隐藏 / 2 位图
    kind: u8,
    /// kind=2 时的形状
    shape: Option<PointerShape>,
    /// 已建好的句柄（kind=2 且建成功时有）
    handle: Option<Cur>,
    /// 建句柄时用的缩放比
    scale: f64,
}

impl Default for CursorState {
    fn default() -> Self {
        Self {
            kind: 0,
            shape: None,
            handle: None,
            scale: 0.0,
        }
    }
}

impl CursorState {
    /// 记一份新形状（网络线程）；返回被换下来的旧句柄，由调用方在设好新光标后销毁
    fn feed(&mut self, payload: &[u8]) -> Option<Cur> {
        let (kind, shape) = parse_pointer(payload)?;
        // 形状没变就别重建：远端在指针经过同一类控件时会重复发同一张位图
        if self.kind == kind && self.shape == shape {
            return None;
        }
        self.kind = kind;
        self.shape = shape;
        // 归零 = 下次取用时重建（旧句柄在这里被换下来）
        self.scale = 0.0;
        self.handle.take()
    }

    /// 取此刻该用的光标（UI 线程）；缩放比变了就重建
    ///
    /// 被替换下来的旧句柄塞进 `retired` 而不是就地销毁：调用方要先把它
    /// `SetCursor` 换下去再销毁，否则销毁的可能是此刻正在显示的那个。
    fn want(&mut self, scale: f64, retired: &mut Vec<Cur>) -> Want {
        if self.kind != 2 {
            if let Some(old) = self.handle.take() {
                retired.push(old);
            }
            return if self.kind == 1 {
                Want::Hidden
            } else {
                Want::Arrow
            };
        }
        if self.handle.is_none() || (self.scale - scale).abs() > 0.001 {
            let built = self
                .shape
                .as_ref()
                .and_then(|s| build_cursor(&scale_pointer(s, scale)));
            if let Some(old) = self.handle.take() {
                retired.push(old);
            }
            self.handle = built.map(Cur);
            self.scale = scale;
        }
        match &self.handle {
            Some(Cur(h)) => Want::Custom(*h),
            None => Want::Arrow,
        }
    }
}

/// 把 RGBA 位图做成 Windows 光标
///
/// 图标/光标要**自下而上**的 DIB（`biHeight` 为正），远端给的是自上而下，
/// 这里逐行倒着填。掩码用 1bpp 单色位图：alpha=0 处置 1（透明）——32 位光标
/// 主要看 alpha，掩码只是不认 alpha 的路径（命中测试、老式取值）的兜底。
fn build_cursor(shape: &PointerShape) -> Option<HCURSOR> {
    let w = shape.width as i32;
    let h = shape.height as i32;
    if w <= 0 || h <= 0 {
        return None;
    }
    let (wu, hu) = (w as usize, h as usize);
    if shape.rgba.len() < wu * hu * 4 {
        return None;
    }
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            // 正高度 = 自下而上
            biHeight: h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [RGBQUAD::default(); 1],
    };
    let hdc = unsafe { GetDC(None) };
    if hdc.is_invalid() {
        return None;
    }
    let mut bits: *mut core::ffi::c_void = core::ptr::null_mut();
    let created = unsafe { CreateDIBSection(Some(hdc), &mut info, DIB_RGB_COLORS, &mut bits, None, 0) };
    unsafe {
        let _ = ReleaseDC(None, hdc);
    }
    let color = match created {
        Ok(bitmap) if !bits.is_null() => bitmap,
        _ => return None,
    };
    // 源：自上而下 RGBA；DIB：自下而上 BGRA
    let src = shape.rgba.as_slice();
    let dst = bits as *mut u8;
    for y in 0..hu {
        let dy = hu - 1 - y;
        for x in 0..wu {
            let si = (y * wu + x) * 4;
            let di = (dy * wu + x) * 4;
            unsafe {
                *dst.add(di) = src[si + 2];
                *dst.add(di + 1) = src[si + 1];
                *dst.add(di + 2) = src[si];
                *dst.add(di + 3) = src[si + 3];
            }
        }
    }
    // 掩码：1bpp，行按 WORD（2 字节）对齐——CreateBitmap 的要求
    let row = wu.div_ceil(16) * 2;
    let mut mask = vec![0u8; row * hu];
    for y in 0..hu {
        let dy = hu - 1 - y;
        for x in 0..wu {
            if src[(y * wu + x) * 4 + 3] == 0 {
                mask[dy * row + x / 8] |= 0x80 >> (x % 8);
            }
        }
    }
    let mask_bitmap =
        unsafe { CreateBitmap(w, h, 1, 1, Some(mask.as_ptr() as *const core::ffi::c_void)) };
    let icon_info = ICONINFO {
        fIcon: false.into(),
        xHotspot: shape.hotspot_x as u32,
        yHotspot: shape.hotspot_y as u32,
        hbmMask: mask_bitmap,
        hbmColor: color,
    };
    let icon = unsafe { CreateIconIndirect(&icon_info) };
    // 光标对象已经把两张位图拷走了，这两份可以立刻释放
    unsafe {
        let _ = DeleteObject(HGDIOBJ::from(mask_bitmap));
        let _ = DeleteObject(HGDIOBJ::from(color));
    }
    // `HICON` 与 `HCURSOR` 都是句柄，只换类型
    icon.ok().map(|i| HCURSOR(i.0))
}

/// 画面缩放比（画面区物理像素 ÷ 远端像素）
fn picture_scale(inner: &Arc<Inner>) -> f64 {
    let geom = *inner.shared.geom.lock().unwrap();
    let (_, _, pw, ph) = geom.picture();
    let (rw, rh) = geom.remote;
    let dpr = if geom.dpr > 0.0 { geom.dpr } else { 1.0 };
    if rw == 0 || rh == 0 || pw <= 0.0 || ph <= 0.0 {
        return dpr;
    }
    (pw * dpr / rw as f64).min(ph * dpr / rh as f64).clamp(0.25, 4.0)
}

/// 光标此刻是否落在这块画面上
fn cursor_inside(inner: &Arc<Inner>) -> bool {
    let rect = *inner.rect.lock().unwrap();
    if rect.2 <= 0 || rect.3 <= 0 {
        return false;
    }
    let mut pt = POINT::default();
    if unsafe { GetCursorPos(&mut pt) }.is_err() {
        return false;
    }
    pt.x >= rect.0 && pt.x < rect.0 + rect.2 && pt.y >= rect.1 && pt.y < rect.1 + rect.3
}

/// 真的把系统光标设成 `want`
///
/// 注意 `SetCursor` 的返回值是「换下来的旧句柄」，不是设上去的那个，用不上。
fn set_system_cursor(want: &Want) {
    let target = unsafe {
        match want {
            // 类里没设 `hCursor`（NULL），必须自己设：不设的话系统保留
            // 上一个窗口的形状（「鼠标过一会才正常」就是这么来的）
            Want::Arrow => LoadCursorW(None, IDC_ARROW).ok(),
            Want::Hidden => None,
            Want::Custom(handle) => Some(*handle),
        }
    };
    unsafe {
        let _ = SetCursor(target);
    }
}

/// 重设光标（UI 线程）
///
/// `set_now=false` 时只更新状态、不碰系统光标：`SetCursor` 是**线程级**状态，
/// 弹窗与 webview 同属 UI 线程，光标不在画面上时调它会把 webview 上的形状
/// 一起改掉，要等下一次鼠标移动才恢复。
fn refresh_cursor(inner: &Arc<Inner>, set_now: bool) {
    let set = set_now && cursor_inside(inner);
    let scale = picture_scale(inner);
    let mut retired = Vec::new();
    // 锁要一直拿到 `SetCursor` 之后：句柄的所有权在这把锁里，
    // 中途放开可能被网络线程换掉，`SetCursor` 就用到已销毁的句柄
    let mut st = inner.cursor.lock().unwrap();
    let want = st.want(scale, &mut retired);
    if set {
        set_system_cursor(&want);
    }
    drop(st);
    // 新的已经设上去了（这次不设说明光标不在这块画面上），现在才销毁旧的
    drop(retired);
}

/* ============================================================
 *  拖入文件 → 本机剪贴板 → 远端可粘贴
 *
 *  RDP 本身不传 OLE 拖放数据（鼠标事件里没有文件），所以 mstsc 也做不到
 *  「把本地文件拖进远端窗口」。但画面弹窗是**本机**窗口（WS_POPUP），
 *  拖放这一侧我们自己接：把拖入的文件写进本机剪贴板（CF_HDROP）。
 *
 *  之后的事交给已有的 CLIPRDR 通路：ironrdp 的 Windows 后端监听着
 *  `WM_CLIPBOARDUPDATE`，发现剪贴板里有文件就会把文件列表通告给远端，
 *  远端按 Ctrl+V 时再向本机逐段取内容。于是「拖进来 → 远端粘贴即得」。
 *
 *  前提：该主机开了「共享剪贴板」（握手参数，决定建不建 CLIPRDR 通道）。
 * ============================================================ */

/// 取出这次拖放带进来的文件路径
fn dropped_paths(hdrop: HDROP) -> Vec<std::path::PathBuf> {
    let count = unsafe { DragQueryFileW(hdrop, u32::MAX, None) };
    if count == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count {
        // 第一次调用问长度，第二次带缓冲区取内容
        let len = unsafe { DragQueryFileW(hdrop, i, None) };
        if len == 0 {
            continue;
        }
        let mut buf = vec![0u16; len as usize + 1];
        let got = unsafe { DragQueryFileW(hdrop, i, Some(&mut buf)) };
        if got == 0 {
            continue;
        }
        buf.truncate(got as usize);
        let s = String::from_utf16_lossy(&buf);
        if !s.is_empty() {
            out.push(std::path::PathBuf::from(s));
        }
    }
    out
}

/// 构造 CF_HDROP 的字节：`DROPFILES` 头 + UTF-16 路径列表
///
/// Windows 收不认这个结构就完全没有拖放，所以单独拆出来直接测格式：
/// - 头的 `pFiles` 是路径列表相对结构起点的偏移（= `sizeof(DROPFILES)`）；
/// - `fWide` 为真表示路径是 UTF-16；
/// - 路径列表每个路径以一个 NUL 结束，整体再以一个 NUL 收尾（双 NUL）。
fn build_dropfiles_blob(paths: &[std::path::PathBuf]) -> Vec<u8> {
    use std::os::windows::ffi::OsStrExt;

    let mut blob: Vec<u8> = Vec::new();
    for p in paths {
        let mut units: Vec<u16> = p.as_os_str().encode_wide().collect();
        units.push(0);
        for u in units {
            blob.extend_from_slice(&u.to_le_bytes());
        }
    }
    // 整体结束的双 NUL
    blob.extend_from_slice(&[0, 0]);
    blob
}

/// 把文件列表写进本机剪贴板（CF_HDROP）
///
/// 写完剪贴板内容变了，ironrdp 的 Windows 剪贴板后端会收到
/// `WM_CLIPBOARDUPDATE`，把文件列表通告给远端。
fn set_clipboard_file_list(paths: &[std::path::PathBuf]) -> bool {
    let blob = build_dropfiles_blob(paths);
    let header_size = std::mem::size_of::<DROPFILES>();
    let total = header_size + blob.len();

    unsafe {
        if OpenClipboard(None).is_err() {
            return false;
        }
        let _ = EmptyClipboard();
        let Ok(hglobal) = GlobalAlloc(GMEM_MOVEABLE, total) else {
            let _ = CloseClipboard();
            return false;
        };
        let ptr = GlobalLock(hglobal);
        if ptr.is_null() {
            let _ = CloseClipboard();
            return false;
        }
        let dst = ptr as *mut u8;
        let header = DROPFILES {
            // 文件列表相对本结构起点的偏移
            pFiles: header_size as u32,
            pt: POINT::default(),
            fNC: false.into(),
            // 路径是 Unicode
            fWide: true.into(),
        };
        std::ptr::copy_nonoverlapping(
            &header as *const DROPFILES as *const u8,
            dst,
            header_size,
        );
        std::ptr::copy_nonoverlapping(blob.as_ptr(), dst.add(header_size), blob.len());
        let _ = GlobalUnlock(hglobal);
        // 所有权交给系统：成功之后不能再 GlobalFree
        let ok = SetClipboardData(CF_HDROP.0 as u32, Some(HANDLE(hglobal.0))).is_ok();
        let _ = CloseClipboard();
        ok
    }
}

/// 处理一次文件拖放：写剪贴板 + 通知前端
fn handle_file_drop(hdrop: HDROP) {    let paths = dropped_paths(hdrop);
    unsafe {
        DragFinish(hdrop);
    }
    if paths.is_empty() {
        return;
    }
    publish_dropped_files(paths);
}

/// 把拖入的文件放进本机剪贴板并通知前端
///
/// 与 `WM_DROPFILES` 的处理分开，是为了能单独测「写剪贴板」这一步
/// （`WM_DROPFILES` 只能由 OLE 拖放机制投递，脚本用 `PostMessage` 模拟不了：
/// USER32 会拦下这类消息）。
fn publish_dropped_files(paths: Vec<std::path::PathBuf>) {
    let names: Vec<String> = paths
        .iter()
        .map(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| p.to_string_lossy().to_string())
        })
        .collect();
    if !set_clipboard_file_list(&paths) {
        log::warn!("拖入的文件没能写进本机剪贴板：{}", names.join("、"));
        return;
    }
    log::info!(
        "拖入 {} 个文件，已放进本机剪贴板（远端按 Ctrl+V 即可取到）：{}",
        names.len(),
        names.join("、")
    );
    crate::desktop::clipboard::notify_local_files_dropped(names);
}

/// 窗口过程要用的状态
struct Inner {    shared: Arc<Shared>,
    dib: Mutex<Option<Dib>>,
    /// 缩放后的客户区画面缓存（需要缩放时才建）
    scaled: Mutex<Option<Scaled>>,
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
    /// 远端指针形状与已建好的光标
    cursor: Mutex<CursorState>,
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
            // 矩形也要归零：藏起来的窗口不该再被「滚轮命中了哪块画面」
            // 「光标在不在画面上」这些判据认出来（它们只按矩形判断）。
            *self.rect.lock().unwrap() = (0, 0, 0, 0);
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
            scaled: Mutex::new(None),
            buttons: Mutex::new(0),
            rect: Mutex::new((0, 0, 0, 0)),
            presents: std::sync::atomic::AtomicUsize::new(0),
            blit_ms: std::sync::atomic::AtomicU64::new(0),
            cursor: Mutex::new(CursorState::default()),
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
        // 接受文件拖放：RDP 不传 OLE 拖放数据，但画面弹窗是**本机**窗口，
        // 这一侧我们自己接（拖入的文件写进本机剪贴板，远端 Ctrl+V 即得）
        unsafe {
            DragAcceptFiles(hwnd, true);
        }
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

    /// 远端指针形状变了（任意线程）
    ///
    /// 形状要**立刻**生效：光标就压在画面上，等下一次鼠标移动才换会有一段
    /// 明显的「错光标」。`SetCursor` 只能在窗口所在线程调，所以切到主线程设。
    /// 光标不在这块画面上时只更新状态（见 `refresh_cursor` 的说明）。
    pub fn set_pointer(&self, payload: &[u8]) {
        // 换下来的旧句柄先扣着：等新的设上去之后再销毁
        let retired = self.inner.cursor.lock().unwrap().feed(payload);
        let inner = self.inner.clone();
        let _ = self.app.run_on_main_thread(move || {
            refresh_cursor(&inner, true);
            drop(retired);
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

    /// 把最新一帧搬进 DIB，并把变化画到窗口上（UI 线程）
    ///
    /// 源 DIB 是**累积**的（每块变化都并进去），上屏始终贴完整一幅，不会缺块。
    /// 这里只在「拷贝脏块进 DIB」期间持有画面状态锁，贴图放到锁外——否则
    /// 一次整幅贴图会把帧转发任务一起堵住，下一批变化进来更晚，画面更卡。
    fn present(&self) {
        let (w, h, dirty_count, full) = {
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
                let created = Dib::create(hdc, i32::from(w), i32::from(h));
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
                    // u32 相加：u16 的 x + w 越界时 debug 会 panic、release 回绕
                    if r.is_empty()
                        || r.x as u32 + r.w as u32 > w as u32
                        || r.y as u32 + r.h as u32 > h as u32
                    {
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
            (w, h, dirty.len(), full)
        };
        if full || dirty_count > 0 {
            // 上屏耗时：贴图在主线程上做，太慢会直接把帧率压下来
            let t0 = std::time::Instant::now();
            self.blit();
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
                dirty_count,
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
    /// 缩放走两条路：
    /// - **接近 1:1**（远端分辨率就是画面区的物理像素，最常见）：
    ///   `COLORONCOLOR` 整幅贴，约 0.02ms，没有抖动噪声；
    /// - **需要明显缩放**：不用 GDI 的 `HALFTONE`（整幅约 28ms，每帧把 UI
    ///   线程占住近 30ms，画面明显卡顿），改为 Rust 双线性缩放到客户区大小
    ///   的缓存 DIB（多线程，1~2ms），再 1:1 `SRCCOPY` 贴上去。
    fn blit(&self) {
        let mut rect = RECT::default();
        unsafe {
            let _ = GetClientRect(self.hwnd.0, &mut rect);
        }
        let cw = (rect.right - rect.left).max(0);
        let ch = (rect.bottom - rect.top).max(0);
        if cw <= 0 || ch <= 0 {
            return;
        }
        let hdc = unsafe { GetDC(Some(self.hwnd.0)) };
        if hdc.is_invalid() {
            // 拿不到窗口 DC（窗口正在销毁等）：退回整幅重画，让 WM_PAINT 处理
            let _ = unsafe { InvalidateRect(Some(self.hwnd.0), None, false) };
            return;
        }
        let dib_guard = self.inner.dib.lock().unwrap();
        let Some(dib) = dib_guard.as_ref() else {
            unsafe {
                let _ = ReleaseDC(Some(self.hwnd.0), hdc);
            }
            return;
        };
        if dib.width <= 0 || dib.height <= 0 {
            unsafe {
                let _ = ReleaseDC(Some(self.hwnd.0), hdc);
            }
            return;
        }
        // 缩放比：画面区物理像素 ÷ 远端分辨率
        let mode = stretch_mode(dib.width, dib.height, cw, ch);
        if mode == COLORONCOLOR {
            unsafe {
                SetStretchBltMode(hdc, COLORONCOLOR);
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
            return;
        }
        // 需要缩放：双线性缩到客户区大小的缓存 DIB，贴图退化成 1:1 SRCCOPY
        if !blit_scaled(&self.inner, hdc, dib, cw, ch) {
            // 缓存 DIB 建不出来：退回 GDI 平滑缩放，画面至少是对的
            unsafe {
                SetStretchBltMode(hdc, HALFTONE);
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
            }
        }
        unsafe {
            let _ = ReleaseDC(Some(self.hwnd.0), hdc);
        }
    }
}

/// 把 `dib` 双线性缩到客户区大小的缓存 DIB，再 1:1 贴到窗口
///
/// 缓存 DIB 只增不减（不够时按 25% 余量扩容）：拖动窗口时客户区每帧都在变，
/// 每次重建几 MB 的 DIB 太贵；缩放采样表随尺寸变化重建，尺寸不变时跨帧复用。
/// 返回 false 表示缓存建不出来（调用方退回 GDI 平滑缩放）。
///
/// 调用方持有 `dib` 的锁（保证源缓冲稳定）；本函数锁 `scaled`，锁序固定为
/// dib → scaled。
fn blit_scaled(inner: &Arc<Inner>, hdc: HDC, dib: &Dib, cw: i32, ch: i32) -> bool {
    if cw <= 0 || ch <= 0 || dib.width <= 0 || dib.height <= 0 {
        return false;
    }
    let mut guard = inner.scaled.lock().unwrap();
    let grow = guard
        .as_ref()
        .map(|s| s.dib.width < cw || s.dib.height < ch)
        .unwrap_or(true);
    if grow {
        let (old_w, old_h) = guard
            .as_ref()
            .map(|s| (s.dib.width, s.dib.height))
            .unwrap_or((0, 0));
        // 需要变大的方向多留 25% 余量，往外拖窗口时不用每帧重建
        let cap_w = if cw > old_w { cw.max(old_w + old_w / 4) } else { old_w };
        let cap_h = if ch > old_h {
            ch.max(old_h + old_h / 4)
        } else {
            old_h
        };
        *guard = Dib::create(hdc, cap_w, cap_h).map(|dib| Scaled { dib, sampler: None });
    }
    let Some(scaled) = guard.as_mut() else {
        return false;
    };
    let (sw, sh) = (dib.width as usize, dib.height as usize);
    let (dw, dh) = (cw as usize, ch as usize);
    let stale = scaled
        .sampler
        .as_ref()
        .map(|s| !s.matches(sw, sh, dw, dh))
        .unwrap_or(true);
    if stale {
        scaled.sampler = Sampler::new(sw, sh, dw, dh);
    }
    let Some(sampler) = scaled.sampler.as_ref() else {
        return false;
    };
    let src_len = sw * sh * 4;
    let stride = scaled.dib.width as usize;
    let dst_len = stride * scaled.dib.height as usize * 4;
    // 裸指针指向有效的 DIB 内存：源 DIB 由调用方持有，缓存 DIB 由本函数的锁保护
    let src = unsafe { std::slice::from_raw_parts(dib.bits.0, src_len) };
    let dst = unsafe { std::slice::from_raw_parts_mut(scaled.dib.bits.0, dst_len) };
    sampler.apply_with_stride(src, dst, stride);
    unsafe {
        SetStretchBltMode(hdc, COLORONCOLOR);
        let _ = StretchDIBits(
            hdc,
            0,
            0,
            cw,
            ch,
            0,
            0,
            cw,
            ch,
            Some(scaled.dib.bits.0 as *const core::ffi::c_void),
            &scaled.dib.info,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
    }
    true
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
            // 类光标留空：光标由窗口过程在 `WM_SETCURSOR` 里按远端的指针形状设。
            // 设成 IDC_ARROW 会让自定义形状（远端给的工字/手形/缩放箭头）失效。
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
/// 窗口过程
///
/// **panic 不能跨出这个函数**：它是 `extern "system"`，panic 越过 FFI 边界会
/// 直接终止整个进程（退出码 0xc000041d），连带把用户所有会话一起带走。
/// 这里用 `catch_unwind` 兜住：窗口过程里出错，最多这一次消息不处理。
unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        unsafe { window_proc_inner(hwnd, msg, wparam, lparam) }
    })) {
        Ok(result) => result,
        Err(_) => {
            log::error!("窗口过程处理消息 0x{msg:X} 时出错，已拦下（否则整个应用会被拖死）");
            LRESULT(0)
        }
    }
}

unsafe extern "system" fn window_proc_inner(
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
        WM_DROPFILES => {
            // 文件拖进画面：写进本机剪贴板，远端按 Ctrl+V 即可取到
            handle_file_drop(HDROP(lparam.0 as *mut core::ffi::c_void));
            LRESULT(0)
        }
        WM_SETCURSOR => {
            // 光标进入画面区：这个窗口必须自己设光标。
            // 窗口类没设类光标（`hCursor` 是 NULL），不回这一条的话系统会
            // 保留上一个窗口的形状——从手形按钮进来，画面区就一直是指针手形，
            // 「鼠标过一会才正常」正是这么来的。
            let hit = (lparam.0 & 0xffff) as u32;
            if hit == HTCLIENT {
                refresh_cursor(&inner, true);
                // 返回 TRUE 表示「已处理」：不返回的话系统会按类光标
                // （NULL）再处理一遍，等于白设
                LRESULT(1)
            } else {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
        WM_MOUSEMOVE => {
            send_pointer(&inner, lparam);
            LRESULT(0)
        }
        // 鼠标点进远端画面时不要让这个弹窗抢走激活/焦点：
        // 一旦它成为前台窗口，键盘事件就落到它的窗口过程上，WebView 收不到
        // 按键，表现为「点了远端画面后键盘不生效」。WS_EX_NOACTIVATE 在
        // Windows 11 上仍可能被点击激活，这里显式回 MA_NOACTIVATE 兜底。
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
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
    let cw = (rect.right - rect.left).max(0);
    let ch = (rect.bottom - rect.top).max(0);
    let dib_guard = inner.dib.lock().unwrap();
    if let Some(dib) = dib_guard.as_ref() {
        let mode = stretch_mode(dib.width, dib.height, cw, ch);
        if mode == COLORONCOLOR {
            // 1:1：直接整幅贴源 DIB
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
            }
        } else if !blit_scaled(inner, hdc, dib, cw, ch) {
            // 缩放缓存建不出来（或拖拽中尺寸每帧在变）：退回 GDI 平滑缩放。
            // 命中缩放缓存与重建缓存都在 blit_scaled 里：拖动窗口时每次
            // WM_PAINT 都是新尺寸，直接走 HALFTONE 会每帧卡 28ms。
            unsafe {
                SetStretchBltMode(hdc, HALFTONE);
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
            }
        }
    }
    drop(dib_guard);
    unsafe {
        let _ = EndPaint(hwnd, &ps);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::ffi::OsStrExt;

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

    /* ---------- 拖放：CF_HDROP 格式 ---------- */

    #[test]
    fn 拖放数据是双nul结尾的utf16路径列表() {
        let paths = vec![
            std::path::PathBuf::from(r"C:\a.txt"),
            std::path::PathBuf::from(r"C:\dir\b.bin"),
        ];
        let blob = build_dropfiles_blob(&paths);
        // 路径部分：每个路径 UTF-16LE + NUL，整体再一个 NUL
        let mut expected: Vec<u8> = Vec::new();
        for p in &paths {
            let mut units: Vec<u16> = p
                .as_os_str()
                .encode_wide()
                .collect();
            units.push(0);
            for u in units {
                expected.extend_from_slice(&u.to_le_bytes());
            }
        }
        expected.extend_from_slice(&[0, 0]);
        assert_eq!(blob, expected);
        // 末尾必须是双 NUL（整体结束标记）
        assert_eq!(&blob[blob.len() - 2..], &[0, 0]);
    }

    #[test]
    fn 拖放路径按_utf16_解码能还原() {
        let paths = vec![std::path::PathBuf::from(r"C:\资料\报告.docx")];
        let blob = build_dropfiles_blob(&paths);
        // 去掉整体结束的双 NUL 与路径自己的 NUL，按 UTF-16 读回来
        let units: Vec<u16> = blob[..blob.len() - 2]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let text = String::from_utf16_lossy(&units);
        assert_eq!(text.trim_end_matches('\0'), r"C:\资料\报告.docx");
    }

    #[test]
    fn 拖放数据头指向路径列表起点() {
        // 头长 20 字节（DWORD + POINT + 2×BOOL），路径列表紧跟其后
        assert_eq!(
            std::mem::size_of::<DROPFILES>(),
            20,
            "DROPFILES 结构大小变了，偏移算法要跟着改"
        );
        let path = std::path::PathBuf::from("x");
        let blob = build_dropfiles_blob(&[path]);
        // blob 只是路径列表部分：路径字节 + 路径自己的 NUL + 整体结束的双 NUL
        assert_eq!(blob.len(), 2 + 2 + 2);
    }

    /// 真调系统：写进剪贴板的文件列表必须能被 Windows 读回来
    ///
    /// 这是整条拖放链路最容易出错的地方——格式不对时 Windows 静默拒绝，
    /// 剪贴板里什么都没有，远端永远拿不到文件。
    #[test]
    fn 写进剪贴板的文件列表能被读回() {
        use windows::Win32::System::DataExchange::GetClipboardData;
        use windows::Win32::System::Ole::CF_HDROP;
        use windows::Win32::UI::Shell::DragQueryFileW;

        let path = std::path::PathBuf::from(r"C:\rhost-drop-test\样本.txt");
        let ok = set_clipboard_file_list(&[path.clone()]);
        assert!(ok, "写剪贴板应当成功");

        // 读回：CF_HDROP 的内容里应当能取到同一个路径
        unsafe {
            assert!(
                OpenClipboard(None).is_ok(),
                "打开剪贴板应当成功（可能被别的进程占着，稍后重试）"
            );
            let h = GetClipboardData(CF_HDROP.0 as u32).expect("剪贴板里应有 CF_HDROP");
            let hdrop = windows::Win32::UI::Shell::HDROP(h.0);
            assert!(h.0 != std::ptr::null_mut(), "剪贴板里应有 CF_HDROP");
            let count = DragQueryFileW(hdrop, u32::MAX, None);
            assert_eq!(count, 1, "应有 1 个文件");
            let len = DragQueryFileW(hdrop, 0, None);
            let mut buf = vec![0u16; len as usize + 1];
            let got = DragQueryFileW(hdrop, 0, Some(&mut buf));
            buf.truncate(got as usize);
            let text = String::from_utf16_lossy(&buf);
            let _ = CloseClipboard();
            assert_eq!(text, path.to_string_lossy());
        }
    }

    /* ---------- 远端指针形状 ---------- */

    /// 造一帧指针形状（与 `rdp.rs` 的 `pointer_payload_header` 同格式）
    fn pointer_frame(kind: u8, w: u16, h: u16, hx: u16, hy: u16, rgba: &[u8]) -> Vec<u8> {
        let mut out = vec![kind];
        out.extend_from_slice(&w.to_be_bytes());
        out.extend_from_slice(&h.to_be_bytes());
        out.extend_from_slice(&hx.to_be_bytes());
        out.extend_from_slice(&hy.to_be_bytes());
        out.extend_from_slice(rgba);
        out
    }

    fn shape_of(w: u16, h: u16, hx: u16, hy: u16, rgba: &[u8]) -> PointerShape {
        PointerShape {
            width: w,
            height: h,
            hotspot_x: hx,
            hotspot_y: hy,
            rgba: rgba.to_vec(),
        }
    }

    #[test]
    fn 指针帧按大端解出形状与热点() {
        let rgba = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let frame = pointer_frame(2, 2, 1, 1, 0, &rgba);
        let (kind, shape) = parse_pointer(&frame).expect("帧应解析成功");
        assert_eq!(kind, 2);
        let shape = shape.expect("kind=2 应带位图");
        assert_eq!((shape.width, shape.height), (2, 1));
        assert_eq!((shape.hotspot_x, shape.hotspot_y), (1, 0));
        assert_eq!(shape.rgba, rgba);
    }

    #[test]
    fn 系统默认与隐藏不带位图() {
        for kind in [0u8, 1] {
            let frame = pointer_frame(kind, 0, 0, 0, 0, &[]);
            let (got, shape) = parse_pointer(&frame).expect("帧应解析成功");
            assert_eq!(got, kind);
            assert!(shape.is_none());
        }
    }

    #[test]
    fn 长度不足或尺寸离谱的帧丢掉() {
        // 位图不够长
        assert!(parse_pointer(&pointer_frame(2, 4, 4, 0, 0, &[0; 8])).is_none());
        // 超过远端上限 384×384
        let big = vec![0u8; 400 * 4];
        assert!(parse_pointer(&pointer_frame(2, 400, 1, 0, 0, &big)).is_none());
        // 头都不完整
        assert!(parse_pointer(&[2, 0, 1]).is_none());
    }

    #[test]
    fn 缩放比为一保持原样() {
        let shape = shape_of(2, 2, 1, 1, &[9; 16]);
        assert_eq!(scale_pointer(&shape, 1.0), shape);
        // 差在 2% 以内也算 1:1（跟着画面轻微缩放不该重建光标）
        assert_eq!(scale_pointer(&shape, 1.01), shape);
    }

    #[test]
    fn 缩放位图并同步热点() {
        // 4×4 缩到一半：2×2，热点 (2,2) → (1,1)
        let mut rgba = Vec::new();
        for i in 0..16u8 {
            rgba.extend_from_slice(&[i, i, i, 255]);
        }
        let shape = shape_of(4, 4, 2, 2, &rgba);
        let small = scale_pointer(&shape, 0.5);
        assert_eq!((small.width, small.height), (2, 2));
        assert_eq!((small.hotspot_x, small.hotspot_y), (1, 1));
        assert_eq!(small.rgba.len(), 2 * 2 * 4);
        // 左上角取到原图左上角那一格
        assert_eq!(small.rgba[0..4], [0, 0, 0, 255]);
    }

    #[test]
    fn 缩小后热点不越界() {
        let shape = shape_of(4, 4, 3, 3, &[255; 64]);
        let small = scale_pointer(&shape, 0.25); // 1×1
        assert_eq!((small.width, small.height), (1, 1));
        assert_eq!((small.hotspot_x, small.hotspot_y), (0, 0));
    }

    #[test]
    fn 重复的指针帧不重建光标() {
        let mut st = CursorState::default();
        let frame = pointer_frame(2, 1, 1, 0, 0, &[0, 0, 0, 0]);
        assert!(st.feed(&frame).is_none());
        assert_eq!(st.kind, 2);
        // 同一张位图再来一次：不该把已有句柄换下来
        assert!(st.feed(&frame).is_none());
    }

    #[test]
    fn 隐藏与默认都不碰自定义句柄() {
        let mut st = CursorState::default();
        st.feed(&pointer_frame(1, 0, 0, 0, 0, &[]));
        let mut retired = Vec::new();
        assert!(matches!(st.want(1.0, &mut retired), Want::Hidden));
        assert!(retired.is_empty());
        st.feed(&pointer_frame(0, 0, 0, 0, 0, &[]));
        assert!(matches!(st.want(1.0, &mut retired), Want::Arrow));
        assert!(retired.is_empty());
    }
}

//! RDP 后端：基于 `ironrdp-client` 的可嵌入 RDP 客户端引擎。
//!
//! `ironrdp-client` 是 library-only、winit 无关的：它自己拨号、自己跑协议，
//! 把结果以 `RdpOutputEvent` 抛到输出通道，我们把它翻译成 Rhost 的画面帧；
//! 键鼠事件则从另一头灌回去。
//!
//! 画面：`DesktopUpdate` 事件带的是「变化区域 + 该区域的像素」（0x00RRGGBB），
//! 与 Rhost 的脏矩形模型一一对应；像素转成 RGBA（前端画布按 RGBA 贴图）。
//!
//! 输入：指针与滚轮走 fast-path 鼠标事件；可打印字符走 fast-path 的 Unicode
//! 键盘事件（不需要扫描码表），功能键走扫描码。

use std::sync::Arc;
use std::time::{Duration, Instant};

use ironrdp_client::config::{ConfigBuilder, Destination};
use ironrdp_egfx::decode::{DecodedFrame, DecoderError, DecoderResult, H264Decoder, Yuv420Frame};
use ironrdp_client::output_channel::output_channel;
use ironrdp_client::rdp::{RdpClient, RdpInputEvent, RdpOutputEvent};
use ironrdp_pdu::geometry::Rectangle;
use ironrdp_pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};
use ironrdp_pdu::input::mouse::{MousePdu, PointerFlags};
use smallvec::SmallVec;
use tokio::sync::Mutex;

use crate::desktop::connect_trace::ConnectTrace;
use crate::desktop::{
    keysym, DesktopFrame, DesktopInfo, DesktopInput, DesktopSession, DesktopSnapshot, Rect,
};

/// RDP 连接选项（对标 motty 的「画质与带宽」类设置）
#[derive(Debug, Clone, Copy)]
pub struct RdpOptions {
    /// 颜色深度：32 / 16 / 8 位
    pub color_depth: u32,
    /// 是否开启有损压缩（画质与带宽的取舍）
    pub lossy_compression: bool,
    /// 远端会话的显示缩放（DPI 百分比）：100 = 跟远端默认 DPI 一致，
    /// 200 = 与本机 Retina 屏的物理大小一致
    ///
    /// 这是握手里的 `desktopScaleFactor`（DPI），不是 `deviceScaleFactor`
    /// （显示器物理像素密度）：后者协议栈只接受 100/140/180，传 200 会让
    /// 整条连接直接失败。
    pub desktop_scale_factor: u32,
    /// 剪贴板同步：与远端共享剪贴板（CLIPRDR 通道）
    pub clipboard: bool,
    /// 远端桌面宽度（物理像素）：按本机窗口实际尺寸请求，服务端 1:1 输出，不缩放
    pub desktop_width: u16,
    /// 远端桌面高度（物理像素）
    pub desktop_height: u16,
}

impl Default for RdpOptions {
    fn default() -> Self {
        Self {
            color_depth: 32,
            lossy_compression: false,
            desktop_scale_factor: 100,
            clipboard: false,
            desktop_width: 1280,
            desktop_height: 800,
        }
    }
}

/// RDP 会话
pub struct RdpSession {
    info: DesktopInfo,
    frame: Arc<Mutex<DesktopFrame>>,
    /// 输入发送端（键鼠事件灌回协议栈）：剪贴板通道不被服务端支持时会降级重连，
    /// 重连后发送端会换，故放在槽里由事件循环更新
    input: Arc<std::sync::Mutex<Option<ironrdp_client::rdp::RdpInputSender>>>,
    /// 上一次鼠标按键状态（RFB 口径的掩码）：用来把「当前按住哪些键」翻译成
    /// RDP fast-path 需要的「按下/抬起」沿。少了这个沿，服务端识别不出单击与双击
    buttons: Arc<std::sync::Mutex<u8>>,
    /// Shift 当前是否按着：按字符发键时用来判断要不要补一个 Shift
    shift: Arc<std::sync::Mutex<bool>>,
    /// 应用句柄：剪贴板桥只能在**主线程**上创建/轮询/析构，命令层拿不到主线程。
    /// 独立测试里没有应用上下文（None），此时不启用剪贴板共享
    app: Option<tauri::AppHandle>,
    /// 这台主机能否在**当前会话内**改远端桌面尺寸（display control 通道）
    ///
    /// 第一次改分辨率时协议栈会试一次会话内改尺寸；服务端不支持就退回整条
    /// 重连（协议栈的 `DisplayResizeFallback` 事件会告诉我们）。记住了之后
    /// 后续改尺寸直接走「断开重连」，不再每次都白等 3 秒超时。
    inplace_resize: Arc<std::sync::atomic::AtomicBool>,
    /// 断开重连时要用的新尺寸（`None` = 不是换尺寸的重连）
    ///
    /// 与会话主循环共享：会话结束后主循环取走它，按新尺寸重建连接。
    pending_size: Arc<std::sync::Mutex<Option<(u16, u16)>>>,
}

impl RdpSession {
    /// 建立 RDP 会话并返回句柄
    ///
    /// `host`/`port` 是目标地址，`username`/`password` 是 Windows 账号凭据。
    #[allow(clippy::too_many_arguments)]
    pub async fn connect(
        app: Option<tauri::AppHandle>,
        host: &str,
        port: u16,
        username: &str,
        password: &str,
        opts: RdpOptions,
        frames: tokio::sync::mpsc::Sender<Vec<u8>>,
        clipboard_tx: tokio::sync::mpsc::Sender<String>,
        notice_tx: crate::desktop::clipboard::NoticeSender,
        rtt_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
        pointer_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
        exit_tx: tokio::sync::mpsc::Sender<String>,
        trace: ConnectTrace,
    ) -> Result<Self, String> {
        let frame = Arc::new(Mutex::new(DesktopFrame::new()));
        let info = DesktopInfo {
            protocol: "RDP".to_string(),
            name: host.to_string(),
            // TLS 协商成功即为加密；未握手前先按加密对待（NLA 强制 TLS）
            encrypted: true,
            width: 0,
            height: 0,
        };

        // 输入发送端：事件循环建立客户端后放进来（降级重连会换）
        let input_slot: Arc<std::sync::Mutex<Option<ironrdp_client::rdp::RdpInputSender>>> =
            Arc::new(std::sync::Mutex::new(None));
        let buttons_slot: Arc<std::sync::Mutex<u8>> = Arc::new(std::sync::Mutex::new(0));
        // 连接结果回传：握手成功或失败都要让调用方知道（否则前端只看到一片空白）
        let (result_tx, mut result_rx) = tokio::sync::mpsc::channel::<Result<(), String>>(1);

        let frame_task = frame.clone();
        let frames_task = frames.clone();
        // 远端剪贴板文本通道（RFB 式的「远端复制文本」）：RDP 走 CLIPRDR 通道，
        // 远端复制的文本直接落到本机系统剪贴板，不经过这条通道
        let _ = clipboard_tx;
        let rtt_task = rtt_tx.clone();
        let pointer_task = pointer_tx.clone();
        let input_task = input_slot.clone();
        let exit_task = exit_tx.clone();
        let trace_task = trace.clone();
        // 会话内改尺寸的能力与待重连尺寸：与主循环共享
        let inplace_resize = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let pending_size: Arc<std::sync::Mutex<Option<(u16, u16)>>> =
            Arc::new(std::sync::Mutex::new(None));
        let inplace_task = inplace_resize.clone();
        let pending_task = pending_size.clone();
        let host = host.to_string();
        let port = port;
        let username = username.to_string();
        let password = password.to_string();

        // 协议栈在后台跑：客户端的 future 不是 Send（内部跨 await 持有非 Send 状态），
        // 因此放进独立线程 + 自己的运行时，而不是 tokio::spawn。
        let app_task = app.clone();
        std::thread::spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => {
                    log::error!("RDP 运行时创建失败: {e}");
                    return;
                }
            };
            rt.block_on(async move {
                run_session(
                    app_task,
                    &host,
                    port,
                    &username,
                    &password,
                    opts,
                    frame_task,
                    frames_task,
                    rtt_task,
                    pointer_task,
                    input_task,
                    notice_tx,
                    result_tx,
                    exit_task,
                    trace_task,
                    inplace_task,
                    pending_task,
                )
                .await;
            });
        });

        // 首次连接结果：握手成功即返回；失败把原因带给前端
        match tokio::time::timeout(std::time::Duration::from_secs(30), result_rx.recv()).await {
            Ok(Some(Ok(()))) => {}
            Ok(Some(Err(e))) => return Err(e),
            Ok(None) => {
                trace.fail("RDP 连接未给出结果");
                return Err("RDP 连接未给出结果".to_string());
            }
            Err(_) => {
                trace.fail("RDP 连接超时（30 秒）");
                return Err("RDP 连接超时（30 秒）".to_string());
            }
        }

        Ok(Self {
            info,
            frame,
            input: input_slot,
            buttons: buttons_slot,
            shift: Arc::new(std::sync::Mutex::new(false)),
            app,
            inplace_resize,
            pending_size,
        })
    }

    /// 发送 fast-path 事件：协议栈一批最多两个事件，多出来的逐批下发
    ///
    /// 输入队列是有界的（ironrdp 的 `RDP_INPUT_EVENT_QUEUE_CAPACITY` = 128），
    /// 队列满时 `try_send` 会失败。**失败的那批事件就此丢失**——不是排队等一下，
    /// 是直接没了，输入就此残缺。所以这里统计丢弃数并记日志：静默丢输入是最难
    /// 查的一类问题（表现为「远端收到的字符对不上」），必须留痕。
    fn send_fastpath(&self, mut events: SmallVec<[FastPathInputEvent; 4]>) {
        let mut batches = 0usize;
        let mut dropped = 0usize;
        while !events.is_empty() {
            let take = events.len().min(2);
            let batch: SmallVec<[FastPathInputEvent; 2]> = events.drain(..take).collect();
            if let Ok(slot) = self.input.lock()
                && let Some(tx) = slot.as_ref()
            {
                if tx.try_send(RdpInputEvent::FastPath(batch)).is_err() {
                    dropped += 1;
                }
            }
            batches += 1;
        }
        if dropped > 0 {
            log::warn!(
                "RDP 输入队列满，丢弃 {dropped}/{batches} 批 fast-path 事件（远端会收到残缺的输入）"
            );
        }
    }
}

/// 错误链：协议栈的 Display 常常只剩 "[CredSSP] CredSSP" 这种没信息量的串，
/// 真正的原因（凭据被拒、时间偏差、加密协商失败…）在 source 链的下一层。
fn error_chain(err: &(dyn std::error::Error + 'static)) -> String {
    let mut text = err.to_string();
    let mut src = err.source();
    while let Some(e) = src {
        let s = e.to_string();
        if !s.is_empty() && !text.contains(&s) {
            text.push_str(" ← ");
            text.push_str(&s);
        }
        src = e.source();
    }
    text
}

/// 连接失败原因：把协议栈原文翻成人话
fn friendly_connect_error(raw: &str) -> String {
    if raw.contains("LogonDenied")
        || raw.contains("UnknownCredentials")
        || raw.contains("MessageAltered")
        || raw.contains("Logon failure")
    {
        return "服务端拒绝了凭据：账号或口令不对，或该账号不允许远程登录".to_string();
    }
    if raw.contains("TimeSkew") {
        return "本机与远端时间偏差过大，NLA 校验不通过".to_string();
    }
    if raw.contains("DecryptFailure") || raw.contains("EncryptFailure") {
        return "与远端的加密协商失败（服务端策略不允许当前加密方式）".to_string();
    }
    if raw.contains("AccessDenied") || raw.contains("access denied") {
        return "远端拒绝了本次连接（权限不足或策略限制）".to_string();
    }
    if raw.contains("UntrustedRoot") || raw.contains("CertificateUnknown") {
        return "远端证书不受信任".to_string();
    }
    format!("RDP 连接失败: {raw}")
}

/// 把协议栈的原始结束原因翻成人话
fn friendly_reason(raw: &str) -> String {
    if raw.contains("Another user connected") {
        return "远端已存在其它会话，本次连接被服务端断开（同一账号通常只允许一个会话）".to_string();
    }
    if raw.contains("channel not found") {
        return "远端缺少必需的协议通道，连接中断".to_string();
    }
    // 原始串形如 Ok(Other("...")) / Err(Error { ... })，取出里面的文字即可
    let text = raw
        .trim_start_matches("Ok(")
        .trim_start_matches("Err(")
        .trim_end_matches(')')
        .trim_matches(|c| c == '"' || c == '(' || c == ')')
        .trim()
        .to_string();
    if text.is_empty() {
        "RDP 会话结束".to_string()
    } else {
        format!("RDP 会话结束：{text}")
    }
}

/// US 键盘布局：字符 →（扫描码，是否要按住 Shift）。
///
/// 对标 motty 的 `runeCode`：可打印字符按「字符」而不是「物理键」发键。
/// 本机键盘布局与远端不一致时（如本机德语、远端美式），按物理键发会被远端
/// 按自己的布局解释成别的字符；按字符发则始终打出用户真正输入的那个字符。
fn us_scancode(ch: char) -> Option<(u8, bool)> {
    /// (行首扫描码, 不按 Shift 的字符, 按住 Shift 的字符)
    const ROWS: &[(u8, &str, &str)] = &[
        (0x02, "1234567890-=", "!@#$%^&*()_+"),
        (0x10, "qwertyuiop[]", "QWERTYUIOP{}"),
        (0x1e, "asdfghjkl;'`", "ASDFGHJKL:\"~"),
        (0x2b, "\\", "|"),
        (0x2c, "zxcvbnm,./", "ZXCVBNM<>?"),
        (0x39, " ", " "),
    ];
    for (first, plain, shifted) in ROWS {
        if let Some(i) = plain.chars().position(|c| c == ch) {
            return Some((first + i as u8, false));
        }
        if let Some(i) = shifted.chars().position(|c| c == ch) {
            return Some((first + i as u8, true));
        }
    }
    None
}

/// 指针形状帧头：`[kind:u8][w:u16][h:u16][hotspot_x:u16][hotspot_y:u16]`
fn pointer_payload_header(
    kind: u8,
    width: u16,
    height: u16,
    hotspot_x: u16,
    hotspot_y: u16,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(9);
    out.push(kind);
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(&hotspot_x.to_be_bytes());
    out.extend_from_slice(&hotspot_y.to_be_bytes());
    out
}

/// 「用系统默认指针」帧
fn pointer_payload_default() -> Vec<u8> {
    pointer_payload_header(0, 0, 0, 0, 0)
}

/// RDP 的线路像素是 0x00RRGGBB 的 u32；小端机器上它的内存字节序恰好是
/// B,G,R,X —— 也就是 BGRA，和 CoreGraphics / cairo RGB24 / Windows DIB
/// 要的顺序一致。于是后端缓冲 → 载荷 → 原生视图一路不用换通道。
///
/// 高端平台上字节序相反，转换就不成立了，直接编译不过。
#[cfg(target_endian = "big")]
compile_error!("RDP 像素按小端内存序当 BGRA 用，只支持小端平台");

/// u32 像素流 → 等价的 BGRA 字节流（零拷贝，只是换个看法）
fn bgra_bytes(buffer: &[u32]) -> &[u8] {
    // SAFETY: u32 数组的内存连续、每元素 4 字节，按字节读同样长度仍在同一块
    // 分配内；读取长度与对齐都满足 u8 的要求
    unsafe { std::slice::from_raw_parts(buffer.as_ptr() as *const u8, buffer.len() * 4) }
}

/// 浏览器物理键（`KeyboardEvent.code`）→ PC/AT set-1 扫描码。
///
/// Windows 侧的 RDP 服务端基本不处理 Unicode 键盘事件（只认扫描码），
/// 因此可打印字符也走扫描码：服务端按**自己的**键盘布局解释修饰键与字符，
/// 与真实 RDP 客户端（mstsc）的做法一致。
///
/// 返回 `(扫描码, 是否扩展键)`：扩展键要带 `EXTENDED` 标志位。
fn scancode(code: &str) -> Option<(u8, bool)> {
    // 字母：set-1 扫描码按 QWERTY 键盘位置排布，不是字母序，必须逐个列
    let (sc, ext) = match code {
        "KeyQ" => (0x10, false),
        "KeyW" => (0x11, false),
        "KeyE" => (0x12, false),
        "KeyR" => (0x13, false),
        "KeyT" => (0x14, false),
        "KeyY" => (0x15, false),
        "KeyU" => (0x16, false),
        "KeyI" => (0x17, false),
        "KeyO" => (0x18, false),
        "KeyP" => (0x19, false),
        "KeyA" => (0x1e, false),
        "KeyS" => (0x1f, false),
        "KeyD" => (0x20, false),
        "KeyF" => (0x21, false),
        "KeyG" => (0x22, false),
        "KeyH" => (0x23, false),
        "KeyJ" => (0x24, false),
        "KeyK" => (0x25, false),
        "KeyL" => (0x26, false),
        "KeyZ" => (0x2c, false),
        "KeyX" => (0x2d, false),
        "KeyC" => (0x2e, false),
        "KeyV" => (0x2f, false),
        "KeyB" => (0x30, false),
        "KeyN" => (0x31, false),
        "KeyM" => (0x32, false),
        "Digit1" => (0x02, false),
        "Digit2" => (0x03, false),
        "Digit3" => (0x04, false),
        "Digit4" => (0x05, false),
        "Digit5" => (0x06, false),
        "Digit6" => (0x07, false),
        "Digit7" => (0x08, false),
        "Digit8" => (0x09, false),
        "Digit9" => (0x0a, false),
        "Digit0" => (0x0b, false),
        "Escape" => (0x01, false),
        "Minus" => (0x0c, false),
        "Equal" => (0x0d, false),
        "Backspace" => (0x0e, false),
        "Tab" => (0x0f, false),
        "BracketLeft" => (0x1a, false),
        "BracketRight" => (0x1b, false),
        "Enter" => (0x1c, false),
        "Semicolon" => (0x27, false),
        "Quote" => (0x28, false),
        "Backquote" => (0x29, false),
        "Backslash" => (0x2b, false),
        "IntlBackslash" => (0x56, false),
        "IntlRo" => (0x73, false),
        "IntlYen" => (0x7d, false),
        "Comma" => (0x33, false),
        "Period" => (0x34, false),
        "Slash" => (0x35, false),
        "Space" => (0x39, false),
        "CapsLock" => (0x3a, false),
        "ShiftLeft" => (0x2a, false),
        "ShiftRight" => (0x36, false),
        "ControlLeft" => (0x1d, false),
        "ControlRight" => (0x1e, true),
        "AltLeft" => (0x38, false),
        "AltRight" => (0x39, true),
        "MetaLeft" => (0x5b, true),
        "MetaRight" => (0x5c, true),
        "F1" => (0x3b, false),
        "F2" => (0x3c, false),
        "F3" => (0x3d, false),
        "F4" => (0x3e, false),
        "F5" => (0x3f, false),
        "F6" => (0x40, false),
        "F7" => (0x41, false),
        "F8" => (0x42, false),
        "F9" => (0x43, false),
        "F10" => (0x44, false),
        "F11" => (0x57, false),
        "F12" => (0x58, false),
        "PrintScreen" => (0x37, true),
        "ScrollLock" => (0x46, false),
        "Pause" => (0x45, false),
        "NumLock" => (0x45, false),
        "Home" => (0x47, true),
        "ArrowUp" => (0x48, true),
        "PageUp" => (0x49, true),
        "ArrowLeft" => (0x4b, true),
        "ArrowRight" => (0x4d, true),
        "End" => (0x4f, true),
        "ArrowDown" => (0x50, true),
        "PageDown" => (0x51, true),
        "Insert" => (0x52, true),
        "Delete" => (0x53, true),
        "NumpadDivide" => (0x35, true),
        "NumpadMultiply" => (0x37, false),
        "NumpadSubtract" => (0x4a, false),
        "NumpadAdd" => (0x4e, false),
        "NumpadEnter" => (0x1c, true),
        "NumpadDecimal" => (0x53, false),
        "Numpad1" => (0x4f, false),
        "Numpad2" => (0x50, false),
        "Numpad3" => (0x51, false),
        "Numpad4" => (0x4b, false),
        "Numpad5" => (0x4c, false),
        "Numpad6" => (0x4d, false),
        "Numpad7" => (0x47, false),
        "Numpad8" => (0x48, false),
        "Numpad9" => (0x49, false),
        "Numpad0" => (0x52, false),
        _ => return None,
    };
    Some((sc, ext))
}

/// 一个待发送的鼠标事件（fast-path 鼠标 PDU 的内容）
#[derive(Debug, Clone, Copy)]
pub struct MouseEventSpec {
    pub flags: PointerFlags,
    pub x: u16,
    pub y: u16,
    /// 滚轮格数（非滚轮事件为 0）
    pub wheel: i16,
}

/// 鼠标按钮掩码（RFB 口径：左 1 / 中 2 / 右 4）→ RDP 指针标志（仅「按住」部分）
fn held_flags(buttons: u8) -> PointerFlags {
    let mut flags = PointerFlags::empty();
    if buttons & 1 != 0 {
        flags |= PointerFlags::LEFT_BUTTON;
    }
    if buttons & 2 != 0 {
        flags |= PointerFlags::MIDDLE_BUTTON_OR_WHEEL;
    }
    if buttons & 4 != 0 {
        flags |= PointerFlags::RIGHT_BUTTON;
    }
    flags
}

/// 单个按钮位 → RDP 指针标志
fn button_flag(bit: u8) -> PointerFlags {
    match bit {
        1 => PointerFlags::LEFT_BUTTON,
        2 => PointerFlags::MIDDLE_BUTTON_OR_WHEEL,
        4 => PointerFlags::RIGHT_BUTTON,
        _ => PointerFlags::empty(),
    }
}

/// 把「当前按住哪些键」翻译成 RDP fast-path 的鼠标事件。
///
/// RDP 鼠标事件带的是**状态沿**：按下要带 `DOWN` 标志，抬起只带按钮标志，
/// 移动带 `MOVE` + 当前按住的按钮。少一个按下沿，服务端就识别不出单击，
/// 更谈不上双击（双击是服务端按两次按下沿的时间与位置自己判定的）。
///
/// 返回需要发出的事件（一般一个；按下与抬起各算一次）。
fn pointer_events(prev: u8, cur: u8, x: u16, y: u16) -> Vec<MouseEventSpec> {
    let pressed = cur & !prev;
    let released = prev & !cur;
    let mut out = Vec::new();
    if pressed != 0 {
        // 按下：按钮标志 + DOWN
        for bit in [1u8, 2, 4] {
            if pressed & bit != 0 {
                out.push(MouseEventSpec {
                    flags: button_flag(bit) | PointerFlags::DOWN,
                    x,
                    y,
                    wheel: 0,
                });
            }
        }
    } else if released != 0 {
        // 抬起：只带按钮标志（没有 DOWN = 松开）
        for bit in [1u8, 2, 4] {
            if released & bit != 0 {
                out.push(MouseEventSpec {
                    flags: button_flag(bit),
                    x,
                    y,
                    wheel: 0,
                });
            }
        }
    } else {
        // 移动：MOVE + 当前按住的按钮
        out.push(MouseEventSpec {
            flags: PointerFlags::MOVE | held_flags(cur),
            x,
            y,
            wheel: 0,
        });
    }
    out
}

/// 滚轮事件（RDP 用「滚轮按钮的按下/抬起」表达）
fn wheel_events(x: u16, y: u16, dx: i32, dy: i32) -> Vec<MouseEventSpec> {
    let mut out = Vec::new();
    let (flags, units) = if dy != 0 {
        let mut f = PointerFlags::VERTICAL_WHEEL;
        if dy < 0 {
            f |= PointerFlags::WHEEL_NEGATIVE;
        }
        (f, dy.clamp(-256, 255) as i16)
    } else {
        let mut f = PointerFlags::HORIZONTAL_WHEEL;
        if dx < 0 {
            f |= PointerFlags::WHEEL_NEGATIVE;
        }
        (f, dx.clamp(-256, 255) as i16)
    };
    // 按下（带 DOWN）→ 抬起
    out.push(MouseEventSpec {
        flags: flags | PointerFlags::DOWN,
        x,
        y,
        wheel: units,
    });
    out.push(MouseEventSpec {
        flags,
        x,
        y,
        wheel: units,
    });
    out
}

impl DesktopSession for RdpSession {
    fn info(&self) -> DesktopInfo {
        self.info.clone()
    }

    fn size(&self) -> (u16, u16) {
        match self.frame.try_lock() {
            Ok(f) => f.size(),
            Err(_) => (self.info.width, self.info.height),
        }
    }

    fn send_input(&self, ev: DesktopInput) -> Result<(), String> {
        let event = match ev {
            DesktopInput::Pointer { x, y, buttons } => {
                // 「当前按住哪些键」→ RDP 的按下/抬起沿（缺沿则识别不出单击与双击）
                let prev = self.buttons.lock().map(|b| *b).unwrap_or(0);
                let specs = pointer_events(prev, buttons, x, y);
                if let Ok(mut slot) = self.buttons.lock() {
                    *slot = buttons;
                }
                let events: SmallVec<[FastPathInputEvent; 2]> = specs
                    .iter()
                    .map(|s| {
                        FastPathInputEvent::MouseEvent(MousePdu {
                            flags: s.flags,
                            number_of_wheel_rotation_units: s.wheel,
                            x_position: s.x,
                            y_position: s.y,
                        })
                    })
                    .collect();
                RdpInputEvent::FastPath(events)
            }
            DesktopInput::Wheel { x, y, dx, dy } => {
                // 滚轮：RDP 用「滚轮按钮的按下/抬起」表达
                let events: SmallVec<[FastPathInputEvent; 2]> = wheel_events(x, y, dx, dy)
                    .iter()
                    .map(|s| {
                        FastPathInputEvent::MouseEvent(MousePdu {
                            flags: s.flags,
                            number_of_wheel_rotation_units: s.wheel,
                            x_position: s.x,
                            y_position: s.y,
                        })
                    })
                    .collect();
                RdpInputEvent::FastPath(events)
            }
            DesktopInput::Key { code, key, down } => {
                let mut flags = KeyboardFlags::empty();
                if !down {
                    flags |= KeyboardFlags::RELEASE;
                }
                // Shift 的按住状态：按字符发键时据此决定要不要补一个 Shift
                if code == "ShiftLeft" || code == "ShiftRight" {
                    if let Ok(mut s) = self.shift.lock() {
                        *s = down;
                    }
                }
                // 可打印字符按「字符」查 US 布局扫描码（motty 的做法）；
                // 其余（功能键、方向键、IME 提交的字符）走物理键/Unicode
                let mut events: SmallVec<[FastPathInputEvent; 4]> = SmallVec::new();
                let mut ch = key.chars();
                let single = ch.next();
                let is_single = single.is_some() && ch.next().is_none();
                if is_single {
                    if let Some((sc, needs_shift)) = us_scancode(single.unwrap()) {
                        let shift_held = self.shift.lock().map(|s| *s).unwrap_or(false);
                        // 远端没按住 Shift 而这个字符需要：按下前补一个 Shift
                        if needs_shift && !shift_held {
                            events.push(FastPathInputEvent::KeyboardEvent(
                                KeyboardFlags::empty(),
                                0x2a,
                            ));
                        }
                        events.push(FastPathInputEvent::KeyboardEvent(flags, sc));
                        // 抬起后补一个 Shift（只补自己加的那个）
                        if needs_shift && !shift_held && down {
                            events.push(FastPathInputEvent::KeyboardEvent(
                                KeyboardFlags::RELEASE,
                                0x2a,
                            ));
                        }
                        self.send_fastpath(events);
                        return Ok(());
                    }
                }
                // 优先发扫描码（Windows 服务端只认这个）；物理键不认识时
                // 退回 Unicode 事件（输入法提交的字符走这条）
                let fast = match scancode(&code) {
                    Some((sc, extended)) => {
                        if extended {
                            flags |= KeyboardFlags::EXTENDED;
                        }
                        FastPathInputEvent::KeyboardEvent(flags, sc)
                    }
                    None => {
                        let Some(ks) = keysym::from_key(&key) else {
                            return Ok(());
                        };
                        let cp = if ks > 0xff { ks - 0x0100_0000 } else { ks };
                        if cp == 0 || cp > 0xffff {
                            return Ok(());
                        }
                        FastPathInputEvent::UnicodeKeyboardEvent(flags, cp as u16)
                    }
                };
                RdpInputEvent::FastPath(SmallVec::from_iter([fast]))
            }
            DesktopInput::Text { text } => {
                // 文本：逐字符发 Unicode 键盘事件（按下 + 抬起）
                //
                // **分批由调用方做**（`desktop_input` 命令层按 8 个字符一批、
                // 批间让出）：一整串一次灌进去会塞满协议栈的有界输入队列，
                // 队列满时事件被静默丢弃，远端收到的字符会乱序（中间一段被
                // 尾段的字符顶掉，长度不变）。这里只负责把**一批**字符变成
                // unicode 事件。
                let mut events: SmallVec<[FastPathInputEvent; 4]> = SmallVec::new();
                for ch in text.chars() {
                    let cp = ch as u32;
                    if cp == 0 || cp > 0xffff {
                        continue;
                    }
                    events.push(FastPathInputEvent::UnicodeKeyboardEvent(
                        KeyboardFlags::empty(),
                        cp as u16,
                    ));
                    events.push(FastPathInputEvent::UnicodeKeyboardEvent(
                        KeyboardFlags::RELEASE,
                        cp as u16,
                    ));
                }
                self.send_fastpath(events);
                return Ok(());
            }
        };
        let sent = {
            let slot = self.input.lock().map_err(|_| "RDP 会话已结束".to_string())?;
            match slot.as_ref() {
                Some(tx) => tx.try_send(event).is_ok(),
                None => false,
            }
        };
        if sent {
            Ok(())
        } else {
            Err("RDP 会话已结束或输入队列已满".to_string())
        }
    }

    fn set_clipboard(&self, text: &str) -> Result<(), String> {
        // RDP 共享剪贴板：把文本写进**本机**系统剪贴板。
        //
        // 为什么绕一圈走系统剪贴板、而不是直接发一条协议消息：CLIPRDR 的文本、
        // 图片、文件三种内容走的是同一条路（剪贴板桥在本机剪贴板与远端之间做
        // 中转），统一走剪贴板三种内容的行为才一致——写进本机剪贴板后，桥会
        // 侦测到变化并把它推给远端（随后在远端 ⌘V 即可）。
        use tauri_plugin_clipboard_manager::ClipboardExt;
        let app = self
            .app
            .as_ref()
            .ok_or_else(|| "会话没有应用上下文，无法访问本机剪贴板".to_string())?;
        app.clipboard()
            .write_text(text)
            .map_err(|e| format!("写入本机剪贴板失败: {e}"))
    }

    fn set_monitors(&self, layout: ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout) {
        if let Ok(slot) = self.input.lock()
            && let Some(tx) = slot.as_ref()
        {
            let _ = tx.try_send(RdpInputEvent::MonitorLayout(layout));
        }
    }

    fn snapshot(
        &self,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Option<DesktopSnapshot>> + Send + '_>,
    > {
        Box::pin(async move {
            let f = self.frame.lock().await;
            let (w, h) = f.size();
            if w == 0 || h == 0 {
                return None;
            }
            Some(DesktopSnapshot {
                width: w,
                height: h,
                pixels: f.region(&Rect::new(0, 0, w, h)),
            })
        })
    }

    fn close(&self) {
        if let Ok(slot) = self.input.lock()
            && let Some(tx) = slot.as_ref()
        {
            tx.request_close();
        }
    }

    /// Ctrl+Alt+Del 安全序列（SAS）
    ///
    /// 服务端靠「Ctrl 与 Alt 都按住时按下 Delete」识别这个组合，
    /// 所以顺序固定：Ctrl 按下 → Alt 按下 → Delete 按下/抬起 → Alt 抬起 → Ctrl 抬起。
    /// Delete 是扩展键（0x53 + EXTENDED），走 `scancode` 表。
    fn ctrl_alt_del(&self) -> Result<(), String> {
        const SEQ: [(&str, &str, bool); 6] = [
            ("ControlLeft", "Control", true),
            ("AltLeft", "Alt", true),
            ("Delete", "Delete", true),
            ("Delete", "Delete", false),
            ("AltLeft", "Alt", false),
            ("ControlLeft", "Control", false),
        ];
        for (code, key, down) in SEQ {
            self.send_input(DesktopInput::Key {
                code: code.to_string(),
                key: key.to_string(),
                down,
            })?;
        }
        Ok(())
    }

    /// 请求远端桌面改成指定尺寸（display control 通道）
    ///
    /// 两条路：
    /// - 服务端支持会话内改尺寸（display control 通道 + 重新激活序列）：
    ///   直接发 `RdpInputEvent::Resize`，画面不中断；
    /// - 服务端不支持：协议栈试一次会超时（3 秒）再退回整条重连。第一次
    ///   超时后就把这条路标记为不可用（`inplace_resize`），之后改成
    ///   「断开 + 用新尺寸重连」——省掉每次都白等的那 3 秒。
    ///
    /// 服务端不支持时画面会断一下（重连要重新握手），这是 unavoidable：
    /// 服务端不改桌面尺寸，客户端就只能拉伸显示。
    fn resize(&self, width: u16, height: u16, scale_factor: u32) {
        use std::sync::atomic::Ordering;
        let inplace = self.inplace_resize.load(Ordering::Relaxed);
        if let Ok(slot) = self.input.lock()
            && let Some(tx) = slot.as_ref()
        {
            if inplace {
                let _ = tx.try_send(RdpInputEvent::Resize {
                    width,
                    height,
                    scale_factor,
                    physical_size: None,
                });
                return;
            }
            // 已知这台主机只能靠重连换尺寸：记下新尺寸，结束当前会话，
            // 主循环会取走它并按新尺寸重建连接。
            if let Ok(mut pending) = self.pending_size.lock() {
                *pending = Some((width, height));
            }
            log::info!("远端分辨率改为 {width}×{height}：断开重连（该服务端不支持会话内改尺寸）");
            let _ = tx.try_send(RdpInputEvent::Close);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 字符按_us_布局取扫描码() {
        assert_eq!(us_scancode('a'), Some((0x1e, false)));
        assert_eq!(us_scancode('A'), Some((0x1e, true)));
        assert_eq!(us_scancode('1'), Some((0x02, false)));
        assert_eq!(us_scancode('!'), Some((0x02, true)));
        assert_eq!(us_scancode(' '), Some((0x39, false)));
        assert_eq!(us_scancode('z'), Some((0x2c, false)));
        assert_eq!(us_scancode('Z'), Some((0x2c, true)));
        // 非 ASCII 字符没有 US 布局扫描码：走 Unicode 事件
        assert_eq!(us_scancode('中'), None);
    }

    #[test]
    fn 线路像素就是_bgra_字节() {
        // 0x00RRGGBB 的 u32 在小端内存里是 B,G,R,X
        let out = bgra_bytes(&[0x00ff_0000]);
        assert_eq!(out, &[0x00, 0x00, 0xff, 0x00]);
    }

    #[test]
    fn 物理键取扫描码() {
        assert_eq!(scancode("Enter"), Some((0x1c, false)));
        assert_eq!(scancode("KeyA"), Some((0x1e, false)));
        // 扫描码按 QWERTY 位置排布：Q=0x10、Z=0x2c、B=0x30、M=0x32
        assert_eq!(scancode("KeyQ"), Some((0x10, false)));
        assert_eq!(scancode("KeyZ"), Some((0x2c, false)));
        assert_eq!(scancode("KeyB"), Some((0x30, false)));
        assert_eq!(scancode("KeyM"), Some((0x32, false)));
        assert_eq!(scancode("Digit1"), Some((0x02, false)));
        assert_eq!(scancode("Digit0"), Some((0x0b, false)));
        assert_eq!(scancode("Space"), Some((0x39, false)));
        assert_eq!(scancode("F5"), Some((0x3f, false)));
        // 未知物理键 → None（退回 Unicode 事件）
        assert_eq!(scancode("a"), None);
    }

    #[test]
    fn 扩展键带扩展标志() {
        assert_eq!(scancode("ArrowLeft"), Some((0x4b, true)));
        assert_eq!(scancode("ControlRight"), Some((0x1e, true)));
        assert_eq!(scancode("ShiftLeft"), Some((0x2a, false)));
    }

    /// 造一个 2×2 的 YUV 4:2:0 画面：亮度两行都是 [0, 255]，色度取中性灰
    fn 假画面() -> Yuv420Frame {
        Yuv420Frame::new(2, 2, vec![0, 255, 0, 255], 2, vec![128], vec![128], 1).unwrap()
    }

    /// 只交 YUV 平面的假解码器
    struct 假解码器;

    impl H264Decoder for 假解码器 {
        fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
            Err(DecoderError::msg("用不上"))
        }

        fn decode_yuv420(&mut self, _data: &[u8]) -> DecoderResult<Yuv420Frame> {
            Ok(假画面())
        }

        fn supports_yuv420(&self) -> bool {
            true
        }
    }

    fn 包装() -> Avc420Only {
        Avc420Only {
            inner: Box::new(假解码器),
            scratch: Yuv420Frame::default(),
        }
    }

    #[test]
    fn 包装把_yuv420转成_rgba() {
        let mut decoder = 包装();
        let frame = decoder.decode(b"").expect("应解出画面");
        assert_eq!((frame.width(), frame.height()), (2, 2));
        let px = frame.data();
        // 色度中性时亮度直通：0 → 黑，255 → 白
        assert_eq!(&px[0..4], &[0, 0, 0, 0xff]);
        assert_eq!(&px[4..8], &[255, 255, 255, 0xff]);
        assert_eq!(&px[8..12], &[0, 0, 0, 0xff]);
        assert_eq!(&px[12..16], &[255, 255, 255, 0xff]);
    }

    #[test]
    fn 包装只宣称支持_avc420() {
        // 这个标志决定协议栈通告哪些能力集：报 false 才会只通告 V8.1(AVC420)
        assert!(!包装().supports_yuv420());
    }

    /// 奇数宽度也按像素对算：和逐像素参考公式逐字节一致
    #[test]
    fn 按像素对转换与参考公式一致() {
        struct 奇宽解码器;
        impl H264Decoder for 奇宽解码器 {
            fn decode(&mut self, _data: &[u8]) -> DecoderResult<DecodedFrame> {
                Err(DecoderError::msg("用不上"))
            }
            fn decode_yuv420(&mut self, _data: &[u8]) -> DecoderResult<Yuv420Frame> {
                // 3×2：亮度 6 像素，色度 2×1
                Yuv420Frame::new(
                    3,
                    2,
                    vec![16, 90, 200, 235, 128, 60],
                    3,
                    vec![70, 200],
                    vec![180, 90],
                    2,
                )
                .map_err(|e| DecoderError::msg(format!("{e:?}")))
            }
            fn supports_yuv420(&self) -> bool {
                true
            }
        }
        let mut decoder = Avc420Only {
            inner: Box::new(奇宽解码器),
            scratch: Yuv420Frame::default(),
        };
        let frame = decoder.decode(b"").expect("应解出画面");
        assert_eq!((frame.width(), frame.height()), (3, 2));
        let got = frame.data();
        // 用逐像素参考公式重建同一画面的期望输出
        let luma = [16u8, 90, 200, 235, 128, 60];
        let u = [70u8, 200];
        let v = [180u8, 90];
        let mut expected = Vec::new();
        for row in 0..2usize {
            for x in 0..3usize {
                expected.extend_from_slice(&yuv_to_rgba(
                    luma[row * 3 + x],
                    u[x / 2],
                    v[x / 2],
                ));
            }
        }
        assert_eq!(got, expected.as_slice());
    }

    #[test]
    fn 色彩变换按_bt709_全范围() {
        // 纯红：MS-RDPEGFX 3.3.8.3.1 的 BT.709 全范围公式给出 (255, 0, 0)
        let px = yuv_to_rgba(76, 85, 255);
        assert_eq!(px[0], 255, "红分量应到顶");
        assert!(px[1] < 64 && px[2] < 64, "绿蓝分量应接近零：{px:?}");
    }

    #[test]
    fn 通道夹在_0_到_255() {
        assert_eq!(clamp_channel(-5), 0);
        assert_eq!(clamp_channel(300), 255);
        assert_eq!(clamp_channel(128), 128);
    }

    #[test]
    fn 桌面物理尺寸按_dpi_换算() {
        // 1280 像素 @ 96 DPI（100%）≈ 339 毫米
        assert_eq!(physical_size_mm(1280, 100), 339);
        // 缩放 200% 时同样的像素数对应一半的物理尺寸
        assert_eq!(physical_size_mm(1280, 200), 169);
        // 缩放为 0 时不给出尺寸
        assert_eq!(physical_size_mm(1280, 0), 0);
    }

    #[test]
    fn 首屏碎块等拼完整再出帧() {
        let t0 = Instant::now();
        let mut b = Batch::new(t0);
        // 第一块只占 5%：还在首屏，按大范围重绘等待（最后一块后 12ms）
        b.note(t0 + Duration::from_millis(2), 0.05);
        assert_eq!(
            b.flush_at,
            Some(t0 + Duration::from_millis(14)),
            "碎块到达后应多等一会儿，别 3ms 就成半成品帧"
        );
        // 陆续拼到 30%：仍然按大范围重绘等待
        b.note(t0 + Duration::from_millis(4), 0.30);
        assert_eq!(b.flush_at, Some(t0 + Duration::from_millis(16)));
        // 拼到 90%（整屏基本完整）：改走短静默，尽快呈现整片画面
        b.note(t0 + Duration::from_millis(6), 0.90);
        assert_eq!(b.flush_at, Some(t0 + Duration::from_millis(9)));
    }

    #[test]
    fn 大范围重绘也有最大等待上限() {
        let t0 = Instant::now();
        let mut b = Batch::new(t0);
        // 每 5ms 来一块、始终只拼到一半：第 100ms 必须兜底出帧，不能无限等
        for i in 0..20 {
            b.note(t0 + Duration::from_millis(5 * i), 0.5);
        }
        assert_eq!(
            b.flush_at,
            Some(t0 + Duration::from_millis(100)),
            "大范围重绘不能超过 100ms 还不呈现"
        );
    }

    #[test]
    fn 首屏整屏呈现后立刻来的碎块仍按首屏节奏() {
        let t0 = Instant::now();
        let mut b = Batch::new(t0);
        // 尺寸变化后第一条更新往往就是整屏快照：呈现完它只记下「整屏呈现过」
        b.note(t0, 1.0);
        b.finish();
        assert!(
            b.initial_pending,
            "单凭一批覆盖整屏不能退出首屏照料（否则后续碎块全走普通档）"
        );
        // 紧接着到达的碎块（同一次首屏绘制的后续部分）仍按大合并窗口
        let t1 = t0 + Duration::from_millis(10);
        b.note(t1, 0.1);
        assert_eq!(b.flush_at, Some(t1 + LARGE_QUIET_GAP));
    }

    #[test]
    fn 首屏呈现后静默一段时间再来的变化走普通节奏() {
        let t0 = Instant::now();
        let mut b = Batch::new(t0);
        b.note(t0, 1.0);
        b.finish();
        // 静默超过 INITIAL_SETTLE 后的更新属于普通交互
        let t1 = t0 + INITIAL_SETTLE + Duration::from_millis(100);
        b.note(t1, 0.5);
        assert!(!b.initial_pending, "首屏呈现且静默后应退出照料");
        assert_eq!(b.flush_at, Some(t1 + QUIET_GAP));
    }

    #[test]
    fn 首屏照料有兜底窗口() {
        let t0 = Instant::now();
        let mut b = Batch::new(t0);
        let t1 = t0 + INITIAL_WINDOW + Duration::from_millis(1);
        b.note(t1, 0.02);
        assert!(!b.initial_pending, "超过兜底窗口后不再按首屏合并");
        assert_eq!(b.flush_at, Some(t1 + QUIET_GAP));
    }

    #[test]
    fn 首屏完成后大范围更新也走短节奏() {
        let t0 = Instant::now();
        let mut b = Batch::new(t0);
        b.note(t0, 1.0);
        b.finish();
        // 首屏整屏呈现后静默 400ms：之后滚动/拖窗口属于普通交互
        let base = t0 + Duration::from_millis(400);
        for i in 0..6 {
            b.note(base + Duration::from_millis(2 * i), 0.5);
        }
        assert!(!b.initial_pending);
        // 第一块在 base，最近一块在 base+10ms：静默到 base+13ms，上限 base+16ms
        assert_eq!(
            b.flush_at,
            Some(base + Duration::from_millis(13)),
            "普通大范围更新应按短静默快出帧"
        );
    }

    #[test]
    fn 首屏完成后小变化恢复短静默() {
        let t0 = Instant::now();
        let mut b = Batch::new(t0);
        b.note(t0, 1.0);
        b.finish();
        let t1 = t0 + Duration::from_millis(400);
        b.note(t1, 0.02);
        assert!(!b.initial_pending);
        assert_eq!(
            b.flush_at,
            Some(t1 + QUIET_GAP),
            "普通小变化应保持低延迟"
        );
    }

    #[test]
    fn 普通交互最多等十六毫秒() {
        let t0 = Instant::now();
        let mut b = Batch::new(t0);
        b.note(t0, 1.0);
        b.finish();
        // 先等首屏静默期过去，再让一大片小变化一块接一块不断来
        let base = t0 + Duration::from_millis(400);
        b.note(base, 0.02);
        assert!(!b.initial_pending);
        for i in 1..8 {
            b.note(base + Duration::from_millis(2 * i), 0.03);
        }
        // 第一块在 base，最近一块在 base+14：静默到 base+17，但上限 base+16 更早
        assert_eq!(b.flush_at, Some(base + MAX_HOLD));
    }

    #[test]
    fn 统计周期不截断未到期的合并窗口() {
        let t0 = Instant::now();
        let mut b = Batch::new(t0);
        // 统计周期在 t0+5s 醒来；本批第一块在 t0+5s-1ms 到达（首屏档静默 12ms）
        let note_at = t0 + Duration::from_secs(5) - Duration::from_millis(1);
        b.note(note_at, 0.05);
        assert_eq!(b.flush_at, Some(note_at + LARGE_QUIET_GAP));
        // 统计 tick 到点（t0+5s）时本批还差 11ms 才到期：不应判定该出帧
        assert!(!flush_due(&b, t0 + Duration::from_secs(5)));
        // 到点（含恰好等于）才该出帧
        assert!(flush_due(&b, note_at + LARGE_QUIET_GAP));
    }
}

/// 会话主循环：建客户端 → 跑协议栈 + 事件循环。
///
/// 剪贴板通道（CLIPRDR）不是所有服务端都实现：服务端拒绝该静态通道时，
/// 协议栈以「channel not found」结束会话。此时**降级**（关掉剪贴板）重连一次，
/// 而不是把整个会话判死——用户仍能用，只是剪贴板不同步。
#[allow(clippy::too_many_arguments)]
async fn run_session(
    app: Option<tauri::AppHandle>,
    host: &str,
    port: u16,
    username: &str,
    password: &str,
    mut opts: RdpOptions,
    frame: Arc<Mutex<DesktopFrame>>,
    frames: tokio::sync::mpsc::Sender<Vec<u8>>,
    rtt: tokio::sync::mpsc::Sender<Vec<u8>>,
    pointer: tokio::sync::mpsc::Sender<Vec<u8>>,
    input_slot: Arc<std::sync::Mutex<Option<ironrdp_client::rdp::RdpInputSender>>>,
    notice_tx: crate::desktop::clipboard::NoticeSender,
    result_tx: tokio::sync::mpsc::Sender<Result<(), String>>,
    exit_tx: tokio::sync::mpsc::Sender<String>,
    trace: ConnectTrace,
    inplace_resize: Arc<std::sync::atomic::AtomicBool>,
    pending_size: Arc<std::sync::Mutex<Option<(u16, u16)>>>,
) {
    let mut degraded = false;
    // 剪贴板桥（macOS 需要自建）：守护对象在会话结束时自动回主线程拆桥
    let mut bridge: Option<crate::desktop::clipboard::ClipboardBridge> = None;
    // ironrdp 内部的日志走 tracing：接上我们自己的 log，查协议栈行为时看得见
    crate::desktop::trace_bridge::init_from_env();
    loop {
        let config = match build_config(host, port, username, password, opts) {
            Ok(c) => c,
            Err(e) => {
                trace.fail(&e);
                let _ = result_tx.send(Err(e.clone())).await;
                let _ = exit_tx.send(e).await;
                return;
            }
        };
        log::info!(
            "RDP 连接参数：剪贴板={} 分辨率={}×{}",
            opts.clipboard, opts.desktop_width, opts.desktop_height
        );
        let (out_tx, out_rx) = output_channel(64);
        // with_desktop_updates：只要变化区域，不要整帧快照
        //
        // with_auto_reconnect：断线后带**会话 cookie** 重连回原会话
        // （MS-RDPBCGR §5.5）。不接这一条的话，重连是一次全新的登录：
        // 凭据要重送、服务端建新会话、远端开着的程序与窗口布局全丢。
        // 接上之后服务端校验 cookie 通过就直接接回原会话，不必重新登录。
        // 协议栈只在服务端下发了 cookie 时才允许重试（没 cookie 就退化成
        // 一次普通重连），上限取 5 次。
        let client = RdpClient::new(config, out_tx)
            .with_desktop_updates()
            .with_auto_reconnect(5);
        let input = client.input_sender();
        if let Ok(mut slot) = input_slot.lock() {
            *slot = Some(input.clone());
        }

        // 剪贴板桥：macOS 上 ironrdp-client 只给空实现（StubClipboard），必须自己接
        // MacClipboard；Windows 上它自己建的 WinClipboard 落在没有消息循环的 RDP
        // 会话线程上（隐藏监听窗口收不到消息），也必须改由主线程建。详见 clipboard.rs。
        let client = if opts.clipboard
            && bridge.is_none()
            && crate::desktop::clipboard::NEEDS_NATIVE_BRIDGE
        {
            match app.as_ref() {
                // 没有应用上下文（独立测试）就跳过剪贴板
                None => client,
                Some(app) => {
                    match crate::desktop::clipboard::ClipboardBridge::attach(
                        app,
                        input.clone(),
                        notice_tx.clone(),
                    ) {
                        Ok((guard, factory)) => {
                            bridge = Some(guard);
                            client.with_cliprdr_backend_factory(factory)
                        }
                        Err(e) => {
                            // 拿不到剪贴板不影响会话本身：照常连，只是不同步剪贴板
                            log::warn!("RDP 剪贴板桥不可用：{e}（本次会话不与远端共享剪贴板）");
                            client
                        }
                    }
                }
            }
        } else {
            client
        };

        // 客户端带剪贴板后端时不是 Send：留在当前线程的 block_on 里跑，
        // 事件循环另起任务（只持通道，不持客户端）
        let event_task = tokio::spawn(event_loop(
            out_rx,
            frame.clone(),
            frames.clone(),
            rtt.clone(),
            pointer.clone(),
            result_tx.clone(),
            trace.clone(),
            inplace_resize.clone(),
        ));
        client.run().await;
        let reason = event_task.await.unwrap_or(None);

        // 换尺寸的重连：会话是被我们主动结束的（`RdpInputEvent::Close`），
        // 取走新尺寸，按它重建连接。走这条路说明这台服务端不支持会话内改尺寸。
        if let Some((w, h)) = pending_size.lock().unwrap().take() {
            log::info!("按新尺寸 {w}×{h} 重建 RDP 连接");
            opts.desktop_width = w;
            opts.desktop_height = h;
            // 剪贴板桥绑在旧客户端的输入发送端上：重连要重新挂（不拆旧的
            // 会让新客户端拿不到剪贴板后端）
            if let Some(guard) = bridge.as_mut() {
                guard.close();
            }
            bridge = None;
            // 整条握手重来一遍：轨迹清空重数（前端看到的是「第 2 次尝试」）
            trace.retry();
            continue;
        }

        match reason {
            // 剪贴板通道不被支持：降级重连
            Some(ref r) if opts.clipboard && !degraded && r.contains("channel not found") => {
                degraded = true;
                opts.clipboard = false;
                log::warn!("服务端不支持剪贴板通道：关闭剪贴板后重连");
                // 整条握手重来一遍：轨迹清空重数（前端看到的是「第 2 次尝试」）
                trace.retry();
                // 剪贴板通道都没了，桥留着也没用：拆掉（析构要回主线程）
                if let Some(guard) = bridge.as_mut() {
                    guard.close();
                }
                continue;
            }
            Some(r) => {
                log::info!("RDP 会话结束: {r}");
                let _ = exit_tx.send(r).await;
                return;
            }
            None => return,
        }
    }
}

/// 构造 RDP 连接配置
fn build_config(
    host: &str,
    port: u16,
    username: &str,
    password: &str,
    opts: RdpOptions,
) -> Result<ironrdp_client::config::Config, String> {
    let builder = ConfigBuilder::new()
        .with_destination(Destination::from_parts(host, port))
        .with_username(username)
        .with_password(password)
        .with_desktop_width(opts.desktop_width)
        .with_desktop_height(opts.desktop_height)
        // 客户端身份（协议栈要求必填）：版本号与名字只用于握手通告
        .with_client_build(0x000c_0004)
        .with_client_dir("C=US")
        .with_client_name("Rhost")
        .with_platform(ironrdp_pdu::rdp::capability_sets::MajorPlatformType::UNSPECIFIED)
        // TLS + NLA（CredSSP）：服务端不支持时由协议栈回落到旧安全层
        .with_tls(true)
        .with_credssp(true)
        .with_color_depth(opts.color_depth)
        // 画质：关闭有损压缩 = 画面无损但带宽大；开启 = 带宽省、画质略损
        .with_lossy_compression(opts.lossy_compression)
        // 远端会话的显示缩放（DPI 百分比）：100 = 跟远端默认 DPI，
        // 匹配显示器时传本机显示器的缩放（Retina 为 200）
        //
        // 写进握手的 `desktopScaleFactor`：服务端据此决定远端界面的大小，
        // 200 表示远端界面与本机 Retina 屏上的物理大小一致。
        //
        // 这里**不能**用 `deviceScaleFactor`：协议栈只接受 100/140/180，
        // 传 200 会让整条连接直接失败（"invalid device scale factor"）；
        // 而且它是「显示器物理像素密度」，与 DPI 不是一回事。
        // 对标 motty（`internal/rdpcore/client.go`）：它同样只发
        // `DesktopScaleFactor`，设备缩放留 0 由协议栈按 100 填。
        .with_desktop_scale_factor(opts.desktop_scale_factor)
        // 桌面的物理尺寸（毫米）：服务端据此把远端界面缩放到与本机一致的
        // 物理大小（对标 motty `internal/rdpcore/client.go`）。超出 10~10000
        // 毫米的值服务端会忽略。
        .with_desktop_physical_size(
            physical_size_mm(opts.desktop_width, opts.desktop_scale_factor),
            physical_size_mm(opts.desktop_height, opts.desktop_scale_factor),
        )
        // 剪贴板共享（CLIPRDR）：走系统剪贴板后端，远端复制即本机可粘
        .with_clipboard(if opts.clipboard {
            ironrdp_client::config::ClipboardType::Enable
        } else {
            ironrdp_client::config::ClipboardType::Disable
        })
        // H.264 解码器：图形通道要靠它把服务端合成的画面解出来。
        // 解码器起不来时协议栈会退回「无 AVC」的能力集，服务端改用位图 +
        // Alpha 通道下发窗口——Windows 的 Mica 窗口就带着 alpha 下来，
        // 客户端合成后看着是半透明的（背景透出来）。这里自建工厂并记录结果。
        .with_h264_decoder(Some(h264_factory()));
    // 图形通道（RDPEGFX / AVC）：**默认开启**，与 motty 一致。
    //
    // 服务端用 H.264 把桌面压成视频流下发：一次变化就是**整片画面**，
    // 而不是位图通道那种一块一块的小更新——「一格一格刷」的根源就在那。
    // 需要对比位图通道时用 RHOST_RDP_AVC=0 关掉。
    let builder = if avc_enabled() {
        log::info!(
            "RDP 图形通道：图形通道（RDPEGFX），只通告 AVC420 能力集（V8.1），服务端不会发 AVC444"
        );
        builder.with_graphics_pipeline(true)    } else {
        log::info!("RDP 图形通道：位图（逐块更新，画面无损但会一块一块刷）");
        builder.with_graphics_pipeline(false)
    };
    builder.build().map_err(|e| format!("RDP 配置无效: {e}"))
}

/// 像素数 → 毫米：按缩放档位算出的 DPI 换算
///
/// DPI = 96 × 缩放百分比 / 100（Windows 的基准是 96 DPI @ 100%）。
fn physical_size_mm(pixels: u16, scale_percent: u32) -> u32 {
    let dpi = 96.0 * f64::from(scale_percent) / 100.0;
    if dpi <= 0.0 {
        return 0;
    }
    (f64::from(pixels) * 25.4 / dpi).round() as u32
}

/// 是否启用 AVC（H.264）图形通道
///
/// 默认开启（与 motty 一致）；设 `RHOST_RDP_AVC=0` 可临时关掉对比位图通道。
fn avc_enabled() -> bool {
    std::env::var("RHOST_RDP_AVC")
        .map(|v| v != "0" && !v.is_empty())
        .unwrap_or(true)
}

/// H.264 解码器工厂：Windows 用系统自带的 Media Foundation（硬件解码）
///
/// 对标 motty（`internal/desktop/rdp/h264.go`）：它走的是系统解码器
/// （hwmediacodec / VideoToolbox）。Windows 上的 Media Foundation 是**硬件**解码，
/// 比 bundled OpenH264（软件解码）快得多，画面路径（解码 → 上屏）里解码占大头，
/// 所以 Windows 保持系统解码器；macOS / Linux 用 bundled OpenH264。
///
/// 需要对比时用 `RHOST_RDP_H264=openh264` 切到 bundled 版本。
///
/// > 排查「Windows 画面花屏」时一度怀疑过解码器（切到 OpenH264 后画面依旧花）。
/// > 实测后端帧缓冲落盘是**干净**的——花屏出在前端的画布路径，与解码无关。
/// > 这里仍保留切换开关，便于对比不同解码器的画面与性能。
fn base_h264_factory() -> ironrdp_client::h264::H264DecoderFactory {
    #[cfg(windows)]
    {
        if std::env::var("RHOST_RDP_H264")
            .map(|v| v.eq_ignore_ascii_case("openh264"))
            .unwrap_or(false)
        {
            log::info!("RDP H.264 解码器：bundled OpenH264（对比模式）");
            return ironrdp_client::h264::H264DecoderFactory::openh264();
        }
        log::info!("RDP H.264 解码器：系统 Media Foundation");
        return ironrdp_client::h264::H264DecoderFactory::media_foundation();
    }
    #[cfg(not(windows))]
    {
        log::info!("RDP H.264 解码器：bundled OpenH264");
        ironrdp_client::h264::H264DecoderFactory::openh264()
    }
}

/// H.264 解码器工厂：**只解 AVC420** 的包装
///
/// 协议栈按「解码器能不能交出 YUV 平面」决定通告哪些图形通道能力集：
/// 能交就通告 v10.x——按 MS-RDPEGFX 2.2.3.3，那等于宣告支持
/// AVC444/AVC444v2；不能交就只通告 v8.1(AVC420) 与 v8。服务端会挑它收到的
/// **最 capable** 的一档，于是改发 AVC444/AVC444v2。那条解码路径上游自己
/// 都标着「UNTESTED：对 Windows 服务端没有验证过，色度 V 的位置可能不对」
/// （`ironrdp-egfx/src/avc444.rs` 的 `v2_view_width`），画面会整片错色——
/// 远看就是一片方块。
///
/// 对标 motty（`internal/rdpcore/protocol/egfx/egfx.go` 的
/// `SendCapsAdvertise`）：它的解码器只解 AVC420，于是**只**通告
/// v8.1(AVC420) 与 v8，服务端因此只用最简单、验证得最充分的那条路。
/// 这里用同一手法：把 `supports_yuv420` 报成 false，让协议栈把 v10.x
/// 那一整族能力集过滤掉。
///
/// 解码本身仍然取 YUV 平面，用 MS-RDPEGFX 3.3.8.3.1 规定的 BT.709 全范围
/// 公式转成 RGBA——与协议栈图形通道自己转出来的颜色完全一致，画面不会有
/// 任何色偏。
fn h264_factory() -> ironrdp_client::h264::H264DecoderFactory {
    let base = base_h264_factory();
    ironrdp_client::h264::H264DecoderFactory::new(move || {
        base.create().map(|inner| {
            Box::new(Avc420Only {
                inner,
                scratch: Yuv420Frame::default(),
            }) as Box<dyn H264Decoder>
        })
    })
}

/// 只解 AVC420 的解码器包装（见 [`h264_factory`]）
struct Avc420Only {
    /// 平台解码器（OpenH264 / Media Foundation）
    inner: Box<dyn H264Decoder>,
    /// 复用的 YUV 平面，避免每帧重新分配
    scratch: Yuv420Frame,
}

impl H264Decoder for Avc420Only {
    /// 解一帧：取 YUV 平面，按 MS-RDPEGFX 的色彩变换转成 RGBA
    ///
    /// 解出来的尺寸可能比远端 surface 大（宏块 16×16 对齐），由协议栈裁剪。
    fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
        // 平台解码器支持复用平面时（OpenH264 覆写了 decode_yuv420_into）
        // 直接解进复用的 scratch 平面，省掉每帧一次整屏分配；不支持的
        // （Media Foundation）走 trait 默认实现，会新分配一份 YUV 平面。
        self.inner.decode_yuv420_into(data, &mut self.scratch)?;
        let picture = &self.scratch;
        let (w, h) = (usize::from(picture.width()), usize::from(picture.height()));
        let Some(bytes) = w.checked_mul(h).and_then(|n| n.checked_mul(4)) else {
            return Err(DecoderError::msg("H.264 画面尺寸过大，无法转成 RGBA"));
        };
        let mut rgba = vec![0u8; bytes];
        // 逐行转 BGRA/RGBA：相邻两个像素共用一组 U/V，色度项查表（按 U/V
        // 各一张 256 项的定标表，编译期常量），每像素只做加法、移位与
        // clamp，最后按 32 位打包一次写 4 字节。整屏 1080p 每帧 200 万像素，
        // 这是解码后最大的 CPU 开销。
        let (du_tab, dg_u_tab, dv_tab, dg_v_tab) = &CHROMA_TABLES;
        for row in 0..h {
            let (Some(luma), Some(u), Some(v)) =
                (picture.luma_row(row), picture.u_row(row / 2), picture.v_row(row / 2))
            else {
                break;
            };
            let out_row = &mut rgba[row * w * 4..(row + 1) * w * 4];
            let mut x = 0usize;
            while x < w {
                let uc = usize::from(u[x / 2]);
                let vc = usize::from(v[x / 2]);
                let du = du_tab[uc];
                let dv = dv_tab[vc];
                let dg = dg_u_tab[uc] + dg_v_tab[vc];
                let pair_end = (x + 1).min(w);
                for px_idx in x..pair_end {
                    let luma = 256 * i32::from(luma[px_idx]);
                    let r = clamp_channel((luma + dv) >> 8);
                    let g = clamp_channel((luma + dg) >> 8);
                    let b = clamp_channel((luma + du) >> 8);
                    let packed = u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16) | 0xff00_0000;
                    let off = px_idx * 4;
                    out_row[off..off + 4].copy_from_slice(&packed.to_le_bytes());
                }
                x = pair_end;
            }
        }
        Ok(DecodedFrame::new(rgba, w as u32, h as u32))
    }

    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        self.inner.decode_yuv420(data)
    }

    /// **报 false**：让协议栈只通告 AVC420 的能力集（见 [`h264_factory`]）
    fn supports_yuv420(&self) -> bool {
        false
    }

    /// 解码器起不来就如实说：协议栈据此完全不通告 AVC 能力集
    fn wait_until_ready(&mut self) -> bool {
        self.inner.wait_until_ready()
    }

    fn reset(&mut self) {
        self.inner.reset();
    }
}

/// 色度定标表：BT.709 全范围，256 项 U/V 各自对应的 R/B 偏移与 G 的 U/V 分量
///
/// 编译期常量：解码热路径里每对像素直接查表，避免乘法与每帧重建表。
const CHROMA_TABLES: ([i32; 256], [i32; 256], [i32; 256], [i32; 256]) = {
    let mut du = [0i32; 256];
    let mut dg_u = [0i32; 256];
    let mut dv = [0i32; 256];
    let mut dg_v = [0i32; 256];
    let mut i = 0usize;
    while i < 256 {
        let c = i as i32 - 128;
        du[i] = 475 * c;
        dg_u[i] = -48 * c;
        dv[i] = 403 * c;
        dg_v[i] = -120 * c;
        i += 1;
    }
    (du, dg_u, dv, dg_v)
};

/// YUV → RGBA：MS-RDPEGFX 3.3.8.3.1 规定的 BT.709 全范围变换
///
/// 与协议栈图形通道自己用的公式一致（`ironrdp_egfx::avc444::yuv_to_rgba`）。
/// 热路径（`Avc420Only::decode`）已把同一公式展开成按像素对计算的形式，
/// 这里保留逐像素参考实现供测试比对。
#[cfg(test)]
fn yuv_to_rgba(y: u8, u: u8, v: u8) -> [u8; 4] {
    let luma = 256 * i32::from(y);
    let u = i32::from(u) - 128;
    let v = i32::from(v) - 128;
    [
        clamp_channel((luma + 403 * v) >> 8),
        clamp_channel((luma - 48 * u - 120 * v) >> 8),
        clamp_channel((luma + 475 * u) >> 8),
        0xff,
    ]
}

/// 夹到 0..=255
#[inline]
fn clamp_channel(value: i32) -> u8 {
    value.clamp(0, 255) as u8
}

/// 出帧节奏：把一段时间内到达的变化合成一帧
///
/// 协议栈把画面切成小块逐个送来（AVC 通道是 64×64 的方块，位图通道是 128 行的
/// 横条）；每来一块就编码一帧、传一帧，渲染侧就得跟着重画一次——画面于是
/// 「一格一格」地变。
///
/// 这里按两档节奏合并：
///
/// - **普通交互**（包括滚动、拖窗口这类大范围更新）：最后一块到达后再等
///   3ms 静默就出帧，最晚从第一块算起 16ms（≈60 帧/秒）。把同一批网络包
///   里的相邻脏块并进一帧，又不会明显增加延迟；空闲时不排任何定时器，
///   也就不会有轮询。
/// - **首屏照料**（刚连上、刚换分辨率，服务端还在把第一幅画面拆成多批送来）：
///   若按 16ms 出帧，屏幕上就只出现刚拼好的一排格子，看起来像格子一帧一帧
///   刷过去。这一档给更宽的合并窗口（静默 12ms / 最多 100ms），并在本批
///   累计脏区基本拼满整屏（≥85%）后立刻出帧——画面整片出现，而不是逐排补。
///
/// 首屏照料**不是**「拼完整过一次就退出」：服务端在尺寸变化后第一条更新往往
/// 就是整屏快照（覆盖 100%），按覆盖退出的结果是登录页真正逐块到达的那些
/// 更新全走普通档，首屏档形同虚设。退出条件按时间/静默走：首屏整屏呈现过
/// 之后静默满 [`INITIAL_SETTLE`]，或首屏照料超过 [`INITIAL_WINDOW`] 兜底窗口。
/// 之后即便整屏重绘（滚动、拖窗口）也走普通档——不能把持续的大范围更新
/// 压成 10 帧/秒，那正是「不跟手」的来源。
const QUIET_GAP: Duration = Duration::from_millis(3);
const MAX_HOLD: Duration = Duration::from_millis(16);
const LARGE_QUIET_GAP: Duration = Duration::from_millis(12);
const LARGE_MAX_HOLD: Duration = Duration::from_millis(100);
/// 本批累计脏区覆盖率达到它，这一屏基本拼完整了，尽快出帧
const COMPLETE_COVERAGE: f64 = 0.85;
/// 首屏照料兜底窗口：连接/换分辨率后最多照顾这么久
const INITIAL_WINDOW: Duration = Duration::from_secs(8);
/// 首屏整屏呈现过之后，静默这么久没有新变化就退出首屏照料
const INITIAL_SETTLE: Duration = Duration::from_millis(300);
/// 通道满之后隔多久再试送扣住的帧
const RETRY_GAP: Duration = Duration::from_millis(5);
/// `DesktopSize` 之后等真实像素块的兜底时间：服务端迟迟不发整屏重刷时，
/// 到点把 resize 留下的空白画面发出去，别一直停在旧画面/全黑
const BLANK_GUARD: Duration = Duration::from_millis(300);

/// 一批变化的合并状态
///
/// 每次收到画面更新都调用 [`Batch::note`] 重算 `flush_at`；定时器到点出帧后
/// 调 [`Batch::finish`] 清空。
struct Batch {
    /// 本批第一块变化到达的时刻（用来兜住最大等待）
    first: Option<Instant>,
    /// 本批最近一块变化到达的时刻（用来算静默间隙）
    last: Option<Instant>,
    /// 本批累计见过的最大脏区覆盖率（比例只会随合并越来越大）
    coverage: f64,
    /// 下一帧的发出时刻
    flush_at: Option<Instant>,
    /// 刚连上/刚换分辨率：还在首屏照料期
    initial_pending: bool,
    /// 首屏照料起点（兜底窗口）
    initial_at: Instant,
    /// 最近一次收到变化的时刻（**不**随出帧清空：用来判断静默）
    last_note: Option<Instant>,
    /// 首屏已经整屏呈现过至少一次
    initial_full: bool,
}

impl Batch {
    fn new(now: Instant) -> Self {
        Self {
            first: None,
            last: None,
            coverage: 0.0,
            flush_at: None,
            initial_pending: true,
            initial_at: now,
            last_note: Some(now),
            initial_full: false,
        }
    }

    /// 记入一块新变化；`coverage` 是合入后画面缓冲的累计脏区比例
    fn note(&mut self, now: Instant, coverage: f64) {
        // 退出首屏照料：兜底窗口到了，或者首屏整屏已经呈现过且静默了一段
        // （这时新来的变化属于之后的交互，不能再享受首屏的大合并窗口）。
        if self.initial_pending {
            let timed_out = now.saturating_duration_since(self.initial_at) >= INITIAL_WINDOW;
            let quiet = self
                .last_note
                .map(|at| now.saturating_duration_since(at) >= INITIAL_SETTLE)
                .unwrap_or(false);
            if timed_out || (self.initial_full && quiet) {
                self.initial_pending = false;
            }
        }
        self.last_note = Some(now);
        let first = *self.first.get_or_insert(now);
        self.last = Some(now);
        self.coverage = self.coverage.max(coverage);
        let complete = self.coverage >= COMPLETE_COVERAGE;
        let large = self.initial_pending;
        let (quiet, max_hold) = if large && !complete {
            (LARGE_QUIET_GAP, LARGE_MAX_HOLD)
        } else {
            (QUIET_GAP, MAX_HOLD)
        };
        let deadline = (now + quiet).min(first + max_hold);
        self.flush_at = Some(deadline);
    }

    /// 首屏/尺寸变化：重新进入「首屏照料」并丢弃上一批未发完的变化
    fn restart_initial(&mut self, now: Instant) {
        self.initial_pending = true;
        self.initial_at = now;
        self.initial_full = false;
        self.last_note = Some(now);
        self.first = None;
        self.last = None;
        self.coverage = 0.0;
        self.flush_at = None;
    }

    /// 出帧完成：清空本批；本批已覆盖整屏时记下「首屏整屏已呈现」
    ///
    /// **不再**因为一批覆盖率达到 85% 就退出首屏照料（见文件顶部说明与
    /// [`INITIAL_SETTLE`]）：退出只由静默时间与兜底窗口决定。
    fn finish(&mut self) {
        if self.initial_pending && self.coverage >= COMPLETE_COVERAGE {
            self.initial_full = true;
        }
        self.first = None;
        self.last = None;
        self.coverage = 0.0;
        self.flush_at = None;
    }
}

/// 定时器醒来时这一批是否到期：只认 `flush_at`，统计周期到点不算
fn flush_due(batch: &Batch, now: Instant) -> bool {
    batch.flush_at.is_some_and(|at| now >= at)
}

/// 试图把一帧送进画面通道的结果
enum SendOutcome {
    Sent,
    /// 通道满：帧原样退回，由调用方扣着下次再试（画面帧不能丢）
    Full(Vec<u8>),
    Closed,
}

fn try_send_frame(frames: &tokio::sync::mpsc::Sender<Vec<u8>>, payload: Vec<u8>) -> SendOutcome {
    match frames.try_send(payload) {
        Ok(()) => SendOutcome::Sent,
        Err(tokio::sync::mpsc::error::TrySendError::Full(p)) => SendOutcome::Full(p),
        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => SendOutcome::Closed,
    }
}

/// 输出事件循环：把协议事件翻译成画面帧 / RTT / 指针形状。
///
/// 返回 Some(原因) 表示会话异常结束，None 表示正常收尾。
async fn event_loop(
    mut out_rx: ironrdp_client::output_channel::OutputEventReceiver,
    frame: Arc<Mutex<DesktopFrame>>,
    frames: tokio::sync::mpsc::Sender<Vec<u8>>,
    rtt: tokio::sync::mpsc::Sender<Vec<u8>>,
    pointer: tokio::sync::mpsc::Sender<Vec<u8>>,
    result_tx: tokio::sync::mpsc::Sender<Result<(), String>>,
    trace: ConnectTrace,
    inplace_resize: Arc<std::sync::atomic::AtomicBool>,
) -> Option<String> {
    // 待发帧：通道满时先扣着，下一拍再送。画面帧不能丢，丢了就留下旧画面。
    let mut pending: Option<Vec<u8>> = None;
    // 待发帧重试时刻：通道满之后隔一小段再试，不干等下一个变化
    let mut retry_at: Option<Instant> = None;
    // 本批变化的合并状态（下一帧的发出时刻跟着它走）
    let mut batch = Batch::new(Instant::now());
    // DesktopSize 之后的空白兜底到点时刻（收到真实像素块就取消）
    let mut blank_guard: Option<Instant> = None;
    // 流量统计：每 5 秒打一条，用来判断「慢」是带宽不够还是渲染跟不上
    let mut stat_events: u64 = 0;
    let mut stat_frames: u64 = 0;
    let mut stat_bytes: u64 = 0;
    let mut stat_at = Instant::now();
    // 诊断：合成一帧各环节的耗时与帧间隔，用来定位「慢」到底卡在哪
    let mut stat_encode_ms: u64 = 0;
    let mut stat_send_ms: u64 = 0;
    let mut stat_full: u64 = 0;
    let mut stat_gap_max_ms: u64 = 0;
    let mut stat_gap_sum_ms: u64 = 0;
    let mut last_flush_at = Instant::now();
    loop {
        // 唤醒点：本批出帧时刻（有扣住的待发帧时不催新帧）、待发帧重试时刻、
        // 空白兜底、统计周期（5s）——取最早
        let stat_deadline = stat_at + Duration::from_secs(5);
        let next = [
            if pending.is_none() { batch.flush_at } else { None },
            retry_at,
            blank_guard,
            Some(stat_deadline),
        ]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(stat_deadline);
        let timer = async move {
            tokio::time::sleep_until(next.into()).await
        };
        tokio::select! {
            event = out_rx.recv() => {
                let Some(event) = event else { break };
                match event {
                    RdpOutputEvent::DesktopUpdate(update) => {
                        let (buffer, width, height, region) = update.into_parts();
                        let w = width.get();
                        let h = height.get();
                        let rect = Rect::new(region.left, region.top, region.width(), region.height());
                        stat_events += 1;
                        let now = Instant::now();
                        // 收到真实像素块：DesktopSize 留下的空白兜底取消
                        blank_guard = None;
                        let coverage = {
                            let mut f = frame.lock().await;
                            if f.size() != (w, h) {
                                // 尺寸变了：先清掉 resize 留下的「整屏全黑」脏区，
                                // 让接下来的真实像素块从零开始累计覆盖；否则它会被
                                // 当成「整屏已拼完」立刻出帧，又回到逐块刷画面。
                                f.resize(w, h);
                                let _ = f.take_dirty();
                                batch.restart_initial(now);
                            }
                            // 线路像素本身就是 BGRA，直接入帧（不用逐像素换通道）
                            f.put_rect(rect, bgra_bytes(&buffer));
                            f.dirty_coverage()
                        };
                        // 变化先攒进画面缓冲；按小变化/大范围重绘两档节奏合并出帧
                        batch.note(now, coverage);
                    }
                    RdpOutputEvent::Image {
                        buffer,
                        width,
                        height,
                    } => {
                        // 整帧快照（未开启变化区域投递时的兜底）
                        let (w, h) = (width.get(), height.get());
                        let now = Instant::now();
                        blank_guard = None;
                        let coverage = {
                            let mut f = frame.lock().await;
                            if f.size() != (w, h) {
                                // 尺寸变了：和 DesktopUpdate 分支一致，清掉 resize
                                // 留下的整屏空白并重新进入首屏照料
                                f.resize(w, h);
                                let _ = f.take_dirty();
                                batch.restart_initial(now);
                            }
                            f.put_rect(Rect::new(0, 0, w, h), bgra_bytes(&buffer));
                            f.dirty_coverage()
                        };
                        batch.note(now, coverage);
                    }
                    RdpOutputEvent::DesktopSize(size) => {
                        {
                            let mut f = frame.lock().await;
                            f.resize(size.width, size.height);
                            // resize 标出的「整屏全黑」脏区不直接发：紧接着服务端
                            // 会重刷整屏，先发黑帧只会闪一下；清空后让真实像素
                            // 块重新累计，凑成整屏再呈现。
                            let _ = f.take_dirty();
                        }
                        // 远端换了分辨率：按首屏对待（下一段是整屏重刷）
                        let now = Instant::now();
                        batch.restart_initial(now);
                        blank_guard = Some(now + BLANK_GUARD);
                        // 连接轨迹：服务端已下发桌面尺寸（下一段是能力协商与激活）
                        trace.advance(&format!("远端 {}×{}", size.width, size.height));
                    }
                    RdpOutputEvent::Connected => {
                        // 连接轨迹：客户端已确认激活，连接建立（下一段是首帧画面）
                        trace.advance("连接已建立");
                        batch.restart_initial(Instant::now());
                        let _ = result_tx.send(Ok(())).await;
                    }
                    RdpOutputEvent::Authentication {
                        certificate,
                        kerberos,
                    } => {
                        // 连接轨迹：TLS 握手与 CredSSP/NLA 认证都过了
                        let detail = match (certificate, kerberos) {
                            (true, true) => "TLS + Kerberos 认证通过",
                            (true, false) => "TLS + NLA 认证通过",
                            (false, _) => "标准 RDP 安全层（未加密）",
                        };
                        trace.advance(detail);
                    }
                    RdpOutputEvent::NetworkCharacteristics {
                        average_rtt_ms,
                        base_rtt_ms,
                        ..
                    } => {
                        // 服务端自报的网络特征（RDPBCGR）：给前端显示链路延迟
                        let _ = base_rtt_ms;
                        let json = serde_json::json!({ "ms": average_rtt_ms }).to_string();
                        let _ = rtt.send(json.into_bytes()).await;
                    }
                    RdpOutputEvent::PointerDefault => {
                        let _ = pointer.send(pointer_payload_default()).await;
                    }
                    RdpOutputEvent::PointerHidden => {
                        let _ = pointer.send(pointer_payload_header(1, 0, 0, 0, 0)).await;
                    }
                    RdpOutputEvent::PointerBitmap(pointer_shape) => {
                        let mut payload = pointer_payload_header(
                            2,
                            pointer_shape.width,
                            pointer_shape.height,
                            pointer_shape.hotspot_x,
                            pointer_shape.hotspot_y,
                        );
                        payload.extend_from_slice(&pointer_shape.bitmap_data);
                        let _ = pointer.send(payload).await;
                    }
                    RdpOutputEvent::ConnectionFailure(err) => {
                        let detail = error_chain(&err);
                        log::warn!("RDP 连接失败（错误链）：{detail}");
                        let msg = friendly_connect_error(&detail);
                        trace.fail(&msg);
                        let _ = result_tx.send(Err(msg.clone())).await;
                        return Some(msg);
                    }
                    RdpOutputEvent::Terminated(reason) => {
                        let text = friendly_reason(&format!("{reason:?}"));
                        trace.fail(&text);
                        let _ = result_tx.send(Err(text.clone())).await;
                        return Some(text);
                    }
                    RdpOutputEvent::DisplayResizeFallback(reason) => {
                        // 会话内改分辨率没成，退回整条重连。
                        // 记清楚原因：显示控制通道没建起来 / 服务端没在 3 秒内
                        // 回能力 PDU / 服务端没重新激活会话——三者对应的修法不同。
                        let detail = match reason {
                            ironrdp_client::rdp::DisplayResizeFallbackReason::DisplayControlUnavailable => {
                                "显示控制通道不可用（服务端没建这条动态通道）"
                            }
                            ironrdp_client::rdp::DisplayResizeFallbackReason::CapabilitiesTimedOut => {
                                "服务端 3 秒内没回显示控制能力 PDU"
                            }
                            ironrdp_client::rdp::DisplayResizeFallbackReason::ReactivationTimedOut => {
                                "服务端收到请求但没重新激活会话"
                            }
                        };
                        log::warn!("改分辨率走整条重连：{detail}");
                        // 这台服务端不会按规矩重新激活会话：以后改尺寸直接断开重连，
                        // 不再每次都先白等 3 秒超时。
                        inplace_resize.store(false, std::sync::atomic::Ordering::Relaxed);
                    }
                    RdpOutputEvent::AutoReconnecting {
                        attempt,
                        maximum_attempts,
                        response,
                        ..
                    } => {
                        // 带 cookie 重连回原会话：不必重新登录，远端开着的程序还在
                        log::info!("连接中断，带会话 cookie 重连（第 {attempt}/{maximum_attempts} 次）");
                        // 宿主不介入，直接同意继续
                        let _ = response.send(ironrdp_client::rdp::AutoReconnectDecision::Continue);
                    }
                    RdpOutputEvent::AutoReconnected => {
                        log::info!("已接回原会话（无需重新登录）");
                    }
                    _ => {}
                }
            }
            _ = timer => {
                let now = Instant::now();
                // 统计周期到了：有变化才打一条（空闲时刷屏没意义）。
                // 这里**只**做统计，不截断还没到期的合并窗口——统计 tick
                // 正好落在首屏/普通批次的等待中间时，以前会直接把半成品发出去。
                if now >= stat_at + Duration::from_secs(5) {
                    let secs = stat_at.elapsed().as_secs_f64().max(0.001);
                    if stat_events > 0 {
                        log::info!(
                            "RDP 画面流量：{:.1}s 内 {} 次画面更新 → 合成画面 {} 帧 / {:.1} 帧每秒，载荷 {:.1} KB/s｜合成耗时 {}ms 投递 {}ms 通道满 {} 次｜帧间隔 平均 {}ms 最大 {}ms",
                            secs,
                            stat_events,
                            stat_frames,
                            stat_frames as f64 / secs,
                            stat_bytes as f64 / secs / 1024.0,
                            stat_encode_ms,
                            stat_send_ms,
                            stat_full,
                            if stat_frames > 0 {
                                stat_gap_sum_ms / stat_frames
                            } else {
                                0
                            },
                            stat_gap_max_ms,
                        );
                    }
                    stat_events = 0;
                    stat_frames = 0;
                    stat_bytes = 0;
                    stat_encode_ms = 0;
                    stat_send_ms = 0;
                    stat_full = 0;
                    stat_gap_sum_ms = 0;
                    stat_gap_max_ms = 0;
                    stat_at = now;
                }
                // 空白兜底：换了分辨率后服务端迟迟没发真实像素块，
                // 把 resize 留下的整屏空白发出，别一直停在旧画面/全黑。
                if blank_guard.is_some_and(|at| now >= at) {
                    blank_guard = None;
                    let (invalidated, coverage) = {
                        let mut f = frame.lock().await;
                        if f.size() != (0, 0) && f.dirty_coverage() == 0.0 {
                            f.invalidate_all();
                            (true, f.dirty_coverage())
                        } else {
                            (false, 0.0)
                        }
                    };
                    if invalidated {
                        batch.note(now, coverage);
                    }
                }
                // 通道里扣着的上一帧先送：它比新合成的帧更早，不能丢
                if let Some(payload) = pending.take() {
                    let t1 = Instant::now();
                    match try_send_frame(&frames, payload) {
                        SendOutcome::Sent => retry_at = None,
                        SendOutcome::Full(p) => {
                            stat_full += 1;
                            pending = Some(p);
                            retry_at = Some(now + RETRY_GAP);
                        }
                        SendOutcome::Closed => return Some("画面通道已关闭".to_string()),
                    }
                    stat_send_ms += t1.elapsed().as_millis() as u64;
                }
                // 本批到期才合成下一帧：统计 tick、重试 tick 都不能截断
                // 未到期的合并窗口（到期判断只看这一批自己的 flush_at）
                if pending.is_none() && flush_due(&batch, now) {
                    batch.finish();
                    let t0 = Instant::now();
                    let mut f = frame.lock().await;
                    let payload = crate::desktop::encode_update(&mut f);
                    drop(f);
                    stat_encode_ms += t0.elapsed().as_millis() as u64;
                    if let Some(payload) = payload {
                        stat_frames += 1;
                        stat_bytes += payload.len() as u64;
                        // 帧间隔：离上一次出帧过了多久（这一段是「等变化」还是「被拖慢」）
                        let gap = last_flush_at.elapsed().as_millis() as u64;
                        stat_gap_sum_ms += gap;
                        stat_gap_max_ms = stat_gap_max_ms.max(gap);
                        last_flush_at = Instant::now();
                        let t1 = Instant::now();
                        match try_send_frame(&frames, payload) {
                            SendOutcome::Sent => retry_at = None,
                            SendOutcome::Full(p) => {
                                stat_full += 1;
                                pending = Some(p);
                                retry_at = Some(now + RETRY_GAP);
                            }
                            SendOutcome::Closed => return Some("画面通道已关闭".to_string()),
                        }
                        stat_send_ms += t1.elapsed().as_millis() as u64;
                    }
                }
            }
        }
    }
    None
}

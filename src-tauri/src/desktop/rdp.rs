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

use ironrdp_client::config::{ConfigBuilder, Destination};
use ironrdp_client::output_channel::output_channel;
use ironrdp_client::rdp::{RdpClient, RdpInputEvent, RdpOutputEvent};
use ironrdp_pdu::geometry::Rectangle;
use ironrdp_pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};
use ironrdp_pdu::input::mouse::{MousePdu, PointerFlags};
use smallvec::SmallVec;
use tokio::sync::Mutex;

use crate::desktop::{keysym, DesktopFrame, DesktopInfo, DesktopInput, DesktopSession, Rect};

/// RDP 连接选项（对标 motty 的「画质与带宽」类设置）
#[derive(Debug, Clone, Copy)]
pub struct RdpOptions {
    /// 颜色深度：32 / 16 / 8 位
    pub color_depth: u32,
    /// 是否开启有损压缩（画质与带宽的取舍）
    pub lossy_compression: bool,
    /// 设备缩放（百分比）：100 = 100%，200 = Retina
    pub device_scale_factor: u32,
}

impl Default for RdpOptions {
    fn default() -> Self {
        Self {
            color_depth: 32,
            lossy_compression: false,
            device_scale_factor: 100,
        }
    }
}

/// RDP 会话
pub struct RdpSession {
    info: DesktopInfo,
    frame: Arc<Mutex<DesktopFrame>>,
    /// 输入发送端（键鼠事件灌回协议栈）
    input: ironrdp_client::rdp::RdpInputSender,
}

impl RdpSession {
    /// 建立 RDP 会话并返回句柄
    ///
    /// `host`/`port` 是目标地址，`username`/`password` 是 Windows 账号凭据。
    pub async fn connect(
        host: &str,
        port: u16,
        username: &str,
        password: &str,
        opts: RdpOptions,
        frames: tokio::sync::mpsc::Sender<Vec<u8>>,
        clipboard_tx: tokio::sync::mpsc::Sender<String>,
    ) -> Result<Self, String> {
        let builder = ConfigBuilder::new()
            .with_destination(Destination::from_parts(host, port))
            .with_username(username)
            .with_password(password)
            .with_desktop_width(1280)
            .with_desktop_height(800)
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
            // 远端会话的显示缩放（百分比）：100 = 跟远端默认 DPI，
            // 匹配显示器时传本机显示器的缩放（Retina 为 200）
            .with_device_scale_factor(opts.device_scale_factor);
        let config = builder.build().map_err(|e| format!("RDP 配置无效: {e}"))?;

        let (out_tx, mut out_rx) = output_channel(64);
        // with_desktop_updates：只要变化区域，不要整帧快照
        let client = RdpClient::new(config, out_tx).with_desktop_updates();
        let input = client.input_sender();

        let frame = Arc::new(Mutex::new(DesktopFrame::new()));
        let info = DesktopInfo {
            protocol: "RDP".to_string(),
            name: host.to_string(),
            // TLS 协商成功即为加密；未握手前先按加密对待（NLA 强制 TLS）
            encrypted: true,
            width: 0,
            height: 0,
        };

        // 协议栈在后台跑：输出事件转成画面帧。
        // 客户端的 future 不是 Send（内部跨 await 持有非 Send 状态），
        // 因此放进独立线程 + 自己的运行时，而不是 tokio::spawn。
        let frame_task = frame.clone();
        let frames_task = frames.clone();
        let _ = clipboard_tx;
        // 连接结果回传：握手成功或失败都要让调用方知道（否则前端只看到一片空白）
        let (result_tx, mut result_rx) = tokio::sync::mpsc::channel::<Result<(), String>>(1);
        std::thread::spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => {
                    log::error!("RDP 运行时创建失败: {e}");
                    return;
                }
            };
            rt.block_on(client.run());
        });
        tokio::spawn(async move {
            while let Some(event) = out_rx.recv().await {
                match event {
                    RdpOutputEvent::DesktopUpdate(update) => {
                        let (buffer, width, height, region) = update.into_parts();
                        let w = width.get();
                        let h = height.get();
                        let rect = Rect::new(region.left, region.top, region.width(), region.height());
                        let pixels = to_rgba(&buffer);
                        let mut f = frame_task.lock().await;
                        if f.size() != (w, h) {
                            f.resize(w, h);
                        }
                        f.put_rect(rect, &pixels);
                        if let Some(payload) = crate::desktop::encode_update(&mut f) {
                            let _ = frames_task.send(payload).await;
                        }
                    }
                    RdpOutputEvent::Image {
                        buffer,
                        width,
                        height,
                    } => {
                        // 整帧快照（未开启变化区域投递时的兜底）
                        let (w, h) = (width.get(), height.get());
                        let pixels = to_rgba(&buffer);
                        let mut f = frame_task.lock().await;
                        if f.size() != (w, h) {
                            f.resize(w, h);
                        }
                        f.put_rect(Rect::new(0, 0, w, h), &pixels);
                        if let Some(payload) = crate::desktop::encode_update(&mut f) {
                            let _ = frames_task.send(payload).await;
                        }
                    }
                    RdpOutputEvent::DesktopSize(size) => {
                        let mut f = frame_task.lock().await;
                        f.resize(size.width, size.height);
                        if let Some(payload) = crate::desktop::encode_update(&mut f) {
                            let _ = frames_task.send(payload).await;
                        }
                    }
                    RdpOutputEvent::Connected => {
                        let _ = result_tx.send(Ok(())).await;
                    }
                    RdpOutputEvent::ConnectionFailure(err) => {
                        log::warn!("RDP 连接失败: {err}");
                        let _ = result_tx.send(Err(format!("RDP 连接失败: {err}"))).await;
                        break;
                    }
                    RdpOutputEvent::Terminated(reason) => {
                        log::info!("RDP 会话结束: {reason:?}");
                        let _ = result_tx
                            .send(Err(format!("RDP 会话结束: {reason:?}")))
                            .await;
                        break;
                    }
                    _ => {}
                }
            }
        });

        // 等握手结果：成功即返回，失败把原因带回前端
        match tokio::time::timeout(std::time::Duration::from_secs(30), result_rx.recv()).await {
            Ok(Some(Ok(()))) => {}
            Ok(Some(Err(e))) => return Err(e),
            Ok(None) => return Err("RDP 连接未给出结果".to_string()),
            Err(_) => return Err("RDP 连接超时（30 秒）".to_string()),
        }

        Ok(Self {
            info,
            frame,
            input,
        })
    }
}

/// 0x00RRGGBB 像素 → RGBA 字节（前端按 RGBA 贴 ImageData，alpha 置不透明）
fn to_rgba(buffer: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(buffer.len() * 4);
    for px in buffer {
        let r = (px >> 16) & 0xff;
        let g = (px >> 8) & 0xff;
        let b = px & 0xff;
        out.push(r as u8);
        out.push(g as u8);
        out.push(b as u8);
        out.push(0xff);
    }
    out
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

/// 鼠标按钮掩码（RFB 口径：左 1 / 中 2 / 右 4）→ RDP 指针标志
fn pointer_flags(buttons: u8) -> PointerFlags {
    let mut flags = PointerFlags::MOVE;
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
                let pdu = MousePdu {
                    flags: pointer_flags(buttons),
                    number_of_wheel_rotation_units: 0,
                    x_position: x,
                    y_position: y,
                };
                RdpInputEvent::FastPath(SmallVec::from_iter([FastPathInputEvent::MouseEvent(pdu)]))
            }
            DesktopInput::Wheel { x, y, dx, dy } => {
                // 滚轮：垂直用 VERTICAL_WHEEL + 单位数；水平用 HORIZONTAL_WHEEL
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
                let pdu = MousePdu {
                    flags,
                    number_of_wheel_rotation_units: units,
                    x_position: x,
                    y_position: y,
                };
                RdpInputEvent::FastPath(SmallVec::from_iter([FastPathInputEvent::MouseEvent(pdu)]))
            }
            DesktopInput::Key { code, key, down } => {
                let mut flags = KeyboardFlags::empty();
                if !down {
                    flags |= KeyboardFlags::RELEASE;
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
                // fast-path 一批最多两个事件：按下 + 抬起，逐字符成对下发
                let mut events: SmallVec<[FastPathInputEvent; 2]> = SmallVec::new();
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
                    if events.len() == 2 {
                        let batch: SmallVec<[FastPathInputEvent; 2]> = events.drain(..).collect();
                        let _ = self.input.try_send(RdpInputEvent::FastPath(batch));
                    }
                }
                if !events.is_empty() {
                    let batch: SmallVec<[FastPathInputEvent; 2]> = events.drain(..).collect();
                    let _ = self.input.try_send(RdpInputEvent::FastPath(batch));
                }
                return Ok(());
            }
        };
        self.input
            .try_send(event)
            .map_err(|_| "RDP 会话已结束或输入队列已满".to_string())
    }

    fn set_clipboard(&self, text: &str) -> Result<(), String> {
        // 剪贴板通道未启用（ironrdp-cliprdr 可选特性）：首版不支持
        let _ = text;
        Ok(())
    }

    fn close(&self) {
        self.input.request_close();
    }

    /// 请求远端桌面改成指定尺寸（display control 通道）。
    ///
    /// 服务端不支持该通道时静默失败：画面按原尺寸缩放显示。
    fn resize(&self, width: u16, height: u16, scale_factor: u32) {
        let _ = self.input.try_send(RdpInputEvent::Resize {
            width,
            height,
            scale_factor,
            physical_size: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 像素转换出_不透明_rgba() {
        let out = to_rgba(&[0x00ff_0000]);
        assert_eq!(out, vec![0xff, 0x00, 0x00, 0xff]);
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
}

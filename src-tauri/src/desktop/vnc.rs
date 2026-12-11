//! VNC 后端：基于 `vnc-rs` 的 RFB 客户端。
//!
//! `vnc-rs` 是「协议引擎」：解码在后台任务里跑，出画面矩形、剪贴板与尺寸变化；
//! 键鼠事件从另一头灌进去。分工正好对上 Rhost 的结构——后端解码，前端渲染。
//!
//! 覆盖：RFB 3.3/3.7/3.8、None 与 VNC Authentication（DES）认证、
//! Apple Remote Desktop（安全类型 30，macOS 屏幕共享的账号+口令）、
//! Tight / ZRLE / Raw / CopyRect 编码。不支持 RA2/RA256、VeNCrypt/TLS、
//! Hextile/RRE（RFC 已标为过时）。
//!
//! 像素格式固定请求 32 位 BGRA：服务端不做格式转换；后端把线路的 BGRA 转成
//! RGBA 再下发（前端按 RGBA 贴画布）。

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::sync::Mutex;

use crate::desktop::{
    keysym, DesktopFrame, DesktopInfo, DesktopInput, DesktopSession, DesktopSnapshot, Rect,
};
use crate::ssh::session::BoxedStream;

/// RFB 鼠标按钮位掩码（RFC 6143 §7.5.5）
const BTN_LEFT: u8 = 1;
const BTN_MIDDLE: u8 = 2;
const BTN_RIGHT: u8 = 4;
const BTN_WHEEL_UP: u8 = 8;
const BTN_WHEEL_DOWN: u8 = 16;
const BTN_WHEEL_LEFT: u8 = 32;
const BTN_WHEEL_RIGHT: u8 = 64;

/// VNC 会话
pub struct VncSession {
    client: vnc::VncClient,
    frame: Arc<Mutex<DesktopFrame>>,
    info: DesktopInfo,
    /// 输入事件队列（保序：键鼠事件必须按序送达服务端）
    input_tx: mpsc::Sender<vnc::X11Event>,
    /// 远端剪贴板 → 前端
    clipboard_tx: mpsc::Sender<String>,
}

impl VncSession {
    /// 建立 VNC 会话：`stream` 是到 VNC 服务端的字节流（直连 TCP 或 SSH 通道）
    pub async fn connect(
        stream: BoxedStream,
        username: Option<String>,
        password: Option<String>,
        frames: mpsc::Sender<Vec<u8>>,
        clipboard_tx: mpsc::Sender<String>,
        exit_tx: mpsc::Sender<String>,
    ) -> Result<Self, String> {
        let pw = password.unwrap_or_default();
        let user = username.unwrap_or_default();
        let mut connector = vnc::VncConnector::new(stream)
            .set_auth_method({
                let pw = pw.clone();
                async move { Ok(pw) }
            })
            .add_encoding(vnc::VncEncoding::Zrle)
            .add_encoding(vnc::VncEncoding::Tight)
            .add_encoding(vnc::VncEncoding::CopyRect)
            .add_encoding(vnc::VncEncoding::Raw)
            .allow_shared(true)
            .set_pixel_format(vnc::PixelFormat::bgra());
        // Apple Remote Desktop（安全类型 30）：macOS 屏幕共享/远程管理用「账号+口令」
        // 认证，服务端版本串是 RFB 003.889。服务端不提供该类型时自动回退到
        // None / VNC 认证，所以普通 VNC 服务器不受影响。
        if !user.is_empty() {
            connector = connector.set_ard_credentials(user, pw);
        }
        let client = connector
            .build()
            .map_err(|e| format!("VNC 参数无效: {e}"))?
            .try_start()
            .await
            .map_err(|e| format!("VNC 握手失败: {e}"))?
            .finish()
            .map_err(|e| format!("VNC 连接失败: {e}"))?;

        let name = client.server_name().to_string();
        let frame = Arc::new(Mutex::new(DesktopFrame::new()));
        let (input_tx, input_rx) = mpsc::channel::<vnc::X11Event>(256);

        let info = DesktopInfo {
            protocol: "VNC".to_string(),
            name,
            // VNC 传统认证（DES）不加密传输：界面据此提示
            encrypted: false,
            width: 0,
            height: 0,
        };

        let session = Self {
            client: client.clone(),
            frame: frame.clone(),
            info: info.clone(),
            input_tx,
            clipboard_tx,
        };
        session.spawn_event_loop(client, frame, input_rx, frames, exit_tx);
        Ok(session)
    }

    /// 后台任务：拉引擎事件 → 更新画面 → 推帧给前端；同时收输入事件灌回引擎
    fn spawn_event_loop(
        &self,
        client: vnc::VncClient,
        frame: Arc<Mutex<DesktopFrame>>,
        mut input_rx: mpsc::Receiver<vnc::X11Event>,
        frames: mpsc::Sender<Vec<u8>>,
        exit_tx: mpsc::Sender<String>,
    ) {
        let clipboard_tx = self.clipboard_tx.clone();
        tokio::spawn(async move {
            // RFB 是请求驱动的：不主动要，服务端就不发画面。
            // 连上后先要一帧；每收到一帧就再要下一帧；空闲时定期续要（防丢帧）。
            let _ = client.input(vnc::X11Event::Refresh).await;
            let mut next_refresh = tokio::time::Instant::now() + Duration::from_millis(200);
            loop {
                tokio::select! {
                    // 前端回传的键鼠事件：保序灌入引擎
                    Some(ev) = input_rx.recv() => {
                        if client.input(ev).await.is_err() {
                            break;
                        }
                    }
                    // 引擎事件：画面矩形 / 尺寸 / 剪贴板
                    polled = client.poll_event() => {
                        match polled {
                            Ok(Some(ev)) => {
                                if !handle_event(&client, &frame, &frames, &clipboard_tx, &exit_tx, ev).await {
                                    break;
                                }
                                // 收到一帧就续要下一帧（连续更新）
                                let _ = client.input(vnc::X11Event::Refresh).await;
                            }
                            Ok(None) => {
                                // 暂无事件：定期续要（服务端丢帧或空闲时兜底）
                                if tokio::time::Instant::now() >= next_refresh {
                                    let _ = client.input(vnc::X11Event::Refresh).await;
                                    next_refresh = tokio::time::Instant::now() + Duration::from_millis(200);
                                }
                                // 短暂让出，避免空转占满 CPU
                                tokio::time::sleep(Duration::from_millis(8)).await;
                            }
                            Err(_) => break,
                        }
                    }
                }
            }
            let _ = client.close().await;
        });
    }
}

/// 处理一个引擎事件。返回 false 表示会话应当结束。
async fn handle_event(
    client: &vnc::VncClient,
    frame: &Arc<Mutex<DesktopFrame>>,
    frames: &mpsc::Sender<Vec<u8>>,
    clipboard_tx: &mpsc::Sender<String>,
    exit_tx: &mpsc::Sender<String>,
    ev: vnc::VncEvent,
) -> bool {
    match ev {
        vnc::VncEvent::RawImage(rect, data) => {
            // 线路格式是 BGRA（RFB 像素格式），转成 RGBA 再入帧：
            // 前端按 RGBA 贴 ImageData，不换会红蓝颠倒
            let rgba = bgra_to_rgba(&data);
            let mut f = frame.lock().await;
            f.put_rect(to_rect(rect), &rgba);
            if let Some(payload) = crate::desktop::encode_update(&mut f) {
                let _ = frames.send(payload).await;
            }
        }
        vnc::VncEvent::Copy(dst, src) => {
            let mut f = frame.lock().await;
            f.copy_rect(to_rect(dst), to_rect(src));
            if let Some(payload) = crate::desktop::encode_update(&mut f) {
                let _ = frames.send(payload).await;
            }
        }
        vnc::VncEvent::SetResolution(screen) => {
            let mut f = frame.lock().await;
            f.resize(screen.width, screen.height);
            if let Some(payload) = crate::desktop::encode_update(&mut f) {
                let _ = frames.send(payload).await;
            }
        }
        vnc::VncEvent::Text(text) => {
            let _ = clipboard_tx.send(text).await;
        }
        // 远端光标由服务端画进帧缓冲（未请求 cursor 伪编码）；Tight 的 JPEG
        // 子编码、响铃、多屏布局本版本不处理
        vnc::VncEvent::SetCursor(_, _)
        | vnc::VncEvent::JpegImage(_, _)
        | vnc::VncEvent::Bell
        | vnc::VncEvent::DesktopUpdate(_)
        | vnc::VncEvent::SetPixelFormat(_) => {}
        vnc::VncEvent::Error(msg) => {
            log::warn!("VNC 会话错误: {msg}");
            let _ = exit_tx.send(format!("VNC 会话错误: {msg}")).await;
            return false;
        }
        // 引擎新增事件类型时忽略即可（本版本不依赖）
        _ => {}
    }
    let _ = client;
    true
}

/// BGRA 字节流 → RGBA（逐像素交换蓝与红，alpha 统一置不透明）
///
/// alpha 必须在后端定死：前端贴图前不再逐像素补 alpha，
/// 省掉一整趟对每个像素的额外写入。
fn bgra_to_rgba(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; data.len()];
    for (i, px) in data.chunks_exact(4).enumerate() {
        let o = i * 4;
        out[o] = px[2]; // R
        out[o + 1] = px[1]; // G
        out[o + 2] = px[0]; // B
        out[o + 3] = 0xff; // A：RFB 像素是不透明的，服务端给 0 也要顶成不透明
    }
    out
}

fn to_rect(r: vnc::Rect) -> Rect {
    Rect::new(r.x, r.y, r.width, r.height)
}

impl DesktopSession for VncSession {
    fn info(&self) -> DesktopInfo {
        self.info.clone()
    }

    fn size(&self) -> (u16, u16) {
        // 尺寸在后台任务里更新，这里读缓存（用 try_lock 避免阻塞输入路径）
        match self.frame.try_lock() {
            Ok(f) => f.size(),
            Err(_) => (self.info.width, self.info.height),
        }
    }

    fn send_input(&self, ev: DesktopInput) -> Result<(), String> {
        let x11 = match ev {
            DesktopInput::Pointer { x, y, buttons } => {
                vnc::X11Event::PointerEvent(vnc::ClientMouseEvent {
                    position_x: x,
                    position_y: y,
                    bottons: buttons,
                })
            }
            DesktopInput::Wheel { x, y, dx, dy } => {
                // RFB 用按钮位表达滚轮：按下（带滚轮位）再释放
                let mut mask = 0u8;
                if dy > 0 {
                    mask |= BTN_WHEEL_DOWN;
                } else if dy < 0 {
                    mask |= BTN_WHEEL_UP;
                }
                if dx > 0 {
                    mask |= BTN_WHEEL_RIGHT;
                } else if dx < 0 {
                    mask |= BTN_WHEEL_LEFT;
                }
                if mask == 0 {
                    return Ok(());
                }
                // 一次滚轮 = 一次带位事件 + 一次复位事件
                let press = vnc::X11Event::PointerEvent(vnc::ClientMouseEvent {
                    position_x: x,
                    position_y: y,
                    bottons: mask,
                });
                let release = vnc::X11Event::PointerEvent(vnc::ClientMouseEvent {
                    position_x: x,
                    position_y: y,
                    bottons: 0,
                });
                // 两个事件必须保序：先发按下的，再发复位的
                let tx = self.input_tx.clone();
                tokio::spawn(async move {
                    let _ = tx.send(press).await;
                    let _ = tx.send(release).await;
                });
                return Ok(());
            }
            DesktopInput::Key { key, down, .. } => {
                let Some(ks) = keysym::from_key(&key) else {
                    return Ok(());
                };
                vnc::X11Event::KeyEvent(vnc::ClientKeyEvent { keycode: ks, down })
            }
            DesktopInput::Text { text } => {
                // RFB 没有「输入文本」消息：逐字符按 keysym 发按下/抬起
                let tx = self.input_tx.clone();
                tokio::spawn(async move {
                    for ch in text.chars() {
                        let Some(ks) = keysym::from_key(&ch.to_string()) else {
                            continue;
                        };
                        let _ = tx
                            .send(vnc::X11Event::KeyEvent(vnc::ClientKeyEvent {
                                keycode: ks,
                                down: true,
                            }))
                            .await;
                        let _ = tx
                            .send(vnc::X11Event::KeyEvent(vnc::ClientKeyEvent {
                                keycode: ks,
                                down: false,
                            }))
                            .await;
                    }
                });
                return Ok(());
            }
        };
        // 发送端是有界队列：满了说明远端处理不过来，丢弃并报错，
        // 不阻塞调用方（前端输入回调不能卡住）
        self.input_tx
            .try_send(x11)
            .map_err(|_| "VNC 会话已结束或输入队列已满".to_string())
    }

    fn set_clipboard(&self, text: &str) -> Result<(), String> {        // RFB 的 ServerCutText 是单向的（服务端 → 客户端）；本地剪贴板 → 远端
        // 只能靠「模拟粘贴」：把文本逐字符打进远端。
        let tx = self.input_tx.clone();
        let text = text.to_string();
        tokio::spawn(async move {
            for ch in text.chars() {
                let Some(ks) = keysym::from_key(&ch.to_string()) else {
                    continue;
                };
                let _ = tx
                    .send(vnc::X11Event::KeyEvent(vnc::ClientKeyEvent {
                        keycode: ks,
                        down: true,
                    }))
                    .await;
                let _ = tx
                    .send(vnc::X11Event::KeyEvent(vnc::ClientKeyEvent {
                        keycode: ks,
                        down: false,
                    }))
                    .await;
            }
        });
        Ok(())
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
        let client = self.client.clone();
        tokio::spawn(async move {
            let _ = client.close().await;
        });
    }
}

/// 按钮位：左 1 / 中 2 / 右 4（前端用）
pub const fn button_mask(left: bool, middle: bool, right: bool) -> u8 {
    let mut m = 0;
    if left {
        m |= BTN_LEFT;
    }
    if middle {
        m |= BTN_MIDDLE;
    }
    if right {
        m |= BTN_RIGHT;
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bgra_转_rgba_交换红蓝() {
        let out = bgra_to_rgba(&[0x00, 0x00, 0xff, 0xff]);
        assert_eq!(out, vec![0xff, 0x00, 0x00, 0xff]);
    }

    #[test]
    fn bgra_转_rgba_强制不透明() {
        // 服务端把 alpha 给 0 时也要顶成不透明，否则画面会透出系统壁纸
        let out = bgra_to_rgba(&[0x11, 0x22, 0x33, 0x00]);
        assert_eq!(out, vec![0x33, 0x22, 0x11, 0xff]);
    }

    #[test]
    fn 按钮掩码按位组合() {
        assert_eq!(button_mask(true, false, false), 1);
        assert_eq!(button_mask(false, true, false), 2);
        assert_eq!(button_mask(false, false, true), 4);
        assert_eq!(button_mask(true, true, true), 7);
        assert_eq!(button_mask(false, false, false), 0);
    }
}

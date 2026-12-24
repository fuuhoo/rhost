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
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tokio::sync::Mutex;

use crate::desktop::pacing::{flush_due, try_send_frame, Batch, SendOutcome, RETRY_GAP};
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

/// 一批画面事件静默多久后才续要下一帧（VNC 一次请求对应一帧）
const REFRESH_QUIET: Duration = Duration::from_millis(3);
/// 两次刷新请求的最小间隔（用户输入限速）
const MIN_REFRESH_INTERVAL: Duration = Duration::from_millis(16);
/// 发出请求后迟迟没有画面事件回来的兜底重试：指数退避
const REFRESH_TIMEOUT_MIN: Duration = Duration::from_millis(250);
const REFRESH_TIMEOUT_MAX: Duration = Duration::from_millis(1000);
/// 有画面事件 / 输入后的快速轮询窗口
const FAST_POLL_WINDOW: Duration = Duration::from_millis(120);
const FAST_POLL_TICK: Duration = Duration::from_millis(1);
const IDLE_POLL_TICK: Duration = Duration::from_millis(4);
/// 画面事件连续到达时的自旋窗口：vnc-rs 输出通道只有 2 个槽位，
/// 解码一块瓦片约 0.4ms，若两块之间都睡 1ms，一屏 300 多块要拖到近 1 秒；
/// 事件后这 4ms 内用 yield_now 紧贴取事件，解码线程不会被通道堵住。
const STREAM_SPIN_WINDOW: Duration = Duration::from_millis(4);

/// VNC 会话
pub struct VncSession {
    client: vnc::VncClient,
    frame: Arc<Mutex<DesktopFrame>>,
    info: DesktopInfo,
    /// 输入事件队列（保序：键鼠事件必须按序送达服务端）
    input_tx: mpsc::Sender<vnc::X11Event>,
    /// 远端剪贴板 → 前端
    clipboard_tx: mpsc::Sender<String>,
    /// 会话所在线程池的运行时句柄
    ///
    /// 输入事件会从**主线程**（原生视图的 Win32 窗口过程）进来，那里没有
    /// Tokio 运行时上下文，直接 `tokio::spawn` 会 panic：
    /// 「there is no reactor running」。所以在建立会话时把句柄存下来，
    /// 需要异步投递时用它。
    rt: tokio::runtime::Handle,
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
            rt: tokio::runtime::Handle::current(),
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
            // 画面事件先攒进 DesktopFrame，再按两档节奏合成出帧（与 RDP 共用 Batch）：
            // VNC 服务端把整屏拆成几百块 128×64 瓦片，逐块编码/投递就会「一格一格」刷。
            let mut batch = Batch::new(Instant::now());
            let mut pending: Option<Vec<u8>> = None;
            let mut retry_at: Option<Instant> = None;
            // 增量刷新请求的节奏：服务端每回应一次请求才发下一帧，所以既不能
            // 每收到一块瓦片就续要（会把请求打爆），也不能只在空闲时 200ms 轮询
            // （刷新率会被压到 5 帧/秒）。
            let mut refresh = RefreshPacer::new(Instant::now());
            // 诊断统计（每 5 秒一条）
            let mut stat_events: u64 = 0;
            let mut stat_frames: u64 = 0;
            let mut stat_bytes: u64 = 0;
            let mut stat_refreshes: u64 = 0;
            let mut stat_encode_ms: u64 = 0;
            let mut stat_send_ms: u64 = 0;
            let mut stat_full: u64 = 0;
            let mut stat_gap_sum_ms: u64 = 0;
            let mut stat_gap_max_ms: u64 = 0;
            let mut last_flush_at = Instant::now();
            let mut stat_at = Instant::now();
            // 首帧计时：连接建立到第一帧真正投出去用了多久（用户感知到的「连上」）
            let session_start = Instant::now();
            let mut first_frame_done = false;

            'session: loop {
                // 1. 尽快排空引擎事件：vnc-rs 的输出通道只有 2 个槽位，
                //    我们慢一拍取，解码线程就会被堵住（旧实现每轮空睡 8ms，
                //    一屏 500 块瓦片要被拖成好几秒）。
                let mut drained = 0usize;
                loop {
                    match client.poll_event().await {
                        Ok(Some(ev)) => {
                            let now = Instant::now();
                            match apply_event(&frame, &clipboard_tx, &exit_tx, &mut batch, ev, now)
                                .await
                            {
                                EventEffect::Stop => break 'session,
                                EventEffect::Frame => {
                                    stat_events += 1;
                                    refresh.note_frame(now);
                                }
                                EventEffect::None => {}
                            }
                            drained += 1;
                            if drained >= 512 {
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(_) => break 'session,
                    }
                }

                // 2. 前端回传的键鼠事件：保序灌入引擎；用户操作后立刻安排刷新
                let mut inputs = 0usize;
                while let Ok(ev) = input_rx.try_recv() {
                    let now = Instant::now();
                    if client.input(ev).await.is_err() {
                        break 'session;
                    }
                    refresh.note_input(now);
                    inputs += 1;
                    if inputs >= 64 {
                        break;
                    }
                }

                // 3. 定时任务：统计、扣住的待发帧重试、本批出帧、续要下一帧
                let now = Instant::now();

                if now.saturating_duration_since(stat_at) >= Duration::from_secs(5) {
                    let secs = stat_at.elapsed().as_secs_f64().max(0.001);
                    if stat_events > 0 || stat_frames > 0 {
                        log::info!(
                            "VNC 画面流量：{:.1}s 内 {} 次画面更新 → 合成画面 {} 帧 / {:.1} 帧每秒，载荷 {:.1} KB/s｜刷新请求 {} 次｜合成耗时 {}ms 投递 {}ms 通道满 {} 次｜帧间隔 平均 {}ms 最大 {}ms",
                            secs,
                            stat_events,
                            stat_frames,
                            stat_frames as f64 / secs,
                            stat_bytes as f64 / secs / 1024.0,
                            stat_refreshes,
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
                    stat_refreshes = 0;
                    stat_encode_ms = 0;
                    stat_send_ms = 0;
                    stat_full = 0;
                    stat_gap_sum_ms = 0;
                    stat_gap_max_ms = 0;
                    stat_at = now;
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
                        SendOutcome::Closed => break 'session,
                    }
                    stat_send_ms += t1.elapsed().as_millis() as u64;
                }

                // 本批到期才合成一帧：统计 tick、重试 tick 都不能截断未到期的合并窗口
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
                        if !first_frame_done {
                            first_frame_done = true;
                            log::info!(
                                "VNC 首帧：连接建立后 {}ms 送出第一帧（此前收到 {} 次画面更新）",
                                session_start.elapsed().as_millis(),
                                stat_events
                            );
                        }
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
                            SendOutcome::Closed => break 'session,
                        }
                        stat_send_ms += t1.elapsed().as_millis() as u64;
                    }
                }

                // 续要下一帧：只在一批画面事件静默下来之后发一次增量请求，
                // 绝不在每块瓦片到达时都发
                if refresh.due(now) {
                    let t = Instant::now();
                    if client.input(vnc::X11Event::Refresh).await.is_err() {
                        break 'session;
                    }
                    refresh.mark_sent(t);
                    stat_refreshes += 1;
                }

                // 4. 等待：突发期直接让出（紧贴解码线程取事件），否则等输入 /
                //    定时器 / 短轮询（vnc-rs 没有事件通知）
                let now = Instant::now();
                if refresh.spinning(now) {
                    tokio::task::yield_now().await;
                    continue;
                }
                let next_tick = now + refresh.tick(now);
                let wake = [
                    if pending.is_none() { batch.flush_at } else { None },
                    retry_at,
                    refresh.next,
                    Some(stat_at + Duration::from_secs(5)),
                ]
                .into_iter()
                .flatten()
                .min()
                .map_or(next_tick, |t| t.min(next_tick));
                tokio::select! {
                    maybe = input_rx.recv() => {
                        match maybe {
                            Some(ev) => {
                                let now = Instant::now();
                                if client.input(ev).await.is_err() {
                                    break 'session;
                                }
                                refresh.note_input(now);
                            }
                            None => break 'session,
                        }
                    }
                    _ = tokio::time::sleep_until(wake.into()) => {}
                }
            }
            let _ = client.close().await;
        });
    }
}

/// 一帧画面事件对出帧节奏的影响
enum EventEffect {
    /// 与画面无关（剪贴板 / 铃声 / 光标伪编码等）
    None,
    /// 改动了帧缓冲，需要计入出帧批次
    Frame,
    /// 会话结束
    Stop,
}

/// 处理一个引擎事件：只把像素写进帧缓冲并记入批次，不在这里编码/投递帧。
async fn apply_event(
    frame: &Arc<Mutex<DesktopFrame>>,
    clipboard_tx: &mpsc::Sender<String>,
    exit_tx: &mpsc::Sender<String>,
    batch: &mut Batch,
    ev: vnc::VncEvent,
    now: Instant,
) -> EventEffect {
    match ev {
        vnc::VncEvent::RawImage(rect, data) => {
            // 线路格式就是 BGRA（RFB 像素格式），和后端缓冲、原生视图同序，
            // 直接入帧即可，不用逐像素换通道
            let mut f = frame.lock().await;
            f.put_rect(to_rect(rect), &data);
            let coverage = f.dirty_coverage();
            drop(f);
            batch.note(now, coverage);
            EventEffect::Frame
        }
        vnc::VncEvent::Copy(dst, src) => {
            let mut f = frame.lock().await;
            f.copy_rect(to_rect(dst), to_rect(src));
            let coverage = f.dirty_coverage();
            drop(f);
            batch.note(now, coverage);
            EventEffect::Frame
        }
        vnc::VncEvent::SetResolution(screen) => {
            let mut f = frame.lock().await;
            if f.size() != (screen.width, screen.height) {
                f.resize(screen.width, screen.height);
                // resize 标出的「整屏全黑」脏区不直接发：紧接着服务端会重刷整屏，
                // 先发黑帧只会闪一下。清掉后让真实像素块重新累计，按首屏节奏合并。
                let _ = f.take_dirty();
                drop(f);
                batch.restart_initial(now);
                return EventEffect::Frame;
            }
            EventEffect::None
        }
        vnc::VncEvent::Text(text) => {
            let _ = clipboard_tx.send(text).await;
            EventEffect::None
        }
        // 远端光标由服务端画进帧缓冲（未请求 cursor 伪编码）；Tight 的 JPEG
        // 子编码、响铃、多屏布局本版本不处理
        vnc::VncEvent::SetCursor(_, _)
        | vnc::VncEvent::JpegImage(_, _)
        | vnc::VncEvent::Bell
        | vnc::VncEvent::DesktopUpdate(_)
        | vnc::VncEvent::SetPixelFormat(_) => EventEffect::None,
        vnc::VncEvent::Error(msg) => {
            log::warn!("VNC 会话错误: {msg}");
            let _ = exit_tx.send(format!("VNC 会话错误: {msg}")).await;
            EventEffect::Stop
        }
        // 引擎新增事件类型时忽略即可（本版本不依赖）
        _ => EventEffect::None,
    }
}

/// 一批画面事件的静默间隔 / 最小刷新间隔
///
/// VNC 是请求驱动的：一次增量 `FramebufferUpdateRequest` 对应服务端一次更新
/// （整屏首帧可能拆成几百块瓦片，但都在同一次回应里连续到达）。因此刷新请求
/// 必须满足：
///
/// - **同一批更新到达期间不能续要**：每次瓦片事件都会把 `next` 往后推
///   [`REFRESH_QUIET`]，等这批静默下来再发一次请求；
/// - **发完请求后要等回应**：服务端可能一直挂起请求直到画面变化（TightVNC
///   这类阻塞式实现），此时不能按固定频率猛发请求；但也不能像旧实现那样
///   空等 200ms（空回应/丢回应的服务端会把刷新率压到 5 帧/秒），所以用
///   250ms 起步、最长 1s 的退避兜底；一旦收到画面事件立刻复位；
/// - **用户输入要立刻看到反馈**：输入事件会触发一次刷新（受
///   [`MIN_REFRESH_INTERVAL`] 限速，避免鼠标移动风暴把请求打爆）。
struct RefreshPacer {
    /// 下一次允许发刷新请求的时刻（None 表示不排）
    next: Option<Instant>,
    /// 上一次发出刷新请求的时刻（限速用）
    last_sent: Instant,
    /// 当前等待回应的退避时长
    timeout: Duration,
    /// 最近一次收到画面事件的时刻
    last_event: Instant,
    /// 活跃期内快速轮询的截止时刻
    fast_until: Option<Instant>,
    /// 画面事件连续到达时的自旋截止时刻
    spin_until: Option<Instant>,
}

impl RefreshPacer {
    fn new(now: Instant) -> Self {
        Self {
            // 握手时 vnc-rs 已经发过初始（非增量）请求；若迟迟无响应则兜底重试
            next: Some(now + REFRESH_TIMEOUT_MIN),
            last_sent: now,
            timeout: REFRESH_TIMEOUT_MIN,
            last_event: now,
            fast_until: None,
            spin_until: None,
        }
    }

    /// 收到一块画面事件：把下一帧请求推到这批更新静默之后（同时保留最小请求间隔）
    fn note_frame(&mut self, now: Instant) {
        self.last_event = now;
        self.timeout = REFRESH_TIMEOUT_MIN;
        self.fast_until = Some(now + FAST_POLL_WINDOW);
        self.spin_until = Some(now + STREAM_SPIN_WINDOW);
        let quiet_at = now + REFRESH_QUIET;
        let rate_at = self.last_sent + MIN_REFRESH_INTERVAL;
        self.next = Some(quiet_at.max(rate_at));
    }

    /// 收到用户输入：尽快要一帧画面反馈
    fn note_input(&mut self, now: Instant) {
        self.fast_until = Some(now + FAST_POLL_WINDOW);
        self.timeout = REFRESH_TIMEOUT_MIN;
        if now.saturating_duration_since(self.last_sent) < MIN_REFRESH_INTERVAL {
            return;
        }
        if now.saturating_duration_since(self.last_event) < REFRESH_QUIET {
            // 正在收一批更新：由 note_frame 定下的静默点自然触发
            return;
        }
        let due = now + Duration::from_millis(1);
        self.next = Some(self.next.map_or(due, |t| t.min(due)));
    }

    /// 是否该发刷新请求
    fn due(&self, now: Instant) -> bool {
        self.next.is_some_and(|t| now >= t)
            && now.saturating_duration_since(self.last_event) >= REFRESH_QUIET
    }

    /// 刚发出一次刷新请求：进入等待回应，超时未回应则按退避再探
    fn mark_sent(&mut self, now: Instant) {
        self.last_sent = now;
        self.next = Some(now + self.timeout);
        self.timeout = (self.timeout * 2).min(REFRESH_TIMEOUT_MAX);
        self.fast_until = Some(now + FAST_POLL_WINDOW);
    }

    /// 是否处在画面事件连续到达的突发期（此时不睡，靠 yield 紧贴解码线程）
    fn spinning(&self, now: Instant) -> bool {
        self.spin_until.is_some_and(|t| now < t)
    }

    /// 轮询间隔：活跃期 1ms（vnc-rs 输出通道只有 2 个槽位，必须取勤），空闲 4ms
    fn tick(&self, now: Instant) -> Duration {
        if self.fast_until.is_some_and(|t| now < t) {
            FAST_POLL_TICK
        } else {
            IDLE_POLL_TICK
        }
    }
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
                //
                // 这里不用 `tokio::spawn`：原生视图的滚轮钩子跑在主线程
                // （Win32 窗口过程），那里没有 Tokio 运行时上下文，
                // `tokio::spawn` 会 panic（there is no reactor running）直接把
                // 应用带崩。同一条队列本身就是 FIFO，两次 try_send 天然保序。
                self.input_tx
                    .try_send(press)
                    .map_err(|_| "VNC 会话已结束或输入队列已满".to_string())?;
                self.input_tx
                    .try_send(release)
                    .map_err(|_| "VNC 会话已结束或输入队列已满".to_string())?;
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
                //
                // 用会话自己的运行时句柄投递：这个入口也可能从主线程进来
                // （原生视图的键盘钩子），那里没有 Tokio 上下文。
                let tx = self.input_tx.clone();
                self.rt.spawn(async move {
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

    fn set_clipboard(&self, text: &str) -> Result<(), String> {
        // RFB 的 ServerCutText 是单向的（服务端 → 客户端）；本地剪贴板 → 远端
        // 只能靠「模拟粘贴」：把文本逐字符打进远端。
        let tx = self.input_tx.clone();
        let text = text.to_string();
        self.rt.spawn(async move {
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
        self.rt.spawn(async move {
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
    fn 按钮掩码按位组合() {
        assert_eq!(button_mask(true, false, false), 1);
        assert_eq!(button_mask(false, true, false), 2);
        assert_eq!(button_mask(false, false, true), 4);
        assert_eq!(button_mask(true, true, true), 7);
        assert_eq!(button_mask(false, false, false), 0);
    }

    #[test]
    fn 刷新请求等一批瓦片静默后才发() {
        let t0 = Instant::now();
        let mut p = RefreshPacer::new(t0);
        // 握手已发过初始请求：250ms 内不重复要
        assert!(!p.due(t0 + Duration::from_millis(249)));
        assert!(p.due(t0 + REFRESH_TIMEOUT_MIN));
        // 一批瓦片陆续到达：每块都把下一次请求推到静默之后
        let t1 = t0 + Duration::from_millis(300);
        p.note_frame(t1);
        p.note_frame(t1 + Duration::from_millis(1));
        assert!(!p.due(t1 + Duration::from_millis(3)));
        assert!(p.due(t1 + Duration::from_millis(4)));
        // 突发期内自旋、活跃期内快速轮询
        assert!(p.spinning(t1 + Duration::from_millis(4)));
        assert_eq!(p.tick(t1 + Duration::from_millis(4)), FAST_POLL_TICK);
        let after_spin = t1 + Duration::from_millis(1) + STREAM_SPIN_WINDOW;
        assert!(!p.spinning(after_spin));
        let after_fast = t1 + Duration::from_millis(1) + FAST_POLL_WINDOW;
        assert_eq!(p.tick(after_fast), IDLE_POLL_TICK);
    }

    #[test]
    fn 快速回应后的下一帧请求仍受最小间隔限制() {
        let t0 = Instant::now();
        let mut p = RefreshPacer::new(t0);
        // 刚发出请求 2ms 就收到画面事件：静默点到了也不能立刻再要
        p.mark_sent(t0);
        p.note_frame(t0 + Duration::from_millis(2));
        assert_eq!(p.next, Some(t0 + MIN_REFRESH_INTERVAL));
        assert!(!p.due(t0 + Duration::from_millis(8)));
        assert!(p.due(t0 + MIN_REFRESH_INTERVAL));
    }

    #[test]
    fn 长时间无回应按退避重试并封顶() {
        let t0 = Instant::now();
        let mut p = RefreshPacer::new(t0);
        p.mark_sent(t0);
        assert_eq!(p.next, Some(t0 + Duration::from_millis(250)));
        p.mark_sent(t0 + Duration::from_millis(250));
        assert_eq!(p.next, Some(t0 + Duration::from_millis(750)));
        p.mark_sent(t0 + Duration::from_millis(750));
        assert_eq!(p.next, Some(t0 + Duration::from_millis(1750)));
        p.mark_sent(t0 + Duration::from_millis(1750));
        assert_eq!(p.next, Some(t0 + Duration::from_millis(2750)));
        // 收到画面事件后退避立刻复位
        p.note_frame(t0 + Duration::from_millis(2800));
        p.mark_sent(t0 + Duration::from_millis(2804));
        assert_eq!(
            p.next,
            Some(t0 + Duration::from_millis(2804) + REFRESH_TIMEOUT_MIN)
        );
    }

    #[test]
    fn 用户输入触发刷新但受限速与静默约束() {
        let t0 = Instant::now();
        let mut p = RefreshPacer::new(t0);
        let t1 = t0 + Duration::from_millis(100);
        p.note_input(t1);
        assert_eq!(p.next, Some(t1 + Duration::from_millis(1)));
        assert!(!p.due(t1));
        assert!(p.due(t1 + Duration::from_millis(1)));
        // 刚发过请求：最小间隔内的输入不再排刷新
        p.mark_sent(t1 + Duration::from_millis(1));
        let next_after_send = p.next;
        p.note_input(t1 + Duration::from_millis(5));
        assert_eq!(p.next, next_after_send);
        // 正在收一批更新：输入不打断静默窗口
        let t2 = t1 + Duration::from_millis(200);
        p.note_frame(t2);
        p.note_input(t2 + Duration::from_millis(1));
        assert_eq!(p.next, Some(t2 + REFRESH_QUIET));
    }
}

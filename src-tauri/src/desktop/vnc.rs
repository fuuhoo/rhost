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

/// 两次刷新请求的最小间隔
///
/// 收到一轮服务端回应（`FramebufferUpdateEnd`）后立刻续要下一个增量请求，
/// 这里只保底限速：防止「秒回空更新」的服务端把请求打成死循环。
const MIN_REFRESH_INTERVAL: Duration = Duration::from_millis(16);
/// 发出请求后迟迟没有回应的兜底重试：指数退避
const REFRESH_TIMEOUT_MIN: Duration = Duration::from_millis(250);
const REFRESH_TIMEOUT_MAX: Duration = Duration::from_millis(1000);
/// 用户输入后这么久之内算「交互中」：这期间出帧走短节奏（低延迟优先），
/// 之后远程自发的连续重绘才允许跨轮合并成整帧（见 `pacing::Batch`）
const INTERACTIVE_INPUT_WINDOW: Duration = Duration::from_millis(150);

/// 认证类错误前缀：服务器要求密码/账号，但这次没带密码
///
/// 前端（`session.ts`）看到这个前缀会弹密码框让用户输入，再带着新密码重连。
pub const AUTH_REQUIRED_PREFIX: &str = "AUTH_REQUIRED:";
/// 认证类错误前缀：服务器要求「用户名+密码」账号认证（如 Apple 远程桌面），
/// 而这次没填用户名；前端据此弹用户名+密码框（而不只是密码框）
pub const AUTH_CREDENTIALS_REQUIRED_PREFIX: &str = "AUTH_CREDENTIALS_REQUIRED:";
/// 认证类错误前缀：带了密码/凭据但被服务端拒绝
pub const AUTH_FAILED_PREFIX: &str = "AUTH_FAILED:";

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
        let has_user = !user.is_empty();
        let has_password = !pw.is_empty();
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
            .map_err(|e| vnc_handshake_error(e, has_user, has_password))?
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
            // 刷新请求节奏：收到一轮回应（FramebufferUpdateEnd）立刻续要下一个增量
            // 请求（请求流水线），服务端不用等我们静默几毫秒才收到下一次请求
            let mut refresh = RefreshPacer::new(Instant::now());
            // 最近一次用户输入（键鼠/滚轮）：决定现在算不算「交互中」——交互中出帧
            // 走短节奏保低延迟；远程自发的连续重绘才允许跨轮合并成整帧
            let mut last_input: Option<Instant> = None;
            // 引擎事件通知：解码线程每投递一条事件就 notify 一次，等待时事件驱动唤醒，
            // 不再按 1ms/4ms 轮询（旧实现在瓦片流里每取一块都可能先睡 1ms）
            let notify = client.event_notify();
            // 诊断统计（每 5 秒一条）
            let mut stat_events: u64 = 0;
            let mut stat_updates: u64 = 0;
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
                // 1. 尽快排空引擎事件：解码在后台线程做，结果先缓冲在输出通道里；
                //    这里只负责把瓦片搬进帧缓冲
                let mut drained = 0usize;
                let mut updates_done: u64 = 0;
                // 本轮回应里是否真的带了画面变化（决定回应结束后是否立刻续要）
                let mut round_frames: u64 = 0;
                let mut last_round_had_frames = false;
                loop {
                    match client.poll_event().await {
                        Ok(Some(ev)) => {
                            let now = Instant::now();
                            let coalesce_ok = last_input.map_or(true, |t| {
                                now.saturating_duration_since(t) > INTERACTIVE_INPUT_WINDOW
                            });
                            match apply_event(
                                &frame,
                                &clipboard_tx,
                                &exit_tx,
                                &mut batch,
                                ev,
                                now,
                                coalesce_ok,
                            )
                            .await
                            {
                                EventEffect::Stop => break 'session,
                                EventEffect::Frame => {
                                    stat_events += 1;
                                    round_frames += 1;
                                }
                                EventEffect::UpdateEnd => {
                                    updates_done += 1;
                                    last_round_had_frames = round_frames > 0;
                                    round_frames = 0;
                                }
                                EventEffect::None => {}
                            }
                            drained += 1;
                            if drained >= 2048 {
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(_) => break 'session,
                    }
                }

                // 2. 一轮回应收完：带了画面变化的立刻续要下一个增量请求（请求流水线）；
                //    空回应不复位退避（见 RefreshPacer::note_round）
                if updates_done > 0 {
                    stat_updates += updates_done;
                    refresh.note_round(Instant::now(), last_round_had_frames);
                }

                // 3. 前端回传的键鼠事件：保序灌入引擎；用户操作后立刻安排刷新
                let mut inputs = 0usize;
                while let Ok(ev) = input_rx.try_recv() {
                    let now = Instant::now();
                    if client.input(ev).await.is_err() {
                        break 'session;
                    }
                    last_input = Some(now);
                    refresh.note_input(now);
                    inputs += 1;
                    if inputs >= 64 {
                        break;
                    }
                }

                // 4. 定时任务：统计、扣住的待发帧重试、本批出帧、续要下一帧
                let now = Instant::now();

                if now.saturating_duration_since(stat_at) >= Duration::from_secs(5) {
                    let secs = stat_at.elapsed().as_secs_f64().max(0.001);
                    if stat_events > 0 || stat_frames > 0 || stat_updates > 0 {
                        log::info!(
                            "VNC 画面流量：{:.1}s 内 {} 次画面更新（{} 轮回应）→ 合成画面 {} 帧 / {:.1} 帧每秒，载荷 {:.1} KB/s｜刷新请求 {} 次｜合成耗时 {}ms 投递 {}ms 通道满 {} 次｜帧间隔 平均 {}ms 最大 {}ms",
                            secs,
                            stat_events,
                            stat_updates,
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
                    stat_updates = 0;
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

                // 续要下一帧：收到上一轮回应（FramebufferUpdateEnd）时已排好；
                // 这里只管到点发出（回应结束时立刻发，或超时兜底 / 用户输入后补一发）
                if refresh.due(now) {
                    let t = Instant::now();
                    if client.input(vnc::X11Event::Refresh).await.is_err() {
                        break 'session;
                    }
                    refresh.mark_sent(t);
                    stat_refreshes += 1;
                }

                // 5. 等待：引擎事件（解码线程 Notify 唤醒）/ 前端输入 / 最近的定时点。
                //    事件驱动，不再按 1ms/4ms 轮询；Notify 会存一个许可，通知不会丢。
                let now = Instant::now();
                let wake = [
                    if pending.is_none() { batch.flush_at } else { None },
                    retry_at,
                    refresh.next,
                    Some(stat_at + Duration::from_secs(5)),
                ]
                .into_iter()
                .flatten()
                .min()
                .unwrap_or_else(|| now + Duration::from_secs(1));
                tokio::select! {
                    _ = notify.notified() => {}
                    maybe = input_rx.recv() => {
                        match maybe {
                            Some(ev) => {
                                let now = Instant::now();
                                if client.input(ev).await.is_err() {
                                    break 'session;
                                }
                                last_input = Some(now);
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
    /// 一轮服务端回应（FramebufferUpdate）解码完毕
    UpdateEnd,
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
    coalesce_ok: bool,
) -> EventEffect {
    match ev {
        vnc::VncEvent::RawImage(rect, data) => {
            // 线路格式就是 BGRA（RFB 像素格式），和后端缓冲、原生视图同序，
            // 直接入帧即可，不用逐像素换通道
            let mut f = frame.lock().await;
            f.put_rect(to_rect(rect), &data);
            let coverage = f.dirty_coverage();
            drop(f);
            batch.note_adaptive(now, coverage, coalesce_ok);
            EventEffect::Frame
        }
        vnc::VncEvent::Copy(dst, src) => {
            let mut f = frame.lock().await;
            f.copy_rect(to_rect(dst), to_rect(src));
            let coverage = f.dirty_coverage();
            drop(f);
            batch.note_adaptive(now, coverage, coalesce_ok);
            EventEffect::Frame
        }
        // 一轮服务端回应收完（空更新也会发）：交给主循环立刻续要下一请求
        vnc::VncEvent::FramebufferUpdateEnd => EventEffect::UpdateEnd,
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

/// 刷新请求节奏器（请求-回应式：一次增量请求对应服务端一轮回应）
///
/// 有了 vnc-rs 的 `FramebufferUpdateEnd` 边界事件之后，节奏很简单：
///
/// - **回应收完立刻续要**（请求流水线）：服务端只在收到请求后才发下一轮，
///   旧实现要等这批瓦片「静默 3ms」才续要，服务端在这段时间干等；现在一看到
///   一轮回应结束就立刻发下一个增量请求（仍受 [`MIN_REFRESH_INTERVAL`] 限速，
///   防止秒回空更新的服务端把请求打成死循环）；
/// - **发完请求后等回应**：服务端可能挂起请求直到画面变化（TightVNC 这类
///   阻塞式实现），这时不能按固定频率猛发，所以保留 250ms 起步、最长 1s 的
///   退避兜底；一旦收到回应立刻复位；
/// - **用户输入要立刻看到反馈**：输入事件触发一次刷新（同样受最小间隔约束）。
struct RefreshPacer {
    /// 下一次允许发刷新请求的时刻（None 表示不排）
    next: Option<Instant>,
    /// 上一次发出刷新请求的时刻（限速用）
    last_sent: Instant,
    /// 当前等待回应的退避时长
    timeout: Duration,
}

impl RefreshPacer {
    fn new(now: Instant) -> Self {
        Self {
            // 握手时 vnc-rs 已经发过初始（非增量）请求；若迟迟无回应则兜底重试
            next: Some(now + REFRESH_TIMEOUT_MIN),
            last_sent: now,
            timeout: REFRESH_TIMEOUT_MIN,
        }
    }

    /// 一轮回应（FramebufferUpdate）收完
    ///
    /// 带了画面变化的：立刻续要下一轮并复位退避；空回应（服务端只是应答了
    /// 挂起的增量请求）**不**复位退避也不提前续要——空闲时刷新请求会按
    /// 250ms→1s 退避，从约 4 次/秒降到约 1 次/秒；此时服务端侧仍挂着一条
    /// 待处理请求，画面真正变化时照样立刻应答，不增加延迟。
    fn note_round(&mut self, now: Instant, had_frames: bool) {
        if had_frames {
            self.on_update_end(now);
        }
    }

    /// 一轮服务端回应（FramebufferUpdate）收完：立刻续要下一轮
    ///
    /// 距上次发出不足 [`MIN_REFRESH_INTERVAL`] 的，按最小间隔顺延。
    fn on_update_end(&mut self, now: Instant) {
        self.timeout = REFRESH_TIMEOUT_MIN;
        self.next = Some(now.max(self.last_sent + MIN_REFRESH_INTERVAL));
    }

    /// 收到用户输入：若当前没有刚发出的请求在等回应，尽快要一帧反馈
    fn note_input(&mut self, now: Instant) {
        self.timeout = REFRESH_TIMEOUT_MIN;
        if now.saturating_duration_since(self.last_sent) < MIN_REFRESH_INTERVAL {
            return;
        }
        let due = now + Duration::from_millis(1);
        self.next = Some(self.next.map_or(due, |t| t.min(due)));
    }

    /// 是否该发刷新请求
    fn due(&self, now: Instant) -> bool {
        self.next.is_some_and(|t| now >= t)
    }

    /// 刚发出一次刷新请求：进入等待回应，超时未回应则按退避再探
    fn mark_sent(&mut self, now: Instant) {
        self.last_sent = now;
        self.next = Some(now + self.timeout);
        self.timeout = (self.timeout * 2).min(REFRESH_TIMEOUT_MAX);
    }
}

/// VNC 握手/认证错误 → 给前端的错误串
///
/// 认证类错误带机器可读前缀（[`AUTH_REQUIRED_PREFIX`] 服务器要求密码但这次没带，
/// [`AUTH_FAILED_PREFIX`] 带了密码/凭据但被服务端拒绝），前端据此弹密码框让用户
/// 输入后重试；其余错误保持 `VNC 握手失败: …` 原文。
///
/// 特殊处理：
/// - macOS 屏幕共享（RFB 003.889，Apple 远程桌面）在没填用户名时会走传统 VNC
///   认证（安全类型 2），但服务端回一个意外的结果码（实测 0x01000000，被
///   vnc-rs 报成 `Unknown authentication result: 16777216`）；这本质是认证被拒，
///   而且正确姿势是填 macOS 账号用户名走 ARD 认证（安全类型 30），所以提示里说清楚；
/// - ARD 认证失败（`Apple Remote Desktop authentication failed: …`）说明用户名
///   或密码不对，提示检查 macOS 账号与密码。
fn vnc_handshake_error(e: vnc::VncError, has_user: bool, has_password: bool) -> String {
    match e {
        vnc::VncError::NoPassword => format!("{AUTH_REQUIRED_PREFIX} 服务器要求输入密码"),
        vnc::VncError::WrongPassword => {
            if has_password {
                format!("{AUTH_FAILED_PREFIX} 密码错误，请重新输入")
            } else {
                format!("{AUTH_REQUIRED_PREFIX} 服务器要求输入密码")
            }
        }
        vnc::VncError::ArdAuthFailed(reason) => {
            if has_password {
                format!(
                    "{AUTH_FAILED_PREFIX} Apple 远程桌面认证失败：{reason}。请检查用户名与密码（macOS 屏幕共享需要 macOS 账号的用户名与密码）"
                )
            } else {
                format!(
                    "{AUTH_REQUIRED_PREFIX} 服务器要求 Apple 远程桌面认证（macOS 屏幕共享）：请输入密码（用户名需为 macOS 账号）"
                )
            }
        }
        vnc::VncError::General(msg) => {
            let lower = msg.to_ascii_lowercase();
            // macOS 屏幕共享（Apple 远程桌面）没填用户名时，客户端会落到传统 VNC
            // 认证（安全类型 2），服务端回一个意外的结果码（实测 0x01000000，
            // 被 vnc-rs 报成 Unknown authentication result）——本质是这台服务器
            // 要「账号+密码」，得让用户补上 macOS 账号与密码
            if !has_user
                && (lower.contains("unknown authentication result")
                    || msg.starts_with("Security type apart from Vnc Auth"))
            {
                return format!(
                    "{AUTH_CREDENTIALS_REQUIRED_PREFIX} 服务器要求用户名+密码认证（疑似 Apple 远程桌面 / macOS 屏幕共享）"
                );
            }
            let auth_like = lower.contains("unknown authentication result")
                || lower.contains("authentication")
                || lower.contains("auth")
                || lower.contains("password")
                || lower.contains("credential")
                || msg.contains("认证")
                || msg.contains("密码");
            if auth_like {
                if has_password {
                    format!("{AUTH_FAILED_PREFIX} 服务器拒绝了认证（{msg}）")
                } else {
                    // 没带密码时服务端的英文原文常常是「密码不对」，直接展示会让人
                    // 以为是输错了——统一说成「要求密码认证」，由前端弹框询问
                    format!("{AUTH_REQUIRED_PREFIX} 服务器要求密码认证")
                }
            } else {
                format!("VNC 握手失败: VNC Error with message: {msg}")
            }
        }
        vnc::VncError::InvalidSecurityTyep(t) => format!(
            "VNC 握手失败: 服务端的认证方式（类型 {t}）不受支持（如为 macOS 屏幕共享/Apple 远程桌面，请在连接设置里填写用户名与密码）"
        ),
        vnc::VncError::ArdNotOffered => {
            if has_password {
                format!(
                    "{AUTH_FAILED_PREFIX} 服务器未提供 Apple 远程桌面认证（安全类型 30），请检查用户名/密码或该主机的认证方式"
                )
            } else {
                format!("VNC 握手失败: {e}（服务器未提供 Apple 远程桌面认证，请检查该主机的认证方式）")
            }
        }
        other => format!("VNC 握手失败: {other}"),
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
    fn 收到回应结束后立刻续要下一请求() {
        let t0 = Instant::now();
        let mut p = RefreshPacer::new(t0);
        // 握手已发过初始请求：250ms 内不重复要
        assert!(!p.due(t0 + Duration::from_millis(249)));
        assert!(p.due(t0 + REFRESH_TIMEOUT_MIN));
        // 收到一轮回应（距上次请求早已超过最小间隔）：立刻续要下一请求
        let t1 = t0 + Duration::from_millis(300);
        p.on_update_end(t1);
        assert!(p.due(t1), "回应结束时应当立刻续要下一轮");
        // 发完后进入等待回应（250ms），再次收到回应同样立刻续要
        p.mark_sent(t1);
        let t2 = t1 + Duration::from_millis(40);
        p.on_update_end(t2);
        assert!(p.due(t2));
    }

    #[test]
    fn 秒回时受最小请求间隔约束() {
        let t0 = Instant::now();
        let mut p = RefreshPacer::new(t0);
        p.mark_sent(t0);
        // 刚发出请求 2ms 就收到一轮回应：仍受最小间隔限速，不能立刻再发
        p.on_update_end(t0 + Duration::from_millis(2));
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
        // 收到回应后退避立刻复位
        p.on_update_end(t0 + Duration::from_millis(2800));
        p.mark_sent(t0 + Duration::from_millis(2804));
        assert_eq!(
            p.next,
            Some(t0 + Duration::from_millis(2804) + REFRESH_TIMEOUT_MIN)
        );
    }

    #[test]
    fn 空回应不复位退避() {
        let t0 = Instant::now();
        let mut p = RefreshPacer::new(t0);
        p.mark_sent(t0);
        p.mark_sent(t0 + Duration::from_millis(250));
        assert_eq!(p.next, Some(t0 + Duration::from_millis(750)));
        // 空回应（没有画面帧）：不立刻续要，也不把退避打回 250ms
        p.note_round(t0 + Duration::from_millis(300), false);
        assert_eq!(p.next, Some(t0 + Duration::from_millis(750)));
        assert!(!p.due(t0 + Duration::from_millis(300)));
        // 带画面变化的回应：立刻续要并复位退避
        p.note_round(t0 + Duration::from_millis(800), true);
        assert!(p.due(t0 + Duration::from_millis(800)));
        p.mark_sent(t0 + Duration::from_millis(800));
        assert_eq!(p.next, Some(t0 + Duration::from_millis(1050)));
    }

    #[test]
    fn 用户输入尽快触发刷新但受限速() {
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
        // 超过最小间隔后的输入：尽快补一发（不等到超时重试）
        p.note_input(t1 + Duration::from_millis(40));
        assert_eq!(p.next, Some(t1 + Duration::from_millis(41)));
    }

    #[test]
    fn 认证错误带上机器可读前缀() {
        // 服务器要密码但没带
        let no_pw = vnc_handshake_error(vnc::VncError::NoPassword, false, false);
        assert!(no_pw.starts_with(AUTH_REQUIRED_PREFIX));
        let wrong_empty = vnc_handshake_error(vnc::VncError::WrongPassword, false, false);
        assert!(wrong_empty.starts_with(AUTH_REQUIRED_PREFIX));
        // 带了密码但被拒
        let wrong = vnc_handshake_error(vnc::VncError::WrongPassword, false, true);
        assert!(wrong.starts_with(AUTH_FAILED_PREFIX));
        // macOS 屏幕共享没填用户名时被服务端拒（实测 0x01000000）：需要用户名+密码
        let mac = vnc_handshake_error(
            vnc::VncError::General("Unknown authentication result: 16777216".to_string()),
            false,
            false,
        );
        assert!(mac.starts_with(AUTH_CREDENTIALS_REQUIRED_PREFIX));
        // 填了用户名但 ARD 认证被拒：密码或账号不对
        let ard = vnc_handshake_error(
            vnc::VncError::ArdAuthFailed("Authentication or authorization failure".to_string()),
            true,
            true,
        );
        assert!(ard.starts_with(AUTH_FAILED_PREFIX));
        assert!(ard.contains("macOS"));
        // ARD 要求密码但没带（填了用户名、密码空）
        let ard_empty = vnc_handshake_error(
            vnc::VncError::ArdAuthFailed("connection closed".to_string()),
            true,
            false,
        );
        assert!(ard_empty.starts_with(AUTH_REQUIRED_PREFIX));
        // 非认证错误保持原文、不带认证前缀
        let other = vnc_handshake_error(vnc::VncError::ConnectError, false, false);
        assert!(other.starts_with("VNC 握手失败:"));
        assert!(!other.starts_with(AUTH_REQUIRED_PREFIX));
        assert!(!other.starts_with(AUTH_FAILED_PREFIX));
    }
}

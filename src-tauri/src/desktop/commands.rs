//! 远程桌面的 IPC 命令。
//!
//! 帧经 Tauri `Channel<InvokeResponseBody>` 推给前端（与终端同一套二进制帧协议，
//! 新增帧类型见 `ssh/frame.rs`）；输入事件、剪贴板、断开走普通 invoke。
//!
//! 注意：通道类型必须是 `InvokeResponseBody` 且用 `Raw` 投递。
//! `Channel<Vec<u8>>` 会把字节序列化成 JSON 数字数组（Tauri 官方文档明确说明），
//! 一帧 2.6MB 像素会变成约 10MB 的 JSON 文本，前端 `JSON.parse` 再分配几百万个
//! 数组元素——远程桌面直接被拖到十几帧每秒。`Raw` 走 fetch 通道，JS 侧拿到
//! `ArrayBuffer`，没有序列化损耗。

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{AppHandle, Manager, State};
use tokio::sync::mpsc;

use crate::desktop::connect_trace::{ConnectTrace, TraceSnapshot, RDP_STAGES, VNC_STAGES};
use crate::desktop::manager::DesktopManager;
use crate::desktop::stats::DesktopStats;
use crate::desktop::transport::{open_stream, SshPeer, TransportPlan};
use crate::desktop::view::{self, Geometry, ScaleMode, ViewRect, ViewRegistry};
use crate::desktop::{
    DesktopHandle, DesktopInput, DesktopProtocol, FRAME_DESKTOP,
    FRAME_DESKTOP_POINTER, FRAME_DESKTOP_RTT,
    FRAME_DESKTOP_CLIPBOARD, FRAME_DESKTOP_CLIPBOARDFILES, FRAME_DESKTOP_INFO,
    FRAME_DESKTOP_TRACE,
};
use crate::ssh::frame::{encode_frame, FrameType};
use crate::ssh::{AuthMethod, HostKeyPolicy, JumpSpec};

/// 主窗口标签（原生渲染视图挂在它上面）
const MAIN_WINDOW: &str = "main";

/// 二进制帧按原始字节投递：绕开 JSON 数字数组，前端收到 `ArrayBuffer`
fn raw(payload: Vec<u8>) -> InvokeResponseBody {
    InvokeResponseBody::Raw(payload)
}

/// 原生渲染视图的挂载参数
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewAttachPayload {
    /// 画布在视口里的位置与大小（CSS 像素）
    pub rect: ViewRect,
    /// 设备像素比
    #[serde(default = "default_dpr")]
    pub dpr: f64,
    /// 缩放模式
    #[serde(default)]
    pub mode: ScaleMode,
}

fn default_dpr() -> f64 {
    1.0
}

/// 挂载结果
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ViewAttachResult {
    /// 是否真的用上了原生渲染（false 表示回退到画布渲染）
    pub native: bool,
    /// 滚轮是否由原生层处理（Windows 的滚轮走焦点窗口，只能由前端补发）
    pub native_wheel: bool,
}

/// 连接载荷
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopConnectPayload {
    /// 协议：`vnc` / `rdp`
    pub protocol: String,
    /// 目标地址
    pub host: String,
    /// 目标端口（缺省按协议取 5900 / 3389）
    #[serde(default)]
    pub port: Option<u16>,
    /// 账号（VNC 可留空）
    #[serde(default)]
    pub username: Option<String>,
    /// 口令（VNC 密码 / RDP 账号口令）
    #[serde(default)]
    pub password: Option<String>,
    /// 传输方式：`direct` / `viaSsh` / `viaJump`
    #[serde(default = "default_transport_mode")]
    pub transport_mode: String,
    /// viaSsh：隧道用的 SSH 主机 id
    #[serde(default)]
    pub ssh_host_id: Option<String>,
    /// viaSsh：隧道机的主机密钥已被用户确认
    #[serde(default)]
    pub trust_host_key: bool,
    /// viaSsh：用户确认的指纹
    #[serde(default)]
    pub trust_fingerprint: Option<String>,
    /// viaSsh：确认后是否写入 known_hosts
    #[serde(default = "default_true")]
    pub trust_host_key_persist: bool,
    /// viaJump：跳板链（连接顺序，最外层在前），每跳自带凭据
    #[serde(default)]
    pub jump_chain: Vec<crate::ipc::JumpSpecPayload>,
    /// RDP 颜色深度：32 / 16 / 8 位（缺省 32）
    #[serde(default)]
    pub color_depth: Option<u32>,
    /// RDP 画质：开启有损压缩（带宽省、画质略损）
    #[serde(default)]
    pub lossy_compression: Option<bool>,
    /// RDP 远端缩放（百分比，DPI）：100 = 100%，匹配显示器时传本机显示缩放
    #[serde(default)]
    pub desktop_scale_factor: Option<u32>,
    /// RDP 剪贴板同步（与远端共享剪贴板）
    #[serde(default)]
    pub clipboard: Option<bool>,
    /// 远端桌面宽度（物理像素）：按本机窗口实际尺寸请求，画质 1:1 且服务端不必缩放
    #[serde(default)]
    pub width: Option<u16>,
    /// 远端桌面高度（物理像素）
    #[serde(default)]
    pub height: Option<u16>,
}

fn default_transport_mode() -> String {
    "direct".to_string()
}

fn default_true() -> bool {
    true
}

/// 远端 DPI 缩放可用的档位
///
/// Windows 只认这几档（对标 motty `internal/desktop/rdp/session.go` 的
/// scaleLevels）；协议栈同样按这几档校验，传别的值整条连接会直接失败。
const SCALE_LEVELS: [u32; 12] = [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500];

/// 取最接近的缩放档位
fn nearest_scale_level(percent: u32) -> u32 {
    let wanted = percent.clamp(100, 500);
    SCALE_LEVELS
        .iter()
        .copied()
        .min_by_key(|level| level.abs_diff(wanted))
        .unwrap_or(100)
}

/// H.264 宏块边长（像素）
const MACROBLOCK: u16 = 16;

/// 把尺寸对齐到整宏块
fn align_to_macroblock(size: u16) -> u16 {
    ((size / MACROBLOCK) * MACROBLOCK).max(MACROBLOCK)
}

/// 连接结果
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopConnectResult {
    /// 后端会话 id（前端用它回传输入与断开）
    pub backend_id: String,
    /// 协议名
    pub protocol: String,
    /// 是否加密传输
    pub encrypted: bool,
    /// 远端机名
    pub name: String,
}

/// 建立桌面会话
#[tauri::command]
pub async fn connect_desktop(
    payload: DesktopConnectPayload,
    channel: Channel<InvokeResponseBody>,
    app: AppHandle,
    manager: State<'_, DesktopManager>,
    registry: State<'_, ViewRegistry>,
    stats: State<'_, DesktopStats>,
) -> Result<DesktopConnectResult, String> {
    let protocol = match payload.protocol.to_ascii_lowercase().as_str() {
        "vnc" => DesktopProtocol::Vnc,
        "rdp" => DesktopProtocol::Rdp,
        other => return Err(format!("不支持的桌面协议：{other}")),
    };
    let port = payload.port.unwrap_or_else(|| protocol.default_port());
    let sid = uuid::Uuid::new_v4().to_string();

    // 连接过程轨迹（motty 式连接卡片的数据源）
    //
    // 转发任务必须在**握手开始之前**就起来：连接过程中每结束一段握手就推一次
    // 全量快照，前端据此画阶段轨道。Tauri 的 Channel 与命令返回无关，命令还
    // 在跑的时候消息就能到前端。
    let (trace_tx, mut trace_rx) = mpsc::channel::<TraceSnapshot>(32);
    let trace_channel = channel.clone();
    tauri::async_runtime::spawn(async move {
        while let Some(snap) = trace_rx.recv().await {
            let Ok(json) = serde_json::to_vec(&snap) else {
                continue;
            };
            let _ = trace_channel.send(raw(encode_frame(FRAME_DESKTOP_TRACE, &json)));
        }
    });
    let trace = ConnectTrace::new(
        match protocol {
            DesktopProtocol::Vnc => VNC_STAGES,
            DesktopProtocol::Rdp => RDP_STAGES,
        },
        Some(trace_tx.clone()),
    );

    // 传输计划
    let plan = build_transport(&app, &payload, port)?;

    // RDP 客户端引擎自己拨号（目的地只能是 TCP），因此不支持经跳板机连接。
    // 放在开流之前判定：经跳板时不必白起一条 SSH 隧道。
    if protocol == DesktopProtocol::Rdp && payload.transport_mode != "direct" {
        let msg = "RDP 暂不支持经跳板机连接：客户端引擎只接受 TCP 目的地".to_string();
        trace.fail(&msg);
        return Err(msg);
    }

    // 打开字节流（直连 TCP 或 SSH 隧道）：这一段就是轨迹里的「连接服务器」
    let open_at = std::time::Instant::now();
    let opened = match open_stream(&plan, &sid).await {
        Ok(o) => {
            trace.advance(&format!(
                "{}:{} 直连（{:.0} ms）",
                payload.host,
                port,
                open_at.elapsed().as_secs_f64() * 1000.0
            ));
            o
        }
        Err(e) => {
            trace.fail(&e);
            return Err(e);
        }
    };

    // 帧与剪贴板通道
    let (frame_tx, mut frame_rx) = mpsc::channel::<Vec<u8>>(8);
    let (clip_tx, mut clip_rx) = mpsc::channel::<String>(8);
    // 剪贴板事件（RDP 专有：远端发来文件）
    let (notice_tx, mut notice_rx) =
        mpsc::channel::<crate::desktop::clipboard::ClipboardNotice>(8);
    // 链路延迟与指针形状（RDP 专有）
    let (rtt_tx, mut rtt_rx) = mpsc::channel::<Vec<u8>>(8);
    let (pointer_tx, mut pointer_rx) = mpsc::channel::<Vec<u8>>(8);
    // 会话结束通知（前端据此显示断线浮层）
    let (exit_tx, mut exit_rx) = mpsc::channel::<String>(8);

    // 链路流量计数（带宽角标的数据源）：VNC 直接套在 RFB 字节流上；
    // RDP 由 rdp.rs 起本地回环代理来量（协议栈自己拨号，不接受外部字节流）
    let traffic = std::sync::Arc::new(crate::desktop::traffic::TrafficCounter::new());

    let session: DesktopHandle = match protocol {
        DesktopProtocol::Vnc => {
            // 字节流套一层计数：读写各记一路（下行 = 远端画面，上行 = 键鼠/刷新请求）
            let counted: crate::ssh::session::BoxedStream = Box::new(
                crate::desktop::traffic::CountingStream::new(opened.stream, traffic.clone()),
            );
            match crate::desktop::vnc::VncSession::connect(
                counted,
                payload.username.clone(),
                payload.password.clone(),
                frame_tx,
                clip_tx,
                exit_tx,
            )
            .await
            {
                Ok(s) => {
                    // 连接轨迹：RFB 握手与安全认证都过了（下一段是首帧画面）
                    trace.advance("RFB 握手与安全认证通过");
                    Arc::new(s)
                }
                Err(e) => {
                    trace.fail(&e);
                    return Err(e);
                }
            }
        }
        DesktopProtocol::Rdp => {
            let username = payload.username.clone().unwrap_or_default();
            let password = payload.password.clone().unwrap_or_default();
            let mut opts = crate::desktop::rdp::RdpOptions::default();
            if let Some(d) = payload.color_depth {
                if matches!(d, 8 | 16 | 32) {
                    opts.color_depth = d;
                }
            }
            if let Some(v) = payload.lossy_compression {
                opts.lossy_compression = v;
            }
            if let Some(v) = payload.desktop_scale_factor {
                // 远端 DPI 缩放：只取 Windows 认的那几档（对标 motty 的
                // scaleLevels）。协议栈对缩放档位查得很严——传不进的值会让
                // 整条连接直接失败，而不是退回到默认值。
                opts.desktop_scale_factor = nearest_scale_level(v);
            }
            if let Some(v) = payload.clipboard {
                opts.clipboard = v;
            }
            // 远端桌面尺寸：按本机窗口的实际像素请求。
            // 写死 1280×800 会让服务端把 1920×1080 的桌面缩下来再编码：
            // 画面被放大插值（发虚、边缘成格），服务端每帧还要多做一次缩放，
            // 更新频率直接被拖低（表现为「一条一条地刷出来」）。
            // 尺寸对齐到 H.264 的宏块（16×16）：不对齐时服务端要把画面补到
            // 整宏块再解码裁掉，多出来的那圈会让画面边缘错位。
            if let Some(w) = payload.width {
                opts.desktop_width = align_to_macroblock(w.clamp(640, 7680));
            }
            if let Some(h) = payload.height {
                opts.desktop_height = align_to_macroblock(h.clamp(480, 4320));
            }
            Arc::new(
                crate::desktop::rdp::RdpSession::connect(
                    Some(app.clone()),
                    &payload.host,
                    port,
                    &username,
                    &password,
                    opts,
                    frame_tx,
                    clip_tx,
                    notice_tx.clone(),
                    rtt_tx,
                    pointer_tx,
                    exit_tx,
                    traffic.clone(),
                    trace.clone(),
                )
                .await?,
            )
        }
    };

    let info = session.info();
    manager.insert(sid.clone(), session.clone()).await;
    // 记下帧通道：让位（浮层压在画面上、原生视图退场）时要把最后一帧送回前端
    registry.insert_channel(sid.clone(), channel.clone());

    // 帧转发：画面帧 + 剪贴板帧 → 前端通道
    let frame_channel = channel.clone();
    let clip_channel = channel.clone();
    let view_registry = registry.inner().clone();
    let frame_sid = sid.clone();
    let frame_info = info.clone();
    // 帧率 / 带宽统计表要搬进异步任务：State 的借用不能跨 'static
    let fps_table = stats.inner().clone();
    // 带宽采样：每秒取一次链路累计字节的差值（与帧是否到达无关，画面静止时也能归零）
    let traffic_counter = traffic.clone();
    // 连接轨迹：首帧画面这一段在第一帧像素到达时结束（两种协议都在这里收口）
    let frame_trace = trace.clone();
    tauri::async_runtime::spawn(async move {
        // 原生渲染视图在位时，画面直接进原生子视图：不再走 IPC，
        // 前端也不必再做整屏 ImageData 拷贝
        let mut cur = frame_info;
        let mut sent_size = (cur.width, cur.height);
        // 诊断：投递耗时（Channel 每次消息都要一次 eval + 一次 fetch 往返）
        let mut sent_frames: u64 = 0;
        let mut sent_ms: u64 = 0;
        let mut sent_max_ms: u64 = 0;
        let mut stat_at = std::time::Instant::now();
        // 帧率与带宽统一按 1 秒结算：帧数记在吐帧处（原生渲染与画布渲染共用同一来源），
        // 链路字节取 `TrafficCounter` 的累计差值。
        //
        // 以前帧率是在「收到一帧」时顺带结算的：画面一静止就没有帧、不再结算，
        // 数字会停在最后一次的值上。改成定时结算后，静止时每秒推进 0，几秒内自然归零。
        let mut tick = tokio::time::interval_at(
            tokio::time::Instant::now() + std::time::Duration::from_secs(1),
            std::time::Duration::from_secs(1),
        );
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut fps_frames: u64 = 0;
        let mut fps_at = std::time::Instant::now();
        let mut last_bytes = (0u64, 0u64);
        loop {
            tokio::select! {
                maybe = frame_rx.recv() => {
                    let Some(payload) = maybe else { break };
                    fps_frames += 1;
                    // 连接轨迹：首帧到了，握手全程结束
                    frame_trace.advance("首帧画面已到达");
                    if let Some(view) = view_registry.get(&frame_sid) {
                        if let Some((w, h)) = view.push_frame(&payload) {
                            if (w, h) != sent_size {
                                sent_size = (w, h);
                                cur.width = w;
                                cur.height = h;
                                let json = serde_json::json!({
                                    "protocol": cur.protocol,
                                    "name": cur.name,
                                    "encrypted": cur.encrypted,
                                    "width": cur.width,
                                    "height": cur.height,
                                });
                                let _ = frame_channel.send(raw(encode_frame(
                                    FRAME_DESKTOP_INFO,
                                    json.to_string().as_bytes(),
                                )));
                            }
                        }
                        continue;
                    }
                    let send_start = std::time::Instant::now();
                    // 画布路径：前端的 ImageData 要 RGBA，这里换一次；
                    // 原生渲染路径不吃这份（画面直接进原生子视图），保持 BGRA 不转换
                    let rgba = crate::desktop::payload_to_rgba(&payload);
                    let ok = frame_channel.send(raw(encode_frame(FRAME_DESKTOP, &rgba))).is_ok();
                    let ms = send_start.elapsed().as_millis() as u64;
                    sent_frames += 1;
                    sent_ms += ms;
                    sent_max_ms = sent_max_ms.max(ms);
                    if stat_at.elapsed() >= std::time::Duration::from_secs(5) {
                        log::info!(
                            "桌面帧投递：5.0s 内投递 {} 帧，平均 {:.1}ms，最慢 {}ms",
                            sent_frames,
                            sent_ms as f64 / sent_frames.max(1) as f64,
                            sent_max_ms
                        );
                        sent_frames = 0;
                        sent_ms = 0;
                        sent_max_ms = 0;
                        stat_at = std::time::Instant::now();
                    }
                    if !ok {
                        break;
                    }
                }
                _ = tick.tick() => {
                    let now = std::time::Instant::now();
                    let secs = now.duration_since(fps_at).as_secs_f64().max(0.001);
                    fps_table.push_fps(&frame_sid, (fps_frames as f64 / secs).round() as u32);
                    fps_frames = 0;
                    fps_at = now;
                    let cur_bytes = traffic_counter.snapshot();
                    let rx_bps = (cur_bytes.0.saturating_sub(last_bytes.0) as f64 / secs) as u64;
                    let tx_bps = (cur_bytes.1.saturating_sub(last_bytes.1) as f64 / secs) as u64;
                    fps_table.push_traffic(&frame_sid, rx_bps, tx_bps);
                    last_bytes = cur_bytes;
                }
            }
        }
    });
    tauri::async_runtime::spawn(async move {
        while let Some(text) = clip_rx.recv().await {
            if clip_channel
                .send(raw(encode_frame(FRAME_DESKTOP_CLIPBOARD, text.as_bytes())))
                .is_err()
            {
                break;
            }
        }
    });

    // 剪贴板事件 → 前端（RDP 远端发来文件时，提示「已就位，可粘贴保存」；
    // 本机把文件拖进画面时，提示「已放进剪贴板，远端可粘贴」）
    let notice_channel = channel.clone();
    // 登记全局通知槽：Windows 的拖放通知从这里走（没有剪贴板桥）
    crate::desktop::clipboard::set_notice_sender(notice_tx.clone());    tauri::async_runtime::spawn(async move {
        while let Some(notice) = notice_rx.recv().await {
            let payload = match notice {
                crate::desktop::clipboard::ClipboardNotice::RemoteFiles { names, seq } => {
                    serde_json::json!({ "names": names, "seq": seq, "direction": "remote" }).to_string()
                }
                crate::desktop::clipboard::ClipboardNotice::LocalFilesDropped { names, seq } => {
                    serde_json::json!({ "names": names, "seq": seq, "direction": "local" }).to_string()
                }
            };
            if notice_channel
                .send(raw(encode_frame(
                    FRAME_DESKTOP_CLIPBOARDFILES,
                    payload.as_bytes(),
                )))
                .is_err()
            {
                break;
            }
        }
    });

    // 会话结束 → Exit 帧（前端显示断线浮层，而不是留一片黑画面）
    let exit_channel = channel.clone();
    tauri::async_runtime::spawn(async move {
        while let Some(reason) = exit_rx.recv().await {
            let payload = serde_json::json!({ "reason": reason, "lost": true }).to_string();
            if exit_channel
                .send(raw(encode_frame(FrameType::Exit, payload.as_bytes())))
                .is_err()
            {
                break;
            }
        }
    });

    // RTT 与指针形状转发（RDP 专有）
    let rtt_channel = channel.clone();
    tauri::async_runtime::spawn(async move {
        while let Some(payload) = rtt_rx.recv().await {
            if rtt_channel
                .send(raw(encode_frame(FRAME_DESKTOP_RTT, &payload)))
                .is_err()
            {
                break;
            }
        }
    });
    let pointer_channel = channel.clone();
    // 原生视图整块盖住画布：指针形状除了送前端（画布兜底路径要它设 CSS 光标），
    // 也要交给原生视图——它才负责画面区里真正显示的那个系统光标
    let pointer_registry = registry.inner().clone();
    let pointer_sid = sid.clone();
    tauri::async_runtime::spawn(async move {
        while let Some(payload) = pointer_rx.recv().await {
            pointer_registry.set_pointer(&pointer_sid, &payload);
            if pointer_channel
                .send(raw(encode_frame(FRAME_DESKTOP_POINTER, &payload)))
                .is_err()
            {
                break;
            }
        }
    });

    // 会话信息帧（连接建立时先发一次，前端据此初始化画布尺寸）
    let info_json = serde_json::json!({
        "protocol": info.protocol,
        "name": info.name,
        "encrypted": info.encrypted,
        "width": info.width,
        "height": info.height,
    });
    let _ = channel.send(raw(encode_frame(
        FRAME_DESKTOP_INFO,
        &info_json.to_string().as_bytes(),
    )));

    Ok(DesktopConnectResult {
        backend_id: sid,
        protocol: info.protocol,
        encrypted: info.encrypted,
        name: info.name,
    })
}

/// 探测远程桌面服务端的连通性（连接表单的「测试连接」）
///
/// 真连一次并做协议级确认：端口通但不是 RDP/VNC 服务端时同样报错，
/// 免得写错端口还报「连接成功」。
#[tauri::command]
pub async fn test_desktop_connection(
    payload: crate::desktop::probe::ProbePayload,
) -> Result<crate::desktop::probe::ProbeResult, String> {
    crate::desktop::probe::probe(&payload).await
}

/// 前端 → 后端：输入事件
#[tauri::command]
pub async fn desktop_input(
    backend_id: String,
    input: DesktopInput,
    manager: State<'_, DesktopManager>,
) -> Result<(), String> {
    let session = manager
        .get(&backend_id)
        .await
        .ok_or_else(|| "桌面会话不存在或已结束".to_string())?;
    // 文本**分批**发，批与批之间让出执行权。
    //
    // 一整串（IME 提交、粘贴）一次灌进去会瞬间塞满协议栈的有界输入队列，
    // 队列满时事件被静默丢弃，远端收到的字符因此乱序（中间一段被尾段顶掉）。
    // 这里按 8 个字符一批，批间 `sleep` 而不是 `thread::sleep`——后者会占住
    // tokio 的工作线程，长文本粘贴时把别的命令一起拖慢。
    if let DesktopInput::Text { text } = input {
        const TEXT_BATCH_CHARS: usize = 8;
        const TEXT_BATCH_PAUSE_MS: u64 = 2;
        let mut batch = String::new();
        for ch in text.chars() {
            batch.push(ch);
            if batch.chars().count() >= TEXT_BATCH_CHARS {
                session.send_input(DesktopInput::Text {
                    text: std::mem::take(&mut batch),
                })?;
                tokio::time::sleep(std::time::Duration::from_millis(TEXT_BATCH_PAUSE_MS)).await;
            }
        }
        if !batch.is_empty() {
            session.send_input(DesktopInput::Text { text: batch })?;
        }
        return Ok(());
    }
    session.send_input(input)
}

/// 前端 → 后端：设置远端剪贴板
#[tauri::command]
pub async fn desktop_set_clipboard(
    backend_id: String,
    text: String,
    manager: State<'_, DesktopManager>,
) -> Result<(), String> {
    let session = manager
        .get(&backend_id)
        .await
        .ok_or_else(|| "桌面会话不存在或已结束".to_string())?;
    session.set_clipboard(&text)
}

/// 枚举本机显示器（全屏铺多屏时用）
#[tauri::command]
pub fn list_desplays() -> Vec<crate::desktop::displays::LocalDisplay> {
    crate::desktop::displays::local_displays()
}

/// 把远端桌面铺到指定的显示器布局（RDPEDISP 显示器布局）
#[tauri::command]
pub async fn desktop_set_monitors(
    backend_id: String,
    displays: Vec<crate::desktop::displays::LocalDisplay>,
    manager: State<'_, DesktopManager>,
) -> Result<(), String> {
    let session = manager
        .get(&backend_id)
        .await
        .ok_or_else(|| "桌面会话不存在或已结束".to_string())?;
    let layout = crate::desktop::displays::build_layout(&displays)?;
    session.set_monitors(layout);
    Ok(())
}

/// 请求远端桌面改成指定尺寸（display control）：面板尺寸变化时前端调用
#[tauri::command]
pub async fn desktop_resize(
    backend_id: String,
    width: u16,
    height: u16,
    scale_factor: u32,
    manager: State<'_, DesktopManager>,
) -> Result<(), String> {
    let session = manager
        .get(&backend_id)
        .await
        .ok_or_else(|| "桌面会话不存在或已结束".to_string())?;
    // 尺寸对齐到整宏块：与连接时同一口径（前端算跟随目标时也这么对齐，
    // 两边对得上才不会「请求 → 远端变了 → 再请求」绕圈）。
    let width = align_to_macroblock(width.clamp(640, 7680));
    let height = align_to_macroblock(height.clamp(480, 4320));
    // 只有 RDP 能改远端桌面尺寸；VNC 由服务端自己决定（trait 默认实现忽略）
    session.resize(width, height, scale_factor);
    Ok(())
}

/// 发送 Ctrl+Alt+Del 安全序列（SAS）：只有 RDP 支持
#[tauri::command]
pub async fn desktop_ctrl_alt_del(
    backend_id: String,
    manager: State<'_, DesktopManager>,
) -> Result<(), String> {
    let session = manager
        .get(&backend_id)
        .await
        .ok_or_else(|| "桌面会话不存在或已结束".to_string())?;
    session.ctrl_alt_del()
}

/// 关闭桌面会话
#[tauri::command]
pub async fn desktop_disconnect(
    backend_id: String,
    manager: State<'_, DesktopManager>,
    registry: State<'_, ViewRegistry>,
    stats: State<'_, DesktopStats>,
) -> Result<(), String> {
    registry.remove(&backend_id);
    // 先拆会话（帧通道关闭 → 1 秒结算任务退出），再清统计：
    // 反过来会被那最后一拍结算重新插回一条全 0 的记录
    manager.remove(&backend_id).await;
    stats.remove(&backend_id);
    Ok(())
}

/// 桌面会话指标：帧率与链路带宽
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopStatsResult {
    /// 最近三秒的平均帧率：远端画面每秒重绘了多少帧
    ///
    /// 取平均而不是单秒计数：单秒数字会抖（这秒 1 帧、下秒 2 帧），
    /// 看着像在跳。远端画面静止时这个值是 0，前端显示「静止」。
    pub fps: f64,
    /// 下行带宽（远端 → 本机画面，字节/秒）：最近三秒平均
    pub rx_bps: f64,
    /// 上行带宽（本机 → 远端键鼠/请求，字节/秒）：最近三秒平均
    pub tx_bps: f64,
}

/// 读取桌面会话指标（帧率与带宽）
///
/// 前端每秒调一次，画左上角角标用。这些数字是给人看的仪表，不是需要同步的状态，
/// 用命令按需读比常驻事件通道省事，也不占 IPC 带宽。
#[tauri::command]
pub fn desktop_stats(backend_id: String, stats: State<'_, DesktopStats>) -> DesktopStatsResult {
    let (rx_bps, tx_bps) = stats.traffic(&backend_id);
    DesktopStatsResult {
        fps: stats.fps(&backend_id),
        rx_bps,
        tx_bps,
    }
}

/// 挂载原生渲染视图：画面直接画进平台原生子视图
///
/// 挂不上时前端回退到画布渲染（`native: false`）。
#[tauri::command]
pub async fn desktop_view_attach(
    backend_id: String,
    payload: ViewAttachPayload,
    app: AppHandle,
    manager: State<'_, DesktopManager>,
    registry: State<'_, ViewRegistry>,
) -> Result<ViewAttachResult, String> {
    let session = manager
        .get(&backend_id)
        .await
        .ok_or_else(|| "桌面会话不存在或已结束".to_string())?;
    // Windows 下原生渲染不再被禁用：画面画在一个**独立的顶层弹窗**里
    // （owner = 主窗口），弹窗在 WebView2 的 DirectComposition 合成链之外，
    // DWM 按普通窗口合成，owned 窗口天然排在 owner 之上。
    // 详见 view/windows.rs 的说明。
    log::info!(
        "挂载原生渲染视图：backend_id={backend_id} rect=({:.1},{:.1} {:.1}x{:.1}) dpr={:.2} mode={:?} 远端={:?}",
        payload.rect.x,
        payload.rect.y,
        payload.rect.width,
        payload.rect.height,
        payload.dpr,
        payload.mode,
        session.size(),
    );
    let window = app
        .get_webview_window(MAIN_WINDOW)
        .ok_or_else(|| "找不到主窗口".to_string())?;
    let geom = Geometry {
        canvas: payload.rect,
        remote: session.size(),
        mode: payload.mode,
        dpr: payload.dpr,
    };
    // 输入直接送给会话，不经 IPC：鼠标移动的延迟全在渲染这一侧
    let input_session = session.clone();
    let input: Box<dyn Fn(DesktopInput) + Send + Sync> = Box::new(move |ev| {
        let _ = input_session.send_input(ev);
    });
    let app2 = app.clone();
    let view = match view::on_main_thread(&app, move || {
        view::DesktopView::create(&app2, &window, geom, input)
    }) {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            // 挂不上原生视图时前端会退回画布渲染（慢一个数量级）：留下日志便于排查
            log::error!("创建原生渲染视图失败：{e}");
            return Err(format!("创建原生渲染视图失败：{e}"));
        }
        Err(e) => {
            log::error!("切换到主线程失败：{e}");
            return Err(e);
        }
    };
    // 协议后端平时只发变化区域，新挂上的视图要先用整帧快照打底
    if let Some(snap) = session.snapshot().await {
        view.prime(snap);
    }
    registry.insert(backend_id, Arc::new(view));
    log::info!("原生渲染视图已挂上（画面走原生子视图，不再走画布）");
    Ok(ViewAttachResult {
        native: true,
        native_wheel: view::native_wheel(),
    })
}

/// 更新原生渲染视图的几何（画布移动、窗口缩放、切换缩放模式）
#[tauri::command]
pub async fn desktop_view_update(
    backend_id: String,
    payload: ViewAttachPayload,
    registry: State<'_, ViewRegistry>,
) -> Result<(), String> {
    let Some(view) = registry.get(&backend_id) else {
        return Ok(());
    };
    let geom = {
        let mut g = view.geometry();
        g.canvas = payload.rect;
        g.mode = payload.mode;
        g.dpr = payload.dpr;
        g
    };
    view.set_geometry(geom);
    Ok(())
}

/// 让位：浮层（菜单、模态框）压在画面上时，原生视图暂时退场
///
/// 原生视图是 webview 之上的兄弟视图，画面矩形内的网页浮层会被它盖住，
/// 也收不到点击（原生层会吞掉画面矩形内的鼠标事件）。让位 = 把画布矩形置零：
/// 后端据此隐藏原生视图，鼠标事件也随之放行给网页。
///
/// 退场前把最后一帧送回前端画到画布上，画面位置不会变成空白。
/// 复位由前端重新上报真实矩形完成（`desktop_view_update`）。
#[tauri::command]
pub async fn desktop_view_suspend(
    backend_id: String,
    suspended: bool,
    registry: State<'_, ViewRegistry>,
) -> Result<(), String> {
    let Some(view) = registry.get(&backend_id) else {
        return Ok(());
    };
    if !suspended {
        return Ok(());
    }
    // 先备好最后一帧：退场后画布上要有画面
    let snapshot = view.snapshot_payload();
    // 画布矩形置零 → 原生视图隐藏，鼠标事件放行
    let mut geom = view.geometry();
    geom.canvas = ViewRect::new(0.0, 0.0, 0.0, 0.0);
    view.set_geometry(geom);
    if let Some(payload) = snapshot {
        if let Some(channel) = registry.channel(&backend_id) {
            let rgba = crate::desktop::payload_to_rgba(&payload);
            let _ = channel.send(raw(encode_frame(FRAME_DESKTOP, &rgba)));
        }
    }
    Ok(())
}

/// 摘下原生渲染视图（切走会话、断开连接）
#[tauri::command]
pub async fn desktop_view_detach(
    backend_id: String,
    registry: State<'_, ViewRegistry>,
) -> Result<(), String> {
    registry.remove(&backend_id);
    Ok(())
}

/// 构造传输计划：直连 / 经 SSH 隧道 / 经跳板路由
fn build_transport(
    app: &AppHandle,
    payload: &DesktopConnectPayload,
    port: u16,
) -> Result<TransportPlan, String> {
    match payload.transport_mode.as_str() {
        "viaSsh" => {
            let ssh_host_id = payload
                .ssh_host_id
                .as_ref()
                .ok_or_else(|| "经 SSH 连接需要指定隧道用的 SSH 主机".to_string())?;
            let hosts = crate::store::load_hosts(app)?;
            let peer_host = hosts
                .iter()
                .find(|h| h.id == *ssh_host_id)
                .ok_or_else(|| format!("隧道用的 SSH 主机不存在：{ssh_host_id}"))?;
            // 隧道机的凭据：公钥优先，否则取钥匙串里的密码
            let auth = match peer_host.key_path.as_ref().filter(|p| !p.is_empty()) {
                Some(path) => AuthMethod::Key {
                    path: path.clone(),
                    passphrase: String::new(),
                },
                None => AuthMethod::Password(
                    crate::store::get_password(app, ssh_host_id).ok().flatten().unwrap_or_default(),
                ),
            };
            let host_key = crate::ipc::host_key_policy_for(
                app,
                &peer_host.ip,
                peer_host.port,
                payload.trust_host_key,
                payload.trust_fingerprint.as_deref(),
                payload.trust_host_key_persist,
            )?;
            let peer = SshPeer {
                host: peer_host.ip.clone(),
                port: peer_host.port,
                username: peer_host.user.clone(),
                auth,
                host_key,
            };
            // 隧道机自己的跳板路由（若有）：它自己也要经跳板才连得上
            let mut hops: Vec<JumpSpec> = Vec::new();
            let routes = crate::jump::load_jump_routes(app)?;
            let mut map = std::collections::HashMap::new();
            for h in hosts {
                map.insert(h.id.clone(), h);
            }
            if let Ok(chain) = crate::jump::resolve_chain(&routes, &map, ssh_host_id) {
                for hop in chain {
                    let key_path = map.get(&hop.host_id).and_then(|h| h.key_path.clone());
                    let hk = crate::ipc::host_key_policy_for(
                        app,
                        &hop.address,
                        hop.port,
                        false,
                        None,
                        true,
                    )?;
                    hops.push(JumpSpec {
                        host: hop.address,
                        port: hop.port,
                        username: hop.user,
                        auth: match key_path {
                            Some(p) if !p.is_empty() => AuthMethod::Key {
                                path: p,
                                passphrase: String::new(),
                            },
                            _ => AuthMethod::Password(
                                crate::store::get_password(app, &hop.host_id).ok().flatten().unwrap_or_default(),
                            ),
                        },
                        host_key: hk,
                        via_shell: hop.via_shell,
                        relay_prelude: hop.relay_prelude,
                        relay_command: hop.relay_command,
                    });
                }
            }
            // 链尾就是隧道机本身
            hops.push(JumpSpec {
                host: peer.host.clone(),
                port: peer.port,
                username: peer.username.clone(),
                auth: peer.auth.clone(),
                host_key: peer.host_key.clone(),
                via_shell: false,
                relay_prelude: String::new(),
                relay_command: String::new(),
            });
            Ok(TransportPlan {
                host: payload.host.clone(),
                port,
                ssh_peer: Some(peer),
                hops,
            })
        }
        "viaJump" => {
            // 跳板链由前端给出（凭据随每一跳），与 SSH 连接同一条路
            let hops = crate::ipc::build_jump_chain(app, &payload.jump_chain)?;
            Ok(TransportPlan {
                host: payload.host.clone(),
                port,
                ssh_peer: None,
                hops,
            })
        }
        _ => Ok(TransportPlan {
            host: payload.host.clone(),
            port,
            ssh_peer: None,
            hops: Vec::new(),
        }),
    }
}

/// 便于测试：构造一个不带凭据的策略
#[allow(dead_code)]
fn skip_host_key() -> HostKeyPolicy {
    HostKeyPolicy::SkipForTests
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 缩放取最接近的档位() {
        assert_eq!(nearest_scale_level(100), 100);
        assert_eq!(nearest_scale_level(200), 200);
        // 150 正好是一档
        assert_eq!(nearest_scale_level(150), 150);
        // 170 落在 150 与 175 之间，取更近的 175
        assert_eq!(nearest_scale_level(170), 175);
        // 越界的一律夹回区间内再取最近档
        assert_eq!(nearest_scale_level(0), 100);
        assert_eq!(nearest_scale_level(9999), 500);
    }

    #[test]
    fn 尺寸对齐到整宏块() {
        assert_eq!(align_to_macroblock(1280), 1280);
        assert_eq!(align_to_macroblock(2546), 2544);
        assert_eq!(align_to_macroblock(2559), 2544);
        assert_eq!(align_to_macroblock(16), 16);
        // 对齐后不会小到空
        assert_eq!(align_to_macroblock(1), 16);
    }
}

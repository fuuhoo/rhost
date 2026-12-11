//! 远程桌面的 IPC 命令。
//!
//! 帧经 Tauri `Channel<Vec<u8>>` 推给前端（与终端同一套二进制帧协议，
//! 新增帧类型见 `ssh/frame.rs`）；输入事件、剪贴板、断开走普通 invoke。

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tauri::ipc::Channel;
use tauri::{AppHandle, Manager, State};
use tokio::sync::mpsc;

use crate::desktop::manager::DesktopManager;
use crate::desktop::transport::{open_stream, SshPeer, TransportPlan};
use crate::desktop::view::{self, Geometry, ScaleMode, ViewRect, ViewRegistry};
use crate::desktop::{
    DesktopHandle, DesktopInput, DesktopProtocol, FRAME_DESKTOP,
    FRAME_DESKTOP_POINTER, FRAME_DESKTOP_RTT,
    FRAME_DESKTOP_CLIPBOARD, FRAME_DESKTOP_INFO,
};
use crate::ssh::frame::{encode_frame, FrameType};
use crate::ssh::{AuthMethod, HostKeyPolicy, JumpSpec};

/// 主窗口标签（原生渲染视图挂在它上面）
const MAIN_WINDOW: &str = "main";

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
    /// RDP 远端缩放（百分比）：100 = 100%，匹配显示器时传本机显示缩放
    #[serde(default)]
    pub device_scale_factor: Option<u32>,
    /// RDP 剪贴板同步（与远端共享剪贴板）
    #[serde(default)]
    pub clipboard: Option<bool>,
}

fn default_transport_mode() -> String {
    "direct".to_string()
}

fn default_true() -> bool {
    true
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
    channel: Channel<Vec<u8>>,
    app: AppHandle,
    manager: State<'_, DesktopManager>,
    registry: State<'_, ViewRegistry>,
) -> Result<DesktopConnectResult, String> {
    let protocol = match payload.protocol.to_ascii_lowercase().as_str() {
        "vnc" => DesktopProtocol::Vnc,
        "rdp" => DesktopProtocol::Rdp,
        other => return Err(format!("不支持的桌面协议：{other}")),
    };
    let port = payload.port.unwrap_or_else(|| protocol.default_port());
    let sid = uuid::Uuid::new_v4().to_string();

    // 传输计划
    let plan = build_transport(&app, &payload, port)?;

    // 打开字节流
    let opened = open_stream(&plan, &sid).await?;

    // 帧与剪贴板通道
    let (frame_tx, mut frame_rx) = mpsc::channel::<Vec<u8>>(8);
    let (clip_tx, mut clip_rx) = mpsc::channel::<String>(8);
    // 链路延迟与指针形状（RDP 专有）
    let (rtt_tx, mut rtt_rx) = mpsc::channel::<Vec<u8>>(8);
    let (pointer_tx, mut pointer_rx) = mpsc::channel::<Vec<u8>>(8);
    // 会话结束通知（前端据此显示断线浮层）
    let (exit_tx, mut exit_rx) = mpsc::channel::<String>(8);

    let session: DesktopHandle = match protocol {
        DesktopProtocol::Vnc => Arc::new(
            crate::desktop::vnc::VncSession::connect(
                opened.stream,
                payload.username.clone(),
                payload.password.clone(),
                frame_tx,
                clip_tx,
                exit_tx,
            )
            .await?,
        ),
        DesktopProtocol::Rdp => {
            // RDP 客户端引擎自己拨号（目的地只能是 TCP），因此不支持经跳板机连接
            if payload.transport_mode != "direct" {
                return Err("RDP 暂不支持经跳板机连接：客户端引擎只接受 TCP 目的地".to_string());
            }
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
            if let Some(v) = payload.device_scale_factor {
                opts.device_scale_factor = v.clamp(100, 500);
            }
            if let Some(v) = payload.clipboard {
                opts.clipboard = v;
            }
            Arc::new(
                crate::desktop::rdp::RdpSession::connect(
                    &payload.host,
                    port,
                    &username,
                    &password,
                    opts,
                    frame_tx,
                    clip_tx,
                    rtt_tx,
                    pointer_tx,
                    exit_tx,
                )
                .await?,
            )
        }
    };

    let info = session.info();
    manager.insert(sid.clone(), session.clone()).await;

    // 帧转发：画面帧 + 剪贴板帧 → 前端通道
    let frame_channel = channel.clone();
    let clip_channel = channel.clone();
    let view_registry = registry.inner().clone();
    let frame_sid = sid.clone();
    let frame_info = info.clone();
    tauri::async_runtime::spawn(async move {
        // 原生渲染视图在位时，画面直接进原生子视图：不再走 IPC，
        // 前端也不必再做整屏 ImageData 拷贝
        let mut cur = frame_info;
        let mut sent_size = (cur.width, cur.height);
        while let Some(payload) = frame_rx.recv().await {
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
                        let _ = frame_channel.send(encode_frame(
                            FRAME_DESKTOP_INFO,
                            json.to_string().as_bytes(),
                        ));
                    }
                }
                continue;
            }
            if frame_channel.send(encode_frame(FRAME_DESKTOP, &payload)).is_err() {
                break;
            }
        }
    });
    tauri::async_runtime::spawn(async move {
        while let Some(text) = clip_rx.recv().await {
            if clip_channel
                .send(encode_frame(FRAME_DESKTOP_CLIPBOARD, text.as_bytes()))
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
                .send(encode_frame(FrameType::Exit, payload.as_bytes()))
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
                .send(encode_frame(FRAME_DESKTOP_RTT, &payload))
                .is_err()
            {
                break;
            }
        }
    });
    let pointer_channel = channel.clone();
    tauri::async_runtime::spawn(async move {
        while let Some(payload) = pointer_rx.recv().await {
            if pointer_channel
                .send(encode_frame(FRAME_DESKTOP_POINTER, &payload))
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
    let _ = channel.send(encode_frame(FRAME_DESKTOP_INFO, &info_json.to_string().as_bytes()));

    Ok(DesktopConnectResult {
        backend_id: sid,
        protocol: info.protocol,
        encrypted: info.encrypted,
        name: info.name,
    })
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
    // 只有 RDP 能改远端桌面尺寸；VNC 由服务端自己决定（trait 默认实现忽略）
    session.resize(width, height, scale_factor);
    Ok(())
}

/// 关闭桌面会话
#[tauri::command]
pub async fn desktop_disconnect(
    backend_id: String,
    manager: State<'_, DesktopManager>,
    registry: State<'_, ViewRegistry>,
) -> Result<(), String> {
    registry.remove(&backend_id);
    manager.remove(&backend_id).await;
    Ok(())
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
    let view = view::on_main_thread(&app, move || {
        view::DesktopView::create(&app2, &window, geom, input)
    })??;
    // 协议后端平时只发变化区域，新挂上的视图要先用整帧快照打底
    if let Some(snap) = session.snapshot().await {
        view.prime(snap);
    }
    registry.insert(backend_id, Arc::new(view));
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

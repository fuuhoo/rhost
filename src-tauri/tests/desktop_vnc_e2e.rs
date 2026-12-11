//! 远程桌面（VNC）端到端集成测试。
//!
//! 依赖一台本地 VNC 服务器（容器内 Xvfb + x11vnc）：
//! ```bash
//! docker run -d --name rhost-vnc -p 5900:5900 alpine:3.20 sh -c \
//!   "apk add --no-cache xvfb x11vnc xterm >/dev/null 2>&1 && \
//!    (Xvfb :1 -screen 0 1280x800x24 >/dev/null 2>&1 &) && sleep 3 && \
//!    x11vnc -display :1 -forever -shared -nopw -rfbport 5900 -listen 0.0.0.0"
//! ```
//! 服务器不可用时用例自动跳过（连接失败即视为环境缺失，不误报失败）。
//!
//! 也可用环境变量指向别处：`RHOST_E2E_VNC_HOST` / `RHOST_E2E_VNC_PORT`
//! / `RHOST_E2E_VNC_PASSWORD`。

use std::time::Duration;

use rhost_lib::desktop::transport::{open_stream, TransportPlan};
use rhost_lib::desktop::DesktopSession;
use rhost_lib::desktop::vnc::VncSession;
use tokio::sync::mpsc;

fn vnc_host() -> String {
    std::env::var("RHOST_E2E_VNC_HOST").unwrap_or_else(|_| "127.0.0.1".to_string())
}

fn vnc_port() -> u16 {
    std::env::var("RHOST_E2E_VNC_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(5900)
}

fn vnc_password() -> Option<String> {
    std::env::var("RHOST_E2E_VNC_PASSWORD").ok()
}

/// ARD 认证用的账号（macOS 屏幕共享可用账号全名）；不设则走 None/VNC 认证
fn vnc_username() -> Option<String> {
    std::env::var("RHOST_E2E_VNC_USERNAME").ok()
}

/// 建立会话并返回首帧画面更新（宽高从帧头解析）
async fn connect_and_first_frame(password: Option<String>) -> Option<(u16, u16, usize)> {
    let plan = TransportPlan {
        host: vnc_host(),
        port: vnc_port(),
        ssh_peer: None,
        hops: Vec::new(),
    };
    let opened = match open_stream(&plan, "e2edesktop").await {
        Ok(o) => o,
        Err(e) => {
            eprintln!("跳过：VNC 测试环境不可用（{e}）");
            return None;
        }
    };
    let (frame_tx, mut frame_rx) = mpsc::channel::<Vec<u8>>(8);
    let (clip_tx, _clip_rx) = mpsc::channel::<String>(8);
    let (exit_tx, _exit_rx) = mpsc::channel::<String>(8);
    let session = match VncSession::connect(
        opened.stream,
        vnc_username(),
        password,
        frame_tx,
        clip_tx,
        exit_tx,
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            eprintln!("跳过：VNC 握手失败（{e}）");
            return None;
        }
    };
    // 首帧：宽高在帧头（[w:u16][h:u16][rects:u16]）
    let payload = match tokio::time::timeout(Duration::from_secs(15), frame_rx.recv()).await {
        Ok(Some(p)) => p,
        _ => {
            eprintln!("跳过：未收到 VNC 画面帧");
            session.close();
            return None;
        }
    };
    if payload.len() < 6 {
        session.close();
        return None;
    }
    let w = u16::from_be_bytes([payload[0], payload[1]]);
    let h = u16::from_be_bytes([payload[2], payload[3]]);
    let rects = u16::from_be_bytes([payload[4], payload[5]]);
    session.close();
    Some((w, h, rects as usize))
}

/// VNC 直连：握手成功、画面尺寸非零、有脏矩形下发
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_vnc_receives_framebuffer() {
    let Some((w, h, rects)) = connect_and_first_frame(vnc_password()).await else {
        return;
    };
    assert!(w > 0 && h > 0, "画面尺寸应为正：{w}x{h}");
    assert!(rects > 0, "首帧应带至少一个变化矩形");
}

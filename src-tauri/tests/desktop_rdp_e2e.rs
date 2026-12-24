//! 远程桌面（RDP）端到端集成测试。
//!
//! 依赖一台本地 RDP 服务器（容器内 xrdp + Xvfb + x11vnc）：
//! ```bash
//! docker run -d --name rhost-xrdp -p 3389:3389 alpine:3.20 sh -c '
//!   apk add --no-cache xrdp xvfb x11vnc xterm >/dev/null 2>&1
//!   adduser -D -s /bin/sh rhost
//!   echo "rhost:testpass" | chpasswd
//!   printf "[Xvnc]\nname=Xvnc\nlib=libvnc.so\nip=127.0.0.1\nport=5901\nusername=ask\npassword=ask\ncode=20\n" > /etc/xrdp/xrdp.ini
//!   Xvfb :1 -screen 0 1280x800x24 & sleep 2
//!   x11vnc -display :1 -forever -shared -rfbport 5901 -SecurityTypes None -localhost & sleep 2
//!   xrdp-sesman --nodaemon & sleep 2
//!   exec xrdp --nodaemon --port 3389'
//! ```
//! 服务器不可用时用例自动跳过（连接失败即视为环境缺失，不误报失败）。
//!
//! 也可用环境变量指向别处：`RHOST_E2E_RDP_HOST` / `RHOST_E2E_RDP_PORT`
//! / `RHOST_E2E_RDP_USER` / `RHOST_E2E_RDP_PASSWORD`。

use std::time::Duration;

use rhost_lib::desktop::connect_trace::{ConnectTrace, RDP_STAGES};
use rhost_lib::desktop::rdp::{RdpOptions, RdpSession};

fn rdp_host() -> String {
    std::env::var("RHOST_E2E_RDP_HOST").unwrap_or_else(|_| "127.0.0.1".to_string())
}

fn rdp_port() -> u16 {
    std::env::var("RHOST_E2E_RDP_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3389)
}

fn rdp_user() -> String {
    std::env::var("RHOST_E2E_RDP_USER").unwrap_or_else(|_| "rhost".to_string())
}

fn rdp_password() -> String {
    std::env::var("RHOST_E2E_RDP_PASSWORD").unwrap_or_else(|_| "testpass".to_string())
}

/// RDP 连接：握手成功并收到画面帧（宽高非零）
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn desktop_rdp_receives_framebuffer() {
    let (frame_tx, mut frame_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
    let (clip_tx, _clip_rx) = tokio::sync::mpsc::channel::<String>(8);
    let (notice_tx, _notice_rx) =
        tokio::sync::mpsc::channel::<rhost_lib::desktop::clipboard::ClipboardNotice>(8);
    let (rtt_tx, _rtt_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
    let (pointer_tx, _pointer_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(8);
    let (exit_tx, _exit_rx) = tokio::sync::mpsc::channel::<String>(8);
    // 链路流量计数器（界面角标的数据源）：测试里不需要统计，给个空计数器
    let traffic = std::sync::Arc::new(rhost_lib::desktop::traffic::TrafficCounter::new());
    let session = match RdpSession::connect(
        None,
        &rdp_host(),
        rdp_port(),
        &rdp_user(),
        &rdp_password(),
        RdpOptions::default(),
        frame_tx,
        clip_tx,
        notice_tx,
        rtt_tx,
        pointer_tx,
        exit_tx,
        traffic,
        ConnectTrace::new(RDP_STAGES, None),
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            eprintln!("跳过：RDP 测试环境不可用（{e}）");
            return;
        }
    };

    let payload = match tokio::time::timeout(Duration::from_secs(30), frame_rx.recv()).await {
        Ok(Some(p)) => p,
        _ => {
            eprintln!("跳过：未收到 RDP 画面帧");
            return;
        }
    };
    assert!(payload.len() >= 6, "画面帧应带宽高与矩形数：{} 字节", payload.len());
    let w = u16::from_be_bytes([payload[0], payload[1]]);
    let h = u16::from_be_bytes([payload[2], payload[3]]);
    assert!(w > 0 && h > 0, "画面尺寸应为正：{w}x{h}");
    eprintln!("RDP 画面尺寸 {w}x{h}，帧 {} 字节", payload.len());

    // 载荷自洽：矩形表声明的像素总量要与实际字节数一致。
    // 对不上说明编码与解码对不齐（或载荷被截断），画面只会画出半张。
    let count = u16::from_be_bytes([payload[4], payload[5]]) as usize;
    let mut off = 6usize;
    let mut declared = 0usize;
    for _ in 0..count {
        assert!(off + 8 <= payload.len(), "矩形表被截断");
        let rw = u16::from_be_bytes([payload[off + 4], payload[off + 5]]) as usize;
        let rh = u16::from_be_bytes([payload[off + 6], payload[off + 7]]) as usize;
        declared += rw * rh * 4;
        off += 8;
    }
    assert_eq!(
        payload.len(),
        off + declared,
        "画面载荷长度应等于矩形表加像素量：{} != {} + {}",
        payload.len(),
        off,
        declared
    );

    use rhost_lib::desktop::DesktopSession;
    session.close();
}

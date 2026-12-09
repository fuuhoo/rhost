//! 桌面连接的传输层。
//!
//! 一条桌面连接需要一条到目标端口的字节流。三种走法（对标 motty 的
//! 直连 / Connect through SSH / 跳板路由）：
//!
//! | 走法 | 字节流来源 |
//! |---|---|
//! | 直连 | 到 `host:port` 的 TCP 连接 |
//! | 经 SSH 主机隧道 | 先 SSH 连上那台 SSH 主机（它自己也可以有跳板路由），再从它开 `direct-tcpip` 通道到 `127.0.0.1:port` |
//! | 经跳板路由 | 用目标主机的跳板路由连到最后一跳跳板机，从那里开通道到 `host:port` |
//!
//! 后两种走法复用 SSH 跳板链（`ssh::session::connect_jump_chain`）：链上的
//! 每一跳各自认证、各自校验主机密钥；跳板机只给 shell 时仍可用终端中继。

use std::sync::Arc;

use russh::client;
use tokio::sync::{Mutex, Semaphore};

use crate::ssh::session::{connect_jump_chain, BoxedStream};
use crate::ssh::{AuthMethod, HostKeyPolicy, JumpSpec, SessionConfig};

/// 一台 SSH 对端（经 SSH 隧道时的「隧道机」）
#[derive(Debug, Clone)]
pub struct SshPeer {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: AuthMethod,
    pub host_key: HostKeyPolicy,
}

/// 桌面连接的传输参数
#[derive(Debug, Clone)]
pub struct TransportPlan {
    /// 直连目标地址
    pub host: String,
    pub port: u16,
    /// SSH 隧道机（None = 直连或经跳板路由）
    pub ssh_peer: Option<SshPeer>,
    /// 跳板链（连接顺序，最外层在前）：SSH 隧道机自身的跳板路由 + 隧道机
    pub hops: Vec<JumpSpec>,
}

/// 打开后的字节流与其保活句柄
pub struct OpenedStream {
    pub stream: BoxedStream,
    /// 承载这条流的 SSH 连接句柄（跳板/隧道机）：必须保活，句柄释放则通道断开
    pub keep_alive: Vec<Arc<Mutex<client::Handle<crate::ssh::session::ClientHandler>>>>,
}

impl OpenedStream {
    /// 关闭承载这条流的 SSH 连接
    pub async fn close(&self) {
        for handle in &self.keep_alive {
            let guard = handle.lock().await;
            let _ = guard.disconnect(russh::Disconnect::ByApplication, "", "").await;
        }
    }
}

/// 打开桌面连接的字节流
pub async fn open_stream(plan: &TransportPlan, sid: &str) -> Result<OpenedStream, String> {
    // 直连：没有 SSH 参与
    if plan.hops.is_empty() && plan.ssh_peer.is_none() {
        let tcp = crate::ssh::session::tcp_connect(&plan.host, plan.port, sid)
            .await
            .map_err(|e| e.to_string())?;
        return Ok(OpenedStream {
            stream: Box::new(tcp),
            keep_alive: Vec::new(),
        });
    }

    // 经 SSH：先把链连起来（链尾即隧道机或最后一跳跳板）
    let cfg = SessionConfig {
        host: plan.host.clone(),
        port: plan.port,
        username: plan
            .ssh_peer
            .as_ref()
            .map(|p| p.username.clone())
            .unwrap_or_default(),
        auth: plan
            .ssh_peer
            .as_ref()
            .map(|p| p.auth.clone())
            .unwrap_or(AuthMethod::Password(String::new())),
        cols: 80,
        rows: 24,
        motd: false,
        color_prompt: false,
        env: vec![],
        motd_logo: String::new(),
        keepalive: None,
        connect_timeout: Some(std::time::Duration::from_secs(30)),
        host_key: plan
            .ssh_peer
            .as_ref()
            .map(|p| p.host_key.clone())
            .unwrap_or(HostKeyPolicy::SkipForTests),
        single_channel: false,
        sftp_only: false,
        jump_chain: plan.hops.clone(),
    };

    let remote = crate::ssh::tunnel::RemoteRegistry::default();
    let global_conns = Arc::new(Semaphore::new(crate::ssh::tunnel::MAX_CONN_GLOBAL));
    let (last_hop, mut keep_alive) = connect_jump_chain(&cfg, sid, remote, global_conns)
        .await
        .map_err(|e| e.to_string())?;

    let Some(last) = last_hop else {
        return Err("未能建立 SSH 隧道：跳板链为空".to_string());
    };
    keep_alive.push(last.clone());

    // 从链尾开通道到桌面端口：
    // - 经 SSH 隧道：隧道机上的 127.0.0.1:port（同一台机器上的桌面服务）
    // - 经跳板路由：跳板机侧的 host:port（地址由跳板机解析）
    // 走法由链尾跳板决定（direct-tcpip 通道 / 只给 shell 时的终端中继）
    let (dial_host, dial_port) = match &plan.ssh_peer {
        Some(_) => ("127.0.0.1".to_string(), plan.port),
        None => (plan.host.clone(), plan.port),
    };
    let bastion = cfg.jump_chain.last().expect("链非空");
    let hop_index = cfg.jump_chain.len();
    let stream = crate::ssh::session::open_leg(&last, bastion, &dial_host, dial_port, hop_index)
        .await
        .map_err(|e| e.to_string())?;

    Ok(OpenedStream {
        stream,
        keep_alive,
    })
}

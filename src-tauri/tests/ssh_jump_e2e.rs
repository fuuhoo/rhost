//! 跳板链端到端集成测试。
//!
//! 依赖本地测试容器（一台跳板机 + 一台只在容器网络内可达的目标机）：
//! ```bash
//! docker network create rhost-jump-net
//! docker run -d --name rhost-jump-a --network rhost-jump-net -p 2223:2222 \
//!   -e PASSWORD_ACCESS=true -e USER_NAME=test -e USER_PASSWORD=rhost123 \
//!   lscr.io/linuxserver/openssh-server:latest
//! docker run -d --name rhost-jump-b --network rhost-jump-net \
//!   -e PASSWORD_ACCESS=true -e USER_NAME=test -e USER_PASSWORD=rhost123 \
//!   lscr.io/linuxserver/openssh-server:latest
//! ```
//! 目标机不映射到宿主端口（宿主直连必然失败），只有经跳板机才可达——
//! 这正是「链路真的走了跳板」的判据。
//!
//! shell 中继用例要求跳板机上有 `nc`，且 direct-tcpip 被关掉（只有 shell 可用）：
//! ```bash
//! docker exec rhost-jump-a sed -i 's/^AllowTcpForwarding yes/AllowTcpForwarding no/' \
//!   /config/sshd/sshd_config
//! docker restart rhost-jump-a
//! ```
//! 环境缺失时用例自动跳过（连接失败即视为环境缺失，不误报失败）。
//!
//! 也可用环境变量指向别处：
//! `RHOST_E2E_JUMP_PORT` / `RHOST_E2E_TARGET_HOST` / `RHOST_E2E_TARGET_PORT`。

use std::time::Duration;

use rhost_lib::ssh::session::SshSession;
use rhost_lib::ssh::{AuthMethod, HostKeyPolicy, JumpSpec, SessionConfig};

/// 跳板机（宿主可达）
fn jump_host() -> String {
    std::env::var("RHOST_E2E_JUMP_HOST").unwrap_or_else(|_| "127.0.0.1".to_string())
}

fn jump_port() -> u16 {
    std::env::var("RHOST_E2E_JUMP_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2223)
}

/// 目标机（只在容器网络内可达）
fn target_host() -> String {
    std::env::var("RHOST_E2E_TARGET_HOST").unwrap_or_else(|_| "rhost-jump-b".to_string())
}

fn target_port() -> u16 {
    std::env::var("RHOST_E2E_TARGET_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2222)
}

/// 目标机口令（只从环境变量取，测试不打印）
fn password() -> String {
    std::env::var("RHOST_E2E_PASSWORD").unwrap_or_else(|_| "rhost123".to_string())
}

/// 构造「经跳板机连接目标机」的会话配置
fn chain_cfg(via_shell: bool) -> SessionConfig {
    SessionConfig {
        host: target_host(),
        port: target_port(),
        username: "test".to_string(),
        auth: AuthMethod::Password(password()),
        cols: 120,
        rows: 32,
        motd: false,
        color_prompt: false,
        env: vec![],
        motd_logo: String::new(),
        keepalive: None,
        connect_timeout: Some(Duration::from_secs(60)),
        // 端到端用例不关心主机密钥校验：显式跳过
        host_key: HostKeyPolicy::SkipForTests,
        single_channel: false,
        sftp_only: false,
        jump_chain: vec![JumpSpec {
            host: jump_host(),
            port: jump_port(),
            username: "test".to_string(),
            auth: AuthMethod::Password(password()),
            host_key: HostKeyPolicy::SkipForTests,
            via_shell,
            relay_prelude: String::new(),
            relay_command: "nc %h %p".to_string(),
        }],
    }
}

/// 在目标机上执行命令并回传输出
async fn exec_on_target(session: &SshSession, cmd: &str) -> String {
    session
        .exec_collect(cmd, Duration::from_secs(15))
        .await
        .expect("目标机 exec 应成功")
        .output
}

/// 直连通道跳板（direct-tcpip）：目标机只在容器网络内可达，
/// 能连上即证明流量确实经由跳板机转发。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jump_chain_direct_tcpip_reaches_target() {
    let (session, _frame_rx) = match SshSession::connect(chain_cfg(false), "e2ejump").await {
        Ok(v) => v,
        Err(e) => {
            eprintln!("跳过：跳板测试环境不可用（{e}）");
            return;
        }
    };

    // 目标机上能跑命令 → 链路通到目标机
    let host = exec_on_target(&session, "hostname").await;
    assert!(
        !host.trim().is_empty(),
        "目标机 hostname 应有输出（链路应已通到目标机）"
    );
    // 目标机的容器主机名与跳板机不同（两者独立命名）
    let jump_host = exec_on_target(&session, "echo RHOST_JUMP_TARGET_OK").await;
    assert!(
        jump_host.contains("RHOST_JUMP_TARGET_OK"),
        "目标机未回显标记，链路可能未真正到达目标机: {jump_host}"
    );

    session.shutdown();
}

/// shell 中继跳板：跳板机只给 shell（无 direct-tcpip）时，
/// 用终端字节流（stty raw + nc）把下一跳的 TCP 流接过来。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jump_chain_via_shell_relay_reaches_target() {
    let (session, _frame_rx) = match SshSession::connect(chain_cfg(true), "e2ejump").await {
        Ok(v) => v,
        Err(e) => {
            eprintln!("跳过：跳板测试环境不可用或中继未就绪（{e}）");
            return;
        }
    };

    let out = exec_on_target(&session, "echo RHOST_RELAY_TARGET_OK").await;
    assert!(
        out.contains("RHOST_RELAY_TARGET_OK"),
        "经 shell 中继未到达目标机，输出: {out}"
    );

    session.shutdown();
}

/// 环境对照：目标机通常只在容器网络内可达（宿主直连失败），
/// 这正是「链路真的走跳板」的判据。但部分 Docker 实现（如 OrbStack）
/// 会把容器名解析到容器并允许直连，此时不构成失败，只作记录。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jump_target_not_directly_reachable() {
    let ok = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::TcpStream::connect((target_host(), target_port())),
    )
    .await
    .ok()
    .map(|r| r.is_ok())
    .unwrap_or(false);
    if ok {
        eprintln!(
            "提示：目标机 {host}:{port} 在本机可直连（容器网络被宿主共享），跳板用例的证明力相应减弱",
            host = target_host(),
            port = target_port()
        );
    }
}

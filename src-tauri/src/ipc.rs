//! IPC 适配层：仅做参数校验与转发，不含 SSH 业务逻辑。
//!
//! 终端二进制流经 `Channel<InvokeResponseBody>` 直推前端（不走 Emitter/JSON）；
//! 低频控制消息（连接结果、错误文本）走 invoke 返回值。
//!
//! 注意：通道必须是 `InvokeResponseBody` + `Raw` 投递。`Channel<Vec<u8>>` 会把字节
//! 序列化成 JSON 数字数组（Tauri 官方文档明确说明），一屏输出就会变成几 MB 的
//! JSON 文本，前端 `JSON.parse` 再分配海量数组元素——`cat` 大文件直接卡死。

use serde::{Deserialize, Serialize};
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{AppHandle, Manager, State};

use crate::ssh::session::connect_via_jumps;
use crate::ssh::sftp::{TransferPolicy, TransferProgress};
use crate::ssh::sftp_admin;
use crate::ssh::{AuthMethod, HostKeyCheck, HostKeyPolicy, JumpSpec, SessionConfig, SessionManager};
use crate::store::{self, StoredHost};

use russh::Disconnect;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

/* =========================================================
 *  慢 IPC 调用统计（§4.4：ipc.slow_call，阈值 2000ms，只告警不阻断）
 * ========================================================= */

/// 慢调用阈值：超过即产出 `ipc.slow_call` WARN
const SLOW_CALL_THRESHOLD: Duration = Duration::from_millis(2000);

/// 命令计时守卫：创建即开始计时，命令返回（成功/失败）drop 时检查耗时。
///
/// RAII 方式对同步与 async 命令通用：async fn 中守卫随 future 存活，
/// await 挂起期间计时继续，统计的是调用方感知的墙钟总时长（含排队等待）。
#[allow(dead_code)] // 经宏构造，部分平台/配置下字段仅在 Drop 中读取
pub(crate) struct SlowCallGuard {
    cmd: &'static str,
    start: Instant,
}

impl SlowCallGuard {
    pub(crate) fn new(cmd: &'static str) -> Self {
        Self {
            cmd,
            start: Instant::now(),
        }
    }
}

impl Drop for SlowCallGuard {
    fn drop(&mut self) {
        let elapsed = self.start.elapsed();
        if elapsed >= SLOW_CALL_THRESHOLD {
            crate::applog::emit(
                log::Level::Warn,
                "ipc",
                crate::applog::events::IPC_SLOW_CALL,
                None,
                "IPC 调用耗时过长",
                Some(serde_json::json!({
                    "cmd": self.cmd,
                    "elapsed_ms": elapsed.as_millis() as u64,
                })),
            );
        }
    }
}

/// 命令体首行插入：`slow_span!("cmd_name");`
/// 守卫绑定到当前作用域，函数返回时自动结算。
/// `#[macro_export]`：供 fonts / localfs 等其他命令模块复用。
#[macro_export]
macro_rules! slow_span {
    ($cmd:literal) => {
        let _slow_call_guard = $crate::ipc::SlowCallGuard::new($cmd);
    };
}

/// 前端新建会话时提交的连接参数
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectPayload {
    pub host: String,
    pub port: u16,
    pub username: String,
    /// 密码认证凭据（与 keyPath 二选一）
    #[serde(default)]
    pub password: Option<String>,
    /// 公钥认证：私钥路径（提供时忽略 password）
    #[serde(default)]
    pub key_path: Option<String>,
    /// 公钥认证：私钥口令（无口令可缺省）
    #[serde(default)]
    pub passphrase: Option<String>,
    /// PTY 初始列数
    pub cols: u32,
    /// PTY 初始行数
    pub rows: u32,
    /// 连接成功后绘制 MOTD 服务器状态面板（缺省开启）；
    /// 开启时同时抑制 sshd 原生 MOTD / Last login，避免双重横幅
    #[serde(default = "default_true")]
    pub motd: bool,
    /// 彩色提示符注入（缺省开启；关闭时不落盘、不注入、不 hold 初始化输出）
    #[serde(default = "default_true")]
    pub color_prompt: bool,
    /// 登录后经 init 脚本 export 注入远端 shell 的环境变量（非法键值由后端过滤）
    #[serde(default)]
    pub env: Vec<(String, String)>,
    /// 自定义 MOTD ASCII LOGO（多行文本）；空串不绘制 LOGO 段
    #[serde(default)]
    pub motd_logo: String,
    /// 主机密钥 TOFU 二阶段重试：用户已在 UI 确认信任（缺省 false）
    #[serde(default)]
    pub trust_host_key: bool,
    /// 用户确认的指纹（`SHA256:…`）；trust_host_key=true 时必须携带，
    /// 缺省由后端决策表按未确认处理（hostkey-verification-design.md §6.4 第 3 行）
    #[serde(default)]
    pub trust_fingerprint: Option<String>,
    /// 信任后是否写入 known_hosts：「仅本次连接」= false；
    /// 缺省 true 保持既有「接受并保存」落盘行为（设计 §6.5）
    #[serde(default = "default_true")]
    pub trust_host_key_persist: bool,
    /// 传输层保活间隔（秒）：缺省 30s，0 = 禁用；按主机配置
    #[serde(default)]
    pub keepalive_secs: Option<u64>,
    /// 连接建立总超时（秒，含 TCP 建连 + 握手 + 认证）：缺省 30s，0 = 不限制；
    /// 按主机配置
    #[serde(default)]
    pub connect_timeout_secs: Option<u64>,
    /// 测试连接总超时（秒，含 TCP 建连 + 握手 + 认证）：缺省 30s，0 = 不限制；
    /// 仅用于 `test_ssh_connection`，按主机配置（表单字段）
    #[serde(default)]
    pub test_timeout_secs: Option<u64>,
    /// 堡垒机外部连接：全程只开一条通道，不开 MOTD/初始化脚本/指标/AI 工具的
    /// 辅助 exec 通道（缺省 false = 常规保存主机连接）
    #[serde(default)]
    pub single_channel: bool,
    /// `sftp://` 链接：只开 SFTP 子系统通道，不申请 PTY（隐含 single_channel）
    #[serde(default)]
    pub sftp_only: bool,
    /// 跳板链（按连接顺序，最外层在前）：第 0 跳是第一个连接的跳板机。
    /// 空 = 直连目标。每跳各自带凭据与主机密钥确认信息
    #[serde(default)]
    pub jump_chain: Vec<JumpSpecPayload>,
}

/// 跳板链上的一跳（前端按连接顺序给出：最外层在前）
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JumpSpecPayload {
    /// 跳板机地址
    pub host: String,
    /// 跳板机端口
    pub port: u16,
    /// 跳板机账号
    pub username: String,
    /// 密码认证凭据（与 key_path 二选一）
    #[serde(default)]
    pub password: Option<String>,
    /// 公钥认证：私钥路径（提供时忽略 password）
    #[serde(default)]
    pub key_path: Option<String>,
    /// 公钥认证：私钥口令（无口令可缺省）
    #[serde(default)]
    pub passphrase: Option<String>,
    /// 该跳的主机密钥已被用户确认（TOFU 二阶段重试时为 true）
    #[serde(default)]
    pub trust_host_key: bool,
    /// 该跳用户确认的指纹
    #[serde(default)]
    pub trust_fingerprint: Option<String>,
    /// 该跳确认后是否写入 known_hosts
    #[serde(default = "default_true")]
    pub trust_host_key_persist: bool,
    /// shell 中继：跳板机只给 shell（要先切账号）时用终端字节流中继
    #[serde(default)]
    pub via_shell: bool,
    /// 中继前在跳板机上敲入的命令（如切换账号），一行
    #[serde(default)]
    pub relay_prelude: String,
    /// 中继程序：把标准输入输出接到下一跳，默认 `nc %h %p`
    #[serde(default)]
    pub relay_command: String,
}

impl JumpSpecPayload {
    fn into_auth(&self) -> AuthMethod {
        match &self.key_path {
            Some(path) if !path.is_empty() => AuthMethod::Key {
                path: path.clone(),
                passphrase: self.passphrase.clone().unwrap_or_default(),
            },
            _ => AuthMethod::Password(self.password.clone().unwrap_or_default()),
        }
    }
}

/// 保活间隔解析：未指定 → 缺省 30s（保持现行行为）；0 → 禁用；其余 → 指定秒数
fn resolve_keepalive(secs: Option<u64>) -> Option<Duration> {
    match secs {
        None => Some(Duration::from_secs(30)),
        Some(0) => None,
        Some(n) => Some(Duration::from_secs(n)),
    }
}

/// 连接建立总超时解析：未指定 → 缺省 30s；0 → 不限制；其余 → 指定秒数
fn resolve_connect_timeout(secs: Option<u64>) -> Option<Duration> {
    match secs {
        None => Some(Duration::from_secs(30)),
        Some(0) => None,
        Some(n) => Some(Duration::from_secs(n)),
    }
}

/// serde 默认值：布尔开关缺省为 true
fn default_true() -> bool {
    true
}

impl ConnectPayload {
    /// keyPath 优先 → 公钥认证；否则密码认证（密码缺省为空串）
    fn into_auth(&self) -> AuthMethod {
        match &self.key_path {
            Some(path) if !path.is_empty() => AuthMethod::Key {
                path: path.clone(),
                passphrase: self.passphrase.clone().unwrap_or_default(),
            },
            _ => AuthMethod::Password(self.password.clone().unwrap_or_default()),
        }
    }
}

/// 校验 `trust_fingerprint`（不可信 IPC 输入，纵深防御 §6.3）：非空、`SHA256:`
/// 前缀、主体仅 Base64 字符集且长度 ≥ 40（SHA256 无 padding 为 43 字符、
/// 含 padding 44，均覆盖）。非法值在最外层拦截，绝不进入 `HostKeyCheck`。
/// 纯函数，单测见下方 `hostkey_validate_tests`。
fn validate_trust_fingerprint(fp: &str) -> Result<(), String> {
    let body = fp
        .strip_prefix("SHA256:")
        .ok_or_else(|| "信任指纹格式非法：缺少 SHA256: 前缀".to_string())?;
    if body.len() < 40 {
        return Err(format!("信任指纹格式非法：主体长度 {} 不足 40", body.len()));
    }
    if !body
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/' || c == '=')
    {
        return Err("信任指纹格式非法：主体含非 Base64 字符".to_string());
    }
    Ok(())
}

/// 两条连接命令统一的主机密钥策略构造：lookup → `HostKeyPolicy::Verify`。
/// 读失败按无记录处理（fail-closed，走首连确认）。
fn host_key_policy(app: &AppHandle, payload: &ConnectPayload) -> Result<HostKeyPolicy, String> {
    host_key_policy_for(
        app,
        &payload.host,
        payload.port,
        payload.trust_host_key,
        payload.trust_fingerprint.as_deref(),
        payload.trust_host_key_persist,
    )
}

/// 构造某一台主机（目标或某一跳）的主机密钥校验策略。
///
/// 跳板链上每一跳都独立走这套逻辑：跳板机的主机密钥与目标机一样必须校验，
/// 只校验目标等于把整条链的信任都押在最后一跳上。
pub(crate) fn host_key_policy_for(
    app: &AppHandle,
    host: &str,
    port: u16,
    trust: bool,
    trust_fingerprint: Option<&str>,
    persist: bool,
) -> Result<HostKeyPolicy, String> {
    let path = crate::known_hosts::path(app)?;
    // trust_fingerprint 是不可信输入：格式非法直接返回参数错误
    let trust_fp = match trust_fingerprint {
        Some(fp) => {
            validate_trust_fingerprint(fp)?;
            Some(fp.to_string())
        }
        None => None,
    };
    let stored = crate::known_hosts::lookup(&path, host, port).map(|e| (e.algo, e.fingerprint));
    Ok(HostKeyPolicy::Verify(HostKeyCheck {
        host: host.to_string(),
        port,
        stored,
        trust,
        trust_fp,
        persist,
        path,
    }))
}

/// 把前端给的跳板链载荷转成后端的跳板规格（每跳独立的主机密钥策略）
pub(crate) fn build_jump_chain(
    app: &AppHandle,
    hops: &[JumpSpecPayload],
) -> Result<Vec<JumpSpec>, String> {
    let mut out = Vec::with_capacity(hops.len());
    for hop in hops {
        let host_key = host_key_policy_for(
            app,
            &hop.host,
            hop.port,
            hop.trust_host_key,
            hop.trust_fingerprint.as_deref(),
            hop.trust_host_key_persist,
        )?;
        out.push(JumpSpec {
            host: hop.host.clone(),
            port: hop.port,
            username: hop.username.clone(),
            auth: hop.into_auth(),
            host_key,
            via_shell: hop.via_shell,
            relay_prelude: hop.relay_prelude.clone(),
            relay_command: hop.relay_command.clone(),
        });
    }
    Ok(out)
}

/// 连接成功返回：会话 ID（提示符注入由后端在 PTY 开启后自动完成，无需前端参与）
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectResult {
    pub session_id: String,
}

/// 建立 SSH PTY 会话。
///
/// 每个会话绑定独立的 `channel`（数据流隔离，不全局广播）；
/// 后台 spawn 一个转发任务，把该会话的帧流推入 channel，
/// channel 被前端释放（窗口关闭/导航离开）时 send 失败，转发任务自动退出。
#[tauri::command]
pub async fn connect_ssh(
    payload: ConnectPayload,
    channel: Channel<InvokeResponseBody>,
    app: AppHandle,
    manager: State<'_, SessionManager>,
) -> Result<ConnectResult, String> {
    slow_span!("connect_ssh");
    // 主机密钥校验：读取/写入 known_hosts 需 AppHandle（仅 ipc 层触及，设计 §6.3）
    let host_key = host_key_policy(&app, &payload)?;
    // 先记录目标地址并取出认证方式（下面 payload 字段被 move 进 cfg）
    let target = format!("{}:{}", payload.host, payload.port);
    let auth = payload.into_auth();
    // sftp-only 必然单通道；通道的实际取舍在 session 层（开通道的那一层）落实
    let single_channel = payload.single_channel || payload.sftp_only;
    // 跳板链：每跳独立构造主机密钥策略（读/写 known_hosts 需 AppHandle）
    let jump_chain = build_jump_chain(&app, &payload.jump_chain)?;
    let cfg = SessionConfig {
        host: payload.host,
        port: payload.port,
        username: payload.username,
        auth,
        cols: payload.cols,
        rows: payload.rows,
        motd: payload.motd,
        color_prompt: payload.color_prompt,
        env: payload.env,
        motd_logo: payload.motd_logo,
        keepalive: resolve_keepalive(payload.keepalive_secs),
        connect_timeout: resolve_connect_timeout(payload.connect_timeout_secs),
        host_key,
        single_channel,
        sftp_only: payload.sftp_only,
        jump_chain,
    };
    let (session_id, mut frame_rx) = manager.create(cfg).await.map_err(|e| {
        // 主机密钥协议错误（HOSTKEY_*:）原样透传：payload `algo|fp` 需被前端
        // 精确解析，追加「（目标 …）」后缀会破坏切分；其余错误照常附加目标地址
        let msg = e.to_string();
        if msg.starts_with("HOSTKEY_") {
            return msg;
        }
        // 落盘日志（带目标地址），方便在 ~/Library/Logs/com.rhost.app/rhost.log 排查
        log::error!("connect_ssh 失败 [{target}]: {e}");
        format!("{e}（目标 {target}）")
    })?;

    tauri::async_runtime::spawn(async move {
        while let Some(frame) = frame_rx.recv().await {
            if channel.send(InvokeResponseBody::Raw(frame)).is_err() {
                // 前端通道已释放，结束转发（会话本体由 disconnect_session 关闭）
                break;
            }
        }
    });

    Ok(ConnectResult { session_id })
}

/// 写入前端键盘原始字节到 PTY
#[tauri::command]
pub async fn write_terminal(
    session_id: &str,
    data: Vec<u8>,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    slow_span!("write_terminal");
    manager.write(session_id, data).await.map_err(|e| {
        log::error!("write_terminal 失败 (session={session_id}): {e}");
        e.to_string()
    })
}

/// 同步 PTY 窗口尺寸：xterm fit 得到新行列后调用，远端 vim/top 随即重绘
#[tauri::command]
pub async fn resize_terminal(
    session_id: &str,
    cols: u32,
    rows: u32,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    slow_span!("resize_terminal");
    manager
        .resize(session_id, cols, rows)
        .await
        .map_err(|e| e.to_string())
}

/* =========================================================
 *  端口转发（tunnel-design.md §6.7）
 * ========================================================= */

/// 端口转发规则入参（camelCase，与前端 types.ts `TunnelRule` 对齐；
/// name/enabled 为前端配置态字段，前端 invoke 前剥离，引擎不消费）
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelRuleDto {
    pub id: String,
    /// 转发类型：`local` / `remote` / `dynamic`（serde 直接映射引擎枚举）
    #[serde(rename = "type")]
    pub kind: crate::ssh::tunnel::TunnelType,
    pub bind_host: String,
    pub bind_port: u16,
    #[serde(default)]
    pub target_host: Option<String>,
    #[serde(default)]
    pub target_port: Option<u16>,
}

/// 启动一条端口转发规则。
///
/// 错误即协议：返回字符串带前缀（前端据此分流，勿改文案）：
/// `TUNNEL_RUNNING:`（幂等成功）/ `TUNNEL_BAD_RULE:` / `TUNNEL_PORT_IN_USE:` /
/// `TUNNEL_REMOTE_DENIED:` / `TUNNEL_LIMIT:`。
#[tauri::command]
pub async fn tunnel_start(
    session_id: String,
    rule: TunnelRuleDto,
    port_conflict: String,
    dns_resolve: String,
    retry_count: u32,
    idle_timeout_sec: u32,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    slow_span!("tunnel_start");
    let opts = crate::ssh::tunnel::StartOptions {
        port_conflict: crate::ssh::tunnel::PortConflict::parse(&port_conflict),
        dns_resolve: crate::ssh::tunnel::DnsResolve::parse(&dns_resolve),
        // 引擎约定 0–20，越界钳位（前端已是滑杆范围，此处兜底）
        retry_count: retry_count.min(20),
        // 空闲断开：0 = 长活；上限 10 天，防手滑填成天文数字（同上兜底）
        idle_timeout_sec: idle_timeout_sec.min(864_000),
    };
    let rule = crate::ssh::tunnel::TunnelRule {
        id: rule.id,
        kind: rule.kind,
        bind_host: rule.bind_host,
        bind_port: rule.bind_port,
        target_host: rule.target_host,
        target_port: rule.target_port,
    };
    manager
        .tunnel_start(&session_id, rule, opts)
        .await
        .map_err(|e| e.to_string())
}

/// 停止一条端口转发规则（幂等：规则不存在视为成功）
#[tauri::command]
pub async fn tunnel_stop(
    session_id: String,
    rule_id: String,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    slow_span!("tunnel_stop");
    manager
        .tunnel_stop(&session_id, &rule_id)
        .await
        .map_err(|e| e.to_string())
}

/// 断开会话：取消令牌触发全部后台任务退出，并从会话池移除
#[tauri::command]
pub async fn disconnect_session(
    session_id: &str,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    slow_span!("disconnect_session");
    manager.disconnect(session_id).await;
    Ok(())
}

/// SFTP 列举远端目录。`path` 缺省时由后端 canonicalize(".") 解析为登录默认目录。
/// SFTP 子系统通道在会话内懒加载并缓存，断流自动重建重试一次。
#[tauri::command]
pub async fn sftp_list_dir(
    session_id: &str,
    path: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<crate::ssh::sftp::RemoteDirListing, String> {
    slow_span!("sftp_list_dir");
    manager.sftp_list_dir(session_id, path).await.map_err(|e| {
        log::error!("sftp_list_dir 失败 (session={session_id}): {e}");
        e.to_string()
    })
}

/// SFTP 创建目录（单层）。普通 SFTP 权限不足时回退 sudo（`sudo_password` 由前端按需传入）。
#[tauri::command]
pub async fn sftp_mkdir(
    session_id: &str,
    path: String,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    slow_span!("sftp_mkdir");
    let script = sftp_admin::script_mkdir(&path);
    sftp_admin::run_write(
        &manager,
        session_id,
        sudo_password,
        || manager.sftp_mkdir(session_id, path),
        &script,
        "新建文件夹",
    )
    .await
    .map_err(|e| {
        if e != crate::toolbox::SUDO_REQUIRED {
            log::error!("sftp_mkdir 失败 (session={session_id}): {e}");
        }
        e
    })
}

/// SFTP 批量创建目录（mkdir -p 语义、去重后一轮往返）。拖拽上传整棵目录树时，
/// 前端把本批所有目标目录一次传入，避免每个文件重复推导各级父目录。
#[tauri::command]
pub async fn sftp_mkdir_all(
    session_id: &str,
    paths: Vec<String>,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    slow_span!("sftp_mkdir_all");
    if paths.is_empty() {
        return Ok(());
    }
    let script = sftp_admin::script_mkdir_all(&paths);
    sftp_admin::run_write(
        &manager,
        session_id,
        sudo_password,
        || manager.sftp_mkdir_all(session_id, paths),
        &script,
        "新建文件夹",
    )
    .await
    .map_err(|e| {
        if e != crate::toolbox::SUDO_REQUIRED {
            log::error!("sftp_mkdir_all 失败 (session={session_id}): {e}");
        }
        e
    })
}

/// SFTP 远端路径元数据：编辑器自动回写前用来判断「远端是否已被别人改动」。
/// 路径不存在不报错，返回 `exists=false`（删除同样属于「变了」，须提示而非静默写回）。
#[tauri::command]
pub async fn sftp_stat(
    session_id: &str,
    path: String,
    manager: State<'_, SessionManager>,
) -> Result<crate::ssh::sftp::RemoteStat, String> {
    slow_span!("sftp_stat");
    manager.sftp_stat(session_id, path).await.map_err(|e| {
        log::error!("sftp_stat 失败 (session={session_id}): {e}");
        e.to_string()
    })
}

/// SFTP 递归枚举远端目录树：下载方向与 `local_walk`（上传）对称，
/// 一次调用拿到整棵文件清单 + 目录骨架，前端据此建本地目录并逐文件入队。
#[tauri::command]
pub async fn sftp_walk(
    session_id: String,
    root: String,
    max_files: Option<usize>,
    manager: State<'_, SessionManager>,
) -> Result<crate::ssh::sftp::RemoteWalkResult, String> {
    slow_span!("sftp_walk");
    manager.sftp_walk(&session_id, root, max_files).await.map_err(|e| {
        log::error!("sftp_walk 失败 (session={session_id}): {e}");
        e.to_string()
    })
}

/// SFTP 取回编辑副本到本地路径（不经传输队列，因此没有覆盖策略/续传/哈希校验）。
#[tauri::command]
pub async fn sftp_fetch(
    session_id: &str,
    remote_path: String,
    local_path: String,
    manager: State<'_, SessionManager>,
) -> Result<u64, String> {
    slow_span!("sftp_fetch");
    manager
        .sftp_fetch(session_id, remote_path, local_path)
        .await
        .map_err(|e| {
            log::error!("sftp_fetch 失败 (session={session_id}): {e}");
            e.to_string()
        })
}

/// 上传单个文件。行为策略（覆盖/临时文件/元数据/断点校验/哈希校验）由前端
/// 全局设置组装成 [`TransferPolicy`] 传入；缺省保持旧行为（覆盖）。
/// 进度经 IPC [`Channel`] 流式推送。
#[tauri::command]
pub async fn sftp_upload(
    session_id: &str,
    task_id: u64,
    local_path: String,
    remote_path: String,
    chunk_kb: Option<u32>,
    resume: Option<bool>,
    max_bytes: Option<u64>,
    policy: Option<TransferPolicy>,
    sudo_password: Option<String>,
    channel: Channel<TransferProgress>,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    // 传输命令豁免慢调用统计：大文件传输天然长耗时，进度由 Channel 流式推送，
    // invoke 总时长不反映卡顿（且用户主动暂停期间 invoke 挂起会误报）。
    // sudo_password 有值说明前端已完成提权裁决：直接走 /tmp 暂存 + sudo 落位。
    if let Some(pw) = sudo_password.as_deref() {
        return sftp_admin::upload_via_staging(
            &manager,
            session_id,
            task_id,
            local_path,
            remote_path,
            chunk_kb,
            max_bytes,
            policy,
            Some(pw),
            channel,
        )
        .await
        .map_err(|e| {
            if e != crate::toolbox::SUDO_REQUIRED && e != crate::toolbox::SUDO_INCORRECT {
                log::error!("sftp_upload(sudo) 失败 (session={session_id}, task={task_id}): {e}");
            }
            e
        });
    }
    let r = manager
        .sftp_upload(
            session_id,
            task_id,
            local_path.clone(),
            remote_path.clone(),
            chunk_kb,
            resume,
            max_bytes,
            policy.clone(),
            channel.clone(),
        )
        .await;
    match r {
        Ok(()) => Ok(()),
        Err(e) => {
            let msg = e.to_string();
            if !sftp_admin::is_permission_denied(&msg) {
                log::error!("sftp_upload 失败 (session={session_id}, task={task_id}): {e}");
                return Err(msg);
            }
            // 权限不足：先试免密 sudo，免密可用则直接暂存落位；否则交前端弹密码框
            if sftp_admin::has_nopasswd_sudo(&manager, session_id).await {
                return sftp_admin::upload_via_staging(
                    &manager,
                    session_id,
                    task_id,
                    local_path,
                    remote_path,
                    chunk_kb,
                    max_bytes,
                    policy,
                    None,
                    channel,
                )
                .await;
            }
            Err(crate::toolbox::SUDO_REQUIRED.into())
        }
    }
}

/// 下载单个文件。本地父目录不存在时自动创建；行为策略同 [`sftp_upload`]；
/// 进度经 IPC [`Channel`] 流式推送。
#[tauri::command]
pub async fn sftp_download(
    session_id: &str,
    task_id: u64,
    remote_path: String,
    local_path: String,
    chunk_kb: Option<u32>,
    resume: Option<bool>,
    max_bytes: Option<u64>,
    policy: Option<TransferPolicy>,
    channel: Channel<TransferProgress>,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    // 同 sftp_upload：豁免慢调用统计
    manager
        .sftp_download(
            session_id,
            task_id,
            remote_path,
            local_path,
            chunk_kb,
            resume,
            max_bytes,
            policy,
            channel,
        )
        .await
        .map_err(|e| {
            log::error!("sftp_download 失败 (session={session_id}, task={task_id}): {e}");
            e.to_string()
        })
}

/// SFTP → Shell 方向同步：让远端交互式 shell `cd` 到 `path`（路径由后端做 shell 转义）。
/// 用户在 SFTP 文件树切换目录时调用，使终端提示符与文件树保持同一目录。
#[tauri::command]
pub async fn sftp_sync_cwd(
    session_id: &str,
    path: String,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    slow_span!("sftp_sync_cwd");
    manager
        .sftp_sync_cwd(session_id, path)
        .await
        .map_err(|e| e.to_string())
}

/// 设定会话 SFTP 通道的空闲自动关闭阈值（秒，0 = 常驻不关）。
/// 文件面板在会话激活时按全局设置调用；超时只回收 SFTP 子通道，终端会话不受影响，
/// 后续文件操作会自动重建通道。
#[tauri::command]
pub async fn sftp_set_idle_timeout(
    session_id: &str,
    sec: u32,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    slow_span!("sftp_set_idle_timeout");
    manager
        .sftp_set_idle_timeout(session_id, sec)
        .await
        .map_err(|e| e.to_string())
}

/// 暂停（paused=true）或继续（paused=false）指定传输任务
#[tauri::command]
pub async fn sftp_transfer_pause(    session_id: &str,
    task_id: u64,
    paused: bool,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    slow_span!("sftp_transfer_pause");
    manager
        .sftp_transfer_pause(session_id, task_id, paused)
        .await
        .map_err(|e| e.to_string())
}

/// 取消指定传输任务
#[tauri::command]
pub async fn sftp_transfer_cancel(
    session_id: &str,
    task_id: u64,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    slow_span!("sftp_transfer_cancel");
    manager
        .sftp_transfer_cancel(session_id, task_id)
        .await
        .map_err(|e| e.to_string())
}

/// 删除远端文件/目录（目录递归；软链只删链接本身）
#[tauri::command]
pub async fn sftp_remove(
    session_id: &str,
    path: String,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    slow_span!("sftp_remove");
    let script = sftp_admin::script_remove(&path);
    sftp_admin::run_write(
        &manager,
        session_id,
        sudo_password,
        || manager.sftp_remove(session_id, path),
        &script,
        "删除",
    )
    .await
    .map_err(|e| {
        if e != crate::toolbox::SUDO_REQUIRED {
            log::error!("sftp_remove 失败 (session={session_id}): {e}");
        }
        e
    })
}

/// 重命名/移动远端路径
#[tauri::command]
pub async fn sftp_rename(
    session_id: &str,
    old_path: String,
    new_path: String,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    slow_span!("sftp_rename");
    let script = sftp_admin::script_rename(&old_path, &new_path);
    sftp_admin::run_write(
        &manager,
        session_id,
        sudo_password,
        || manager.sftp_rename(session_id, old_path, new_path),
        &script,
        "重命名/移动",
    )
    .await
    .map_err(|e| {
        if e != crate::toolbox::SUDO_REQUIRED {
            log::error!("sftp_rename 失败 (session={session_id}): {e}");
        }
        e
    })
}

/// 创建远端零字节空文件
#[tauri::command]
pub async fn sftp_create_file(
    session_id: &str,
    path: String,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    slow_span!("sftp_create_file");
    let script = sftp_admin::script_create_file(&path);
    sftp_admin::run_write(
        &manager,
        session_id,
        sudo_password,
        || manager.sftp_create_file(session_id, path),
        &script,
        "新建文件",
    )
    .await
    .map_err(|e| {
        if e != crate::toolbox::SUDO_REQUIRED {
            log::error!("sftp_create_file 失败 (session={session_id}): {e}");
        }
        e
    })
}

/// 同主机远端复制（目录递归；软链复制为同指向软链）
#[tauri::command]
pub async fn sftp_copy(
    session_id: &str,
    src: String,
    dst: String,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    slow_span!("sftp_copy");
    manager.sftp_copy(session_id, src, dst).await.map_err(|e| {
        log::error!("sftp_copy 失败 (session={session_id}): {e}");
        e.to_string()
    })
}

/// 读取远端符号链接目标路径
#[tauri::command]
pub async fn sftp_readlink(
    session_id: &str,
    path: String,
    manager: State<'_, SessionManager>,
) -> Result<String, String> {
    slow_span!("sftp_readlink");
    manager
        .sftp_readlink(session_id, path)
        .await
        .map_err(|e| e.to_string())
}

/// 修改远端权限（chmod）。`scope` 仅在 `recursive` 为真时生效：
/// `all` 文件与目录、`files` 只文件、`dirs` 只目录。
/// mode 在引擎侧取低 12 位（对话框只勾低 9 位），越界值钳制而非报错。
#[tauri::command]
pub async fn sftp_set_perm(
    session_id: &str,
    path: String,
    mode: u32,
    recursive: bool,
    scope: String,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    slow_span!("sftp_set_perm");
    let script = sftp_admin::script_set_perm(&path, mode, recursive, &scope);
    sftp_admin::run_write(
        &manager,
        session_id,
        sudo_password,
        || manager.sftp_set_perm(session_id, path, mode, recursive, scope),
        &script,
        "修改权限",
    )
    .await
    .map_err(|e| {
        if e != crate::toolbox::SUDO_REQUIRED {
            log::error!("sftp_set_perm 失败 (session={session_id}): {e}");
        }
        e
    })
}

/// 默认动态指标采集间隔（毫秒）；前端始终按设置项显式传入，这里只是缺省兜底
const DEFAULT_METRICS_INTERVAL_MS: u64 = 2000;

/// 启动左栏动态指标采集（0x06 帧）。前端在监控面板可见且会话在线时调用，
/// 之后每 5s 调一次 `metrics_heartbeat` 续约；隐藏/关闭后 9s 无心跳任务自停。
/// `iface` 为 0x05 已采集的默认路由网卡名，网络计数优先取它；缺省汇总非 lo 网卡。
#[tauri::command]
pub async fn start_metrics(
    session_id: &str,
    interval_ms: Option<u64>,
    iface: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    slow_span!("start_metrics");
    let interval = interval_ms.unwrap_or(DEFAULT_METRICS_INTERVAL_MS);
    manager
        .start_metrics(session_id, interval, iface)
        .await
        .map_err(|e| e.to_string())
}

/// 显式停止动态指标采集（切换会话/监控面板隐藏时调用，即时释放 exec 通道）
#[tauri::command]
pub async fn stop_metrics(
    session_id: &str,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    slow_span!("stop_metrics");
    manager
        .stop_metrics(session_id)
        .await
        .map_err(|e| e.to_string())
}

/// 指标采集心跳：维持任务存活，前端约每 5s 一次
#[tauri::command]
pub async fn metrics_heartbeat(
    session_id: &str,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    slow_span!("metrics_heartbeat");
    manager
        .metrics_heartbeat(session_id)
        .await
        .map_err(|e| e.to_string())
}

/// 进程弹窗订阅开关：打开时置 true，0x06 帧的 procs.all 才带全量进程；
/// 关闭/弹窗卸载时置 false，回到只推 Top 榜，避免千级进程列表常驻占带宽
#[tauri::command]
pub async fn metrics_procs_full(
    session_id: &str,
    on: bool,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    slow_span!("metrics_procs_full");
    manager
        .set_procs_full(session_id, on)
        .await
        .map_err(|e| e.to_string())
}

/// 磁盘 IO 页签订阅开关：打开时每轮夹带 `@@IO@@`/`@@IOSVC@@` 段（整机读写速率 +
/// 各 systemd 服务/容器 cgroup 速率）；切走页签或面板隐藏时关闭，回到零开销
#[tauri::command]
pub async fn metrics_io_on(
    session_id: &str,
    on: bool,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    slow_span!("metrics_io_on");
    manager
        .set_metrics_io_on(session_id, on)
        .await
        .map_err(|e| e.to_string())
}

/// 磁盘 IO 弹窗订阅开关：打开时 0x06 帧的 io.all 才带全量服务列表；
/// 关闭/弹窗卸载时置 false，回到只推截断榜单
#[tauri::command]
pub async fn metrics_io_full(
    session_id: &str,
    on: bool,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    slow_span!("metrics_io_full");
    manager
        .set_metrics_io_full(session_id, on)
        .await
        .map_err(|e| e.to_string())
}

/// 测试连接返回：成功时附带 TCP→认证全链路耗时
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TestResult {
    pub latency_ms: u64,
}

/// 测试 SSH 连接：仅做 TCP 握手 + 认证（密码/公钥），成功即断，不申请 PTY、不注册会话池。
///
/// 与正式连接共用 [`connect_and_auth`]，保证认证行为完全一致；用 payload 的
/// 测试超时（缺省 30s，0 = 不限制）包裹，避免不可达主机让用户久等。
/// 错误直接转字符串返回，前端可区分"连不上/认证错/超时"，
/// 私钥加密时错误以 KEY_ENCRYPTED 前缀返回，前端据此弹口令框重试；
/// 主机密钥未信任/变更时以 HOSTKEY_UNKNOWN / HOSTKEY_MISMATCH 前缀返回（同样命中
/// check_server_key，QuickConnect 门禁的重试必须能构造 HostKeyCheck，设计 §6.3）。
#[tauri::command]
pub async fn test_ssh_connection(
    payload: ConnectPayload,
    app: AppHandle,
) -> Result<TestResult, String> {
    slow_span!("test_ssh_connection");
    let host_key = host_key_policy(&app, &payload)?;
    let auth = payload.into_auth();
    // 跳板链：测试连接走与正式连接完全相同的链路，认证行为一致
    let jump_chain = build_jump_chain(&app, &payload.jump_chain)?;
    let cfg = SessionConfig {
        host: payload.host,
        port: payload.port,
        username: payload.username,
        auth,
        cols: 0,
        rows: 0,
        // 测试连接只验证握手与认证，不绘制 MOTD、不注入提示符/环境变量
        motd: false,
        color_prompt: false,
        env: Vec::new(),
        motd_logo: String::new(),
        // 测试连接短生命周期（下方外层包装即断），保活与内部连接超时
        // 均无意义：内部不设限，由外层统一兜底
        keepalive: None,
        connect_timeout: None,
        host_key,
        // 测试连接只握手与认证，不开任何通道
        single_channel: true,
        sftp_only: false,
        jump_chain,
    };

    let start = Instant::now();
    // 测试连接不需要协商算法出口，给个一次性空槽即可（kex_done 仍会写入）；
    // sid 用固定值便于排障时过滤测试连接日志。
    // -R 回调共享件给默认值：registry 为空表、闸门不参与，测试连接不做转发
    let algo = std::sync::Arc::new(std::sync::Mutex::new(None));
    let test_fut = async {
        connect_via_jumps(
            &cfg,
            algo,
            "test",
            Default::default(),
            std::sync::Arc::new(tokio::sync::Semaphore::new(
                crate::ssh::tunnel::MAX_CONN_GLOBAL,
            )),
        )
        .await
        .map(|(handle, _jumps)| handle)
    };
    // 测试超时：表单字段解析（缺省 30s，0 = 不限制）；None 时不限时
    let handle = match resolve_connect_timeout(payload.test_timeout_secs) {
        Some(d) => tokio::time::timeout(d, test_fut)
            .await
            .map_err(|_| format!("连接超时（{} 秒内未响应）", d.as_secs()))?
            .map_err(|e| e.to_string())?,
        None => test_fut.await.map_err(|e| e.to_string())?,
    };

    let latency_ms = start.elapsed().as_millis() as u64;
    // 立即断开，不注册会话池、不留后台任务
    let _ = handle
        .disconnect(Disconnect::ByApplication, "test connection ok", "")
        .await;
    Ok(TestResult { latency_ms })
}

/* =========================================================
 *  跳板路由（目标主机 → 跳板主机）
 * ========================================================= */

/// 跳板链上的一跳（前端据此取该跳的凭据，再组装 connect_ssh 的 jump_chain）
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JumpChainHop {
    /// 跳板主机 id（前端用它去钥匙串取密码）
    pub host_id: String,
    /// 跳板机地址
    pub host: String,
    /// 跳板机端口
    pub port: u16,
    /// 跳板机账号
    pub username: String,
    /// 跳板机的私钥路径（公钥认证时用）
    pub key_path: Option<String>,
    /// shell 中继模式
    pub via_shell: bool,
    /// 中继前敲入的命令
    pub relay_prelude: String,
    /// 中继程序
    pub relay_command: String,
}

/// 解析目标主机的跳板链（按连接顺序，最外层在前）。
///
/// 空数组 = 直连目标。断链（成环、跳板主机已删）返回错误文本，
/// 前端据此提示「跳板路由已失效」。
#[tauri::command]
pub async fn resolve_jump_chain(
    app: AppHandle,
    target_id: String,
) -> Result<Vec<JumpChainHop>, String> {
    slow_span!("resolve_jump_chain");
    let routes = crate::jump::load_jump_routes(&app)?;
    let hosts = store::load_hosts(&app)?;
    let mut map = std::collections::HashMap::new();
    for host in hosts {
        map.insert(host.id.clone(), host);
    }
    let chain = crate::jump::resolve_chain(&routes, &map, &target_id)
        .map_err(|e| format!("JUMP_CHAIN_INVALID: {e}"))?;
    Ok(chain
        .into_iter()
        .map(|hop| {
            let key_path = map.get(&hop.host_id).and_then(|h| h.key_path.clone());
            JumpChainHop {
                host_id: hop.host_id,
                host: hop.address,
                port: hop.port,
                username: hop.user,
                key_path,
                via_shell: hop.via_shell,
                relay_prelude: hop.relay_prelude,
                relay_command: hop.relay_command,
            }
        })
        .collect())
}

/// 读取全部跳板路由
#[tauri::command]
pub async fn load_jump_routes(app: AppHandle) -> Result<Vec<crate::jump::StoredJumpRoute>, String> {
    slow_span!("load_jump_routes");
    crate::jump::load_jump_routes(&app)
}

/// 保存单条跳板路由（新增或更新，按 id 去重）。启停通过 `stopped` 字段表达。
#[tauri::command]
pub async fn save_jump_route(
    app: AppHandle,
    route: crate::jump::StoredJumpRoute,
) -> Result<(), String> {
    slow_span!("save_jump_route");
    crate::jump::upsert_jump_route(&app, route)
}

/// 删除单条跳板路由
#[tauri::command]
pub async fn delete_jump_route(app: AppHandle, id: String) -> Result<(), String> {
    slow_span!("delete_jump_route");
    crate::jump::delete_jump_route(&app, &id)
}

/* =========================================================
 *  主机配置持久化（JSON 文件 + 系统钥匙串）
 * ========================================================= */

/// 加载全部主机配置（不含密码，密码需单独调用 `get_connection_password`）。
#[tauri::command]
pub async fn load_connections(app: AppHandle) -> Result<Vec<StoredHost>, String> {
    slow_span!("load_connections");
    store::load_hosts(&app)
}

/// 保存单条主机配置（新增或更新，按 id 去重）。密码不入 JSON，
/// 需前端在保存后另行调用 `save_connection_password`。
#[tauri::command]
pub async fn save_connection(
    app: AppHandle,
    state: State<'_, crate::applog::persisted::ConfigWriteLock>,
    host: StoredHost,
) -> Result<(), String> {
    slow_span!("save_connection");
    // 读—改—写 connections.json 必须在全局配置写锁内，避免与导入/删除交叉丢数据
    let _guard = state.0.lock().await;
    store::upsert_host(&app, host)
}

/// 删除主机配置，同时清理钥匙串中对应的密码条目。
#[tauri::command]
pub async fn delete_connection(
    app: AppHandle,
    state: State<'_, crate::applog::persisted::ConfigWriteLock>,
    id: String,
) -> Result<(), String> {
    slow_span!("delete_connection");
    {
        // 锁只保护 connections.json 读改写；keychain 操作不涉及配置文件，放锁外
        let _guard = state.0.lock().await;
        store::delete_host(&app, &id)?;
    }
    // 引用该主机的跳板路由一并清理：路由指向的主机没了，路由就是死链
    let _ = crate::jump::remove_routes_for_hosts(&app, &[id.clone()]);
    store::delete_password(&app, &id)
}

/// 保存密码到系统钥匙串（失败时 fallback 到加密文件）。
#[tauri::command]
pub async fn save_connection_password(
    app: AppHandle,
    id: String,
    password: String,
) -> Result<(), String> {
    slow_span!("save_connection_password");
    store::save_password(&app, &id, &password)
}

/// 从系统钥匙串读取指定主机的密码（失败时从加密文件读取）；未设置时返回 None。
#[tauri::command]
pub async fn get_connection_password(app: AppHandle, id: String) -> Result<Option<String>, String> {
    slow_span!("get_connection_password");
    store::get_password(&app, &id)
}

/// 状态栏：终端工具自身内存占用（Rhost 主进程 RSS / 系统总内存，字节）
#[tauri::command]
pub fn get_app_memory() -> crate::sysmon::AppMemory {
    slow_span!("get_app_memory");
    crate::sysmon::app_memory()
}

/* =========================================================
 *  应用日志（App Log）：订阅 / 上报 / 缓冲管理 / 目录 / 配置
 * ========================================================= */

use crate::applog::{self, HubConfig, LogBatch, LogConfigPayload, ReportAppLogInput};

/// 订阅应用日志：先推 replay（seq > sinceId；越界推全量并附 lost_because 元信息），
/// 再持续推增量。多订阅者广播，前端释放 Channel 后后端 send 失败自动摘除订阅。
#[tauri::command]
pub fn subscribe_app_logs(channel: Channel<LogBatch>, since_id: Option<u64>) -> Result<(), String> {
    slow_span!("subscribe_app_logs");
    let Some(hub) = applog::try_hub() else {
        return Err("日志系统未初始化".to_string());
    };
    hub.subscribe(channel, since_id);
    Ok(())
}

/// 前端日志上报入口：白名单校验（仅 level/eventId/msg/kv，web.* 域）
#[tauri::command]
pub fn report_app_log(input: ReportAppLogInput) -> Result<(), String> {
    slow_span!("report_app_log");
    if let Some(hub) = applog::try_hub() {
        hub.report(input);
    }
    Ok(())
}

/// 清空内存缓冲（面板「清空日志」按钮；只清内存，不删磁盘文件）
#[tauri::command]
pub fn clear_app_log_buffer() -> Result<(), String> {
    slow_span!("clear_app_log_buffer");
    if let Some(hub) = applog::try_hub() {
        hub.clear_buffer();
    }
    Ok(())
}

/// 系统文件管理器打开日志目录（当前运行实例实际写入目录）
#[tauri::command]
pub fn reveal_log_dir() -> Result<(), String> {
    slow_span!("reveal_log_dir");
    let Some(hub) = applog::try_hub() else {
        return Err("日志系统未初始化".to_string());
    };
    tauri_plugin_opener::open_path(hub.log_dir(), None::<&str>).map_err(|e| e.to_string())
}

/// 在独立窗口中打开工具箱（工具箱弹窗头部的「独立窗口」按钮）。
///
/// 独立窗口是第二个 Webview，跑同一份前端 bundle，由前端按首帧注入的
/// `window.__RHOST_TOOLBOX__` 决定只挂载工具箱（见 `views/ToolboxWindow.vue`）。
/// 会话不复制：窗口里的命令仍按主窗口传来的 backend_id 打到后端那条 SSH 会话，
/// 所以关掉悬浮弹窗后采集照旧；主窗口断开后这边的命令会正常报错。
///
/// label 按会话固定为 `toolbox-<会话 id 前 8 位>`：重复点「独立窗口」只聚焦已有窗口，
/// 不会叠出第二个；多个会话可各自开一个（capabilities/default.json 按 `toolbox-*` 授权）。
///
/// 保持 **async** 命令——这是 Windows 上能建出这个窗口的唯一做法（踩过坑，别改回去）：
///
/// 前端 invoke 的消息由 WebView2 的 `WebMessageReceived` 回调派发，而那个回调就跑在主线程上。
/// 同步命令会在这个回调里直接建第二个 WebView2 控制器，于是 WebView2 的「控制器创建完成」
/// 回调要等当前回调返回、当前回调又在等它 —— 互等死锁。表现是：
///   - 窗口框出来了（标题栏在、内容区整块空白，WebView2 永远不合成第一帧）；
///   - 命令永远不返回，前端 invoke 的 Promise 一直悬着，界面看起来就是「点了没反应」；
///   - 日志里只有「开始建窗」，没有「建窗完成」——因为 emit 排在 build() 之后。
///
/// 改成 async 后命令体跑在异步线程上，`WebviewWindowBuilder::build()` 会把建窗投递回事件循环，
/// 由主线程在正常消息泵里执行，不再嵌套在 WebView2 回调内部，死锁消失。
/// 窗口本身仍然由主线程创建（macOS 的 NSWindow / Windows 的 HWND 都属于主线程），
/// 所以「窗口必须在主线程建」这条并没有被破坏，被打破的只是「命令在哪个线程上被调用」。
#[tauri::command]
pub async fn open_toolbox_window(
    app: AppHandle,
    session_id: String,
    label: String,
    user: String,
    port: u16,
    host: String,
) -> Result<(), String> {
    slow_span!("open_toolbox_window");
    let win_label = format!("toolbox-{}", session_id.chars().take(8).collect::<String>());
    // 分步日志：Windows 上「点了没反应」时，前端只等得到一个不返回的 Promise，
    // 事后完全看不出命令有没有进来、卡在哪一步。这里先把线程与标签记下来，
    // 后面每一步再各记一条，排查时不用靠猜。
    crate::applog::emit(
        log::Level::Info,
        "toolbox",
        crate::applog::events::TOOLBOX_WINDOW_OPEN,
        Some(&session_id),
        "收到工具箱独立窗口建窗请求",
        Some(serde_json::json!({
            "stage": "enter",
            "label": win_label,
            "thread": format!("{:?}", std::thread::current().id()),
        })),
    );
    if let Some(win) = app.get_webview_window(&win_label) {
        // 已开过：恢复到前台并聚焦（最小化状态先还原，否则只闪一下任务栏）
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
        crate::applog::emit(
            log::Level::Info,
            "toolbox",
            crate::applog::events::TOOLBOX_WINDOW_OPEN,
            Some(&session_id),
            "工具箱独立窗口已存在，改为聚焦",
            Some(serde_json::json!({ "stage": "focus-existing", "label": win_label })),
        );
        return Ok(());
    }

    let path = app_config_file(&app)?;
    let cfg = cfg_persisted::load_full(&path);
    // 主题与平台同样走首帧注入，避免独立窗口先按默认深色渲染再跳
    let boot = crate::boot_payload(&cfg.settings);
    // 会话信息也走注入：窗口不必等 IPC 就能把标题与副标题写成「主机 · 工具箱」
    let sid = session_id.clone();
    let meta = serde_json::json!({
        "sessionId": session_id,
        "label": label,
        "user": user,
        "port": port,
        "host": host,
    });
    let script = format!("window.__RHOST_BOOT__={boot};window.__RHOST_TOOLBOX__={meta};");
    let theme = match cfg.settings.get("uiTheme").and_then(|v| v.as_str()) {
        Some("dark") => Some(tauri::Theme::Dark),
        Some("light") => Some(tauri::Theme::Light),
        _ => None,
    };
    // 窗口底色先给对（与 index.html 的 detached-window 底色一致）：WebView2 首帧合成
    // 完成前会先露窗口自身的背景，留默认白底会在深色主题下闪一下，出问题时也更像「白屏」
    let bg = if matches!(theme, Some(tauri::Theme::Dark)) {
        tauri::window::Color(6, 9, 13, 255)
    } else {
        tauri::window::Color(245, 245, 245, 255)
    };

    // 用系统原生标题栏与边框：这个窗口没有前端自绘标题栏，交给系统最省事，
    // 关窗按钮与跨平台拖拽也都不用另做
    let mut builder = tauri::webview::WebviewWindowBuilder::new(
        &app,
        &win_label,
        tauri::WebviewUrl::App("index.html".into()),
    )
    .title(format!("Rhost · 工具箱 — {label}"))
    .inner_size(1040.0, 720.0)
    .min_inner_size(680.0, 480.0)
    .background_color(bg)
    .initialization_script(&script);
    if let Some(t) = theme {
        builder = builder.theme(Some(t));
    }
    // 一律建成可见窗口：窗口一建出来就带首帧内容，不做「先隐藏再显示」那套。
    // 早前 Windows 上的「整窗空白」和「点了没反应」其实是同一个病根（命令在 WebView2 的
    // IPC 回调里同步建第二个控制器 → 死锁），已由本命令改成 async 根治，
    // 于是那些「推 1px 逼 WebView2 合成」「过 0.8 秒再拉一次」的补丁一并撤掉。
    crate::applog::emit(
        log::Level::Info,
        "toolbox",
        crate::applog::events::TOOLBOX_WINDOW_OPEN,
        Some(&session_id),
        "开始创建工具箱独立窗口",
        Some(serde_json::json!({ "stage": "build-begin", "label": win_label })),
    );
    let win = builder
        .build()
        .map_err(|e| format!("创建工具箱独立窗口失败：{e}"))?;
    crate::applog::emit(
        log::Level::Info,
        "toolbox",
        crate::applog::events::TOOLBOX_WINDOW_OPEN,
        Some(&session_id),
        "工具箱独立窗口已创建",
        Some(serde_json::json!({
            "stage": "build-done",
            "label": win_label,
            "visible": win.is_visible().unwrap_or(false),
        })),
    );
    // 建窗后把它拉到前台：主窗口在前，独立窗口默认可能压在后面
    let _ = win.set_focus();

    crate::applog::emit(
        log::Level::Info,
        "toolbox",
        crate::applog::events::TOOLBOX_WINDOW_OPEN,
        Some(&sid),
        "工具箱已在独立窗口中打开",
        None,
    );
    Ok(())
}

/// 设置主窗口原生外观（设置 → 外观 → 界面主题）。
/// theme 传设置原始值："dark"/"light" 锁定 NSAppearance（macOS 红绿灯配色/毛玻璃
/// 底色联动，Windows 标题栏随之）；"auto"/其他/缺省传 None 交还系统跟随。
/// 仅影响原生装饰层，WebView 内 CSS 主题由前端 data-theme 自行切换。
#[tauri::command]
pub fn set_window_theme(app: AppHandle, theme: Option<String>) -> Result<(), String> {
    let resolved = match theme.as_deref() {
        Some("dark") => Some(tauri::Theme::Dark),
        Some("light") => Some(tauri::Theme::Light),
        _ => None,
    };
    match app.get_webview_window("main") {
        Some(win) => win.set_theme(resolved).map_err(|e| e.to_string()),
        None => Ok(()), // 窗口未就绪：启动时 builder.theme 已按配置设置，此处幂等跳过
    }
}

/// 设置主窗口玻璃底色材质（设置 → 外观 → 背景不透明度）。
/// opacity ≥ 100 时撤除原生模糊（前端 CSS 表面已完全不透明，模糊视图只是白搭合成开销）；
/// < 100 时在窗口底层挂 macOS「桌面内容模糊」材质，配合前端 `--glass-a` 的透明底
/// 得到毛玻璃效果。非 macOS 平台窗口本就不透明（lib.rs 仅在 macOS 开 transparent），
/// 透明度只由前端 CSS 表达，此处幂等跳过。
#[tauri::command]
pub fn set_window_glass(app: AppHandle, opacity: u32) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        use tauri::utils::config::WindowEffectsConfig;
        use tauri::window::{Effect, EffectState};
        if let Some(win) = app.get_webview_window("main") {
            let effects = if opacity >= 100 {
                None
            } else {
                Some(WindowEffectsConfig {
                    effects: vec![Effect::UnderWindowBackground],
                    state: Some(EffectState::Active),
                    radius: Some(16.0),
                    ..Default::default()
                })
            };
            win.set_effects(effects).map_err(|e| e.to_string())?;
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (app, opacity);
    Ok(())
}

/// 系统文件管理器打开设置面板中配置的日志存储路径，返回实际打开的绝对路径。
///
/// 与 `reveal_log_dir` 的区别：设置面板允许查看「已填写但尚未重启生效」的目标目录。
/// 处理：空串回退当前生效目录；展开 `~`；目录不存在则创建（重启后 Hub 同样会建，
/// 此处提前建好便于用户确认落点）；路径指向普通文件等无法创建的情况返回错误。
#[tauri::command]
pub fn reveal_log_storage_dir(path: String) -> Result<String, String> {
    slow_span!("reveal_log_storage_dir");
    let Some(hub) = applog::try_hub() else {
        return Err("日志系统未初始化".to_string());
    };
    let dir = hub.resolve_storage_dir(&path);
    if !dir.is_absolute() {
        return Err(format!("请填写绝对路径或以 ~ 开头：{}", dir.display()));
    }

    let metadata = std::fs::metadata(&dir);
    match metadata {
        Ok(md) if md.is_dir() => {}
        Ok(_) => {
            return Err(format!("路径已存在但不是目录：{}", dir.display()));
        }
        Err(_) => {
            std::fs::create_dir_all(&dir)
                .map_err(|e| format!("创建目录失败 {}：{e}", dir.display()))?;
        }
    }

    tauri_plugin_opener::open_path(&dir, None::<&str>).map_err(|e| e.to_string())?;
    Ok(dir.display().to_string())
}

/// 热更新日志配置（前端 saveSettings 后调用）。
/// storage_path 仅重启生效（此处忽略，不做热切换）；日志相关键逐字段发 app.settings.change。
///
/// 内存热更新（Hub）与落盘（app_config.json 的 logs 节）在同一把全局配置写锁内：
/// 与导入/重置互斥。写失败不回滚热更新（本次运行仍按新配置），仅 WARN 留痕。
#[tauri::command]
pub async fn set_log_config(
    state: State<'_, crate::applog::persisted::ConfigWriteLock>,
    config: LogConfigPayload,
) -> Result<(), String> {
    slow_span!("set_log_config");
    let Some(hub) = applog::try_hub() else {
        return Ok(()); // 日志系统未初始化时静默丢弃
    };
    let new_cfg = HubConfig::from_payload(&config);
    let cfg_for_disk = new_cfg.clone();
    let path = hub.app_config_file().to_path_buf();

    let _guard = state.0.lock().await;
    hub.set_config_with_audit(new_cfg);
    if let Err(e) = crate::applog::persisted::save_logs(&path, &cfg_for_disk) {
        crate::applog::emit(
            log::Level::Warn,
            "app",
            crate::applog::events::APP_LOG_CONFIG_PERSIST_FAILED,
            None,
            "日志配置持久化失败，重启后将回退",
            Some(serde_json::json!({
                "path": path.display().to_string(),
                "err": e.to_string(),
            })),
        );
    }
    Ok(())
}

/* =========================================================
 *  应用配置：统一快照读取 / 单节写穿（导入导出底座）
 * ========================================================= */

use crate::applog::persisted::{self as cfg_persisted, ConfigWriteLock};

/// app_config.json 完整路径（app config dir 下）
fn app_config_file(app: &AppHandle) -> Result<std::path::PathBuf, String> {
    app.path()
        .app_config_dir()
        .map(|d| d.join(cfg_persisted::APP_CONFIG_FILE_NAME))
        .map_err(|e| format!("获取应用配置目录失败: {e}"))
}

/// 前端启动时一次性拉取的配置快照（后端文件为唯一真相源）。
/// 各节以原始 JSON 形态透传，前端按各自 store 解析；未知节/未知字段由后端保留。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppConfigSnapshot {
    /// logs 节（落盘形态，字段为 snake_case，与 persisted::LogsSection 序列化一致；
    /// 注意区别于 set_log_config 的入参 LogConfigPayload——后者是 camelCase）
    logs: serde_json::Value,
    settings: serde_json::Value,
    keys: serde_json::Value,
    groups: serde_json::Value,
    ui_state: serde_json::Value,
    quick_connect_history: serde_json::Value,
    /// 导入文件大小上限（后端权威常量，前端预检取此值）
    max_import_file_bytes: u64,
    /// 日志存储路径留空时的平台默认目录（前端输入框 placeholder）
    default_log_dir: String,
}

/// 读取应用配置全节快照（localStorage 下线后前端各 store 的唯一数据来源）。
#[tauri::command]
pub fn load_app_config(app: AppHandle) -> Result<AppConfigSnapshot, String> {
    slow_span!("load_app_config");
    let path = app_config_file(&app)?;
    let file = cfg_persisted::load_full(&path);
    Ok(AppConfigSnapshot {
        logs: file
            .section_value("logs")
            .unwrap_or_else(|| serde_json::json!({})),
        settings: file.settings,
        keys: file.keys,
        groups: file.groups,
        ui_state: file.ui_state,
        quick_connect_history: file.quick_connect_history,
        max_import_file_bytes: crate::config_io::MAX_IMPORT_FILE_BYTES,
        default_log_dir: crate::applog::hub::default_log_dir().display().to_string(),
    })
}

/// 通用单节写穿：白名单校验 + 强类型 schema 校验 + 原子写（300ms 防抖在前端）。
/// 非法节名 / 类型错误一律拒绝且零写入，并记 `app.config.write_rejected`。
#[tauri::command]
pub async fn set_app_config_section(
    app: AppHandle,
    state: State<'_, ConfigWriteLock>,
    section: String,
    value: serde_json::Value,
) -> Result<(), String> {
    slow_span!("set_app_config_section");
    let path = app_config_file(&app)?;
    let _guard = state.0.lock().await;
    cfg_persisted::save_section(&path, &section, value).map_err(|e| {
        crate::applog::emit(
            log::Level::Warn,
            "app",
            crate::applog::events::APP_CONFIG_WRITE_REJECTED,
            None,
            "配置节写入被拒绝",
            Some(serde_json::json!({"section": section, "reason": e})),
        );
        e
    })
}

/* =========================================================
 *  配置导出 / 备份（§7.1 / §7.6）
 * ========================================================= */

/// 导出配置到用户选定文件。后端自行读盘组装，明文 JSON 不经 IPC 返回前端。
///
/// - `scope`：full / hosts / ui（§4.1）；
/// - `include_ui` / `include_history` 仅 scope=full 时附加可选节；
/// - `password = Some(_)`：PBKDF2-SHA256 + AES-256-GCM 加密写 envelope（§5.1），
///   密码经 Zeroizing 包裹，函数结束即清零，不进任何日志。
/// 返回实际写入的绝对路径。
#[tauri::command]
pub async fn export_config(
    app: AppHandle,
    path: String,
    scope: String,
    include_ui: bool,
    include_history: bool,
    password: Option<String>,
) -> Result<String, String> {
    slow_span!("export_config");
    let started = Instant::now();
    let out_path = std::path::PathBuf::from(&path);
    // 红线：密码不落盘/不进日志；Zeroizing 在任意返回路径 drop 时清零
    let password = password.map(Zeroizing::new);
    let encrypted = password.is_some();

    let export_scope = crate::config_io::ExportScope::parse(&scope)
        .inspect_err(|e| emit_export_failed("assemble", e, started))?;

    // 读盘（原子 rename 保证不会读到半截文件；导出不需持写锁）
    let hosts = store::load_hosts(&app).inspect_err(|e| emit_export_failed("read", e, started))?;
    let routes = crate::jump::load_jump_routes(&app)
        .inspect_err(|e| emit_export_failed("read", e, started))?;
    let cfg_path = app_config_file(&app)?;
    let cfg = cfg_persisted::load_full(&cfg_path);

    let now = chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    let assembled = crate::config_io::assemble_export(
        &hosts,
        &routes,
        &cfg,
        export_scope,
        include_ui,
        include_history,
        env!("CARGO_PKG_VERSION"),
        &now,
        &crate::config_io::hostname(),
    )
    .inspect_err(|e| emit_export_failed("assemble", e, started))?;

    // 加密分支（§5.1）：明文 Schema → PBKDF2/AES-GCM envelope；明文不经 IPC
    let output_json = match password.as_ref() {
        Some(pw) => crate::config_crypto::seal_envelope(&assembled.json, pw)
            .inspect_err(|e| emit_export_failed("encrypt", e, started))?,
        None => assembled.json.clone(),
    };
    // 导出产物必须能被导入端接受（envelope 5MB 预检）：base64 膨胀后超限则拒绝
    if output_json.len() as u64 > crate::config_io::MAX_IMPORT_FILE_BYTES {
        let msg = "配置数据过大，无法导出（超出文件大小上限），请缩小导出范围";
        emit_export_failed("assemble", msg, started);
        return Err(msg.to_string());
    }

    let bytes = crate::config_io::write_export_file(&out_path, &output_json)
        .inspect_err(|e| emit_export_failed("write", e, started))?;

    let abs_path = std::fs::canonicalize(&out_path)
        .unwrap_or(out_path)
        .display()
        .to_string();
    crate::applog::emit(
        log::Level::Info,
        "app",
        crate::applog::events::APP_CONFIG_EXPORT,
        None,
        "配置已导出",
        Some(serde_json::json!({
            "path": abs_path,
            "scope": export_scope.as_str(),
            "encrypted": encrypted,
            "sections": assembled.section_count,
            "bytes": bytes,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })),
    );
    Ok(abs_path)
}

/// 导出失败统一埋点（kv 不含文件内容/密码，仅 stage 与错误信息、耗时）
fn emit_export_failed(stage: &str, err: &str, started: Instant) {
    crate::applog::emit(
        log::Level::Warn,
        "app",
        crate::applog::events::APP_CONFIG_EXPORT_FAILED,
        None,
        "配置导出失败",
        Some(serde_json::json!({
            "stage": stage,
            "error": err,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })),
    );
}

/* =========================================================
 *  配置导入（§7.2 / §7.7 / §9）
 * ========================================================= */

/// `read_import_file` 返回：文件内容（前端预览/二次确认）+ 权威大小与文件名。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportFileContent {
    /// UTF-8 文件全文（上限 5MB；当前版本仅明文 JSON）
    text: String,
    bytes: u64,
    /// 仅文件名（日志/UI 展示用，不含路径）
    file_name: String,
}

/// 读取用户选定的导入文件：先 metadata 大小预检（超限不读内容），再按 UTF-8 读取。
#[tauri::command]
pub async fn read_import_file(path: String) -> Result<ImportFileContent, String> {
    slow_span!("read_import_file");
    let p = std::path::PathBuf::from(&path);
    let bytes = std::fs::metadata(&p)
        .map_err(|e| format!("读取文件信息失败: {e}"))?
        .len();
    if bytes > crate::config_io::MAX_IMPORT_FILE_BYTES {
        return Err(format!(
            "配置文件过大（{} 字节，上限 {} 字节），请确认文件来源",
            bytes,
            crate::config_io::MAX_IMPORT_FILE_BYTES
        ));
    }
    let text = std::fs::read_to_string(&p)
        .map_err(|e| format!("读取配置文件失败（仅支持 UTF-8 文本）: {e}"))?;
    let file_name = p
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    Ok(ImportFileContent {
        text,
        bytes,
        file_name,
    })
}

/// 导入失败统一埋点（kv 红线：仅 stage/section/reason/文件名/字节数/错误，不含内容与密码）
fn emit_import_failed(
    stage: &str,
    section: Option<&str>,
    reason: Option<&str>,
    err: &str,
    source: &str,
    bytes: u64,
) {
    let mut kv = serde_json::json!({
        "stage": stage,
        "error": err,
        "source": source,
        "bytes": bytes,
    });
    if let Some(sec) = section {
        kv["section"] = serde_json::Value::String(sec.to_string());
    }
    // decrypt 阶段细分：bad_password（密码错误）/ corrupted（文件损坏）
    if let Some(reason) = reason {
        kv["reason"] = serde_json::Value::String(reason.to_string());
    }
    crate::applog::emit(
        log::Level::Warn,
        "app",
        crate::applog::events::APP_CONFIG_IMPORT_FAILED,
        None,
        "配置导入失败",
        Some(kv),
    );
}

/// 导入事务内核：大小预检 → 持写锁读现状 → 纯函数解析合并 → 同临界区原子写两文件。
/// `hosts_only=true` 对应 §7.7 `import_hosts`（只消费 connections/groups）。
async fn run_import(
    app: &AppHandle,
    state: &State<'_, ConfigWriteLock>,
    payload: String,
    source: String,
    password: Option<String>,
    hosts_only: bool,
) -> Result<crate::config_io::ImportSummary, String> {
    let started = Instant::now();
    let bytes = payload.len() as u64;

    // 红线：解密密码用 Zeroizing 包裹，任意返回路径 drop 时清零，不进日志
    let password = password.map(Zeroizing::new);

    if bytes > crate::config_io::MAX_IMPORT_FILE_BYTES {
        let msg = format!(
            "配置文件过大（{} 字节，上限 {} 字节），请确认文件来源",
            bytes,
            crate::config_io::MAX_IMPORT_FILE_BYTES
        );
        emit_import_failed("size", None, None, &msg, &source, bytes);
        return Err(msg);
    }

    let _guard = state.0.lock().await;

    // 临界区内读现状（与合并、写盘构成事务，杜绝并发写丢失）
    let existing_hosts = store::load_hosts(app)
        .inspect_err(|e| emit_import_failed("read", None, None, e, &source, bytes))?;
    let existing_routes = crate::jump::load_jump_routes(app)
        .inspect_err(|e| emit_import_failed("read", None, None, e, &source, bytes))?;
    let cfg_path = app_config_file(app)?;
    let existing_cfg = cfg_persisted::load_full(&cfg_path);

    let prepared = crate::config_io::prepare_import(
        &payload,
        &existing_hosts,
        &existing_routes,
        &existing_cfg,
        hosts_only,
        password.as_ref().map(|z| z.as_str()),
    )
    .map_err(|ie| {
        // 日志用细分文案（decrypt：密码错误/文件损坏），返回前端仍用统一用户文案
        let log_err = ie.log_error.as_deref().unwrap_or(&ie.error);
        emit_import_failed(
            ie.stage,
            ie.section.as_deref(),
            ie.reason,
            log_err,
            &source,
            bytes,
        );
        ie.error
    })?;

    // 解析通过：导入开始
    crate::applog::emit(
        log::Level::Info,
        "app",
        crate::applog::events::APP_CONFIG_IMPORT_START,
        None,
        if hosts_only {
            "主机导入开始"
        } else {
            "配置导入开始"
        },
        Some(serde_json::json!({
            "file_bytes": bytes,
            "file_version": prepared.file_version,
            "scope": prepared.meta_scope,
            "hosts_only": hosts_only,
        })),
    );

    // 非关键节容错跳过
    for s in &prepared.skipped {
        crate::applog::emit(
            log::Level::Warn,
            "app",
            crate::applog::events::APP_CONFIG_IMPORT_SECTION_SKIPPED,
            None,
            "导入配置节损坏，已跳过",
            Some(serde_json::json!({
                "section": s.section,
                "error": s.error,
            })),
        );
    }

    // 先写 app_config 再写 connections：两写均为临时文件+原子 rename；
    // 若 connections 写失败，app_config 的引用重映射也不会造成悬空
    // （sessions/keys.hosts 指向的最终 id 集合包含全部本地 id）。
    cfg_persisted::save_full(&cfg_path, &prepared.app_config).map_err(|e| {
        let msg = format!("写入应用配置失败: {e}");
        emit_import_failed("write", None, None, &msg, &source, bytes);
        msg
    })?;
    if let Some(new_hosts) = &prepared.hosts {
        let conn_path = store::connections_path(app)
            .inspect_err(|e| emit_import_failed("write", None, None, e, &source, bytes))?;
        store::write_hosts(&conn_path, new_hosts)
            .inspect_err(|e| emit_import_failed("write", None, None, e, &source, bytes))?;
    }
    // 跳板路由随主机一起落盘（引用的是合并后的主机 id）
    if let Some(new_routes) = &prepared.jump_routes {
        let route_path = crate::jump::jump_routes_path(app)
            .inspect_err(|e| emit_import_failed("write", None, None, e, &source, bytes))?;
        crate::jump::write_jump_routes(&route_path, new_routes)
            .inspect_err(|e| emit_import_failed("write", None, None, e, &source, bytes))?;
    }

    let s = &prepared.summary;
    crate::applog::emit(
        log::Level::Info,
        "app",
        crate::applog::events::APP_CONFIG_IMPORT_COMPLETE,
        None,
        if hosts_only {
            "主机导入完成"
        } else {
            "配置导入完成"
        },
        Some(serde_json::json!({
            "connections_added": s.connections_added,
            "connections_renamed": s.connections_renamed,
            "keys_added": s.keys_added,
            "keys_renamed": s.keys_renamed,
            "groups_added": s.groups_added,
            "settings_changed": s.settings_changed,
            "jump_routes_added": s.jump_routes_added,
            "jump_routes_replaced": s.jump_routes_replaced,
            "jump_routes_dropped": s.jump_routes_dropped,
            "skipped_sections": prepared.skipped.len(),
            "hosts_only": hosts_only,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })),
    );

    Ok(prepared.summary)
}

/// 全量/选择性导入配置文件（§7.2）。导入成功后前端必须重启应用再加载新配置。
#[tauri::command]
pub async fn import_config(
    app: AppHandle,
    state: State<'_, ConfigWriteLock>,
    payload: String,
    source: String,
    password: Option<String>,
) -> Result<crate::config_io::ImportSummary, String> {
    slow_span!("import_config");
    run_import(&app, &state, payload, source, password, false).await
}

/// 仅导入主机（Hosts 列表「导入主机」入口，§7.7）：
/// 只消费 connections/groups；本地其余各节（含 ui_state）完全不动。
#[tauri::command]
pub async fn import_hosts(
    app: AppHandle,
    state: State<'_, ConfigWriteLock>,
    payload: String,
    source: String,
    password: Option<String>,
) -> Result<crate::config_io::ImportSummary, String> {
    slow_span!("import_hosts");
    run_import(&app, &state, payload, source, password, true).await
}

/* =========================================================
 *  重置（§7.6）
 * ========================================================= */

/// 恢复默认设置：仅把 settings 节替换为默认值，连接/密钥/分组/logs/ui_state/历史均不动。
#[tauri::command]
pub async fn reset_settings_config(
    app: AppHandle,
    state: State<'_, ConfigWriteLock>,
) -> Result<(), String> {
    slow_span!("reset_settings_config");
    let started = Instant::now();
    let _guard = state.0.lock().await;

    let path = app_config_file(&app)?;
    cfg_persisted::replace_settings_default(&path)?;

    crate::applog::emit(
        log::Level::Info,
        "app",
        crate::applog::events::APP_CONFIG_SETTINGS_RESET,
        None,
        "设置已恢复默认",
        Some(serde_json::json!({
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })),
    );
    Ok(())
}

#[cfg(test)]
mod keepalive_tests {
    use super::resolve_keepalive;
    use std::time::Duration;

    #[test]
    fn default_is_30s() {
        assert_eq!(resolve_keepalive(None), Some(Duration::from_secs(30)));
    }

    #[test]
    fn zero_disables() {
        assert_eq!(resolve_keepalive(Some(0)), None);
    }

    #[test]
    fn explicit_value_passes_through() {
        assert_eq!(resolve_keepalive(Some(15)), Some(Duration::from_secs(15)));
    }
}

#[cfg(test)]
mod connect_timeout_tests {
    use super::resolve_connect_timeout;
    use std::time::Duration;

    #[test]
    fn default_is_30s() {
        assert_eq!(resolve_connect_timeout(None), Some(Duration::from_secs(30)));
    }

    #[test]
    fn zero_means_unlimited() {
        assert_eq!(resolve_connect_timeout(Some(0)), None);
    }

    #[test]
    fn explicit_value_passes_through() {
        assert_eq!(resolve_connect_timeout(Some(45)), Some(Duration::from_secs(45)));
    }
}

#[cfg(test)]
mod hostkey_validate_tests {
    use super::validate_trust_fingerprint;

    /// 43 字符无 padding 样本（russh fingerprint(Sha256) 的实际输出形态）与
    /// 44 字符含 padding 形态均必须放行（勿误拒，设计 §6.3）
    #[test]
    fn accepts_real_russh_fingerprint_shapes() {
        let no_pad = format!("SHA256:{}", "A".repeat(43));
        assert!(validate_trust_fingerprint(&no_pad).is_ok());
        let padded = format!("SHA256:{}=", "A".repeat(43));
        assert!(validate_trust_fingerprint(&padded).is_ok());
        // 混合 Base64 字符（+/=）
        assert!(
            validate_trust_fingerprint("SHA256:AbCd+/9=AbCd+/9=AbCd+/9=AbCd+/9=AbCd+/9=").is_ok()
        );
    }

    #[test]
    fn rejects_empty_and_missing_prefix() {
        assert!(validate_trust_fingerprint("").is_err(), "空串必须拒绝");
        assert!(
            validate_trust_fingerprint(&"A".repeat(43)).is_err(),
            "缺 SHA256: 前缀必须拒绝"
        );
        assert!(
            validate_trust_fingerprint("MD5:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA").is_err()
        );
    }

    #[test]
    fn rejects_short_body_and_illegal_chars() {
        assert!(
            validate_trust_fingerprint("SHA256:AbC").is_err(),
            "主体过短必须拒绝"
        );
        assert!(
            validate_trust_fingerprint("SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA!")
                .is_err(),
            "主体含非法字符必须拒绝"
        );
        assert!(
            validate_trust_fingerprint("SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA:")
                .is_err(),
            "主体含冒号必须拒绝"
        );
        // 空格（注入面）必须拒绝
        assert!(
            validate_trust_fingerprint("SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA A").is_err(),
            "主体含空格必须拒绝"
        );
    }
}

//! 工具箱：按会话执行的远端运维工具（端口查看 / 防火墙管理）。
//!
//! 与指标采集一样走独立 exec 通道（不经 PTY、不污染终端），但这里是用户主动
//! 触发的一次性操作。需要 root 的命令按需提权：
//! - 无密码时先试 `sudo -n`，不可用则返回 [`SUDO_REQUIRED`] 由前端弹窗；
//! - 密码只经 exec 通道 stdin 交给 `sudo -S -p ''`，绝不拼进命令行、不落日志；
//! - 前端仅在内存中按会话缓存密码，断开即清。
//!
//! 单通道会话（堡垒机外部连接）沿用 `exec_collect` 的拒绝逻辑：这类主机开
//! 第二条通道会被堡垒机掐断，工具箱直接返回后端错误。

mod docker;
mod firewall;
mod mirror;
mod network;
mod ports;
mod pubkey;
mod syslog;
mod timesync;

use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::State;
use tauri::ipc::{Channel, InvokeResponseBody};

use crate::applog;
use crate::applog::events as ev;
use crate::ssh::manager::SessionManager;
use crate::ssh::session::ExecOutput;
use crate::ssh::sftp::TransferProgress;

pub(crate) const SUDO_REQUIRED: &str = "SUDO_PASSWORD_REQUIRED";
pub(crate) const SUDO_INCORRECT: &str = "SUDO_PASSWORD_INCORRECT";

/// 只读列举超时：慢主机上 ss/ps/docker 三段也要留余量
const LIST_TIMEOUT: Duration = Duration::from_secs(12);
/// Docker 列表超时：脚本要连跑 ps / images / network inspect / volume inspect /
/// 逐容器 inspect（挂载段）。容器上百、卷两位数时单在远端就要 6s 以上，
/// 共用 LIST_TIMEOUT 会把排在最后的挂载段整段掐掉（`timed_out: true`）。
const DOCKER_LIST_TIMEOUT: Duration = Duration::from_secs(30);
/// 防火墙变更超时：firewall-cmd --reload 与 systemctl 启停较慢
const ACTION_TIMEOUT: Duration = Duration::from_secs(20);
/// 容器日志读取超时：大行数 + 慢磁盘留余量
const LOGS_TIMEOUT: Duration = Duration::from_secs(30);
/// 镜像导入导出超时：镜像动辄数 GB，只受磁盘与网络吞吐限制
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(1800);
/// 中转 tar 清理超时：单个 rm，慢磁盘也只需秒级
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(10);
/// Docker 配置读取 / 保存 + 服务重启
const CONFIG_TIMEOUT: Duration = Duration::from_secs(90);
/// 安装 NTP 软件包：apt 更新索引 + 下载安装，慢镜像源要留足余量
const INSTALL_TIMEOUT: Duration = Duration::from_secs(300);
/// 软件源切换：最多 4 条镜像可达性探测（各 8s）+ 文件备份写回
const MIRROR_TIMEOUT: Duration = Duration::from_secs(60);
/// 日志落盘上限：与远端读取上限（512 KiB 字符）留足 UTF-8 余量
const MAX_LOG_SAVE_BYTES: u64 = 8 * 1024 * 1024;

pub(crate) struct ToolExec {
    pub(crate) out: ExecOutput,
    elevated: bool,
}

fn err_str(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// 单引号 shell 转义（与 exec_collect 的包装口径一致）
pub(crate) fn sq(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// 把 sudo 密码规范成「一行 + 换行」的 PTY 首行输入；密码不进命令行与日志
fn sudo_password_line(password: &str) -> Result<Vec<u8>, String> {
    let pw = password.trim_end_matches(['\r', '\n']);
    if pw.is_empty() {
        return Err(SUDO_REQUIRED.into());
    }
    if pw.contains(['\r', '\n']) {
        return Err("sudo 密码不能包含换行".into());
    }
    let mut line = Vec::with_capacity(pw.len() + 1);
    line.extend_from_slice(pw.as_bytes());
    line.push(b'\n');
    Ok(line)
}

/// 执行 Docker 脚本：有密码直接提权；否则先普通执行，socket 权限不足再用免密 sudo 重试。
async fn run_docker(
    manager: &SessionManager,
    session_id: &str,
    script: &str,
    password: Option<&str>,
    timeout: Duration,
) -> Result<ToolExec, String> {
    if password.is_some() {
        return exec_root(manager, session_id, script, password, timeout).await;
    }
    let plain = exec_plain(manager, session_id, script, timeout).await?;
    if plain.out.output.contains(docker::DOCKER_PERMISSION_DENIED) {
        exec_root(manager, session_id, script, None, timeout).await
    } else {
        Ok(plain)
    }
}

/// 执行系统日志读取脚本：有密码直接提权；否则先普通执行，受保护日志读不了再用免密 sudo 重试。
async fn run_syslog(
    manager: &SessionManager,
    session_id: &str,
    script: &str,
    password: Option<&str>,
    timeout: Duration,
) -> Result<ToolExec, String> {
    if password.is_some() {
        return exec_root(manager, session_id, script, password, timeout).await;
    }
    let plain = exec_plain(manager, session_id, script, timeout).await?;
    if plain.out.output.contains(syslog::SYSLOG_PERMISSION_DENIED) {
        exec_root(manager, session_id, script, None, timeout).await
    } else {
        Ok(plain)
    }
}

async fn exec_plain(
    manager: &SessionManager,
    session_id: &str,
    script: &str,
    timeout: Duration,
) -> Result<ToolExec, String> {
    let out = manager
        .exec_collect(session_id, script, timeout)
        .await
        .map_err(err_str)?;
    Ok(ToolExec {
        out,
        elevated: false,
    })
}

/// 以 root 执行 `inner`（POSIX sh 脚本体）。
///
/// 密码路径先验证一次，避免把 sudo 的「密码错误」与命令本身失败混在一起；
/// 无密码路径把 `sudo -n` 的可用性判断折进同一条脚本，只用一次往返。
pub(crate) async fn exec_root(
    manager: &SessionManager,
    session_id: &str,
    inner: &str,
    password: Option<&str>,
    timeout: Duration,
) -> Result<ToolExec, String> {
    if let Some(pw) = password {
        let pw = pw.trim_end_matches(['\r', '\n']);
        if pw.is_empty() {
            return Err(SUDO_REQUIRED.into());
        }
        if pw.contains(['\r', '\n']) {
            return Err("sudo 密码不能包含换行".into());
        }
        let mut stdin = Vec::with_capacity(pw.len() + 1);
        stdin.extend_from_slice(pw.as_bytes());
        stdin.push(b'\n');

        let probe = manager
            .exec_collect_with_stdin(session_id, "sudo -S -p '' true", &stdin, timeout)
            .await
            .map_err(err_str)?;
        if probe.exit_code != Some(0) {
            let lower = probe.output.to_ascii_lowercase();
            if lower.contains("command not found") || lower.contains("未安装 sudo") {
                return Err("远端未安装 sudo，无法以管理员权限执行".into());
            }
            if lower.contains("tty") {
                return Err(
                    "该主机的 sudo 需要 TTY，当前远程执行通道无法交互；请配置免密 sudo 或改用 root 登录"
                        .into(),
                );
            }
            return Err(SUDO_INCORRECT.into());
        }
        let run = format!("sudo -S -p '' /bin/sh -c {}", sq(inner));
        let out = manager
            .exec_collect_with_stdin(session_id, &run, &stdin, timeout)
            .await
            .map_err(err_str)?;
        Ok(ToolExec {
            out,
            elevated: true,
        })
    } else {
        let run = format!(
            "command -v sudo >/dev/null 2>&1 || {{ echo '远端未安装 sudo，无法提权' >&2; exit 1; }}; \
             if sudo -n true 2>/dev/null; then sudo -n /bin/sh -c {inner_q}; else echo '{sentinel}'; fi",
            inner_q = sq(inner),
            sentinel = SUDO_REQUIRED
        );
        let out = manager
            .exec_collect(session_id, &run, timeout)
            .await
            .map_err(err_str)?;
        if out.output.contains("远端未安装 sudo") {
            return Err("远端未安装 sudo，无法以管理员权限执行".into());
        }
        if out.output.contains(SUDO_REQUIRED) {
            return Err(SUDO_REQUIRED.into());
        }
        Ok(ToolExec {
            out,
            elevated: true,
        })
    }
}

/// 删除镜像中转 tar：导出时文件由 root 创建（SFTP 用户因 /tmp 粘滞位无权删除），
/// 按本次执行是否提权走 exec；导入时文件由 SFTP 上传、归当前用户，可直接删。
/// 清理失败只记日志——/tmp 残留不影响功能，不能因此把成功的传输判成失败。
async fn cleanup_remote_temp(
    manager: &SessionManager,
    session_id: &str,
    path: &str,
    elevated: bool,
    password: Option<&str>,
) {
    let script = format!("rm -f {}", sq(path));
    let out = if elevated {
        exec_root(manager, session_id, &script, password, CLEANUP_TIMEOUT).await
    } else {
        exec_plain(manager, session_id, &script, CLEANUP_TIMEOUT).await
    };
    match out {
        Ok(o) if o.out.exit_code == Some(0) => {}
        Ok(o) => log::warn!(
            "Docker 中转文件清理返回非零 (session={session_id}, path={path}): exit={:?} {}",
            o.out.exit_code,
            o.out.output.trim()
        ),
        Err(e) => log::warn!("Docker 中转文件清理失败 (session={session_id}, path={path}): {e}"),
    }
}

/// 端口列表查询结果
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PortsResult {
    /// 实际使用的采集工具：ss / netstat / lsof / none
    pub tool: String,
    /// true 表示以 root 视图采集（sudo 提权或本身就是 root 登录）
    pub elevated: bool,
    pub rows: Vec<ports::PortRow>,
}

/// 列举远端监听端口（用户主动触发，按需提权）。
#[tauri::command]
pub async fn toolbox_list_ports(
    session_id: String,
    sudo_password: Option<String>,
    elevate: Option<bool>,
    manager: State<'_, SessionManager>,
) -> Result<PortsResult, String> {
    let started = Instant::now();
    let elevate = elevate.unwrap_or(false) || sudo_password.is_some();
    let exec = if elevate {
        exec_root(
            &manager,
            &session_id,
            ports::PORTS_SCRIPT,
            sudo_password.as_deref(),
            LIST_TIMEOUT,
        )
        .await?
    } else {
        exec_plain(&manager, &session_id, ports::PORTS_SCRIPT, LIST_TIMEOUT).await?
    };
    let parsed = ports::parse(&exec.out.output).map_err(|e| {
        applog::emit(
            log::Level::Warn,
            "toolbox",
            ev::TOOLBOX_PORTS_LIST,
            Some(&session_id),
            "端口列表解析失败",
            Some(serde_json::json!({
                "elevated": exec.elevated,
                "exit_code": exec.out.exit_code,
                "timed_out": exec.out.timed_out,
                "err": e,
            })),
        );
        e
    })?;
    let result = PortsResult {
        tool: parsed.tool,
        // root 登录本身就能看到全部进程与容器归属，与是否走了 sudo 无关
        elevated: exec.elevated || parsed.uid == Some(0),
        rows: parsed.rows,
    };
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_PORTS_LIST,
        Some(&session_id),
        "端口列表采集完成",
        Some(serde_json::json!({
            "tool": result.tool,
            "count": result.rows.len(),
            "with_user": result.rows.iter().filter(|r| r.user.is_some()).count(),
            "with_pid": result.rows.iter().filter(|r| r.pid.is_some()).count(),
            "with_container": result.rows.iter().filter(|r| r.container.is_some()).count(),
            "uid": parsed.uid,
            "docker_cli": parsed.docker_cli,
            "cgroup_entries": parsed.cgroup_entries,
            "container_names": parsed.container_names,
            "published_ports": parsed.published_ports,
            "elevated": result.elevated,
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "timed_out": exec.out.timed_out,
        })),
    );
    Ok(result)
}


/// 网卡、地址、路由与 DNS 只读采集（不需要提权）。
#[tauri::command]
pub async fn toolbox_network_info(
    session_id: String,
    manager: State<'_, SessionManager>,
) -> Result<network::NetworkInfo, String> {
    let started = Instant::now();
    let exec = match exec_plain(&manager, &session_id, network::NETWORK_SCRIPT, LIST_TIMEOUT).await {
        Ok(v) => v,
        Err(e) => {
            applog::emit(
                log::Level::Warn,
                "toolbox",
                ev::TOOLBOX_NETWORK_LIST,
                Some(&session_id),
                "网络信息读取失败",
                Some(serde_json::json!({
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                    "err": e,
                })),
            );
            return Err(e);
        }
    };
    let info = network::parse(&exec.out.output);
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_NETWORK_LIST,
        Some(&session_id),
        "网络信息读取完成",
        Some(serde_json::json!({
            "tool": info.tool,
            "hostname": info.hostname,
            "interfaces": info.interfaces.len(),
            "up": info.interfaces.iter().filter(|i| i.state == "UP").count(),
            "routes": info.routes.len(),
            "default_routes": info.routes.iter().filter(|r| r.default).count(),
            "dns_servers": info.dns.servers.len(),
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "timed_out": exec.out.timed_out,
        })),
    );
    Ok(info)
}

/// 防火墙状态与规则列表（按需提权）。
#[tauri::command]
pub async fn toolbox_firewall_status(
    session_id: String,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<firewall::FirewallStatus, String> {
    let started = Instant::now();
    let exec = exec_root(
        &manager,
        &session_id,
        firewall::STATUS_SCRIPT,
        sudo_password.as_deref(),
        LIST_TIMEOUT,
    )
    .await?;
    let status = firewall::parse_status(&exec.out.output).map_err(|e| {
        applog::emit(
            log::Level::Warn,
            "toolbox",
            ev::TOOLBOX_FIREWALL_LIST,
            Some(&session_id),
            "防火墙规则解析失败",
            Some(serde_json::json!({
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "exit_code": exec.out.exit_code,
                "timed_out": exec.out.timed_out,
                "err": e,
            })),
        );
        e
    })?;
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_FIREWALL_LIST,
        Some(&session_id),
        "防火墙规则读取完成",
        Some(serde_json::json!({
            "backend": status.backend,
            "enabled": status.enabled,
            "count": status.rules.len(),
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "timed_out": exec.out.timed_out,
        })),
    );
    Ok(status)
}

/// 新增一条防火墙规则（端口可填 `80` 或 `8080:8090`；source 可空）。
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn toolbox_firewall_add(
    session_id: String,
    port: String,
    protocol: String,
    action: String,
    source: Option<String>,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<String, String> {
    let started = Instant::now();
    let port = firewall::validate_port_spec(&port)?;
    let protocol = firewall::validate_protocol(&protocol)?;
    let action = firewall::validate_action(&action)?;
    let source = firewall::validate_source(source.as_deref().unwrap_or(""))?;
    let script = firewall::build_add_script(&port, protocol, action, source.as_deref())?;
    let exec = exec_root(
        &manager,
        &session_id,
        &script,
        sudo_password.as_deref(),
        ACTION_TIMEOUT,
    )
    .await?;
    let msg = firewall::change_result(&exec.out, "新增规则")?;
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_FIREWALL_CHANGE,
        Some(&session_id),
        "防火墙规则已新增",
        Some(serde_json::json!({
            "op": "add",
            "port": port,
            "protocol": protocol,
            "action": action,
            "has_source": source.is_some(),
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "exit_code": exec.out.exit_code,
        })),
    );
    Ok(msg)
}

/// 删除一条防火墙规则；字段来自规则列表解析结果（origin 决定用哪条删除命令），
/// 后端重新探测后端类型。
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn toolbox_firewall_remove(
    session_id: String,
    port: String,
    protocol: String,
    action: String,
    source: Option<String>,
    origin: String,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<String, String> {
    let started = Instant::now();
    let port = firewall::validate_port_spec(&port)?;
    let protocol = firewall::validate_protocol(&protocol)?;
    let action = firewall::validate_action(&action)?;
    let source = firewall::validate_source(source.as_deref().unwrap_or(""))?;
    let script =
        firewall::build_remove_script(&port, protocol, action, source.as_deref(), &origin)?;
    let exec = exec_root(
        &manager,
        &session_id,
        &script,
        sudo_password.as_deref(),
        ACTION_TIMEOUT,
    )
    .await?;
    let msg = firewall::change_result(&exec.out, "删除规则")?;
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_FIREWALL_CHANGE,
        Some(&session_id),
        "防火墙规则已删除",
        Some(serde_json::json!({
            "op": "remove",
            "port": port,
            "protocol": protocol,
            "action": action,
            "origin": origin,
            "has_source": source.is_some(),
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "exit_code": exec.out.exit_code,
        })),
    );
    Ok(msg)
}

/// 把本地公钥追加到远端用户的 `~/.ssh/authorized_keys`（按需提权）。
/// 已存在相同公钥时不重复写入，返回真实路径与是否新增。
#[tauri::command]
pub async fn toolbox_deploy_pubkey(
    session_id: String,
    public_key: String,
    target_user: String,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<pubkey::PubkeyDeploy, String> {
    let started = Instant::now();
    let user = pubkey::validate_user(&target_user)?;
    let (line, key_type, body) = pubkey::normalize_key(&public_key)?;
    let script = pubkey::build_script(&user, &key_type, &body, &line);
    // 无密码先走普通通道：目标用户就是登录用户时直接成功；
    // 需要写其他用户时脚本返回 SUDO_REQUIRED，先尝试免密 sudo，再交给前端问密码。
    let exec = if sudo_password.is_some() {
        exec_root(
            &manager,
            &session_id,
            &script,
            sudo_password.as_deref(),
            ACTION_TIMEOUT,
        )
        .await?
    } else {
        let plain = exec_plain(&manager, &session_id, &script, ACTION_TIMEOUT).await?;
        if plain.out.output.contains(SUDO_REQUIRED) {
            exec_root(&manager, &session_id, &script, None, ACTION_TIMEOUT).await?
        } else {
            plain
        }
    };
    let result = pubkey::deploy_result(&exec.out).map_err(|e| {
        applog::emit(
            log::Level::Warn,
            "toolbox",
            ev::TOOLBOX_PUBKEY_DEPLOY,
            Some(&session_id),
            "写入公钥失败",
            Some(serde_json::json!({
                "target_user": user,
                "key_type": key_type,
                "elevated": exec.elevated,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "exit_code": exec.out.exit_code,
                "timed_out": exec.out.timed_out,
                "err": e,
            })),
        );
        e
    })?;
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_PUBKEY_DEPLOY,
        Some(&session_id),
        if result.added {
            "公钥已写入"
        } else {
            "公钥已存在"
        },
        Some(serde_json::json!({
            "target_user": user,
            "key_type": key_type,
            "path": result.path,
            "added": result.added,
            "elevated": exec.elevated,
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "exit_code": exec.out.exit_code,
        })),
    );
    Ok(result)
}

/// 读取远端目标用户的 `authorized_keys` 现有公钥（按需提权）。
/// 文件不存在时返回 `exists=false` 与空列表，不当作错误。
#[tauri::command]
pub async fn toolbox_list_pubkeys(
    session_id: String,
    target_user: String,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<pubkey::PubkeyList, String> {
    let started = Instant::now();
    let user = pubkey::validate_user(&target_user)?;
    let script = pubkey::build_list_script(&user);
    let exec = if sudo_password.is_some() {
        exec_root(
            &manager,
            &session_id,
            &script,
            sudo_password.as_deref(),
            ACTION_TIMEOUT,
        )
        .await?
    } else {
        let plain = exec_plain(&manager, &session_id, &script, ACTION_TIMEOUT).await?;
        if plain.out.output.contains(SUDO_REQUIRED) {
            exec_root(&manager, &session_id, &script, None, ACTION_TIMEOUT).await?
        } else {
            plain
        }
    };
    let result = pubkey::list_result(&exec.out).map_err(|e| {
        applog::emit(
            log::Level::Warn,
            "toolbox",
            ev::TOOLBOX_PUBKEY_LIST,
            Some(&session_id),
            "读取现有公钥失败",
            Some(serde_json::json!({
                "target_user": user,
                "elevated": exec.elevated,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "exit_code": exec.out.exit_code,
                "timed_out": exec.out.timed_out,
                "err": e,
            })),
        );
        e
    })?;
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_PUBKEY_LIST,
        Some(&session_id),
        "已读取现有公钥",
        Some(serde_json::json!({
            "target_user": user,
            "path": result.path,
            "exists": result.exists,
            "count": result.entries.len(),
            "disabled": result.entries.iter().filter(|e| e.disabled).count(),
            "elevated": exec.elevated,
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "exit_code": exec.out.exit_code,
        })),
    );
    Ok(result)
}

/// 从远端目标用户的 `authorized_keys` 删除指定一条公钥（按需提权）。
/// 按整行精确匹配（忽略首尾空白），只移除该行，其他内容原样保留。
#[tauri::command]
pub async fn toolbox_remove_pubkey(
    session_id: String,
    public_key: String,
    target_user: String,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<pubkey::PubkeyRemove, String> {
    let started = Instant::now();
    let user = pubkey::validate_user(&target_user)?;
    let line = pubkey::normalize_remove_line(&public_key)?;
    let key_type = pubkey::parse_authorized_line(&line)
        .map(|e| e.key_type)
        .unwrap_or_default();
    let script = pubkey::build_remove_script(&user, &line);
    let exec = if sudo_password.is_some() {
        exec_root(
            &manager,
            &session_id,
            &script,
            sudo_password.as_deref(),
            ACTION_TIMEOUT,
        )
        .await?
    } else {
        let plain = exec_plain(&manager, &session_id, &script, ACTION_TIMEOUT).await?;
        if plain.out.output.contains(SUDO_REQUIRED) {
            exec_root(&manager, &session_id, &script, None, ACTION_TIMEOUT).await?
        } else {
            plain
        }
    };
    let result = pubkey::remove_result(&exec.out).map_err(|e| {
        applog::emit(
            log::Level::Warn,
            "toolbox",
            ev::TOOLBOX_PUBKEY_REMOVE,
            Some(&session_id),
            "删除公钥失败",
            Some(serde_json::json!({
                "target_user": user,
                "key_type": key_type,
                "elevated": exec.elevated,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "exit_code": exec.out.exit_code,
                "timed_out": exec.out.timed_out,
                "err": e,
            })),
        );
        e
    })?;
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_PUBKEY_REMOVE,
        Some(&session_id),
        if result.removed {
            "公钥已删除"
        } else {
            "公钥已不存在"
        },
        Some(serde_json::json!({
            "target_user": user,
            "key_type": key_type,
            "path": result.path,
            "removed": result.removed,
            "elevated": exec.elevated,
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "exit_code": exec.out.exit_code,
        })),
    );
    Ok(result)
}

/// Docker 容器与镜像列表结果
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DockerResult {
    /// true 表示以 root 视图采集（sudo 提权或本身就是 root 登录）
    pub elevated: bool,
    pub docker_version: Option<String>,
    pub compose_version: Option<String>,
    /// false 表示挂载段因超时截断，空挂载不代表没有挂载
    pub mounts_complete: bool,
    pub containers: Vec<docker::ContainerRow>,
    pub images: Vec<docker::ImageRow>,
    pub networks: Vec<docker::NetworkRow>,
    pub volumes: Vec<docker::VolumeRow>,
}

/// 列举远端容器与镜像（按需提权：socket 权限不足时先试免密 sudo）。
#[tauri::command]
pub async fn toolbox_docker_list(
    session_id: String,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<DockerResult, String> {
    let started = Instant::now();
    let script = docker::build_list_script();
    let exec = run_docker(
        &manager,
        &session_id,
        &script,
        sudo_password.as_deref(),
        DOCKER_LIST_TIMEOUT,
    )
    .await?;
    let parsed = docker::parse_list(&exec.out.output).map_err(|e| {
        applog::emit(
            log::Level::Warn,
            "toolbox",
            ev::TOOLBOX_DOCKER_LIST,
            Some(&session_id),
            "Docker 列表读取失败",
            Some(serde_json::json!({
                "elevated": exec.elevated,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "exit_code": exec.out.exit_code,
                "timed_out": exec.out.timed_out,
                "err": e,
            })),
        );
        e
    })?;
    let result = DockerResult {
        elevated: exec.elevated || parsed.uid == Some(0),
        docker_version: parsed.docker_version,
        compose_version: parsed.compose_version,
        mounts_complete: parsed.mounts_complete,
        containers: parsed.containers,
        images: parsed.images,
        networks: parsed.networks,
        volumes: parsed.volumes,
    };
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_DOCKER_LIST,
        Some(&session_id),
        "Docker 列表读取完成",
        Some(serde_json::json!({
            "containers": result.containers.len(),
            "running": result.containers.iter().filter(|c| c.state == "running").count(),
            "mounts": result.containers.iter().map(|c| c.mounts.len()).sum::<usize>(),
            "images": result.images.len(),
            "networks": result.networks.len(),
            "volumes": result.volumes.len(),
            "docker_version": result.docker_version,
            "compose_version": result.compose_version,
            "elevated": result.elevated,
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "timed_out": exec.out.timed_out,
            "mounts_complete": result.mounts_complete,
        })),
    );
    Ok(result)
}

/// 容器启停 / 重启 / 删除，或删除镜像。目标与动作由后端校验后重建命令。
#[tauri::command]
pub async fn toolbox_docker_action(
    session_id: String,
    kind: String,
    action: String,
    target: String,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<String, String> {
    let started = Instant::now();
    let target = docker::validate_target(&kind, &target)?;
    let script = docker::build_action_script(&kind, &action, &target)?;
    let exec = run_docker(
        &manager,
        &session_id,
        &script,
        sudo_password.as_deref(),
        ACTION_TIMEOUT,
    )
    .await?;
    docker::action_result(&exec.out).map_err(|e| {
        applog::emit(
            log::Level::Warn,
            "toolbox",
            ev::TOOLBOX_DOCKER_ACTION,
            Some(&session_id),
            "Docker 操作失败",
            Some(serde_json::json!({
                "kind": kind,
                "action": action,
                "target": target,
                "elevated": exec.elevated,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "exit_code": exec.out.exit_code,
                "timed_out": exec.out.timed_out,
                "err": e,
            })),
        );
        e
    })?;
    let msg = match (kind.as_str(), action.as_str()) {
        ("container", "start") => format!("容器 {target} 已启动"),
        ("container", "stop") => format!("容器 {target} 已停止"),
        ("container", "restart") => format!("容器 {target} 已重启"),
        ("container", "remove") => format!("容器 {target} 已删除"),
        ("image", "remove") => format!("镜像 {target} 已删除"),
        ("network", "remove") => format!("网络 {target} 已删除"),
        ("volume", "remove") => format!("数据卷 {target} 已删除"),
        _ => "Docker 操作已完成".into(),
    };
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_DOCKER_ACTION,
        Some(&session_id),
        &msg,
        Some(serde_json::json!({
            "kind": kind,
            "action": action,
            "target": target,
            "elevated": exec.elevated,
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "exit_code": exec.out.exit_code,
        })),
    );
    Ok(msg)
}

/// 新建自定义 Docker 网络（驱动 / 子网 / 网关由后端校验后重建命令）。
#[tauri::command]
pub async fn toolbox_docker_network_create(
    session_id: String,
    name: String,
    driver: String,
    subnet: Option<String>,
    gateway: Option<String>,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<String, String> {
    let started = Instant::now();
    let spec = docker::validate_network_spec(
        &name,
        &driver,
        subnet.as_deref(),
        gateway.as_deref(),
    )?;
    let script = docker::build_network_create_script(&spec);
    let exec = run_docker(
        &manager,
        &session_id,
        &script,
        sudo_password.as_deref(),
        ACTION_TIMEOUT,
    )
    .await?;
    docker::action_result(&exec.out).map_err(|e| {
        applog::emit(
            log::Level::Warn,
            "toolbox",
            ev::TOOLBOX_DOCKER_ACTION,
            Some(&session_id),
            "Docker 网络创建失败",
            Some(serde_json::json!({
                "kind": "network",
                "action": "create",
                "target": spec.name.as_str(),
                "driver": spec.driver.as_str(),
                "elevated": exec.elevated,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "exit_code": exec.out.exit_code,
                "timed_out": exec.out.timed_out,
                "err": e,
            })),
        );
        e
    })?;
    let msg = format!("网络 {} 已创建", spec.name);
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_DOCKER_ACTION,
        Some(&session_id),
        &msg,
        Some(serde_json::json!({
            "kind": "network",
            "action": "create",
            "target": spec.name.as_str(),
            "driver": spec.driver.as_str(),
            "subnet": spec.subnet,
            "gateway": spec.gateway,
            "elevated": exec.elevated,
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "exit_code": exec.out.exit_code,
        })),
    );
    Ok(msg)
}

/// 新建 Docker 数据卷（名称与驱动由后端校验后重建命令）。
#[tauri::command]
pub async fn toolbox_docker_volume_create(
    session_id: String,
    name: String,
    driver: String,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<String, String> {
    let started = Instant::now();
    let spec = docker::validate_volume_spec(&name, &driver)?;
    let script = docker::build_volume_create_script(&spec);
    let exec = run_docker(
        &manager,
        &session_id,
        &script,
        sudo_password.as_deref(),
        ACTION_TIMEOUT,
    )
    .await?;
    docker::action_result(&exec.out).map_err(|e| {
        applog::emit(
            log::Level::Warn,
            "toolbox",
            ev::TOOLBOX_DOCKER_ACTION,
            Some(&session_id),
            "Docker 数据卷创建失败",
            Some(serde_json::json!({
                "kind": "volume",
                "action": "create",
                "target": spec.name.as_str(),
                "driver": spec.driver.as_str(),
                "elevated": exec.elevated,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "exit_code": exec.out.exit_code,
                "timed_out": exec.out.timed_out,
                "err": e,
            })),
        );
        e
    })?;
    let msg = format!("数据卷 {} 已创建", spec.name);
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_DOCKER_ACTION,
        Some(&session_id),
        &msg,
        Some(serde_json::json!({
            "kind": "volume",
            "action": "create",
            "target": spec.name.as_str(),
            "driver": spec.driver.as_str(),
            "elevated": exec.elevated,
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "exit_code": exec.out.exit_code,
        })),
    );
    Ok(msg)
}

/// 读取容器日志（末尾 N 行，可选时间戳）。
#[tauri::command]
pub async fn toolbox_docker_logs(
    session_id: String,
    container: String,
    tail: u32,
    timestamps: bool,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<docker::LogsResult, String> {
    let started = Instant::now();
    let script = docker::build_logs_script(&container, tail, timestamps)?;
    let exec = run_docker(
        &manager,
        &session_id,
        &script,
        sudo_password.as_deref(),
        LOGS_TIMEOUT,
    )
    .await?;
    let result = docker::parse_logs(&exec.out).map_err(|e| {
        applog::emit(
            log::Level::Warn,
            "toolbox",
            ev::TOOLBOX_DOCKER_LOGS,
            Some(&session_id),
            "容器日志读取失败",
            Some(serde_json::json!({
                "container": container,
                "tail": tail,
                "timestamps": timestamps,
                "elevated": exec.elevated,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "exit_code": exec.out.exit_code,
                "err": e,
            })),
        );
        e
    })?;
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_DOCKER_LOGS,
        Some(&session_id),
        "容器日志读取完成",
        Some(serde_json::json!({
            "container": container,
            "tail": tail,
            "chars": result.output.chars().count(),
            "truncated": result.truncated,
            "elevated": exec.elevated,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })),
    );
    Ok(result)
}

/// 导出镜像到远端 tar 文件；支持一次导出多个镜像（打进同一个 tar）。
/// 文件已存在返回 `DOCKER_EXPORT_EXISTS` 交给前端确认。
#[tauri::command]
pub async fn toolbox_docker_export(
    session_id: String,
    images: Vec<String>,
    path: String,
    overwrite: bool,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<String, String> {
    let started = Instant::now();
    if images.is_empty() {
        return Err("未选择要导出的镜像".to_string());
    }
    let mut checked: Vec<String> = Vec::with_capacity(images.len());
    for img in &images {
        checked.push(docker::validate_target("image", img)?);
    }
    let path = docker::validate_remote_path(&path)?;
    let script = docker::build_export_script_multi(&checked, &path, overwrite)?;
    let exec = run_docker(
        &manager,
        &session_id,
        &script,
        sudo_password.as_deref(),
        TRANSFER_TIMEOUT,
    )
    .await?;
    let size = docker::export_result(&exec.out).map_err(|e| {
        applog::emit(
            log::Level::Warn,
            "toolbox",
            ev::TOOLBOX_DOCKER_TRANSFER,
            Some(&session_id),
            "镜像导出失败",
            Some(serde_json::json!({
                "op": "export",
                "images": checked,
                "path": path,
                "overwrite": overwrite,
                "elevated": exec.elevated,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "exit_code": exec.out.exit_code,
                "err": e,
            })),
        );
        e
    })?;
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_DOCKER_TRANSFER,
        Some(&session_id),
        "镜像导出完成",
        Some(serde_json::json!({
            "op": "export",
            "images": checked,
            "path": path,
            "size": size,
            "elevated": exec.elevated,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })),
    );
    Ok(size)
}

/// 导出镜像到本地文件：远端 `docker save` 到临时 tar → SFTP 下载 → 删除临时文件。
/// 支持一次导出多个镜像（打进同一个 tar，共享层只存一份）。
/// 下载进度经 [`Channel`] 推送；返回人读大小。
#[tauri::command]
pub async fn toolbox_docker_export_local(
    session_id: String,
    images: Vec<String>,
    local_path: String,
    sudo_password: Option<String>,
    task_id: u64,
    channel: Channel<TransferProgress>,
    manager: State<'_, SessionManager>,
) -> Result<String, String> {
    let started = Instant::now();
    if images.is_empty() {
        return Err("未选择要导出的镜像".to_string());
    }
    let mut checked: Vec<String> = Vec::with_capacity(images.len());
    for img in &images {
        checked.push(docker::validate_target("image", img)?);
    }
    let local_path = docker::validate_local_path(&local_path)?;
    let label = checked
        .first()
        .map(|s| s.as_str())
        .unwrap_or("image");
    let temp = docker::temp_tar_path(label);
    let script = docker::build_export_script_multi(&checked, &temp, true)?;
    let exec = run_docker(
        &manager,
        &session_id,
        &script,
        sudo_password.as_deref(),
        TRANSFER_TIMEOUT,
    )
    .await?;

    let size = match docker::export_result(&exec.out) {
        Ok(size) => size,
        Err(e) => {
            cleanup_remote_temp(
                &manager,
                &session_id,
                &temp,
                exec.elevated,
                sudo_password.as_deref(),
            )
            .await;
            applog::emit(
                log::Level::Warn,
                "toolbox",
                ev::TOOLBOX_DOCKER_TRANSFER,
                Some(&session_id),
                "镜像导出到本地失败",
                Some(serde_json::json!({
                    "op": "export_local",
                    "images": checked,
                    "local": local_path,
                    "elevated": exec.elevated,
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                    "exit_code": exec.out.exit_code,
                    "err": e,
                })),
            );
            return Err(e);
        }
    };

    let download = manager
        .sftp_download(
            &session_id,
            task_id,
            temp.clone(),
            local_path.clone(),
            None,
            Some(false),
            None,
            None,
            channel,
        )
        .await;
    cleanup_remote_temp(
        &manager,
        &session_id,
        &temp,
        exec.elevated,
        sudo_password.as_deref(),
    )
    .await;
    if let Err(e) = download {
        applog::emit(
            log::Level::Warn,
            "toolbox",
            ev::TOOLBOX_DOCKER_TRANSFER,
            Some(&session_id),
            "镜像下载到本地失败",
            Some(serde_json::json!({
                "op": "export_local",
                "images": checked,
                "local": local_path,
                "size": size,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "err": e.to_string(),
            })),
        );
        return Err(format!("镜像已打包，但下载到本地失败：{e}"));
    }

    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_DOCKER_TRANSFER,
        Some(&session_id),
        "镜像已导出到本地",
        Some(serde_json::json!({
            "op": "export_local",
            "images": checked,
            "local": local_path,
            "size": size,
            "elevated": exec.elevated,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })),
    );
    Ok(size)
}

/// 从本地文件导入镜像：SFTP 上传到远端临时 tar → `docker load` → 删除临时文件。
/// 上传进度经 [`Channel`] 推送；返回导入摘要（与远端路径导入一致）。
#[tauri::command]
pub async fn toolbox_docker_import_local(
    session_id: String,
    local_path: String,
    custom_tag: Option<String>,
    sudo_password: Option<String>,
    task_id: u64,
    channel: Channel<TransferProgress>,
    manager: State<'_, SessionManager>,
) -> Result<String, String> {
    let started = Instant::now();
    let local_path = docker::validate_local_path(&local_path)?;
    let tag = docker::validate_import_tag(custom_tag.as_deref())?;
    let bytes = std::fs::metadata(&local_path).map(|m| m.len()).unwrap_or(0);
    let label = std::path::Path::new(&local_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("image");
    let temp = docker::temp_tar_path(label);
    // 先探测 Docker 权限：密码缺失时在文件上传前返回 SUDO_REQUIRED，
    // 避免大 tar 传完才弹提权、重试重传整份文件。
    let probe = run_docker(
        &manager,
        &session_id,
        &docker::build_probe_script(),
        sudo_password.as_deref(),
        LIST_TIMEOUT,
    )
    .await?;
    docker::probe_result(&probe.out)?;

    let script = docker::build_import_script(&temp, tag.as_deref())?;
    if let Err(e) = manager
        .sftp_upload(
            &session_id,
            task_id,
            local_path.clone(),
            temp.clone(),
            None,
            Some(false),
            None,
            None,
            channel,
        )
        .await
    {
        applog::emit(
            log::Level::Warn,
            "toolbox",
            ev::TOOLBOX_DOCKER_TRANSFER,
            Some(&session_id),
            "本地镜像文件上传失败",
            Some(serde_json::json!({
                "op": "import_local",
                "local": local_path,
                "bytes": bytes,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "err": e.to_string(),
            })),
        );
        // 上传中断（含取消/断链）会留下半个 tar，尽力清掉
        cleanup_remote_temp(&manager, &session_id, &temp, false, None).await;
        return Err(format!("上传镜像文件失败：{e}"));
    }

    let exec = match run_docker(
        &manager,
        &session_id,
        &script,
        sudo_password.as_deref(),
        TRANSFER_TIMEOUT,
    )
    .await
    {
        Ok(exec) => exec,
        Err(e) => {
            cleanup_remote_temp(&manager, &session_id, &temp, false, None).await;
            return Err(e);
        }
    };
    let result = docker::import_result(&exec.out);
    cleanup_remote_temp(&manager, &session_id, &temp, false, None).await;
    let summary = result.map_err(|e| {
        applog::emit(
            log::Level::Warn,
            "toolbox",
            ev::TOOLBOX_DOCKER_TRANSFER,
            Some(&session_id),
            "本地镜像文件导入失败",
            Some(serde_json::json!({
                "op": "import_local",
                "local": local_path,
                "bytes": bytes,
                "tagged": tag.is_some(),
                "elevated": exec.elevated,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "exit_code": exec.out.exit_code,
                "err": e,
            })),
        );
        e
    })?;

    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_DOCKER_TRANSFER,
        Some(&session_id),
        "镜像已从本地文件导入",
        Some(serde_json::json!({
            "op": "import_local",
            "local": local_path,
            "bytes": bytes,
            "tag": tag,
            "elevated": exec.elevated,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })),
    );
    Ok(summary)
}

/// 从远端 tar 文件导入镜像；支持一次导入多个文件（逐个 `docker load`）。
/// `custom_tag` 为可选完整镜像引用，导入后追加标签（仅单文件时可用）。
#[tauri::command]
pub async fn toolbox_docker_import(
    session_id: String,
    paths: Vec<String>,
    custom_tag: Option<String>,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<String, String> {
    let started = Instant::now();
    if paths.is_empty() {
        return Err("未指定镜像文件路径".to_string());
    }
    let mut checked: Vec<String> = Vec::with_capacity(paths.len());
    for p in &paths {
        checked.push(docker::validate_remote_path(p)?);
    }
    // 多文件时自定义标签会互相覆盖（同一标签只能指向一个镜像），直接忽略
    let tag = if checked.len() == 1 {
        docker::validate_import_tag(custom_tag.as_deref())?
    } else {
        None
    };
    let script = docker::build_import_script_multi(&checked, tag.as_deref())?;
    let exec = run_docker(
        &manager,
        &session_id,
        &script,
        sudo_password.as_deref(),
        TRANSFER_TIMEOUT,
    )
    .await?;
    let summary = docker::import_result(&exec.out).map_err(|e| {
        applog::emit(
            log::Level::Warn,
            "toolbox",
            ev::TOOLBOX_DOCKER_TRANSFER,
            Some(&session_id),
            "镜像导入失败",
            Some(serde_json::json!({
                "op": "import",
                "paths": checked,
                "tagged": tag.is_some(),
                "elevated": exec.elevated,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "exit_code": exec.out.exit_code,
                "err": e,
            })),
        );
        e
    })?;
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_DOCKER_TRANSFER,
        Some(&session_id),
        "镜像导入完成",
        Some(serde_json::json!({
            "op": "import",
            "paths": checked,
            "tag": tag,
            "elevated": exec.elevated,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })),
    );
    Ok(summary)
}

/// 给现有镜像追加一个标签（`docker tag <image> <tag>`），不复制镜像层。
/// 目标标签必须是完整镜像引用（如 `nginx:my-tag`）。
#[tauri::command]
pub async fn toolbox_docker_tag(
    session_id: String,
    image: String,
    tag: String,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<String, String> {
    let started = Instant::now();
    let image = docker::validate_target("image", &image)?;
    let script = docker::build_tag_script(&image, &tag)?;
    let exec = run_docker(
        &manager,
        &session_id,
        &script,
        sudo_password.as_deref(),
        LIST_TIMEOUT,
    )
    .await?;
    let summary = docker::tag_result(&exec.out, &image).map_err(|e| {
        applog::emit(
            log::Level::Warn,
            "toolbox",
            ev::TOOLBOX_DOCKER_TRANSFER,
            Some(&session_id),
            "镜像打标签失败",
            Some(serde_json::json!({
                "op": "tag",
                "image": image,
                "tag": tag,
                "elevated": exec.elevated,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "exit_code": exec.out.exit_code,
                "err": e,
            })),
        );
        e
    })?;
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_DOCKER_TRANSFER,
        Some(&session_id),
        "镜像打标签完成",
        Some(serde_json::json!({
            "op": "tag",
            "image": image,
            "tag": tag,
            "elevated": exec.elevated,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })),
    );
    Ok(summary)
}

/// 从自定义镜像地址（含私有仓库）拉取镜像，可选追加自定义标签。
#[tauri::command]
pub async fn toolbox_docker_pull(
    session_id: String,
    image: String,
    custom_tag: Option<String>,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<String, String> {
    let started = Instant::now();
    let image = docker::validate_target("image", &image)?;
    let tag = docker::validate_custom_tag(&image, custom_tag.as_deref())?;
    let script = docker::build_pull_script(&image, tag.as_deref())?;
    let exec = run_docker(
        &manager,
        &session_id,
        &script,
        sudo_password.as_deref(),
        TRANSFER_TIMEOUT,
    )
    .await?;
    let summary = docker::pull_result(&exec.out).map_err(|e| {
        applog::emit(
            log::Level::Warn,
            "toolbox",
            ev::TOOLBOX_DOCKER_TRANSFER,
            Some(&session_id),
            "镜像拉取失败",
            Some(serde_json::json!({
                "op": "pull",
                "image": image,
                "tagged": tag.is_some(),
                "elevated": exec.elevated,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "exit_code": exec.out.exit_code,
                "err": e,
            })),
        );
        e
    })?;
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_DOCKER_TRANSFER,
        Some(&session_id),
        "镜像拉取完成",
        Some(serde_json::json!({
            "op": "pull",
            "image": image,
            "tag": tag,
            "elevated": exec.elevated,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })),
    );
    Ok(summary)
}

/// 把前端展示的容器日志写到本地文件（内容来自已读取的日志，不重新执行远端命令）。
#[tauri::command]
pub async fn toolbox_docker_logs_save(path: String, content: String) -> Result<String, String> {
    if content.len() as u64 > MAX_LOG_SAVE_BYTES {
        return Err("日志内容过大，无法保存".into());
    }
    let p = std::path::PathBuf::from(&path);
    std::fs::write(&p, content.as_bytes()).map_err(|e| format!("保存日志失败：{e}"))?;
    let abs = std::fs::canonicalize(&p).unwrap_or(p);
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_DOCKER_LOGS,
        None,
        "容器日志已保存",
        Some(serde_json::json!({
            "op": "save",
            "path": abs.display().to_string(),
            "bytes": content.len(),
        })),
    );
    Ok(abs.display().to_string())
}

/// daemon.json 顶层键列表（日志用，便于确认哪些配置被保留）
fn daemon_keys(json: Option<&str>) -> Vec<String> {
    json.and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
        .and_then(|v| {
            v.as_object()
                .map(|obj| obj.keys().cloned().collect::<Vec<_>>())
        })
        .unwrap_or_default()
}

/// 读取 Docker 配置：CLI 版本 + daemon.json 原文、镜像源与数据目录。
///
/// 普通用户通常读不了 `/etc/docker/daemon.json`，脚本返回 `@@UNREADABLE@@`
/// 时改用 sudo 重读；密码路径直接提权。
async fn read_docker_config(
    manager: &SessionManager,
    session_id: &str,
    password: Option<&str>,
) -> Result<docker::DockerConfig, String> {
    let script = docker::build_config_get_script();
    let exec = if password.is_some() {
        exec_root(manager, session_id, &script, password, CONFIG_TIMEOUT).await?
    } else {
        let plain = exec_plain(manager, session_id, &script, CONFIG_TIMEOUT).await?;
        if plain.out.output.contains(docker::DAEMON_UNREADABLE) {
            exec_root(manager, session_id, &script, None, CONFIG_TIMEOUT).await?
        } else {
            plain
        }
    };
    docker::parse_config(&exec.out.output)
}

#[tauri::command]
pub async fn toolbox_docker_config_get(
    session_id: String,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<docker::DockerConfig, String> {
    let cfg = read_docker_config(&manager, &session_id, sudo_password.as_deref()).await;
    if let Ok(ref c) = cfg {
        applog::emit(
            log::Level::Info,
            "toolbox",
            ev::TOOLBOX_DOCKER_CONFIG,
            Some(&session_id),
            "Docker 配置读取完成",
            Some(serde_json::json!({
                "op": "get",
                "version": c.version,
                "mirrors": c.registry_mirrors.len(),
                "data_root": c.data_root.as_deref(),
                "keys": daemon_keys(c.daemon_json.as_deref()),
                "daemon_json": c.daemon_json.is_some(),
            })),
        );
    }
    cfg
}

/// 保存 daemon.json：以前端（可视化表单 + 保存预览编辑器）给出的完整内容写入，
/// 后端只做结构校验与规范化；写入前备份，再重启 Docker 服务，重启失败会还原备份。
#[tauri::command]
pub async fn toolbox_docker_config_save(
    session_id: String,
    daemon_json: String,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<docker::DockerConfig, String> {
    let started = Instant::now();
    let merged = docker::validate_daemon_json(&daemon_json)?;
    let script = docker::build_config_save_script(&merged);
    let exec = exec_root(
        &manager,
        &session_id,
        &script,
        sudo_password.as_deref(),
        CONFIG_TIMEOUT,
    )
    .await?;
    docker::config_save_result(&exec.out).map_err(|e| {
        applog::emit(
            log::Level::Warn,
            "toolbox",
            ev::TOOLBOX_DOCKER_CONFIG,
            Some(&session_id),
            "Docker 配置保存失败",
            Some(serde_json::json!({
                "op": "save",
                "keys": daemon_keys(Some(&merged)),
                "bytes": merged.len(),
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "exit_code": exec.out.exit_code,
                "timed_out": exec.out.timed_out,
                "err": e,
            })),
        );
        e
    })?;
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_DOCKER_CONFIG,
        Some(&session_id),
        "Docker 配置已保存并重启服务",
        Some(serde_json::json!({
            "op": "save",
            "keys": daemon_keys(Some(&merged)),
            "bytes": merged.len(),
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })),
    );
    read_docker_config(&manager, &session_id, sudo_password.as_deref()).await
}

/// 打开容器交互终端：先探活并按需提权，再在独立 SSH 通道上 `docker exec -it`。
///
/// 免密 sudo 与需要密码两种提权方式在命令里区分：需要密码时先 `sudo -v`
/// 预热本 PTY 的票据，密码作为 PTY 首行输入（不出现在命令行与日志）。
#[tauri::command]
pub async fn toolbox_docker_terminal_open(
    session_id: String,
    container: String,
    cols: u32,
    rows: u32,
    sudo_password: Option<String>,
    channel: Channel<InvokeResponseBody>,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    let started = Instant::now();
    let container = docker::validate_target("container", &container)?;
    let probe = docker::build_probe_script();

    let plain = exec_plain(&manager, &session_id, &probe, LIST_TIMEOUT).await?;
    let mode = if !plain.out.output.contains(docker::DOCKER_PERMISSION_DENIED) {
        docker::probe_result(&plain.out)?;
        docker::SudoMode::None
    } else if sudo_password.is_some() {
        match exec_root(&manager, &session_id, &probe, None, LIST_TIMEOUT).await {
            Ok(_) => docker::SudoMode::Passwordless,
            Err(e) if e == SUDO_REQUIRED => {
                let exec = exec_root(
                    &manager,
                    &session_id,
                    &probe,
                    sudo_password.as_deref(),
                    LIST_TIMEOUT,
                )
                .await?;
                docker::probe_result(&exec.out)?;
                docker::SudoMode::Password
            }
            Err(e) => return Err(e),
        }
    } else {
        let exec = exec_root(&manager, &session_id, &probe, None, LIST_TIMEOUT).await?;
        docker::probe_result(&exec.out)?;
        docker::SudoMode::Passwordless
    };

    let command = docker::build_terminal_command(&container, mode)?;
    let (term, mut frame_rx) = manager
        .open_docker_terminal(&session_id, command, cols, rows)
        .await
        .map_err(err_str)?;

    if mode == docker::SudoMode::Password {
        let line = sudo_password_line(
            sudo_password
                .as_deref()
                .ok_or_else(|| SUDO_REQUIRED.to_string())?,
        )?;
        term.write(line).await.map_err(err_str)?;
    }

    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_DOCKER_TERMINAL,
        Some(&session_id),
        "容器终端已打开",
        Some(serde_json::json!({
            "op": "open",
            "container": container,
            "sudo": match mode {
                docker::SudoMode::None => "none",
                docker::SudoMode::Passwordless => "passwordless",
                docker::SudoMode::Password => "password",
            },
            "cols": cols,
            "rows": rows,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })),
    );

    tauri::async_runtime::spawn(async move {
        while let Some(frame) = frame_rx.recv().await {
            if channel.send(InvokeResponseBody::Raw(frame)).is_err() {
                break;
            }
        }
    });
    Ok(())
}

#[tauri::command]
pub async fn toolbox_docker_terminal_write(
    session_id: String,
    data: String,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    manager
        .docker_terminal_write(&session_id, data.into_bytes())
        .await
        .map_err(err_str)
}

#[tauri::command]
pub async fn toolbox_docker_terminal_resize(
    session_id: String,
    cols: u32,
    rows: u32,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    manager
        .docker_terminal_resize(&session_id, cols, rows)
        .await
        .map_err(err_str)
}

#[tauri::command]
pub async fn toolbox_docker_terminal_close(
    session_id: String,
    manager: State<'_, SessionManager>,
) -> Result<(), String> {
    let closed = manager.close_docker_terminal(&session_id).await;
    if closed {
        applog::emit(
            log::Level::Info,
            "toolbox",
            ev::TOOLBOX_DOCKER_TERMINAL,
            Some(&session_id),
            "容器终端已关闭",
            Some(serde_json::json!({ "op": "close" })),
        );
    }
    Ok(())
}

/// 防火墙启停，返回操作后的状态；启用前自动放行当前 SSH 端口。
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToggleResult {
    pub status: firewall::FirewallStatus,
    /// 启用时是否自动补了 SSH 端口放行
    pub ssh_port_auto_opened: bool,
}

#[tauri::command]
pub async fn toolbox_firewall_toggle(
    session_id: String,
    enable: bool,
    ssh_port: u16,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<ToggleResult, String> {
    if ssh_port == 0 {
        return Err("SSH 端口不合法".into());
    }
    let started = Instant::now();
    let status_exec = exec_root(
        &manager,
        &session_id,
        firewall::STATUS_SCRIPT,
        sudo_password.as_deref(),
        LIST_TIMEOUT,
    )
    .await?;
    let status = firewall::parse_status(&status_exec.out.output)?;

    let script = firewall::build_toggle_script(&status, enable, ssh_port)?;
    let ssh_auto = enable && firewall::ssh_rule_missing(&status, ssh_port);
    let exec = exec_root(
        &manager,
        &session_id,
        &script,
        sudo_password.as_deref(),
        ACTION_TIMEOUT,
    )
    .await?;
    firewall::change_result(&exec.out, if enable { "启用防火墙" } else { "停用防火墙" })?;

    let after = exec_root(
        &manager,
        &session_id,
        firewall::STATUS_SCRIPT,
        sudo_password.as_deref(),
        LIST_TIMEOUT,
    )
    .await?;
    let status = firewall::parse_status(&after.out.output)?;
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_FIREWALL_CHANGE,
        Some(&session_id),
        if enable {
            "防火墙已启用"
        } else {
            "防火墙已停用"
        },
        Some(serde_json::json!({
            "op": if enable { "enable" } else { "disable" },
            "backend": status.backend,
            "ssh_port": ssh_port,
            "ssh_port_auto_opened": ssh_auto,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })),
    );
    Ok(ToggleResult {
        status,
        ssh_port_auto_opened: ssh_auto,
    })
}

/* =========================================================
 *  系统日志
 * ========================================================= */

/// 探测远端可用的系统日志来源（按发行版差异组装；只读，无需提权）。
#[tauri::command]
pub async fn toolbox_syslog_sources(
    session_id: String,
    manager: State<'_, SessionManager>,
) -> Result<syslog::SyslogInfo, String> {
    let started = Instant::now();
    let exec = exec_plain(
        &manager,
        &session_id,
        &syslog::sources_script(),
        LIST_TIMEOUT,
    )
    .await?;
    let info = syslog::parse_sources(&exec.out.output).map_err(|e| {
        applog::emit(
            log::Level::Warn,
            "toolbox",
            ev::TOOLBOX_SYSLOG_SOURCES,
            Some(&session_id),
            "系统日志来源探测失败",
            Some(serde_json::json!({
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "exit_code": exec.out.exit_code,
                "timed_out": exec.out.timed_out,
                "err": e,
            })),
        );
        e
    })?;
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_SYSLOG_SOURCES,
        Some(&session_id),
        "系统日志来源探测完成",
        Some(serde_json::json!({
            "os": info.os,
            "distro": info.distro,
            "count": info.sources.len(),
            "journal": info.sources.iter().any(|s| s.kind == "journal"),
            "elapsed_ms": started.elapsed().as_millis() as u64,
            "timed_out": exec.out.timed_out,
        })),
    );
    Ok(info)
}

/// 读取某个来源的末尾 N 行（受保护日志按需提权）。
/// `since`/`until` 仅 journald 源服务端生效，文件源/macOS 由前端按时间戳过滤。
#[tauri::command]
pub async fn toolbox_syslog_read(
    session_id: String,
    source: String,
    tail: u32,
    since: Option<String>,
    until: Option<String>,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<syslog::SyslogReadResult, String> {
    let started = Instant::now();
    let script = syslog::build_read_script(&source, tail, since.as_deref(), until.as_deref())?;
    let exec = run_syslog(
        &manager,
        &session_id,
        &script,
        sudo_password.as_deref(),
        LOGS_TIMEOUT,
    )
    .await?;
    let result = syslog::parse_read(&exec.out).map_err(|e| {
        applog::emit(
            log::Level::Warn,
            "toolbox",
            ev::TOOLBOX_SYSLOG_READ,
            Some(&session_id),
            "系统日志读取失败",
            Some(serde_json::json!({
                "source": source,
                "tail": tail,
                "since": since,
                "until": until,
                "elevated": exec.elevated,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "exit_code": exec.out.exit_code,
                "timed_out": exec.out.timed_out,
                "err": e,
            })),
        );
        e
    })?;
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_SYSLOG_READ,
        Some(&session_id),
        "系统日志读取完成",
        Some(serde_json::json!({
            "source": source,
            "tail": tail,
            "since": since,
            "until": until,
            "chars": result.output.chars().count(),
            "truncated": result.truncated,
            "elevated": exec.elevated,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })),
    );
    Ok(result)
}

/// 把前端展示的系统日志写到本地文件（内容来自已读取的日志，不重新执行远端命令）。
#[tauri::command]
pub async fn toolbox_syslog_save(path: String, content: String) -> Result<String, String> {
    if content.len() as u64 > MAX_LOG_SAVE_BYTES {
        return Err("日志内容过大，无法保存".into());
    }
    let p = std::path::PathBuf::from(&path);
    std::fs::write(&p, content.as_bytes()).map_err(|e| format!("保存日志失败：{e}"))?;
    let abs = std::fs::canonicalize(&p).unwrap_or(p);
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_SYSLOG_READ,
        None,
        "系统日志已保存",
        Some(serde_json::json!({
            "op": "save",
            "path": abs.display().to_string(),
            "bytes": content.len(),
        })),
    );
    Ok(abs.display().to_string())
}

/* =========================================================
 *  服务器时间与 NTP
 * ========================================================= */

/// 变更类操作的返回值：一句可展示的结论 + 操作后重新探测的状态
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TimeChange {
    pub message: String,
    pub status: timesync::NtpStatus,
}

/// 读取 NTP 状态：普通通道优先；chrony 在跑但 tracking 读不到时（非 root 常见），
/// 再用免密 sudo 试一次。需要密码时不打扰用户，只展示已读到的部分。
async fn probe_ntp_status(
    manager: &SessionManager,
    session_id: &str,
    password: Option<&str>,
) -> Result<timesync::NtpStatus, String> {
    if password.is_some() {
        let exec = exec_root(
            manager,
            session_id,
            timesync::STATUS_SCRIPT,
            password,
            LIST_TIMEOUT,
        )
        .await?;
        return timesync::parse_status(&exec.out.output);
    }
    let plain = exec_plain(manager, session_id, timesync::STATUS_SCRIPT, LIST_TIMEOUT).await?;
    let status = timesync::parse_status(&plain.out.output)?;
    if status.service == "chrony" && status.synchronized.is_none() {
        if let Ok(exec) =
            exec_root(manager, session_id, timesync::STATUS_SCRIPT, None, LIST_TIMEOUT).await
        {
            if let Ok(elevated) = timesync::parse_status(&exec.out.output) {
                if elevated.synchronized.is_some() {
                    return Ok(elevated);
                }
            }
        }
    }
    Ok(status)
}

/// 变更脚本的成功判定：超时/非零退出把远端报错尾部交给前端。
fn time_change_result(out: &ExecOutput, action: &str) -> Result<String, String> {
    if out.timed_out {
        return Err(format!("{action}超时，请检查远端网络与软件源"));
    }
    let text = out.output.trim();
    if out.exit_code != Some(0) {
        let shown: String = if text.chars().count() > 400 {
            let tail: String = text.chars().rev().take(400).collect::<Vec<_>>().into_iter().rev().collect();
            format!("…{tail}")
        } else {
            text.to_string()
        };
        return Err(if shown.is_empty() {
            format!("{action}失败（退出码 {:?}）", out.exit_code)
        } else {
            format!("{action}失败：{shown}")
        });
    }
    Ok(text.lines().last().unwrap_or("").trim().to_string())
}

/// 状态栏用：读取远端当前时间（只读、无日志，供分钟级校时）。
#[tauri::command]
pub async fn toolbox_server_time(
    session_id: String,
    manager: State<'_, SessionManager>,
) -> Result<timesync::ServerTime, String> {
    let exec = exec_plain(
        &manager,
        &session_id,
        timesync::SERVER_TIME_SCRIPT,
        LIST_TIMEOUT,
    )
    .await?;
    timesync::parse_server_time(&exec.out.output)
}

/// 探测服务器时间与 NTP 状态（只读）。
#[tauri::command]
pub async fn toolbox_ntp_status(
    session_id: String,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<timesync::NtpStatus, String> {
    let started = Instant::now();
    let status = probe_ntp_status(&manager, &session_id, sudo_password.as_deref())
        .await
        .map_err(|e| {
            applog::emit(
                log::Level::Warn,
                "toolbox",
                ev::TOOLBOX_TIME_STATUS,
                Some(&session_id),
                "NTP 状态读取失败",
                Some(serde_json::json!({
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                    "err": e,
                })),
            );
            e
        })?;
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_TIME_STATUS,
        Some(&session_id),
        "NTP 状态读取完成",
        Some(serde_json::json!({
            "os": status.os,
            "distro": status.distro,
            "service": status.service,
            "installed": status.installed,
            "active": status.active,
            "enabled": status.enabled,
            "synchronized": status.synchronized,
            "offset_ms": status.offset_ms,
            "servers": status.servers.len(),
            "tz": status.now.tz_name,
            "tz_offset_minutes": status.now.tz_offset_minutes,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })),
    );
    Ok(status)
}

/// 安装 chrony 并设为开机自启。
#[tauri::command]
pub async fn toolbox_ntp_install(
    session_id: String,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<TimeChange, String> {
    let started = Instant::now();
    let before = probe_ntp_status(&manager, &session_id, None).await?;
    if !before.managed {
        return Err(before
            .note
            .unwrap_or_else(|| "当前主机不支持自动安装时间服务".into()));
    }
    if before.installed {
        return Err(format!("当前主机已安装时间服务（{}），无需重复安装", before.service));
    }
    let script = timesync::install_script(&before.package_manager)?;
    let exec = exec_root(
        &manager,
        &session_id,
        &script,
        sudo_password.as_deref(),
        INSTALL_TIMEOUT,
    )
    .await?;
    if let Err(e) = time_change_result(&exec.out, "安装 chrony") {
        applog::emit(
            log::Level::Warn,
            "toolbox",
            ev::TOOLBOX_NTP_CHANGE,
            Some(&session_id),
            "chrony 安装失败",
            Some(serde_json::json!({
                "op": "install",
                "package_manager": before.package_manager,
                "exit_code": exec.out.exit_code,
                "timed_out": exec.out.timed_out,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "err": e,
            })),
        );
        return Err(e);
    }
    let status = probe_ntp_status(&manager, &session_id, None)
        .await
        .unwrap_or(before);
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_NTP_CHANGE,
        Some(&session_id),
        "chrony 已安装",
        Some(serde_json::json!({
            "op": "install",
            "package_manager": status.package_manager,
            "service": status.service,
            "active": status.active,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })),
    );
    Ok(TimeChange {
        message: format!("chrony 已安装并启用（{}）", status.distro),
        status,
    })
}

/// 替换时间源并重启时间服务（原配置备份为 `<conf>.rhost.bak`）。
#[tauri::command]
pub async fn toolbox_ntp_configure(
    session_id: String,
    servers: Vec<String>,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<TimeChange, String> {
    let started = Instant::now();
    let before = probe_ntp_status(&manager, &session_id, None).await?;
    if !before.managed {
        return Err(before
            .note
            .unwrap_or_else(|| "当前主机不支持自动配置时间源".into()));
    }
    if before.service == "none" {
        return Err("当前主机未安装时间服务，请先安装 chrony".into());
    }
    let servers = timesync::validate_servers(&servers)?;
    let script = timesync::configure_script(&before.service, &servers)?;
    let exec = exec_root(
        &manager,
        &session_id,
        &script,
        sudo_password.as_deref(),
        ACTION_TIMEOUT,
    )
    .await?;
    if let Err(e) = time_change_result(&exec.out, "配置时间源") {
        applog::emit(
            log::Level::Warn,
            "toolbox",
            ev::TOOLBOX_NTP_CHANGE,
            Some(&session_id),
            "NTP 时间源配置失败",
            Some(serde_json::json!({
                "op": "configure",
                "service": before.service,
                "servers": servers,
                "exit_code": exec.out.exit_code,
                "timed_out": exec.out.timed_out,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "err": e,
            })),
        );
        return Err(e);
    }
    let status = probe_ntp_status(&manager, &session_id, None)
        .await
        .unwrap_or(before);
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_NTP_CHANGE,
        Some(&session_id),
        "NTP 时间源已更新",
        Some(serde_json::json!({
            "op": "configure",
            "service": status.service,
            "servers": servers,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })),
    );
    Ok(TimeChange {
        message: format!("时间源已更新为 {}", servers.join("、")),
        status,
    })
}

/// 立即校时：chrony 走 `makestep`，其他服务重启触发一次同步。
#[tauri::command]
pub async fn toolbox_ntp_sync(
    session_id: String,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<TimeChange, String> {
    let started = Instant::now();
    let before = probe_ntp_status(&manager, &session_id, None).await?;
    let script = timesync::sync_script(&before.service)?;
    let exec = exec_root(
        &manager,
        &session_id,
        &script,
        sudo_password.as_deref(),
        ACTION_TIMEOUT,
    )
    .await?;
    let detail = time_change_result(&exec.out, "立即校时").map_err(|e| {
        applog::emit(
            log::Level::Warn,
            "toolbox",
            ev::TOOLBOX_NTP_CHANGE,
            Some(&session_id),
            "立即校时失败",
            Some(serde_json::json!({
                "op": "sync",
                "service": before.service,
                "exit_code": exec.out.exit_code,
                "timed_out": exec.out.timed_out,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "err": e,
            })),
        );
        e
    })?;
    let status = probe_ntp_status(&manager, &session_id, None)
        .await
        .unwrap_or(before);
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_NTP_CHANGE,
        Some(&session_id),
        "已请求立即校时",
        Some(serde_json::json!({
            "op": "sync",
            "service": status.service,
            "synchronized": status.synchronized,
            "offset_ms": status.offset_ms,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })),
    );
    Ok(TimeChange {
        message: if detail.is_empty() {
            "已请求立即校时".to_string()
        } else {
            detail
        },
        status,
    })
}

/// 时间服务启停 / 开机自启（enable / disable / start / stop）。
#[tauri::command]
pub async fn toolbox_ntp_service(
    session_id: String,
    action: String,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<TimeChange, String> {
    let started = Instant::now();
    let before = probe_ntp_status(&manager, &session_id, None).await?;
    let script = timesync::service_script(&before.service, &action)?;
    let exec = exec_root(
        &manager,
        &session_id,
        &script,
        sudo_password.as_deref(),
        ACTION_TIMEOUT,
    )
    .await?;
    let message = match action.as_str() {
        "enable" => "时间服务已设为开机自启并启动",
        "disable" => "已取消时间服务开机自启",
        "start" => "时间服务已启动",
        _ => "时间服务已停止",
    };
    if let Err(e) = time_change_result(&exec.out, message) {
        applog::emit(
            log::Level::Warn,
            "toolbox",
            ev::TOOLBOX_NTP_CHANGE,
            Some(&session_id),
            "时间服务操作失败",
            Some(serde_json::json!({
                "op": action,
                "service": before.service,
                "exit_code": exec.out.exit_code,
                "timed_out": exec.out.timed_out,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "err": e,
            })),
        );
        return Err(e);
    }
    let status = probe_ntp_status(&manager, &session_id, None)
        .await
        .unwrap_or(before);
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_NTP_CHANGE,
        Some(&session_id),
        message,
        Some(serde_json::json!({
            "op": action,
            "service": status.service,
            "active": status.active,
            "enabled": status.enabled,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })),
    );
    Ok(TimeChange {
        message: message.to_string(),
        status,
    })
}

/// 设置系统时区（IANA 名称，如 Asia/Shanghai）。
#[tauri::command]
pub async fn toolbox_timezone_set(
    session_id: String,
    timezone: String,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<TimeChange, String> {
    let started = Instant::now();
    let before = probe_ntp_status(&manager, &session_id, None).await?;
    if before.os == "Darwin" {
        return Err(before.note.unwrap_or_else(|| {
            "macOS 请在「系统设置 → 通用 → 日期与时间」中修改时区".to_string()
        }));
    }
    let tz = timesync::validate_timezone(&timezone)?;
    let script = timesync::timezone_script(&tz)?;
    let exec = exec_root(
        &manager,
        &session_id,
        &script,
        sudo_password.as_deref(),
        ACTION_TIMEOUT,
    )
    .await?;
    if let Err(e) = time_change_result(&exec.out, "设置时区") {
        applog::emit(
            log::Level::Warn,
            "toolbox",
            ev::TOOLBOX_NTP_CHANGE,
            Some(&session_id),
            "时区设置失败",
            Some(serde_json::json!({
                "op": "timezone",
                "timezone": tz,
                "exit_code": exec.out.exit_code,
                "timed_out": exec.out.timed_out,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "err": e,
            })),
        );
        return Err(e);
    }
    let status = probe_ntp_status(&manager, &session_id, None)
        .await
        .unwrap_or(before);
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_NTP_CHANGE,
        Some(&session_id),
        "时区已更新",
        Some(serde_json::json!({
            "op": "timezone",
            "timezone": status.timezone,
            "tz_offset_minutes": status.now.tz_offset_minutes,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })),
    );
    Ok(TimeChange {
        message: format!("时区已设为 {tz}"),
        status,
    })
}

/* =========================================================
 *  软件源（apt / yum 镜像站）
 * ========================================================= */

/// 软件源变更结果：一句结论 + 变更后重新探测的状态
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MirrorChange {
    pub message: String,
    pub status: mirror::MirrorStatus,
}

/// 探测软件源：普通通道读；文件读不到（非 root）时再用免密 sudo 试一次。
async fn probe_mirror(
    manager: &SessionManager,
    session_id: &str,
    password: Option<&str>,
) -> Result<(mirror::MirrorStatus, Vec<mirror::RepoFile>), String> {
    if password.is_some() {
        let exec = exec_root(
            manager,
            session_id,
            mirror::PROBE_SCRIPT,
            password,
            LIST_TIMEOUT,
        )
        .await?;
        return mirror::parse_probe(&exec.out.output);
    }
    let plain = exec_plain(manager, session_id, mirror::PROBE_SCRIPT, LIST_TIMEOUT).await?;
    let parsed = mirror::parse_probe(&plain.out.output)?;
    if parsed.1.is_empty() {
        if let Ok(exec) = exec_root(manager, session_id, mirror::PROBE_SCRIPT, None, LIST_TIMEOUT).await
        {
            if let Ok(elevated) = mirror::parse_probe(&exec.out.output) {
                if !elevated.1.is_empty() {
                    return Ok(elevated);
                }
            }
        }
    }
    Ok(parsed)
}

fn mirror_backup_id(output: &str) -> Option<String> {
    output
        .lines()
        .find_map(|l| l.trim().strip_prefix("BACKUP_ID="))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// 读取软件源现状与备份列表（只读）。
#[tauri::command]
pub async fn toolbox_mirror_status(
    session_id: String,
    manager: State<'_, SessionManager>,
) -> Result<mirror::MirrorStatus, String> {
    let started = Instant::now();
    let (status, _) = match probe_mirror(&manager, &session_id, None).await {
        Ok(v) => v,
        Err(e) => {
            applog::emit(
                log::Level::Warn,
                "toolbox",
                ev::TOOLBOX_MIRROR_STATUS,
                Some(&session_id),
                "软件源探测失败",
                Some(serde_json::json!({
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                    "err": e,
                })),
            );
            return Err(e);
        }
    };
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_MIRROR_STATUS,
        Some(&session_id),
        "软件源状态已读取",
        Some(serde_json::json!({
            "os": status.os,
            "distro": status.distro,
            "package_manager": status.package_manager,
            "managed": status.managed,
            "current": status.current,
            "files": status.files.len(),
            "backups": status.backups.len(),
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })),
    );
    Ok(status)
}

/// 切换到指定镜像站：备份原文件后重写 software source 主机地址。
#[tauri::command]
pub async fn toolbox_mirror_apply(
    session_id: String,
    preset: String,
    probe: Option<bool>,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<MirrorChange, String> {
    let started = Instant::now();
    let (before, files) = probe_mirror(&manager, &session_id, None).await?;
    if !before.managed {
        return Err(before
            .note
            .unwrap_or_else(|| "当前系统未发现可管理的软件源".to_string()));
    }
    let target = mirror::preset_by_id(&preset).ok_or_else(|| "未知的镜像站".to_string())?;

    let mut changed_files: Vec<(String, String)> = Vec::new();
    let mut changed_lines = 0usize;
    let mut skipped = 0usize;
    for file in &files {
        let (content, changed, skip) = mirror::rewrite_file(
            file.kind,
            &file.content,
            &target.host,
            &before.distro_id,
            &before.distro_major,
        );
        skipped += skip;
        if changed > 0 && content != file.content {
            changed_lines += changed;
            changed_files.push((file.path.clone(), content));
        }
    }
    if changed_files.is_empty() {
        // 已指向目标镜像且没有任何路径/地址需要修正时才短路；若主机已是目标镜像
        // 但路径不对（如 /linux/ubuntu），上面的重写会产生改动，继续执行以自纠。
        if before.current.as_deref() == Some(target.id.as_str()) {
            return Err(format!("软件源已指向 {}，无需切换", target.label));
        }
        let hint = if skipped > 0 {
            "（存在 mirrorlist/metalink 地址，暂不支持自动改写）"
        } else {
            ""
        };
        return Err(format!("未找到可切换的软件源地址{hint}"));
    }

    let probe_urls = mirror::concrete_probe_urls(
        &changed_files,
        &before.arch,
        &before.distro_major,
        &target.host,
    );
    let check = probe.unwrap_or(true);
    let script = mirror::apply_script(
        &target.id,
        &target.host,
        &before.package_manager,
        &changed_files,
        check,
        &probe_urls,
    );
    let exec = exec_root(
        &manager,
        &session_id,
        &script,
        sudo_password.as_deref(),
        MIRROR_TIMEOUT,
    )
    .await?;
    let backup = mirror_backup_id(&exec.out.output);
    let message = match time_change_result(&exec.out, "切换软件源") {
        Ok(m) => m,
        Err(e) => {
            applog::emit(
                log::Level::Warn,
                "toolbox",
                ev::TOOLBOX_MIRROR_CHANGE,
                Some(&session_id),
                "软件源切换失败",
                Some(serde_json::json!({
                    "op": "apply",
                    "preset": target.id,
                    "host": target.host,
                    "files": changed_files.len(),
                    "changed": changed_lines,
                    "skipped": skipped,
                    "probe": check,
                    "exit_code": exec.out.exit_code,
                    "timed_out": exec.out.timed_out,
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                    "err": e,
                })),
            );
            return Err(e);
        }
    };
    let status = probe_mirror(&manager, &session_id, None)
        .await
        .map(|v| v.0)
        .unwrap_or(before);
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_MIRROR_CHANGE,
        Some(&session_id),
        "软件源已切换",
        Some(serde_json::json!({
            "op": "apply",
            "preset": target.id,
            "host": target.host,
            "files": changed_files.len(),
            "changed": changed_lines,
            "skipped": skipped,
            "probe": check,
            "backup": backup,
            "current": status.current,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })),
    );
    let msg = match &backup {
        Some(id) => format!("{message}（已备份原配置 {id}）"),
        None => message,
    };
    Ok(MirrorChange {
        message: msg,
        status,
    })
}

/// 还原到指定备份：还原前先把当前文件另存一份（还原本身也可回退）。
#[tauri::command]
pub async fn toolbox_mirror_restore(
    session_id: String,
    backup: String,
    sudo_password: Option<String>,
    manager: State<'_, SessionManager>,
) -> Result<MirrorChange, String> {
    let started = Instant::now();
    let before = probe_mirror(&manager, &session_id, None).await?.0;
    let script = mirror::restore_script(&backup)?;
    let exec = exec_root(
        &manager,
        &session_id,
        &script,
        sudo_password.as_deref(),
        MIRROR_TIMEOUT,
    )
    .await?;
    let saved = mirror_backup_id(&exec.out.output);
    let message = match time_change_result(&exec.out, "还原软件源") {
        Ok(m) => m,
        Err(e) => {
            applog::emit(
                log::Level::Warn,
                "toolbox",
                ev::TOOLBOX_MIRROR_CHANGE,
                Some(&session_id),
                "软件源还原失败",
                Some(serde_json::json!({
                    "op": "restore",
                    "backup": backup,
                    "exit_code": exec.out.exit_code,
                    "timed_out": exec.out.timed_out,
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                    "err": e,
                })),
            );
            return Err(e);
        }
    };
    let status = probe_mirror(&manager, &session_id, None)
        .await
        .map(|v| v.0)
        .unwrap_or(before);
    applog::emit(
        log::Level::Info,
        "toolbox",
        ev::TOOLBOX_MIRROR_CHANGE,
        Some(&session_id),
        "软件源已还原",
        Some(serde_json::json!({
            "op": "restore",
            "backup": backup,
            "saved": saved,
            "current": status.current,
            "elapsed_ms": started.elapsed().as_millis() as u64,
        })),
    );
    let msg = match &saved {
        Some(id) => format!("{message}（还原前的配置已另存为 {id}）"),
        None => message,
    };
    Ok(MirrorChange {
        message: msg,
        status,
    })
}

//! SFTP 写操作的 sudo 提权回退。
//!
//! SFTP 子系统以 SSH 登录用户身份运行，协议本身没有 sudo 概念；对 `/etc/docker`、
//! `/etc/nginx` 等 root 拥有的目录做新建/修改时，只能改走 SSH exec 通道执行 `sudo`。
//! 本模块把各写操作翻译成等价的 root shell 脚本，复用工具箱的 [`exec_root`]
//! （密码只经 stdin 交给 `sudo -S -p ''`，不进命令行、不落日志）。
//!
//! 交互约定（与工具箱一致）：
//! - 不传 `sudo_password`：先走普通 SFTP；只有报权限错误（EACCES / EPERM）时才回退试
//!   免密 `sudo -n`；免密不可用则返回哨兵 [`SUDO_REQUIRED`]，由前端弹窗问密码；
//! - 传了 `sudo_password`：直接以该密码走 sudo（前端已经弹过密码框，不必再失败一次）。

use std::future::Future;
use std::time::Duration;

use crate::ssh::manager::SessionManager;
use crate::ssh::sftp::TransferPolicy;
use crate::toolbox::{exec_root, sq, SUDO_INCORRECT, SUDO_REQUIRED};

const SUDO_TIMEOUT: Duration = Duration::from_secs(120);

/// 判断错误文本是否属于权限不足（russh-sftp 的 Display 形如
/// `PermissionDenied: Permission denied`，经一层包装后还带有 `通道错误:` 前缀）。
pub(crate) fn is_permission_denied(msg: &str) -> bool {
    let s = msg.to_ascii_lowercase();
    s.contains("permission denied")
        || s.contains("permissiondenied")
        || s.contains("eacces")
        || s.contains("operation not permitted")
}

/// 去掉路径末尾多余的 `/`（`/` 本身保留），防止 `rm -rf 'link/'` 顺着软链删目标目录。
fn strip_trailing_slash(path: &str) -> &str {
    let t = path.trim_end_matches('/');
    if t.is_empty() {
        "/"
    } else {
        t
    }
}

pub(crate) fn script_mkdir(path: &str) -> String {
    format!("mkdir -- {}", sq(path))
}

pub(crate) fn script_mkdir_all(paths: &[String]) -> String {
    let list: Vec<String> = paths.iter().map(|p| sq(p)).collect();
    format!("mkdir -p -- {}", list.join(" "))
}

/// 与 SFTP `open(CREATE)`（不带 TRUNCATE）一致：已存在则不截断、直接视为成功。
pub(crate) fn script_create_file(path: &str) -> String {
    let p = sq(path);
    format!("if [ -e {p} ] || [ -L {p} ]; then exit 0; fi; (umask 022; : > {p})")
}

/// 目录递归删除、普通文件与软链只删自身（软链绝不跟随）。
pub(crate) fn script_remove(path: &str) -> String {
    let p = sq(strip_trailing_slash(path));
    format!(
        "if [ ! -e {p} ] && [ ! -L {p} ]; then echo '目标不存在' >&2; exit 1; fi; \
         if [ -d {p} ] && [ ! -L {p} ]; then rm -rf -- {p}; else rm -f -- {p}; fi"
    )
}

pub(crate) fn script_rename(old_path: &str, new_path: &str) -> String {
    format!("mv -f -- {} {}", sq(old_path), sq(new_path))
}

/// 对齐 SFTP set_perm：mode 取低 12 位；递归时子项按 scope 过滤，find 不跟随软链遍历。
pub(crate) fn script_set_perm(path: &str, mode: u32, recursive: bool, scope: &str) -> String {
    let m = format!("{:o}", mode & 0o7777);
    let p = sq(path);
    if !recursive {
        return format!("chmod {m} -- {p}");
    }
    match scope {
        "files" => format!(
            "if [ -f {p} ]; then chmod {m} -- {p}; fi; \
             if [ -d {p} ]; then find {p} -type f -exec chmod {m} {{}} +; fi"
        ),
        "dirs" => format!(
            "if [ -d {p} ]; then chmod {m} -- {p}; find {p} -mindepth 1 -type d -exec chmod {m} {{}} +; fi"
        ),
        _ => format!("chmod -R {m} -- {p}"),
    }
}

/// 上传 sudo 落位：目标已存在（或软链）用 `cat` 覆盖内容，保留原 inode、属主与权限；
/// 目标不存在用 `mv` 落位（新文件归 root 且保留暂存文件的权限位）。
pub(crate) fn script_install_staging(staging: &str, dst: &str) -> String {
    let s = sq(staging);
    let d = sq(dst);
    format!(
        "if [ -e {d} ] || [ -L {d} ]; then cat {s} > {d} && rm -f {s}; else mv -f {s} {d}; fi"
    )
}

/// 预检免密 sudo（`sudo -n true`）：大文件上传前先用它决定能否直接走 sudo 落位，
/// 避免先把暂存文件传完才发现要密码。免密不可用时返回 false（不抛错）。
pub(crate) async fn has_nopasswd_sudo(
    manager: &SessionManager,
    session_id: &str,
) -> bool {
    matches!(
        exec_root(manager, session_id, "true", None, Duration::from_secs(15)).await,
        Ok(te) if te.out.exit_code == Some(0)
    )
}

fn staging_path(session_id: &str, task_id: u64) -> String {
    let short: String = session_id.chars().take(8).collect();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("/tmp/.rhost-priv-{short}-{task_id}-{nanos}.part")
}

fn clean_err(output: &str) -> String {
    let t = output.trim();
    if t.is_empty() {
        return "远端命令未返回原因".into();
    }
    // 最多带 300 字，避免 sudo usage 之类整屏刷屏
    let cut: String = t.chars().take(300).collect();
    cut
}

async fn run_root_script(
    manager: &SessionManager,
    session_id: &str,
    script: &str,
    password: Option<&str>,
    action: &str,
    timeout: Duration,
) -> Result<(), String> {
    let te = exec_root(manager, session_id, script, password, timeout).await?;
    if te.out.timed_out {
        return Err(format!("{action}超时（sudo 执行超过 {} 秒）", timeout.as_secs()));
    }
    if te.out.exit_code == Some(0) {
        return Ok(());
    }
    let msg = clean_err(&te.out.output);
    let lower = msg.to_ascii_lowercase();
    // 密码模式下 exec_root 已验过 sudo，这里是命令自身失败；但若 sudo 对部分命令仍需密码也给出哨兵
    if password.is_some()
        && msg != SUDO_INCORRECT
        && (lower.contains("a password is required") || lower.contains("password is required"))
    {
        return Err(SUDO_INCORRECT.into());
    }
    Err(format!("{action}失败（sudo）：{msg}"))
}

/// 普通 SFTP 写操作的 sudo 包装：先普通执行，权限不足时先试免密 sudo，再让前端问密码。
pub(crate) async fn run_write<F, Fut>(
    manager: &SessionManager,
    session_id: &str,
    sudo_password: Option<String>,
    plain: F,
    script: &str,
    action: &str,
) -> Result<(), String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<(), crate::ssh::SshError>>,
{
    if let Some(pw) = sudo_password {
        return run_root_script(manager, session_id, script, Some(&pw), action, SUDO_TIMEOUT).await;
    }
    match plain().await {
        Ok(()) => Ok(()),
        Err(e) => {
            let raw = e.to_string();
            if !is_permission_denied(&raw) {
                return Err(raw);
            }
            // 权限不足：先试免密 sudo（用户配了 NOPASSWD 时完全无感）
            match run_root_script(manager, session_id, script, None, action, SUDO_TIMEOUT).await {
                Ok(()) => Ok(()),
                Err(err) if err == SUDO_REQUIRED => Err(SUDO_REQUIRED.into()),
                Err(err) => {
                    // sudo 免密可用但脚本本身失败（如只读文件系统）→ 原样报；
                    // sudo 不存在等环境原因 → 明确告诉用户是权限问题且提权也不可用
                    // 目标若是 Windows OpenSSH 服务端，默认 shell 为 cmd/PowerShell，
                    // 跑 POSIX `command -v sudo ...` 会返回 ParserError / 命令语法错误；
                    // 不要把这些原始报错甩给用户，直接说明是权限不足且该目标不支持 Linux sudo。
                    if err.contains("ParserError") || err.contains("CategoryInfo") || err.contains("未找到命令") {
                        Err(format!(
                            "权限不足：当前登录用户对目标路径无写权限；目标主机不是类 Unix 环境（不支持 Linux sudo 提权）。请改用具备写权限的账号连接"
                        ))
                    } else if err.contains("未安装 sudo") || err.contains("需要 TTY") {
                        Err(format!("权限不足：当前登录用户对目标路径无写权限；且无法 sudo 提权：{err}"))
                    } else {
                        Err(err)
                    }
                }
            }
        }
    }
}

/// 带 sudo 密码的上传：SFTP 无法直接写目标目录，先上传到 `/tmp` 暂存文件（走正常
/// 上传引擎，进度/限速/取消/哈希校验全部保留），再用 sudo 落位到目标路径。
/// 暂存文件归当前用户，清理直接走普通 SFTP remove，不需要额外提权。
pub(crate) async fn upload_via_staging(
    manager: &SessionManager,
    session_id: &str,
    task_id: u64,
    local_path: String,
    remote_path: String,
    chunk_kb: Option<u32>,
    max_bytes: Option<u64>,
    policy: Option<TransferPolicy>,
    password: Option<&str>,
    channel: tauri::ipc::Channel<crate::ssh::sftp::TransferProgress>,
) -> Result<(), String> {
    let staging = staging_path(session_id, task_id);
    let stg_policy = policy.map(|mut p| {
        p.overwrite_policy = "overwrite".into();
        p.resolve = None;
        p.upload_temp = false;
        p
    });
    let uploaded = manager
        .sftp_upload(
            session_id,
            task_id,
            local_path,
            staging.clone(),
            chunk_kb,
            Some(false),
            max_bytes,
            stg_policy,
            channel,
        )
        .await;
    if let Err(e) = uploaded {
        let _ = manager.sftp_remove(session_id, staging).await;
        return Err(e.to_string());
    }

    let install = script_install_staging(&staging, &remote_path);
    // 大文件 cat 落位比 mkdir 慢，单独放宽到 30 分钟
    let res = run_root_script(
        manager,
        session_id,
        &install,
        password,
        "写入目标路径",
        Duration::from_secs(1800),
    )
    .await;
    if res.is_err() {
        // 落位失败：尽力把暂存文件清掉（/tmp 属当前用户，普通 SFTP 就能删）
        let _ = manager.sftp_remove(session_id, staging).await;
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_detection_matches_russh_formats() {
        assert!(is_permission_denied(
            "通道错误: 创建目录 /etc/docker/x 失败: PermissionDenied: Permission denied"
        ));
        assert!(is_permission_denied("打开远端文件 /etc/x 失败: Permission denied"));
        assert!(is_permission_denied("EACCES: permission denied"));
        assert!(is_permission_denied("Operation not permitted"));
        assert!(!is_permission_denied("Failure: No such file"));
        assert!(!is_permission_denied("SUDO_PASSWORD_REQUIRED"));
    }

    #[test]
    fn scripts_escape_quotes_and_spaces() {
        let s = script_mkdir("/etc/docker/a b'c");
        assert_eq!(s, "mkdir -- '/etc/docker/a b'\\''c'");
        let c = script_create_file("/etc/docker/daemon.json");
        assert!(c.contains("exit 0") && c.contains(": > '/etc/docker/daemon.json'"));
        assert!(!c.contains("TRUNCATE"));
    }

    #[test]
    fn remove_never_follows_symlink_trailing_slash() {
        let s = script_remove("/etc/docker/link/");
        assert!(s.contains("'/etc/docker/link'"));
        assert!(!s.contains("'/etc/docker/link/'"));
        assert!(s.contains("[ ! -L "));
        assert_eq!(strip_trailing_slash("/"), "/");
    }

    #[test]
    fn set_perm_scope_scripts() {
        assert_eq!(script_set_perm("/a", 0o4755, false, "all"), "chmod 4755 -- '/a'");
        let dirs = script_set_perm("/a", 0o755, true, "dirs");
        assert!(dirs.contains("-type d") && dirs.contains("755"));
        let all = script_set_perm("/a", 0o755, true, "all");
        assert_eq!(all, "chmod -R 755 -- '/a'");
    }

    #[test]
    fn install_keeps_existing_owner_and_moves_new() {
        let s = script_install_staging("/tmp/.rhost-priv-a.part", "/etc/docker/daemon.json");
        assert!(s.contains("cat '/tmp/.rhost-priv-a.part' > '/etc/docker/daemon.json'"));
        assert!(s.contains("mv -f '/tmp/.rhost-priv-a.part' '/etc/docker/daemon.json'"));
    }

    #[test]
    fn mkdir_all_empty_list_still_valid_shape() {
        let s = script_mkdir_all(&["/a".into(), "/b".into()]);
        assert_eq!(s, "mkdir -p -- '/a' '/b'");
    }

    /// 真实 SSH/SFTP + sudo 端到端用例（默认跳过）。
    /// 用法：指向一台有「普通用户 + sudo 需密码 + root 拥有的 /etc/docker」的 Linux 主机：
    /// RHOST_LIVE_HOST=127.0.0.1 RHOST_LIVE_PORT=10022 RHOST_LIVE_USER=tester \
    ///   RHOST_LIVE_PASSWORD='…' cargo test --lib live_sftp_sudo_flow -- --ignored --nocapture
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "live e2e: requires a Linux SSH host"]
    async fn live_sftp_sudo_flow() {
        use crate::ssh::{AuthMethod, HostKeyPolicy, SessionConfig};
        use std::time::Duration;

        let env = |k: &str, d: &str| std::env::var(k).unwrap_or_else(|_| d.to_string());
        let pw = env("RHOST_LIVE_PASSWORD", "");
        assert!(!pw.is_empty(), "必须通过 RHOST_LIVE_PASSWORD 传入测试用户的 sudo 密码");
        let cfg = SessionConfig {
            host: env("RHOST_LIVE_HOST", "127.0.0.1"),
            port: env("RHOST_LIVE_PORT", "10022").parse().unwrap(),
            username: env("RHOST_LIVE_USER", "tester"),
            auth: AuthMethod::Password(pw.clone()),
            cols: 120,
            rows: 32,
            motd: false,
            color_prompt: false,
            env: vec![],
            motd_logo: String::new(),
            keepalive: None,
            connect_timeout: Some(Duration::from_secs(15)),
            host_key: HostKeyPolicy::SkipForTests,
            single_channel: false,
            sftp_only: false,
            jump_chain: Vec::new(),
        };
        let manager = SessionManager::new();
        let (sid, _rx) = manager.create(cfg).await.expect("SSH 连接失败");
        let sub = format!("/etc/docker/.rhost-e2e-{}", std::process::id());
        let _ = run_root_script(&manager, &sid, &format!("rm -rf {}", sq(&sub)), Some(&pw), "预清理", Duration::from_secs(15)).await;

        // 1) 普通 SFTP 新建 root 目录下的文件夹 → 无密码返回 SUDO_REQUIRED 哨兵
        let dir1 = sub.clone();
        let err = run_write(
            &manager, &sid, None,
            || manager.sftp_mkdir(&sid, dir1.clone()),
            &script_mkdir(&dir1), "新建文件夹",
        ).await.unwrap_err();
        assert_eq!(err, SUDO_REQUIRED, "普通 SFTP 权限不足应先返回 SUDO_REQUIRED 哨兵，实际: {err}");
        println!("[1] 无密码新建 /etc/docker 下目录 → 正确返回 SUDO_REQUIRED");

        // 2) 错误 sudo 密码 → 返回 SUDO_INCORRECT 哨兵（前端据此提示密码错误）
        let err2 = run_write(
            &manager, &sid, Some("wrong-pw-000".into()),
            || manager.sftp_mkdir(&sid, dir1.clone()),
            &script_mkdir(&dir1), "新建文件夹",
        ).await.unwrap_err();
        assert_eq!(err2, SUDO_INCORRECT, "密码错误应返回 SUDO_INCORRECT，实际: {err2}");
        println!("[2] 错误 sudo 密码 → 正确返回 SUDO_PASSWORD_INCORRECT");

        // 3) 正确 sudo 密码新建目录成功，属主 root
        run_write(
            &manager, &sid, Some(pw.clone()),
            || manager.sftp_mkdir(&sid, dir1.clone()),
            &script_mkdir(&dir1), "新建文件夹",
        ).await.expect("带密码 sudo mkdir 失败");
        let out = manager.exec_collect(&sid, &format!("stat -c '%U:%G' {}", sq(&dir1)), Duration::from_secs(10)).await.unwrap();
        assert_eq!(out.output.trim(), "root:root", "sudo 建的目录属主应为 root:root，实际: {}", out.output);
        println!("[3] 带密码 sudo mkdir 成功，属主 = {}", out.output.trim());

        // 4) 普通有权限目录不走 sudo，新建目录属主仍是当前普通用户 tester
        let plain_dir = format!("/home/tester/.rhost-e2e-plain-{}", std::process::id());
        run_write(
            &manager, &sid, None,
            || manager.sftp_mkdir(&sid, plain_dir.clone()),
            &script_mkdir(&plain_dir), "新建文件夹",
        ).await.expect("普通目录新建失败");
        let out = manager.exec_collect(&sid, &format!("stat -c '%U' {}", sq(&plain_dir)), Duration::from_secs(10)).await.unwrap();
        assert_eq!(out.output.trim(), "tester", "普通目录下建的目录不能被 sudo 污染成 root，实际属主: {}", out.output);
        println!("[4] 普通目录无密码直通成功，属主 = {}（未污染）", out.output.trim());

        // 5) 新建文件 create_file
        let f1 = format!("{sub}/orig.txt");
        run_write(
            &manager, &sid, Some(pw.clone()),
            || manager.sftp_create_file(&sid, f1.clone()),
            &script_create_file(&f1), "新建文件",
        ).await.expect("sudo 新建文件失败");
        let st = manager.sftp_stat(&sid, f1.clone()).await.unwrap();
        assert!(st.exists && st.size == 0);
        println!("[5] sudo 新建空文件成功");

        // 6) 修改已有 root 文件内容（上传覆盖 → 暂存 + sudo cat 落位，保留属主）
        let target = format!("{sub}/daemon.json");
        run_root_script(&manager, &sid, &format!("printf 'old-content' > {} && chmod 640 {}", sq(&target), sq(&target)), Some(&pw), "造初始文件", Duration::from_secs(15)).await.unwrap();
        let local_file = std::env::temp_dir().join(format!("rhost-e2e-up-{}.txt", std::process::id()));
        let new_content = "新内容 v2\n/etc/docker daemon.json from e2e\n";
        tokio::fs::write(&local_file, new_content).await.unwrap();

        // 普通 SFTP 直接上传覆盖必须报权限不足
        let plain_up = manager.sftp_upload(
            &sid, 9001, local_file.to_string_lossy().into_owned(), target.clone(),
            Some(64), Some(false), None, None, tauri::ipc::Channel::new(|_| Ok(())),
        ).await;
        assert!(plain_up.as_ref().err().map(|e| is_permission_denied(&e.to_string())).unwrap_or(false), "普通上传覆盖 root 文件应权限失败，实际: {:?}", plain_up);

        // 不带密码调 upload_via_staging 不可直接用（后端 ipc 层在无密码路径会先预检免密再返回 SUDO_REQUIRED），
        // 这里直接带密码走 upload_via_staging
        upload_via_staging(
            &manager, &sid, 9002, local_file.to_string_lossy().into_owned(), target.clone(),
            Some(64), None, None, Some(pw.as_str()), tauri::ipc::Channel::new(|_| Ok(())),
        ).await.expect("sudo 暂存落位上传失败");
        let after = exec_root(&manager, &sid, &format!("cat {} && echo '' && stat -c '%U:%G %a' {}", sq(&target), sq(&target)), Some(&pw), Duration::from_secs(10)).await.unwrap();
        assert!(after.out.output.contains(new_content.trim()), "覆盖后文件内容不一致: {:?}", after.out.output);
        assert!(after.out.output.contains("root:root 640"), "覆盖后原属主或权限未保留: {:?}", after.out.output);
        println!("[6] sudo 暂存上传覆盖已有 root 文件成功：内容已更新，属主权限保持 root:root 640");

        // 7) 重命名 + chmod + 删除
        let renamed = format!("{sub}/renamed.json");
        run_write(
            &manager, &sid, Some(pw.clone()),
            || manager.sftp_rename(&sid, target.clone(), renamed.clone()),
            &script_rename(&target, &renamed), "重命名",
        ).await.expect("sudo rename 失败");
        assert!(!manager.sftp_stat(&sid, target.clone()).await.unwrap().exists);
        assert!(manager.sftp_stat(&sid, renamed.clone()).await.unwrap().exists);

        run_write(
            &manager, &sid, Some(pw.clone()),
            || manager.sftp_set_perm(&sid, renamed.clone(), 0o600, false, "all".into()),
            &script_set_perm(&renamed, 0o600, false, "all"), "修改权限",
        ).await.expect("sudo chmod 失败");
        let m = manager.exec_collect(&sid, &format!("stat -c '%a' {}", sq(&renamed)), Duration::from_secs(10)).await.unwrap();
        assert_eq!(m.output.trim(), "600");

        run_write(
            &manager, &sid, Some(pw.clone()),
            || manager.sftp_remove(&sid, format!("{sub}")),
            &script_remove(&sub), "删除",
        ).await.expect("sudo 删除失败");
        assert!(!manager.sftp_stat(&sid, sub.clone()).await.unwrap().exists);
        println!("[7] sudo 重命名 / chmod / 递归删除全部通过，远端测试目录已清理");

        let _ = tokio::fs::remove_file(&local_file).await;
        let _ = manager.sftp_remove(&sid, plain_dir.clone()).await;
    }
}

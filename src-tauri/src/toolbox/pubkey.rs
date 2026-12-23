//! 公钥下发：把本地公钥追加到远端用户 `~/.ssh/authorized_keys`。
//!
//! 公钥文本先经过严格校验（算法白名单、base64 字符集、单行、长度上限），
//! 再由后端按字段重建脚本，前端原文绝不直接拼进 shell。目标用户必须是
//! POSIX 风格用户名，home 目录通过 `getent passwd` / `/etc/passwd` 解析。
//!
//! 写入当前登录用户不需要提权；写入其他用户时非 root 会返回
//! [`SUDO_REQUIRED`] 交给前端弹窗，以 root 登录则直接写入并修正属主。

use base64::Engine;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::ssh::session::ExecOutput;

use super::{sq, SUDO_REQUIRED};

/// 支持的公钥算法（与 OpenSSH `authorized_keys` 常用类型一致）
const KEY_TYPES: [&str; 7] = [
    "ssh-ed25519",
    "ssh-rsa",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "ecdsa-sha2-nistp521",
    "sk-ssh-ed25519@openssh.com",
    "sk-ecdsa-sha2-nistp256@openssh.com",
];

/// authorized_keys 单行上限；正常密钥远小于此值（RSA 4096 约 700 字符）
const MAX_KEY_LEN: usize = 8192;

/// 校验并规范化公钥，返回（整行, 算法, base64 主体）。
pub(super) fn normalize_key(input: &str) -> Result<(String, String, String), String> {
    let text = input.trim();
    if text.is_empty() {
        return Err("公钥内容为空".into());
    }
    if text.len() > MAX_KEY_LEN {
        return Err("公钥内容过长".into());
    }
    if text.contains(['\n', '\r', '\0']) {
        return Err("公钥必须是单行文本".into());
    }
    let parts: Vec<&str> = text.split_whitespace().collect();
    if parts.len() < 2 {
        return Err("公钥格式不合法（应形如 ssh-ed25519 AAAA...）".into());
    }
    let key_type = parts[0];
    if !KEY_TYPES.contains(&key_type) {
        return Err(format!("不支持的密钥类型：{key_type}"));
    }
    let body = parts[1];
    if body.len() < 16
        || !body
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
        || body.starts_with('=')
    {
        return Err("公钥 base64 内容不合法".into());
    }
    let comment = parts[2..].join(" ");
    if comment.chars().any(|c| c.is_control()) {
        return Err("公钥注释包含不可见控制字符".into());
    }
    let line = if comment.is_empty() {
        format!("{key_type} {body}")
    } else {
        format!("{key_type} {body} {comment}")
    };
    Ok((line, key_type.to_string(), body.to_string()))
}

/// 目标用户名校验：POSIX 风格，禁止前导 `-` 与 shell 特殊字符。
pub(super) fn validate_user(input: &str) -> Result<String, String> {
    let user = input.trim();
    if user.is_empty() {
        return Err("请填写目标用户".into());
    }
    if user.len() > 32 {
        return Err("目标用户名过长".into());
    }
    let mut chars = user.chars();
    let first = chars.next().unwrap();
    if !(first.is_ascii_alphabetic() || first == '_') {
        return Err("目标用户不合法（应以字母或下划线开头）".into());
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')) {
        return Err("目标用户不合法（仅支持字母、数字、下划线、连字符和点）".into());
    }
    Ok(user.to_string())
}

/// 生成远端写入脚本。脚本自行判断是否需要提权：
/// - 当前 root：直接写入并修正目标用户属主；
/// - 非 root 且目标用户不是自己：输出 [`SUDO_REQUIRED`]，由前端问密码后重试。
pub(super) fn build_script(user: &str, key_type: &str, body: &str, line: &str) -> String {
    format!(
        r#"u={u}
kt={kt}
kb={kb}
kl={kl}
home=$(getent passwd "$u" 2>/dev/null | cut -d: -f6)
if [ -z "$home" ]; then
  home=$(awk -F: -v u="$u" '$1==u {{print $6}}' /etc/passwd 2>/dev/null)
fi
if [ -z "$home" ] || [ "$home" = "/" ] || [ ! -d "$home" ]; then
  echo 'PUBKEY_USER_NOT_FOUND' >&2
  exit 3
fi
if [ "$(id -u)" != "0" ] && [ "$(id -un 2>/dev/null)" != "$u" ]; then
  echo '{sentinel}'
  exit 9
fi
ssh_dir="$home/.ssh"
ak="$ssh_dir/authorized_keys"
mkdir -p "$ssh_dir" 2>/dev/null || {{ echo 'PUBKEY_PERMISSION_DENIED' >&2; exit 4; }}
chmod 700 "$ssh_dir" 2>/dev/null
if [ -f "$ak" ] && awk -v kt="$kt" -v kb="$kb" '($1==kt && $2==kb) {{found=1}} END {{exit !found}}' "$ak"; then
  echo "PUBKEY_EXISTS $ak"
  exit 0
fi
if [ -f "$ak" ]; then
  if [ -s "$ak" ] && [ "$(tail -c 1 "$ak" | od -An -tx1 | tr -d ' \n')" != "0a" ]; then
    printf '\n' >> "$ak" 2>/dev/null || {{ echo 'PUBKEY_PERMISSION_DENIED' >&2; exit 4; }}
  fi
else
  : > "$ak" 2>/dev/null || {{ echo 'PUBKEY_PERMISSION_DENIED' >&2; exit 4; }}
fi
printf '%s\n' "$kl" >> "$ak" 2>/dev/null || {{ echo 'PUBKEY_PERMISSION_DENIED' >&2; exit 4; }}
chmod 600 "$ak" 2>/dev/null
if [ "$(id -u)" = "0" ] && [ "$u" != "root" ]; then
  group=$(getent passwd "$u" 2>/dev/null | cut -d: -f4)
  if [ -z "$group" ]; then
    group=$(awk -F: -v u="$u" '$1==u {{print $4}}' /etc/passwd 2>/dev/null)
  fi
  if [ -n "$group" ]; then
    chown -R "$u:$group" "$ssh_dir" 2>/dev/null || chown -R "$u" "$ssh_dir" 2>/dev/null || true
  else
    chown -R "$u" "$ssh_dir" 2>/dev/null || true
  fi
fi
command -v restorecon >/dev/null 2>&1 && restorecon -R "$ssh_dir" >/dev/null 2>&1 || true
echo "PUBKEY_ADDED $ak"
"#,
        u = sq(user),
        kt = sq(key_type),
        kb = sq(body),
        kl = sq(line),
        sentinel = SUDO_REQUIRED,
    )
}

/// 生成读取 `authorized_keys` 的脚本。与写入脚本共用同一套用户解析与提权判断：
/// - 用户不存在 → `PUBKEY_USER_NOT_FOUND`；
/// - 当前非 root 且目标用户不是自己 → [`SUDO_REQUIRED`]（前端提权后重试）；
/// - 文件不存在 → `PUBKEY_FILE_MISSING <path>`；
/// - 存在 → `PUBKEY_FILE <path>` 后逐行 `PUBKEY_LINE <原文>`（不解析、不改写）。
pub(super) fn build_list_script(user: &str) -> String {
    format!(
        r#"u={u}
home=$(getent passwd "$u" 2>/dev/null | cut -d: -f6)
if [ -z "$home" ]; then
  home=$(awk -F: -v u="$u" '$1==u {{print $6}}' /etc/passwd 2>/dev/null)
fi
if [ -z "$home" ] || [ "$home" = "/" ] || [ ! -d "$home" ]; then
  echo 'PUBKEY_USER_NOT_FOUND' >&2
  exit 3
fi
if [ "$(id -u)" != "0" ] && [ "$(id -un 2>/dev/null)" != "$u" ]; then
  echo '{sentinel}'
  exit 9
fi
ak="$home/.ssh/authorized_keys"
if [ ! -e "$ak" ]; then
  echo "PUBKEY_FILE_MISSING $ak"
  exit 0
fi
if [ ! -r "$ak" ]; then
  echo 'PUBKEY_PERMISSION_DENIED' >&2
  exit 4
fi
echo "PUBKEY_FILE $ak"
while IFS= read -r line || [ -n "$line" ]; do
  printf 'PUBKEY_LINE %s\n' "$line"
done < "$ak"
"#,
        u = sq(user),
        sentinel = SUDO_REQUIRED,
    )
}

/// 校验待删除的公钥行：必须能按 `authorized_keys` 单行解析成功，
/// 拒绝任意文本，返回去首尾空白后的原始行，供脚本精确匹配。
pub(super) fn normalize_remove_line(input: &str) -> Result<String, String> {
    if input.len() > MAX_KEY_LEN {
        return Err("公钥内容过长".into());
    }
    let text = input.trim();
    if text.contains(['\n', '\r', '\0']) {
        return Err("公钥必须是单行文本".into());
    }
    parse_authorized_line(text)
        .map(|e| e.raw)
        .ok_or_else(|| "待删除的公钥行格式不合法".to_string())
}

/// 生成从 `authorized_keys` 精确删除指定一行的脚本（不改动其他行）。
/// 匹配时忽略行首尾空白（与列表读取的 trim 口径一致），比较整行文本而非仅密钥主体，
/// 因此带不同选项/注释的同密钥行互不影响。用户解析与提权判断与写入脚本一致。
pub(super) fn build_remove_script(user: &str, line: &str) -> String {
    format!(
        r#"u={u}
kl={kl}
home=$(getent passwd "$u" 2>/dev/null | cut -d: -f6)
if [ -z "$home" ]; then
  home=$(awk -F: -v u="$u" '$1==u {{print $6}}' /etc/passwd 2>/dev/null)
fi
if [ -z "$home" ] || [ "$home" = "/" ] || [ ! -d "$home" ]; then
  echo 'PUBKEY_USER_NOT_FOUND' >&2
  exit 3
fi
if [ "$(id -u)" != "0" ] && [ "$(id -un 2>/dev/null)" != "$u" ]; then
  echo '{sentinel}'
  exit 9
fi
ak="$home/.ssh/authorized_keys"
if [ ! -e "$ak" ]; then
  echo "PUBKEY_FILE_MISSING $ak"
  exit 0
fi
tmp="$ak.rhost-tmp.$$"
KL="$kl" awk '
function trim(s) {{ sub(/^[ \t\r]+/, "", s); sub(/[ \t\r]+$/, "", s); return s }}
{{ if (trim($0) == ENVIRON["KL"]) {{ removed++; next }} print }}
END {{ if (removed > 0) exit 0; exit 10 }}
' "$ak" > "$tmp" 2>/dev/null
rc=$?
if [ "$rc" = "10" ]; then rm -f "$tmp"; echo "PUBKEY_NOT_FOUND $ak"; exit 0; fi
if [ "$rc" != "0" ]; then rm -f "$tmp"; echo 'PUBKEY_PERMISSION_DENIED' >&2; exit 4; fi
if [ -L "$ak" ]; then
  cat "$tmp" > "$ak" 2>/dev/null || {{ rm -f "$tmp"; echo 'PUBKEY_PERMISSION_DENIED' >&2; exit 4; }}
  rm -f "$tmp"
else
  chmod 600 "$tmp" 2>/dev/null
  if [ "$(id -u)" = "0" ] && [ "$u" != "root" ]; then
    group=$(getent passwd "$u" 2>/dev/null | cut -d: -f4)
    if [ -z "$group" ]; then
      group=$(awk -F: -v u="$u" '$1==u {{print $4}}' /etc/passwd 2>/dev/null)
    fi
    if [ -n "$group" ]; then
      chown "$u:$group" "$tmp" 2>/dev/null || chown "$u" "$tmp" 2>/dev/null || true
    else
      chown "$u" "$tmp" 2>/dev/null || true
    fi
  fi
  mv -f "$tmp" "$ak" 2>/dev/null || {{ rm -f "$tmp"; echo 'PUBKEY_PERMISSION_DENIED' >&2; exit 4; }}
fi
command -v restorecon >/dev/null 2>&1 && restorecon "$ak" >/dev/null 2>&1 || true
echo "PUBKEY_REMOVED $ak"
"#,
        u = sq(user),
        kl = sq(line),
        sentinel = SUDO_REQUIRED,
    )
}

/// 删除结果
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PubkeyRemove {
    /// `authorized_keys` 的绝对路径
    pub path: String,
    /// false 表示目标行已不存在（可能已被其他会话删除），未做改动
    pub removed: bool,
}

/// 解析删除脚本输出
pub(super) fn remove_result(out: &ExecOutput) -> Result<PubkeyRemove, String> {
    if out.output.contains(SUDO_REQUIRED) {
        return Err(SUDO_REQUIRED.into());
    }
    if out.timed_out {
        return Err("删除公钥超时，请稍后重试".into());
    }
    if let Some(path) = out
        .output
        .lines()
        .find_map(|l| l.trim().strip_prefix("PUBKEY_REMOVED "))
    {
        return Ok(PubkeyRemove {
            path: path.trim().to_string(),
            removed: true,
        });
    }
    if let Some(path) = out
        .output
        .lines()
        .find_map(|l| l.trim().strip_prefix("PUBKEY_NOT_FOUND "))
    {
        return Ok(PubkeyRemove {
            path: path.trim().to_string(),
            removed: false,
        });
    }
    if let Some(path) = out
        .output
        .lines()
        .find_map(|l| l.trim().strip_prefix("PUBKEY_FILE_MISSING "))
    {
        return Ok(PubkeyRemove {
            path: path.trim().to_string(),
            removed: false,
        });
    }
    if out.output.contains("PUBKEY_USER_NOT_FOUND") {
        return Err("远端不存在该用户或无法解析其 home 目录".into());
    }
    if out.output.contains("PUBKEY_PERMISSION_DENIED") {
        return Err("没有权限修改目标用户的 authorized_keys".into());
    }
    let detail = out.output.trim();
    if detail.is_empty() {
        Err(format!(
            "删除公钥失败（退出码 {:?}）",
            out.exit_code.unwrap_or(-1)
        ))
    } else {
        Err(format!("删除公钥失败：{detail}"))
    }
}

/// `authorized_keys` 中的一条公钥
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PubkeyEntry {
    /// 密钥算法（如 ssh-ed25519 / ssh-rsa）
    pub key_type: String,
    /// OpenSSH 风格 SHA256 指纹（`SHA256:...`）；base64 主体无法解码时为空串
    pub fingerprint: String,
    /// 注释（通常是 user@host）
    pub comment: String,
    /// 密钥前的选项（如 command=、from=、no-port-forwarding），没有则为空
    pub options: String,
    /// 规范化后的「算法 base64」主体（不含选项与注释）
    pub key: String,
    /// 行以 # 开头（被注释禁用/停用）但仍能识别出公钥
    pub disabled: bool,
    /// 原始行（去首尾空白），供复制
    pub raw: String,
}

/// 读取结果
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PubkeyList {
    /// `authorized_keys` 的绝对路径
    pub path: String,
    /// false 表示文件尚不存在（该用户还没有公钥）
    pub exists: bool,
    /// 文件中的公钥条目（注释行、空行、无法识别的行跳过）
    pub entries: Vec<PubkeyEntry>,
}

/// 判断 token 是否像公钥算法名（兼容证书类型：`ssh-*-cert-v01@openssh.com`）
fn looks_like_key_type(tok: &str) -> bool {
    (tok.starts_with("ssh-")
        || tok.starts_with("ecdsa-sha2-")
        || tok.starts_with("sk-ssh-")
        || tok.starts_with("sk-ecdsa-"))
        && tok.len() <= 64
        && !tok.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// 计算 OpenSSH SHA256 指纹：对 base64 解码后的公钥 blob 做 SHA-256 再无填充 base64
fn fingerprint_of(body: &str) -> String {
    match base64::engine::general_purpose::STANDARD.decode(body) {
        Ok(blob) => {
            let digest = Sha256::digest(&blob);
            format!(
                "SHA256:{}",
                base64::engine::general_purpose::STANDARD_NO_PAD.encode(digest)
            )
        }
        Err(_) => String::new(),
    }
}

/// 解析单行 `authorized_keys`；空行、纯注释与无法识别的行返回 None。
/// 支持选项前缀（`from="..." ssh-ed25519 ...`）与被 # 注释掉的禁用公钥。
pub(super) fn parse_authorized_line(input: &str) -> Option<PubkeyEntry> {
    let raw = input.trim();
    if raw.is_empty() {
        return None;
    }
    let (disabled, body_text) = if let Some(rest) = raw.strip_prefix('#') {
        (true, rest.trim_start_matches('#').trim())
    } else {
        (false, raw)
    };
    if body_text.is_empty() {
        return None;
    }
    let parts: Vec<&str> = body_text.split_whitespace().collect();
    let idx = parts
        .iter()
        .position(|t| looks_like_key_type(t))?;
    let body = *parts.get(idx + 1)?;
    if body.len() < 16
        || body.starts_with('=')
        || !body
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
    {
        return None;
    }
    let key_type = parts[idx].to_string();
    let comment = parts[idx + 2..].join(" ");
    let options = parts[..idx].join(" ");
    Some(PubkeyEntry {
        key: format!("{key_type} {body}"),
        fingerprint: fingerprint_of(body),
        key_type,
        comment,
        options,
        disabled,
        raw: raw.to_string(),
    })
}

/// 解析读取脚本输出
pub(super) fn list_result(out: &ExecOutput) -> Result<PubkeyList, String> {
    if out.output.contains(SUDO_REQUIRED) {
        return Err(SUDO_REQUIRED.into());
    }
    if out.timed_out {
        return Err("读取公钥超时，请稍后重试".into());
    }
    if out.output.contains("PUBKEY_USER_NOT_FOUND") {
        return Err("远端不存在该用户或无法解析其 home 目录".into());
    }
    if out.output.contains("PUBKEY_PERMISSION_DENIED") {
        return Err("没有权限读取目标用户的 authorized_keys".into());
    }
    let mut path: Option<String> = None;
    let mut missing = false;
    let mut entries = Vec::new();
    for line in out.output.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(p) = line.strip_prefix("PUBKEY_FILE ") {
            path = Some(p.trim().to_string());
        } else if let Some(p) = line.strip_prefix("PUBKEY_FILE_MISSING ") {
            missing = true;
            path = Some(p.trim().to_string());
        } else if let Some(item) = line.strip_prefix("PUBKEY_LINE ") {
            if let Some(entry) = parse_authorized_line(item) {
                entries.push(entry);
            }
        }
    }
    let Some(path) = path else {
        let detail = out.output.trim();
        return Err(if detail.is_empty() {
            format!(
                "读取公钥失败（退出码 {:?}）",
                out.exit_code.unwrap_or(-1)
            )
        } else {
            format!("读取公钥失败：{detail}")
        });
    };
    Ok(PubkeyList {
        path,
        exists: !missing,
        entries,
    })
}

/// 写入结果
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PubkeyDeploy {
    /// 实际写入的 authorized_keys 绝对路径
    pub path: String,
    /// false 表示该公钥已存在，未重复追加
    pub added: bool,
}

/// 解析脚本输出；失败信息对用户可读，且不会带出公钥内容。
pub(super) fn deploy_result(out: &ExecOutput) -> Result<PubkeyDeploy, String> {
    if out.output.contains(SUDO_REQUIRED) {
        return Err(SUDO_REQUIRED.into());
    }
    if out.timed_out {
        return Err("写入公钥超时，请稍后重试".into());
    }
    if let Some(path) = out
        .output
        .lines()
        .find_map(|l| l.trim().strip_prefix("PUBKEY_ADDED "))
    {
        return Ok(PubkeyDeploy {
            path: path.trim().to_string(),
            added: true,
        });
    }
    if let Some(path) = out
        .output
        .lines()
        .find_map(|l| l.trim().strip_prefix("PUBKEY_EXISTS "))
    {
        return Ok(PubkeyDeploy {
            path: path.trim().to_string(),
            added: false,
        });
    }
    if out.output.contains("PUBKEY_USER_NOT_FOUND") {
        return Err("远端不存在该用户或无法解析其 home 目录".into());
    }
    if out.output.contains("PUBKEY_PERMISSION_DENIED") {
        return Err("没有权限写入目标用户的 .ssh 目录".into());
    }
    let detail = out.output.trim();
    if detail.is_empty() {
        Err(format!(
            "写入公钥失败（退出码 {:?}）",
            out.exit_code.unwrap_or(-1)
        ))
    } else {
        Err(format!("写入公钥失败：{detail}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(text: &str, exit: i32) -> ExecOutput {
        ExecOutput {
            output: text.to_string(),
            exit_code: Some(exit),
            timed_out: false,
        }
    }

    #[test]
    fn normalizes_key_with_comment() {
        let (line, kt, body) =
            normalize_key("  ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILkQ alice@host \n").unwrap();
        assert_eq!(kt, "ssh-ed25519");
        assert_eq!(body, "AAAAC3NzaC1lZDI1NTE5AAAAILkQ");
        assert_eq!(line, "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILkQ alice@host");
    }

    #[test]
    fn normalizes_key_without_comment() {
        let (line, _, _) =
            normalize_key("ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQ").unwrap();
        assert_eq!(line, "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQ");
    }

    #[test]
    fn rejects_bad_keys() {
        assert!(normalize_key("").is_err());
        assert!(normalize_key("ssh-ed25519").is_err());
        assert!(normalize_key("ssh-dss AAAAB3NzaC1kc3M").is_err());
        assert!(normalize_key("ssh-ed25519 not_base64!!").is_err());
        assert!(normalize_key("ssh-ed25519 AAAAAAAA\nssh-rsa BBBB").is_err());
        assert!(normalize_key(&format!("ssh-ed25519 {}", "A".repeat(MAX_KEY_LEN))).is_err());
    }

    #[test]
    fn validates_users() {
        assert_eq!(validate_user("root").unwrap(), "root");
        assert_eq!(validate_user("deploy").unwrap(), "deploy");
        assert_eq!(validate_user("_svc-1.x").unwrap(), "_svc-1.x");
        assert!(validate_user("").is_err());
        assert!(validate_user("-root").is_err());
        assert!(validate_user("a b").is_err());
        assert!(validate_user("a;rm").is_err());
        assert!(validate_user("1abc").is_err());
    }

    #[test]
    fn script_quotes_user_and_key() {
        let s = build_script("o'brien", "ssh-ed25519", "AAAA", "ssh-ed25519 AAAA o'b");
        assert!(s.contains("u='o'\\''brien'"));
        assert!(s.contains("kl='ssh-ed25519 AAAA o'\\''b'"));
        assert!(s.contains(SUDO_REQUIRED));
    }

    #[test]
    fn parses_added_and_exists() {
        let r = deploy_result(&out("PUBKEY_ADDED /home/alice/.ssh/authorized_keys\n", 0)).unwrap();
        assert!(r.added);
        assert_eq!(r.path, "/home/alice/.ssh/authorized_keys");

        let r = deploy_result(&out("PUBKEY_EXISTS /root/.ssh/authorized_keys\n", 0)).unwrap();
        assert!(!r.added);
        assert_eq!(r.path, "/root/.ssh/authorized_keys");
    }

    #[test]
    fn maps_errors() {
        assert_eq!(
            deploy_result(&out(SUDO_REQUIRED, 9)).unwrap_err(),
            SUDO_REQUIRED
        );
        assert!(deploy_result(&out("PUBKEY_USER_NOT_FOUND", 3))
            .unwrap_err()
            .contains("不存在该用户"));
        assert!(deploy_result(&out("PUBKEY_PERMISSION_DENIED", 4))
            .unwrap_err()
            .contains("没有权限"));
        let timeout = ExecOutput {
            output: String::new(),
            exit_code: None,
            timed_out: true,
        };
        assert!(deploy_result(&timeout).unwrap_err().contains("超时"));
    }

    #[test]
    fn parses_authorized_keys_entries() {
        let e = parse_authorized_line(
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILkQ alice@host",
        )
        .unwrap();
        assert_eq!(e.key_type, "ssh-ed25519");
        assert_eq!(e.comment, "alice@host");
        assert_eq!(e.options, "");
        assert!(!e.disabled);
        assert!(e.fingerprint.starts_with("SHA256:"));

        let opts = parse_authorized_line(
            "from=\"10.0.0.0/8\",no-pty ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQ ops",
        )
        .unwrap();
        assert_eq!(opts.key_type, "ssh-rsa");
        assert_eq!(opts.options, "from=\"10.0.0.0/8\",no-pty");
        assert_eq!(opts.comment, "ops");

        let disabled = parse_authorized_line(
            "# ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILkQ old@host",
        )
        .unwrap();
        assert!(disabled.disabled);
        assert_eq!(disabled.comment, "old@host");

        assert!(parse_authorized_line("").is_none());
        assert!(parse_authorized_line("# just a comment").is_none());
        assert!(parse_authorized_line("garbage line").is_none());
    }

    #[test]
    fn list_result_handles_missing_and_entries() {
        let missing = list_result(&out(
            "PUBKEY_FILE_MISSING /home/alice/.ssh/authorized_keys\n",
            0,
        ))
        .unwrap();
        assert!(!missing.exists);
        assert!(missing.entries.is_empty());
        assert_eq!(missing.path, "/home/alice/.ssh/authorized_keys");

        let got = list_result(&out(
            "PUBKEY_FILE /root/.ssh/authorized_keys\n\
             PUBKEY_LINE ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILkQ a@b\n\
             PUBKEY_LINE \n\
             PUBKEY_LINE # comment\n",
            0,
        ))
        .unwrap();
        assert!(got.exists);
        assert_eq!(got.entries.len(), 1);
        assert_eq!(got.entries[0].comment, "a@b");

        assert_eq!(
            list_result(&out(SUDO_REQUIRED, 9)).unwrap_err(),
            SUDO_REQUIRED
        );
        assert!(list_result(&out("PUBKEY_USER_NOT_FOUND", 3))
            .unwrap_err()
            .contains("不存在该用户"));
    }

    #[test]
    fn list_script_quotes_user() {
        let s = build_list_script("o'brien");
        assert!(s.contains("u='o'\\''brien'"));
        assert!(s.contains("PUBKEY_LINE"));
        assert!(s.contains(SUDO_REQUIRED));
    }

    #[test]
    fn normalizes_remove_line() {
        let line = normalize_remove_line(
            "  ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILkQ alice@host \n",
        )
        .unwrap();
        assert_eq!(line, "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILkQ alice@host");
        // 禁用行（# 注释）也允许删除
        let disabled = normalize_remove_line(
            "# ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILkQ old@host",
        )
        .unwrap();
        assert!(disabled.starts_with('#'));
        // 非法 / 多行 / 非公钥行一律拒绝
        assert!(normalize_remove_line("").is_err());
        assert!(normalize_remove_line("garbage line").is_err());
        assert!(normalize_remove_line(
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAILkQ a\nssh-rsa BBBB"
        )
        .is_err());
    }

    #[test]
    fn remove_script_quotes_user_and_line() {
        let s = build_remove_script("o'brien", "ssh-ed25519 AAAA o'b");
        assert!(s.contains("u='o'\\''brien'"));
        assert!(s.contains("kl='ssh-ed25519 AAAA o'\\''b'"));
        assert!(s.contains("ENVIRON[\"KL\"]"));
        assert!(s.contains("PUBKEY_REMOVED"));
        assert!(s.contains(SUDO_REQUIRED));
    }

    #[test]
    fn remove_result_handles_removed_and_missing() {
        let r = remove_result(&out("PUBKEY_REMOVED /home/alice/.ssh/authorized_keys\n", 0))
            .unwrap();
        assert!(r.removed);
        assert_eq!(r.path, "/home/alice/.ssh/authorized_keys");

        let r = remove_result(&out("PUBKEY_NOT_FOUND /root/.ssh/authorized_keys\n", 0))
            .unwrap();
        assert!(!r.removed);
        assert_eq!(r.path, "/root/.ssh/authorized_keys");

        let r = remove_result(&out(
            "PUBKEY_FILE_MISSING /home/alice/.ssh/authorized_keys\n",
            0,
        ))
        .unwrap();
        assert!(!r.removed);

        assert_eq!(
            remove_result(&out(SUDO_REQUIRED, 9)).unwrap_err(),
            SUDO_REQUIRED
        );
        assert!(remove_result(&out("PUBKEY_USER_NOT_FOUND", 3))
            .unwrap_err()
            .contains("不存在该用户"));
        assert!(remove_result(&out("PUBKEY_PERMISSION_DENIED", 4))
            .unwrap_err()
            .contains("没有权限"));
        assert!(remove_result(&out("", 1)).unwrap_err().contains("删除公钥失败"));
    }
}

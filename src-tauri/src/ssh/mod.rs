//! SSH 模块：纯 tokio 异步实现，不依赖 tauri。
//!
//! 分层职责：
//! - [`frame`]：自定义二进制帧编解码（1 字节类型 + 4 字节大端长度 + payload）
//! - [`session`]：russh 连接、密码认证、PTY 读写、小包合并
//! - [`manager`]：会话池（Arc<RwLock<HashMap>> + CancellationToken 生命周期管理）

use std::path::PathBuf;
use std::time::Duration;

pub mod frame;
pub mod manager;
pub mod relay;
pub mod session;
pub mod sftp;
pub(crate) mod sftp_admin;
pub mod tunnel;

pub use manager::SessionManager;
pub use session::ExecOutput;

/// 认证方式：一键连接仅支持密码与公钥两种，其余（agent/OTP）暂不支持
#[derive(Debug, Clone)]
pub enum AuthMethod {
    /// 密码认证
    Password(String),
    /// 公钥认证：私钥路径（允许 ~ 前缀）+ 私钥口令（无口令为空串）
    Key { path: String, passphrase: String },
}

/// 跳板链上的一跳：按连接顺序，第 0 跳是第一个连接的跳板机（最外层）。
///
/// 每一跳自带凭据与主机密钥策略：跳板机与目标机往往用不同账号、
/// 不同私钥，主机密钥也必须各自独立校验（只校验目标机等于没校验跳板）。
#[derive(Debug, Clone)]
pub struct JumpSpec {
    /// 跳板机地址
    pub host: String,
    /// 跳板机端口
    pub port: u16,
    /// 跳板机账号
    pub username: String,
    /// 跳板机认证方式
    pub auth: AuthMethod,
    /// 跳板机的主机密钥校验策略（与目标机各自独立）
    pub host_key: HostKeyPolicy,
    /// shell 中继：跳板机只给 shell 时，用终端字节流中继到下一跳
    pub via_shell: bool,
    /// 中继前在跳板机上敲入的命令（如切换账号），一行
    pub relay_prelude: String,
    /// 中继程序：把标准输入输出接到下一跳，默认 `nc %h %p`
    pub relay_command: String,
}

/// 建立一条 SSH PTY 会话所需的连接参数
#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: AuthMethod,
    /// PTY 初始列数（终端宽度）
    pub cols: u32,
    /// PTY 初始行数（终端高度）
    pub rows: u32,
    /// 连接成功后是否绘制 MOTD 服务器状态面板（本地采集服务器状态并注入终端）。
    /// 开启时同时抑制 sshd 原生 MOTD 与 Last Login（以 exec 路径启动登录 shell，
    /// sshd 在该路径通常不打印原生横幅），避免与本地面板双重横幅；
    /// 关闭时走标准 shell 请求，放行并叠加服务器原生输出。
    pub motd: bool,
    /// 开启彩色提示符注入（后端自动注入，无需前端 gate）。
    pub color_prompt: bool,
    /// 登录后经 init 脚本 export 注入远端交互 shell 的环境变量。
    /// source 在当前 shell 执行，export 直接生效，且不受 sshd AcceptEnv
    /// 默认限制（AcceptEnv 只放行 LANG/LC_*，SSH env 请求方式会被静默拒绝）。
    pub env: Vec<(String, String)>,
    /// 用户自定义 MOTD ASCII LOGO（多行文本）；空串不绘制 LOGO 段
    pub motd_logo: String,
    /// 传输层保活间隔（按主机配置）：`None` = 禁用（表单 0）；
    /// 未配置时由 ipc 层解析为缺省 30s，本字段不携带缺省语义。
    pub keepalive: Option<Duration>,
    /// 连接建立总超时（TCP 建连 + SSH 握手 + 认证，见 `SshSession::connect`
    /// 的 `tokio::time::timeout` 包装）：`None` = 不限制（表单 0）；
    /// 未配置时由 ipc 层解析为缺省 30s，本字段不携带缺省语义。
    pub connect_timeout: Option<Duration>,
    /// 服务器主机密钥校验策略（hostkey-verification-design.md）。
    /// 非 `Option`：`None` 的缺省语义即「跳过校验」，属危险默认；
    /// 枚举强制显式选择、漏填即编译错误，生产路径恒为 `Verify`。
    pub host_key: HostKeyPolicy,
    /// 单通道会话（堡垒机「外部连接」）：全程只开业务真正需要的那一条通道。
    /// 开启后不再为 MOTD 采集、初始化脚本注入、指标采集、AI 只读工具、端口转发
    /// 额外打开 exec / 子系统通道——多数堡垒机在同一条连接上开第二条通道即断会话。
    pub single_channel: bool,
    /// 仅 SFTP 会话（`sftp://` 链接）：不申请 PTY，也不启动读写/合并任务，
    /// 整条连接只有 SFTP 子系统这一个通道。隐含 [`Self::single_channel`]。
    pub sftp_only: bool,
    /// 跳板链（按连接顺序，最外层在前）：空 = 直连目标。
    /// 链上每一跳各自认证、各自校验主机密钥；目标连接从最后一跳的通道发起。
    /// 每一跳的 `via_shell` 决定它通向下一节点的方式（direct-tcpip 通道 / shell 中继）。
    pub jump_chain: Vec<JumpSpec>,
}

/// `check_server_key` 回调的校验输入（ipc 层构造，session 层消费）
#[derive(Debug, Clone)]
pub struct HostKeyCheck {
    /// 主机地址（用户配置原样字符串，落盘键）
    pub host: String,
    /// 端口（落盘键）
    pub port: u16,
    /// 磁盘已存指纹 `(algo, fingerprint)`；None = 无记录（首连）
    pub stored: Option<(String, String)>,
    /// 用户已在 UI 确认信任（TOFU 二阶段重试时为 true）
    pub trust: bool,
    /// 用户确认的指纹（防重试竞态：弹窗确认的必须等于本次握手实际看到的才落盘）
    pub trust_fp: Option<String>,
    /// 信任后是否写入 known_hosts：「接受并保存」/「更新指纹并重连」= true；
    /// 「仅本次连接」= false（本次会话可信但不落盘，下次新建会话重新首连确认）
    pub persist: bool,
    /// known_hosts 落盘路径（known_hosts 模块仅接收 PathBuf，不依赖 tauri）
    pub path: PathBuf,
}

/// 主机密钥校验策略：两个显式变体强制作者做出选择，
/// 杜绝「忘填 → 静默跳过校验」的 Option 缺省语义。
#[derive(Debug, Clone)]
pub enum HostKeyPolicy {
    /// 校验恒开：ipc 两条连接命令（connect_ssh / test_ssh_connection）恒构造此变体
    Verify(HostKeyCheck),
    /// 仅 e2e 集成测试可达（doc(hidden) 防误用）：跳过校验，无条件接受服务器密钥
    #[doc(hidden)]
    SkipForTests,
}

/// SSH 模块统一错误类型（ipc 层转字符串返回前端）
#[derive(Debug, thiserror::Error)]
pub enum SshError {
    #[error("连接失败: {0}")]
    Connect(String),
    #[error("认证失败: {0}")]
    Auth(String),
    /// 私钥已加密：无口令加载失败或口令错误（russh-keys 对两者都报 KeyEncrypted）。
    /// 前缀 KEY_ENCRYPTED 是前后端约定的标记，前端据此弹口令框后重试
    #[error("KEY_ENCRYPTED: 私钥已加密，需要口令（或口令错误）")]
    KeyEncrypted,
    /// 跳板链上的私钥加密：载荷为该跳在链中的序号（从 1 起）。
    /// 前缀 KEY_ENCRYPTED 与 [`Self::KeyEncrypted`] 一致，前端据此弹口令框，
    /// 序号用于告诉用户是哪台跳板机的密钥需要口令
    #[error("KEY_ENCRYPTED: 第 {0} 跳私钥已加密，需要口令（或口令错误）")]
    KeyEncryptedJump(usize),
    #[error("通道错误: {0}")]
    Channel(String),
    #[error("会话不存在或已关闭")]
    NotFound,
    /// 远端 shell 正忙（用户有未回车的半截命令）：SFTP→Shell 的 cd 同步被跳过，
    /// 避免把半截命令一起执行。前缀 SHELL_BUSY 是前后端约定的协议标记，
    /// 前端据此提示「终端有未完成的输入，已跳过目录同步」
    #[error("SHELL_BUSY: {0}")]
    ShellBusy(String),
    #[error("会话已关闭")]
    Closed,
    #[error("传输已取消")]
    Cancelled,
    /// 传输因业务规则被拒绝（如超出体积上限），payload 直接透传给前端展示
    #[error("{0}")]
    TransferRejected(String),
    /// 传输后整文件 SHA256 校验不一致（policy verifyHash 或 resumeCheck=sha256 强制）：
    /// payload 格式 `{源摘要} {目标摘要}`。前缀 SFTP_VERIFY_FAILED 是前后端约定的
    /// 协议标记，前端据此把任务判失败并提示「校验失败」（区别于普通传输错误），
    /// 不得改为普通文案
    #[error("SFTP_VERIFY_FAILED: {0}")]
    SftpVerifyFailed(String),
    /// 端口转发错误：payload 携带前后端约定的协议前缀（`TUNNEL_RUNNING:` /
    /// `TUNNEL_BAD_RULE:` / `TUNNEL_PORT_IN_USE:` / `TUNNEL_REMOTE_DENIED:` /
    /// `TUNNEL_LIMIT:`），前端据此分流 toast 文案与批量策略，不得改为普通文案
    #[error("{0}")]
    Tunnel(String),
    /// 首连未知主机密钥（TOFU）：payload 格式 `{algo}|{fingerprint}`。
    /// 前缀 HOSTKEY_UNKNOWN 是前后端约定的协议标记，前端据此弹指纹确认弹窗，
    /// 不得改为普通文案
    #[error("HOSTKEY_UNKNOWN: {0}")]
    HostKeyUnknown(String),
    /// 主机密钥变更（可能服务器重装，可能中间人攻击）：payload 格式同上。
    /// 前缀 HOSTKEY_MISMATCH 前端据此弹红色警告弹窗，不得改为普通文案
    #[error("HOSTKEY_MISMATCH: {0}")]
    HostKeyMismatch(String),
    /// SFTP 目标文件冲突（覆盖策略 ask 且未注入裁决）：payload 格式
    /// `{目标路径}|{远端文件大小}|{本地文件大小}`。前缀 SFTP_CONFLICT 是
    /// 前后端约定的协议标记，前端据此弹冲突确认后带 policy.resolve 重投同一任务，
    /// 不得改为普通文案
    #[error("SFTP_CONFLICT: {0}")]
    SftpConflict(String),
    /// SFTP 文件按覆盖策略跳过（policy skip，或 ask 询问后用户选择跳过）：
    /// 目标保持原样、零字节传输。前缀 SFTP_SKIPPED 前端据此把任务标记为
    /// 「已跳过的完成」而非失败
    #[error("SFTP_SKIPPED: {0}")]
    SftpSkipped(String),
}

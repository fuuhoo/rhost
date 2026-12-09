//! shell 中继：跳板机只给 shell 时，用终端字节流中继到下一跳。
//!
//! 有些堡垒机不提供 direct-tcpip 通道，只给一个交互 shell（例如要先敲命令
//! 切账号、或从菜单进内网）。这种跳板机没法用通道拨号，于是改走中继：
//! 在跳板机上开一个 shell，先敲入用户自己的命令（Prelude），再把终端
//! 变成字节流——`stty raw` 去掉回显与行编辑，然后 `exec nc <host> <port>`
//! 让中继程序接管标准输入输出。此后终端的输入输出就是下一跳的 TCP 字节流，
//! 下一跳的 SSH 握手照常在上面进行。
//!
//! 流起点用随机 marker 定位：PTY 会把输入回显出来、远端还会先吐横幅，
//! 不能假设第一个字节就是流数据。marker 之前的字节一律丢弃。

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use bytes::{Bytes, BytesMut};
use russh::ChannelMsg;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use super::SshError;

/// 中继参数
#[derive(Debug, Clone)]
pub struct RelaySpec {
    /// 中继前在跳板机上敲入的命令（如切换账号），一行；为空则不敲
    pub prelude: String,
    /// 中继程序：把标准输入输出接到下一跳，默认 `nc %h %p`
    pub command: String,
}

/// 默认中继程序
pub const DEFAULT_RELAY_COMMAND: &str = "nc %h %p";

/// marker 前缀：远端 shell 里 printf 出来的定位串
const MARKER_PREFIX: &str = "MOTTY";

/// 启动中继的超时（秒）：远端 shell 慢或中继程序不存在时不能干等
const RELAY_START_TIMEOUT_SECS: u64 = 30;

/// 中继流：marker 之后的残留字节 + 通道流
pub struct RelayedStream {
    inner: russh::ChannelStream<russh::client::Msg>,
    pending: Bytes,
}

impl AsyncRead for RelayedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.pending.is_empty() {
            let n = std::cmp::min(buf.remaining(), self.pending.len());
            buf.put_slice(&self.pending[..n]);
            let _ = self.pending.split_to(n);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for RelayedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// 在跳板机上开 shell 并启动中继，返回通往下一跳的字节流。
///
/// `handle` 是跳板机的已认证连接；`next_host`/`next_port` 是下一跳地址。
pub async fn dial_via_relay(
    handle: &russh::client::Handle<super::session::ClientHandler>,
    relay: &RelaySpec,
    next_host: &str,
    next_port: u16,
) -> Result<RelayedStream, SshError> {
    let mut channel = handle
        .channel_open_session()
        .await
        .map_err(|e| SshError::Connect(format!("中继：打开跳板机 shell 失败: {e}")))?;
    // 申请 PTY：没有 PTY 时 stty raw 无从谈起，终端也不是字节流
    channel
        .request_pty(true, "xterm", 120, 32, 0, 0, &[])
        .await
        .map_err(|e| SshError::Connect(format!("中继：申请 PTY 失败: {e}")))?;
    channel
        .request_shell(true)
        .await
        .map_err(|e| SshError::Connect(format!("中继：请求远端 shell 失败: {e}")))?;

    // 随机 marker：远端 shell 之外的东西无法伪造它
    let nonce = relay_nonce()?;
    let marker = format!("{MARKER_PREFIX}{nonce}");
    let command = expand_relay_command(&relay.command, next_host, next_port)?;

    // 用户自己的命令先敲进去（如切换账号），随后才是中继程序
    if !relay.prelude.trim().is_empty() {
        channel
            .data_bytes(Bytes::from(format!("{}\n", relay.prelude.trim())))
            .await
            .map_err(|e| SshError::Connect(format!("中继：写入前置命令失败: {e}")))?;
    }
    // 终端透明化 → 打 marker → exec 中继程序；
    // marker 写成两个参数拼接，这一行的回显里不含完整 marker
    let line = format!(
        "stty raw -echo -iexten && printf '%s%s\\n' {} {} && exec {}; exit",
        MARKER_PREFIX, nonce, command
    );
    channel
        .data_bytes(Bytes::from(format!("{line}\n")))
        .await
        .map_err(|e| SshError::Connect(format!("中继：写入中继命令失败: {e}")))?;

    // 读到 marker：之前的字节是横幅、回显与提示符，全部丢弃
    let pending = read_until_marker(&mut channel, &marker).await?;
    let inner = channel.into_stream();
    Ok(RelayedStream { inner, pending })
}

/// 读通道直到 marker 出现，返回 marker 之后的残留字节
async fn read_until_marker(
    channel: &mut russh::Channel<russh::client::Msg>,
    marker: &str,
) -> Result<Bytes, SshError> {
    let marker_bytes = marker.as_bytes();
    let mut buf = BytesMut::new();
    let wait = tokio::time::Duration::from_secs(RELAY_START_TIMEOUT_SECS);
    let result = tokio::time::timeout(wait, async {
        loop {
            match channel.wait().await {
                Some(ChannelMsg::Data { data }) => {
                    buf.extend_from_slice(&data);
                    if let Some(pos) = find_subslice(&buf, marker_bytes) {
                        // marker 之前的是横幅与回显：丢弃，只留之后的字节
                        let mut after = buf.split_off(pos + marker_bytes.len());
                        // marker 行以换行结尾（PTY 里是 \r\n）：那不是流数据，去掉
                        if after.starts_with(b"\r\n") {
                            let _ = after.split_to(2);
                        } else if after.starts_with(b"\n") {
                            let _ = after.split_to(1);
                        }
                        return Ok(after.freeze());
                    }
                    // 噪声累积过多说明远端不是在等 marker：丢弃前半段，避免无界增长
                    if buf.len() > 64 * 1024 {
                        let drop = buf.len() - 32 * 1024;
                        let _ = buf.split_to(drop);
                    }
                }
                Some(ChannelMsg::ExitStatus { exit_status }) => {
                    return Err(SshError::Connect(format!(
                        "中继：远端 shell 退出（状态 {exit_status}），未能启动中继"
                    )));
                }
                Some(ChannelMsg::Close) => {
                    return Err(SshError::Connect("中继：远端 shell 已关闭，未能启动中继".to_string()));
                }
                Some(_) => {}
                None => {
                    return Err(SshError::Connect("中继：远端 shell 无响应，未能启动中继".to_string()));
                }
            }
        }
    })
    .await;
    match result {
        Ok(r) => r,
        Err(_) => Err(SshError::Connect(format!(
            "中继：{RELAY_START_TIMEOUT_SECS} 秒内未等到中继程序启动"
        ))),
    }
}

/// 在字节流里找子串位置
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// 中继命令里的 `%h`/`%p`/`%r` 占位符替换
fn expand_relay_command(command: &str, host: &str, port: u16) -> Result<String, SshError> {
    let raw = if command.trim().is_empty() {
        DEFAULT_RELAY_COMMAND
    } else {
        command.trim()
    };
    if raw.contains('\n') || raw.contains('\r') {
        return Err(SshError::Connect("中继：命令必须是一行".to_string()));
    }
    Ok(raw
        .replace("%h", host)
        .replace("%p", &port.to_string())
        .replace("%r", "root"))
}

/// 随机 marker 后缀
fn relay_nonce() -> Result<String, SshError> {
    let mut buf = [0u8; 8];
    getrandom(&mut buf).map_err(|e| SshError::Connect(format!("中继：生成随机标记失败: {e}")))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// 取系统随机数（不引依赖：/dev/urandom 读一次即可）
fn getrandom(buf: &mut [u8]) -> std::io::Result<()> {
    use std::io::Read;
    let mut f = std::fs::File::open("/dev/urandom")?;
    f.read_exact(buf)
}

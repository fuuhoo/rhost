//! 远程桌面连通性探测：真正连一次，确认那头确实是该协议的服务端。
//!
//! 「端口通」不等于「是 RDP 服务端」——写错端口时如果只做 TCP 探测，
//! 连到 SSH 端口也会报「连接成功」，等于把假成功留给用户。这里做协议级确认：
//!
//! - **RDP**：发 X.224 Connection Request（带 RDP 协商请求），读服务端回包，
//!   必须是 X.224 Connection Confirm（类型 0xD0）才认定是 RDP 服务端；
//! - **VNC**：RFB 协议由服务端先发 12 字节版本横幅（`RFB 003.008\n`），
//!   读到 `RFB ` 开头才算数。
//!
//! 失败时给出可区分的原因：连接被拒绝 / 超时 / 端口通但协议不对。

use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::desktop::DesktopProtocol;

/// 探测参数
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbePayload {
    /// 协议：`vnc` / `rdp`
    pub protocol: String,
    /// 目标地址
    pub host: String,
    /// 目标端口（缺省按协议取 5900 / 3389）
    #[serde(default)]
    pub port: Option<u16>,
    /// 超时秒数（缺省 5）
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

/// 探测结果
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeResult {
    /// 是否探测成功（端口通 + 协议对得上）
    pub ok: bool,
    /// 建连耗时（毫秒）
    pub latency_ms: u64,
    /// 服务端自报的信息（RDP 协商结果 / VNC 版本号）
    pub detail: String,
}

/// 默认探测超时
const DEFAULT_TIMEOUT_SECS: u64 = 5;

/// X.224 Connection Request（TPKT + CR TPDU + RDP 协商请求）
///
/// ```text
/// 03 00 00 13   TPKT：版本 3，长度 19
/// 0e            X.224 长度指示（覆盖后面的 14 字节）
/// e0            X.224 CR（连接请求）
/// 00 00         目标引用
/// 00 00         源引用
/// 00            类选项
/// 01 00         协议：PROTOCOL_RDP
/// 08 00         长度：8
/// 03 00 00 00   请求的协议：PROTOCOL_SSL | PROTOCOL_HYBRID
/// ```
const X224_CONNECTION_REQUEST: [u8; 19] = [
    0x03, 0x00, 0x00, 0x13, 0x0e, 0xe0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x08, 0x00, 0x03,
    0x00, 0x00, 0x00,
];

/// 探测一个远程桌面服务端的连通性
///
/// 成功返回 `Ok(结果)`；失败返回 `Err(中文原因)`，原因里不带「连接失败」前缀
/// （由前端统一加，避免出现「连接失败: 连接失败:」这种叠字）。
pub async fn probe(payload: &ProbePayload) -> Result<ProbeResult, String> {
    let protocol = match payload.protocol.to_ascii_lowercase().as_str() {
        "vnc" => DesktopProtocol::Vnc,
        "rdp" => DesktopProtocol::Rdp,
        other => return Err(format!("不支持的桌面协议：{other}")),
    };
    let host = payload.host.trim();
    if host.is_empty() {
        return Err("目标地址为空".to_string());
    }
    let port = payload.port.unwrap_or_else(|| protocol.default_port());
    let timeout = Duration::from_secs(payload.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS).max(1));
    let target = format!("{host}:{port}");

    let started = Instant::now();
    let mut stream = tokio::time::timeout(timeout, TcpStream::connect((host, port)))
        .await
        .map_err(|_| format!("{target} 在 {}s 内无响应（连接超时）", timeout.as_secs()))?
        .map_err(|e| {
            // 连接被拒绝是最常见的一种：端口没开或端口写错了
            if e.kind() == std::io::ErrorKind::ConnectionRefused {
                format!("{target} 拒绝连接（端口未开放或端口写错了）")
            } else {
                format!("无法连接到 {target}：{e}")
            }
        })?;

    // 握手确认：协议对不上也算失败，不能报「连接成功」
    let detail = tokio::time::timeout(timeout, handshake(protocol, &mut stream))
        .await
        .map_err(|_| format!("{target} 端口开放，但协议握手超时（不是该协议的服务端）"))??;
    // 耗时含握手：与 SSH 测试的口径一致（都是「连上并确认能用」）
    let latency_ms = started.elapsed().as_millis() as u64;

    Ok(ProbeResult {
        ok: true,
        latency_ms,
        detail,
    })
}

/// 协议握手确认
async fn handshake(protocol: DesktopProtocol, stream: &mut TcpStream) -> Result<String, String> {
    match protocol {
        DesktopProtocol::Rdp => rdp_handshake(stream).await,
        DesktopProtocol::Vnc => vnc_handshake(stream).await,
    }
}

/// RDP：发 X.224 连接请求，等服务端的连接确认
async fn rdp_handshake(stream: &mut TcpStream) -> Result<String, String> {
    stream
        .write_all(&X224_CONNECTION_REQUEST)
        .await
        .map_err(|e| format!("发送 X.224 连接请求失败：{e}"))?;
    stream
        .flush()
        .await
        .map_err(|e| format!("发送 X.224 连接请求失败：{e}"))?;

    // 回包至少 11 字节（TPKT 4 + X.224 头 7），协商响应再往后 8 字节。
    // 服务端可能分多段发，读到 19 字节或单次读超时（300ms）为止。
    let mut buf = [0u8; 19];
    let mut got = 0usize;
    while got < buf.len() {
        let n = match tokio::time::timeout(
            Duration::from_millis(300),
            stream.read(&mut buf[got..]),
        )
        .await
        {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(format!("读取 RDP 握手响应失败：{e}")),
            // 服务端就发这么多：按已收到的内容判断
            Err(_) => break,
        };
        if n == 0 {
            break;
        }
        got += n;
    }
    if got < 11 {
        return Err("端口开放，但不是 RDP 服务端（握手响应不完整）".to_string());
    }
    // TPKT 版本 3 + X.224 类型高 4 位为 CC（连接确认 0xD0）
    if buf[0] != 0x03 || buf[4] != 0x0e || (buf[5] & 0xf0) != 0xd0 {
        return Err(format!(
            "端口开放，但不是 RDP 服务端（X.224 响应类型 0x{:02X}）",
            buf.get(5).copied().unwrap_or(0)
        ));
    }
    let mut detail = "RDP 服务端已确认（X.224 连接确认）".to_string();
    // 协商响应末尾 4 字节是服务端选中的安全协议
    if got >= 19 {
        let selected = u32::from_le_bytes([buf[15], buf[16], buf[17], buf[18]]);
        let name = match selected {
            0x0000_0001 => "TLS",
            0x0000_0002 => "CredSSP/NLA",
            0x0000_0000 => "未协商安全协议",
            _ => "",
        };
        if !name.is_empty() {
            detail.push_str(&format!("，安全协议 {name}"));
        }
    }
    Ok(detail)
}

/// VNC：等服务端先发版本横幅
async fn vnc_handshake(stream: &mut TcpStream) -> Result<String, String> {
    let mut buf = [0u8; 12];
    let mut got = 0usize;
    while got < buf.len() {
        let n = stream
            .read(&mut buf[got..])
            .await
            .map_err(|e| format!("读取 VNC 版本横幅失败：{e}"))?;
        if n == 0 {
            break;
        }
        got += n;
    }
    if got < 4 || &buf[..4] != b"RFB " {
        return Err("端口开放，但不是 VNC 服务端（未收到 RFB 版本横幅）".to_string());
    }
    let banner = String::from_utf8_lossy(&buf[..got]).trim_end().to_string();
    Ok(format!("VNC 服务端已确认（{banner}）"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x224_请求报文长度与_tpkt_一致() {
        assert_eq!(X224_CONNECTION_REQUEST.len(), 19);
        // TPKT 的长度字段覆盖整个包（含 4 字节 TPKT 头）
        let declared =
            u16::from_be_bytes([X224_CONNECTION_REQUEST[2], X224_CONNECTION_REQUEST[3]]) as usize;
        assert_eq!(declared, X224_CONNECTION_REQUEST.len());
        // X.224 长度指示覆盖 type 之后的全部字节：1(长度指示) + 14 = 19
        let li = X224_CONNECTION_REQUEST[4] as usize;
        assert_eq!(li + 5, X224_CONNECTION_REQUEST.len());
        // 类型字节必须是连接请求 0xE0
        assert_eq!(X224_CONNECTION_REQUEST[5], 0xe0);
    }

    #[test]
    fn 探测空地址直接报错() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let p = ProbePayload {
                protocol: "rdp".to_string(),
                host: "  ".to_string(),
                port: None,
                timeout_secs: None,
            };
            assert_eq!(probe(&p).await.unwrap_err(), "目标地址为空");
        });
    }

    #[test]
    fn 探测未知协议直接报错() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let p = ProbePayload {
                protocol: "x11".to_string(),
                host: "127.0.0.1".to_string(),
                port: None,
                timeout_secs: None,
            };
            assert!(probe(&p).await.unwrap_err().contains("不支持的桌面协议"));
        });
    }

    /// 真实服务端探测（需要网络，默认跳过）
    ///
    /// 用环境变量指定目标与协议：
    /// `RHOST_PROBE_TARGET=172.17.4.31:7788 RHOST_PROBE_PROTOCOL=rdp cargo test --lib 真实服务端 -- --ignored`
    #[test]
    #[ignore = "需要真实服务端"]
    fn 真实服务端探测() {
        let Ok(target) = std::env::var("RHOST_PROBE_TARGET") else {
            return;
        };
        let (host, port) = target.rsplit_once(':').expect("目标应为 host:port");
        let port: u16 = port.parse().expect("端口应为数字");
        let protocol = std::env::var("RHOST_PROBE_PROTOCOL").unwrap_or_else(|_| "rdp".to_string());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let p = ProbePayload {
                protocol,
                host: host.to_string(),
                port: Some(port),
                timeout_secs: Some(5),
            };
            println!("探测 {target} => {:?}", probe(&p).await);
        });
    }
}

//! 会话网络流量计数：RDP / VNC 两条链路共用的「占用了多少带宽」数据源。
//!
//! 统计口径是**链路上的字节**（TCP 载荷，含协议握手与加密记录头）：
//!
//! - **VNC**：字节流本来就在我们自己手里（`open_stream` 打开后交给 `VncSession`），
//!   套一层 [`CountingStream`] 就能按方向计数；
//! - **RDP**：协议栈（`ironrdp-client`）自己去拨号、不接受外部字节流，所以在本地
//!   起一个只监听 `127.0.0.1` 的透传代理（[`LoopbackProxy`]）：协议栈连代理，代理
//!   连远端，双向转发时按方向计数，量的就是这条 RDP 连接的链路字节（TLS 由协议栈
//!   在代理之后做，所以计到的是加密后的线上流量）。ironrdp 默认的证书校验是
//!   `DangerouslyAcceptInvalidCertificate`（不看主机名、也不发 SNI），把目的地换成
//!   `127.0.0.1` 不影响 TLS / NLA 握手。
//!
//! 计数是单调递增的累计值（无锁原子加），由会话的 1 秒采样任务取差值换算成
//! 字节/秒——读取方只是 `load`，不会清空计数，多个查看点互不影响。

use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};

/// 一条会话的累计链路字节数（下行 / 上行）
///
/// 方向约定与界面一致：
/// - **下行（rx）**：远端 → 本机，画面数据；
/// - **上行（tx）**：本机 → 远端，键鼠输入、刷新请求、剪贴板等。
#[derive(Debug, Default)]
pub struct TrafficCounter {
    rx: AtomicU64,
    tx: AtomicU64,
}

impl TrafficCounter {
    pub fn new() -> Self {
        Self::default()
    }

    /// 记入下行字节数（远端 → 本机）
    pub fn add_rx(&self, n: usize) {
        if n > 0 {
            self.rx.fetch_add(n as u64, Ordering::Relaxed);
        }
    }

    /// 记入上行字节数（本机 → 远端）
    pub fn add_tx(&self, n: usize) {
        if n > 0 {
            self.tx.fetch_add(n as u64, Ordering::Relaxed);
        }
    }

    /// 累计（下行字节, 上行字节）
    pub fn snapshot(&self) -> (u64, u64) {
        (
            self.rx.load(Ordering::Relaxed),
            self.tx.load(Ordering::Relaxed),
        )
    }
}

/// 给任意可读可写的异步字节流套一层流量计数
///
/// 读到的字节记下行、写出去的字节记上行。读写路径只多一次原子加，没有锁。
pub struct CountingStream<S> {
    inner: S,
    counter: Arc<TrafficCounter>,
}

impl<S> CountingStream<S> {
    pub fn new(inner: S, counter: Arc<TrafficCounter>) -> Self {
        Self { inner, counter }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for CountingStream<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &poll {
            // 只有真正读到字节才计数：EOF（Ready(Ok) 但长度不变）不计
            let n = buf.filled().len().saturating_sub(before);
            self.counter.add_rx(n);
        }
        poll
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for CountingStream<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let poll = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(n)) = &poll {
            self.counter.add_tx(*n);
        }
        poll
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let poll = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        if let Poll::Ready(Ok(n)) = &poll {
            self.counter.add_tx(*n);
        }
        poll
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// 本地回环透传代理：让不接受外部字节流的协议栈（RDP）也能量出链路字节数
///
/// 只监听 `127.0.0.1` 的随机空闲端口；每来一条连接就拨一次真正的远端并双向转发。
/// RDP 的自动重连 / 换分辨率重连会重新拨号，代理继续接住。
///
/// 句柄被 drop（会话结束）时后台任务一并停掉。
pub struct LoopbackProxy {
    addr: std::net::SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl LoopbackProxy {
    /// 启动代理：把连到本地端口的字节流透传到 `target_host:target_port`
    pub async fn start(
        target_host: &str,
        target_port: u16,
        counter: Arc<TrafficCounter>,
    ) -> Result<Self, String> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|e| format!("绑定本地端口失败: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("读取本地端口失败: {e}"))?;
        let host = target_host.to_string();
        let task = tokio::spawn(async move {
            loop {
                let Ok((client, _peer)) = listener.accept().await else {
                    break;
                };
                let host = host.clone();
                let counter = counter.clone();
                tokio::spawn(async move {
                    let _ = client.set_nodelay(true);
                    let upstream = match TcpStream::connect((host.as_str(), target_port)).await {
                        Ok(s) => s,
                        Err(e) => {
                            // 拨号失败：直接关掉本地这头，协议栈会按连接失败处理
                            log::warn!("流量统计代理拨号 {host}:{target_port} 失败: {e}");
                            return;
                        }
                    };
                    let _ = upstream.set_nodelay(true);
                    relay(client, upstream, counter).await;
                });
            }
        });
        Ok(Self { addr, task })
    }

    /// 协议栈应连接的本地地址
    pub fn host(&self) -> &'static str {
        "127.0.0.1"
    }

    /// 协议栈应连接的本地端口
    pub fn port(&self) -> u16 {
        self.addr.port()
    }
}

impl Drop for LoopbackProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// 双向转发：本地端 → 远端记上行（tx），远端 → 本地端记下行（rx）
async fn relay(client: TcpStream, upstream: TcpStream, counter: Arc<TrafficCounter>) {
    let (mut cr, mut cw) = client.into_split();
    let (mut ur, mut uw) = upstream.into_split();
    let up = pump(&mut cr, &mut uw, counter.clone(), true);
    let down = pump(&mut ur, &mut cw, counter, false);
    // RDP 不依赖 TCP 半关闭：任一方向结束（任一端关闭 / 出错）就整体收摊
    tokio::select! {
        _ = up => {}
        _ = down => {}
    }
}

/// 单向搬运：读一块写一块，写成功后记账
///
/// `upstream = true` 表示本地端 → 远端（上行 / tx），否则是远端 → 本地端（下行 / rx）。
async fn pump<R, W>(
    read: &mut R,
    write: &mut W,
    counter: Arc<TrafficCounter>,
    upstream: bool,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = read.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        write.write_all(&buf[..n]).await?;
        if upstream {
            counter.add_tx(n);
        } else {
            counter.add_rx(n);
        }
    }
    let _ = write.shutdown().await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn 计数器单调累计且分方向() {
        let c = TrafficCounter::new();
        assert_eq!(c.snapshot(), (0, 0));
        c.add_rx(100);
        c.add_tx(7);
        c.add_rx(0);
        c.add_tx(0);
        assert_eq!(c.snapshot(), (100, 7));
    }

    #[tokio::test]
    async fn 计数流按方向记账() {
        let counter = Arc::new(TrafficCounter::new());
        let (a, b) = tokio::io::duplex(1024);
        let mut counted = CountingStream::new(a, counter.clone());
        let mut peer = b;

        counted.write_all(b"hello").await.unwrap();
        peer.flush().await.unwrap();
        assert_eq!(counter.snapshot(), (0, 5), "写出去 5 字节记上行");

        let mut buf = [0u8; 5];
        peer.write_all(b"world").await.unwrap();
        counted.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"world");
        assert_eq!(counter.snapshot(), (5, 5), "读进来的字节记下行");

        // 对端关闭：读到 EOF 不再往下行里加数
        drop(peer);
        let mut rest = [0u8; 4];
        let n = counted.read(&mut rest).await.unwrap();
        assert_eq!(n, 0);
        assert_eq!(counter.snapshot(), (5, 5));
    }

    #[tokio::test]
    async fn 回环代理透传并分别计数() {
        // 一个本地「回声服务端」充当远端：收到什么原样发回
        let echo = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let echo_port = echo.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = echo.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = [0u8; 256];
                    while let Ok(n) = s.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        if s.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });

        let counter = Arc::new(TrafficCounter::new());
        let proxy = LoopbackProxy::start("127.0.0.1", echo_port, counter.clone())
            .await
            .unwrap();
        assert_eq!(proxy.host(), "127.0.0.1");

        let mut client = TcpStream::connect((proxy.host(), proxy.port())).await.unwrap();
        client.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
        // 上行 = 发出去的 4 字节；下行 = 回声回来的 4 字节
        assert_eq!(counter.snapshot(), (4, 4));

        // 同一条代理能接第二次拨号（RDP 重连）：计数继续累计
        let mut client2 = TcpStream::connect((proxy.host(), proxy.port())).await.unwrap();
        client2.write_all(b"pong!!").await.unwrap();
        let mut buf2 = [0u8; 6];
        client2.read_exact(&mut buf2).await.unwrap();
        assert_eq!(counter.snapshot(), (10, 10));

        drop(proxy);
    }
}

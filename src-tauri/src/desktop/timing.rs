//! RDP 画面节奏探针（诊断工具，默认不跑）。
//!
//! 用 `RHOST_PROBE=1` 启动应用时自动跑一次：连上指定的 RDP 主机，
//! 采样若干秒，把「协议栈 → 帧通道」这一段的到达节奏写进应用日志。
//!
//! 用途：判断帧率低是**上游**（服务端/网络发得慢）还是**我们这一侧**
//! （合成 / 上屏 / 消费慢）。本探针不挂原生视图、消费端比真实路径快得多，
//! 所以它与真实路径的帧率差就是客户端这一侧的开销。
//!
//! 环境变量：
//! - `RHOST_PROBE=1`：开关，不设就完全不跑（零开销）；
//! - `RHOST_PROBE_SIZES`：一次扫多档远端分辨率（`1920x1080,2304x1296`），
//!   用来找「服务端发得最快」的档位；
//! - `RHOST_PROBE_SECS`：每档采样秒数（前 5 秒静止做基线，其余算交互）；
//! - `RHOST_PROBE_HOST_ID`：主机 id（口令从系统钥匙串按它取）。
//!
//! 口令从系统钥匙串读，**不落盘、不打印**。

use std::time::{Duration, Instant};

use tauri::AppHandle;
use tokio::sync::mpsc;

use crate::desktop::clipboard::ClipboardNotice;
use crate::desktop::connect_trace::{ConnectTrace, RDP_STAGES};
use crate::desktop::rdp::{RdpOptions, RdpSession};
use crate::desktop::DesktopSession;

/// 帧载荷头：宽、高、脏矩形数（大端 u16）
fn payload_header(p: &[u8]) -> (u16, u16, u16) {
    if p.len() < 6 {
        return (0, 0, 0);
    }
    (
        u16::from_be_bytes([p[0], p[1]]),
        u16::from_be_bytes([p[2], p[3]]),
        u16::from_be_bytes([p[4], p[5]]),
    )
}

/// 按环境变量决定是否跑探针（`RHOST_PROBE=1` 才跑）
pub fn spawn_if_requested(app: AppHandle) {
    if std::env::var("RHOST_PROBE").ok().as_deref() != Some("1") {
        return;
    }
    tauri::async_runtime::spawn(async move {
        if let Err(e) = run(app).await {
            log::warn!("[探针] 失败：{e}");
        }
    });
}

/// 解析要扫的分辨率列表：`RHOST_PROBE_SIZES=1920x1080,2304x1296`
fn probe_sizes() -> Vec<(u16, u16)> {
    if let Ok(list) = std::env::var("RHOST_PROBE_SIZES") {
        let parsed: Vec<(u16, u16)> = list
            .split(',')
            .filter_map(|p| {
                let (w, h) = p.trim().split_once(['x', 'X'])?;
                Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
            })
            .collect();
        if !parsed.is_empty() {
            return parsed;
        }
    }
    let width: u16 = std::env::var("RHOST_PROBE_WIDTH")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(1280);
    let height: u16 = std::env::var("RHOST_PROBE_HEIGHT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(800);
    vec![(width, height)]
}

async fn run(app: AppHandle) -> Result<(), String> {
    for size in probe_sizes() {
        if let Err(e) = run_once(app.clone(), size.0, size.1).await {
            log::warn!("[探针] {}x{} 失败：{e}", size.0, size.1);
        }
    }
    Ok(())
}

async fn run_once(app: AppHandle, width: u16, height: u16) -> Result<(), String> {
    let host = std::env::var("RHOST_PROBE_HOST").unwrap_or_else(|_| "172.17.4.31".into());
    let port: u16 = std::env::var("RHOST_PROBE_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(7788);
    let user = std::env::var("RHOST_PROBE_USER").unwrap_or_else(|_| "Administrator".into());
    let host_id = std::env::var("RHOST_PROBE_HOST_ID").unwrap_or_else(|_| "人员闸机".into());
    let secs: u64 = std::env::var("RHOST_PROBE_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20);

    let password = crate::store::keyring_get(&host_id)?.ok_or("钥匙串里没有该主机的口令")?;

    let (frames_tx, mut frames_rx) = mpsc::channel::<Vec<u8>>(64);
    let (clip_tx, mut clip_rx) = mpsc::channel::<String>(8);
    let (notice_tx, mut notice_rx) = mpsc::channel::<ClipboardNotice>(8);
    let (rtt_tx, mut rtt_rx) = mpsc::channel::<Vec<u8>>(8);
    let (pointer_tx, mut pointer_rx) = mpsc::channel::<Vec<u8>>(8);
    let (exit_tx, mut exit_rx) = mpsc::channel::<String>(8);
    // 这几条通道探针不用，但要保持活着，否则发送端会立刻拿到 Closed
    tauri::async_runtime::spawn(async move {
        let _ = clip_rx.recv().await;
    });
    tauri::async_runtime::spawn(async move {
        let _ = notice_rx.recv().await;
    });
    tauri::async_runtime::spawn(async move {
        let _ = rtt_rx.recv().await;
    });
    tauri::async_runtime::spawn(async move {
        let _ = pointer_rx.recv().await;
    });
    tauri::async_runtime::spawn(async move {
        let _ = exit_rx.recv().await;
    });

    let opts = RdpOptions {
        color_depth: 32,
        lossy_compression: false,
        desktop_scale_factor: 100,
        clipboard: false,
        desktop_width: width,
        desktop_height: height,
    };

    let t0 = Instant::now();
    let session = std::sync::Arc::new(
        RdpSession::connect(
            Some(app),
            &host,
            port,
            &user,
            &password,
            opts,
            frames_tx,
            clip_tx,
            notice_tx,
            rtt_tx,
            pointer_tx,
            exit_tx,
            // 探针只量连接耗时，不要带宽统计（计数器照给，没人读）
            std::sync::Arc::new(crate::desktop::traffic::TrafficCounter::new()),
            // 探针不关心连接卡片：给一条不带推送端的轨迹
            ConnectTrace::new(RDP_STAGES, None),
        )
        .await?,
    );
    log::info!(
        "[探针] 请求 {width}x{height}，握手完成，耗时 {:?}",
        t0.elapsed()
    );

    // 两段采样：先静止（基线），再动鼠标（交互时的真实节奏）
    let idle_secs = 5u64;
    let phase1_end = Instant::now() + Duration::from_secs(idle_secs);
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut count: u64 = 0;
    let mut bytes: u64 = 0;
    let mut rects_total: u64 = 0;
    let mut size = (0u16, 0u16);
    let mut gaps_idle: Vec<u128> = Vec::new();
    let mut gaps_active: Vec<u128> = Vec::new();
    let mut last = Instant::now();
    let mut mover_started = false;

    while Instant::now() < deadline {
        match tokio::time::timeout_at(deadline.into(), frames_rx.recv()).await {
            Ok(Some(p)) => {
                let (w, h, rects) = payload_header(&p);
                if w > 0 {
                    size = (w, h);
                }
                rects_total += u64::from(rects);
                count += 1;
                bytes += p.len() as u64;
                let now = Instant::now();
                let gap = (now - last).as_millis();
                last = now;
                if now < phase1_end {
                    gaps_idle.push(gap);
                } else {
                    if !mover_started {
                        mover_started = true;
                        // 开始动鼠标：远端会跟着重绘，这才量得到「交互时」的帧率
                        // （静止时远端本来就不发帧，量不出客户端这一侧的上限）
                        let mover = std::sync::Arc::clone(&session);
                        tauri::async_runtime::spawn(async move {
                            let mut tick: u16 = 0;
                            loop {
                                // 在远端画面里来回扫一段，制造持续变化
                                let x = 200 + (tick % 60) * 12;
                                let y = 150 + (tick % 40) * 8;
                                let _ = mover.send_input(crate::desktop::DesktopInput::Pointer {
                                    x,
                                    y,
                                    buttons: 0,
                                });
                                tick = tick.wrapping_add(1);
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                        });
                    }
                    gaps_active.push(gap);
                }
            }
            Ok(None) => break,
            Err(_) => break,
        }
    }

    log::info!(
        "[探针] 请求 {width}x{height} → 服务端给的 {}x{}，整体 {secs}s：到达 {count} 帧，载荷 {:.1} KB/s，平均脏矩形/帧 {:.1}",
        size.0,
        size.1,
        bytes as f64 / secs as f64 / 1024.0,
        rects_total as f64 / count.max(1) as f64,
    );
    summarize("静止", &gaps_idle, idle_secs as f64);
    summarize("交互", &gaps_active, secs.saturating_sub(idle_secs) as f64);

    // 采样完就断开：别占着远端的会话
    session.close();
    log::info!("[探针] 已断开 {width}x{height}");
    Ok(())
}

/// 汇总一段帧间隔：帧率、中位/p90/最大、以及间隔分布
fn summarize(label: &str, gaps: &[u128], secs: f64) {
    if gaps.is_empty() {
        log::info!("[探针] {label}：没有帧");
        return;
    }
    let mut g = gaps.to_vec();
    g.sort_unstable();
    let sum: u128 = g.iter().sum();
    let p50 = g[g.len() / 2];
    let p90 = g[(g.len() * 9 / 10).min(g.len() - 1)];
    let p99 = g[(g.len() * 99 / 100).min(g.len() - 1)];
    log::info!(
        "[探针] {label}（{secs:.0}s，{} 帧，{:.1} 帧/秒）：间隔 ms 平均 {:.0} / 中位 {p50} / p90 {p90} / p99 {p99} / 最大 {}",
        g.len(),
        g.len() as f64 / secs.max(0.001),
        sum as f64 / g.len() as f64,
        g[g.len() - 1]
    );
    let mut buckets = [0u32; 8];
    for v in &g {
        let b = match v {
            0..=4 => 0,
            5..=9 => 1,
            10..=19 => 2,
            20..=49 => 3,
            50..=99 => 4,
            100..=299 => 5,
            300..=999 => 6,
            _ => 7,
        };
        buckets[b] += 1;
    }
    let names = [
        "<5", "5-10", "10-20", "20-50", "50-100", "100-300", "300-1000", ">=1000",
    ];
    let mut s = String::new();
    for (i, n) in names.iter().enumerate() {
        if buckets[i] > 0 {
            s.push_str(&format!(" {n}ms×{}", buckets[i]));
        }
    }
    log::info!("[探针] {label} 间隔分布：{s}");
}

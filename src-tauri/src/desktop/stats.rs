//! 桌面会话运行指标：画面帧率（帧/秒）与网络带宽（下行/上行字节每秒）。
//!
//! 统计点在**协议后端吐帧处**（帧率）与**链路字节计数**（带宽，见 `desktop::traffic`）：
//! 原生渲染与画布渲染两条路径共用同一个来源，数字含义一致；RDP / VNC 也共用同一口径。
//!
//! 前端按需用 `desktop_stats` 命令来读（每秒一次），不做事件推送：
//! 这些数字是给人看的仪表，不是需要同步的状态，一秒一次的 invoke 最省事。
//!
//! 两项都是最近 3 秒的平均（每 1 秒结算一次由采样任务推入）：单秒计数会抖，
//! 取几秒平均数字更稳；画面静止 / 没有流量时采样任务照常推进 0，几秒内自然归零。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// 帧率窗口长度（秒）
///
/// 单秒计数会抖：这一秒来 1 帧、下一秒来 2 帧，数字就在 1、2 之间跳。
/// 取最近 3 秒的平均，画面平稳时数字稳，静止时也更快归零。
const FPS_WINDOW: usize = 3;

/// 单个会话的帧率窗口：最近若干个「每秒结算值」
#[derive(Default)]
struct FpsWindow {
    slots: [u32; FPS_WINDOW],
    /// 已填的有效槽位数
    filled: usize,
    /// 下一个写入位置
    next: usize,
}

impl FpsWindow {
    /// 记一次每秒结算值
    fn push(&mut self, frames: u32) {
        self.slots[self.next] = frames;
        self.next = (self.next + 1) % FPS_WINDOW;
        if self.filled < FPS_WINDOW {
            self.filled += 1;
        }
    }

    /// 窗口平均（帧/秒）
    fn avg(&self) -> f64 {
        if self.filled == 0 {
            return 0.0;
        }
        let sum: u32 = self.slots[..self.filled].iter().sum();
        sum as f64 / self.filled as f64
    }
}

/// 单个会话的速率窗口：最近若干个「每秒结算值」（字节/秒）
#[derive(Default)]
struct RateWindow {
    slots: [u64; FPS_WINDOW],
    filled: usize,
    next: usize,
}

impl RateWindow {
    fn push(&mut self, bytes_per_sec: u64) {
        self.slots[self.next] = bytes_per_sec;
        self.next = (self.next + 1) % FPS_WINDOW;
        if self.filled < FPS_WINDOW {
            self.filled += 1;
        }
    }

    /// 窗口平均（字节/秒）
    fn avg(&self) -> f64 {
        if self.filled == 0 {
            return 0.0;
        }
        let sum: u64 = self.slots[..self.filled].iter().sum();
        sum as f64 / self.filled as f64
    }
}

/// 单个会话的指标：帧率 + 下行 / 上行带宽
#[derive(Default)]
struct SessionWindow {
    fps: FpsWindow,
    rx: RateWindow,
    tx: RateWindow,
}

/// 会话指标统计表（会话 id → 指标窗口）
#[derive(Clone, Default)]
pub struct DesktopStats {
    sessions: Arc<Mutex<HashMap<String, SessionWindow>>>,
}

impl DesktopStats {
    /// 记一次每秒结算的帧数
    pub fn push_fps(&self, id: &str, frames: u32) {
        let mut map = self.sessions.lock().unwrap();
        map.entry(id.to_string()).or_default().fps.push(frames);
    }

    /// 记一次每秒结算的带宽（下行 / 上行，字节/秒）
    pub fn push_traffic(&self, id: &str, rx_bps: u64, tx_bps: u64) {
        let mut map = self.sessions.lock().unwrap();
        let w = map.entry(id.to_string()).or_default();
        w.rx.push(rx_bps);
        w.tx.push(tx_bps);
    }

    /// 取最近几秒的平均帧率；还没有记录返回 0
    pub fn fps(&self, id: &str) -> f64 {
        self.sessions
            .lock()
            .unwrap()
            .get(id)
            .map(|w| w.fps.avg())
            .unwrap_or(0.0)
    }

    /// 取最近几秒的平均带宽（下行字节/秒, 上行字节/秒）；还没有记录返回 (0, 0)
    pub fn traffic(&self, id: &str) -> (f64, f64) {
        self.sessions
            .lock()
            .unwrap()
            .get(id)
            .map(|w| (w.rx.avg(), w.tx.avg()))
            .unwrap_or((0.0, 0.0))
    }

    /// 会话结束：清掉统计
    pub fn remove(&self, id: &str) {
        self.sessions.lock().unwrap().remove(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 记帧率与清理() {
        let s = DesktopStats::default();
        // 没有记录时为 0（前端据此显示「还没出帧」）
        assert_eq!(s.fps("a"), 0.0);
        s.push_fps("a", 60);
        assert!((s.fps("a") - 60.0).abs() < 1e-9);
        // 别的会话互不影响
        assert_eq!(s.fps("b"), 0.0);
        s.remove("a");
        assert_eq!(s.fps("a"), 0.0);
    }

    #[test]
    fn 帧率取最近三秒平均() {
        let s = DesktopStats::default();
        // 第一秒只有一个样本：就是它自己
        s.push_fps("a", 30);
        assert!((s.fps("a") - 30.0).abs() < 1e-9);
        // 第二个样本进来后取平均，避免单秒计数来回跳
        s.push_fps("a", 60);
        assert!((s.fps("a") - 45.0).abs() < 1e-9);
        // 窗口满 3 个后按窗口平均
        s.push_fps("a", 60);
        assert!((s.fps("a") - 50.0).abs() < 1e-9);
        // 第四次滚动掉最早那个样本
        s.push_fps("a", 0);
        assert!((s.fps("a") - 40.0).abs() < 1e-9);
    }

    #[test]
    fn 带宽按上下行分别取最近三秒平均() {
        let s = DesktopStats::default();
        assert_eq!(s.traffic("a"), (0.0, 0.0));
        s.push_traffic("a", 1000, 10);
        s.push_traffic("a", 2000, 20);
        s.push_traffic("a", 3000, 30);
        assert_eq!(s.traffic("a"), (2000.0, 20.0));
        // 窗口滚动：最早那秒被顶掉
        s.push_traffic("a", 0, 0);
        assert_eq!(s.traffic("a"), (5000.0 / 3.0, 50.0 / 3.0));
        // 帧率与带宽互不影响，清理时一起清掉
        s.push_fps("a", 12);
        assert!((s.fps("a") - 12.0).abs() < 1e-9);
        s.remove("a");
        assert_eq!(s.traffic("a"), (0.0, 0.0));
        assert_eq!(s.fps("a"), 0.0);
    }
}

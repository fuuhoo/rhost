//! 桌面画面帧率统计：后端会话 id → 最近一次结算的帧数（帧/秒）。
//!
//! 统计点在**协议后端吐帧处**：原生渲染与画布渲染两条路径共用同一个来源，
//! 数字含义一致（远端画面每秒更新多少帧），不会因为换了渲染路径就变样。
//!
//! 前端按需用 `desktop_stats` 命令来读（每秒一次），不做事件推送：
//! 帧率是给人看的仪表，不是需要同步的状态，一秒一次的 invoke 最省事。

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

/// 帧率统计表（会话 id → 帧率窗口）
#[derive(Clone, Default)]
pub struct DesktopStats {
    fps: Arc<Mutex<HashMap<String, FpsWindow>>>,
}

impl DesktopStats {
    /// 记一次每秒结算的结果（帧数）
    pub fn push_fps(&self, id: &str, frames: u32) {
        let mut map = self.fps.lock().unwrap();
        map.entry(id.to_string()).or_default().push(frames);
    }

    /// 取最近几秒的平均帧率；还没有记录返回 0
    pub fn fps(&self, id: &str) -> f64 {
        self.fps.lock().unwrap().get(id).map(|w| w.avg()).unwrap_or(0.0)
    }

    /// 会话结束：清掉统计
    pub fn remove(&self, id: &str) {
        self.fps.lock().unwrap().remove(id);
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
}

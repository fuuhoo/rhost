//! 远程桌面会话模型（协议无关层）。
//!
//! VNC 与 RDP 的差异全部收敛在各自的���端里，这一层只描述「一幅会变的画面」
//! 与「往远端送什么」：
//! - 画面：RGBA 像素 + 脏矩形列表（对标 motty 的 `internal/desktop`）；
//! - 输入：指针、滚轮、按键、文本四类事件；
//! - 会话：`DesktopSession` trait——后端实现它，前端与传输层不感知协议。
//!
//! 画面字节流走既有二进制帧协议（`ssh/frame.rs`），新增帧类型：
//! `0x0B Desktop`（脏矩形 + 像素）、`0x0C DesktopInfo`、`0x0D DesktopClipboard`、
//! `0x10 DesktopClipboardFiles`（远端发来的剪贴板文件）、
//! `0x11 DesktopTrace`（连接过程轨迹：分段握手耗时）。

pub mod clipboard;
pub(crate) mod pacing;
pub mod commands;
pub mod connect_trace;
pub mod displays;
pub mod keysym;
pub mod manager;
pub mod probe;
pub mod rdp;
pub mod stats;
pub mod timing;
pub mod trace_bridge;
pub mod traffic;
pub mod transport;
pub mod vnc;
pub mod view;

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::ssh::frame::FrameType;

/// 画面矩形
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl Rect {
    pub fn new(x: u16, y: u16, w: u16, h: u16) -> Self {
        Self { x, y, w, h }
    }

    /// 矩形是否为空（不覆盖任何像素）
    pub fn is_empty(&self) -> bool {
        self.w == 0 || self.h == 0
    }

    /// 两个矩形的最小包围盒
    ///
    /// 内部用 u32 算边界：u16 的 `x + w` 在 debug 构建会 panic、release
    /// 会回绕，越界矩形相加时结果完全不对。
    pub fn union(&self, other: &Rect) -> Rect {
        let left = self.x.min(other.x) as u32;
        let top = self.y.min(other.y) as u32;
        let right = (self.x as u32 + self.w as u32).max(other.x as u32 + other.w as u32);
        let bottom = (self.y as u32 + self.h as u32).max(other.y as u32 + other.h as u32);
        let w = (right - left).min(u16::MAX as u32) as u16;
        let h = (bottom - top).min(u16::MAX as u32) as u16;
        Rect::new(left as u16, top as u16, w, h)
    }

    /// 面积（像素数）
    pub fn area(&self) -> u32 {
        self.w as u32 * self.h as u32
    }

    /// 两个矩形是否相交或相邻（边挨着边也算连成一片）
    pub fn touches(&self, other: &Rect) -> bool {
        let l = self.x as u32;
        let r = l + self.w as u32;
        let t = self.y as u32;
        let b = t + self.h as u32;
        let ol = other.x as u32;
        let orr = ol + other.w as u32;
        let ot = other.y as u32;
        let ob = ot + other.h as u32;
        l <= orr && ol <= r && t <= ob && ot <= b
    }

    /// 本矩形是否完全包含另一个（对标 motty 的 Rect.Contains）
    pub fn contains(&self, other: &Rect) -> bool {
        if other.is_empty() {
            return true;
        }
        let l = self.x as u32;
        let r = l + self.w as u32;
        let t = self.y as u32;
        let b = t + self.h as u32;
        let ol = other.x as u32;
        let orr = ol + other.w as u32;
        let ot = other.y as u32;
        let ob = ot + other.h as u32;
        l <= ol && orr <= r && t <= ot && ob <= b
    }
}

/// 脏矩形上限：超过则合并为包围盒。
/// 碎更新（几百个小矩形）会把列表撑爆，合并成一个大矩形只多传一点像素，
/// 但帧的大小从此有界。
const MAX_DIRTY: usize = 16;

/// 一幅画面：RGBA 像素 + 待发送的脏矩形
#[derive(Debug)]
pub struct DesktopFrame {
    width: u16,
    height: u16,
    /// 像素缓冲，行紧排，每像素 4 字节 RGBA
    pix: Vec<u8>,
    dirty: Vec<Rect>,
}

impl Default for DesktopFrame {
    fn default() -> Self {
        Self {
            width: 0,
            height: 0,
            pix: Vec::new(),
            dirty: Vec::new(),
        }
    }
}

impl DesktopFrame {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn size(&self) -> (u16, u16) {
        (self.width, self.height)
    }

    /// 调整画面尺寸：重置为全黑并整帧置脏
    pub fn resize(&mut self, width: u16, height: u16) {
        if self.width == width && self.height == height {
            return;
        }
        self.width = width;
        self.height = height;
        self.pix = vec![0; width as usize * height as usize * 4];
        self.dirty.clear();
        self.dirty.push(Rect::new(0, 0, width, height));
    }

    /// 写入一块像素（**BGRA**，行紧排），并把该矩形置脏
    ///
    /// 缓冲与协议后端、原生视图同为 BGRA（见 view/frame.rs 的说明），
    /// 一路不用换通道。
    pub fn put_rect(&mut self, rect: Rect, data: &[u8]) {
        if rect.is_empty()
            || rect.x as u32 + rect.w as u32 > self.width as u32
            || rect.y as u32 + rect.h as u32 > self.height as u32
        {
            return;
        }
        let need = rect.w as usize * rect.h as usize * 4;
        if data.len() < need {
            return;
        }
        for row in 0..rect.h as usize {
            let dst_off = ((rect.y as usize + row) * self.width as usize + rect.x as usize) * 4;
            let src_off = row * rect.w as usize * 4;
            self.pix[dst_off..dst_off + rect.w as usize * 4]
                .copy_from_slice(&data[src_off..src_off + rect.w as usize * 4]);
        }
        self.mark_dirty(rect);
    }

    /// 画面内搬移一块像素（CopyRect 编码），目标矩形置脏
    pub fn copy_rect(&mut self, dst: Rect, src: Rect) {
        if dst.is_empty() || src.is_empty() {
            return;
        }
        if dst.x as u32 + dst.w as u32 > self.width as u32
            || dst.y as u32 + dst.h as u32 > self.height as u32
            || src.x as u32 + src.w as u32 > self.width as u32
            || src.y as u32 + src.h as u32 > self.height as u32
        {
            return;
        }
        let w = dst.w as usize;
        let mut tmp = vec![0u8; w * dst.h as usize * 4];
        for row in 0..dst.h as usize {
            let off = ((src.y as usize + row) * self.width as usize + src.x as usize) * 4;
            let dst_off = row * w * 4;
            tmp[dst_off..dst_off + w * 4].copy_from_slice(&self.pix[off..off + w * 4]);
        }
        for row in 0..dst.h as usize {
            let off = ((dst.y as usize + row) * self.width as usize + dst.x as usize) * 4;
            let dst_off = row * w * 4;
            self.pix[off..off + w * 4].copy_from_slice(&tmp[dst_off..dst_off + w * 4]);
        }
        self.mark_dirty(dst);
    }

    /// 记录一块变化区域
    ///
    /// 碎更新（几百个小矩形）会把列表撑爆，合并成一个大矩形只多传一点像素，
    /// 但帧的大小从此有界。
    ///
    /// 合并策略（对标 motty `internal/desktop/rdp/session.go` 的 markDirty）：
    /// 1. **已被覆盖的不再记**：整屏来一次，就把之前那些零散的小块吃掉；
    /// 2. **能覆盖别人的就替换掉**：新的整屏更新只留一条；
    /// 3. 相交或相邻的矩形直接并掉——那才是真正「连成一片」的变化；
    /// 4. 仍然超限才合并代价最小的一对（多覆盖面积最小），
    ///    而不是直接并成一个包围盒——包围盒会把角落的变化变成整屏重传。
    fn mark_dirty(&mut self, rect: Rect) {
        if rect.is_empty() {
            return;
        }
        // ① 已经被某条覆盖 → 这条不带来新东西
        if self.dirty.iter().any(|r| r.contains(&rect)) {
            return;
        }
        // ② 这条能覆盖别人 → 把被覆盖的丢掉，只留这条
        self.dirty.retain(|r| !rect.contains(r));
        // ③ 与已有矩形连成一片：直接并进去
        let hit = self.dirty.iter().position(|r| r.touches(&rect));
        if let Some(i) = hit {
            let merged = self.dirty[i].union(&rect);
            self.dirty[i] = merged;
            self.absorb_touching(i);
            return;
        }
        if self.dirty.len() >= MAX_DIRTY {
            // ④ 超限：合并代价最小的一对（多覆盖面积最小）
            let mut best = (0usize, 1usize);
            let mut best_cost = u64::MAX;
            for i in 0..self.dirty.len() {
                for j in (i + 1)..self.dirty.len() {
                    let merged = self.dirty[i].union(&self.dirty[j]);
                    let cost = merged.area() as u64
                        - self.dirty[i].area() as u64
                        - self.dirty[j].area() as u64;
                    if cost < best_cost {
                        best_cost = cost;
                        best = (i, j);
                    }
                }
            }
            let merged = self.dirty[best.0].union(&self.dirty[best.1]);
            self.dirty.remove(best.1);
            self.dirty[best.0] = merged;
            self.absorb_touching(best.0);
            return;
        }
        self.dirty.push(rect);
    }

    /// 把与第 i 个矩形连成一片的矩形都并进来
    ///
    /// **必须扫全表**（含 i 之前的元素）：新矩形与第 i 个合并后，包围盒
    /// 可能向回延伸到与更早的矩形相交/相邻；只扫 i 之后会留下重叠矩形，
    /// 让 `dirty_coverage` 把重叠面积重复计入、提前判定「整屏拼完」。
    fn absorb_touching(&mut self, i: usize) {
        let mut idx = i;
        loop {
            let target = self.dirty[idx];
            let hit = self
                .dirty
                .iter()
                .enumerate()
                .position(|(k, r)| k != idx && r.touches(&target));
            let Some(k) = hit else { return };
            let merged = target.union(&self.dirty[k]);
            if k < idx {
                // 删掉 idx 后合并结果落在 k 上，后续继续以 k 为准
                self.dirty[k] = merged;
                self.dirty.remove(idx);
                idx = k;
            } else {
                self.dirty[idx] = merged;
                self.dirty.remove(k);
            }
        }
    }

    /// 把整幅画面标记为脏（resize 后迟迟等不到真实像素时的兜底）
    pub fn invalidate_all(&mut self) {
        if self.width == 0 || self.height == 0 {
            return;
        }
        self.dirty.clear();
        self.dirty.push(Rect::new(0, 0, self.width, self.height));
    }

    /// 取出待发送的变化：无变化返回 None
    pub fn take_dirty(&mut self) -> Option<Vec<Rect>> {
        if self.dirty.is_empty() {
            return None;
        }
        Some(std::mem::take(&mut self.dirty))
    }

    /// 当前待发送脏区占整幅画面的比例（0..=1）
    ///
    /// 出帧节奏靠它区分「一块小变化」与「整屏重绘进行中」：登录首屏、
    /// 换分辨率后的整屏重刷里，服务端把整幅画面拆成很多批小块送来。
    /// 累计比例还没拼完整时多等一会儿再出帧，画面才会整片出现，
    /// 而不是每隔十几毫秒只多出一排格子。
    pub fn dirty_coverage(&self) -> f64 {
        let total = self.width as usize * self.height as usize;
        if total == 0 {
            return 0.0;
        }
        let covered: u64 = self.dirty.iter().map(|r| r.area() as u64).sum();
        (covered as f64 / total as f64).min(1.0)
    }

    /// 取出一块矩形的像素（供编码帧用）
    pub fn region(&self, rect: &Rect) -> Vec<u8> {
        let mut out = vec![0u8; rect.w as usize * rect.h as usize * 4];
        for row in 0..rect.h as usize {
            let off = ((rect.y as usize + row) * self.width as usize + rect.x as usize) * 4;
            let dst_off = row * rect.w as usize * 4;
            out[dst_off..dst_off + rect.w as usize * 4]
                .copy_from_slice(&self.pix[off..off + rect.w as usize * 4]);
        }
        out
    }
}

/// 编码一帧画面更新（`0x0B Desktop` 的 payload）
///
/// 布局：`[w:u16][h:u16][rects:u16]` + 每矩形 `(x,y,w,h):u16` + 各矩形像素（**BGRA**）
///
/// 像素统一 BGRA：RDP 的线路像素（0x00RRGGBB）和小端下的 VNC 线路像素本来就是
/// 这个内存序，后端缓冲与原生视图（CoreGraphics / cairo / GDI）也都是它——
/// 整条链路一次通道都不用换。
///
/// 走 WebView 画布那条路时前端要的是 `ImageData` 的 RGBA，
/// 由 [`payload_to_rgba`] 在下发前换一次。
pub fn encode_update(frame: &mut DesktopFrame) -> Option<Vec<u8>> {
    let rects = frame.take_dirty()?;
    let mut out = Vec::with_capacity(8 + rects.len() * 8 + 4096);
    out.extend_from_slice(&frame.width.to_be_bytes());
    out.extend_from_slice(&frame.height.to_be_bytes());
    out.extend_from_slice(&(rects.len() as u16).to_be_bytes());
    for r in &rects {
        out.extend_from_slice(&r.x.to_be_bytes());
        out.extend_from_slice(&r.y.to_be_bytes());
        out.extend_from_slice(&r.w.to_be_bytes());
        out.extend_from_slice(&r.h.to_be_bytes());
    }
    for r in &rects {
        out.extend_from_slice(&frame.region(r));
    }
    Some(out)
}

/// 把一帧画面载荷的像素从 BGRA 转成 RGBA（只给画布渲染路径用）
///
/// 原生渲染路径直接吃 BGRA，不用转；只有走 WebView 画布那条路时，前端的
/// `ImageData` 要的是 RGBA，才在这里换一次再走 IPC。
///
/// 载荷布局：`[w:u16][h:u16][rects:u16]` + 每矩形 `(x,y,w,h):u16` + 各矩形像素
pub fn payload_to_rgba(payload: &[u8]) -> Vec<u8> {
    let mut out = payload.to_vec();
    if out.len() < 6 {
        return out;
    }
    let count = u16::from_be_bytes([out[4], out[5]]) as usize;
    // 矩形表在 6 之后，像素区在矩形表之后
    let rects_at = 6usize;
    let mut pixels_at = rects_at + count * 8;
    for i in 0..count {
        let head = rects_at + i * 8;
        if head + 8 > out.len() {
            break;
        }
        let w = u16::from_be_bytes([out[head + 4], out[head + 5]]) as usize;
        let h = u16::from_be_bytes([out[head + 6], out[head + 7]]) as usize;
        let need = w * h * 4;
        if pixels_at + need > out.len() {
            break;
        }
        // BGRA → RGBA：换红蓝；alpha 顶成不透明
        // （服务端给的 alpha 常是 0，不顶的话画布会透出系统壁纸）
        for px in out[pixels_at..pixels_at + need].chunks_exact_mut(4) {
            px.swap(0, 2);
            px[3] = 0xff;
        }
        pixels_at += need;
    }
    out
}

/// 画面快照：整帧 BGRA 像素
///
/// 原生渲染视图挂上来时用它补齐整幅画面——协议后端平时只发「变化区域」，
/// 新建的视图手上是空的，不补这一帧就只剩一块黑屏。
#[derive(Debug, Clone)]
pub struct DesktopSnapshot {
    pub width: u16,
    pub height: u16,
    /// BGRA 像素，行紧排
    pub pixels: Vec<u8>,
}

/// 会话信息（连接建立时发给前端一次）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopInfo {    /// 协议名（VNC / RDP）
    pub protocol: String,
    /// 远端机名（服务端自报，仅作展示）
    pub name: String,
    /// 是否加密传输（VNC 传统认证为否）
    pub encrypted: bool,
    pub width: u16,
    pub height: u16,
}

/// 前端 → 后端的输入事件
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum DesktopInput {
    /// 指针移动/按键：`buttons` 位掩码（左 1 / 中 2 / 右 4）
    Pointer { x: u16, y: u16, buttons: u8 },
    /// 滚轮（整格）
    Wheel { x: u16, y: u16, dx: i32, dy: i32 },
    /// 按键：浏览器同时给物理键（`code`，如 `KeyA`）与产生的字符（`key`，如 `A`）。
    /// VNC 用 `key` 映射 X11 keysym；RDP 用 `code` 映射 PC/AT 扫描码
    /// （Windows 服务端基本不认 Unicode 键盘事件，只认扫描码）。
    Key {
        code: String,
        key: String,
        down: bool,
    },
    /// 输入法提交的文本
    Text { text: String },
}

/// 桌面会话接口：协议后端实现它，传输层与前端不感知具体协议
pub trait DesktopSession: Send + Sync {
    /// 会话信息
    fn info(&self) -> DesktopInfo;
    /// 画面尺寸
    fn size(&self) -> (u16, u16);
    /// 送输入事件
    fn send_input(&self, ev: DesktopInput) -> Result<(), String>;
    /// 设置远端剪贴板（本地 → 远端）
    fn set_clipboard(&self, text: &str) -> Result<(), String>;
    /// 请求远端桌面改成指定尺寸（display control）：只有 RDP 支持，
    /// 其余协议忽略（画面按原尺寸缩放显示）
    fn resize(&self, _width: u16, _height: u16, _scale_factor: u32) {}
    /// 发送 Ctrl+Alt+Del 安全序列（SAS）：只有 RDP 支持，其余协议忽略
    fn ctrl_alt_del(&self) -> Result<(), String> {
        Ok(())
    }
    /// 把远端桌面铺到给定的显示器布局（RDPEDISP）：只有 RDP 支持
    fn set_monitors(&self, _layout: ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout) {}
    /// 当前画面的整帧快照：原生渲染视图挂载时补齐画面用
    ///
    /// 异步取：协议后端正在往画面里写时锁会被占住，这时候拿到的快照是半张。
    /// 返回装箱的 future，trait 仍可做成 `dyn`。
    fn snapshot(
        &self,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Option<DesktopSnapshot>> + Send + '_>,
    > {
        Box::pin(async { None })
    }
    /// 关闭会话
    fn close(&self);
}

/// 协议枚举
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DesktopProtocol {
    Vnc,
    Rdp,
}

impl DesktopProtocol {
    pub fn as_str(&self) -> &'static str {
        match self {
            DesktopProtocol::Vnc => "VNC",
            DesktopProtocol::Rdp => "RDP",
        }
    }

    /// 协议默认端口
    pub fn default_port(&self) -> u16 {
        match self {
            DesktopProtocol::Vnc => 5900,
            DesktopProtocol::Rdp => 3389,
        }
    }
}

/// 桌面连接的传输方式（对标 motty 的直连 / Connect through SSH / 跳板路由）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "camelCase")]
pub enum DesktopTransport {
    /// 直连 TCP
    Direct,
    /// 经一台 SSH 主机隧道（同一台机器：SSH 到该机后连 127.0.0.1:端口）
    ViaSsh { ssh_host_id: String },
    /// 经目标主机自己的跳板路由（从最后一跳跳板开通道到桌面地址）
    ViaJump,
}

/// 帧类型扩展
pub const FRAME_DESKTOP: FrameType = FrameType::Desktop;
pub const FRAME_DESKTOP_INFO: FrameType = FrameType::DesktopInfo;
pub const FRAME_DESKTOP_CLIPBOARD: FrameType = FrameType::DesktopClipboard;
pub const FRAME_DESKTOP_RTT: FrameType = FrameType::DesktopRtt;
pub const FRAME_DESKTOP_POINTER: FrameType = FrameType::DesktopPointer;
pub const FRAME_DESKTOP_CLIPBOARDFILES: FrameType = FrameType::DesktopClipboardFiles;
pub const FRAME_DESKTOP_TRACE: FrameType = FrameType::DesktopTrace;

/// 会话句柄（前后端共享的会话标识）
pub type DesktopHandle = Arc<dyn DesktopSession>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 矩形并集取包围盒() {
        let a = Rect::new(10, 10, 5, 5);
        let b = Rect::new(20, 30, 5, 5);
        assert_eq!(a.union(&b), Rect::new(10, 10, 15, 25));
    }

    #[test]
    fn 写入像素只脏对应矩形() {
        let mut f = DesktopFrame::new();
        f.resize(100, 100);
        assert!(f.take_dirty().is_some()); // resize 后整帧脏
        let mut f = DesktopFrame::new();
        f.resize(100, 100);
        let _ = f.take_dirty();
        let data = vec![7u8; 10 * 10 * 4];
        f.put_rect(Rect::new(5, 5, 10, 10), &data);
        let dirty = f.take_dirty().expect("应有脏矩形");
        assert_eq!(dirty, vec![Rect::new(5, 5, 10, 10)]);
    }

    #[test]
    fn 脏区覆盖率按面积累计() {
        let mut f = DesktopFrame::new();
        f.resize(100, 100);
        let _ = f.take_dirty();
        assert_eq!(f.dirty_coverage(), 0.0);
        f.put_rect(Rect::new(0, 0, 50, 50), &vec![0u8; 50 * 50 * 4]);
        assert!((f.dirty_coverage() - 0.25).abs() < 1e-9);
        // 整屏重绘：覆盖率为 1
        f.put_rect(Rect::new(0, 0, 100, 100), &vec![0u8; 100 * 100 * 4]);
        assert_eq!(f.dirty_coverage(), 1.0);
    }

    /// 判断两个矩形是否真的重叠（共享面积 > 0；边/角相邻不算）
    fn rects_overlap(a: &Rect, b: &Rect) -> bool {
        let ax0 = a.x as u32;
        let ay0 = a.y as u32;
        let ax1 = ax0 + a.w as u32;
        let ay1 = ay0 + a.h as u32;
        let bx0 = b.x as u32;
        let by0 = b.y as u32;
        let bx1 = bx0 + b.w as u32;
        let by1 = by0 + b.h as u32;
        ax0 < bx1 && bx0 < ax1 && ay0 < by1 && by0 < ay1
    }

    #[test]
    fn 脏矩形合并后两两不相交() {
        // 回归用例：A、B 不相邻；新矩形 R 先与 B 合并，合并后的包围盒
        // 伸到了 A 的区域上——旧实现只扫 i 之后的矩形，漏掉了索引更小的 A，
        // 留下互相重叠的两个脏矩形，覆盖率把重叠面积算了两次。
        let mut f = DesktopFrame::new();
        f.resize(100, 100);
        let _ = f.take_dirty();
        let a = Rect::new(0, 9, 4, 3);
        let b = Rect::new(0, 0, 10, 5);
        let r = Rect::new(5, 0, 10, 10);
        f.put_rect(a, &vec![0u8; a.w as usize * a.h as usize * 4]);
        f.put_rect(b, &vec![0u8; b.w as usize * b.h as usize * 4]);
        // A、B 不相邻，先确认前提成立
        assert!(!a.touches(&b));
        assert!(!r.touches(&a), "R 不应直接碰到 A");
        assert!(r.touches(&b));
        f.put_rect(r, &vec![0u8; r.w as usize * r.h as usize * 4]);
        // 合并成一块包围盒：x 0..15, y 0..12
        let dirty = f.take_dirty().expect("应有脏矩形");
        assert_eq!(dirty, vec![Rect::new(0, 0, 15, 12)]);
        for (i, x) in dirty.iter().enumerate() {
            for y in dirty.iter().skip(i + 1) {
                assert!(!rects_overlap(x, y), "脏矩形不应有重叠：{x:?} / {y:?}");
            }
        }
    }

    #[test]
    fn 脏区覆盖率不重复计重叠面积() {
        // 同上场景：合并正确时只剩一块 15×12；覆盖率 = 180 / 10000。
        // 旧实现会留下 A(12) 与 B∪R(150)，覆盖率算成 162/10000（重叠被重复计）。
        let mut f = DesktopFrame::new();
        f.resize(100, 100);
        let _ = f.take_dirty();
        for (x, y, w, h) in [(0u16, 9u16, 4u16, 3u16), (0, 0, 10, 5), (5, 0, 10, 10)] {
            f.put_rect(Rect::new(x, y, w, h), &vec![0u8; w as usize * h as usize * 4]);
        }
        let expected = (15.0 * 12.0) / (100.0 * 100.0);
        assert!(
            (f.dirty_coverage() - expected).abs() < 1e-9,
            "覆盖率应为 {expected}，实际 {}",
            f.dirty_coverage()
        );
    }

    #[test]
    fn 整屏更新吃掉之前的小块() {
        // 对标 motty 的 markDirty：整屏更新把零散小块一并覆盖，
        // 只留一条，避免同一片地方被反复重传
        let mut f = DesktopFrame::new();
        f.resize(200, 200);
        let _ = f.take_dirty();
        f.put_rect(Rect::new(10, 10, 8, 8), &[0u8; 8 * 8 * 4]);
        f.put_rect(Rect::new(100, 100, 8, 8), &[0u8; 8 * 8 * 4]);
        f.put_rect(Rect::new(0, 0, 200, 200), &[0u8; 200 * 200 * 4]);
        let dirty = f.take_dirty().expect("应有脏矩形");
        assert_eq!(dirty, vec![Rect::new(0, 0, 200, 200)]);
    }

    #[test]
    fn 被整屏覆盖的小块不再重复记录() {
        let mut f = DesktopFrame::new();
        f.resize(200, 200);
        let _ = f.take_dirty();
        f.put_rect(Rect::new(0, 0, 200, 200), &[0u8; 200 * 200 * 4]);
        f.put_rect(Rect::new(10, 10, 8, 8), &[0u8; 8 * 8 * 4]);
        let dirty = f.take_dirty().expect("应有脏矩形");
        assert_eq!(dirty, vec![Rect::new(0, 0, 200, 200)]);
    }

    #[test]
    fn 脏矩形超限合并为包围盒() {
        let mut f = DesktopFrame::new();
        f.resize(200, 200);
        let _ = f.take_dirty();
        for i in 0..20u16 {
            f.put_rect(Rect::new(i * 2, 0, 1, 1), &[0u8; 4]);
        }
        let dirty = f.take_dirty().expect("应有脏矩形");
        // 超限时并入包围盒，列表长度因此有界（≤ 上限 + 1）
        assert!(dirty.len() <= MAX_DIRTY + 1, "脏矩形列表应保持有界：{dirty:?}");
        let union = dirty
            .iter()
            .skip(1)
            .fold(dirty[0], |acc, r| acc.union(r));
        assert_eq!(union, Rect::new(0, 0, 39, 1), "合并后的包围盒应覆盖全部变化");
    }

    #[test]
    fn 相邻变化合并成一片() {
        let mut f = DesktopFrame::new();
        f.resize(100, 100);
        let _ = f.take_dirty();
        f.put_rect(Rect::new(10, 10, 5, 5), &[0u8; 100]);
        f.put_rect(Rect::new(15, 10, 5, 5), &[0u8; 100]);
        let dirty = f.take_dirty().expect("应有脏矩形");
        assert_eq!(dirty, vec![Rect::new(10, 10, 10, 5)]);
    }

    #[test]
    fn 零散变化不被并成整屏() {
        let mut f = DesktopFrame::new();
        f.resize(1920, 1080);
        let _ = f.take_dirty();
        // 四角各来一小块：合并策略不该把它们并成整幅画面
        for (x, y) in [(0u16, 0u16), (1916, 0), (0, 1076), (1916, 1076)] {
            f.put_rect(Rect::new(x, y, 4, 4), &[0u8; 64]);
        }
        let dirty = f.take_dirty().expect("应有脏矩形");
        assert_eq!(dirty.len(), 4, "四角的变化应各自保留：{dirty:?}");
    }

    #[test]
    fn 画面内搬移像素() {        let mut f = DesktopFrame::new();
        f.resize(10, 10);
        let _ = f.take_dirty();
        let mut src = vec![0u8; 4];
        src[0] = 9;
        f.put_rect(Rect::new(0, 0, 1, 1), &src);
        let _ = f.take_dirty();
        f.copy_rect(Rect::new(5, 5, 1, 1), Rect::new(0, 0, 1, 1));
        assert_eq!(f.region(&Rect::new(5, 5, 1, 1))[0], 9);
    }

    #[test]
    fn 画布载荷转_rgba() {
        // 画布路径的载荷：1×1 的矩形，像素是 BGRA(0x33,0x22,0x11) 且 alpha 为 0
        let mut payload = Vec::new();
        payload.extend_from_slice(&1u16.to_be_bytes()); // 宽
        payload.extend_from_slice(&1u16.to_be_bytes()); // 高
        payload.extend_from_slice(&1u16.to_be_bytes()); // 矩形数
        payload.extend_from_slice(&0u16.to_be_bytes()); // x
        payload.extend_from_slice(&0u16.to_be_bytes()); // y
        payload.extend_from_slice(&1u16.to_be_bytes()); // w
        payload.extend_from_slice(&1u16.to_be_bytes()); // h
        payload.extend_from_slice(&[0x33, 0x22, 0x11, 0x00]);
        let rgba = payload_to_rgba(&payload);
        // → RGBA(0x11,0x22,0x33)，alpha 顶成不透明
        assert_eq!(&rgba[14..18], &[0x11, 0x22, 0x33, 0xff]);
    }

    #[test]
    fn 编码帧带矩形与像素() {
        let mut f = DesktopFrame::new();
        f.resize(8, 4);
        let _ = f.take_dirty();
        f.put_rect(Rect::new(0, 0, 2, 2), &[1u8; 16]);
        let payload = encode_update(&mut f).expect("应有更新帧");
        assert_eq!(&payload[0..2], &8u16.to_be_bytes());
        assert_eq!(&payload[2..4], &4u16.to_be_bytes());
        assert_eq!(&payload[4..6], &1u16.to_be_bytes());
        assert_eq!(payload.len(), 6 + 8 + 16);
    }
}

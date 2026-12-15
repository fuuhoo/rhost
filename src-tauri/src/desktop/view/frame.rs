//! 画面帧解码：把 `0x0B Desktop` 的载荷并进本地缓冲。
//!
//! 载荷布局：`[w:u16][h:u16][rects:u16]` + 每矩形 `(x,y,w,h):u16`
//! + 各矩形像素（RGBA，行紧排）。
//!
//! 本地缓冲统一存 **BGRA**：Windows 的 DIB、cairo 的 RGB24、CoreGraphics 的
//! 32 位小端位图都直接吃这个顺序。
//!
//! 而协议后端送来的像素本来就是这个内存序：RDP 的 0x00RRGGBB（u32，小端下
//! 内存字节序正是 B,G,R,X）、VNC 的线路像素都是 BGRA。于是后端缓冲 → 载荷 →
//! 原生视图这一路**一次通道都不用换**，整行 memcpy 即可。
//! （以前每帧要把 RGBA 换一遍 BGRA：一次繁忙帧 72.5 万像素要 12.5ms，
//! 而整行拷贝只要 0.04ms——像素格式往返才是渲染的真正瓶颈。）

use crate::desktop::Rect;

/// 本地画面缓冲（远端原生分辨率）
#[derive(Debug, Default)]
pub struct FrameBuffer {
    pub width: u16,
    pub height: u16,
    /// BGRA 像素，行紧排
    pub data: Vec<u8>,
}

impl FrameBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    /// 尺寸变化时重建：清成不透明黑
    fn resize(&mut self, width: u16, height: u16) {
        self.width = width;
        self.height = height;
        self.data = vec![0; width as usize * height as usize * 4];
        for i in (3..self.data.len()).step_by(4) {
            self.data[i] = 255;
        }
    }

    /// 整帧写入（BGRA 字节，整块拷贝）：原生视图挂上来时用它补齐画面
    pub fn set_bgra(&mut self, width: u16, height: u16, bgra: &[u8]) -> bool {
        if width == 0 || height == 0 {
            return false;
        }
        let need = width as usize * height as usize * 4;
        if bgra.len() < need {
            return false;
        }
        self.resize(width, height);
        self.data[..need].copy_from_slice(&bgra[..need]);
        true
    }

    /// 并入一帧更新。
    ///
    /// 返回本帧写入的矩形；`None` 表示载荷里没有可用的更新。
    /// 只有尺寸变化（没有矩形落到缓冲里）时返回空列表——缓冲已重建，
    /// 平台需要整幅重画。
    pub fn apply(&mut self, payload: &[u8]) -> Option<Vec<Rect>> {
        if payload.len() < 6 {
            return None;
        }
        let width = u16::from_be_bytes([payload[0], payload[1]]);
        let height = u16::from_be_bytes([payload[2], payload[3]]);
        let count = u16::from_be_bytes([payload[4], payload[5]]) as usize;
        if width == 0 || height == 0 {
            return None;
        }
        let mut off = 6usize;
        let mut rects = Vec::with_capacity(count);
        for _ in 0..count {
            if off + 8 > payload.len() {
                return None;
            }
            rects.push(Rect::new(
                u16::from_be_bytes([payload[off], payload[off + 1]]),
                u16::from_be_bytes([payload[off + 2], payload[off + 3]]),
                u16::from_be_bytes([payload[off + 4], payload[off + 5]]),
                u16::from_be_bytes([payload[off + 6], payload[off + 7]]),
            ));
            off += 8;
        }
        let resized = self.width != width || self.height != height;
        if resized {
            self.resize(width, height);
        }
        let mut applied = Vec::new();
        for r in &rects {
            // u32 相加：u16 的 x + w 越界时 debug 会 panic、release 回绕
            if r.is_empty()
                || r.x as u32 + r.w as u32 > width as u32
                || r.y as u32 + r.h as u32 > height as u32
            {
                continue;
            }
            let need = r.w as usize * r.h as usize * 4;
            if off + need > payload.len() {
                break;
            }
            let row_bytes = r.w as usize * 4;
            for row in 0..r.h as usize {
                let src = off + row * row_bytes;
                let dst = ((r.y as usize + row) * width as usize + r.x as usize) * 4;
                // 整行直接拷：载荷的像素本来就是 BGRA，和本缓冲同序，
                // 不需要逐像素换通道（见文件头的说明）。
                self.data[dst..dst + row_bytes]
                    .copy_from_slice(&payload[src..src + row_bytes]);
            }
            off += need;
            applied.push(*r);
        }
        if applied.is_empty() && !resized {
            return None;
        }
        Some(applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一帧：分辨率 + 一个矩形 + BGRA 像素
    fn frame(w: u16, h: u16, rect: Rect, pixel: [u8; 4]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&w.to_be_bytes());
        out.extend_from_slice(&h.to_be_bytes());
        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&rect.x.to_be_bytes());
        out.extend_from_slice(&rect.y.to_be_bytes());
        out.extend_from_slice(&rect.w.to_be_bytes());
        out.extend_from_slice(&rect.h.to_be_bytes());
        for _ in 0..(rect.w as usize * rect.h as usize) {
            out.extend_from_slice(&pixel);
        }
        out
    }

    #[test]
    fn 并入帧原样落缓冲() {
        let mut buf = FrameBuffer::new();
        let payload = frame(4, 4, Rect::new(0, 0, 2, 2), [0x33, 0x22, 0x11, 0xff]);
        let dirty = buf.apply(&payload).expect("应有更新");
        assert_eq!(dirty, vec![Rect::new(0, 0, 2, 2)]);
        // 载荷与缓冲同为 BGRA：原样落盘，不换通道
        assert_eq!(&buf.data[0..4], &[0x33, 0x22, 0x11, 0xff]);
    }

    #[test]
    fn 尺寸变化重建缓冲() {
        let mut buf = FrameBuffer::new();
        let payload = frame(2, 2, Rect::new(0, 0, 2, 2), [1, 2, 3, 0xff]);
        buf.apply(&payload);
        assert_eq!((buf.width, buf.height), (2, 2));
        let payload = frame(4, 4, Rect::new(0, 0, 2, 2), [4, 5, 6, 0xff]);
        buf.apply(&payload);
        assert_eq!((buf.width, buf.height), (4, 4));
        assert_eq!(buf.data.len(), 4 * 4 * 4);
    }

    #[test]
    fn 空载荷不报错() {
        let mut buf = FrameBuffer::new();
        assert!(buf.apply(&[]).is_none());
        assert!(buf.apply(&[0, 0, 0, 0, 0, 0]).is_none());
    }
}

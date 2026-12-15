//! 快速画面缩放：把 BGRA 画面缩放到窗口客户区大小。
//!
//! Windows 上 GDI 的平滑缩放（`HALFTONE`）整幅要 ~28ms（1280×800 → 1800×982，
//! 见 `docs/explanation/design/remote-desktop-performance-design.md` §13.2），
//! 每一帧都把 UI 线程占住近 30ms，画面明显卡顿、鼠标拖动发木。这里在 Rust
//! 里做双线性缩放（按行分给几个线程），再用 1:1 的 `SRCCOPY` 贴到窗口——
//! 缩放本身从 ~28ms 降到 1~2ms，而且没有 HALFTONE 的抖动图案。
//!
//! 只处理不透明的 32 位 BGRA（GDI 的 DIB / 解码结果都是这个布局）：
//! 每像素 4 字节，内存序 B,G,R,X。插值只算 B/G/R，alpha 一律写满 255。

/// 目标坐标 → 源坐标的采样点（8 位定点权重）
#[derive(Clone, Copy)]
struct AxisSample {
    i0: usize,
    i1: usize,
    /// 0..=256：`i1` 的权重，`i0` 的权重是 `256 - w`
    w: u32,
}

/// 一个方向上的采样表（最近邻线性插值）
fn axis_table(dst_len: usize, src_len: usize) -> Vec<AxisSample> {
    let mut out = Vec::with_capacity(dst_len);
    let ratio = src_len as f64 / dst_len as f64;
    for i in 0..dst_len {
        // 像素中心对齐：目标像素中心映射到源像素中心
        let f = ((i as f64 + 0.5) * ratio - 0.5).max(0.0);
        let i0 = (f.floor() as usize).min(src_len - 1);
        let i1 = (i0 + 1).min(src_len - 1);
        let w = (((f - i0 as f64) * 256.0).round() as i32).clamp(0, 256) as u32;
        out.push(AxisSample { i0, i1, w });
    }
    out
}

/// 取一个 BGRA 像素（按 u32 读入，小端内存序 B,G,R,X）
#[inline]
fn px(src: &[u8], offset: usize) -> u32 {
    u32::from_ne_bytes([
        src[offset],
        src[offset + 1],
        src[offset + 2],
        src[offset + 3],
    ])
}

/// 按权重混合四个像素，输出一个 BGRA 像素（alpha 顶满）
///
/// 权重是 8 位定点，两两相乘后是 16 位（最大 256×256 = 65536），
/// 累加后右移 16 位并补上舍入项。
#[inline]
fn blend(p00: u32, p01: u32, p10: u32, p11: u32, w00: u32, w01: u32, w10: u32, w11: u32) -> u32 {
    let b = (((p00 & 0xff) * w00
        + (p01 & 0xff) * w01
        + (p10 & 0xff) * w10
        + (p11 & 0xff) * w11
        + 32768)
        >> 16)
        & 0xff;
    let g = ((((p00 >> 8) & 0xff) * w00
        + ((p01 >> 8) & 0xff) * w01
        + ((p10 >> 8) & 0xff) * w10
        + ((p11 >> 8) & 0xff) * w11
        + 32768)
        >> 16)
        & 0xff;
    let r = ((((p00 >> 16) & 0xff) * w00
        + ((p01 >> 16) & 0xff) * w01
        + ((p10 >> 16) & 0xff) * w10
        + ((p11 >> 16) & 0xff) * w11
        + 32768)
        >> 16)
        & 0xff;
    b | (g << 8) | (r << 16) | 0xff00_0000
}

/// 缩一段目标行（`ys` 是纵向采样表，`row_start`/`row_count` 是这批要写的目标行）
///
/// `dst_stride` 是目标每行占的像素数（≥ 采样表长度）：写进比目标更大
/// 的缓存 DIB 时，行与行之间隔着 DIB 自己的行跨度。
fn scale_rows(
    src: &[u8],
    sw: usize,
    xs: &[AxisSample],
    ys: &[AxisSample],
    dst: &mut [u8],
    dst_stride: usize,
    row_start: usize,
    row_count: usize,
) {
    for row in 0..row_count {
        let y = ys[row_start + row];
        let wy = y.w;
        let wy0 = 256 - wy;
        let row0 = y.i0 * sw * 4;
        let row1 = y.i1 * sw * 4;
        let out_row = row * dst_stride * 4;
        for (x, xa) in xs.iter().enumerate() {
            let wx = xa.w;
            let wx0 = 256 - wx;
            let w00 = wx0 * wy0;
            let w01 = wx * wy0;
            let w10 = wx0 * wy;
            let w11 = wx * wy;
            let o00 = row0 + xa.i0 * 4;
            let o01 = row0 + xa.i1 * 4;
            let o10 = row1 + xa.i0 * 4;
            let o11 = row1 + xa.i1 * 4;
            let p = blend(
                px(src, o00),
                px(src, o01),
                px(src, o10),
                px(src, o11),
                w00,
                w01,
                w10,
                w11,
            );
            let o = out_row + x * 4;
            dst[o..o + 4].copy_from_slice(&p.to_ne_bytes());
        }
    }
}

/// 一组固定的源/目标尺寸对应的采样表（横向、纵向各一张）
///
/// 画面尺寸没变时每帧都在算同一组坐标映射；把采样表留在平台视图里
/// 跨帧复用，省掉每帧两次 `axis_table` 的浮点循环与分配。
pub struct Sampler {
    sw: usize,
    sh: usize,
    dw: usize,
    dh: usize,
    xs: Vec<AxisSample>,
    ys: Vec<AxisSample>,
}

impl Sampler {
    /// 源 `sw×sh` → 目标 `dw×dh` 的采样表；尺寸为 0 返回 None
    pub fn new(sw: usize, sh: usize, dw: usize, dh: usize) -> Option<Self> {
        if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
            return None;
        }
        Some(Self {
            sw,
            sh,
            dw,
            dh,
            xs: axis_table(dw, sw),
            ys: axis_table(dh, sh),
        })
    }

    /// 是否正好是这组尺寸
    pub fn matches(&self, sw: usize, sh: usize, dw: usize, dh: usize) -> bool {
        self.sw == sw && self.sh == sh && self.dw == dw && self.dh == dh
    }

    /// 按采样表把 `src` 缩放到 `dst`（缓冲不够直接返回）
    ///
    /// 目标按行紧排（每行 `dw` 像素）；写进更大的缓存 DIB 用
    /// [`Sampler::apply_with_stride`]。
    pub fn apply(&self, src: &[u8], dst: &mut [u8]) {
        self.apply_with_stride(src, dst, self.dw);
    }

    /// 按采样表缩放，目标每行占 `dst_stride` 个像素（≥ `dw`）
    ///
    /// 只写每行的前 `dw` 个像素，行尾多出来的部分是缓存 DIB 的留白。
    /// 缓冲不够或行跨度太小时直接返回。
    ///
    /// 大图按行拆给多个线程并行处理（最多 4 条），小图直接单线程。
    pub fn apply_with_stride(&self, src: &[u8], dst: &mut [u8], dst_stride: usize) {
        let (sw, sh, dw, dh) = (self.sw, self.sh, self.dw, self.dh);
        if dst_stride < dw || src.len() < sw * sh * 4 || dst.len() < dst_stride * dh * 4 {
            return;
        }
        let threads = if dw * dh < 64_000 { 1 } else { worker_threads() };
        let stride_bytes = dst_stride * 4;
        let total = dh * stride_bytes;
        if threads <= 1 {
            scale_rows(
                src,
                sw,
                &self.xs,
                &self.ys,
                &mut dst[..total],
                dst_stride,
                0,
                dh,
            );
            return;
        }
        let rows_per = dh.div_ceil(threads);
        std::thread::scope(|scope| {
            let mut start = 0usize;
            let mut rest = &mut dst[..total];
            while start < dh {
                let count = rows_per.min(dh - start);
                let chunk_len = count * stride_bytes;
                let (chunk, tail) = rest.split_at_mut(chunk_len);
                let xs_ref = &self.xs;
                let ys_ref = &self.ys;
                scope.spawn(move || {
                    scale_rows(src, sw, xs_ref, ys_ref, chunk, dst_stride, start, count);
                });
                rest = tail;
                start += count;
            }
        });
    }
}

/// 缩放用的并行线程数（最多 4 条；只查一次，避免每帧调系统接口）
fn worker_threads() -> usize {
    static CORES: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CORES.get_or_init(|| {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(4)
    })
}

/// 把 BGRA 画面 `src`（`sw×sh`）双线性缩放到 `dst`（`dw×dh`）
///
/// 两个缓冲都必须至少有 `宽×高×4` 字节；尺寸为 0 或缓冲不够时直接返回。
/// 每帧都缩同一组尺寸的场景请用 [`Sampler`] 复用采样表。
pub fn bilinear_bgra(src: &[u8], sw: usize, sh: usize, dst: &mut [u8], dw: usize, dh: usize) {
    let Some(sampler) = Sampler::new(sw, sh, dw, dh) else {
        return;
    };
    sampler.apply(src, dst);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: usize, h: usize, b: u8, g: u8, r: u8) -> Vec<u8> {
        let mut out = Vec::with_capacity(w * h * 4);
        for _ in 0..w * h {
            out.extend_from_slice(&[b, g, r, 0]);
        }
        out
    }

    #[test]
    fn 尺寸不变时逐像素一致() {
        let src = vec![
            1u8, 2, 3, 255, 4, 5, 6, 255, 7, 8, 9, 255, 10, 11, 12, 255,
        ];
        let mut dst = vec![0u8; 16];
        bilinear_bgra(&src, 2, 2, &mut dst, 2, 2);
        assert_eq!(dst[0..3], [1, 2, 3]);
        assert_eq!(dst[4..7], [4, 5, 6]);
        assert_eq!(dst[8..11], [7, 8, 9]);
        assert_eq!(dst[12..15], [10, 11, 12]);
    }

    #[test]
    fn 纯色缩放后颜色不变且alpha顶满() {
        let src = solid(8, 8, 0x12, 0x34, 0x56);
        let mut dst = vec![0u8; 4 * 4 * 4];
        bilinear_bgra(&src, 8, 8, &mut dst, 4, 4);
        for p in dst.chunks_exact(4) {
            assert_eq!(&p[0..3], &[0x12, 0x34, 0x56]);
            assert_eq!(p[3], 0xff);
        }
    }

    #[test]
    fn 放大时做平滑插值() {
        // 2×1：左黑右白，放大成 4×1：中间两个应落在灰阶之间
        let mut src = Vec::new();
        src.extend_from_slice(&[0, 0, 0, 255]);
        src.extend_from_slice(&[255, 255, 255, 255]);
        let mut dst = vec![0u8; 4 * 4];
        bilinear_bgra(&src, 2, 1, &mut dst, 4, 1);
        // 首尾接近原色，中间两像素介于黑白之间（不是非黑即白）
        assert!(dst[0] < 32, "最左应接近黑：{}", dst[0]);
        assert!(dst[12] > 223, "最右应接近白：{}", dst[12]);
        for x in [1, 2] {
            let v = dst[x * 4];
            assert!(v > 16 && v < 240, "中间像素应被插值：x={x} v={v}");
        }
    }

    #[test]
    fn 可按行跨度写进更大的缓存缓冲() {
        // 源 2×2 纯红 → 目标 2×2，但缓存 DIB 每行占 5 像素（写入跨度 5）
        let src = solid(2, 2, 10, 20, 30);
        let stride = 5usize;
        // 留白填成哨兵值，验证不会被写到
        let mut dst = vec![0xEEu8; stride * 2 * 4];
        let sampler = Sampler::new(2, 2, 2, 2).expect("尺寸合法");
        sampler.apply_with_stride(&src, &mut dst, stride);
        for row in 0..2 {
            for col in 0..2 {
                let o = (row * stride + col) * 4;
                assert_eq!(&dst[o..o + 3], &[10, 20, 30], "第 {row} 行第 {col} 列");
                assert_eq!(dst[o + 3], 0xff);
            }
            // 行尾留白保持哨兵值
            let tail = (row * stride + 2) * 4;
            assert!(dst[tail..tail + 12].iter().all(|&b| b == 0xEE));
        }
    }

    #[test]
    fn 行跨度不足时不写越界() {
        let src = solid(2, 2, 1, 2, 3);
        let mut dst = vec![0u8; 4 * 2 * 4];
        let sampler = Sampler::new(2, 2, 2, 2).expect("尺寸合法");
        // 目标宽 2 像素但跨度只给 1：直接返回，不写缓冲
        sampler.apply_with_stride(&src, &mut dst, 1);
        assert!(dst.iter().all(|&b| b == 0));
    }
}

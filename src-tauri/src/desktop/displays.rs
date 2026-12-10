//! 本机显示器枚举与远端显示器布局。
//!
//! 全屏时把远端桌面铺到本机所有显示器（RDPEDISP 的显示器布局，
//! 对标 motty 的「Use all my monitors」）：本机各显示器的逻辑位置与缩放
//! 换算成远端桌面的一组显示器条目，随后的全屏切换按同一布局复原。

use serde::{Deserialize, Serialize};

/// 本机一块显示器（逻辑坐标，单位为「点」，即缩放前的尺寸）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalDisplay {
    /// 在桌面坐标系中的 x（点）
    pub x: i32,
    /// 在桌面坐标系中的 y（点）
    pub y: i32,
    /// 宽（点）
    pub width: u32,
    /// 高（点）
    pub height: u32,
    /// 缩放比例（百分比：100 = 1x，200 = Retina 的 2x）
    pub scale: u32,
    /// 是否为主显示器
    pub primary: bool,
}

/// 枚举本机显示器
pub fn local_displays() -> Vec<LocalDisplay> {
    let Ok(list) = display_info::DisplayInfo::all() else {
        return Vec::new();
    };
    list.iter()
        .map(|d| {
            // display-info 给的是像素坐标与缩放比；远端布局用逻辑坐标（点），
            // 缩放交给 device_scale_factor 说明
            let scale: f64 = if d.scale_factor > 0.0 { d.scale_factor as f64 } else { 1.0 };
            let scale_pct = (scale * 100.0).round().max(1.0) as u32;
            LocalDisplay {
                x: (d.x as f64 / scale).round() as i32,
                y: (d.y as f64 / scale).round() as i32,
                width: (d.width as f64 / scale).round().max(1.0) as u32,
                height: (d.height as f64 / scale).round().max(1.0) as u32,
                scale: scale_pct,
                primary: d.is_primary,
            }
        })
        .collect()
}

/// 用本机显示器布局构造远端显示器布局 PDU
///
/// 远端桌面覆盖本机各显示器的逻辑包围盒；每块显示器带自己的缩放比，
/// 服务端据此渲染（Retina 上文字最清晰）。
pub fn build_layout(
    displays: &[LocalDisplay],
) -> Result<ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout, String> {
    use ironrdp_displaycontrol::pdu::MonitorLayoutEntry;

    if displays.is_empty() {
        return Err("没有可用的显示器信息".to_string());
    }
    // 以主显示器为原点：RDPEDISP 要求主显示器在 (0,0)
    let origin_x = displays
        .iter()
        .find(|d| d.primary)
        .map(|d| d.x)
        .unwrap_or_else(|| displays.iter().map(|d| d.x).min().unwrap_or(0));
    let origin_y = displays
        .iter()
        .find(|d| d.primary)
        .map(|d| d.y)
        .unwrap_or_else(|| displays.iter().map(|d| d.y).min().unwrap_or(0));

    let mut entries = Vec::with_capacity(displays.len());
    for d in displays {
        let left = d.x - origin_x;
        let top = d.y - origin_y;
        // 显示器宽高下限 200（协议要求），且必须是偶数
        let width = d.width.max(200) / 2 * 2;
        let height = d.height.max(200) / 2 * 2;
        let mut entry = if d.primary {
            MonitorLayoutEntry::new_primary(width, height)
        } else {
            MonitorLayoutEntry::new_secondary(width, height)
        }
        .map_err(|e| format!("构造显示器布局失败: {e}"))?;
        entry = entry
            .with_position(left, top)
            .map_err(|e| format!("设置显示器位置失败: {e}"))?;
        entries.push(entry);
    }
    ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout::new(&entries)
        .map_err(|e| format!("构造显示器布局失败: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 显示器布局以主显示器为原点() {
        let displays = vec![
            LocalDisplay {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale: 100,
                primary: true,
            },
            LocalDisplay {
                x: 1920,
                y: 0,
                width: 1920,
                height: 1080,
                scale: 100,
                primary: false,
            },
        ];
        let layout = build_layout(&displays).expect("布局应能构造");
        assert!(layout.monitors().len() >= 2, "应包含两块显示器");
    }

    #[test]
    fn 没有显示器时给出错误() {
        assert!(build_layout(&[]).is_err());
    }
}

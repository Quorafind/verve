//! 橡皮擦按绘制顺序命中。选取和高亮共用同一套裁剪、变换与伪元素处理。

use super::pick_element;
use verve_dom::{NodeId, Rect, Snapshot};
use verve_layout::{Affine2D, DisplayList, PaintItem};

/// 使用当前画面对应的滚动量。坐标单位是网页视口内的逻辑像素。
pub fn pick_at(
    snapshot: &Snapshot,
    list: &DisplayList,
    offset: &dyn Fn(NodeId) -> Option<[f32; 2]>,
    viewport: Rect,
    point: [f32; 2],
) -> Option<(NodeId, Rect)> {
    if !viewport.contains(point[0], point[1]) {
        return None;
    }
    let items = list.placed_within(offset, viewport);
    let mut match_at = None;
    for (at, item) in items.iter().enumerate().rev() {
        let is_box = matches!(item.item, PaintItem::Hitbox { .. });
        if !is_box && !matches!(item.item, PaintItem::Glyphs { .. }) {
            continue;
        }
        let Some((hit, rect)) = crate::geometry::source(&items, at) else {
            continue;
        };
        let Some(clipped) = item
            .clip
            .map_or(Some(rect), |clip| clip.intersection(&rect))
        else {
            continue;
        };
        let transform = item.transform.map(|m| Affine2D { m }).unwrap_or_default();
        let Some(inverse) = transform.inverse() else {
            continue;
        };
        let [x, y] = inverse.map_point(point[0], point[1]);
        if !clipped.contains(x, y) {
            continue;
        }
        let source = snapshot
            .pseudo_source(hit)
            .map_or(hit, |(source, _)| source);
        let node = pick_element(&snapshot.dom, source);
        if !is_box
            && (item.opacity == 0.
                || node.and_then(|id| snapshot.style(id, "pointer-events")) == Some("none"))
        {
            continue;
        }
        // 行内链接可能只有字形；若下方命中框属于同一元素，展示将隐藏的完整区域。
        if let Some((text, _)) = match_at {
            if !is_box {
                continue;
            }
            if Some(text) != node {
                return match_at;
            }
        }
        match_at = Some((node?, transform.map_rect(clipped)));
        if is_box {
            break;
        }
    }
    match_at
}

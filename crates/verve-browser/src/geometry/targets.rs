//! 为当前视口建立一次命中索引。画面以外的元素不参与查找；对每个候选点只查
//! 对应水平带的可见片段，避免对页面上每个元素重复扫描全量显示清单。

use std::collections::HashMap;

use verve_webview::plan::viewport_contains;

use super::{Affine2D, Dom, NodeId, Rect, action_owner, disabled, interactive};

const BANDS: usize = 32;

struct Hit {
    node: NodeId,
    local: Rect,
    area: Rect,
    inverse: Affine2D,
    text: bool,
    shown: bool,
}

pub(super) struct Targets {
    viewport: [f32; 2],
    corners: [f32; 4],
    hits: Vec<Hit>,
    bands: [Vec<usize>; BANDS],
    fragments: HashMap<NodeId, Vec<usize>>,
}

impl Targets {
    pub(super) fn new(port: Rect, corners: [f32; 4]) -> Self {
        Self {
            viewport: [port.width, port.height],
            corners,
            hits: Vec::new(),
            bands: std::array::from_fn(|_| Vec::new()),
            fragments: HashMap::new(),
        }
    }

    fn band(&self, y: f32) -> usize {
        ((y / self.viewport[1] * BANDS as f32) as usize).min(BANDS - 1)
    }

    /// 先与矩形视口相交，再取区域内最靠近视口中心的点排除完全落在圆角外的元素。
    pub(super) fn intersects_viewport(&self, rect: Rect) -> bool {
        let [w, h] = self.viewport;
        let x = (w * 0.5).clamp(rect.x, rect.x + rect.width);
        let y = (h * 0.5).clamp(rect.y, rect.y + rect.height);
        viewport_contains(self.viewport, self.corners, [x, y])
    }

    pub(super) fn add(
        &mut self,
        node: NodeId,
        local: Rect,
        area: Rect,
        transform: Affine2D,
        text: bool,
        shown: bool,
    ) {
        let Some(inverse) = transform.inverse() else {
            return;
        };
        let index = self.hits.len();
        self.hits.push(Hit {
            node,
            local,
            area,
            inverse,
            text,
            shown,
        });
        for band in self.band(area.y)..=self.band(area.y + area.height) {
            self.bands[band].push(index);
        }
        self.fragments.entry(node).or_default().push(index);
    }

    /// 行内文字位于其背景命中框之上，但后绘制的覆盖层优先。透明层也会吞掉指针；
    /// 不可把它当作可点击内容或直接穿过它。
    fn hit(&self, [x, y]: [f32; 2]) -> Option<NodeId> {
        if !viewport_contains(self.viewport, self.corners, [x, y]) {
            return None;
        }
        let mut text = None;
        for &index in self.bands[self.band(y)].iter().rev() {
            let hit = &self.hits[index];
            if !hit.area.contains(x, y) {
                continue;
            }
            let [u, v] = hit.inverse.map_point(x, y);
            if !hit.local.contains(u, v) {
                continue;
            }
            if !hit.text {
                let top = text.unwrap_or(hit);
                return top.shown.then_some(top.node);
            }
            text.get_or_insert(hit);
        }
        None
    }

    pub(super) fn point(
        &self,
        dom: &Dom,
        node: NodeId,
        area: Rect,
        at: Option<[f32; 2]>,
    ) -> Option<(NodeId, [f32; 2])> {
        let actionable = dom.get(node).is_some_and(interactive);
        let check = |point: [f32; 2]| {
            if !area.contains(point[0], point[1]) {
                return None;
            }
            let target = self.hit(point)?;
            if target == node {
                return Some((target, point));
            }
            // 允许按钮内的图标、文字正常冒泡，不得替父容器按下另一个可操作控件。
            if !actionable || disabled(dom, target) {
                return None;
            }
            (action_owner(dom, target) == Some(node)).then_some((target, point))
        };
        if let Some(at) = at {
            return check(at);
        }
        // 拆行链接的并集中心常落在空隙里；分别搜索并集和各绘制片段的中心、四边及四角。
        let fragments = self
            .fragments
            .get(&node)
            .into_iter()
            .flatten()
            .map(|&id| self.hits[id].area)
            .filter(|&bounds| bounds != area);
        for bounds in std::iter::once(area).chain(fragments) {
            for [u, v] in [
                [0.5, 0.5],
                [0.1, 0.5],
                [0.9, 0.5],
                [0.5, 0.1],
                [0.5, 0.9],
                [0.1, 0.1],
                [0.9, 0.1],
                [0.1, 0.9],
                [0.9, 0.9],
            ] {
                let point = [bounds.x + bounds.width * u, bounds.y + bounds.height * v];
                if let Some(found) = check(point) {
                    return Some(found);
                }
            }
        }
        None
    }
}

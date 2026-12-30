//! 局部更新纯平移子树的视觉坐标。层叠上下文和剪裁仍由完整绘制流程决定。

use std::sync::{Arc, OnceLock};

use verve_dom::Rect;
use verve_dom::fxhash::FxHashMap;

use crate::engine::State;
use crate::place::clamp_scroll_offset;
use crate::transform::Mat4;

/// 只在视口与绘制坐标相同的情况下复用定位。inset 调用方另行检查页面范围。
pub(super) fn reusable(state: &State) -> bool {
    state.placed_fresh
        && !state.painted_stale
        && !state.sticky
        && state.scrollers.boxes.iter().all(|&i| {
            let wanted = state
                .scroll
                .get(&state.tree.boxes[i].node)
                .copied()
                .unwrap_or_default();
            let (offset, _, size) =
                clamp_scroll_offset(&state.tree, &state.laid, &state.scrollers, i, wanted);
            offset == [0.; 2]
                && state.painted.offset_of(i) == offset
                && state.offset_of(i) == offset
                && state.is_frame(i) == state.painted.is_frame(i)
                && state.painted.content_of(i) == size
        })
}

fn translation(state: &State, index: usize) -> Option<[f32; 2]> {
    // 其他分支的变换不会影响本次平移。旧变换若在本分支上，必须完整
    // 重新放置，才能在切回纯平移时移除旧的变换矩阵。
    if state.painted.transform_of(index).is_some() {
        return None;
    }
    let Some(transform) = state.tree.boxes[index].props.transform() else {
        return Some([0.; 2]);
    };
    let [w, h] = state.laid.size[index];
    let matrix = transform.resolve_mat4(w, h);
    let (x, y) = (matrix.m[12], matrix.m[13]);
    // 近似单位矩阵在多层复合时仍可能缩放后代，必须精确匹配。
    (x.is_finite() && y.is_finite() && matrix.m == Mat4::translate3d(x, y, 0.).m).then_some([x, y])
}

/// 从新的布局和样式重新算绝对坐标，避免连续动画的浮点误差累积。
fn moved_rects(state: &State, roots: &[usize]) -> Option<FxHashMap<usize, Rect>> {
    let mut rects = FxHashMap::<usize, Rect>::default();
    let mut stack = roots.to_vec();
    // 盒索引按父先子后排列，嵌套变更只展开最外层一次。
    stack.sort_unstable_by(|a, b| b.cmp(a));
    while let Some(i) = stack.pop() {
        if rects.contains_key(&i) {
            continue;
        }
        let [x, y] = state.laid.origin[i];
        let [w, h] = state.laid.size[i];
        let [dx, dy] = translation(state, i)?;
        let (left, top) = match state.tree.boxes[i].parent() {
            Some(p) => {
                let parent = if let Some(rect) = rects.get(&p) {
                    rect
                } else {
                    let mut ancestor = Some(p);
                    while let Some(a) = ancestor {
                        translation(state, a)?;
                        ancestor = state.tree.boxes[a].parent();
                    }
                    &state.painted.rect[p]
                };
                let [px, py] = state.laid.origin[p];
                (parent.x + (x - px), parent.y + (y - py))
            }
            None => {
                let [top, _, _, left] = state.tree.viewport_gutters;
                (x + left, y + top)
            }
        };
        rects.insert(i, Rect::new(left + dx, top + dy, w, h));
        for &child in state.tree.children(i) {
            let child = child as usize;
            if state.tree.boxes[child].parent() != Some(i) {
                return None;
            }
            stack.push(child);
        }
    }
    Some(rects)
}

/// 不改动布局输入或滚动状态。任何不支持的情况在写回前转回完整 place。
pub(crate) fn try_place(state: &mut State, roots: &[usize]) -> bool {
    if roots.is_empty() || !reusable(state) {
        return false;
    }
    let Some(rects) = moved_rects(state, roots) else {
        return false;
    };
    state.located = OnceLock::new();
    let placed = Arc::make_mut(&mut state.painted);
    for (i, rect) in rects {
        placed.rect[i] = rect;
        placed.paint_rect[i] = rect;
    }
    true
}

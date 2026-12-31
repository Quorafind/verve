//! From document space to the screen: scroll offsets, sticky boxes, `transform` translations and
//! the clips of the boxes above.
//!
//! The layout is done once per document change; this runs again whenever something scrolls, which
//! moves boxes and nothing else.
//!
//! Two sets of rectangles come out. `rect` is where a box is on the screen, scrolling included:
//! what a script reads. `paint_rect` is where it is in the *frame* it is painted in. A scroll
//! container that a person can scroll (a *frame*) is painted once for any offset: what is inside
//! it is placed as if it, and every frame outside it, were not scrolled, and the replay moves it by
//! the offset. A container that cannot be scrolled by hand has its offset in the positions.

use std::collections::HashMap;

use verve_dom::fxhash::FxHashMap;
use verve_dom::{NodeId, Rect};

use crate::display_list::StickyItem;
use crate::layout::{Laid, counted_boxes, extent_of};
use crate::props::{Clip, Position};
use crate::transform::{Affine2D, Mat4, compose_3d_child};
use crate::tree::BoxTree;

/// Per-scroller clamped offset, scrollable content size, and whether it is a scroll frame.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct ScrollerState {
    pub offset: [f32; 2],
    pub content: [f32; 2],
    pub frame: bool,
}

/// Sparse scroll offsets and frame flags for scroll containers (`index -> (offset, is_frame)`).
pub(crate) type ScrollMap = FxHashMap<u32, ([f32; 2], bool)>;

/// Where every box is on the screen, and how far each scroll container is scrolled.
#[derive(Clone)]
pub(crate) struct Placed {
    /// The border box of each box, in viewport coordinates.
    pub rect: Vec<Rect>,
    /// The border box of each box as the display list has it: in the space of the frames it is
    /// inside, each taken at offset zero.
    pub paint_rect: Vec<Rect>,
    /// Non-translation 2D affine transform of each box in its scroll frame's space (sparse).
    pub transforms: FxHashMap<u32, [f32; 6]>,
    /// Clamped scroll offset, content extent, and frame flag for each scrolling box (sparse).
    pub scrollers: FxHashMap<u32, ScrollerState>,
    /// Non-zero sticky shifts (sparse; empty when no sticky boxes exist).
    pub sticky: FxHashMap<u32, [f32; 2]>,
    /// Dynamic sticky constraints evaluated on replay via [`crate::display_list::PaintItem::PushSticky`].
    pub dynamic_sticky: FxHashMap<u32, StickyItem>,
    /// Whether any sticky box fell back to static baking into `paint_rect`.
    pub has_static_sticky: bool,
}

impl Placed {
    /// Whether the box has a scroll offset of its own: a clipping box, or the page.
    pub(crate) fn scrolls(&self, tree: &BoxTree, index: usize) -> bool {
        scrolls(tree, index)
    }

    #[inline]
    pub(crate) fn is_frame(&self, index: usize) -> bool {
        self.scrollers
            .get(&(index as u32))
            .is_some_and(|state| state.frame)
    }

    #[inline]
    pub(crate) fn offset_of(&self, index: usize) -> [f32; 2] {
        self.scrollers
            .get(&(index as u32))
            .map_or([0.; 2], |state| state.offset)
    }

    #[inline]
    pub(crate) fn content_of(&self, index: usize) -> [f32; 2] {
        self.scrollers
            .get(&(index as u32))
            .map_or([0.; 2], |state| state.content)
    }

    #[inline]
    pub(crate) fn transform_of(&self, index: usize) -> Option<[f32; 6]> {
        self.transforms.get(&(index as u32)).copied()
    }

    #[inline]
    pub(crate) fn dynamic_sticky_of(&self, index: usize) -> Option<&StickyItem> {
        self.dynamic_sticky.get(&(index as u32))
    }

    /// Snapshots per-scroller `(offset, is_frame)` pairs for [`crate::engine::State`].
    pub(crate) fn scroll_map(&self) -> ScrollMap {
        self.scrollers
            .iter()
            .map(|(&idx, state)| (idx, (state.offset, state.frame)))
            .collect()
    }

    /// Whether the set of scroll frames matches `other`.
    pub(crate) fn same_frames(&self, other: &ScrollMap) -> bool {
        self.scrollers
            .iter()
            .all(|(&idx, state)| state.frame == other.get(&idx).is_some_and(|&(_, frame)| frame))
            && other.iter().all(|(&idx, &(_, frame))| {
                !frame || self.scrollers.get(&idx).is_some_and(|state| state.frame)
            })
    }
}

/// Whether the box has a scroll offset of its own: a scroll container, or the page.
pub(crate) fn scrolls(tree: &BoxTree, index: usize) -> bool {
    tree.boxes[index].props.is_scroll_container() || Some(index) == tree.html
}

/// The boxes that scroll (a clipping box, or the page), and how big the page's content is: what a
/// scroll asks of a layout and does not change. Worked out once for each layout, so a scroll
/// looks at the few boxes that scroll and not at every box of the page.
pub(crate) struct Scrollers {
    /// The indices of the boxes that scroll, in tree order.
    pub boxes: Vec<usize>,
    /// The boxes the page's content is made of (see [`counted_boxes`]).
    counted: Vec<usize>,
    page: [f32; 2],
}

impl Scrollers {
    /// 内容范围由布局决定，滚动只改变视口位置。根元素使用整页范围。
    pub(crate) fn content_size(&self, tree: &BoxTree, laid: &Laid, index: usize) -> [f32; 2] {
        if Some(index) == tree.html {
            self.page
        } else {
            laid.scroll_size(index)
        }
    }

    pub(crate) fn of(tree: &BoxTree, laid: &Laid) -> Self {
        let counted = counted_boxes(tree);
        Self {
            boxes: (0..tree.boxes.len())
                .filter(|index| scrolls(tree, *index))
                .collect(),
            page: extent_of(tree, laid, &counted),
            counted,
        }
    }

    /// Whether the page's content reaches as far in `laid` as it did.
    pub(crate) fn same_page(&self, tree: &BoxTree, laid: &Laid) -> bool {
        extent_of(tree, laid, &self.counted) == self.page
    }

    /// The same for a layout of the same boxes and styles, which only moved and resized them:
    /// only how far the page reaches is worked out again.
    pub(crate) fn laid_again(self, tree: &BoxTree, laid: &Laid) -> Self {
        Self {
            page: extent_of(tree, laid, &self.counted),
            ..self
        }
    }

    /// Remaps box indices in place after an isolated subtree splice `old_start..old_end` ->
    /// `new_len` inside `container`. Returns `false` if any scroller or page-extent contributor
    /// was inside the replaced range or introduced in the new subtree.
    pub(crate) fn try_splice_subtree(
        &mut self,
        tree: &BoxTree,
        old_start: usize,
        old_end: usize,
        new_len: usize,
    ) -> bool {
        let new_end = old_start + new_len;
        if self
            .boxes
            .iter()
            .any(|&idx| (old_start..old_end).contains(&idx))
            || self
                .counted
                .iter()
                .any(|&idx| (old_start..old_end).contains(&idx))
            || (old_start..new_end).any(|idx| scrolls(tree, idx))
        {
            return false;
        }
        let delta = new_len as isize - (old_end - old_start) as isize;
        if delta != 0 {
            for idx in &mut self.boxes {
                if *idx >= old_end {
                    *idx = (*idx as isize + delta) as usize;
                }
            }
            for idx in &mut self.counted {
                if *idx >= old_end {
                    *idx = (*idx as isize + delta) as usize;
                }
            }
        }
        true
    }
}

impl Placed {
    /// Updates `rect`, `paint_rect`, and `container`'s scroller state in place after an isolated
    /// subtree splice `old_start..old_end` -> `new_len` inside `container`. Returns `false` when
    /// transforms, sticky boxes, or a scroll-frame status change require a full [`place`].
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn try_splice_subtree(
        &mut self,
        tree: &BoxTree,
        laid: &Laid,
        scrollers: &Scrollers,
        wanted: &HashMap<NodeId, [f32; 2]>,
        container: usize,
        old_start: usize,
        old_end: usize,
        new_len: usize,
    ) -> bool {
        if !self.transforms.is_empty()
            || !self.sticky.is_empty()
            || !self.dynamic_sticky.is_empty()
            || self.has_static_sticky
        {
            return false;
        }
        let new_end = old_start + new_len;
        if (old_start..new_end).any(|idx| {
            let props = &tree.boxes[idx].props;
            props.position == Position::Sticky || props.transform().is_some()
        }) {
            return false;
        }
        let delta = new_len as isize - (old_end - old_start) as isize;
        if delta != 0 && !self.scrollers.is_empty() {
            let old_map = std::mem::take(&mut self.scrollers);
            self.scrollers = old_map
                .into_iter()
                .map(|(k, v)| {
                    let idx = k as usize;
                    let next = if idx >= old_end {
                        (idx as isize + delta) as u32
                    } else {
                        k
                    };
                    (next, v)
                })
                .collect();
        }
        if scrolls(tree, container) {
            let (offset, most, content) = scroll_of(tree, laid, scrollers, wanted, container);
            let frame = is_frame(tree, container, most);
            let prev_frame = self.is_frame(container);
            if frame != prev_frame {
                return false;
            }
            self.scrollers.insert(
                container as u32,
                ScrollerState {
                    offset,
                    content,
                    frame,
                },
            );
        }
        let zero = Rect::new(0., 0., 0., 0.);
        self.rect
            .splice(old_start..old_end, std::iter::repeat_n(zero, new_len));
        self.paint_rect
            .splice(old_start..old_end, std::iter::repeat_n(zero, new_len));
        // Compute accumulated scrolled-frame shift inherited by `container` from its ancestors.
        let mut container_within = [0.; 2];
        let mut anc = tree.boxes[container].parent();
        while let Some(p) = anc {
            if self.is_frame(p) {
                let off = self.offset_of(p);
                container_within[0] += off[0];
                container_within[1] += off[1];
            }
            anc = tree.boxes[p].parent();
        }
        let child_within = if self.is_frame(container) {
            let off = self.offset_of(container);
            [container_within[0] + off[0], container_within[1] + off[1]]
        } else {
            container_within
        };
        for index in old_start..new_end {
            let (at, _) = natural_origin(tree, laid, self, None, index);
            let size = laid.size[index];
            self.rect[index] = Rect::new(at[0], at[1], size[0], size[1]);
            self.paint_rect[index] = Rect::new(
                at[0] + child_within[0],
                at[1] + child_within[1],
                size[0],
                size[1],
            );
        }
        true
    }
}

/// The scroll offsets in effect, by node, for the scroll containers: `offset` is each scroller's.
pub(crate) fn offsets(
    tree: &BoxTree,
    scrollers: &Scrollers,
    scroll_map: &ScrollMap,
) -> HashMap<NodeId, [f32; 2]> {
    scrollers
        .boxes
        .iter()
        .map(|&index| {
            let off = scroll_map
                .get(&(index as u32))
                .map_or([0.; 2], |&(offset, _)| offset);
            (tree.boxes[index].node, off)
        })
        .collect()
}

/// Where box `index` is on the screen, as `place` puts it, without placing the others: its
/// layout position less what the boxes above it have scrolled, and its translation and theirs.
/// `None` when a box on the way is sticky, whose place depends on the scrollports around it.
pub(crate) fn screen_of(
    tree: &BoxTree,
    laid: &Laid,
    scroll_map: &ScrollMap,
    index: usize,
) -> Option<[f32; 2]> {
    let mut chain = vec![index];
    while let Some(parent) = tree.boxes[*chain.last()?].parent() {
        chain.push(parent);
    }
    let offset_of = |i: usize| {
        scroll_map
            .get(&(i as u32))
            .map_or([0.; 2], |&(offset, _)| offset)
    };
    // From the root down, as `place` goes.
    let mut screen = [0.; 2];
    for &at in chain.iter().rev() {
        let node = &tree.boxes[at];
        if node.props.position == Position::Sticky {
            return None;
        }
        let origin = laid.origin[at];
        let natural = match node.parent() {
            Some(parent) => {
                let p = laid.origin[parent];
                let moved = if Some(parent) == tree.html || node.props.rendered_legend {
                    [0.; 2]
                } else {
                    offset_of(parent)
                };
                [
                    screen[0] + origin[0] - p[0] - moved[0],
                    screen[1] + origin[1] - p[1] - moved[1],
                ]
            }
            None => viewport_origin(tree, at, origin, offset_of),
        };
        let size = laid.size[at];
        screen = match node.props.transform() {
            Some(transform) => {
                let moved = transform.resolve(size[0], size[1]);
                [natural[0] + moved[0], natural[1] + moved[1]]
            }
            None => natural,
        };
    }
    Some(screen)
}

/// One scroll container as `place` makes of it.
pub(crate) struct Scrolled {
    pub index: usize,
    /// How far it is scrolled, clamped to what it can reach.
    pub offset: [f32; 2],
    pub frame: bool,
}

/// What `place` makes of the offsets `wanted` without placing anything: how far each scroll
/// container is scrolled, and whether it is a frame. The other boxes are at `[0, 0]` and are not
/// frames.
pub(crate) fn scrolling(
    tree: &BoxTree,
    laid: &Laid,
    scrollers: &Scrollers,
    wanted: &HashMap<NodeId, [f32; 2]>,
) -> Vec<Scrolled> {
    scrollers
        .boxes
        .iter()
        .map(|&index| {
            let (offset, most, _) = scroll_of(tree, laid, scrollers, wanted, index);
            Scrolled {
                index,
                offset,
                frame: is_frame(tree, index, most),
            }
        })
        .collect()
}

fn viewport_origin(
    tree: &BoxTree,
    index: usize,
    origin: [f32; 2],
    offset_of: impl FnOnce(usize) -> [f32; 2],
) -> [f32; 2] {
    let page = tree
        .html
        .filter(|_| tree.boxes[index].props.position != Position::Fixed)
        .map_or([0.; 2], offset_of);
    let [top, _, _, left] = tree.viewport_gutters;
    [origin[0] + left - page[0], origin[1] + top - page[1]]
}

fn natural_origin(
    tree: &BoxTree,
    laid: &Laid,
    placed: &Placed,
    parent_screen: Option<[f32; 2]>,
    index: usize,
) -> ([f32; 2], [f32; 2]) {
    let node = &tree.boxes[index];
    let origin = laid.origin[index];
    match node.parent() {
        Some(parent) => {
            let p = laid.origin[parent];
            let ps = parent_screen.unwrap_or([placed.rect[parent].x, placed.rect[parent].y]);
            // The page's scroll is already in where the root element is, and a legend is on the
            // border of its fieldset, not in what scrolls.
            let moved = if Some(parent) == tree.html || node.props.rendered_legend {
                [0.; 2]
            } else {
                placed.offset_of(parent)
            };
            let rel = [origin[0] - p[0] - moved[0], origin[1] - p[1] - moved[1]];
            ([ps[0] + rel[0], ps[1] + rel[1]], rel)
        }
        None => {
            let pos = viewport_origin(tree, index, origin, |html| placed.offset_of(html));
            (pos, pos)
        }
    }
}

/// 单个动画使整页进入变换路径时，普通分支仍只需相加坐标。
/// 不用带误差的 is_pure_translation_2d，微小的缩放或透视可能在后代处放大。
#[inline]
fn box_world_matrix(parent: Mat4, offset: [f32; 2], local: Mat4) -> Mat4 {
    let (px, py) = (parent.m[12], parent.m[13]);
    let (dx, dy) = (local.m[12], local.m[13]);
    if parent.m == Mat4::translate3d(px, py, 0.).m && local.m == Mat4::translate3d(dx, dy, 0.).m {
        // 保持 (parent * offset) * local 的舍入次序。
        let x = (px + offset[0]) + dx;
        let y = (py + offset[1]) + dy;
        if x.is_finite() && y.is_finite() {
            return Mat4::translate3d(x, y, 0.);
        }
    }
    compose_3d_child(parent, offset, local, false)
}

/// Places the boxes with the scroll offsets `wanted` (by node, clamped to what each box can
/// scroll to).
#[allow(clippy::too_many_lines)]
pub(crate) fn place(
    tree: &BoxTree,
    laid: &Laid,
    scrollers: &Scrollers,
    wanted: &HashMap<NodeId, [f32; 2]>,
) -> Placed {
    let count = tree.boxes.len();
    let mut scroller_states =
        FxHashMap::with_capacity_and_hasher(scrollers.boxes.len(), Default::default());
    let mut any_scrolled_frame = false;
    for &index in &scrollers.boxes {
        let (offset, most, content) = scroll_of(tree, laid, scrollers, wanted, index);
        let frame = is_frame(tree, index, most);
        if frame && offset != [0.; 2] {
            any_scrolled_frame = true;
        }
        scroller_states.insert(
            index as u32,
            ScrollerState {
                offset,
                content,
                frame,
            },
        );
    }
    let mut placed = Placed {
        rect: Vec::with_capacity(count),
        paint_rect: Vec::with_capacity(count),
        transforms: FxHashMap::default(),
        scrollers: scroller_states,
        sticky: FxHashMap::default(),
        dynamic_sticky: FxHashMap::default(),
        has_static_sticky: false,
    };

    let any_sticky = tree
        .boxes
        .iter()
        .any(|node| node.props.position == Position::Sticky);
    let any_transform = tree
        .boxes
        .iter()
        .any(|node| node.props.transform().is_some());

    // Fast path for the 99% case: no sticky boxes and no transforms. Avoids allocating all 7
    // transient per-box vectors (`subtree_has_mask`, `world`, `screen`, `dynamic_shift`, etc.).
    if !any_sticky && !any_transform {
        let mut inside: Vec<[f32; 2]> = if any_scrolled_frame {
            Vec::with_capacity(count)
        } else {
            Vec::new()
        };
        for index in 0..count {
            let (at, _) = natural_origin(tree, laid, &placed, None, index);
            let size = laid.size[index];
            let within = if any_scrolled_frame {
                let w = frames_within(tree, &placed, &inside, index);
                inside.push(w);
                w
            } else {
                [0.; 2]
            };
            placed.rect.push(Rect::new(at[0], at[1], size[0], size[1]));
            placed.paint_rect.push(Rect::new(
                at[0] + within[0],
                at[1] + within[1],
                size[0],
                size[1],
            ));
        }
        return placed;
    }

    // Full path when sticky boxes or CSS transforms are present.
    let mut subtree_has_mask = if any_sticky {
        let mut flags = vec![false; count];
        for i in (0..count).rev() {
            let paint = &tree.boxes[i].props.paint;
            if paint.mask().is_some() || paint.clip_shape().is_some() {
                flags[i] = true;
            }
            if flags[i]
                && let Some(parent) = tree.boxes[i].parent()
            {
                flags[parent] = true;
            }
        }
        flags
    } else {
        Vec::new()
    };
    let mut inside: Vec<[f32; 2]> = if any_scrolled_frame {
        Vec::with_capacity(count)
    } else {
        Vec::new()
    };
    let mut screen: Vec<[f32; 2]> = Vec::with_capacity(count);
    let mut world: Vec<Mat4> = if any_transform {
        Vec::with_capacity(count)
    } else {
        Vec::new()
    };
    let mut dynamic_shift: Vec<[f32; 2]> = if any_sticky {
        Vec::with_capacity(count)
    } else {
        Vec::new()
    };
    let mut in_dynamic_sticky: Vec<bool> = if any_sticky {
        Vec::with_capacity(count)
    } else {
        Vec::new()
    };
    let mut non_trans_ancestor: Vec<bool> = if any_transform {
        Vec::with_capacity(count)
    } else {
        Vec::new()
    };
    let _ = &mut subtree_has_mask;
    for (index, node) in tree.boxes.iter().enumerate() {
        let parent_screen = node.parent().map(|p| screen[p]);
        let (natural, rel_offset) = natural_origin(tree, laid, &placed, parent_screen, index);
        let mut at = natural;
        let size = laid.size[index];
        let parent_dyn_shift = if any_sticky {
            node.parent().map_or([0.; 2], |p| dynamic_shift[p])
        } else {
            [0.; 2]
        };
        let parent_in_dyn = any_sticky && node.parent().is_some_and(|p| in_dynamic_sticky[p]);
        let parent_non_trans =
            any_transform && node.parent().is_some_and(|p| non_trans_ancestor[p]);
        let mut shift = [0.; 2];
        let mut has_dyn_spec = false;
        if node.props.position == Position::Sticky {
            let held = sticky_item(tree, laid, &placed, &screen, index, natural);
            shift = held.as_ref().map_or([0.; 2], |held| held.shift([0.; 2]));
            at = [at[0] + shift[0], at[1] + shift[1]];
            let my_dyn_spec = held
                .filter(|_| !parent_in_dyn && !parent_non_trans && !subtree_has_mask[index])
                .and_then(|held| try_dynamic_sticky(tree, &placed, index, &held));
            if shift != [0.; 2] {
                placed.sticky.insert(index as u32, shift);
            }
            if let Some(spec) = my_dyn_spec {
                placed.dynamic_sticky.insert(index as u32, spec);
                has_dyn_spec = true;
            } else {
                placed.has_static_sticky = true;
            }
        }
        let my_dyn_shift = if has_dyn_spec {
            [
                parent_dyn_shift[0] + shift[0],
                parent_dyn_shift[1] + shift[1],
            ]
        } else {
            parent_dyn_shift
        };
        if any_sticky {
            dynamic_shift.push(my_dyn_shift);
            in_dynamic_sticky.push(parent_in_dyn || has_dyn_spec);
        }
        let within = if any_scrolled_frame {
            let w = frames_within(tree, &placed, &inside, index);
            inside.push(w);
            w
        } else {
            [0.; 2]
        };
        let visual_rect = if any_transform {
            let parent_world = node.parent().map_or(Mat4::IDENTITY, |p| world[p]);
            let local_mat4 = node
                .props
                .transform()
                .map(|t| t.resolve_mat4(size[0], size[1]))
                .unwrap_or(Mat4::IDENTITY);
            let box_world = box_world_matrix(
                parent_world,
                [rel_offset[0] + shift[0], rel_offset[1] + shift[1]],
                local_mat4,
            );
            world.push(box_world);
            let pure_trans = local_mat4.is_pure_translation_2d();
            non_trans_ancestor.push(parent_non_trans || !pure_trans);
            if pure_trans {
                at = [at[0] + local_mat4.m[12], at[1] + local_mat4.m[13]];
            } else {
                let local_affine = Affine2D {
                    m: local_mat4.to_affine_2d_at(size[0] * 0.5, size[1] * 0.5),
                };
                let paint_origin = [
                    at[0] + within[0] - my_dyn_shift[0],
                    at[1] + within[1] - my_dyn_shift[1],
                ];
                placed.transforms.insert(
                    index as u32,
                    local_affine.around(paint_origin[0], paint_origin[1]).m,
                );
            }
            if box_world.is_pure_translation_2d() {
                Rect::new(box_world.m[12], box_world.m[13], size[0], size[1])
            } else {
                box_world.map_rect(Rect::new(0., 0., size[0], size[1]))
            }
        } else {
            Rect::new(at[0], at[1], size[0], size[1])
        };
        screen.push(at);
        placed.rect.push(visual_rect);
        placed.paint_rect.push(Rect::new(
            at[0] + within[0] - my_dyn_shift[0],
            at[1] + within[1] - my_dyn_shift[1],
            size[0],
            size[1],
        ));
    }
    placed
}

/// On which axes a scroll container's offsets are below zero (including the root document when
/// `<html>` has `direction: rtl` or a vertical writing mode).
pub(crate) fn scrolls_back_at(tree: &BoxTree, index: usize) -> [bool; 2] {
    crate::layout::scrolls_back(tree, index)
}

/// Clamps a wanted scroll offset `[x, y]` for box `index` to its valid scrollable range.
pub(crate) fn clamp_scroll_offset(
    tree: &BoxTree,
    laid: &Laid,
    scrollers: &Scrollers,
    index: usize,
    wants: [f32; 2],
) -> ([f32; 2], [f32; 2], [f32; 2]) {
    let node = &tree.boxes[index];
    let is_page = Some(index) == tree.html;
    let size = scrollers.content_size(tree, laid, index);
    let client = if is_page {
        [tree.viewport.0, tree.viewport.1]
    } else {
        laid.client(index)
    };
    let most = [(size[0] - client[0]).max(0.), (size[1] - client[1]).max(0.)];
    let axes_scroll = if is_page {
        [true; 2]
    } else {
        [
            node.props.overflow[0].is_scroll_container(),
            node.props.overflow[1].is_scroll_container(),
        ]
    };
    let back = scrolls_back_at(tree, index);
    let clamp = |axis: usize| {
        if !axes_scroll[axis] {
            0.
        } else if back[axis] {
            wants[axis].clamp(-most[axis], 0.)
        } else {
            wants[axis].clamp(0., most[axis])
        }
    };
    ([clamp(0), clamp(1)], most, size)
}

/// One scroll container: how far it is scrolled (the wanted offset clamped), how far it can
/// scroll, and how big its content is.
fn scroll_of(
    tree: &BoxTree,
    laid: &Laid,
    scrollers: &Scrollers,
    wanted: &HashMap<NodeId, [f32; 2]>,
    index: usize,
) -> ([f32; 2], [f32; 2], [f32; 2]) {
    let wants = wanted
        .get(&tree.boxes[index].node)
        .copied()
        .unwrap_or([0.; 2]);
    clamp_scroll_offset(tree, laid, scrollers, index, wants)
}

/// Whether a box is a frame: a container with `overflow: auto` or `scroll` that has something to
/// scroll to (or always shows its scrollbar), or the page unless the root element clips it.
fn is_frame(tree: &BoxTree, index: usize, most: [f32; 2]) -> bool {
    let overflow = tree.scroll_overflow(index);
    (0..2).any(|axis| {
        overflow[axis] == Clip::Scroll || (overflow[axis] == Clip::Auto && most[axis] > 0.)
    })
}

/// How much the frames a box is inside have scrolled: what the screen position of the box has
/// had taken off for them, and its painted position has put back.
fn frames_within(tree: &BoxTree, placed: &Placed, inside: &[[f32; 2]], index: usize) -> [f32; 2] {
    let node = &tree.boxes[index];
    let (base, frame) = match node.parent() {
        Some(parent) if node.props.rendered_legend => return inside[parent],
        Some(parent) => (inside[parent], parent),
        None if node.props.position == Position::Fixed || Some(index) == tree.html => {
            return [0.; 2];
        }
        None => match tree.html {
            Some(html) => ([0.; 2], html),
            None => return [0.; 2],
        },
    };
    if placed.is_frame(frame) {
        let off = placed.offset_of(frame);
        [base[0] + off[0], base[1] + off[1]]
    } else {
        base
    }
}

// For a table cell inheriting `position: sticky` from its `<tr>` / `<thead>` / `<tfoot>`,
// compute the group's bounding span inside `parent` so multi-row headers stick and unstick
// together rigidly without rows overlapping each other.
fn sticky_group_bounds(
    tree: &BoxTree,
    laid: &Laid,
    index: usize,
    parent: usize,
) -> ([f32; 2], [f32; 2], [f32; 2]) {
    let node = &tree.boxes[index];
    let size = laid.size[index];
    if let Some(group_id) = node.props.sticky_group() {
        let (mut min_x, mut min_y) = (laid.origin[index][0], laid.origin[index][1]);
        let (mut max_x, mut max_y) = (min_x + size[0], min_y + size[1]);
        for &sib in tree.children(parent) {
            let sib = sib as usize;
            if tree.boxes[sib].props.sticky_group() == Some(group_id) {
                let o = laid.origin[sib];
                let s = laid.size[sib];
                min_x = min_x.min(o[0]);
                min_y = min_y.min(o[1]);
                max_x = max_x.max(o[0] + s[0]);
                max_y = max_y.max(o[1] + s[1]);
            }
        }
        (
            [laid.origin[index][0] - min_x, laid.origin[index][1] - min_y],
            [
                max_x - (laid.origin[index][0] + size[0]),
                max_y - (laid.origin[index][1] + size[1]),
            ],
            [(max_x - min_x).max(size[0]), (max_y - min_y).max(size[1])],
        )
    } else {
        ([0.; 2], [0.; 2], size)
    }
}

/// What holds a sticky box: it is pushed from where its place in the flow puts it far enough to
/// stay `top`/`bottom`/`left`/`right` inside the scrollport of the nearest scroll container, and
/// no further than its margins are inside its parent (CSS Positioned Layout 3 §3.5). `None` for
/// a box without a parent.
fn sticky_item(
    tree: &BoxTree,
    laid: &Laid,
    placed: &Placed,
    screen: &[[f32; 2]],
    index: usize,
    natural: [f32; 2],
) -> Option<StickyItem> {
    let node = &tree.boxes[index];
    let parent = node.parent()?;
    let port = scrollport(tree, laid, screen, Some(parent));
    let ends = [
        [port.x, port.x + port.width],
        [port.y, port.y + port.height],
    ];
    let resolve = |dim: Option<crate::value::Dim>, basis: f32| match dim? {
        crate::value::Dim::Px(px) => Some(px),
        crate::value::Dim::Percent(share) => Some(share * basis),
        crate::value::Dim::Auto => None,
    };
    let sticky = node.props.sticky();
    let mut insets = [
        [
            resolve(sticky[3], port.width),
            resolve(sticky[1], port.width),
        ],
        [
            resolve(sticky[0], port.height),
            resolve(sticky[2], port.height),
        ],
    ];
    let [border_top, border_right, border_bottom, border_left] = laid.border[parent];
    let [pad_top, pad_right, pad_bottom, pad_left] = laid.padding[parent];
    let edge = [border_left + pad_left, border_top + pad_top];
    let pads = [pad_left + pad_right, pad_top + pad_bottom];
    let borders = [border_left + border_right, border_top + border_bottom];
    let margin = (tree.taffy.layout(node.taffy)).map_or([[0.; 2]; 2], |layout| {
        let margin = layout.margin;
        [[margin.left, margin.right], [margin.top, margin.bottom]]
    });
    // What a parent that scrolls holds is all of its content, wherever it is scrolled to.
    let scrolled = placed.scrolls(tree, parent) && Some(parent) != tree.html;
    let back = scrolls_back_at(tree, parent);
    let rtl = tree
        .style_of(parent)
        .map(|style| style.writing_mode.physical_x_direction(style.direction))
        .is_some_and(|direction| direction == taffy::Direction::Rtl);
    let (group_offset_start, group_offset_end, group_size) =
        sticky_group_bounds(tree, laid, index, parent);
    let mut limits = [[0.; 2]; 2];
    for axis in 0..2 {
        keep_start_inset(
            &mut insets[axis],
            ends[axis][1] - ends[axis][0] - group_size[axis],
            axis == 0 && rtl,
        );
        if let Some(start_inset) = insets[axis][0].as_mut() {
            *start_inset += group_offset_start[axis];
        }
        if let Some(end_inset) = insets[axis][1].as_mut() {
            *end_inset += group_offset_end[axis];
        }
        let mut start = screen[parent][axis] + edge[axis];
        let mut span = laid.size[parent][axis] - borders[axis] - pads[axis];
        if scrolled {
            let content = placed.content_of(parent)[axis];
            start -= placed.offset_of(parent)[axis];
            if back[axis] {
                start -= content - pads[axis] - span;
            }
            span = content - pads[axis];
        }
        let group_natural = natural[axis] - group_offset_start[axis];
        limits[axis] = [
            start + margin[axis][0] - group_natural,
            start + span.max(0.) - margin[axis][1] - group_size[axis] - group_natural,
        ];
    }
    Some(StickyItem {
        scroller: node.node,
        natural,
        size: laid.size[index],
        insets: [insets[1][0], insets[0][1], insets[1][1], insets[0][0]],
        port: [ends[0][0], ends[1][0], ends[0][1], ends[1][1]],
        clamp: [limits[0][0], limits[0][1], limits[1][0], limits[1][1]],
    })
}

/// Of the two insets of an axis whose scrollport has `room` left beside the box, the end one gives
/// way when both do not fit; `end_is_first` when the axis starts at the right.
fn keep_start_inset(insets: &mut [Option<f32>; 2], room: f32, end_is_first: bool) {
    if let [Some(first), Some(second)] = insets {
        if end_is_first {
            *first = first.min(room - *second);
        } else {
            *second = second.min(room - *first);
        }
    }
}

/// The [`StickyItem`] `held` evaluated as the page is replayed, when box `index` sticks solely
/// against the root page scroll frame (`tree.html`) with no intervening scroll containers or
/// nested sticky ancestors.
fn try_dynamic_sticky(
    tree: &BoxTree,
    placed: &Placed,
    index: usize,
    held: &StickyItem,
) -> Option<StickyItem> {
    let html = tree.html?;
    if !placed.is_frame(html) {
        return None;
    }
    let mut cur = tree.boxes[index].parent()?;
    while cur != html {
        if tree.boxes[cur].props.is_scroll_container()
            || tree.boxes[cur].props.position == Position::Sticky
        {
            return None;
        }
        cur = tree.boxes[cur].parent()?;
    }
    let scrolled = placed.offset_of(html);
    Some(StickyItem {
        scroller: tree.boxes[html].node,
        natural: [held.natural[0] + scrolled[0], held.natural[1] + scrolled[1]],
        ..held.clone()
    })
}

/// The part of the screen a scroll container shows its content in: the padding box of the
/// nearest scroll-container ancestor (ignoring `overflow: clip`), or the viewport.
fn scrollport(tree: &BoxTree, laid: &Laid, screen: &[[f32; 2]], from: Option<usize>) -> Rect {
    let mut at = from;
    while let Some(index) = at {
        if tree.boxes[index].props.is_scroll_container() && Some(index) != tree.html {
            let [top, _, _, left] = laid.border[index];
            let [gutter_top, _, _, gutter_left] = laid.gutters(index);
            let client = laid.client(index);
            return Rect::new(
                screen[index][0] + left + gutter_left,
                screen[index][1] + top + gutter_top,
                client[0],
                client[1],
            );
        }
        at = tree.boxes[index].parent();
    }
    tree.viewport_rect()
}

/// What a box is painted inside, outermost first: the clip of each clipping container above it,
/// in the space outside that container's frame, and the scroll of each container that is a frame.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Around {
    Clip(Rect, [f32; 4]),
    Scroll(NodeId),
    Sticky(Box<StickyItem>),
}

/// What box `index` is painted inside. The page is a frame without a clip.
pub(crate) fn around(tree: &BoxTree, laid: &Laid, placed: &Placed, index: usize) -> Vec<Around> {
    let mut list = Vec::new();
    around_into(tree, laid, placed, index, &mut list);
    list
}

/// Populates `list` with what box `index` is painted inside, reusing `list`'s allocation.
pub(crate) fn around_into(
    tree: &BoxTree,
    laid: &Laid,
    placed: &Placed,
    index: usize,
    list: &mut Vec<Around>,
) {
    list.clear();
    if let Some(clip) = tree.boxes[index].props.paint.clip_path() {
        let (rect, radii) = clip.clip_rect(placed.paint_rect[index]);
        list.push(Around::Clip(rect, radii));
    }
    if let Some(spec) = placed.dynamic_sticky_of(index) {
        list.push(Around::Sticky(Box::new(spec.clone())));
    }
    let mut root = index;
    let mut at = tree.boxes[index].parent();
    // A legend is on the border of its fieldset, not in what the fieldset clips and scrolls.
    let mut is_outside = tree.boxes[index].props.rendered_legend;
    let mut reached_page = false;
    while let Some(ancestor) = at {
        root = ancestor;
        let node = &tree.boxes[ancestor];
        if Some(ancestor) == tree.html {
            reached_page = true;
            if placed.is_frame(ancestor) {
                list.push(Around::Scroll(node.node));
            }
        } else if node.props.clips() && !is_outside {
            if placed.is_frame(ancestor) {
                list.push(Around::Scroll(node.node));
            }
            let (inner, radii) =
                overflow_clip_box(tree, laid, placed.paint_rect[ancestor], ancestor);
            list.push(Around::Clip(inner, radii));
        }
        if let Some(clip) = node.props.paint.clip_path() {
            let (rect, radii) = clip.clip_rect(placed.paint_rect[ancestor]);
            list.push(Around::Clip(rect, radii));
        }
        if let Some(spec) = placed.dynamic_sticky_of(ancestor) {
            list.push(Around::Sticky(Box::new(spec.clone())));
        }
        is_outside = node.props.rendered_legend;
        at = node.parent();
    }
    let fixed_to_viewport = tree.boxes[root].props.position == Position::Fixed;
    if !reached_page
        && Some(index) != tree.html
        && !fixed_to_viewport
        && let Some(html) = tree.html.filter(|html| placed.is_frame(*html))
    {
        list.push(Around::Scroll(tree.boxes[html].node));
    }
    if Some(index) != tree.html && tree.viewport_gutters != [0.; 4] {
        list.push(Around::Clip(tree.viewport_rect(), [0.; 4]));
    }
    list.reverse();
}

/// The clips that are in the same frame as the box: those after the last scroll or dynamic sticky.
pub(crate) fn clips_in_frame(around: &[Around]) -> impl Iterator<Item = (Rect, [f32; 4])> + '_ {
    let from = around
        .iter()
        .rposition(|entry| matches!(entry, Around::Scroll(_) | Around::Sticky(_)))
        .map_or(0, |at| at + 1);
    around[from..].iter().filter_map(|entry| match entry {
        Around::Clip(rect, radii) => Some((*rect, *radii)),
        Around::Scroll(_) | Around::Sticky(_) => None,
    })
}

/// The padding box of a box whose border box is `rect`, with its corner radii (the border box's,
/// less the border).
pub(crate) fn padding_box(
    tree: &BoxTree,
    laid: &Laid,
    rect: Rect,
    index: usize,
) -> (Rect, [f32; 4]) {
    let [top, right, bottom, left] = laid.border[index];
    let inner = Rect::new(
        rect.x + left,
        rect.y + top,
        (rect.width - left - right).max(0.),
        (rect.height - top - bottom).max(0.),
    );
    let [tl, tr, br, bl] = tree.boxes[index].props.paint.radii(rect.width, rect.height);
    let radii = [
        (tl - left.max(top)).max(0.),
        (tr - right.max(top)).max(0.),
        (br - right.max(bottom)).max(0.),
        (bl - left.max(bottom)).max(0.),
    ];
    (inner, radii)
}

pub(crate) fn scrollport_box(
    tree: &BoxTree,
    laid: &Laid,
    rect: Rect,
    index: usize,
) -> (Rect, [f32; 4]) {
    let (inner, radii) = padding_box(tree, laid, rect, index);
    let [top, right, bottom, left] = laid.gutters(index);
    (
        Rect::new(
            inner.x + left,
            inner.y + top,
            (inner.width - left - right).max(0.),
            (inner.height - top - bottom).max(0.),
        ),
        radii,
    )
}

fn overflow_clip_box(tree: &BoxTree, laid: &Laid, rect: Rect, index: usize) -> (Rect, [f32; 4]) {
    let props = &tree.boxes[index].props;
    let Some(edge) = props.overflow_clip_edge() else {
        return scrollport_box(tree, laid, rect, index);
    };
    let (bounds, [top, right, bottom, left]) =
        edge.bounds(rect, laid.border[index], laid.padding[index]);
    let insets = [
        top.max(left),
        top.max(right),
        bottom.max(right),
        bottom.max(left),
    ];
    let radii = props.paint.radii(rect.width, rect.height);
    let radii = std::array::from_fn(|corner| {
        let radius = radii[corner];
        let spread = -insets[corner];
        if spread > radius {
            radius + spread * (1. + (radius / spread - 1.).powi(3))
        } else {
            (radius + spread).max(0.)
        }
    });
    (bounds, radii)
}

#[cfg(test)]
mod tests {
    use super::{Mat4, box_world_matrix, compose_3d_child};

    #[test]
    fn world_translation_matches_full_composition_even_near_the_identity() {
        // 大平移与相对偏移抵消时，先合并子项会丢掉最后的小数。
        let parent = Mat4::translate3d(16_777_216., -16_777_216., 0.);
        let offset = [-16_777_216., 16_777_216.];
        let local = Mat4::translate3d(0.25, -0.125, 0.);
        assert_eq!(box_world_matrix(parent, offset, local), local);

        let tiny = Mat4::scale3d(1. + f32::EPSILON, 1., 1.);
        let mut perspective = Mat4::IDENTITY;
        perspective.m[3] = 1e-7;
        for outer in [parent, tiny, perspective, Mat4::IDENTITY] {
            for inner in [local, tiny, perspective, Mat4::IDENTITY] {
                assert_eq!(
                    box_world_matrix(outer, offset, inner),
                    compose_3d_child(outer, offset, inner, false)
                );
            }
        }
    }
}

//! Laying the tree out when blocks of inline content and the atomic inlines in them depend on
//! each other.
//!
//! A line is as wide as its block, and an atomic inline (an `inline-block`, an `<img>`) in it is as
//! wide as its own content wants within that, so each needs the other's size. Taffy cannot call
//! into itself from a measure function, so the atomic inlines are laid out on their own, outside
//! the tree of the page (they are no taffy children of the leaf that holds their line), at the
//! width their block last had; the lines are laid out with those sizes; and when a block's width
//! differs from the one its atoms were sized for, they are sized again, deepest first, until the
//! numbers stop moving.

use std::sync::Arc;

use taffy::{
    AvailableSpace, CompactLength, Dimension, LengthPercentage, LengthPercentageAuto, Size,
    WritingMode,
};

use verve_dom::fxhash::FxHashMap;

use crate::inline::{Atom, Fragment, Ifc, RoomFit, along_and_across};
use crate::layout::room_before_lines;
use crate::layout_tree::{IndependentSize, LayoutTree, MeasureScope};
use crate::measure::TextMeasurer;
use crate::props::{BaselineRule, Display, Follow, default_svg_box};
use crate::tree::BoxTree;

/// 恢复临时 inline-flex 宽度后，求解器的基线缓存可能已失效。
/// 和实际约束一起保存最终基线。None 本身也是一个合法的结果。
#[derive(Clone, Copy)]
pub(crate) struct AtomFit {
    requested: [f32; 2],
    lines: WritingMode,
    own: WritingMode,
    rule: BaselineRule,
    clips: bool,
    baseline: Option<f32>,
}

/// Classifies one box's width determinacy (`is_definite`) and how its inline leaf resolves
/// `AvailableSpace::Definite` from its style and its layout parent's state.
fn classify_box_fit(
    style: &taffy::Style,
    display: Display,
    atomic: bool,
    is_solo_root: bool,
    parent_definite: bool,
    parent_display: Option<Display>,
    parent_style: Option<&taffy::Style>,
) -> RoomFit {
    let parent_flex_or_grid =
        parent_display.is_some_and(|d| d.is_flex_or_grid() || d == Display::Table);
    let is_col_flex_item = parent_style.is_some_and(|ps| {
        ps.display == taffy::Display::Flex
            && matches!(
                ps.flex_direction,
                taffy::FlexDirection::Column | taffy::FlexDirection::ColumnReverse
            )
    });
    let col_flex_stretched = is_col_flex_item
        && !style.margin.left.is_auto()
        && !style.margin.right.is_auto()
        && matches!(
            style
                .align_self
                .or_else(|| parent_style.and_then(|ps| ps.align_items)),
            None | Some(taffy::AlignItems::STRETCH)
        );
    // A block that `justify-self` moves is as wide as its content (CSS Align 3 §6.1).
    let is_justified = parent_style.is_some_and(|ps| {
        matches!(ps.display, taffy::Display::Block | taffy::Display::FlowRoot)
            && !ps.writing_mode.is_vertical()
            && style
                .justify_self
                .or(ps.justify_items)
                .is_some_and(|align| align.keyword != taffy::AlignItemsKeyword::Stretch)
    });
    let width_raw = style.size.width.into_raw();
    let is_definite = if width_raw.tag() == CompactLength::LENGTH_TAG {
        true
    } else if width_raw.tag() == CompactLength::PERCENT_TAG || width_raw.is_calc() {
        parent_definite && (!parent_flex_or_grid || col_flex_stretched)
    } else if style.position == taffy::Position::Absolute {
        parent_definite && !style.inset.left.is_auto() && !style.inset.right.is_auto()
    } else if is_solo_root
        || style.float != taffy::Float::None
        || atomic
        || display == Display::Table
    {
        false
    } else if parent_flex_or_grid {
        col_flex_stretched && parent_definite
    } else {
        parent_definite && !is_justified
    };
    if is_definite {
        RoomFit::Fill
    } else if matches!(
        style.display,
        taffy::Display::Block | taffy::Display::FlowRoot
    ) && style.float == taffy::Float::None
        && style.position != taffy::Position::Absolute
        && !atomic
        && !is_solo_root
        && (!is_col_flex_item || col_flex_stretched)
    {
        RoomFit::ShrinkWidthWrapRoom
    } else {
        RoomFit::ShrinkBoth
    }
}

/// Whether any of the sizes that `resolve_percentages` reads is a percentage or deferred `calc()`.
pub(crate) fn has_percentages(style: &taffy::Style) -> bool {
    let relative =
        |value: CompactLength| value.tag() == CompactLength::PERCENT_TAG || value.is_calc();
    relative(style.size.width.into_raw())
        || relative(style.size.height.into_raw())
        || relative(style.min_size.width.into_raw())
        || relative(style.min_size.height.into_raw())
        || relative(style.max_size.width.into_raw())
        || relative(style.max_size.height.into_raw())
        || [
            style.padding.left,
            style.padding.right,
            style.padding.top,
            style.padding.bottom,
        ]
        .iter()
        .any(|value| relative(value.into_raw()))
        || [
            style.margin.left,
            style.margin.right,
            style.margin.top,
            style.margin.bottom,
        ]
        .iter()
        .any(|value| relative(value.into_raw()))
}

/// Makes the percentages and deferred `calc()` values of a box's size lengths of `room`, the
/// content box of the block the box is in as far as it is definite, and those of its margins and
/// padding lengths of `basis`, how long the lines of that block are.
fn resolve_percentages(
    taffy: &LayoutTree<Ifc>,
    style: &mut taffy::Style,
    room: Size<Option<f32>>,
    basis: f32,
) {
    let dimension = |value: &mut Dimension, b: f32| {
        if let Some(px) = taffy.resolve_relative_compact(value.into_raw(), b) {
            *value = Dimension::length(px);
        }
    };
    if let Some(bw) = room.width {
        dimension(&mut style.size.width, bw);
        dimension(&mut style.min_size.width, bw);
        dimension(&mut style.max_size.width, bw);
    }
    if let Some(bh) = room.height {
        dimension(&mut style.size.height, bh);
        dimension(&mut style.min_size.height, bh);
        dimension(&mut style.max_size.height, bh);
    }
    let pad = |value: &mut LengthPercentage| {
        if let Some(px) = taffy.resolve_relative_compact(value.into_raw(), basis) {
            *value = LengthPercentage::length(px);
        }
    };
    for value in [
        &mut style.padding.left,
        &mut style.padding.right,
        &mut style.padding.top,
        &mut style.padding.bottom,
    ] {
        pad(value);
    }
    for value in [
        &mut style.margin.left,
        &mut style.margin.right,
        &mut style.margin.top,
        &mut style.margin.bottom,
    ] {
        if let Some(px) = taffy.resolve_relative_compact(value.into_raw(), basis) {
            *value = LengthPercentageAuto::length(px);
        }
    }
}

/// How many times the atoms and the lines are laid out against each other at most.
const ROUNDS: usize = 6;

/// A width counts as the same width within this.
const SAME: f32 = 0.01;

impl BoxTree {
    pub(crate) fn intrinsic_grid_style(
        &self,
        index: usize,
        room: Size<Option<f32>>,
        basis: f32,
    ) -> Option<taffy::Style> {
        let current = self.style_of(index)?;
        if current.display != taffy::Display::Grid
            || !has_percentages(current)
            || !current
                .grid_template_columns
                .iter()
                .chain(&current.grid_template_rows)
                .any(taffy::GridTemplateComponent::is_auto_repetition)
        {
            return None;
        }
        let mut style = current.clone();
        resolve_percentages(&self.taffy, &mut style, room, basis);
        (style != *current).then_some(style)
    }

    /// Lays out only the isolated container subtree `container..end` in place, reusing its
    /// fixed border-box dimensions and parent location so sibling branches outside `container`
    /// are never traversed. Returns `false` if the container cannot be laid out locally and
    /// requires a full-tree [`BoxTree::compute`].
    pub(crate) fn compute_subtree(
        &mut self,
        container: usize,
        end: usize,
        measurer: &dyn TextMeasurer,
    ) -> bool {
        if self.boxes[container].settled() {
            return false;
        }
        let container_taffy = self.boxes[container].taffy;
        let Ok(style) = self.taffy.style(container_taffy) else {
            return false;
        };
        let is_px = |d: Dimension| d.into_raw().tag() == CompactLength::LENGTH_TAG;
        let is_auto_or_px = |d: Dimension| d.is_auto() || is_px(d);
        if !is_px(style.size.width)
            || !is_px(style.size.height)
            || !is_auto_or_px(style.min_size.width)
            || !is_auto_or_px(style.min_size.height)
            || !is_auto_or_px(style.max_size.width)
            || !is_auto_or_px(style.max_size.height)
            || has_percentages(style)
        {
            return false;
        }
        let Ok(prev_layout) = self.taffy.layout(container_taffy).copied() else {
            return false;
        };
        let space = Size {
            width: AvailableSpace::Definite(prev_layout.size.width),
            height: AvailableSpace::Definite(prev_layout.size.height),
        };
        let range = container..end;
        let fits = self.subtree_room_fits(container, true);
        let mut known: Vec<Option<(f32, f32)>> = vec![None; self.atoms.len()];
        for round in 0..ROUNDS {
            let atoms_changed = self.size_atoms_in(&range, &mut known, measurer);
            if round > 0 && !atoms_changed {
                break;
            }
            let _ = self.taffy.compute_layout_with_measure(
                container_taffy,
                space,
                MeasureScope::Local,
                |known, available, _, context, _, bands, run_mode| {
                    context.map_or(taffy::LeafOutput::from_size(Size::ZERO), |ifc| {
                        let fit = fits
                            .get(&(ifc.box_index as usize))
                            .copied()
                            .unwrap_or(RoomFit::ShrinkBoth);
                        ifc.measure_leaf_with_floats(
                            known,
                            available,
                            fit,
                            bands,
                            run_mode == taffy::RunMode::PerformLayout,
                            measurer,
                        )
                    })
                },
            );
            self.taffy
                .set_layout_location(container_taffy, prev_layout.location);
            let Ok(now) = self.taffy.layout(container_taffy) else {
                return false;
            };
            if now.size != prev_layout.size
                || now.border != prev_layout.border
                || now.padding != prev_layout.padding
            {
                return false;
            }
            if !self.retarget_atoms_in(&range) {
                break;
            }
        }
        self.settle_inline_in(&range, measurer);
        true
    }

    /// Lays the tree out in the viewport.
    pub(crate) fn compute(&mut self, measurer: &dyn TextMeasurer) {
        let mut span = crate::trace::span("layout", "compute");
        span.arg("atoms", self.atoms.len() as u64);
        span.arg("boxes", self.boxes.len() as u64);
        // The min- and max-content widths of an atom that has no percentages and no atoms in
        // it do not depend on the room it is offered: they are worked out in the first round.
        let mut known: Vec<Option<(f32, f32)>> = vec![None; self.atoms.len()];
        for round in 0..ROUNDS {
            let atoms_changed = {
                let _span = crate::trace::span("layout", "size_atoms");
                self.size_atoms(&mut known, measurer)
            };
            if round > 0 && !atoms_changed {
                break;
            }
            self.compute_page(measurer);
            if !self.retarget_atoms() {
                break;
            }
        }
        let _span = crate::trace::span("layout", "settle_inline");
        self.settle_inline(measurer);
    }

    /// Lays out the tree from its root.
    fn compute_page(&mut self, measurer: &dyn TextMeasurer) {
        let _span = crate::trace::span("layout", "compute_page");
        // What a layout from scratch would place, float by float, is not what a cache hit gives
        // (see `BoxTree::floats`): dirty only the boxes participating in BFCs that hold floats.
        if self.laid_once && !self.skip_float_dirty && !self.float_bfc_nodes.is_empty() {
            for &index in &self.float_bfc_nodes {
                let _ = self.taffy.mark_dirty(self.boxes[index].taffy);
            }
        }
        self.laid_once = true;
        let (width, height) = self.viewport;
        let space = Size {
            width: AvailableSpace::Definite(width),
            height: AvailableSpace::Definite(height),
        };
        let fits = self
            .room_fits_cache
            .take()
            .unwrap_or_else(|| self.room_fits());
        for &holder in &self.holders {
            self.taffy
                .track_page_fit(self.boxes[holder].taffy, fits[holder]);
        }
        // A layout that fails leaves every box where it was; the previous result stays.
        let _ = self.taffy.compute_layout_with_measure(
            self.root,
            space,
            if self.floats {
                MeasureScope::Local
            } else {
                MeasureScope::Page
            },
            |known, available, _, context, _, bands, run_mode| {
                context.map_or(taffy::LeafOutput::from_size(Size::ZERO), |ifc| {
                    let fit = fits
                        .get(ifc.box_index as usize)
                        .copied()
                        .unwrap_or(RoomFit::ShrinkBoth);
                    ifc.measure_page_leaf_with_floats(
                        known,
                        available,
                        fit,
                        bands,
                        run_mode == taffy::RunMode::PerformLayout,
                        measurer,
                    )
                })
            },
        );
        self.room_fits_cache = Some(fits);
    }

    /// Lays out the box `index` as a tree of its own, `width` wide (or as wide as it wants).
    pub(crate) fn layout_alone(
        &mut self,
        index: usize,
        width: AvailableSpace,
        measurer: &dyn TextMeasurer,
    ) {
        self.layout_alone_size(
            index,
            Size {
                width,
                height: AvailableSpace::MaxContent,
            },
            measurer,
        );
    }

    /// Lays out the box `index` as a tree of its own with explicit horizontal and vertical
    /// `AvailableSpace` constraints.
    pub(crate) fn layout_alone_size(
        &mut self,
        index: usize,
        space: Size<AvailableSpace>,
        measurer: &dyn TextMeasurer,
    ) {
        let node = self.boxes[index].taffy;
        if self.floats && self.subtree_has_float(index) {
            self.dirty_below(index);
        }
        self.taffy.prepare_independent_measure(node);
        if !self.boxes[index].has_children() {
            let solo_fit = self
                .taffy
                .style(node)
                .ok()
                .map_or(RoomFit::ShrinkBoth, |style| {
                    classify_box_fit(
                        style,
                        self.boxes[index].props.display,
                        self.boxes[index].atomic,
                        true,
                        false,
                        None,
                        None,
                    )
                });
            let _ = self.taffy.compute_layout_with_measure(
                node,
                space,
                MeasureScope::Local,
                |known, available, _, context, _, bands, run_mode| {
                    context.map_or(taffy::LeafOutput::from_size(Size::ZERO), |ifc| {
                        ifc.measure_leaf_with_floats(
                            known,
                            available,
                            solo_fit,
                            bands,
                            run_mode == taffy::RunMode::PerformLayout,
                            measurer,
                        )
                    })
                },
            );
            return;
        }
        self.solve_branch(index, space, measurer, false);
    }

    pub(crate) fn solve_branch(
        &mut self,
        index: usize,
        space: Size<AvailableSpace>,
        measurer: &dyn TextMeasurer,
        tracks: bool,
    ) -> Option<Size<f32>> {
        let node = self.boxes[index].taffy;
        let fits = self.subtree_room_fits(index, false);
        let share = !self.floats
            && self.taffy.matches_page_fits(node, |ifc| {
                fits.get(&(ifc.box_index as usize))
                    .copied()
                    .unwrap_or(RoomFit::ShrinkBoth)
            });
        let scope = if tracks {
            MeasureScope::GridTracks { share }
        } else if share {
            MeasureScope::SameLines
        } else {
            MeasureScope::Local
        };
        self.taffy
            .compute_layout_with_measure(
                node,
                space,
                scope,
                |known, available, _, context, _, bands, run_mode| {
                    context.map_or(taffy::LeafOutput::from_size(Size::ZERO), |ifc| {
                        let fit = fits
                            .get(&(ifc.box_index as usize))
                            .copied()
                            .unwrap_or(RoomFit::ShrinkBoth);
                        ifc.measure_leaf_with_floats(
                            known,
                            available,
                            fit,
                            bands,
                            run_mode == taffy::RunMode::PerformLayout,
                            measurer,
                        )
                    })
                },
            )
            .ok()
    }

    /// Classifies [`RoomFit`] for every box in topological order (parents always precede children).
    fn room_fits(&self) -> Vec<RoomFit> {
        let count = self.boxes.len();
        let mut fits = vec![RoomFit::ShrinkBoth; count];
        for (index, node) in self.boxes.iter().enumerate() {
            let Ok(style) = self.taffy.style(node.taffy) else {
                continue;
            };
            let parent = node.parent();
            let parent_definite = parent.is_none_or(|p| fits[p] == RoomFit::Fill);
            let parent_display = parent.map(|p| self.boxes[p].props.display);
            let parent_style = parent.and_then(|p| self.taffy.style(self.boxes[p].taffy).ok());
            fits[index] = classify_box_fit(
                style,
                node.props.display,
                node.atomic,
                false,
                parent_definite,
                parent_display,
                parent_style,
            );
        }
        fits
    }

    /// 仅 Fill 有确定宽度。按父先于子的顺序直接查询已算出的策略，
    /// 不再分配第二张宽度状态表。独立试算不继承根节点外部的宽度。
    fn subtree_room_fits(&self, root: usize, definite_root: bool) -> FxHashMap<usize, RoomFit> {
        let mut order = vec![root];
        let mut cursor = 0;
        while cursor < order.len() {
            let at = order[cursor];
            cursor += 1;
            for &child in self.children(at) {
                let child = child as usize;
                if !self.boxes[child].atomic {
                    order.push(child);
                }
            }
        }
        order.sort_unstable();
        let mut fits = FxHashMap::with_capacity_and_hasher(order.len(), Default::default());
        for index in order {
            if index == root && definite_root {
                fits.insert(index, RoomFit::Fill);
                continue;
            }
            let node = &self.boxes[index];
            let Ok(style) = self.taffy.style(node.taffy) else {
                continue;
            };
            let parent = (index != root).then_some(node.parent()).flatten();
            let fit = classify_box_fit(
                style,
                node.props.display,
                node.atomic,
                index == root,
                parent.is_some_and(|p| fits.get(&p) == Some(&RoomFit::Fill)),
                parent.map(|p| self.boxes[p].props.display),
                parent.and_then(|p| self.taffy.style(self.boxes[p].taffy).ok()),
            );
            fits.insert(index, fit);
        }
        fits
    }
    fn subtree_has_float(&self, index: usize) -> bool {
        let mut stack: Vec<u32> = self.children(index).to_vec();
        while let Some(at) = stack.pop() {
            let at = at as usize;
            if self.boxes[at].props.float {
                return true;
            }
            stack.extend_from_slice(self.children(at));
        }
        false
    }

    /// Drops what taffy cached for every box below `index` (see `BoxTree::floats`).
    fn dirty_below(&mut self, index: usize) {
        let mut stack: Vec<u32> = self.children(index).to_vec();
        while let Some(at) = stack.pop() {
            let at = at as usize;
            let _ = self.taffy.mark_dirty(self.boxes[at].taffy);
            stack.extend_from_slice(self.children(at));
        }
    }

    /// The width and height of the border box taffy gave a node.
    pub(crate) fn border_size(&self, node: taffy::NodeId) -> [f32; 2] {
        self.taffy
            .layout(node)
            .map_or([0.; 2], |layout| [layout.size.width, layout.size.height])
    }

    /// Sizes every atomic inline for the width its block has now, the deepest first.
    /// Answers whether any atom's resolved metrics changed.
    fn size_atoms(
        &mut self,
        known: &mut [Option<(f32, f32)>],
        measurer: &dyn TextMeasurer,
    ) -> bool {
        self.size_atoms_filtered(None, known, measurer)
    }

    fn size_atoms_in(
        &mut self,
        range: &std::ops::Range<usize>,
        known: &mut [Option<(f32, f32)>],
        measurer: &dyn TextMeasurer,
    ) -> bool {
        self.size_atoms_filtered(Some(range), known, measurer)
    }

    fn size_atoms_filtered(
        &mut self,
        only_in: Option<&std::ops::Range<usize>>,
        known: &mut [Option<(f32, f32)>],
        measurer: &dyn TextMeasurer,
    ) -> bool {
        if self.atoms.is_empty() {
            return false;
        }
        let mut any_changed = false;
        // `self.atoms` is maintained in deepest-first order (`Reverse(depth)`).
        for (at, known_size) in known[..self.atoms.len()].iter_mut().enumerate() {
            let (box_index, holder, slot) = {
                let atom = &self.atoms[at];
                (atom.box_index, atom.holder, atom.slot)
            };
            if let Some(range) = only_in
                && !range.contains(&holder)
            {
                continue;
            }
            let node = self.boxes[box_index].taffy;
            let holder_node = self.boxes[holder].taffy;
            let Some((avail, avail_h)) = self.taffy.get_node_context(holder_node).map(|ifc| {
                let a = &ifc.atoms[slot];
                (a.avail, a.avail_h)
            }) else {
                continue;
            };
            // An atom is laid out as a root of its own, so while nothing in it was made dirty
            // (an edit inside it marks its root) and it is offered the room it was sized for, its
            // size is the one it has.
            let clean = self.taffy.dirty(node).is_ok_and(|dirty| !dirty);
            if clean && self.atom_sized[at] == Some((avail, avail_h)) {
                continue;
            }
            let Some(before) = self
                .taffy
                .get_node_context(holder_node)
                .map(|ifc| ifc.atoms[slot].clone())
            else {
                continue;
            };
            let sized = self.size_atom((box_index, holder), before, known_size, measurer);
            self.atom_sized[at] = Some((avail, avail_h));
            let changed = self
                .taffy
                .get_node_context_mut(holder_node)
                .is_some_and(|ifc| ifc.set_atom(slot, sized));
            if changed {
                any_changed = true;
                let _ = self.taffy.mark_dirty(holder_node);
            }
        }
        any_changed
    }

    /// The atom with the size its box comes to when the lines of its block `holder` are
    /// `atom.avail` long: as wide as the content wants, no wider than the room and no narrower
    /// than it can be.
    ///
    /// Taffy lays the box out as a root, and a root's percentages are of the space it is offered,
    /// which is not its block's width. So for the sizing, the percentages that refer to the width
    /// of the block are made lengths of it.
    fn size_atom(
        &mut self,
        (box_index, holder): (usize, usize),
        atom: Atom,
        known: &mut Option<(f32, f32)>,
        measurer: &dyn TextMeasurer,
    ) -> Atom {
        let node = self.boxes[box_index].taffy;
        let lines = self.boxes[holder].props.writing_mode;
        let [width, height] = along_and_across(lines, [atom.avail, atom.avail_h]);
        let room = Size { width, height };
        let original = self.taffy.style_rc(node).ok().cloned();
        let follow = self.boxes[box_index].props.follow;
        let fixed = follow == Follow::Nothing
            && original
                .as_ref()
                .is_some_and(|style| !has_percentages(style) && !self.holds_atoms(box_index));
        // Only a style that has percentages is changed, and put back: setting a style makes the
        // box dirty, and a box that was not touched is left clean.
        let resolved = if let (Some(style), Follow::SvgAuto(ratio)) = (&original, follow) {
            let mut resolved = (**style).clone();
            let [w, h] = match (
                room.width.filter(|w| *w > SAME),
                room.height.filter(|h| *h > SAME),
            ) {
                (Some(w), Some(h)) => [w, h],
                (Some(w), None) => [w, w / ratio],
                (None, Some(h)) => [h * ratio, h],
                (None, None) => default_svg_box(ratio),
            };
            resolved.size.width = Dimension::length(w);
            resolved.size.height = Dimension::length(h);
            if let Some(avail) = atom.avail {
                resolve_percentages(&self.taffy, &mut resolved, room, avail);
            }
            (resolved != **style).then_some(resolved)
        } else {
            match (&original, atom.avail) {
                (Some(style), Some(avail)) if !fixed => {
                    let mut resolved = (**style).clone();
                    resolve_percentages(&self.taffy, &mut resolved, room, avail);
                    (resolved != **style).then_some(resolved)
                }
                _ => None,
            }
        };
        let changed = resolved.is_some();
        if let Some(resolved) = resolved {
            let _ = self.taffy.set_style(node, resolved);
        }
        let sized = self.fit_atom((box_index, lines), atom, known, fixed, measurer);
        if changed && let Some(style) = original {
            let _ = self.taffy.set_style_rc(node, style);
        }
        sized
    }

    /// 仅在固有宽度缺失时执行独立试算，两个方向均使用原子自己的书写模式。
    fn measure_atom_widths(&mut self, box_index: usize, measurer: &dyn TextMeasurer) -> (f32, f32) {
        let node = self.boxes[box_index].taffy;
        let own = self.boxes[box_index].props.writing_mode;
        let mut length = |room: AvailableSpace| {
            let [width, height] = along_and_across(own, [room, AvailableSpace::MaxContent]);
            self.layout_alone_size(box_index, Size { width, height }, measurer);
            along_and_across(own, self.border_size(node))[0]
        };
        (
            length(AvailableSpace::MinContent),
            length(AvailableSpace::MaxContent),
        )
    }

    fn atom_target(
        &self,
        box_index: usize,
        atom: &Atom,
        side: usize,
        (min, max): (f32, f32),
    ) -> (f32, f32) {
        let own = self.boxes[box_index].props.writing_mode;
        let basis = atom.avail.unwrap_or(0.);
        let margins = if side == 0 {
            atom.margin[1].resolve(basis) + atom.margin[3].resolve(basis)
        } else {
            atom.margin[0].resolve(basis) + atom.margin[2].resolve(basis)
        };
        let room = if side == 0 {
            atom.avail.unwrap_or(f32::INFINITY)
        } else {
            // Across lines whose block is as thick as they come to, the page is the limit.
            let page = along_and_across(own, [self.viewport.0, self.viewport.1])[0];
            atom.avail_h.unwrap_or(page)
        };
        let ratio_only = matches!(self.boxes[box_index].props.follow, Follow::Measured(natural) if natural.size.is_none());
        let fit = if ratio_only && room.is_finite() {
            (room - margins).max(min)
        } else {
            max.min((room - margins).max(min))
        };
        (fit, margins)
    }

    /// The size of an atom on a line of `lines`, found along the lines of the box itself, which
    /// may run across the ones it is on (CSS Writing Modes 4 §7.3).
    fn fit_atom(
        &mut self,
        (box_index, lines): (usize, WritingMode),
        mut atom: Atom,
        known: &mut Option<(f32, f32)>,
        fixed: bool,
        measurer: &dyn TextMeasurer,
    ) -> Atom {
        let node = self.boxes[box_index].taffy;
        let own = self.boxes[box_index].props.writing_mode;
        // Which of the atom's two lengths, along its line and across it, its own lines are.
        let side = usize::from(own.is_vertical() != lines.is_vertical());

        let before = atom.size[side];
        // The box's layout in taffy is the one of its last `layout_alone`: only when none ran in
        // this call is it the one at the width it was sized to the round before.
        let mut laid_alone = false;
        // 百分比已按本轮包含块解析，缓存再验证最终样式。嵌套原子改变
        // 行宽、基线等时 set_atom 会沿祖先链清除对应记录。
        let reusable = !self.floats && self.boxes[box_index].props.follow == Follow::Nothing;
        let cached = if reusable
            && let Some(IndependentSize::Atom {
                vertical,
                widths,
                fitted,
            }) = self.taffy.independent_size(node)
            && vertical == own.is_vertical()
        {
            Some((widths, fitted))
        } else {
            None
        };
        let (min, max) = if let Some(found) = *known
            && fixed
        {
            found
        } else {
            // 试算结果和最终行宽分开校验。
            laid_alone = true;
            let found = cached.map_or_else(
                || self.measure_atom_widths(box_index, measurer),
                |(widths, _)| widths,
            );
            *known = fixed.then_some(found);
            found
        };
        let (fit, margins) = self.atom_target(box_index, &atom, side, (min, max));
        if laid_alone || !fixed || (before - fit).abs() >= SAME || atom.size[1] <= 0. {
            // 原子盒不在页面求解树内。无嵌套、无百分比且实际约束相同，
            // 直接使用最后写回的子树，避免每轮都把 inline-flex 展开一次。
            let requested = [fit, margins];
            let props = &self.boxes[box_index].props;
            let (rule, clips) = (props.baseline, props.clips());
            if let Some((_, Some(cached))) = cached
                && cached.requested == requested
                && cached.lines == lines
                && cached.own == own
                && cached.rule == rule
                && cached.clips == clips
            {
                atom.baseline = cached.baseline;
            } else {
                let room = AvailableSpace::Definite(fit + margins);
                let original = self.fit_inline_axis(box_index, fit);
                let [width, height] = along_and_across(own, [room, AvailableSpace::MaxContent]);
                self.layout_alone_size(box_index, Size { width, height }, measurer);
                atom.baseline = self.atom_baseline(box_index, lines, measurer);
                if let Some(style) = original {
                    let _ = self.taffy.set_style_rc(node, style);
                }
                if reusable {
                    self.taffy.remember_size(
                        node,
                        IndependentSize::Atom {
                            vertical: own.is_vertical(),
                            widths: (min, max),
                            fitted: Some(AtomFit {
                                requested,
                                lines,
                                own,
                                rule,
                                clips,
                                baseline: atom.baseline,
                            }),
                        },
                    );
                }
            }
            atom.size = along_and_across(lines, self.border_size(node));
        }
        (atom.min_width, atom.max_width) = if side == 0 {
            (min, max)
        } else {
            (atom.size[0], atom.size[0])
        };
        atom
    }

    /// 行内 Flex 和自动重复网格用内在贡献确定收缩宽度，再分配项目空间。
    /// 若只传可用空间，Flex 会用 basis 之和取代已测出的自动最小尺寸。
    fn fit_inline_axis(&mut self, index: usize, fit: f32) -> Option<std::rc::Rc<taffy::Style>> {
        let item = &self.boxes[index];
        if !matches!(
            item.props.display,
            Display::InlineGrid | Display::InlineFlex
        ) || !fit.is_finite()
        {
            return None;
        }
        let node = item.taffy;
        let original = self.taffy.style_rc(node).ok()?.clone();
        let vertical = item.props.writing_mode.is_vertical();
        let (size, tracks) = if vertical {
            (original.size.height, &original.grid_template_rows)
        } else {
            (original.size.width, &original.grid_template_columns)
        };
        let needs_size = match item.props.display {
            Display::InlineGrid => tracks
                .iter()
                .any(taffy::GridTemplateComponent::is_auto_repetition),
            Display::InlineFlex => {
                matches!(
                    original.flex_direction,
                    taffy::FlexDirection::Row | taffy::FlexDirection::RowReverse
                ) != vertical
            }
            _ => false,
        };
        if !size.is_auto() || !needs_size {
            return None;
        }
        let layout = self.taffy.layout(node).ok()?;
        let edges = layout.padding + layout.border;
        let adjustment = if original.box_sizing == taffy::BoxSizing::BorderBox {
            0.
        } else if vertical {
            edges.top + edges.bottom
        } else {
            edges.left + edges.right
        };
        let mut style = (*original).clone();
        let inline = if vertical {
            &mut style.size.height
        } else {
            &mut style.size.width
        };
        *inline = Dimension::length((fit - adjustment).max(0.));
        self.taffy.set_style(node, style).ok()?;
        Some(original)
    }

    /// Whether an atomic inline is somewhere in the box (an atom in an atom).
    fn holds_atoms(&self, index: usize) -> bool {
        self.children(index)
            .iter()
            .any(|&child| self.boxes[child as usize].atomic || self.holds_atoms(child as usize))
    }

    /// The width of the content box of a box taffy has laid out.
    pub(crate) fn content_width(&self, index: usize) -> f32 {
        let Ok(layout) = self.taffy.layout(self.boxes[index].taffy) else {
            return 0.;
        };
        let (border, padding) = (layout.border, layout.padding);
        (layout.size.width
            - border.left
            - border.right
            - padding.left
            - padding.right
            - layout.scrollbar_size.width)
            .max(0.)
    }

    pub(crate) fn content_height(&self, index: usize) -> f32 {
        let Ok(layout) = self.taffy.layout(self.boxes[index].taffy) else {
            return 0.;
        };
        let (border, padding) = (layout.border, layout.padding);
        (layout.size.height
            - border.top
            - border.bottom
            - padding.top
            - padding.bottom
            - layout.scrollbar_size.height)
            .max(0.)
    }

    /// Whether `index` has a height, or for a vertical box (`turned`) a width, that is definite
    /// independent of its own content (CSS 2.1 §10.5). A percentage of a containing block whose
    /// chain terminates in an `auto` size is indefinite and must not feed the block's own line
    /// height back into an atomic inline child.
    fn has_definite_thickness(&self, index: usize, turned: bool) -> bool {
        let mut cur = Some(index);
        while let Some(at) = cur {
            let Ok(style) = self.taffy.style(self.boxes[at].taffy) else {
                return false;
            };
            let (size, start, end) = if turned {
                (style.size.width, style.inset.left, style.inset.right)
            } else {
                (style.size.height, style.inset.top, style.inset.bottom)
            };
            let raw = size.into_raw();
            if raw.tag() == CompactLength::LENGTH_TAG {
                return true;
            }
            if raw.tag() == CompactLength::PERCENT_TAG || raw.is_calc() {
                cur = self.boxes[at].parent();
                continue;
            }
            if style.position == taffy::Position::Absolute && !start.is_auto() && !end.is_auto() {
                return true;
            }
            // A block fills the block it is in along its lines, which is not its thickness.
            return turned && !style.writing_mode.is_vertical();
        }
        true
    }

    /// How thick the content box of `index` is across its lines, if its style makes that definite.
    fn definite_thickness(&self, index: usize) -> Option<f32> {
        let mode = self.boxes[index].props.writing_mode;
        if !self.has_definite_thickness(index, mode.is_vertical()) {
            return None;
        }
        let [_, thickness] = self.content_size(index);
        (thickness > SAME).then_some(thickness)
    }

    /// How long the lines of `index` are and how thick its content box is across them.
    fn content_size(&self, index: usize) -> [f32; 2] {
        along_and_across(
            self.boxes[index].props.writing_mode,
            [self.content_width(index), self.content_height(index)],
        )
    }

    /// The distance from the over side of an atom's border box to the baseline it has on a line of
    /// `lines` (CSS Inline 3 §4.2). `None` for a box that has none to give: one with no line in
    /// flow, one that clips (its bottom margin edge is its baseline then) and one whose lines run
    /// another way.
    fn atom_baseline(
        &mut self,
        index: usize,
        lines: WritingMode,
        measurer: &dyn TextMeasurer,
    ) -> Option<f32> {
        let props = &self.boxes[index].props;
        let (rule, own) = (props.baseline, props.writing_mode);
        let size = self.border_size(self.boxes[index].taffy);
        let [_, thickness] = along_and_across(lines, size);
        let last = match rule {
            BaselineRule::FromBottom(up) => return Some(thickness - up),
            BaselineRule::BorderBottom if lines.has_central_baseline() => {
                return Some(thickness / 2.);
            }
            BaselineRule::BorderBottom => return Some(thickness),
            BaselineRule::MarginBottom => return None,
            BaselineRule::Last if props.clips() => return None,
            // CSS Grid 1 §10.8 / CSS Flexbox 1 §8.5: inline-grid / inline-flex baselines are their
            // first baseline, not the last in-flow descendant's last line.
            BaselineRule::Last | BaselineRule::Text | BaselineRule::Content => {
                !props.display.is_flex_or_grid()
            }
            BaselineRule::First => false,
            BaselineRule::Final => true,
        };
        if !own.flows_like(lines) {
            return None;
        }
        let clips = props.clips();
        let at = match self.baseline_of(index, last, measurer) {
            None if rule == BaselineRule::Content && !lines.is_vertical() => {
                let layout = self.taffy.layout(self.boxes[index].taffy).ok()?;
                thickness - layout.border.bottom - layout.padding.bottom
            }
            found => found?,
        };
        // What is scrolled out of a box is not what it stands on (CSS Align 3 §9.1).
        let at = if clips { at.clamp(0., thickness) } else { at };
        // Letters have their head on the right of a vertical line, on the left of one going up.
        let is_from_right = lines.is_vertical() && lines != WritingMode::SidewaysLr;
        Some(if is_from_right { size[0] - at } else { at })
    }

    /// Where the baseline of the first line of a box, or of its last, is: from the top of its
    /// border box, or from its left when its lines are vertical.
    fn baseline_of(
        &mut self,
        index: usize,
        last: bool,
        measurer: &dyn TextMeasurer,
    ) -> Option<f32> {
        let props = &self.boxes[index].props;
        let mode = props.writing_mode;
        let node = self.boxes[index].taffy;
        if props.display.is_flex_or_grid() {
            return self.taffy.baseline(node, last, mode.is_vertical());
        }
        let [length, thickness] = self.content_size(index);
        let layout = self.taffy.layout(node).ok();
        let [left, top, right] = layout.map_or([0.; 3], |l| {
            // The baseline moves with the lines the box does not start at its edge.
            let [top, right, _, left] = room_before_lines(self, index);
            [
                l.border.left + l.padding.left + left,
                l.border.top + l.padding.top + top,
                right,
            ]
        });
        if let Some(ifc) = self.taffy.get_node_context_mut(node) {
            let layout = ifc.layout(length, measurer);
            let line = if last {
                layout.lines.last()
            } else {
                layout.lines.first()
            };
            // A field with no text stands on the baseline its text would have.
            let baseline = match line {
                Some(line) => line.baseline,
                None => ifc.empty_baseline()?,
            };
            return Some(if !mode.is_vertical() {
                top + baseline
            } else if mode.is_block_rtl() {
                left + thickness - right - baseline
            } else {
                left + baseline
            });
        }
        let mut children: Vec<u32> = self.children(index).to_vec();
        if last {
            children.reverse();
        }
        for child in children {
            let child = child as usize;
            let b = &self.boxes[child];
            if b.atomic
                || b.props.float
                || b.props.position.is_out_of_flow()
                || b.props.display == Display::TableCaption
                || b.props.rendered_legend
                || !b.props.writing_mode.flows_like(mode)
            {
                continue;
            }
            if let Some(found) = self.baseline_of(child, last, measurer) {
                let at = self.taffy.layout(self.boxes[child].taffy).map_or(0., |l| {
                    if mode.is_vertical() {
                        l.location.x
                    } else {
                        l.location.y
                    }
                });
                return Some(at + found);
            }
        }
        None
    }

    /// Tells every atom the width of the block it is in. Answers whether any was not told that
    /// before, which means it has to be sized again.
    fn retarget_atoms(&mut self) -> bool {
        self.retarget_atoms_filtered(None)
    }

    fn retarget_atoms_in(&mut self, range: &std::ops::Range<usize>) -> bool {
        self.retarget_atoms_filtered(Some(range))
    }

    fn retarget_atoms_filtered(&mut self, only_in: Option<&std::ops::Range<usize>>) -> bool {
        if self.atoms.is_empty() {
            return false;
        }
        let mut changed = false;
        let mut last_holder: Option<(usize, f32, Option<f32>)> = None;
        for at in 0..self.atoms.len() {
            let (holder, slot) = (self.atoms[at].holder, self.atoms[at].slot);
            if let Some(range) = only_in
                && !range.contains(&holder)
            {
                continue;
            }
            let (width, height) = match last_holder {
                Some((h, w, mh)) if h == holder => (w, mh),
                _ => {
                    let [w, _] = self.content_size(holder);
                    let mh = self.definite_thickness(holder);
                    last_holder = Some((holder, w, mh));
                    (w, mh)
                }
            };
            let node = self.boxes[holder].taffy;
            let Some(ifc) = self.taffy.get_node_context_mut(node) else {
                continue;
            };
            let atom = &mut ifc.atoms[slot];
            if atom.avail.is_none_or(|known| (known - width).abs() > SAME) {
                atom.avail = Some(width);
                changed = true;
            }
            let h_differs = match (atom.avail_h, height) {
                (Some(a), Some(b)) => (a - b).abs() > SAME,
                (None, None) => false,
                _ => true,
            };
            if h_differs {
                atom.avail_h = height;
                changed = true;
            }
        }
        changed
    }

    /// Takes the lines of every block as laid out at the width it ended up with, and where each
    /// atomic inline is in its block.
    fn settle_inline(&mut self, measurer: &dyn TextMeasurer) {
        self.settle_inline_range(0..self.holders.len(), measurer);
    }

    /// Settles only the inline holders whose box index lies inside `box_range` (binary-searched in
    /// the DFS-sorted `self.holders` list).
    fn settle_inline_in(
        &mut self,
        box_range: &std::ops::Range<usize>,
        measurer: &dyn TextMeasurer,
    ) {
        let lo = self.holders.partition_point(|&h| h < box_range.start);
        let hi = self.holders.partition_point(|&h| h < box_range.end);
        self.settle_inline_range(lo..hi, measurer);
    }

    fn settle_inline_range(
        &mut self,
        holder_slice: std::ops::Range<usize>,
        measurer: &dyn TextMeasurer,
    ) {
        let track = self.track_inline_changes;
        for hi in holder_slice {
            let index = self.holders[hi];
            let node = self.boxes[index].taffy;
            let width = if self.boxes[index].props.writing_mode.is_vertical() {
                self.content_height(index)
            } else {
                self.content_width(index)
            };
            let bands_owned: Box<[taffy::FloatBand]> = {
                let bands = self.taffy.leaf_float_bands(node);
                if bands.is_empty() {
                    Box::default()
                } else {
                    bands.into()
                }
            };
            let Some(ifc) = self.taffy.get_node_context_mut(node) else {
                continue;
            };
            if bands_owned.is_empty()
                && let Some(current) = &self.inline[index]
                && ifc.matches_cached_layout(width, current)
            {
                continue;
            }
            let layout = ifc.layout_with_floats(width, &bands_owned, measurer);
            ifc.compact_after_layout();
            if !ifc.atoms.is_empty() {
                for line in &layout.lines {
                    for fragment in &line.fragments {
                        if let Fragment::Atomic { node, rect } = fragment
                            && let Some(atom) = self.box_of(*node)
                        {
                            self.atom_at.insert(atom as u32, [rect.x, rect.y]);
                        }
                    }
                }
            }
            let prev = self.inline[index].replace(Arc::clone(&layout));
            if track && !self.inline_changes.iter().any(|(i, _)| *i == index) {
                self.inline_changes.push((index, prev));
            }
        }
    }
}

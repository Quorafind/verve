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

use std::collections::HashMap;
use std::sync::Arc;

use taffy::{
    AvailableSpace, CompactLength, Dimension, LengthPercentage, LengthPercentageAuto, Size,
};

use crate::inline::{Atom, Fragment, Ifc, RoomFit};
use crate::layout_tree::LayoutTree;
use crate::measure::TextMeasurer;
use crate::props::{BaselineRule, Display, Follow, default_svg_box};
use crate::tree::BoxTree;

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
) -> (bool, RoomFit) {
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
        parent_definite
    };
    let fit = if is_definite {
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
    };
    (is_definite, fit)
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

/// Makes the percentages and deferred `calc()` values of a box's width, margins and padding
/// lengths of `basis`, the width of the content of the block the box is in, and resolves height
/// percentages when the enclosing block has a definite content height (`basis_h`).
fn resolve_percentages(
    taffy: &LayoutTree<Ifc>,
    style: &mut taffy::Style,
    basis: f32,
    basis_h: Option<f32>,
) {
    let dimension = |value: &mut Dimension, b: f32| {
        if let Some(px) = taffy.resolve_relative_compact(value.into_raw(), b) {
            *value = Dimension::length(px);
        }
    };
    dimension(&mut style.size.width, basis);
    dimension(&mut style.min_size.width, basis);
    dimension(&mut style.max_size.width, basis);
    if let Some(bh) = basis_h {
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
        let fits = self.subtree_room_fits_definite(container);
        let mut known: Vec<Option<(f32, f32)>> = vec![None; self.atoms.len()];
        for round in 0..ROUNDS {
            let atoms_changed = self.size_atoms_in(&range, &mut known, measurer);
            if round > 0 && !atoms_changed {
                break;
            }
            let _ = self.taffy.compute_layout_with_measure(
                container_taffy,
                space,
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
        // The min- and max-content widths of an atom that has no percentages and no atoms in
        // it do not depend on the room it is offered: they are worked out in the first round.
        let mut known: Vec<Option<(f32, f32)>> = vec![None; self.atoms.len()];
        for round in 0..ROUNDS {
            let atoms_changed = self.size_atoms(&mut known, measurer);
            if round > 0 && !atoms_changed {
                break;
            }
            self.compute_page(measurer);
            if !self.retarget_atoms() {
                break;
            }
        }
        self.settle_inline(measurer);
    }

    /// Lays out the tree from its root.
    fn compute_page(&mut self, measurer: &dyn TextMeasurer) {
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
        // A layout that fails leaves every box where it was; the previous result stays.
        let _ = self.taffy.compute_layout_with_measure(
            self.root,
            space,
            |known, available, _, context, _, bands, run_mode| {
                context.map_or(taffy::LeafOutput::from_size(Size::ZERO), |ifc| {
                    let fit = fits
                        .get(ifc.box_index as usize)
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
        let _ = self.taffy.mark_dirty(node);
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
                    .1
                });
            let _ = self.taffy.compute_layout_with_measure(
                node,
                space,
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
        let fits = self.subtree_room_fits(index);
        let _ = self.taffy.compute_layout_with_measure(
            node,
            space,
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
    }

    /// Classifies [`RoomFit`] for every box in topological order (parents always precede children).
    fn room_fits(&self) -> Vec<RoomFit> {
        let count = self.boxes.len();
        let mut definite = vec![false; count];
        let mut fits = vec![RoomFit::ShrinkBoth; count];
        for (index, node) in self.boxes.iter().enumerate() {
            let Ok(style) = self.taffy.style(node.taffy) else {
                continue;
            };
            let parent = node.parent();
            let parent_definite = parent.is_none_or(|p| definite[p]);
            let parent_display = parent.map(|p| self.boxes[p].props.display);
            let parent_style = parent.and_then(|p| self.taffy.style(self.boxes[p].taffy).ok());
            let (is_def, fit) = classify_box_fit(
                style,
                node.props.display,
                node.atomic,
                false,
                parent_definite,
                parent_display,
                parent_style,
            );
            definite[index] = is_def;
            fits[index] = fit;
        }
        fits
    }

    /// Classifies [`RoomFit`] for an isolated fixed-size container `root` (`is_definite = true`)
    /// and its non-atomic descendants in O(subtree) time.
    fn subtree_room_fits_definite(
        &self,
        root: usize,
    ) -> verve_dom::fxhash::FxHashMap<usize, RoomFit> {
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
        let mut definite =
            verve_dom::fxhash::FxHashMap::with_capacity_and_hasher(order.len(), Default::default());
        let mut fits =
            verve_dom::fxhash::FxHashMap::with_capacity_and_hasher(order.len(), Default::default());
        definite.insert(root, true);
        fits.insert(root, RoomFit::Fill);
        for index in order.into_iter().skip(1) {
            let node = &self.boxes[index];
            let Ok(style) = self.taffy.style(node.taffy) else {
                continue;
            };
            let parent = node.parent();
            let parent_definite =
                parent.is_some_and(|p| definite.get(&p).copied().unwrap_or(false));
            let parent_display = parent.map(|p| self.boxes[p].props.display);
            let parent_style = parent.and_then(|p| self.taffy.style(self.boxes[p].taffy).ok());
            let (is_def, fit) = classify_box_fit(
                style,
                node.props.display,
                node.atomic,
                false,
                parent_definite,
                parent_display,
                parent_style,
            );
            definite.insert(index, is_def);
            fits.insert(index, fit);
        }
        fits
    }

    /// Classifies [`RoomFit`] for `root` and its non-atomic descendants in O(subtree) time.
    fn subtree_room_fits(&self, root: usize) -> HashMap<usize, RoomFit> {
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
        let mut definite = HashMap::with_capacity(order.len());
        let mut fits = HashMap::with_capacity(order.len());
        for index in order {
            let node = &self.boxes[index];
            let Ok(style) = self.taffy.style(node.taffy) else {
                continue;
            };
            let is_solo_root = index == root;
            let parent = (!is_solo_root).then_some(node.parent()).flatten();
            let parent_definite =
                parent.is_some_and(|p| definite.get(&p).copied().unwrap_or(false));
            let parent_display = parent.map(|p| self.boxes[p].props.display);
            let parent_style = parent.and_then(|p| self.taffy.style(self.boxes[p].taffy).ok());
            let (is_def, fit) = classify_box_fit(
                style,
                node.props.display,
                node.atomic,
                is_solo_root,
                parent_definite,
                parent_display,
                parent_style,
            );
            definite.insert(index, is_def);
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

    /// The width of the border box taffy gave a node.
    pub(crate) fn border_width(&self, node: taffy::NodeId) -> f32 {
        self.taffy
            .layout(node)
            .map_or(0., |layout| layout.size.width)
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
        for at in 0..self.atoms.len() {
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
            let sized = self.size_atom(node, box_index, before, &mut known[at], measurer);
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

    /// The atom with the size its box comes to when its block's content is `atom.avail` wide: as
    /// wide as the content wants, no wider than the room and no narrower than it can be.
    ///
    /// Taffy lays the box out as a root, and a root's percentages are of the space it is offered,
    /// which is not its block's width. So for the sizing, the percentages that refer to the width
    /// of the block are made lengths of it.
    fn size_atom(
        &mut self,
        node: taffy::NodeId,
        box_index: usize,
        atom: Atom,
        known: &mut Option<(f32, f32)>,
        measurer: &dyn TextMeasurer,
    ) -> Atom {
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
                atom.avail.filter(|w| *w > SAME),
                atom.avail_h.filter(|h| *h > SAME),
            ) {
                (Some(w), Some(h)) => [w, h],
                (Some(w), None) => [w, w / ratio],
                (None, Some(h)) => [h * ratio, h],
                (None, None) => default_svg_box(ratio),
            };
            resolved.size.width = Dimension::length(w);
            resolved.size.height = Dimension::length(h);
            if let Some(avail) = atom.avail {
                resolve_percentages(&self.taffy, &mut resolved, avail, atom.avail_h);
            }
            (resolved != **style).then_some(resolved)
        } else {
            match (&original, atom.avail) {
                (Some(style), Some(avail)) => {
                    let mut resolved = (**style).clone();
                    resolve_percentages(&self.taffy, &mut resolved, avail, atom.avail_h);
                    (resolved != **style).then_some(resolved)
                }
                _ => None,
            }
        };
        let changed = resolved.is_some();
        if let Some(resolved) = resolved {
            let _ = self.taffy.set_style(node, resolved);
        }
        let sized = self.fit_atom(node, box_index, atom, known, fixed, measurer);
        if changed && let Some(style) = original {
            let _ = self.taffy.set_style_rc(node, style);
        }
        sized
    }

    fn fit_atom(
        &mut self,
        node: taffy::NodeId,
        box_index: usize,
        mut atom: Atom,
        known: &mut Option<(f32, f32)>,
        fixed: bool,
        measurer: &dyn TextMeasurer,
    ) -> Atom {
        let before = atom.size;
        // The box's layout in taffy is the one of its last `layout_alone`: only when none ran in
        // this call is it the one at the width it was sized to the round before.
        let mut laid_alone = false;
        match *known {
            Some((min, max)) if fixed => (atom.min_width, atom.max_width) = (min, max),
            _ => {
                laid_alone = true;
                self.layout_alone(box_index, AvailableSpace::MinContent, measurer);
                atom.min_width = self.border_width(node);
                self.layout_alone(box_index, AvailableSpace::MaxContent, measurer);
                atom.max_width = self.border_width(node);
                *known = fixed.then_some((atom.min_width, atom.max_width));
            }
        }
        let margins = atom.margin[1].resolve(atom.avail.unwrap_or(0.))
            + atom.margin[3].resolve(atom.avail.unwrap_or(0.));
        let room = atom.avail.map_or(f32::INFINITY, |avail| avail - margins);
        let fit = atom.max_width.min(room.max(atom.min_width));
        if !laid_alone && fixed && (before[0] - fit).abs() < SAME && before[1] > 0. {
            // The same width as the round before, and the box is as that round laid it out.
            return atom;
        }
        self.layout_alone(box_index, AvailableSpace::Definite(fit + margins), measurer);
        atom.size = self
            .taffy
            .layout(node)
            .map_or([0.; 2], |layout| [layout.size.width, layout.size.height]);
        atom.baseline = self.baseline_of(box_index, measurer);
        atom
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
        (layout.size.width - border.left - border.right - padding.left - padding.right).max(0.)
    }

    pub(crate) fn content_height(&self, index: usize) -> f32 {
        let Ok(layout) = self.taffy.layout(self.boxes[index].taffy) else {
            return 0.;
        };
        let (border, padding) = (layout.border, layout.padding);
        (layout.size.height - border.top - border.bottom - padding.top - padding.bottom).max(0.)
    }

    /// Whether `index` has a definite height independent of its own content (CSS 2.1 §10.5).
    /// A percentage height whose containing block chain terminates in an `auto` height is
    /// indefinite and must not feed the block's own line height back into an atomic inline child.
    fn has_definite_height(&self, index: usize) -> bool {
        let mut cur = Some(index);
        while let Some(at) = cur {
            let Ok(style) = self.taffy.style(self.boxes[at].taffy) else {
                return false;
            };
            let raw = style.size.height.into_raw();
            if raw.tag() == CompactLength::LENGTH_TAG {
                return true;
            }
            if raw.tag() == CompactLength::PERCENT_TAG || raw.is_calc() {
                cur = self.boxes[at].parent();
                continue;
            }
            if style.position == taffy::Position::Absolute
                && !style.inset.top.is_auto()
                && !style.inset.bottom.is_auto()
            {
                return true;
            }
            return false;
        }
        true
    }

    /// The definite content height of `index`, if its style gives it a definite height.
    fn definite_content_height(&self, index: usize) -> Option<f32> {
        if !self.has_definite_height(index) {
            return None;
        }
        let layout = self.taffy.layout(self.boxes[index].taffy).ok()?;
        let (border, padding) = (layout.border, layout.padding);
        let h = (layout.size.height - border.top - border.bottom - padding.top - padding.bottom)
            .max(0.);
        (h > SAME).then_some(h)
    }

    /// The distance from the top of a box's border box to the baseline of its last line: an
    /// atomic inline sits on it. `None` for a box with no line in flow, and for one that clips
    /// (its bottom margin edge is its baseline then).
    fn baseline_of(&mut self, index: usize, measurer: &dyn TextMeasurer) -> Option<f32> {
        let rule = self.boxes[index].props.baseline;
        if let BaselineRule::FromBottom(up) = rule {
            return self
                .taffy
                .layout(self.boxes[index].taffy)
                .ok()
                .map(|layout| layout.size.height - up);
        }
        if rule == BaselineRule::BorderBottom {
            return self
                .taffy
                .layout(self.boxes[index].taffy)
                .ok()
                .map(|layout| layout.size.height);
        }
        if rule == BaselineRule::Last && self.boxes[index].props.clips() {
            return None;
        }
        let display = self.boxes[index].props.display;
        let node = self.boxes[index].taffy;
        // CSS Grid 1 §10.8 / CSS Flexbox 1 §8.5: inline-grid / inline-flex baselines are their
        // first baseline computed by Taffy, not the last in-flow descendant's last line.
        if matches!(
            display,
            Display::Grid | Display::InlineGrid | Display::Flex | Display::InlineFlex
        ) {
            return self.taffy.first_baseline_y(node);
        }
        let width = self.content_width(index);
        if let Some(ifc) = self.taffy.get_node_context_mut(node) {
            let layout = ifc.layout(width, measurer);
            // A field with no text stands on the baseline its text would have.
            let baseline = match layout.lines.last() {
                Some(line) => line.baseline,
                None => ifc.empty_baseline()?,
            };
            // The baseline moves with the line a field centres in its box.
            let centre = self.boxes[index].props.centre;
            let offset = self.taffy.layout(node).map_or(0., |l| {
                l.border.top + l.padding.top + crate::layout::lowering(centre, l)
            });
            return Some(offset + baseline);
        }
        let children: Vec<u32> = self.children(index).to_vec();
        for child in children.into_iter().rev() {
            let child = child as usize;
            let b = &self.boxes[child];
            if b.atomic || b.props.float || b.props.position.is_out_of_flow() {
                continue;
            }
            if let Some(found) = self.baseline_of(child, measurer) {
                let top = self
                    .taffy
                    .layout(self.boxes[child].taffy)
                    .map_or(0., |layout| layout.location.y);
                return Some(top + found);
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
                    let w = self.content_width(holder);
                    let mh = self.definite_content_height(holder);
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
            let width = if self
                .taffy
                .get_node_context(node)
                .is_some_and(|ifc| ifc.vertical)
            {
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
            if bands_owned.is_empty()
                && let Some(current) = &self.inline[index]
                && self
                    .taffy
                    .get_node_context(node)
                    .is_some_and(|ifc| ifc.matches_cached_layout(width, current))
            {
                continue;
            }
            let Some(ifc) = self.taffy.get_node_context_mut(node) else {
                continue;
            };
            let layout = ifc.layout_with_floats(width, &bands_owned, measurer);
            ifc.compact_after_layout();
            if !self.atoms.is_empty() {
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

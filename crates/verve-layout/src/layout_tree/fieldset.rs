//! A `<fieldset>` whose legend stands on its border (HTML §15.3.13, "The fieldset and legend
//! elements").
//!
//! Everything else in the fieldset is laid out as in any other box, by whatever its `display` is.
//! The legend is not part of that: it stands in the middle of the border at the block-start side,
//! and where it is thicker than that border, the border takes as much room as the legend does.

use std::rc::Rc;

use taffy::{
    AbsoluteAxis, AvailableSpace, BoxSizing, Layout, LayoutInput, LayoutOutput, LayoutPartialTree,
    LengthPercentage, Line, NodeId, Point, Rect, RequestedAxis, RunMode, Size, SizingMode, Style,
};

use super::{LayoutTree, LayoutView, MeasureFn};

/// The legend of a fieldset, and what it does to the box it is on.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Legend {
    node: u32,
    /// How much thicker than its style says the block-start border is laid out.
    pub(super) raised: Rect<f32>,
    /// How far from the edges of the fieldset its border and background are painted: they start
    /// at the middle of a legend that is thicker than the border.
    pub lowered: Rect<f32>,
    /// The part of the fieldset, `[x, y, width, height]` from its corner, where no border is
    /// painted.
    pub gap: [f32; 4],
}

/// How the lines of a fieldset run: along which axis, and from which ends.
#[derive(Clone, Copy)]
struct Flow {
    along: AbsoluteAxis,
    /// The lines start at the right or at the bottom.
    from_far_end: bool,
    /// The first line is at the right.
    from_right: bool,
}

impl Flow {
    fn of(style: &Style) -> Self {
        let mode = style.writing_mode;
        let along = if mode.is_vertical() {
            AbsoluteAxis::Vertical
        } else {
            AbsoluteAxis::Horizontal
        };
        Self {
            along,
            from_far_end: mode.direction_along(along, style.direction) == taffy::Direction::Rtl,
            from_right: mode.is_block_rtl(),
        }
    }

    /// `[along the lines, across them]`.
    fn axes<T>(self, size: Size<T>) -> [T; 2] {
        match self.along {
            AbsoluteAxis::Horizontal => [size.width, size.height],
            AbsoluteAxis::Vertical => [size.height, size.width],
        }
    }

    fn size<T>(self, [along, across]: [T; 2]) -> Size<T> {
        match self.along {
            AbsoluteAxis::Horizontal => Size {
                width: along,
                height: across,
            },
            AbsoluteAxis::Vertical => Size {
                width: across,
                height: along,
            },
        }
    }

    /// The sides `[line start, line end, block start, block end]`.
    fn sides<T>(self, rect: Rect<T>) -> [T; 4] {
        let Rect {
            left,
            right,
            top,
            bottom,
        } = rect;
        let (lines, blocks) = match (self.along, self.from_right) {
            (AbsoluteAxis::Horizontal, _) => ([left, right], [top, bottom]),
            (AbsoluteAxis::Vertical, false) => ([top, bottom], [left, right]),
            (AbsoluteAxis::Vertical, true) => ([top, bottom], [right, left]),
        };
        let [start, end] = lines;
        let [first, last] = blocks;
        if self.from_far_end {
            [end, start, first, last]
        } else {
            [start, end, first, last]
        }
    }

    /// `value` at the block-start side, and nothing at the others.
    fn at_block_start(self, value: f32) -> Rect<f32> {
        let mut sides = Rect::ZERO;
        match (self.along, self.from_right) {
            (AbsoluteAxis::Horizontal, _) => sides.top = value,
            (AbsoluteAxis::Vertical, true) => sides.right = value,
            (AbsoluteAxis::Vertical, false) => sides.left = value,
        }
        sides
    }

    /// Where in a box of `outer` size something of `size` is that starts `[along, across]` the
    /// lines from the first corner of the box.
    fn place(self, outer: Size<f32>, size: Size<f32>, [along, across]: [f32; 2]) -> Point<f32> {
        let ([outer_along, outer_across], [size_along, size_across]) =
            (self.axes(outer), self.axes(size));
        let along = if self.from_far_end {
            outer_along - size_along - along
        } else {
            along
        };
        let across = if self.from_right {
            outer_across - size_across - across
        } else {
            across
        };
        let at = self.size([along, across]);
        Point {
            x: at.width,
            y: at.height,
        }
    }
}

/// A legend that has been laid out.
struct Standing {
    output: LayoutOutput,
    margins: Rect<f32>,
    /// From the block-start edge of the fieldset to the legend.
    from_edge: f32,
    /// By how much the legend goes further than the border.
    raised: f32,
}

impl<NodeContext> LayoutTree<NodeContext> {
    /// Takes `legend`, a child of `fieldset`, out of what the fieldset lays out by its `display`.
    pub(crate) fn set_legend(&mut self, fieldset: NodeId, legend: NodeId) {
        let parent = usize::from(fieldset);
        let entry = Legend {
            node: usize::from(legend) as u32,
            raised: Rect::ZERO,
            lowered: Rect::ZERO,
            gap: [0.; 4],
        };
        self.legends.insert(parent as u32, entry);
        self.keep_legend_last(parent);
    }

    /// Puts the legend of `parent` after its other children, where it can be left out by counting
    /// one less. A legend that is no child of `parent` any more is forgotten.
    pub(super) fn keep_legend_last(&mut self, parent: usize) {
        if self.legends.is_empty() {
            return;
        }
        let Some(legend) = self.legends.get(&(parent as u32)) else {
            return;
        };
        let start = self.nodes[parent].children_start as usize;
        let len = self.nodes[parent].children_len as usize;
        let children = &mut self.child_pool[start..start + len];
        match children.iter().position(|&child| child == legend.node) {
            Some(at) => children[at..].rotate_left(1),
            None => {
                self.legends.remove(&(parent as u32));
            }
        }
    }

    /// The borders of a box as its style has them, without the room its legend takes in them.
    pub(crate) fn styled_border(&self, node: NodeId) -> Rect<f32> {
        let border = self.layout(node).map_or(Rect::ZERO, |layout| layout.border);
        let raised = self.legend(node).map_or(Rect::ZERO, |legend| legend.raised);
        border + raised.map(|side| -side)
    }

    /// The legend of `node` as it was last laid out, if it is a fieldset with one.
    #[inline]
    pub(crate) fn legend(&self, node: NodeId) -> Option<&Legend> {
        if self.legends.is_empty() {
            return None;
        }
        self.legends.get(&(usize::from(node) as u32))
    }
}

impl<NodeContext, MeasureFunction: MeasureFn<NodeContext>>
    LayoutView<'_, NodeContext, MeasureFunction>
{
    /// Lays out `node`, a fieldset with a legend.
    pub(super) fn compute_fieldset(&mut self, node: NodeId, inputs: LayoutInput) -> LayoutOutput {
        let index = usize::from(node);
        let style = Rc::clone(&self.tree.nodes[index].style);
        self.tree.nodes[index].children_len -= 1;
        let output = self.lay_out_round_legend(node, &style, inputs);
        let data = &mut self.tree.nodes[index];
        data.children_len += 1;
        data.style = style;
        output
    }

    fn lay_out_round_legend(
        &mut self,
        node: NodeId,
        style: &Rc<Style>,
        mut inputs: LayoutInput,
    ) -> LayoutOutput {
        let flow = Flow::of(style);
        let basis = inputs.parent_size.width.unwrap_or(0.);
        let (border, padding) = (
            self.sides(style.border, basis),
            self.sides(style.padding, basis),
        );
        let [around, _] = flow.axes((border + padding).sum_axes());
        let legend = self.legend_node(node);
        if flow.axes(inputs.known_dimensions)[0].is_none() {
            let along = self.length_with_legend(node, style, around, inputs);
            let [_, across] = flow.axes(inputs.known_dimensions);
            inputs.known_dimensions = flow.size([Some(along), across]);
            if inputs.run_mode == RunMode::ComputeSize && inputs.axis == flow.along.into() {
                return LayoutOutput::from_outer_size(flow.size([along, 0.]));
            }
        }
        let [along, across] = flow.axes(inputs.known_dimensions);
        let room = (along.unwrap_or(0.) - around).max(0.);
        let inner_across =
            self.definite_room_across(style, flow, (border, padding), across, inputs);
        let within = flow.size([Some(room), inner_across]);
        let standing = self.stand(legend, (flow, border), within, inputs.run_mode);
        if standing.raised > 0. {
            let grown = self.with_thicker_border(style, flow, &standing, border, inputs);
            self.tree.nodes[usize::from(node)].style = Rc::new(grown);
        }
        let output = self.compute_own(node, inputs, None);
        if inputs.run_mode == RunMode::PerformLayout {
            self.put_legend(
                node,
                (flow, border, padding),
                within,
                output.size,
                &standing,
            );
        }
        output
    }

    fn legend_node(&self, fieldset: NodeId) -> NodeId {
        let legend = self.tree.legends.get(&(usize::from(fieldset) as u32));
        legend.map_or(fieldset, |legend| NodeId::from(legend.node as usize))
    }

    fn sides(&self, sides: Rect<LengthPercentage>, basis: f32) -> Rect<f32> {
        sides.map(|side| {
            let resolved = self.tree.resolve_compact(side.into_raw(), basis);
            resolved.unwrap_or(0.)
        })
    }

    /// The margins of the legend, `auto` ones being nothing until it is put in its place.
    fn legend_margins(&self, legend: NodeId, room: f32) -> Rect<f32> {
        let margin = self.tree.nodes[usize::from(legend)].style.margin;
        margin.map(|side| {
            let resolved = self.tree.resolve_compact(side.into_raw(), room);
            resolved.unwrap_or(0.)
        })
    }

    /// How long the fieldset is along its lines when nothing outside says: it holds the legend as
    /// well as the rest.
    fn length_with_legend(
        &mut self,
        node: NodeId,
        style: &Style,
        around: f32,
        inputs: LayoutInput,
    ) -> f32 {
        let flow = Flow::of(style);
        let probe = LayoutInput {
            run_mode: RunMode::ComputeSize,
            axis: flow.along.into(),
            ..inputs
        };
        let [own, _] = flow.axes(self.compute_own(node, probe, None).size);
        let [parent, _] = flow.axes(inputs.parent_size);
        let resolve = |view: &Self, size: Size<taffy::Dimension>| {
            view.resolve_against(flow.axes(size)[0].into_raw(), parent)
        };
        let is_sized =
            inputs.sizing_mode == SizingMode::InherentSize && resolve(self, style.size).is_some();
        if is_sized {
            return own;
        }
        let legend = self.legend_node(node);
        let [room, _] = flow.axes(inputs.available_space);
        let margins = self.legend_margins(legend, room.into_option().unwrap_or(0.));
        let [margins, _] = flow.axes(margins.sum_axes());
        let room = room.map_definite_value(|room| (room - around - margins).max(0.));
        let within = flow.size([None, None]);
        let needed = self.legend_length(legend, flow, room, within) + margins + around;
        let most = resolve(self, style.max_size).map_or(f32::INFINITY, |most| {
            if style.box_sizing == BoxSizing::ContentBox {
                most + around
            } else {
                most
            }
        });
        own.max(needed.min(most))
    }

    /// The size of the fieldset's content box across its lines, before the legend takes any of it,
    /// if it does not depend on the content: what percentages of the legend are of.
    fn definite_room_across(
        &self,
        style: &Style,
        flow: Flow,
        (border, padding): (Rect<f32>, Rect<f32>),
        known: Option<f32>,
        inputs: LayoutInput,
    ) -> Option<f32> {
        let [_, around] = flow.axes((border + padding).sum_axes());
        if let Some(known) = known {
            return Some((known - around).max(0.));
        }
        let raw = flow.axes(style.size)[1].into_raw();
        let size = self.resolve_against(raw, flow.axes(inputs.parent_size)[1])?;
        let taken = if style.box_sizing == BoxSizing::BorderBox {
            around
        } else {
            0.
        };
        Some((size - taken).max(0.))
    }

    fn resolve_against(&self, raw: taffy::CompactLength, basis: Option<f32>) -> Option<f32> {
        if raw.uses_percentage() {
            self.tree.resolve_compact(raw, basis?)
        } else {
            self.tree.resolve_compact(raw, 0.)
        }
    }

    /// How long the legend is along the lines of the fieldset, where there is `room` for it: as
    /// long as its content if that fits.
    fn legend_length(
        &mut self,
        legend: NodeId,
        flow: Flow,
        room: AvailableSpace,
        within: Size<Option<f32>>,
    ) -> f32 {
        let mut measure = |along: AvailableSpace| {
            let inputs = LayoutInput {
                run_mode: RunMode::ComputeSize,
                sizing_mode: SizingMode::InherentSize,
                axis: flow.along.into(),
                known_dimensions: Size::NONE,
                parent_size: within,
                available_space: flow.size([along, AvailableSpace::MaxContent]),
                vertical_margins_are_collapsible: Line::FALSE,
            };
            flow.axes(self.compute_child(legend, inputs, None).size)[0]
        };
        let AvailableSpace::Definite(room) = room else {
            return measure(room);
        };
        let most = measure(AvailableSpace::MaxContent);
        if most <= room {
            most
        } else {
            measure(AvailableSpace::MinContent).max(room)
        }
    }

    /// Lays the legend out in the content box `within`, and finds how far it goes across the
    /// border.
    fn stand(
        &mut self,
        legend: NodeId,
        (flow, border): (Flow, Rect<f32>),
        within: Size<Option<f32>>,
        run_mode: RunMode,
    ) -> Standing {
        let [room, _] = flow.axes(within).map(|side| side.unwrap_or(0.));
        let margins = self.legend_margins(legend, room);
        let [beside, _] = flow.axes(margins.sum_axes());
        let free = AvailableSpace::Definite((room - beside).max(0.));
        let along = self.legend_length(legend, flow, free, within);
        let inputs = LayoutInput {
            run_mode,
            sizing_mode: SizingMode::InherentSize,
            axis: RequestedAxis::Both,
            known_dimensions: flow.size([Some(along), None]),
            parent_size: within,
            available_space: flow
                .size([AvailableSpace::Definite(along), AvailableSpace::MaxContent]),
            vertical_margins_are_collapsible: Line::FALSE,
        };
        let output = self.compute_child(legend, inputs, None);
        let [_, thickness] = flow.axes(output.size);
        let [_, _, border, _] = flow.sides(border);
        let [_, _, _, after] = flow.sides(margins);
        // The margin before the legend says nothing about where it is.
        let from_edge = ((border - thickness) / 2.).max(0.);
        Standing {
            output,
            margins,
            from_edge,
            raised: (from_edge + thickness + after - border).max(0.),
        }
    }

    /// The style of the fieldset with room for the legend in its border. The room comes out of
    /// what the fieldset has for its content: it is no bigger for it.
    fn with_thicker_border(
        &self,
        style: &Style,
        flow: Flow,
        standing: &Standing,
        border: Rect<f32>,
        inputs: LayoutInput,
    ) -> Style {
        let mut grown = style.clone();
        let thick = taffy::style_helpers::length(flow.sides(border)[2] + standing.raised);
        match (flow.along, flow.from_right) {
            (AbsoluteAxis::Horizontal, _) => grown.border.top = thick,
            (AbsoluteAxis::Vertical, true) => grown.border.right = thick,
            (AbsoluteAxis::Vertical, false) => grown.border.left = thick,
        }
        if style.box_sizing == BoxSizing::ContentBox {
            let [_, parent] = flow.axes(inputs.parent_size);
            for size in [&mut grown.size, &mut grown.min_size, &mut grown.max_size] {
                let side = match flow.along {
                    AbsoluteAxis::Horizontal => &mut size.height,
                    AbsoluteAxis::Vertical => &mut size.width,
                };
                if let Some(px) = self.resolve_against(side.into_raw(), parent) {
                    *side = taffy::style_helpers::length((px - standing.raised).max(0.));
                }
            }
        }
        grown
    }

    /// Puts the legend in its place in a fieldset that is `outer` big, and notes what is to be
    /// painted round it.
    fn put_legend(
        &mut self,
        node: NodeId,
        (flow, border, padding): (Flow, Rect<f32>, Rect<f32>),
        within: Size<Option<f32>>,
        outer: Size<f32>,
        standing: &Standing,
    ) {
        let legend = self.legend_node(node);
        let style = Rc::clone(&self.tree.nodes[usize::from(legend)].style);
        let size = standing.output.size;
        let [along, thickness] = flow.axes(size);
        let [room, _] = flow.axes(within).map(|side| side.unwrap_or(0.));
        let [margin_start, margin_end, ..] = flow.sides(standing.margins);
        let free = (room - along).max(0.);
        let moved = match style.justify_self {
            Some(taffy::AlignItems::CENTER) => free / 2.,
            Some(taffy::AlignItems::END) if free > 0. => free - margin_end,
            _ => 0.,
        };
        let start = flow.sides(border + padding)[0] + margin_start + moved;
        let at = flow.place(outer, size, [start, standing.from_edge]);
        let edge = flow.sides(border)[2];
        let gap_size = flow.size([along, thickness.max(edge)]);
        let gap = flow.place(outer, gap_size, [start, 0.]);
        let entry = Legend {
            node: usize::from(legend) as u32,
            raised: flow.at_block_start(standing.raised),
            lowered: flow.at_block_start(((thickness - edge) / 2.).max(0.)),
            gap: [gap.x, gap.y, gap_size.width, gap_size.height],
        };
        self.tree.legends.insert(usize::from(node) as u32, entry);
        let shift = self.relative_shift(&style, within);
        let layout = Layout {
            order: 0,
            location: Point {
                x: at.x + shift.x,
                y: at.y + shift.y,
            },
            size,
            content_size: standing.output.content_size,
            scrollbar_size: Size::ZERO,
            border: self.sides(style.border, room),
            padding: self.sides(style.padding, room),
            margin: standing.margins,
        };
        self.set_unrounded_layout(legend, &layout);
    }

    /// How far `position: relative` moves the legend from its place.
    fn relative_shift(&self, style: &Style, within: Size<Option<f32>>) -> Point<f32> {
        let inset = style.inset;
        let resolve =
            |side: taffy::LengthPercentageAuto, basis| self.resolve_against(side.into_raw(), basis);
        let [left, right] = [inset.left, inset.right].map(|side| resolve(side, within.width));
        let [top, bottom] = [inset.top, inset.bottom].map(|side| resolve(side, within.height));
        let pick = |first: Option<f32>, second: Option<f32>| {
            first.or_else(|| second.map(|second| -second)).unwrap_or(0.)
        };
        Point {
            x: pick(left, right),
            y: pick(top, bottom),
        }
    }
}

//! A tree as an algorithm written for horizontal lines sees it when the lines run down the page:
//! the axis the lines run along is the horizontal one, and boxes stack from the top.
//! <https://www.w3.org/TR/css-writing-modes-4/#abstract-layout>
use crate::geometry::{Point, Rect, Size};
use crate::style::{
    AlignContent, AlignItems, AlignSelf, BlockContainerStyle, BlockItemStyle, BoxGenerationMode, BoxSizing, CoreStyle,
    Dimension, Direction, LengthPercentage, LengthPercentageAuto, Overflow, Position, TextAlign, WritingMode,
};
use crate::tree::{
    Layout, LayoutBlockContainer, LayoutInput, LayoutOutput, LayoutPartialTree, NodeId, RequestedAxis,
    TraversePartialTree,
};
use crate::util::sys::Vec;
use crate::BlockContext;

/// Swaps the axes of a size.
fn turn_size<T>(size: Size<T>) -> Size<T> {
    Size { width: size.height, height: size.width }
}

/// Swaps the axes of the input of a layout, which is the same in both directions.
fn turn_input(input: LayoutInput) -> LayoutInput {
    LayoutInput {
        axis: match input.axis {
            RequestedAxis::Horizontal => RequestedAxis::Vertical,
            RequestedAxis::Vertical => RequestedAxis::Horizontal,
            RequestedAxis::Both => RequestedAxis::Both,
        },
        known_dimensions: turn_size(input.known_dimensions),
        parent_size: turn_size(input.parent_size),
        available_space: turn_size(input.available_space),
        ..input
    }
}

/// How the page is turned: the axes swapped, and boxes stacked from the right side of it when
/// `from_right`.
#[derive(Clone, Copy)]
struct Turn {
    /// Whether the top of the turned tree is the right side of the page
    from_right: bool,
}

impl Turn {
    /// Names the sides as the turned tree does.
    fn rect<T>(self, rect: Rect<T>) -> Rect<T> {
        let (top, bottom) = if self.from_right { (rect.right, rect.left) } else { (rect.left, rect.right) };
        Rect { left: rect.top, right: rect.bottom, top, bottom }
    }

    /// Names the sides as the page does.
    fn rect_back<T>(self, rect: Rect<T>) -> Rect<T> {
        let (left, right) = if self.from_right { (rect.bottom, rect.top) } else { (rect.top, rect.bottom) };
        Rect { top: rect.left, bottom: rect.right, left, right }
    }

    /// Measures an offset across the page from the other side when that is where boxes stack from.
    fn across(self, offset: f32, width: f32) -> f32 {
        if self.from_right {
            width - offset
        } else {
            offset
        }
    }

    /// What was laid out on the page as the turned tree has it.
    fn output(self, output: LayoutOutput) -> LayoutOutput {
        let width = output.size.width;
        let turn = |at: Point<Option<f32>>| Point { x: at.y, y: at.x.map(|x| self.across(x, width)) };
        LayoutOutput {
            size: turn_size(output.size),
            #[cfg(feature = "content_size")]
            content_size: turn_size(output.content_size),
            first_baselines: turn(output.first_baselines),
            last_baselines: turn(output.last_baselines),
            ..output
        }
    }

    /// What was laid out in the turned tree as the page has it.
    fn output_back(self, output: LayoutOutput) -> LayoutOutput {
        let width = output.size.height;
        let turn = |at: Point<Option<f32>>| Point { x: at.y.map(|y| self.across(y, width)), y: at.x };
        LayoutOutput {
            size: turn_size(output.size),
            #[cfg(feature = "content_size")]
            content_size: turn_size(output.content_size),
            first_baselines: turn(output.first_baselines),
            last_baselines: turn(output.last_baselines),
            ..output
        }
    }

    /// Where a box of a container `width` wide is on the page.
    fn layout_back(self, layout: &Layout, width: f32) -> Layout {
        let far = if self.from_right { layout.size.height } else { 0.0 };
        Layout {
            location: Point { x: self.across(layout.location.y, width) - far, y: layout.location.x },
            size: turn_size(layout.size),
            #[cfg(feature = "content_size")]
            content_size: turn_size(layout.content_size),
            scrollbar_size: turn_size(layout.scrollbar_size),
            border: self.rect_back(layout.border),
            padding: self.rect_back(layout.padding),
            margin: self.rect_back(layout.margin),
            ..*layout
        }
    }
}

/// A style whose sides and axes are those of the turned tree.
pub(crate) struct TurnedStyle<S> {
    /// The style on the page
    style: S,
    /// How the page is turned
    turn: Turn,
}

impl<S: CoreStyle> CoreStyle for TurnedStyle<S> {
    type CustomIdent = S::CustomIdent;

    fn box_generation_mode(&self) -> BoxGenerationMode {
        self.style.box_generation_mode()
    }
    fn is_block(&self) -> bool {
        self.style.is_block()
    }
    fn is_compressible_replaced(&self) -> bool {
        self.style.is_compressible_replaced()
    }
    fn box_sizing(&self) -> BoxSizing {
        self.style.box_sizing()
    }
    fn direction(&self) -> Direction {
        self.style.direction()
    }
    fn writing_mode(&self) -> WritingMode {
        self.style.writing_mode()
    }
    fn overflow(&self) -> Point<Overflow> {
        self.style.overflow().transpose()
    }
    fn scrollbar_width(&self) -> f32 {
        self.style.scrollbar_width()
    }
    fn scrollbar_gutter(&self) -> Option<Rect<f32>> {
        self.style.scrollbar_gutter().map(|rect| self.turn.rect(rect))
    }
    fn position(&self) -> Position {
        self.style.position()
    }
    fn inset(&self) -> Rect<LengthPercentageAuto> {
        self.turn.rect(self.style.inset())
    }
    fn size(&self) -> Size<Dimension> {
        turn_size(self.style.size())
    }
    fn min_size(&self) -> Size<Dimension> {
        turn_size(self.style.min_size())
    }
    fn max_size(&self) -> Size<Dimension> {
        turn_size(self.style.max_size())
    }
    fn aspect_ratio(&self) -> Option<f32> {
        self.style.aspect_ratio().map(f32::recip)
    }
    fn margin(&self) -> Rect<LengthPercentageAuto> {
        self.turn.rect(self.style.margin())
    }
    fn padding(&self) -> Rect<LengthPercentage> {
        self.turn.rect(self.style.padding())
    }
    fn border(&self) -> Rect<LengthPercentage> {
        self.turn.rect(self.style.border())
    }
}

impl<S: BlockContainerStyle> BlockContainerStyle for TurnedStyle<S> {
    fn text_align(&self) -> TextAlign {
        self.style.text_align()
    }
    fn align_content(&self) -> Option<AlignContent> {
        self.style.align_content()
    }
    fn justify_items(&self) -> Option<AlignItems> {
        self.style.justify_items()
    }
}

impl<S: BlockItemStyle> BlockItemStyle for TurnedStyle<S> {
    fn is_table(&self) -> bool {
        self.style.is_table()
    }
    fn align_self(&self) -> Option<AlignSelf> {
        self.style.justify_self()
    }
    fn justify_self(&self) -> Option<AlignSelf> {
        self.style.align_self()
    }
    #[cfg(feature = "float_layout")]
    fn float(&self) -> crate::Float {
        self.style.float()
    }
    #[cfg(feature = "float_layout")]
    fn clear(&self) -> crate::Clear {
        self.style.clear()
    }
}

/// The turned tree. Where its boxes are on the page is only known when their container has its
/// width: they are held until then.
pub(crate) struct Turned<'t, Tree> {
    /// The tree on the page
    tree: &'t mut Tree,
    /// How the page is turned
    turn: Turn,
    /// The boxes placed so far
    placed: Vec<(NodeId, Layout)>,
}

impl<Tree: LayoutBlockContainer> Turned<'_, Tree> {
    /// Runs `layout` on the container `node`, whose lines run as `mode` says, in the turned tree.
    pub(crate) fn lay_out(
        tree: &mut Tree,
        mode: WritingMode,
        input: LayoutInput,
        layout: impl FnOnce(&mut Turned<'_, Tree>, LayoutInput) -> LayoutOutput,
    ) -> LayoutOutput {
        let turn = Turn { from_right: mode.is_block_rtl() };
        let mut turned = Turned { tree, turn, placed: Vec::new() };
        let output = turn.output_back(layout(&mut turned, turn_input(input)));
        let Turned { tree, placed, .. } = turned;
        for (child, layout) in placed {
            tree.set_unrounded_layout(child, &turn.layout_back(&layout, output.size.width));
        }
        output
    }
}

impl<Tree: LayoutBlockContainer> TraversePartialTree for Turned<'_, Tree> {
    type ChildIter<'a>
        = Tree::ChildIter<'a>
    where
        Self: 'a;

    fn child_ids(&self, parent_node_id: NodeId) -> Self::ChildIter<'_> {
        self.tree.child_ids(parent_node_id)
    }
    fn child_count(&self, parent_node_id: NodeId) -> usize {
        self.tree.child_count(parent_node_id)
    }
    fn get_child_id(&self, parent_node_id: NodeId, child_index: usize) -> NodeId {
        self.tree.get_child_id(parent_node_id, child_index)
    }
}

impl<Tree: LayoutBlockContainer> LayoutPartialTree for Turned<'_, Tree> {
    type CoreContainerStyle<'a>
        = TurnedStyle<Tree::CoreContainerStyle<'a>>
    where
        Self: 'a;
    type CustomIdent = Tree::CustomIdent;

    fn get_core_container_style(&self, node_id: NodeId) -> Self::CoreContainerStyle<'_> {
        TurnedStyle { style: self.tree.get_core_container_style(node_id), turn: self.turn }
    }
    fn resolve_calc_value(&self, val: *const (), basis: f32) -> f32 {
        self.tree.resolve_calc_value(val, basis)
    }
    fn set_unrounded_layout(&mut self, node_id: NodeId, layout: &Layout) {
        self.placed.push((node_id, *layout));
    }
    fn compute_child_layout(&mut self, node_id: NodeId, inputs: LayoutInput) -> LayoutOutput {
        self.turn.output(self.tree.compute_child_layout(node_id, turn_input(inputs)))
    }
}

impl<Tree: LayoutBlockContainer> LayoutBlockContainer for Turned<'_, Tree> {
    type BlockContainerStyle<'a>
        = TurnedStyle<Tree::BlockContainerStyle<'a>>
    where
        Self: 'a;
    type BlockItemStyle<'a>
        = TurnedStyle<Tree::BlockItemStyle<'a>>
    where
        Self: 'a;

    fn get_block_container_style(&self, node_id: NodeId) -> Self::BlockContainerStyle<'_> {
        TurnedStyle { style: self.tree.get_block_container_style(node_id), turn: self.turn }
    }
    fn get_block_child_style(&self, child_node_id: NodeId) -> Self::BlockItemStyle<'_> {
        TurnedStyle { style: self.tree.get_block_child_style(child_node_id), turn: self.turn }
    }
    /// The floats in `block_ctx` are where the turned tree has them.
    fn compute_block_child_layout(
        &mut self,
        node_id: NodeId,
        inputs: LayoutInput,
        block_ctx: Option<&mut BlockContext<'_>>,
    ) -> LayoutOutput {
        self.turn.output(self.tree.compute_block_child_layout(node_id, turn_input(inputs), block_ctx))
    }
}

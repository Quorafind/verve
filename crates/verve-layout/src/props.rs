//! A node's computed style, read into what layout and painting need: the taffy style, and the
//! rest of CSS that taffy has no word for (stacking, clipping, sticky offsets, paint).
//!
//! The cascade leaves every property as text and only writes what a rule declared, so each read
//! starts from CSS's initial value. Lengths that cannot be read (such as container query units)
//! fall back to `auto` and are counted in [`BoxProps::unsupported`], so a page that leans on them
//! can be told.

use taffy::style_helpers::{TaffyAuto, auto, length, percent, zero};
use taffy::{
    AlignContent, AlignItems, BoxSizing, Clear, Dimension, FlexDirection, FlexWrap, Float,
    LengthPercentage, LengthPercentageAuto, Overflow, Point, Rect, Size,
};
use verve_dom::css::{Style, color_with, initial_value};
use verve_dom::{NodeId, Snapshot};

use crate::calc_expr::{CalcExpr, encode_calc_handle};
use crate::display_list::{AppRegionKind, Cursor, Rgba};
use crate::grid::{self, Raw};
use crate::paint_style::{Paint, border_side_width};
pub(crate) use crate::props_anchor::{AnchorSide, AnchorSpec, MultiCol};
use crate::props_anchor::{
    apply_flow_modes, parse_svg_viewbox, read_anchor_spec, read_multicol, svg_attr_dim,
};
use crate::replaced::{self, Replaced};
use crate::transform::{BoxTransform, parse_box_transform};
use crate::value::{
    Dim, DimVal, Units, call_arguments, length_percent, length_percent_calc, number, pixels,
};

/// CSS's `display`, reduced to what layout tells apart.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Display {
    None,
    /// The element has no box and its children take its place.
    Contents,
    /// An inline box: until P31's line layout it has no box, and its children are lifted as for
    /// `contents`.
    Inline,
    Block,
    FlowRoot,
    ListItem,
    Flex,
    Grid,
    InlineBlock,
    InlineFlex,
    InlineGrid,
    Table,
    TableHeaderGroup,
    TableRowGroup,
    TableFooterGroup,
    TableRow,
    TableCell,
    TableCaption,
    /// `table-column` and `table-column-group`: no box of their own.
    TableColumn,
}

impl Display {
    pub(crate) fn parse(text: &str) -> Self {
        let mut words = text.split_whitespace();
        let w0 = words.next();
        let w1 = words.next();
        let w2 = words.next();
        let w3 = words.next();
        match (w0, w1, w2, w3) {
            (Some("none"), None, None, None) => Display::None,
            (Some("contents"), None, None, None) => Display::Contents,
            (Some("inline"), None, None, None) | (Some("inline"), Some("flow"), None, None) => {
                Display::Inline
            }
            (Some("block" | "-webkit-box"), None, None, None)
            | (Some("block"), Some("flow"), None, None) => Display::Block,
            (Some("flow-root"), None, None, None)
            | (Some("block"), Some("flow-root"), None, None) => Display::FlowRoot,
            (Some("list-item"), None, None, None)
            | (Some("block"), Some("flow"), Some("list-item"), None) => Display::ListItem,
            (Some("flex"), None, None, None) | (Some("block"), Some("flex"), None, None) => {
                Display::Flex
            }
            (Some("grid"), None, None, None) | (Some("block"), Some("grid"), None, None) => {
                Display::Grid
            }
            (Some("inline-block"), None, None, None)
            | (Some("inline"), Some("flow-root"), None, None) => Display::InlineBlock,
            (Some("inline-flex" | "-webkit-inline-box"), None, None, None)
            | (Some("inline"), Some("flex"), None, None) => Display::InlineFlex,
            (Some("inline-grid"), None, None, None)
            | (Some("inline"), Some("grid"), None, None) => Display::InlineGrid,
            (Some("table" | "inline-table"), None, None, None) => Display::Table,
            (Some("table-header-group"), None, None, None) => Display::TableHeaderGroup,
            (Some("table-row-group"), None, None, None) => Display::TableRowGroup,
            (Some("table-footer-group"), None, None, None) => Display::TableFooterGroup,
            (Some("table-row"), None, None, None) => Display::TableRow,
            (Some("table-cell"), None, None, None) => Display::TableCell,
            (Some("table-caption"), None, None, None) => Display::TableCaption,
            (Some("table-column" | "table-column-group"), None, None, None) => Display::TableColumn,
            _ => Display::Inline,
        }
    }

    /// Whether the element's children take the element's place in the tree.
    pub(crate) fn is_transparent(self) -> bool {
        matches!(
            self,
            Display::Contents
                | Display::Inline
                | Display::TableHeaderGroup
                | Display::TableRowGroup
                | Display::TableFooterGroup
                | Display::TableRow
        )
    }

    /// Whether the element is an internal table box that requires a table wrapper when outside
    /// an explicit `display: table` container.
    pub(crate) fn is_table_internal(self) -> bool {
        matches!(
            self,
            Display::TableHeaderGroup
                | Display::TableRowGroup
                | Display::TableFooterGroup
                | Display::TableRow
                | Display::TableCell
                | Display::TableCaption
        )
    }

    /// Whether the element is laid out as a box of its own.
    pub(crate) fn has_box(self) -> bool {
        !self.is_transparent() && !matches!(self, Display::None | Display::TableColumn)
    }

    /// Whether the element lays its children out as flex or grid items.
    pub(crate) fn is_flex_or_grid(self) -> bool {
        matches!(
            self,
            Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid
        )
    }

    /// What the display is for a box that is an item of a flex or grid container, or floats, or is
    /// out of flow: an inline-level display turns into its block-level twin (CSS Display 3, 2.7).
    pub(crate) fn blockified(self) -> Self {
        match self {
            Display::Inline => Display::Block,
            Display::InlineBlock => Display::FlowRoot,
            Display::InlineFlex => Display::Flex,
            Display::InlineGrid => Display::Grid,
            other => other,
        }
    }
}

/// CSS's `position`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Position {
    Static,
    Relative,
    Absolute,
    Fixed,
    Sticky,
}

impl Position {
    pub(crate) fn parse(text: &str) -> Self {
        match text.trim() {
            "relative" => Position::Relative,
            "absolute" => Position::Absolute,
            "fixed" => Position::Fixed,
            "sticky" | "-webkit-sticky" => Position::Sticky,
            _ => Position::Static,
        }
    }

    /// Whether the box sits outside the flow, placed by its insets.
    pub(crate) fn is_out_of_flow(self) -> bool {
        matches!(self, Position::Absolute | Position::Fixed)
    }

    /// Whether `top`/`left` and the others place the box.
    pub(crate) fn is_positioned(self) -> bool {
        self != Position::Static
    }
}

/// What `overflow` does along an axis.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Clip {
    Visible,
    /// Cut to the padding box and not scrollable by a person.
    Hidden,
    Scroll,
    Auto,
}

impl Clip {
    pub(crate) fn parse(text: &str) -> Self {
        match text.trim() {
            "hidden" | "clip" => Clip::Hidden,
            "scroll" => Clip::Scroll,
            "auto" | "overlay" => Clip::Auto,
            _ => Clip::Visible,
        }
    }

    pub(crate) fn clips(self) -> bool {
        self != Clip::Visible
    }
}

/// What a box does with the pointer and the scrollbars.
#[derive(Clone)]
pub(crate) struct Input {
    /// `visibility` is `visible`.
    pub visible: bool,
    pub pointer_events: bool,
    pub cursor: Cursor,
    pub app_region: Option<AppRegionKind>,
    /// `scrollbar-width` is not `none`.
    pub scrollbar: bool,
}

/// Everything layout and painting read of one node.
#[derive(Clone)]
pub(crate) struct BoxProps {
    pub display: Display,
    pub position: Position,
    pub float: bool,
    pub z_index: Option<i32>,
    pub order: i32,
    pub opacity: f32,
    pub overflow: [Clip; 2],
    pub transform: Option<BoxTransform>,
    /// `top`, `right`, `bottom`, `left` of a sticky box, as pixel or percentage lengths.
    pub sticky: [Option<Dim>; 4],
    /// The taffy style, as it was read: what the taffy node was made from. Held while the box is
    /// built, and by a box whose taffy style layout changes (see [`crate::tree::BoxNode::settled`]);
    /// for every other box taffy's own copy is the same, and this is `None`
    /// ([`crate::tree::BoxTree::style_of`]).
    pub style: Option<Box<taffy::Style>>,
    pub paint: Paint,
    pub input: Input,
    /// A `filter`, `mix-blend-mode`, `isolation: isolate`, `contain: paint` or a `will-change` for
    /// one of them: the box starts a stacking context whatever else it is.
    pub isolated: bool,
    /// A box that absolute and fixed descendants are placed in, besides the positioned ones: it
    /// has a transform, a filter, a perspective or contains layout or paint.
    pub contains_fixed: bool,
    /// A form control that shows what it shows by itself: what scrolls in it is its own text, not
    /// the intrinsic size layout measures it with.
    pub draws_itself: bool,
    /// The share (`0.05` for `5%`) or calc index of a percentage/calc `padding-top` and
    /// `padding-bottom`, which taffy resolves against the wrong side and layout puts right afterwards.
    pub padding_percent: [Option<VerticalPadding>; 2],
    /// Deferred `calc()` / `min()` / `max()` / `clamp()` expressions referenced by box-local calc
    /// handles inside `self.style`. `None` for boxes without mixed calc values.
    pub calcs: Option<Box<[CalcExpr]>>,
    /// CSS Sizing Level 3 intrinsic width keyword (`min-content`, `max-content`, `fit-content`).
    pub intrinsic_width: Option<IntrinsicSize>,
    /// The height of the one line a field shows when the field centres it in its box (an input,
    /// a drop-down, a push button), which layout does where it reads the padding.
    pub centre: Option<f32>,
    /// How many properties fell back to `auto` or to their initial value.
    pub unsupported: u32,
    pub grid_areas: grid::Areas,
    /// The picture a replaced element shows, once it has arrived.
    pub picture: Option<Replaced>,
    /// How a picture's size follows its ratio, which layout works out after the first pass.
    pub follow: Follow,
    /// The content size of a form control (P32). In a flex or grid container the style keeps
    /// `auto` and the box measures as this wide and high, so the control can stretch there.
    pub intrinsic: [Option<f32>; 2],
    /// Where the box's baseline is, for the boxes that do not follow the usual rule.
    pub baseline: BaselineRule,
    /// Element is currently in the document's Top Layer (e.g. `<dialog>.showModal()`).
    pub top_layer: bool,
    /// CSS Anchor Positioning metadata (`anchor-name`, `position-anchor`, `anchor()` insets).
    pub anchor: Option<Box<AnchorSpec>>,
    /// CSS Subgrid flags `[columns_is_subgrid, rows_is_subgrid]`.
    pub subgrid: [bool; 2],
    /// CSS Multi-column container parameters (`column-count` / `column-width` / `column-gap`).
    pub multicol: Option<MultiCol>,
}

/// Intrinsic width keyword from CSS Sizing Level 3 (`min-content`, `max-content`, `fit-content`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum IntrinsicSize {
    Min,
    Max,
    Fit,
}

/// Vertical padding (`padding-top` / `padding-bottom`) that depends on the containing block's
/// width rather than its height.
#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) enum VerticalPadding {
    Percent(f32),
    /// Index into [`BoxProps::calcs`].
    Calc(u32),
}

/// Where an atomic inline's baseline is.
#[derive(Copy, Clone, Debug, PartialEq, Default)]
pub(crate) enum BaselineRule {
    /// This far above the bottom of the border box (a colour well, a list box's last row).
    FromBottom(f32),
    /// The last line in flow, or the bottom margin edge for a box that clips or has none.
    #[default]
    Last,
    /// The last line, even if the box clips: a text input cuts what is too long, and its
    /// baseline is still its text's.
    Text,
    /// The bottom of the border box: a check box, a radio button, a slider.
    BorderBottom,
}

/// How the size of a replaced element with a picture follows the picture's ratio (CSS 2.1,
/// 10.3.2 and 10.4). Taffy's own aspect ratio carries a limit on one side across to the other,
/// which Chromium does not do for a side that was given, so layout does it.
#[derive(Copy, Clone, Debug, PartialEq, Default)]
pub(crate) enum Follow {
    #[default]
    Nothing,
    /// The width is given: the height is the used width over the ratio.
    Height(f32),
    /// The height is given: the width is the used height times the ratio.
    Width(f32),
    /// Neither is given: the size is the picture's own (the content size here), cut by the
    /// limits on both sides as the table of CSS 2.1, 10.4, has it.
    Natural([f32; 2]),
    /// An inline `<svg>` with a `viewBox` ratio and no explicit CSS/HTML width or height: fills a
    /// definite container (`100%`) or derives the missing side from its `viewBox` ratio.
    SvgAuto(f32),
}

/// Default object size inside `300x150` preserving `ratio` (CSS Images 3 §5.3.1).
pub(crate) fn default_svg_box(ratio: f32) -> [f32; 2] {
    if ratio >= 2. {
        [300., 300. / ratio]
    } else {
        [150. * ratio, 150.]
    }
}

impl BoxProps {
    /// The properties of an anonymous block box: in flow, drawing nothing, taking no pointer.
    pub(crate) fn anonymous() -> Self {
        Self {
            display: Display::Block,
            position: Position::Static,
            float: false,
            z_index: None,
            order: 0,
            opacity: 1.,
            overflow: [Clip::Visible; 2],
            transform: None,
            sticky: [None; 4],
            style: Some(Box::default()),
            paint: Paint::none(),
            input: Input {
                visible: true,
                pointer_events: false,
                cursor: Cursor::Auto,
                app_region: None,
                scrollbar: false,
            },
            isolated: false,
            contains_fixed: false,
            draws_itself: false,
            padding_percent: [None; 2],
            calcs: None,
            intrinsic_width: None,
            centre: None,
            unsupported: 0,
            grid_areas: grid::Areas::default(),
            picture: None,
            follow: Follow::Nothing,
            intrinsic: [None; 2],
            baseline: BaselineRule::Last,
            top_layer: false,
            anchor: None,
            subgrid: [false; 2],
            multicol: None,
        }
    }

    /// An anonymous `display: table` box wrapping orphan table-internal children.
    pub(crate) fn anonymous_table() -> Self {
        let mut props = Self::anonymous();
        props.display = Display::Table;
        let style = props.style_mut();
        style.display = taffy::Display::Grid;
        style.item_is_table = true;
        style.box_sizing = BoxSizing::BorderBox;
        props
    }

    /// Whether the box starts a stacking context of its own.
    pub(crate) fn is_stacking_context(&self, in_flex_or_grid: bool) -> bool {
        self.top_layer
            || self.position == Position::Fixed
            || self.position == Position::Sticky
            || self.opacity < 1.
            || self.transform.is_some()
            || self.isolated
            || (self.z_index.is_some() && (self.position.is_positioned() || in_flex_or_grid))
    }

    /// Whether the box is a scroll container on either axis.
    pub(crate) fn clips(&self) -> bool {
        self.overflow[0].clips() || self.overflow[1].clips()
    }

    /// The box-local deferred `calc()` expressions, if any.
    pub(crate) fn calcs(&self) -> &[CalcExpr] {
        self.calcs.as_deref().unwrap_or(&[])
    }

    /// The style, for what builds the box: it is there until the box is built.
    pub(crate) fn style(&self) -> &taffy::Style {
        self.style
            .as_deref()
            .expect("a box being built has its style")
    }

    /// The style, to change while the box is built.
    pub(crate) fn style_mut(&mut self) -> &mut taffy::Style {
        self.style
            .as_deref_mut()
            .expect("a box being built has its style")
    }

    /// Whether `other` is the same box but for its looks: everything but `paint`, `opacity` and
    /// `input` is equal, so laying the box out again would give what it has. Every field is named
    /// here, so one that is added and not named is a compile error rather than a stale layout.
    ///
    /// `taffy_style` is the taffy node's style, which stands for the style of a box that has let go
    /// of its own copy.
    pub(crate) fn same_but_looks(
        &self,
        other: &BoxProps,
        taffy_style: Option<&taffy::Style>,
    ) -> bool {
        let BoxProps {
            display,
            position,
            float,
            z_index,
            order,
            opacity: _,
            overflow,
            transform,
            sticky,
            style: _,
            paint: _,
            input: _,
            isolated,
            contains_fixed,
            draws_itself,
            padding_percent,
            calcs,
            intrinsic_width,
            centre,
            unsupported,
            grid_areas,
            picture,
            follow,
            intrinsic,
            baseline,
            top_layer,
            anchor,
            subgrid,
            multicol,
        } = self;
        *display == other.display
            && *position == other.position
            && *float == other.float
            && *z_index == other.z_index
            && *order == other.order
            && *overflow == other.overflow
            && *transform == other.transform
            && *sticky == other.sticky
            && *calcs == other.calcs
            && *intrinsic_width == other.intrinsic_width
            && self
                .style
                .as_deref()
                .or(taffy_style)
                .is_some_and(|style| Some(style) == other.style.as_deref())
            && *isolated == other.isolated
            && *contains_fixed == other.contains_fixed
            && *draws_itself == other.draws_itself
            && *padding_percent == other.padding_percent
            && *centre == other.centre
            && *unsupported == other.unsupported
            && *grid_areas == other.grid_areas
            && *picture == other.picture
            && *follow == other.follow
            && *intrinsic == other.intrinsic
            && *baseline == other.baseline
            && *top_layer == other.top_layer
            && *anchor == other.anchor
            && *subgrid == other.subgrid
            && *multicol == other.multicol
    }

    /// Whether `other` keeps the same box-tree topology and layout-tree invariants as `self` so
    /// the box can be restyled in place (`taffy.set_style`) without rebuilding `BoxTree`.
    /// Every field is named so adding one without deciding is a compile error.
    pub(crate) fn same_structure(&self, other: &BoxProps) -> bool {
        let BoxProps {
            display,
            position,
            float,
            z_index: _,
            order,
            opacity: _,
            overflow,
            transform: _,
            sticky,
            style: _,
            paint: _,
            input: _,
            isolated,
            contains_fixed,
            draws_itself,
            padding_percent,
            calcs: _,
            intrinsic_width: _,
            centre,
            unsupported: _,
            grid_areas,
            picture,
            follow,
            intrinsic,
            baseline,
            top_layer,
            anchor,
            subgrid,
            multicol,
        } = self;
        *display == other.display
            && *position == other.position
            && *float == other.float
            && *order == other.order
            && *overflow == other.overflow
            && *sticky == other.sticky
            && *isolated == other.isolated
            && *contains_fixed == other.contains_fixed
            && *draws_itself == other.draws_itself
            && *padding_percent == other.padding_percent
            && *centre == other.centre
            && *grid_areas == other.grid_areas
            && *picture == other.picture
            && *follow == other.follow
            && *intrinsic == other.intrinsic
            && *baseline == other.baseline
            && *top_layer == other.top_layer
            && *anchor == other.anchor
            && *subgrid == other.subgrid
            && *multicol == other.multicol
    }
}

/// What reading a node needs besides the node.
pub(crate) struct ReadContext<'a> {
    pub snapshot: &'a Snapshot,
    pub root_font_size: f32,
    /// The grid areas of the box the node is an item of, if that box is a grid.
    pub parent_areas: Option<&'a grid::Areas>,
    /// The node is an item of a flex or grid container: its display is blockified.
    pub blockify: bool,
    /// The node is a direct item of a grid container (reads `grid-row` / `grid-column`).
    pub in_grid: bool,
}

const MARGIN_SIDES: [&str; 4] = ["margin-top", "margin-right", "margin-bottom", "margin-left"];
const PADDING_SIDES: [&str; 4] = [
    "padding-top",
    "padding-right",
    "padding-bottom",
    "padding-left",
];
const BORDER_WIDTH_SIDES: [&str; 4] = [
    "border-top-width",
    "border-right-width",
    "border-bottom-width",
    "border-left-width",
];
const BORDER_STYLE_SIDES: [&str; 4] = [
    "border-top-style",
    "border-right-style",
    "border-bottom-style",
    "border-left-style",
];

/// Fast display classification for `node` without constructing `BoxProps` or `Paint`.
/// Matches `read_props` (including blockification and unstyled `<slot>` -> `contents`).
pub(crate) fn effective_display(snapshot: &Snapshot, node: NodeId, blockify: bool) -> Display {
    let style = snapshot.node_style(node);
    let tag = snapshot.dom.get(node).and_then(|n| n.tag());
    let declared_display = style.and_then(|s| s.get("display")).map(String::as_str);
    if tag == Some("slot") && declared_display.is_none() {
        return Display::Contents;
    }
    let position = Position::parse(
        style
            .and_then(|s| s.get("position"))
            .map_or("static", String::as_str),
    );
    let float = !position.is_out_of_flow()
        && is_float_keyword(
            style
                .and_then(|s| s.get("float"))
                .map_or("none", String::as_str),
        );
    let mut display = Display::parse(
        declared_display
            .or_else(|| initial_value("display", tag))
            .unwrap_or("inline"),
    );
    if float || position.is_out_of_flow() || blockify {
        display = display.blockified();
    }
    display
}

struct Reader<'a> {
    snapshot: &'a Snapshot,
    node: NodeId,
    style: Option<&'a Style>,
    units: Units,
    color: Rgba,
    unsupported: u32,
    padding_percent: [Option<VerticalPadding>; 2],
    calcs: Vec<CalcExpr>,
    intrinsic_width: Option<IntrinsicSize>,
}

impl<'a> Reader<'a> {
    fn new(context: &ReadContext<'a>, node: NodeId) -> Self {
        let snapshot = context.snapshot;
        let mut reader = Self {
            snapshot,
            node,
            style: snapshot.node_style(node),
            units: Units::new(16., context.root_font_size, snapshot.viewport),
            color: [0., 0., 0., 1.],
            unsupported: 0,
            padding_percent: [None; 2],
            calcs: Vec::new(),
            intrinsic_width: None,
        };
        if let Some(size) = reader
            .text("font-size")
            .and_then(|t| pixels(t, &reader.units))
        {
            reader.units.font_size = size;
        }
        reader.color = reader
            .text("color")
            .and_then(|text| color_with(text, [0., 0., 0., 1.]))
            .unwrap_or([0., 0., 0., 1.]);
        reader
    }

    #[inline]
    fn text(&self, property: &str) -> Option<&'a str> {
        self.style.and_then(|s| s.get(property)).map(String::as_str)
    }

    #[inline]
    fn text_or(&self, property: &str, default: &'a str) -> &'a str {
        self.text(property).unwrap_or(default)
    }

    /// Whether the `direction` of the box the element is in is `rtl`: what the `inline-start` and
    /// `inline-end` of `float` and `clear` are measured by (CSS Logical 1, 2.3; Chromium takes
    /// the containing block's style), where for a margin it is the element's own.
    fn container_is_rtl(&self) -> bool {
        self.snapshot
            .dom
            .flat_parent(self.node)
            .and_then(|parent| self.snapshot.style(parent, "direction"))
            .is_some_and(|d| d.trim().eq_ignore_ascii_case("rtl"))
    }

    fn alloc_calc(&mut self, expr: CalcExpr) -> (u32, *const ()) {
        let idx = self.calcs.len();
        self.calcs.push(expr);
        (
            u32::try_from(idx).unwrap_or(u32::MAX),
            encode_calc_handle(idx),
        )
    }

    fn dim(&mut self, property: &str) -> DimVal {
        let Some(text) = self.text(property) else {
            return DimVal::Auto;
        };
        self.parse_dim(text)
    }

    fn parse_dim(&mut self, text: &str) -> DimVal {
        if matches!(text, "auto" | "none" | "normal") {
            return DimVal::Auto;
        }
        length_percent_calc(text, &self.units).unwrap_or_else(|| {
            self.unsupported += 1;
            DimVal::Auto
        })
    }

    fn dimension_of(&mut self, dim: DimVal) -> Dimension {
        match dim {
            DimVal::Auto => auto(),
            DimVal::Px(px) => length(px),
            DimVal::Percent(f) => percent(f),
            DimVal::Calc(expr) => Dimension::calc(self.alloc_calc(expr.non_negative()).1),
        }
    }

    fn margin_dim(&mut self, dim: DimVal) -> LengthPercentageAuto {
        match dim {
            DimVal::Auto => auto(),
            DimVal::Px(px) => length(px),
            DimVal::Percent(f) => percent(f),
            DimVal::Calc(expr) => LengthPercentageAuto::calc(self.alloc_calc(expr).1),
        }
    }

    fn length_or_zero(&mut self, property: &str) -> LengthPercentage {
        match self.dim(property) {
            DimVal::Px(px) if px >= 0. => length(px),
            DimVal::Percent(f) if f >= 0. => percent(f),
            DimVal::Calc(expr) => LengthPercentage::calc(self.alloc_calc(expr.non_negative()).1),
            _ => zero(),
        }
    }

    /// A border side's width: nothing when its style is `none`, as CSS says.
    fn border_side(&self, side: usize) -> f32 {
        border_side_width(
            self.text(BORDER_WIDTH_SIDES[side]),
            self.text(BORDER_STYLE_SIDES[side]),
            &self.units,
        )
    }
}

fn parse_intrinsic_size(text: &str) -> Option<IntrinsicSize> {
    let trimmed = text.trim();
    if trimmed.eq_ignore_ascii_case("min-content") {
        Some(IntrinsicSize::Min)
    } else if trimmed.eq_ignore_ascii_case("max-content") {
        Some(IntrinsicSize::Max)
    } else if trimmed.eq_ignore_ascii_case("fit-content") {
        Some(IntrinsicSize::Fit)
    } else {
        None
    }
}

/// Reads one node.
pub(crate) fn read(context: &ReadContext, node: NodeId) -> BoxProps {
    let snapshot = context.snapshot;
    let tag = snapshot.dom.get(node).and_then(|n| n.tag());
    let mut reader = Reader::new(context, node);
    let top_layer = snapshot.dom.is_in_top_layer(node);
    let mut position = Position::parse(reader.text_or("position", "static"));
    if top_layer && !position.is_out_of_flow() {
        position = Position::Fixed;
    }
    // A box out of flow does not float, whatever `float` says.
    let float = !position.is_out_of_flow() && is_float_keyword(reader.text_or("float", "none"));
    let mut display = Display::parse(
        reader
            .text("display")
            .or_else(|| initial_value("display", tag))
            .unwrap_or("inline"),
    );
    if float || position.is_out_of_flow() || context.blockify {
        display = display.blockified();
    }
    let (style, subgrid, multicol, picture, follow) =
        read_layout_style(&mut reader, context, node, tag, display, position, float);
    let transform = transform_of(&reader);
    reader.unsupported += u32::from(transform.as_ref().is_some_and(|t| t.lossy));
    let paint = Paint::read(snapshot, reader.style, &reader.units, reader.color);
    let (isolated, contains_fixed) = containment(
        &reader,
        transform.is_some(),
        paint.mask.is_some() || paint.clip_path.is_some() || paint.clip_shape.is_some(),
    );
    let grid_areas = if matches!(display, Display::Grid | Display::InlineGrid) {
        grid::areas(reader.text_or("grid-template-areas", "none"))
    } else {
        grid::Areas::default()
    };
    let anchor = read_anchor_spec(|k| reader.text(k), &reader.units);
    BoxProps {
        display,
        position,
        float,
        z_index: reader.text("z-index").and_then(|t| t.trim().parse().ok()),
        order: reader
            .text("order")
            .and_then(|t| t.trim().parse().ok())
            .unwrap_or(0),
        opacity: reader
            .text("opacity")
            .and_then(number)
            .map_or(1., |o| o.clamp(0., 1.)),
        overflow: overflow_for(&reader, tag),
        transform,
        sticky: sticky_insets(&reader, position),
        paint,
        input: input_of(&reader),
        isolated,
        contains_fixed,
        draws_itself: false,
        padding_percent: reader.padding_percent,
        calcs: (!reader.calcs.is_empty()).then(|| reader.calcs.into_boxed_slice()),
        intrinsic_width: reader.intrinsic_width,
        centre: crate::controls::centred_line(snapshot, node),
        unsupported: reader.unsupported,
        style: Some(Box::new(style)),
        grid_areas,
        picture,
        follow,
        intrinsic: [None; 2],
        baseline: BaselineRule::Last,
        top_layer,
        anchor,
        subgrid,
        multicol,
    }
}

fn read_layout_style(
    reader: &mut Reader,
    context: &ReadContext,
    node: NodeId,
    tag: Option<&str>,
    display: Display,
    position: Position,
    float: bool,
) -> (
    taffy::Style,
    [bool; 2],
    Option<MultiCol>,
    Option<Replaced>,
    Follow,
) {
    let mut style = taffy::Style::default();
    box_model(reader, &mut style, display, position, float);
    item_alignment(reader, &mut style, display);
    flex(reader, &mut style);
    let subgrid = if matches!(display, Display::Grid | Display::InlineGrid) {
        grid_container(reader, &mut style);
        [
            grid::is_subgrid(reader.text_or("grid-template-columns", "none")),
            grid::is_subgrid(reader.text_or("grid-template-rows", "none")),
        ]
    } else {
        [false; 2]
    };
    let multicol = read_multicol(|k| reader.text(k), &reader.units, display);
    apply_flow_modes(|k| reader.text(k), display, multicol, &mut style);
    let picture = replaced::read_picture(context.snapshot, node, tag, &reader.units);
    let natural = picture
        .as_ref()
        .filter(|_| matches!(tag, Some("img" | "video")))
        .map(|p| p.natural);
    let follow = intrinsic(reader, tag, natural, &mut style);
    if context.snapshot.dom.is_iframe_document_root(node) && style.size.height == Dimension::AUTO {
        style.size.height = percent(1.);
    }
    if context.in_grid {
        grid_item(reader, context.parent_areas, &mut style);
    }
    (style, subgrid, multicol, picture, follow)
}

fn input_of(reader: &Reader) -> Input {
    Input {
        visible: !matches!(
            reader.text_or("visibility", "visible"),
            "hidden" | "collapse"
        ),
        pointer_events: reader.text_or("pointer-events", "auto") != "none",
        cursor: reader.text("cursor").map_or(Cursor::Auto, Cursor::parse),
        app_region: app_region(reader),
        scrollbar: reader.text_or("scrollbar-width", "auto") != "none",
    }
}

/// The insets of a sticky box that are lengths or percentages; none for any other box.
fn sticky_insets(reader: &Reader, position: Position) -> [Option<Dim>; 4] {
    if position != Position::Sticky {
        return [None; 4];
    }
    ["top", "right", "bottom", "left"].map(|side| {
        reader
            .text(side)
            .and_then(|t| length_percent(t, &reader.units))
            .filter(|dim| !matches!(dim, Dim::Auto))
    })
}

fn overflow_for(reader: &Reader, tag: Option<&str>) -> [Clip; 2] {
    let pair = overflow_pair(reader);
    if tag == Some("iframe") && reader.snapshot.dom.iframe_document(reader.node).is_some() {
        pair.map(|clip| if clip.clips() { clip } else { Clip::Hidden })
    } else {
        pair
    }
}

/// `overflow` on each axis. When one axis clips, the other cannot be `visible`: it computes to
/// `auto`.
fn overflow_pair(reader: &Reader) -> [Clip; 2] {
    let x = Clip::parse(reader.text_or("overflow-x", "visible"));
    let y = Clip::parse(reader.text_or("overflow-y", "visible"));
    match (x.clips(), y.clips()) {
        (true, false) => [x, Clip::Auto],
        (false, true) => [Clip::Auto, y],
        _ => [x, y],
    }
}

/// Whether the box is isolated into a stacking context by something besides position, opacity
/// and transform, and whether it holds absolute and fixed descendants.
fn containment(reader: &Reader, transformed: bool, masked: bool) -> (bool, bool) {
    let set = |property: &str, none: &str| {
        reader
            .text(property)
            .is_some_and(|value| !value.trim().is_empty() && value.trim() != none)
    };
    let filtered = set("filter", "none") || set("backdrop-filter", "none");
    let turned = set("rotate", "none") || set("scale", "none") || set("perspective", "none");
    let will_change = reader.text_or("will-change", "auto");
    let will = |names: &[&str]| will_change.split(',').any(|w| names.contains(&w.trim()));
    let contained = reader
        .text_or("contain", "none")
        .split_whitespace()
        .any(|word| matches!(word, "paint" | "layout" | "strict" | "content"));
    let isolated = filtered
        || turned
        || contained
        || masked
        || set("mix-blend-mode", "normal")
        || reader.text_or("isolation", "auto") == "isolate"
        || will(&[
            "opacity",
            "transform",
            "filter",
            "perspective",
            "translate",
            "rotate",
            "scale",
            "mix-blend-mode",
            "isolation",
        ]);
    let holds = transformed
        || filtered
        || turned
        || contained
        || will(&["transform", "filter", "perspective"]);
    (isolated, holds)
}

fn app_region(reader: &Reader) -> Option<AppRegionKind> {
    let text = reader
        .text("-webkit-app-region")
        .or_else(|| reader.text("app-region"))?;
    match text.trim() {
        "drag" => Some(AppRegionKind::Drag),
        "no-drag" => Some(AppRegionKind::NoDrag),
        _ => None,
    }
}

fn transform_of(reader: &Reader) -> Option<BoxTransform> {
    parse_box_transform(
        reader.text("translate"),
        reader.text("rotate"),
        reader.text("scale"),
        reader.text("transform"),
        reader.text("transform-origin"),
        &reader.units,
    )
}

/// Whether `value` is one of the valid CSS `float` keywords that floats a box.
pub(crate) fn is_float_keyword(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.eq_ignore_ascii_case("left")
        || trimmed.eq_ignore_ascii_case("right")
        || trimmed.eq_ignore_ascii_case("inline-start")
        || trimmed.eq_ignore_ascii_case("inline-end")
}

/// `inline-start` and `inline-end` as the side an element reading `rtl` means by them; any
/// other value as it is.
fn logical_side(value: &str, rtl: bool) -> &str {
    let value = value.trim();
    if value.eq_ignore_ascii_case("inline-start") {
        if rtl { "right" } else { "left" }
    } else if value.eq_ignore_ascii_case("inline-end") {
        if rtl { "left" } else { "right" }
    } else {
        value
    }
}

/// Whether `float: value` puts the box on the right.
fn floats_right(value: &str, rtl: bool) -> bool {
    logical_side(value, rtl).eq_ignore_ascii_case("right")
}

/// Display, position, sizes, spacing and borders: the box itself.
fn box_model(
    reader: &mut Reader,
    style: &mut taffy::Style,
    display: Display,
    position: Position,
    float: bool,
) {
    style.display = match display {
        Display::Flex | Display::InlineFlex => taffy::Display::Flex,
        Display::Grid | Display::InlineGrid | Display::Table => taffy::Display::Grid,
        Display::FlowRoot | Display::InlineBlock => taffy::Display::FlowRoot,
        Display::None | Display::TableColumn => taffy::Display::None,
        _ => taffy::Display::Block,
    };
    style.item_is_table = display == Display::Table;
    style.direction = if reader
        .text("direction")
        .is_some_and(|d| d.trim().eq_ignore_ascii_case("rtl"))
    {
        taffy::Direction::Rtl
    } else {
        taffy::Direction::Ltr
    };
    style.text_align = match reader.text("text-align").map(str::trim) {
        Some("-webkit-center" | "-moz-center") => taffy::TextAlign::LegacyCenter,
        Some("-webkit-left" | "-moz-left") => taffy::TextAlign::LegacyLeft,
        Some("-webkit-right" | "-moz-right") => taffy::TextAlign::LegacyRight,
        _ => taffy::TextAlign::Auto,
    };
    style.box_sizing = if reader.text_or("box-sizing", "content-box") == "border-box" {
        BoxSizing::BorderBox
    } else {
        BoxSizing::ContentBox
    };
    style.position = if position.is_out_of_flow() {
        taffy::Position::Absolute
    } else {
        taffy::Position::Relative
    };
    if float {
        style.float = if floats_right(reader.text_or("float", "none"), reader.container_is_rtl()) {
            Float::Right
        } else {
            Float::Left
        };
    }
    style.clear = match logical_side(reader.text_or("clear", "none"), reader.container_is_rtl()) {
        "left" => Clear::Left,
        "right" => Clear::Right,
        "both" => Clear::Both,
        _ => Clear::None,
    };
    let [overflow_x, overflow_y] = overflow_pair(reader);
    style.overflow = Point {
        x: taffy_overflow(overflow_x),
        y: taffy_overflow(overflow_y),
    };
    let inset = |reader: &mut Reader, side: &str| {
        if reader
            .text(side)
            .is_some_and(|t| call_arguments(t.trim(), "anchor").is_some())
        {
            return auto();
        }
        let dim = reader.dim(side);
        reader.margin_dim(dim)
    };
    if matches!(
        position,
        Position::Relative | Position::Absolute | Position::Fixed
    ) {
        style.inset = Rect {
            left: inset(reader, "left"),
            right: inset(reader, "right"),
            top: inset(reader, "top"),
            bottom: inset(reader, "bottom"),
        };
    }
    sizes(reader, style);
    spacing(reader, style);
    if position.is_out_of_flow() {
        normalize_out_of_flow_margins(style);
    }
}

/// CSS 2.1 §10.3.7 / §10.6.4: auto margins on an out-of-flow box resolve to 0 along any axis
/// where either start or end inset is auto (taffy otherwise centres them).
fn normalize_out_of_flow_margins(style: &mut taffy::Style) {
    if style.inset.left.is_auto() || style.inset.right.is_auto() {
        if style.margin.left.is_auto() {
            style.margin.left = zero();
        }
        if style.margin.right.is_auto() {
            style.margin.right = zero();
        }
    }
    if style.inset.top.is_auto() || style.inset.bottom.is_auto() {
        if style.margin.top.is_auto() {
            style.margin.top = zero();
        }
        if style.margin.bottom.is_auto() {
            style.margin.bottom = zero();
        }
    }
}

fn taffy_overflow(clip: Clip) -> Overflow {
    match clip {
        Clip::Visible => Overflow::Visible,
        Clip::Hidden => Overflow::Hidden,
        Clip::Scroll | Clip::Auto => Overflow::Scroll,
    }
}

fn sizes(reader: &mut Reader, style: &mut taffy::Style) {
    let width = if let Some(kind) = reader.text("width").and_then(parse_intrinsic_size) {
        reader.intrinsic_width = Some(kind);
        auto()
    } else {
        let dim = reader.dim("width");
        reader.dimension_of(dim)
    };
    let height = {
        let dim = reader.dim("height");
        reader.dimension_of(dim)
    };
    let min_w = {
        let dim = reader.dim("min-width");
        reader.dimension_of(dim)
    };
    let min_h = {
        let dim = reader.dim("min-height");
        reader.dimension_of(dim)
    };
    let max_w = {
        let dim = reader.dim("max-width");
        reader.dimension_of(dim)
    };
    let max_h = {
        let dim = reader.dim("max-height");
        reader.dimension_of(dim)
    };
    style.size = Size { width, height };
    style.min_size = Size {
        width: min_w,
        height: min_h,
    };
    style.max_size = Size {
        width: max_w,
        height: max_h,
    };
    style.aspect_ratio = reader.text("aspect-ratio").and_then(aspect_ratio);
}

/// `16 / 9`, `1.5`, `auto 4 / 3`: the ratio, or `None` for `auto`.
fn aspect_ratio(text: &str) -> Option<f32> {
    let text = text.trim().trim_start_matches("auto").trim();
    let (width, height) = text.split_once('/').unwrap_or((text, "1"));
    let (width, height) = (number(width)?, number(height)?);
    (width > 0. && height > 0.).then(|| width / height)
}

fn spacing(reader: &mut Reader, style: &mut taffy::Style) {
    let mut margin = [auto::<LengthPercentageAuto>(); 4];
    let mut padding = [zero::<LengthPercentage>(); 4];
    let mut border = [zero::<LengthPercentage>(); 4];
    for i in 0..4 {
        margin[i] = match reader.text(MARGIN_SIDES[i]) {
            None => zero(),
            Some(text) => {
                let dim = reader.parse_dim(text);
                reader.margin_dim(dim)
            }
        };
        if let Some(text) = reader.text(PADDING_SIDES[i]) {
            let dim = reader.parse_dim(text);
            padding[i] = match dim {
                DimVal::Px(px) if px >= 0. => length(px),
                DimVal::Percent(share) if share >= 0. => {
                    if i % 2 == 0 {
                        reader.padding_percent[i / 2] = Some(VerticalPadding::Percent(share));
                    }
                    percent(share)
                }
                DimVal::Calc(expr) => {
                    let (idx, ptr) = reader.alloc_calc(expr.non_negative());
                    if i % 2 == 0 {
                        reader.padding_percent[i / 2] = Some(VerticalPadding::Calc(idx));
                    }
                    LengthPercentage::calc(ptr)
                }
                _ => zero(),
            };
        }
        border[i] = length(reader.border_side(i));
    }
    style.margin = Rect {
        top: margin[0],
        right: margin[1],
        bottom: margin[2],
        left: margin[3],
    };
    style.padding = Rect {
        top: padding[0],
        right: padding[1],
        bottom: padding[2],
        left: padding[3],
    };
    style.border = Rect {
        top: border[0],
        right: border[1],
        bottom: border[2],
        left: border[3],
    };
}

/// `align-*` and `justify-*`.
fn item_alignment(reader: &Reader, style: &mut taffy::Style, display: Display) {
    style.align_items = reader.text("align-items").and_then(item_align);
    style.align_self = reader.text("align-self").and_then(item_align);
    style.justify_items = reader.text("justify-items").and_then(item_align);
    style.justify_self = reader.text("justify-self").and_then(item_align);
    style.align_content = reader.text("align-content").and_then(content_align);
    if display == Display::TableCell && style.align_content.is_none() {
        style.align_content = match reader.text("vertical-align").map(str::trim) {
            Some("top") => Some(AlignContent::START),
            Some("middle") => Some(AlignContent::CENTER),
            Some("bottom") => Some(AlignContent::END),
            _ => None,
        };
    }
    style.justify_content = reader.text("justify-content").and_then(content_align);
}

fn item_align(text: &str) -> Option<AlignItems> {
    let word = text.split_whitespace().last()?;
    Some(match word {
        "start" | "left" => AlignItems::START,
        "end" | "right" => AlignItems::END,
        "flex-start" => AlignItems::FLEX_START,
        "flex-end" => AlignItems::FLEX_END,
        "self-start" => AlignItems::SELF_START,
        "self-end" => AlignItems::SELF_END,
        "center" => AlignItems::CENTER,
        "baseline" | "first" | "last" => AlignItems::BASELINE,
        "stretch" => AlignItems::STRETCH,
        _ => return None,
    })
}

fn content_align(text: &str) -> Option<AlignContent> {
    let word = text.split_whitespace().last()?;
    Some(match word {
        "start" | "left" => AlignContent::START,
        "end" | "right" => AlignContent::END,
        "flex-start" => AlignContent::FLEX_START,
        "flex-end" => AlignContent::FLEX_END,
        "center" => AlignContent::CENTER,
        "stretch" => AlignContent::STRETCH,
        "space-between" => AlignContent::SPACE_BETWEEN,
        "space-around" => AlignContent::SPACE_AROUND,
        "space-evenly" => AlignContent::SPACE_EVENLY,
        _ => return None,
    })
}

fn flex(reader: &mut Reader, style: &mut taffy::Style) {
    style.flex_direction = match reader.text_or("flex-direction", "row") {
        "column" => FlexDirection::Column,
        "row-reverse" => FlexDirection::RowReverse,
        "column-reverse" => FlexDirection::ColumnReverse,
        _ => FlexDirection::Row,
    };
    style.flex_wrap = match reader.text_or("flex-wrap", "nowrap") {
        "wrap" => FlexWrap::Wrap,
        "wrap-reverse" => FlexWrap::WrapReverse,
        _ => FlexWrap::NoWrap,
    };
    style.flex_grow = reader
        .text("flex-grow")
        .and_then(number)
        .unwrap_or(0.)
        .max(0.);
    style.flex_shrink = reader
        .text("flex-shrink")
        .and_then(number)
        .unwrap_or(1.)
        .max(0.);
    let flex_basis = reader.dim("flex-basis");
    style.flex_basis = reader.dimension_of(flex_basis);
    style.gap = Size {
        width: reader.length_or_zero("column-gap"),
        height: reader.length_or_zero("row-gap"),
    };
}

fn grid_container(reader: &Reader, style: &mut taffy::Style) {
    let columns = grid::template(
        reader.text_or("grid-template-columns", "none"),
        &reader.units,
    );
    let rows = grid::template(reader.text_or("grid-template-rows", "none"), &reader.units);
    let named = !columns.names.iter().all(Vec::is_empty);
    if named {
        style.grid_template_column_names = columns.names.clone();
    }
    if !rows.names.iter().all(Vec::is_empty) {
        style.grid_template_row_names = rows.names.clone();
    }
    style.grid_template_columns = columns.tracks;
    style.grid_template_rows = rows.tracks;
    style.grid_auto_columns =
        grid::auto_tracks(reader.text_or("grid-auto-columns", "auto"), &reader.units);
    style.grid_auto_rows =
        grid::auto_tracks(reader.text_or("grid-auto-rows", "auto"), &reader.units);
    let flow = reader.text_or("grid-auto-flow", "row");
    let dense = flow.contains("dense");
    style.grid_auto_flow = match (flow.contains("column"), dense) {
        (true, true) => taffy::GridAutoFlow::ColumnDense,
        (true, false) => taffy::GridAutoFlow::Column,
        (false, true) => taffy::GridAutoFlow::RowDense,
        (false, false) => taffy::GridAutoFlow::Row,
    };
}

/// A grid item's placement.
fn grid_item(reader: &Reader, areas: Option<&grid::Areas>, style: &mut taffy::Style) {
    let raw = Raw {
        area: reader.text("grid-area"),
        row: reader.text("grid-row"),
        column: reader.text("grid-column"),
        row_start: reader.text("grid-row-start"),
        row_end: reader.text("grid-row-end"),
        column_start: reader.text("grid-column-start"),
        column_end: reader.text("grid-column-end"),
    };
    let none = grid::Areas::default();
    let lines = grid::lines(&raw, areas.unwrap_or(&none));
    style.grid_row = lines.row;
    style.grid_column = lines.column;
}

/// The size of a replaced element that its attributes and the web platform give it: `<canvas>`,
/// `<iframe>`, `<video>`, `<embed>`, `<object>` and `<svg>` are 300 by 150, and a picture is
/// what its `width` and `height` say. A size a style sets wins.
///
/// An `<img>` whose picture has arrived is as big as the picture, or follows its ratio from the one
/// side its attributes or its style give; before that, `width` and `height` together give the
/// size. Answers how the size follows the ratio, if it does.
fn intrinsic_svg(reader: &Reader, style: &mut taffy::Style) -> Follow {
    style.item_is_replaced = true;
    let dom_node = reader.snapshot.dom.get(reader.node);
    let said = |name: &str| reader.text(name).is_some();
    let attr_dim = |name: &str| {
        dom_node
            .and_then(|n| n.attr(name))
            .filter(|_| !said(name))
            .and_then(|v| svg_attr_dim(v, &reader.units))
    };
    let ratio = dom_node
        .and_then(|n| n.attr("viewBox").or_else(|| n.attr("viewbox")))
        .and_then(parse_svg_viewbox);
    if style.size.width == Dimension::AUTO
        && let Some(dim) = attr_dim("width")
    {
        style.size.width = dim;
    }
    if style.size.height == Dimension::AUTO
        && let Some(dim) = attr_dim("height")
    {
        style.size.height = dim;
    }
    let known = (
        style.size.width != Dimension::AUTO,
        style.size.height != Dimension::AUTO,
    );
    match (known, ratio, style.aspect_ratio) {
        ((true, true), _, _) => Follow::Nothing,
        ((true, false), Some(r), None) => Follow::Height(r),
        ((false, true), Some(r), None) => Follow::Width(r),
        ((false, false), Some(r), None) => {
            style.size.width = percent(1.);
            style.size.height = percent(1.);
            Follow::SvgAuto(r)
        }
        ((has_w, has_h), _, _) => {
            if !has_w {
                style.size.width = length(300.);
            }
            if !has_h {
                style.size.height = length(150.);
            }
            Follow::Nothing
        }
    }
}

fn intrinsic(
    reader: &Reader,
    tag: Option<&str>,
    natural: Option<[f32; 2]>,
    style: &mut taffy::Style,
) -> Follow {
    // A `<video>` with a poster is as big as its poster; without one, 300x150.
    // `<audio controls>` defaults to 300x54 (Electron 39.8.10); without `controls` UA sets `display: none`.
    if tag == Some("svg") {
        return intrinsic_svg(reader, style);
    }
    let sized_by_picture = tag == Some("img") || (tag == Some("video") && natural.is_some());
    let (default_w, default_h) = match tag {
        Some("video") if natural.is_some() => (None, None),
        Some("audio") => (Some(300.), Some(54.)),
        Some("canvas" | "iframe" | "video" | "embed" | "object") => (Some(300.), Some(150.)),
        Some("img") => (None, None),
        _ => return Follow::Nothing,
    };
    style.item_is_replaced = true;
    let attribute = |name: &str| {
        reader
            .snapshot
            .dom
            .get(reader.node)
            .and_then(|node| node.attr(name))
            .and_then(|value| value.trim().trim_end_matches("px").parse::<f32>().ok())
            .filter(|size| *size >= 0.)
    };
    // The attributes are presentational hints: a declaration of the property, `auto` too, wins.
    // `<audio>` has no HTML `width`/`height` dimension attributes (HTML §4.8.16).
    let said = |name: &str| reader.text(name).is_some();
    let accepts_size_attrs = tag != Some("audio");
    let wide = accepts_size_attrs
        .then(|| attribute("width").filter(|_| !said("width")))
        .flatten();
    let high = accepts_size_attrs
        .then(|| attribute("height").filter(|_| !said("height")))
        .flatten();
    let natural = natural.filter(|size| size[0] > 0. && size[1] > 0.);
    let (css_wide, css_high) = (
        style.size.width != Dimension::AUTO,
        style.size.height != Dimension::AUTO,
    );
    if !css_wide {
        style.size.width = wide.or(default_w).map_or(Dimension::AUTO, length);
    }
    if !css_high {
        style.size.height = high.or(default_h).map_or(Dimension::AUTO, length);
    }
    let known = (
        style.size.width != Dimension::AUTO,
        style.size.height != Dimension::AUTO,
    );
    let (Some(size), true, None) = (natural, sized_by_picture, style.aspect_ratio) else {
        return Follow::Nothing;
    };
    let ratio = size[0] / size[1];
    match known {
        (true, false) => Follow::Height(ratio),
        (false, true) => Follow::Width(ratio),
        (false, false) => {
            style.size.width = length(size[0]);
            style.size.height = length(size[1]);
            Follow::Natural(size)
        }
        (true, true) => Follow::Nothing,
    }
}

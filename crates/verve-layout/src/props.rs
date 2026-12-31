//! A node's computed style, read into what layout and painting need: the taffy style, and the
//! rest of CSS that taffy has no word for (stacking, clipping, sticky offsets, paint).
//!
//! The cascade leaves every property as text and only writes what a rule declared, so each read
//! starts from CSS's initial value. Lengths that cannot be read (such as container query units)
//! fall back to `auto` and are counted in [`BoxProps::unsupported`], so a page that leans on them
//! can be told.

use std::rc::Rc;

use taffy::style_helpers::{auto, length, percent, zero};
use taffy::{BoxSizing, Dimension, LengthPercentage, LengthPercentageAuto};
use verve_dom::css::{Style, color_with, initial_value};
use verve_dom::{NodeId, Snapshot};

mod display;
mod overflow;
mod scrollbar;
mod taffy_style;

pub(crate) use display::Display;
pub(crate) use overflow::OverflowClipEdge;
use overflow::overflow_for;
pub(crate) use scrollbar::{ClassicScrollbar, Gutter};
use taffy_style::read_layout_style;
pub(crate) use taffy_style::taffy_overflow;
pub(crate) use taffy_style::writing_mode_of;

use crate::calc_expr::{CalcExpr, encode_calc_handle};
use crate::display_list::{AppRegionKind, Cursor, Rgba, ScrollbarWidth};
use crate::grid;
use crate::layout_tree::Natural;
use crate::paint_style::Paint;
use crate::props_anchor::read_anchor_spec;
pub(crate) use crate::props_anchor::{AnchorSide, AnchorSpec, MultiCol};
use crate::replaced::Replaced;
use crate::shapes::ShapeOutside;
use crate::transform::{BoxTransform, parse_box_transform};
use crate::value::{Dim, DimVal, Units, length_percent, length_percent_calc, number, pixels};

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
    /// Visual clipping without creating a scroll container (CSS Overflow 3 `overflow: clip`).
    Cut,
    /// Cut to the padding box and not scrollable by a person.
    Hidden,
    Scroll,
    Auto,
}

impl Clip {
    pub(crate) fn parse(text: &str) -> Self {
        match text.trim() {
            "clip" => Clip::Cut,
            "hidden" => Clip::Hidden,
            "scroll" => Clip::Scroll,
            "auto" | "overlay" => Clip::Auto,
            _ => Clip::Visible,
        }
    }

    pub(crate) fn clips(self) -> bool {
        self != Clip::Visible
    }

    /// Whether this overflow value establishes a scroll container (`hidden`, `scroll`, or `auto`,
    /// but NOT `clip`, which clips visually without trapping `position: sticky`).
    pub(crate) fn is_scroll_container(self) -> bool {
        matches!(self, Clip::Hidden | Clip::Scroll | Clip::Auto)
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

/// Rarely-set layout/paint metadata boxed out of [`BoxProps`] so common boxes stay compact.
#[derive(Clone, Default)]
pub(crate) struct BoxExtras {
    pub transform: Option<BoxTransform>,
    /// `top`, `right`, `bottom`, `left` of a sticky box, as pixel or percentage lengths.
    pub sticky: [Option<Dim>; 4],
    /// Table row/section (`<tr>`/`<thead>`/`<tfoot>`) that propagated `position: sticky` onto
    /// this cell box, so sibling cells in the same sticky group move rigidly together.
    pub sticky_group: Option<NodeId>,
    /// Deferred `calc()` / `min()` / `max()` / `clamp()` expressions referenced by box-local calc
    /// handles inside `BoxProps::style`. `None` for boxes without mixed calc values.
    pub calcs: Option<Box<[CalcExpr]>>,
    pub grid_areas: grid::Areas,
    /// The picture a replaced element shows, once it has arrived.
    pub picture: Option<Replaced>,
    /// CSS Anchor Positioning metadata (`anchor-name`, `position-anchor`, `anchor()` insets).
    pub anchor: Option<Box<AnchorSpec>>,
    /// CSS Multi-column container parameters (`column-count` / `column-width` / `column-gap`).
    pub multicol: Option<MultiCol>,
    /// CSS Shapes Level 1 (`shape-outside` + `shape-margin`) for floated boxes.
    pub shape_outside: Option<ShapeOutside>,
    /// Extended intrinsic sizing (`fit-content(<len-pct>)`, `min/max-width` keywords, `height: stretch`).
    pub intrinsic_limits: Option<Box<IntrinsicLimits>>,
    /// CSS Values 5 `calc-size()` sizing expressions requiring layout-time resolution.
    pub calc_size: Option<Box<CalcSizeBox>>,
    pub classic_scrollbar: Option<ClassicScrollbar>,
    pub overflow_clip_edge: Option<OverflowClipEdge>,
}

/// Deferred CSS Values 5 `calc-size()` specs for one box, stored sparsely inside [`BoxExtras`].
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CalcSizeBox {
    pub width: Option<verve_dom::css::CalcSize>,
    pub height: Option<verve_dom::css::CalcSize>,
    pub min_width: Option<verve_dom::css::CalcSize>,
    pub max_width: Option<verve_dom::css::CalcSize>,
    pub min_height: Option<verve_dom::css::CalcSize>,
    pub max_height: Option<verve_dom::css::CalcSize>,
    pub flex_basis: Option<verve_dom::css::CalcSize>,
}

/// Extended CSS Sizing 3/4 intrinsic keyword metadata stored sparsely inside [`BoxExtras`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct IntrinsicLimits {
    /// Argument of `width: fit-content(<length-percentage>)`.
    pub fit_arg: Option<Dim>,
    /// The same of `min-width`, whose keyword is then `fit-content`.
    pub min_fit_arg: Option<Dim>,
    /// The same of `max-width`.
    pub max_fit_arg: Option<Dim>,
    /// Intrinsic keyword on `min-width` (`min-content` / `max-content` / `fit-content` / `stretch`).
    pub min_width: Option<IntrinsicSize>,
    /// Intrinsic keyword on `max-width` (`min-content` / `max-content` / `fit-content` / `stretch`).
    pub max_width: Option<IntrinsicSize>,
    /// Whether `height` is `stretch` / `-webkit-fill-available` / `-moz-available`.
    pub stretch_height: bool,
    /// Intrinsic keyword on `min-height`.
    pub min_height: Option<IntrinsicSize>,
    /// Intrinsic keyword on `max-height`.
    pub max_height: Option<IntrinsicSize>,
}

impl BoxExtras {
    fn is_empty(&self) -> bool {
        let BoxExtras {
            transform,
            sticky,
            sticky_group,
            calcs,
            grid_areas,
            picture,
            anchor,
            multicol,
            shape_outside,
            intrinsic_limits,
            calc_size,
            classic_scrollbar,
            overflow_clip_edge,
        } = self;
        transform.is_none()
            && *sticky == [None; 4]
            && sticky_group.is_none()
            && calcs.is_none()
            && grid_areas.is_empty()
            && picture.is_none()
            && anchor.is_none()
            && multicol.is_none()
            && shape_outside.is_none()
            && intrinsic_limits.is_none()
            && calc_size.is_none()
            && classic_scrollbar.is_none()
            && overflow_clip_edge.is_none()
    }

    fn same_but_looks(a: Option<&BoxExtras>, b: Option<&BoxExtras>) -> bool {
        let sticky_a = a.map_or([None; 4], |e| e.sticky);
        let sticky_b = b.map_or([None; 4], |e| e.sticky);
        let group_a = a.and_then(|e| e.sticky_group);
        let group_b = b.and_then(|e| e.sticky_group);
        let calcs_a = a.and_then(|e| e.calcs.as_ref());
        let calcs_b = b.and_then(|e| e.calcs.as_ref());
        let areas_a = a.map(|e| &e.grid_areas).filter(|g| !g.is_empty());
        let areas_b = b.map(|e| &e.grid_areas).filter(|g| !g.is_empty());
        let picture_a = a.and_then(|e| e.picture.as_ref());
        let picture_b = b.and_then(|e| e.picture.as_ref());
        let anchor_a = a.and_then(|e| e.anchor.as_ref());
        let anchor_b = b.and_then(|e| e.anchor.as_ref());
        let multicol_a = a.and_then(|e| e.multicol);
        let multicol_b = b.and_then(|e| e.multicol);
        let shape_a = a.and_then(|e| e.shape_outside.as_ref());
        let shape_b = b.and_then(|e| e.shape_outside.as_ref());
        let limits_a = a.and_then(|e| e.intrinsic_limits.as_deref());
        let limits_b = b.and_then(|e| e.intrinsic_limits.as_deref());
        let cs_a = a.and_then(|e| e.calc_size.as_deref());
        let cs_b = b.and_then(|e| e.calc_size.as_deref());
        // Destructure to keep every `BoxExtras` field explicitly accounted for (`transform` is
        // applied in `place()` / `paint()` and never changes Taffy layout geometry).
        if let Some(BoxExtras {
            transform: _,
            sticky: _,
            sticky_group: _,
            calcs: _,
            grid_areas: _,
            picture: _,
            anchor: _,
            multicol: _,
            shape_outside: _,
            intrinsic_limits: _,
            calc_size: _,
            classic_scrollbar: _,
            overflow_clip_edge: _,
        }) = a
        {}
        sticky_a == sticky_b
            && group_a == group_b
            && calcs_a == calcs_b
            && areas_a == areas_b
            && same_picture_layout(picture_a, picture_b)
            && anchor_a == anchor_b
            && multicol_a == multicol_b
            && shape_a == shape_b
            && limits_a == limits_b
            && cs_a == cs_b
            && a.and_then(|e| e.classic_scrollbar) == b.and_then(|e| e.classic_scrollbar)
            && a.and_then(|e| e.overflow_clip_edge) == b.and_then(|e| e.overflow_clip_edge)
    }

    fn same_structure(a: Option<&BoxExtras>, b: Option<&BoxExtras>) -> bool {
        let sticky_a = a.map_or([None; 4], |e| e.sticky);
        let sticky_b = b.map_or([None; 4], |e| e.sticky);
        let group_a = a.and_then(|e| e.sticky_group);
        let group_b = b.and_then(|e| e.sticky_group);
        let areas_a = a.map(|e| &e.grid_areas).filter(|g| !g.is_empty());
        let areas_b = b.map(|e| &e.grid_areas).filter(|g| !g.is_empty());
        let picture_a = a.and_then(|e| e.picture.as_ref());
        let picture_b = b.and_then(|e| e.picture.as_ref());
        let anchor_a = a.and_then(|e| e.anchor.as_ref());
        let anchor_b = b.and_then(|e| e.anchor.as_ref());
        let multicol_a = a.and_then(|e| e.multicol);
        let multicol_b = b.and_then(|e| e.multicol);
        let shape_a = a.and_then(|e| e.shape_outside.as_ref());
        let shape_b = b.and_then(|e| e.shape_outside.as_ref());
        let limits_a = a.and_then(|e| e.intrinsic_limits.as_deref());
        let limits_b = b.and_then(|e| e.intrinsic_limits.as_deref());
        let cs_a = a.and_then(|e| e.calc_size.as_deref());
        let cs_b = b.and_then(|e| e.calc_size.as_deref());
        // Destructure to keep every `BoxExtras` field explicitly accounted for.
        if let Some(BoxExtras {
            transform: _,
            sticky: _,
            sticky_group: _,
            calcs: _,
            grid_areas: _,
            picture: _,
            anchor: _,
            multicol: _,
            shape_outside: _,
            intrinsic_limits: _,
            calc_size: _,
            classic_scrollbar: _,
            overflow_clip_edge: _,
        }) = a
        {}
        sticky_a == sticky_b
            && group_a == group_b
            && areas_a == areas_b
            && same_picture_layout(picture_a, picture_b)
            && anchor_a == anchor_b
            && multicol_a == multicol_b
            && shape_a == shape_b
            && limits_a == limits_b
            && cs_a == cs_b
            && a.and_then(|e| e.classic_scrollbar) == b.and_then(|e| e.classic_scrollbar)
            && a.and_then(|e| e.overflow_clip_edge) == b.and_then(|e| e.overflow_clip_edge)
    }
}

/// Whether two replaced-element pictures keep identical layout geometry.
///
/// Both `BoxProps::same_but_looks` and `BoxProps::same_structure` already compare `style`,
/// `follow`, `intrinsic`, and `baseline` explicitly; `BoxExtras::picture` itself only directs
/// painting, so `None <-> Some(Picture)` and URL/key swaps stay incremental as long as neither
/// side switches between a live `<video>` surface and a static picture.
fn same_picture_layout(a: Option<&Replaced>, b: Option<&Replaced>) -> bool {
    if a == b {
        return true;
    }
    let is_video = |r: Option<&Replaced>| {
        r.is_some_and(|p| matches!(p.kind, crate::replaced::ReplacedKind::Video))
    };
    !is_video(a) && !is_video(b)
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
    /// The taffy style, as it was read: what the taffy node was made from. Shared across
    /// identical boxes and directly with `LayoutTree` when no local `calc()` remapping is needed.
    pub style: Option<Rc<taffy::Style>>,
    pub paint: Paint,
    pub input: Input,
    /// A `filter`, `mix-blend-mode`, `isolation: isolate`, `contain: paint` or a `will-change` for
    /// one of them: the box starts a stacking context whatever else it is.
    pub isolated: bool,
    /// A box that absolute and fixed descendants are placed in, besides the positioned ones: it
    /// has a transform, a filter, a perspective or contains layout or paint, or is a frame.
    pub contains_fixed: bool,
    /// `contain: layout | paint | content | strict`: establishes an independent BFC.
    pub contains_bfc: bool,
    /// `column-span: all` inside a multi-column container.
    pub column_span_all: bool,
    /// Out-of-flow box whose un-blockified `display` was inline-level (CSS 2.1 §10.3.7), so its
    /// hypothetical static position sits at the end of the preceding inline line rather than below.
    pub inline_static_pos: bool,
    /// The legend that stands on the border of its fieldset (HTML §15.3.13).
    pub rendered_legend: bool,
    /// CSS Box 4 `margin-trim` bitmask (`1=block-start`, `2=block-end`, `4=inline-start`, `8=inline-end`).
    pub margin_trim: u8,
    /// How its lines and blocks run.
    pub writing_mode: taffy::WritingMode,
    /// Layout flags that follow from the writing mode (`WRITING_FLEX_CROSS_FLIP`, ...).
    pub writing_flags: u8,
    /// A form control that shows what it shows by itself: what scrolls in it is its own text, not
    /// the intrinsic size layout measures it with.
    pub draws_itself: bool,
    /// A text field that is as big as its text (`field-sizing: content`), `intrinsic` at least.
    pub fits_text: bool,
    /// The share (`0.05` for `5%`) or calc index of a percentage/calc `padding-top` and
    /// `padding-bottom`, which taffy resolves against the wrong side and layout puts right afterwards.
    pub padding_percent: [Option<VerticalPadding>; 2],
    /// CSS Sizing Level 3 intrinsic width keyword (`min-content`, `max-content`, `fit-content`).
    pub intrinsic_width: Option<IntrinsicSize>,
    /// CSS Sizing Level 3 intrinsic height keyword (`min-content`, `max-content`, `fit-content`).
    pub intrinsic_height: Option<IntrinsicSize>,
    /// The height of the one line a field shows when the field centres it in its box (an input,
    /// a drop-down, a push button), which layout does where it reads the padding.
    pub centre: Option<f32>,
    /// How many properties fell back to `auto` or to their initial value.
    pub unsupported: u32,
    /// How a picture's size follows its ratio, which layout works out after the first pass.
    pub follow: Follow,
    /// The content size of a form control (P32). In a flex or grid container the style keeps
    /// `auto` and the box measures as this wide and high, so the control can stretch there.
    pub intrinsic: [Option<f32>; 2],
    /// Where the box's baseline is, for the boxes that do not follow the usual rule.
    pub baseline: BaselineRule,
    /// Element is currently in the document's Top Layer (e.g. `<dialog>.showModal()`).
    pub top_layer: bool,
    /// CSS Subgrid flags `[columns_is_subgrid, rows_is_subgrid]`.
    pub subgrid: [bool; 2],
    /// Rarely-set properties (transform, sticky, calcs, grid_areas, picture, anchor, multicol).
    pub extras: Option<Box<BoxExtras>>,
}

/// Bit flags stored on [`BoxProps::writing_flags`].
pub(crate) const WRITING_SUBGRID_OWN_COL_GAP: u8 = 1 << 0;
pub(crate) const WRITING_FLEX_CROSS_FLIP: u8 = 1 << 1;
pub(crate) const WRITING_CIS_AUTO_W: u8 = 1 << 2;
pub(crate) const WRITING_CIS_AUTO_H: u8 = 1 << 3;
pub(crate) const WRITING_CIS_SKIP_W: u8 = 1 << 4;
pub(crate) const WRITING_CIS_SKIP_H: u8 = 1 << 5;
pub(crate) const WRITING_CONTENT_HIDDEN: u8 = 1 << 6;
pub(crate) const WRITING_SUBGRID_OWN_ROW_GAP: u8 = 1 << 7;

/// What the box a node's box is in lays it out by, as far as the node's own style depends on it:
/// boxes in the caches are told apart by it.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub(crate) enum ParentFlow {
    #[default]
    Other,
    /// A grid whose columns go across the page.
    Grid,
    /// A grid whose columns go down the page.
    VerticalGrid,
    /// A block container whose lines go down the page.
    VerticalBlock,
}

impl ParentFlow {
    #[inline]
    pub(crate) const fn from_box(display: Display, vertical: bool) -> Self {
        match (display, vertical) {
            (Display::Grid | Display::InlineGrid, false) => Self::Grid,
            (Display::Grid | Display::InlineGrid, true) => Self::VerticalGrid,
            (_, true) if display.is_block_container() => Self::VerticalBlock,
            _ => Self::Other,
        }
    }

    #[inline]
    pub(crate) const fn is_grid(self) -> bool {
        matches!(self, Self::Grid | Self::VerticalGrid)
    }

    /// Whether the lines of the box go down the page.
    #[inline]
    pub(crate) const fn is_vertical(self) -> bool {
        matches!(self, Self::VerticalGrid | Self::VerticalBlock)
    }
}

/// Intrinsic width keyword from CSS Sizing Level 3/4 (`min-content`, `max-content`,
/// `fit-content`, `stretch`).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum IntrinsicSize {
    Min,
    Max,
    Fit,
    Stretch,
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
    /// The last line, even if the box clips, or the bottom of the content box of one with no line:
    /// a button.
    Content,
    /// The bottom of the border box: a check box, a radio button, a slider.
    BorderBottom,
    /// The bottom margin edge: a check box or a radio button with no `appearance`.
    MarginBottom,
    /// The first line, even if the box clips (`baseline-source: first`, CSS Inline 3 §4.2.1).
    First,
    /// The last line, even if the box clips or its first one is the usual (`last`).
    Final,
}

/// How the size of a replaced element with a picture follows the picture's ratio (CSS 2.1,
/// 10.3.2 and 10.4). Taffy's own aspect ratio carries a limit on one side across to the other,
/// which Chromium does not do for a side that was given, so layout does it.
#[derive(Copy, Clone, Debug, PartialEq, Default)]
pub(crate) enum Follow {
    #[default]
    Nothing,
    /// The width is given: the height is the used width over the ratio (second field: apply ratio
    /// to border-box when an explicit non-`auto` CSS `aspect-ratio` combines with `border-box`).
    Height(f32, bool),
    /// The height is given: the width is the used height times the ratio.
    Width(f32, bool),
    /// Neither is given: the size is the picture's own (content or border box), cut by the
    /// limits on both sides as the table of CSS 2.1, 10.4, has it.
    Natural([f32; 2], bool),
    /// An inline `<svg>` with a `viewBox` ratio and no explicit CSS/HTML width or height: fills a
    /// definite container (`100%`) or derives the missing side from its `viewBox` ratio.
    SvgAuto(f32),
    /// The height given is a percentage, which only layout can tell from none at all.
    Measured(Natural),
}

impl Follow {
    /// Whether the size is put right in passes after a layout.
    pub(crate) fn is_settled_after(self) -> bool {
        !matches!(self, Self::Nothing | Self::Measured(_))
    }

    /// What the box is by itself, if layout finds its size.
    pub(crate) fn natural(self) -> Option<Natural> {
        match self {
            Self::Measured(natural) => Some(natural),
            _ => None,
        }
    }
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
            style: Some(Rc::new(taffy::Style::default())),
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
            contains_bfc: false,
            column_span_all: false,
            inline_static_pos: false,
            rendered_legend: false,
            margin_trim: 0,
            writing_mode: taffy::WritingMode::HorizontalTb,
            writing_flags: 0,
            draws_itself: false,
            fits_text: false,
            padding_percent: [None; 2],
            intrinsic_width: None,
            intrinsic_height: None,
            centre: None,
            unsupported: 0,
            follow: Follow::Nothing,
            intrinsic: [None; 2],
            baseline: BaselineRule::Last,
            top_layer: false,
            subgrid: [false; 2],
            extras: None,
        }
    }

    /// Shared immutable anonymous block box props reused across every anonymous block box.
    pub(crate) fn anonymous_rc() -> Rc<Self> {
        thread_local! {
            static ANON: Rc<BoxProps> = Rc::new(BoxProps::anonymous());
        }
        ANON.with(Rc::clone)
    }

    /// The props of an anonymous block box in `owner`: its lines run as those of `owner` do, and
    /// it fills it whatever `justify-items` says (CSS Align 3 §6.1).
    pub(crate) fn anonymous_in(owner: &Self) -> Rc<Self> {
        let is_block = owner.display.is_block_container();
        let vertical = owner.writing_mode.is_vertical();
        let justified = is_block
            && owner
                .style
                .as_ref()
                .is_some_and(|s| s.justify_items.is_some());
        if !vertical && !justified {
            return Self::anonymous_rc();
        }
        let mut props = Self::anonymous();
        props.writing_mode = owner.writing_mode;
        let style = props.style_mut();
        style.writing_mode = owner.writing_mode;
        if justified && vertical {
            style.align_self = Some(taffy::AlignItems::STRETCH);
        } else if justified {
            style.justify_self = Some(taffy::AlignItems::STRETCH);
        }
        Rc::new(props)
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

    /// The props of an anonymous cell of `table` (CSS 2.1 §17.2.1).
    pub(crate) fn anonymous_cell(table: &Self) -> Rc<Self> {
        let mut props = Self::anonymous();
        props.display = Display::TableCell;
        props.writing_mode = table.writing_mode;
        let direction = table.style().direction;
        let style = props.style_mut();
        style.display = taffy::Display::FlowRoot;
        (style.writing_mode, style.direction) = (table.writing_mode, direction);
        Rc::new(props)
    }

    #[inline]
    pub(crate) fn is_vertical_writing_mode(&self) -> bool {
        self.writing_mode.is_vertical()
    }

    #[inline]
    pub(crate) fn flex_cross_flip(&self) -> bool {
        self.writing_flags & WRITING_FLEX_CROSS_FLIP != 0
    }

    /// Whether a subgrid explicitly authored a non-`normal` gap along `[phys_x, phys_y]`.
    #[inline]
    pub(crate) fn subgrid_own_gap(&self) -> [bool; 2] {
        [
            self.writing_flags & WRITING_SUBGRID_OWN_COL_GAP != 0,
            self.writing_flags & WRITING_SUBGRID_OWN_ROW_GAP != 0,
        ]
    }

    #[inline]
    pub(crate) fn has_cis_auto(&self) -> bool {
        self.writing_flags & (WRITING_CIS_AUTO_W | WRITING_CIS_AUTO_H) != 0
    }

    #[inline]
    pub(crate) fn cis_skips(&self) -> (bool, bool) {
        (
            self.writing_flags & WRITING_CIS_SKIP_W != 0,
            self.writing_flags & WRITING_CIS_SKIP_H != 0,
        )
    }

    #[inline]
    pub(crate) fn hides_content(&self) -> bool {
        self.writing_flags & WRITING_CONTENT_HIDDEN != 0
    }

    #[inline]
    pub(crate) fn transform(&self) -> Option<&BoxTransform> {
        self.extras.as_deref().and_then(|e| e.transform.as_ref())
    }

    #[inline]
    pub(crate) fn sticky(&self) -> [Option<Dim>; 4] {
        self.extras.as_deref().map_or([None; 4], |e| e.sticky)
    }

    #[inline]
    pub(crate) fn sticky_group(&self) -> Option<NodeId> {
        self.extras.as_deref().and_then(|e| e.sticky_group)
    }

    #[inline]
    pub(crate) fn grid_areas(&self) -> Option<&grid::Areas> {
        self.extras
            .as_deref()
            .map(|e| &e.grid_areas)
            .filter(|a| !a.is_empty())
    }

    #[inline]
    pub(crate) fn picture(&self) -> Option<&Replaced> {
        self.extras.as_deref().and_then(|e| e.picture.as_ref())
    }

    #[inline]
    pub(crate) fn anchor(&self) -> Option<&AnchorSpec> {
        self.extras.as_deref().and_then(|e| e.anchor.as_deref())
    }

    #[inline]
    pub(crate) fn multicol(&self) -> Option<MultiCol> {
        self.extras.as_deref().and_then(|e| e.multicol)
    }

    #[inline]
    pub(crate) fn shape_outside(&self) -> Option<&ShapeOutside> {
        self.extras
            .as_deref()
            .and_then(|e| e.shape_outside.as_ref())
    }

    #[inline]
    pub(crate) fn intrinsic_limits(&self) -> Option<&IntrinsicLimits> {
        self.extras
            .as_deref()
            .and_then(|e| e.intrinsic_limits.as_deref())
    }

    #[inline]
    pub(crate) fn calc_size(&self) -> Option<&CalcSizeBox> {
        self.extras.as_deref().and_then(|e| e.calc_size.as_deref())
    }

    /// Whether the box starts a stacking context of its own.
    pub(crate) fn is_stacking_context(&self, in_flex_or_grid: bool) -> bool {
        self.top_layer
            || self.position == Position::Fixed
            || self.position == Position::Sticky
            || self.opacity < 1.
            || self.transform().is_some()
            || self.isolated
            || (self.z_index.is_some() && (self.position.is_positioned() || in_flex_or_grid))
    }

    /// Whether the box visually clips its overflow on either axis.
    pub(crate) fn clips(&self) -> bool {
        self.overflow[0].clips() || self.overflow[1].clips()
    }

    pub(crate) fn overflow_clip_edge(&self) -> Option<OverflowClipEdge> {
        self.extras.as_ref()?.overflow_clip_edge
    }

    /// Whether the box establishes a scroll container on either axis (excluding `overflow: clip`).
    pub(crate) fn is_scroll_container(&self) -> bool {
        self.overflow[0].is_scroll_container() || self.overflow[1].is_scroll_container()
    }

    /// The box-local deferred `calc()` expressions, if any.
    #[inline]
    pub(crate) fn calcs(&self) -> &[CalcExpr] {
        self.extras
            .as_deref()
            .and_then(|e| e.calcs.as_deref())
            .unwrap_or(&[])
    }

    #[inline]
    pub(crate) fn has_calcs(&self) -> bool {
        self.extras.as_deref().is_some_and(|e| e.calcs.is_some())
    }

    /// The style, for what builds the box: it is there until the box is built.
    pub(crate) fn style(&self) -> &taffy::Style {
        self.style
            .as_deref()
            .expect("a box being built has its style")
    }

    /// The shared style handle, for installing into `LayoutTree` without cloning.
    pub(crate) fn style_rc(&self) -> &Rc<taffy::Style> {
        self.style
            .as_ref()
            .expect("a box being built has its style")
    }

    /// The style, to change while the box is built (copy-on-write when shared).
    pub(crate) fn style_mut(&mut self) -> &mut taffy::Style {
        Rc::make_mut(
            self.style
                .as_mut()
                .expect("a box being built has its style"),
        )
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
        allow_contains_fixed_flip: bool,
    ) -> bool {
        let BoxProps {
            display,
            position,
            float,
            z_index: _,
            order,
            opacity: _,
            overflow,
            style: _,
            paint: _,
            input: _,
            isolated: _,
            contains_fixed,
            contains_bfc,
            column_span_all,
            inline_static_pos,
            rendered_legend,
            margin_trim,
            writing_mode,
            writing_flags,
            draws_itself,
            fits_text,
            padding_percent,
            intrinsic_width,
            intrinsic_height,
            centre,
            unsupported,
            follow,
            intrinsic,
            baseline,
            top_layer,
            subgrid,
            extras,
        } = self;
        *display == other.display
            && *position == other.position
            && *float == other.float
            && *order == other.order
            && *overflow == other.overflow
            && *intrinsic_width == other.intrinsic_width
            && *intrinsic_height == other.intrinsic_height
            && self
                .style
                .as_deref()
                .or(taffy_style)
                .is_some_and(|style| Some(style) == other.style.as_deref())
            && (allow_contains_fixed_flip || *contains_fixed == other.contains_fixed)
            && *contains_bfc == other.contains_bfc
            && *column_span_all == other.column_span_all
            && *inline_static_pos == other.inline_static_pos
            && *rendered_legend == other.rendered_legend
            && *margin_trim == other.margin_trim
            && *writing_mode == other.writing_mode
            && *writing_flags == other.writing_flags
            && *draws_itself == other.draws_itself
            && *fits_text == other.fits_text
            && *padding_percent == other.padding_percent
            && *intrinsic_height == other.intrinsic_height
            && *centre == other.centre
            && *unsupported == other.unsupported
            && *follow == other.follow
            && *intrinsic == other.intrinsic
            && *baseline == other.baseline
            && *top_layer == other.top_layer
            && *subgrid == other.subgrid
            && BoxExtras::same_but_looks(extras.as_deref(), other.extras.as_deref())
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
            style: _,
            paint: _,
            input: _,
            isolated,
            contains_fixed,
            contains_bfc,
            column_span_all,
            inline_static_pos,
            rendered_legend,
            margin_trim,
            writing_mode,
            writing_flags,
            draws_itself,
            fits_text,
            padding_percent,
            intrinsic_width: _,
            intrinsic_height,
            centre,
            unsupported: _,
            follow: _,
            intrinsic,
            baseline,
            top_layer,
            subgrid,
            extras,
        } = self;
        *display == other.display
            && *position == other.position
            && *float == other.float
            && *order == other.order
            && *overflow == other.overflow
            && *isolated == other.isolated
            && *contains_fixed == other.contains_fixed
            && *contains_bfc == other.contains_bfc
            && *column_span_all == other.column_span_all
            && *inline_static_pos == other.inline_static_pos
            && *rendered_legend == other.rendered_legend
            && *margin_trim == other.margin_trim
            && *writing_mode == other.writing_mode
            && *writing_flags == other.writing_flags
            && *draws_itself == other.draws_itself
            && *fits_text == other.fits_text
            && *padding_percent == other.padding_percent
            && *intrinsic_height == other.intrinsic_height
            && *centre == other.centre
            && *intrinsic == other.intrinsic
            && *baseline == other.baseline
            && *top_layer == other.top_layer
            && *subgrid == other.subgrid
            && BoxExtras::same_structure(extras.as_deref(), other.extras.as_deref())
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
    /// The node's containing grid context (reads `grid-row` / `grid-column` and transposes in vertical grids).
    pub grid: ParentFlow,
    /// Last remembered logical `[inline, block]` sizes for `contain-intrinsic-size: auto <len>`.
    pub remembered: Option<&'a verve_dom::fxhash::FxHashMap<NodeId, [f32; 2]>>,
}

const MARGIN_SIDES: [&str; 4] = ["margin-top", "margin-right", "margin-bottom", "margin-left"];
const PADDING_SIDES: [&str; 4] = [
    "padding-top",
    "padding-right",
    "padding-bottom",
    "padding-left",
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
    let display = Display::parse(
        declared_display
            .or_else(|| initial_value("display", tag))
            .unwrap_or("inline"),
    );
    as_laid_out(
        snapshot,
        node,
        display,
        float || position.is_out_of_flow() || blockify,
    )
}

/// `display` as layout takes it: blockified for a float, a box out of flow or a flex or grid
/// item (`blockify`), and an atomic inline for a replaced element or a control whose `display`
/// is `inline`, as in a browser (an inline box around it would hold nothing and show nothing).
fn as_laid_out(snapshot: &Snapshot, node: NodeId, display: Display, blockify: bool) -> Display {
    let display = if blockify || snapshot.dom.is_window_document_root(node) {
        display.blockified()
    } else {
        display
    };
    let display = crate::fieldset::used_display(snapshot, node, display);
    if display == Display::Inline && crate::replaced::is_atomic_inline(snapshot, node) {
        Display::InlineBlock
    } else {
        display
    }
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
    intrinsic_height: Option<IntrinsicSize>,
    intrinsic_limits: Option<IntrinsicLimits>,
    calc_size: Option<CalcSizeBox>,
    writing_mode: taffy::WritingMode,
    writing_flags: u8,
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
            intrinsic_height: None,
            intrinsic_limits: None,
            calc_size: None,
            writing_mode: taffy::WritingMode::HorizontalTb,
            writing_flags: 0,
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
        let dom = &self.snapshot.dom;
        let mut parent = dom.flat_parent(self.node);
        while let Some(node) = parent {
            let display = effective_display(self.snapshot, node, false);
            if display.has_box() {
                return self
                    .snapshot
                    .style(node, "direction")
                    .is_some_and(|value| value.trim().eq_ignore_ascii_case("rtl"));
            }
            parent = dom.flat_parent(node);
        }
        false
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
}

fn parse_intrinsic_size(text: &str) -> Option<IntrinsicSize> {
    let trimmed = text.trim();
    if trimmed.eq_ignore_ascii_case("min-content")
        || trimmed.eq_ignore_ascii_case("-webkit-min-content")
    {
        Some(IntrinsicSize::Min)
    } else if trimmed.eq_ignore_ascii_case("max-content")
        || trimmed.eq_ignore_ascii_case("-webkit-max-content")
    {
        Some(IntrinsicSize::Max)
    } else if trimmed.eq_ignore_ascii_case("fit-content")
        || trimmed.eq_ignore_ascii_case("-webkit-fit-content")
    {
        Some(IntrinsicSize::Fit)
    } else if trimmed.eq_ignore_ascii_case("stretch")
        || trimmed.eq_ignore_ascii_case("-webkit-fill-available")
        || trimmed.eq_ignore_ascii_case("-moz-available")
    {
        Some(IntrinsicSize::Stretch)
    } else {
        None
    }
}

fn parse_fit_content_dim(text: &str, units: &Units) -> Option<Dim> {
    let arg = crate::value::call_arguments(text.trim(), "fit-content")?;
    length_percent(arg.trim(), units)
}

/// Reads one node.
pub(crate) fn read(context: &ReadContext, node: NodeId) -> BoxProps {
    let snapshot = context.snapshot;
    let tag = snapshot.dom.get(node).and_then(|n| n.tag());
    let mut reader = Reader::new(context, node);
    let flow = BoxFlow::read(&reader, tag, context.blockify);

    // 布局和绘制使用同一份物理边框宽度。透明边框仍占空间，none 和 hidden 则不占。
    let paint = Paint::read(
        snapshot,
        Some(node),
        reader.style,
        &reader.units,
        reader.color,
    );
    let (mut style, subgrid, multicol, picture, follow) = read_layout_style(
        &mut reader,
        context,
        paint.border().widths,
        tag,
        flow.display,
        flow.position,
        flow.float,
    );
    let rendered_legend = !flow.float
        && !flow.position.is_out_of_flow()
        && crate::fieldset::is_rendered_legend(snapshot, node);
    if rendered_legend {
        crate::fieldset::settle_legend(snapshot, node, &mut style);
    }
    let transform = transform_of(&reader);
    reader.unsupported += u32::from(transform.as_ref().is_some_and(|t| t.lossy));
    let (isolated, contains_fixed, contains_bfc) =
        containment(&reader, transform.is_some(), paint.has_clip_or_mask());
    // A frame is the initial containing block of the document in it.
    let contains_fixed = contains_fixed || snapshot.dom.iframe_document(node).is_some();
    let overflow = overflow_for(&reader, tag);
    let extras = flow.extras(&mut reader, &paint, overflow, transform, picture, multicol);
    let input = input_of(&reader, paint.scrollbar());
    BoxProps {
        display: flow.display,
        position: flow.position,
        float: flow.float,
        z_index: reader.text("z-index").and_then(|t| t.trim().parse().ok()),
        order: reader
            .text("order")
            .and_then(|t| t.trim().parse().ok())
            .unwrap_or(0),
        opacity: reader
            .text("opacity")
            .and_then(number)
            .map_or(1., |o| o.clamp(0., 1.)),
        overflow,
        paint,
        input,
        isolated,
        contains_fixed,
        contains_bfc,
        column_span_all: reader
            .text("column-span")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("all")),
        inline_static_pos: flow.inline_static_pos,
        rendered_legend,
        margin_trim: parse_margin_trim(reader.text("margin-trim")),
        writing_mode: reader.writing_mode,
        writing_flags: reader.writing_flags,
        draws_itself: false,
        fits_text: false,
        padding_percent: reader.padding_percent,
        intrinsic_width: reader.intrinsic_width,
        intrinsic_height: reader.intrinsic_height,
        centre: None,
        unsupported: reader.unsupported,
        style: Some(Rc::new(style)),
        follow,
        intrinsic: [None; 2],
        baseline: baseline_rule(&reader, tag),
        top_layer: flow.top_layer,
        subgrid,
        extras,
    }
}

fn baseline_rule(reader: &Reader, tag: Option<&str>) -> BaselineRule {
    match reader.text("baseline-source").map(str::trim) {
        Some("first") => BaselineRule::First,
        Some("last") => BaselineRule::Final,
        _ if tag == Some("button") => BaselineRule::Content,
        _ => BaselineRule::Last,
    }
}

struct BoxFlow {
    top_layer: bool,
    position: Position,
    float: bool,
    inline_static_pos: bool,
    display: Display,
}

impl BoxFlow {
    fn read(reader: &Reader, tag: Option<&str>, blockify: bool) -> Self {
        let snapshot = reader.snapshot;
        let node = reader.node;
        let top_layer = snapshot.dom.is_in_top_layer(node);
        let mut position = Position::parse(reader.text_or("position", "static"));
        if top_layer && !position.is_out_of_flow() {
            position = Position::Fixed;
        }
        // A box out of flow does not float, whatever `float` says.
        let float = !position.is_out_of_flow() && is_float_keyword(reader.text_or("float", "none"));
        let raw_display = Display::parse(
            reader
                .text("display")
                .or_else(|| initial_value("display", tag))
                .unwrap_or("inline"),
        );
        let inline_static_pos = position.is_out_of_flow()
            && matches!(
                raw_display,
                Display::Inline | Display::InlineBlock | Display::InlineFlex | Display::InlineGrid
            );
        let is_aside = float || position.is_out_of_flow();
        let blockify = is_aside || blockify;
        let display = as_laid_out(snapshot, node, raw_display, blockify);

        Self {
            top_layer,
            position,
            float,
            inline_static_pos,
            display,
        }
    }

    fn extras(
        &self,
        reader: &mut Reader,
        paint: &Paint,
        overflow: [Clip; 2],
        transform: Option<BoxTransform>,
        picture: Option<Replaced>,
        multicol: Option<MultiCol>,
    ) -> Option<Box<BoxExtras>> {
        let grid_areas = if matches!(self.display, Display::Grid | Display::InlineGrid) {
            grid::areas(reader.text_or("grid-template-areas", "none"))
        } else {
            grid::Areas::default()
        };
        let anchor = read_anchor_spec(|k| reader.text(k), &reader.units);
        let sticky = sticky_insets(reader, self.position);
        let calcs = (!reader.calcs.is_empty())
            .then(|| std::mem::take(&mut reader.calcs).into_boxed_slice());
        let shape_outside = if self.float {
            ShapeOutside::parse(
                reader.text("shape-outside"),
                reader.text("shape-margin"),
                &reader.units,
            )
        } else {
            None
        };
        let extras = BoxExtras {
            transform,
            sticky,
            sticky_group: None,
            calcs,
            grid_areas,
            picture,
            anchor,
            multicol,
            shape_outside,
            intrinsic_limits: reader.intrinsic_limits.map(Box::new),
            calc_size: reader.calc_size.take().map(Box::new),
            classic_scrollbar: scrollbar::classic(reader, overflow, paint.scrollbar()),
            overflow_clip_edge: OverflowClipEdge::read(reader, overflow),
        };

        (!extras.is_empty()).then(|| Box::new(extras))
    }
}

fn parse_margin_trim(raw: Option<&str>) -> u8 {
    let Some(text) = raw else {
        return 0;
    };
    let mut bits = 0u8;
    for tok in text.split_whitespace() {
        match tok.to_ascii_lowercase().as_str() {
            "block" => bits |= 0b0011,
            "block-start" => bits |= 0b0001,
            "block-end" => bits |= 0b0010,
            "inline" => bits |= 0b1100,
            "inline-start" => bits |= 0b0100,
            "inline-end" => bits |= 0b1000,
            _ => {}
        }
    }
    bits
}

fn input_of(reader: &Reader, scrollbar: Option<crate::display_list::ScrollbarStyle>) -> Input {
    let show_bar = scrollbar.map_or(reader.text_or("scrollbar-width", "auto") != "none", |s| {
        s.width != ScrollbarWidth::None
    });
    Input {
        visible: !matches!(
            reader.text_or("visibility", "visible"),
            "hidden" | "collapse"
        ),
        pointer_events: reader.text_or("pointer-events", "auto") != "none",
        cursor: reader.text("cursor").map_or(Cursor::Auto, Cursor::parse),
        app_region: app_region(reader),
        scrollbar: show_bar,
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

/// Whether the box is isolated into a stacking context by something besides position, opacity
/// and transform, whether it holds absolute and fixed descendants, and whether `contain`
/// establishes an independent BFC.
fn containment(reader: &Reader, transformed: bool, masked: bool) -> (bool, bool, bool) {
    let set = |property: &str, none: &str| {
        reader
            .text(property)
            .is_some_and(|value| !value.trim().is_empty() && value.trim() != none)
    };
    let filtered = set("filter", "none") || set("backdrop-filter", "none");
    let turned = set("rotate", "none") || set("scale", "none") || set("perspective", "none");
    let will_change = reader.text_or("will-change", "auto");
    let will = |names: &[&str]| will_change.split(',').any(|w| names.contains(&w.trim()));
    let cv_contained = reader
        .text("content-visibility")
        .map(str::trim)
        .is_some_and(|v| v.eq_ignore_ascii_case("hidden") || v.eq_ignore_ascii_case("auto"));
    let contained = cv_contained
        || reader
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
    (isolated, holds, contained)
}

fn app_region(reader: &Reader) -> Option<AppRegionKind> {
    let text = reader
        .text("app-region")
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
fn logical_side(value: &str, rtl: impl FnOnce() -> bool) -> &str {
    let value = value.trim();
    if value.eq_ignore_ascii_case("inline-start") {
        if rtl() { "right" } else { "left" }
    } else if value.eq_ignore_ascii_case("inline-end") {
        if rtl() { "left" } else { "right" }
    } else {
        value
    }
}

/// Whether `float: value` puts the box on the right.
fn floats_right(value: &str, rtl: impl FnOnce() -> bool) -> bool {
    logical_side(value, rtl).eq_ignore_ascii_case("right")
}

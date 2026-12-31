//! Geometry a script can read at once: the layout provider.
//!
//! A drawer that lays the page out on its own thread reports the boxes with
//! [`Document::set_layout`], and a script that reads `getBoundingClientRect` right after it
//! changed the document sees the boxes of before. A page whose layout runs on the script's
//! thread installs a provider instead: the first geometry read after the document changed (or
//! the viewport did) asks it for the boxes, the scroll offsets and the scroll extents of the
//! document as it is now.
//!
//! The document is stale when it has changes the provider has not seen (nodes changed or
//! restyled, which includes what an animation moved) or when its revision or viewport is not the
//! one the provider laid out.

use std::cell::{Ref, RefCell};
use std::rc::Rc;

use boa_engine::Context;

use crate::state::{Shared, State, shared};
use crate::{Document, NodeId, Rect, Update};

/// What a layout comes to.
#[derive(Clone, Debug, Default)]
pub struct Layout {
    /// Every rendered element's border box, in viewport coordinates.
    pub rects: Vec<(NodeId, Rect)>,
    /// How far each scroll container (and the page, by the root element) is scrolled, clamped to
    /// what it can reach: what `scrollTop` and `scrollLeft` answer.
    pub scroll_offsets: Vec<(NodeId, [f32; 2])>,
    /// `[scrollWidth, scrollHeight]` of every rendered element.
    pub scroll_extents: Vec<(NodeId, [f32; 2])>,
    /// The border boxes of every inline element that has content on a line, one for each line it
    /// has content on, in viewport coordinates: what `Element.getClientRects` answers for it
    /// (`Document::set_fragments` sets the same for a drawer that lays the page out itself).
    pub fragments: Vec<(NodeId, Vec<Rect>)>,
    /// The box of each element inside an inline `<svg>` in the drawing's own pixels (its content
    /// box's top left is the origin): what `getBBox` answers.
    pub svg_boxes: Vec<(NodeId, Rect)>,
    /// The update did not lay the page out again, so the document keeps the tables it has: a
    /// hover or a repaint changes what is drawn and nothing the geometry reads, and a text edit
    /// that moved few boxes is told as a patch. The entries of `rects`, `scroll_extents` and
    /// `fragments` above (the others are empty) replace the table's, and the nodes in `gone` have
    /// none any more. A rect that is stale because of a scroll stays stale and is asked for at
    /// its next read.
    pub kept: bool,
    /// With `kept`: the nodes that have no rect, extent or fragments any more.
    pub gone: Vec<NodeId>,
    /// When true, the layout provider answers per-node rect, fragment and scroll-extent queries on
    /// demand through [`Document::set_box_query_provider`] instead of copying whole-tree tables on
    /// every layout.
    pub deferred_tables: bool,
    /// Measured content-box `[width, height]` of CSS size containers (`container-type: inline-size | size`),
    /// fed back into `@container` queries and `cq*` units for layout-driven containers (e.g. flex/grid items).
    pub container_sizes: Vec<(NodeId, [f32; 2])>,
}

/// On-demand single-node box query handled directly by the layout engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoxQuery {
    Client(NodeId),
    Offset(NodeId),
    Rect(NodeId),
    BoundingRect(NodeId),
    Fragments(NodeId),
    ScrollExtent(NodeId),
    /// The content box (the border box less borders and padding), answered as a `Rect`.
    Content(NodeId),
    /// CSSOM resolved layout values (`width`, `height`, `margin-*`, `padding-*`, `top/right/bottom/left`,
    /// `transform`, `transform-origin`, `grid-template-columns/rows`).
    ResolvedStyle(NodeId),
}

/// Resolved post-layout CSSOM values for one rendered element.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResolvedLayout {
    /// Whether the element is a non-replaced inline box (`width`/`height` stay `"auto"`).
    pub is_inline_non_replaced: bool,
    /// Border box in layout coordinates.
    pub border_box: Rect,
    /// Content box (border box less border and padding).
    pub content_box: Rect,
    /// Resolved margins `[top, right, bottom, left]` in px.
    pub margin: [f32; 4],
    /// Resolved paddings `[top, right, bottom, left]` in px.
    pub padding: [f32; 4],
    /// Resolved insets `[top, right, bottom, left]` in px for positioned boxes (`None` for `static`).
    pub insets: Option<[f32; 4]>,
    /// Containing block padding box size `[width, height]` in px.
    pub containing_block: [f32; 2],
    /// Resolved 2D affine matrix `[a, b, c, d, tx, ty]` of the element's `transform` property.
    pub transform: Option<[f32; 6]>,
    /// Resolved `transform-origin` `[ox, oy]` in px relative to the border box.
    pub transform_origin: [f32; 2],
    /// Resolved CSS Grid columns (`None` when not a grid container).
    pub grid_columns: Option<GridTracks>,
    /// Resolved CSS Grid rows (`None` when not a grid container).
    pub grid_rows: Option<GridTracks>,
}

/// One axis' resolved tracks of a CSS grid container, in the order its lines are numbered.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GridTracks {
    /// Every track's size in px, the implicit ones among them.
    pub sizes: Vec<f32>,
    /// How many implicit tracks stand before the first explicit one.
    pub explicit_start: usize,
    /// How many tracks `grid-template-*` made.
    pub explicit: usize,
}

/// Answer to a [`BoxQuery`].
#[derive(Clone, Debug, PartialEq)]
pub enum BoxAnswer {
    Rect(Option<Rect>),
    Offset(Option<OffsetBox>),
    Fragments(Option<Vec<Rect>>),
    Extent(Option<[f32; 2]>),
    ResolvedStyle(Option<ResolvedLayout>),
}

/// Answers single-node box/geometry queries directly from the layout engine on demand.
pub type BoxQueryProvider = Box<dyn Fn(BoxQuery) -> BoxAnswer>;

pub(crate) type BoxQueryHook = Rc<dyn Fn(BoxQuery) -> BoxAnswer>;

/// What `client*` and the `offset*` properties read for one element, in layout coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Geometry {
    /// Its padding box (less reserved scrollbar gutters) relative to its border
    /// box's top left: `x` and `y` are `clientLeft` and `clientTop`. Unrounded. `None` for an
    /// element with no layout box or an inline one: `client*` and `scroll*` read 0.
    pub client: Option<Rect>,
    /// Where it is for `offsetTop`, `offsetLeft`, `offsetWidth`, `offsetHeight` and
    /// `offsetParent`. `None` for an element with no box and nothing on a line.
    pub offset: Option<OffsetBox>,
}

/// The boxes of an element inside an inline `<svg>`, resolved on demand so geometry queries on
/// ordinary HTML elements do not pay to serialize and measure SVG drawings.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SvgBox {
    /// Border box in viewport coordinates (`getBoundingClientRect` / `getClientRects`).
    pub client: Option<Rect>,
    /// Local bounding box in the drawing's own units (`getBBox`).
    pub bbox: Option<Rect>,
}

/// An element's place for `offset*`: its `offsetParent` and its border box relative to that
/// parent's padding edge, in layout coordinates, which have neither `transform`s nor the
/// scrolling of any box between the two (a sticky box's push is in them). Unrounded.
///
/// Without a parent the box is relative to the document's origin, or to the viewport when it is
/// fixed. With the `<body>` as the parent it is relative to the root element's border box, or to
/// the `<body>`'s when that is positioned. Of an inline element, `x` and `y` are those of its first
/// line fragment and the size is that of all its fragments' bounding box. Of the `<body>`, `x` and
/// `y` are 0.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OffsetBox {
    /// The `offsetParent`; `None` reads `null`.
    pub parent: Option<NodeId>,
    /// The border box, relative to the parent's padding edge.
    pub rect: Rect,
}

/// Answers the geometry of one element, from the layout as it is now.
pub type GeometryProvider = Box<dyn Fn(NodeId) -> Geometry>;

pub(crate) type GeometryHook = Rc<dyn Fn(NodeId) -> Geometry>;

/// Answers the viewport and local boxes of an element inside an inline `<svg>` on demand.
pub type SvgProvider = Box<dyn Fn(NodeId) -> SvgBox>;

pub(crate) type SvgHook = Rc<dyn Fn(NodeId) -> SvgBox>;

/// Lays the document out for an [`Update`].
pub type LayoutProvider = Box<dyn FnMut(&Update) -> Layout>;

/// A boundary point of a range: a node and an offset in it (UTF-16 units in a text node, the
/// index of a child in an element).
pub type Boundary = (NodeId, usize);

/// The boxes of the text between two boundary points, in viewport coordinates.
pub type RangeProvider = Box<dyn Fn(Boundary, Boundary) -> Vec<Rect>>;

pub(crate) type RangeHook = Rc<dyn Fn(Boundary, Boundary) -> Vec<Rect>>;

/// The text position nearest a point of the viewport, if there is text to be near.
pub type PositionProvider = Box<dyn Fn(f32, f32) -> Option<Boundary>>;

pub(crate) type PositionHook = Rc<dyn Fn(f32, f32) -> Option<Boundary>>;

/// The element painted topmost at a point of the viewport, as the drawer's hit test has it (it
/// knows the boxes of `::before` and `::after`, which are their source's, `pointer-events`, paint
/// order and clips).
pub type HitProvider = Box<dyn Fn(f32, f32) -> Option<NodeId>>;

pub(crate) type HitHook = Rc<dyn Fn(f32, f32) -> Option<NodeId>>;

/// The bytes of a text field's value nearest a point of the viewport, and over it: where a click
/// puts the caret, and the character a double click takes the word of.
pub type FieldPositionProvider = Box<dyn Fn(NodeId, f32, f32) -> Option<(usize, usize)>>;

pub(crate) type FieldHook = Rc<dyn Fn(NodeId, f32, f32) -> Option<(usize, usize)>>;

/// 光标在视觉行之间移动，自动换行也算一行。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineStep {
    Start,
    End,
    Up,
    Down,
}

/// 一次行移动的结果：目标位置，以及使用的横坐标。连续上下移动时把横坐标传回来，
/// 经过短行也不会丢失原来的列。朝该方向没有更多行时位置为 `None`。
pub type LineTarget = (Option<Boundary>, f32);

/// 在输入框或可编辑区域内，从某个位置移动一步。输入框的位置是它自己和值中的字节。
pub type LineProvider = Box<dyn Fn(NodeId, Boundary, LineStep, Option<f32>) -> Option<LineTarget>>;

pub(crate) type LineHook =
    Rc<dyn Fn(NodeId, Boundary, LineStep, Option<f32>) -> Option<LineTarget>>;

/// Where the rows of a list box are, in viewport coordinates and as the layout laid them: the
/// top of its first row while it is not scrolled, the distance between two rows, and the height
/// of the room the rows show in (the content box, which a border and a padding make smaller than
/// the box).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ListRows {
    pub top: f32,
    pub pitch: f32,
    pub height: f32,
}

/// The rows of a list box, if the node is one that has a box.
pub type ListRowProvider = Box<dyn Fn(NodeId) -> Option<ListRows>>;

pub(crate) type ListHook = Rc<dyn Fn(NodeId) -> Option<ListRows>>;

impl Document {
    /// Makes `provider` the one that works the geometry out whenever a script reads it
    /// (`getBoundingClientRect`, `offset*`, `client*`, `scroll*`, `elementFromPoint`) or a
    /// pointer is aimed, and the document has changed since it last did. Its answer replaces the
    /// boxes, the scroll offsets and the extents, as [`Document::set_layout`] does for the boxes,
    /// but nobody is told on the spot: the observers hear at [`Document::deliver_layout`], and
    /// `scroll` is the scroll request's own. What changed stays in the next [`Document::update`].
    /// `None` takes the provider away; the boxes are then the ones the drawer reports.
    pub fn set_layout_provider(&self, provider: Option<LayoutProvider>) {
        let hook = provider.map(|provider| {
            // The hook lives in the state it works on: it holds the document weakly.
            let state = Rc::downgrade(&self.state);
            let view = Rc::downgrade(&self.view);
            let provider = RefCell::new(provider);
            Rc::new(move || {
                let (Some(state), Some(view)) = (state.upgrade(), view.upgrade()) else {
                    return;
                };
                // A provider that reads geometry itself is not asked again.
                if let Ok(mut provider) = provider.try_borrow_mut() {
                    Document { state, view }.lay_out(&mut **provider);
                }
            }) as Rc<dyn Fn()>
        });
        let mut state = self.state.borrow_mut();
        state.layout_hook = hook;
        state.laid = None;
        state.observer_layout_gen = state.observer_layout_gen.wrapping_add(1);
    }

    /// Makes `provider` the one `Range.getClientRects` and `Range.getBoundingClientRect` ask for
    /// the boxes of the text between a range's ends, after the layout is brought up to date.
    /// Without one a range answers the box of the element it starts in. `None` takes it away.
    pub fn set_range_provider(&self, provider: Option<RangeProvider>) {
        self.state.borrow_mut().range_hook =
            provider.map(|provider| Rc::from(provider) as RangeHook);
    }

    /// Makes `provider` the one that answers `client*`, `offset*` and `offsetParent` for an element,
    /// after the layout is brought up to date. Without one they answer from the painted box:
    /// `client*` and `offset*` are its border box (`clientTop` and `clientLeft` are 0) and the
    /// `offsetParent` of a connected element is the `<body>`. `None` takes it away.
    pub fn set_geometry_provider(&self, provider: Option<GeometryProvider>) {
        self.state.borrow_mut().geometry_hook =
            provider.map(|provider| Rc::from(provider) as GeometryHook);
    }

    /// Makes `provider` answer per-node box, geometry, inline-fragment and scroll-extent queries
    /// directly from the layout engine on demand after layout is brought up to date. `None` takes
    /// it away.
    pub fn set_box_query_provider(&self, provider: Option<BoxQueryProvider>) {
        self.state.borrow_mut().box_query_hook =
            provider.map(|provider| Rc::from(provider) as BoxQueryHook);
    }

    /// Makes `provider` the one that resolves `getBBox` and inner-element `getBoundingClientRect`
    /// for inline `<svg>` elements on demand after the layout is brought up to date. `None` takes
    /// it away.
    pub fn set_svg_provider(&self, provider: Option<SvgProvider>) {
        self.state.borrow_mut().svg_hook = provider.map(|provider| Rc::from(provider) as SvgHook);
    }

    /// Resolves `HTMLElement.offsetParent` from DOM structure and computed styles along the
    /// element's ancestor chain instead of forcing a full style recalc and layout.
    pub fn set_style_offset_parent(&self, enabled: bool) {
        self.state.borrow_mut().style_offset_parent = enabled;
    }

    /// Makes `provider` the one [`Document::text_position_at`] asks, after the layout is brought
    /// up to date. `None` takes it away.
    pub fn set_position_provider(&self, provider: Option<PositionProvider>) {
        self.state.borrow_mut().position_hook =
            provider.map(|provider| Rc::from(provider) as PositionHook);
    }

    /// Makes `provider` the one `elementFromPoint`, `elementsFromPoint` and the pointer events
    /// that name no target ask for the element under a point, in place of a scan of the boxes'
    /// rects (which has none of the generated boxes). A point it answers `None` for is scanned.
    /// `None` takes it away.
    pub fn set_hit_provider(&self, provider: Option<HitProvider>) {
        self.state.borrow_mut().hit_hook = provider.map(|provider| Rc::from(provider) as HitHook);
    }

    /// Makes `provider` the one [`Document::field_offset_at`] asks. `None` takes it away.
    pub fn set_field_position_provider(&self, provider: Option<FieldPositionProvider>) {
        self.state.borrow_mut().field_hook =
            provider.map(|provider| Rc::from(provider) as FieldHook);
    }

    /// 由 `provider` 回答光标在视觉行之间的移动。未设置时以换行符或段落为界。
    pub fn set_line_provider(&self, provider: Option<LineProvider>) {
        self.state.borrow_mut().line_hook = provider.map(|provider| Rc::from(provider) as LineHook);
    }

    pub(crate) fn line_step(
        &self,
        within: NodeId,
        from: Boundary,
        step: LineStep,
    ) -> Option<Option<Boundary>> {
        line_step(&self.state, within, from, step)
    }

    /// Makes `provider` the one [`Document::list_rows`] asks. `None` takes it away.
    pub fn set_list_row_provider(&self, provider: Option<ListRowProvider>) {
        self.state.borrow_mut().list_hook = provider.map(|provider| Rc::from(provider) as ListHook);
    }

    /// Where the rows of the list box `select` are, after the layout is brought up to date.
    /// `None` without a list row provider, and for a node that is not a list box with a box.
    pub fn list_rows(&self, select: NodeId) -> Option<ListRows> {
        refresh(&self.state);
        let hook = self.state.borrow().list_hook.clone()?;
        hook(select)
    }

    /// The bytes of the value of the text field `field` that the point `(x, y)` of the viewport
    /// is nearest to and over, after the layout is brought up to date. `None` without a field
    /// position provider, or for a field with no box.
    pub fn field_offset_at(&self, field: NodeId, x: f32, y: f32) -> Option<(usize, usize)> {
        refresh(&self.state);
        let hook = self.state.borrow().field_hook.clone()?;
        hook(field, x, y)
    }

    /// The text position nearest the point `(x, y)` of the viewport: a text node and a UTF-16
    /// offset in it. `None` where there is no text to be near, and without a position provider.
    pub fn text_position_at(&self, x: f32, y: f32) -> Option<Boundary> {
        refresh(&self.state);
        let hook = self.state.borrow().position_hook.clone()?;
        hook(x, y)
    }

    /// What the provider laid out is not what the page shows any more, though the document did
    /// not change (a scroll moved the boxes): the rects are stale, and the next read of a rect
    /// (`getBoundingClientRect`, a hit test) asks the provider again; nothing is worked out until
    /// then. What a scroll leaves as it was (`scrollTop`, `client*`, `offset*`, the extents) is
    /// answered without the provider, and [`Document::ensure_layout`] does nothing for it. The
    /// caret a script could have read is dropped, as [`Document::set_layout`] does.
    pub fn invalidate_layout(&self) {
        let mut state = self.state.borrow_mut();
        state.rects_stale = true;
        state.editing.caret = None;
        state.observer_layout_gen = state.observer_layout_gen.wrapping_add(1);
    }

    /// The provider let its layout go (a background page releasing memory): every read of
    /// geometry, `offset*` and `client*` included, and [`Document::ensure_layout`] ask it to lay
    /// the document out afresh, though the document did not change. Unlike
    /// [`Document::invalidate_layout`], which leaves what a scroll does not move answered as it
    /// was laid out.
    pub fn forget_layout(&self) {
        let mut state = self.state.borrow_mut();
        state.laid = None;
        state.rects_stale = true;
        state.editing.caret = None;
        state.observer_layout_gen = state.observer_layout_gen.wrapping_add(1);
    }

    /// Lays the document out now if it changed since the provider last did: what a scroll alone
    /// does not ([`Document::invalidate_layout`]). Nothing happens without a provider.
    pub fn ensure_layout(&self) {
        refresh(&self.state);
        self.resume_lazy_images();
    }

    /// The state with its rects up to date: what a read of a rect goes through.
    #[track_caller]
    pub(crate) fn laid(&self) -> Ref<'_, State> {
        let _cause = verve::timing::cause_at(std::panic::Location::caller());
        refresh_rects(&self.state);
        self.state.borrow()
    }

    fn has_unseen_layout(&self) -> bool {
        let view = self.view.borrow();
        !view.changed.is_empty() || !view.restyled.is_empty() || view.restyled_all
    }

    fn lay_out(&self, provider: &mut dyn FnMut(&Update) -> Layout) {
        {
            let state = self.state.borrow();
            if !self.has_unseen_layout() && state.laid == Some(state.layout_key()) {
                return;
            }
        }
        let mut measure = |update: &Update| {
            let _timed = verve::timing::layout();
            provider(update)
        };
        let mut update = self.take_update();
        let mut layout = measure(&update);
        let mut cacheable = true;
        if !layout.container_sizes.is_empty()
            && self
                .view
                .borrow_mut()
                .computed
                .update_measured_containers(&layout.container_sizes)
        {
            // 容器尺寸变化不一定改变查询结果。先刷新真正依赖它的样式，
            // 只有结果变化时才向引擎提交第二遍，避免重复排版和回传几何。
            self.absorb();
            if self.has_unseen_layout() {
                self.state.borrow_mut().touch();
                let refined = self.take_update();
                let next = measure(&refined);
                if next.kept {
                    // 第二遍只有重绘或局部补丁，保留本轮第一遍刚算出的几何。
                    self.apply_geometry(layout);
                }
                layout = next;
                update.changes.merge(refined.changes);
                update.snapshot = refined.snapshot;
            } else {
                // 第一遍的快照不含回传的测量值。需要导出快照时再取。
                cacheable = false;
            }
        }
        self.apply_geometry(layout);
        let key = (update.snapshot.revision, update.snapshot.viewport);
        let mut state = self.state.borrow_mut();
        state.laid = Some(key);
        let mut view = self.view.borrow_mut();
        view.carried.merge(update.changes);
        view.cached_snapshot = (cacheable
            && state.layout_key() == key
            && state.scroll_offsets == update.snapshot.scroll_offsets)
            .then_some((key, update.snapshot));
    }

    fn apply_geometry(&self, layout: Layout) {
        let mut state = self.state.borrow_mut();
        if layout.kept {
            for node in &layout.gone {
                state.rects.remove(node);
                state.scroll_extents.remove(node);
                state.fragments.remove(node);
            }
            state.rects.extend(layout.rects);
            state.scroll_extents.extend(layout.scroll_extents);
            state.fragments.extend(layout.fragments);
        } else if layout.deferred_tables {
            state.rects.clear();
            state.scroll_offsets = layout.scroll_offsets.into_iter().collect();
            state.scroll_extents.clear();
            state.fragments.clear();
            state.svg_boxes.clear();
            state.rects_stale = false;
        } else {
            state.rects = layout.rects.into_iter().collect();
            state.scroll_offsets = layout.scroll_offsets.into_iter().collect();
            state.scroll_extents = layout.scroll_extents.into_iter().collect();
            state.fragments = layout.fragments.into_iter().collect();
            state.svg_boxes = layout.svg_boxes.into_iter().collect();
            state.rects_stale = false;
        }
    }
}

/// [`refresh`] for what reads a rect: the provider also places the boxes again when a scroll
/// moved them since.
pub(crate) fn refresh_rects(state: &Shared) {
    {
        let mut state = state.borrow_mut();
        if state.rects_stale && state.layout_hook.is_some() {
            state.laid = None;
        }
    }
    refresh(state);
    // An update that moved no box answered `kept` and left the rects stale: ask again, and the
    // provider gives the boxes (there is nothing new to take this time).
    let again = {
        let mut state = state.borrow_mut();
        let again = state.rects_stale && state.layout_hook.is_some();
        if again {
            state.laid = None;
        }
        again
    };
    if again {
        refresh(state);
    }
}

/// Asks the layout provider, if there is one, to lay the document out when it is out of date by
/// what the document changed (a scroll alone is not that: see [`refresh_rects`]).
pub(crate) fn refresh(state: &Shared) {
    let hook = state.borrow().layout_hook.clone();
    if let Some(hook) = hook {
        hook();
    }
}

/// The boxes an inline element has on each of its lines, from a layout brought up to date.
pub(crate) fn fragments_of(context: &Context, node: NodeId) -> Option<Vec<Rect>> {
    let state = fresh(context);
    let hook = state.borrow().box_query_hook.clone();
    if let Some(hook) = hook
        && let BoxAnswer::Fragments(found) = hook(BoxQuery::Fragments(node))
    {
        return found;
    }
    state.borrow().fragments.get(&node).cloned()
}

/// The state of `context`'s document with its rects up to date: what a read of a rect goes
/// through.
#[track_caller]
pub(crate) fn fresh(context: &Context) -> Shared {
    let _cause = verve::timing::cause_at(std::panic::Location::caller());
    let state = shared(context);
    refresh_rects(&state);
    state
}

/// The state with what the document's changes move up to date, and what a scroll moves not: for
/// a read of what a scroll leaves as it was (`scrollTop`, `client*`, `offset*`, the extents, a
/// question the engine answers itself).
#[track_caller]
pub(crate) fn fresh_unscrolled(context: &Context) -> Shared {
    let _cause = verve::timing::cause_at(std::panic::Location::caller());
    let state = shared(context);
    refresh(&state);
    state
}

/// 光标移动一行，见 [`LineProvider`]。外层为 `None` 表示没有排版可问，内层为 `None` 表示
/// 朝该方向没有更多行。上下移动时沿用上次停下时的列，光标已经移到别处则重新计算。
pub(crate) fn line_step(
    state: &Shared,
    within: NodeId,
    from: Boundary,
    step: LineStep,
) -> Option<Option<Boundary>> {
    refresh(state);
    let hook = state.borrow().line_hook.clone()?;
    let across = matches!(step, LineStep::Up | LineStep::Down);
    let column = state.borrow_mut().editing.column.take();
    let x = column
        .filter(|(at, _)| across && *at == from)
        .map(|(_, x)| x);
    let (to, x) = hook(within, from, step, x)?;
    if across && let Some(to) = to {
        state.borrow_mut().editing.column = Some((to, x));
    }
    Some(to)
}

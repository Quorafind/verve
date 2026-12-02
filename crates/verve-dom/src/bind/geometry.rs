//! `clientTop`, `clientLeft`, `clientWidth`, `clientHeight`, `offsetParent`, `offsetTop`,
//! `offsetLeft`, `offsetWidth`, `offsetHeight`, `scrollWidth` and `scrollHeight`: read from what
//! the page's layout answers for the element ([`crate::Document::set_geometry_provider`]),
//! rounded as Electron 39.8.10 rounds them. Which ancestor is the `offsetParent` is the layout's to
//! say; nothing here works it out.
//!
//! Without a provider (a drawer that lays the page out itself and calls
//! [`crate::Document::set_layout`]) they answer from the painted box: `client*` and `offset*` are
//! its border box (`clientTop` and `clientLeft` are 0) and the `offsetParent` of a connected
//! element is the `<body>`.

use boa_engine::{Context, JsResult, JsValue};

use super::element::painted;
use super::node::{read_dom, wrap_opt};
use super::node_of;
use crate::layout_provider::fresh_unscrolled as fresh;
use crate::state::shared;
use crate::{BoxAnswer, BoxQuery, Geometry, NodeId, Rect};

/// One of the four numbers of a box: where its left and top are, and how wide and high it is.
#[derive(Clone, Copy)]
pub(super) enum Part {
    Left,
    Top,
    Width,
    Height,
}

impl Part {
    fn of(self, rect: Rect) -> f32 {
        match self {
            Part::Left => rect.x,
            Part::Top => rect.y,
            Part::Width => rect.width,
            Part::Height => rect.height,
        }
    }

    fn is_size(self) -> bool {
        matches!(self, Part::Width | Part::Height)
    }
}

/// A number of pixels as the whole number a script reads: the nearest, a half rounded up (so
/// `-10.5` reads `-10`). Blink does not snap by position: a box 50.5 wide at 14.5 is 51 wide.
fn whole(value: f32) -> JsValue {
    f64::from((value + 0.5).floor()).into()
}

/// What the layout says of `id`, after it is brought up to date; `None` without a provider.
#[track_caller]
fn asked(context: &Context, id: NodeId) -> Option<Geometry> {
    let _cause = verve::timing::cause_at(std::panic::Location::caller());
    let state = fresh(context);
    let hook = state.borrow().geometry_hook.clone()?;
    Some(hook(id))
}

/// Asks the on-demand box query provider for `query` after layout is up to date.
#[track_caller]
fn ask_box(context: &Context, query: BoxQuery) -> Option<BoxAnswer> {
    let _cause = verve::timing::cause_at(std::panic::Location::caller());
    let state = fresh(context);
    let hook = state.borrow().box_query_hook.clone()?;
    Some(hook(query))
}

/// `clientTop`, `clientLeft`, `clientWidth` or `clientHeight` of `this`.
pub(super) fn client(this: &JsValue, context: &mut Context, part: Part) -> JsResult<JsValue> {
    let id = node_of(this)?;
    if let Some(BoxAnswer::Rect(rect)) = ask_box(context, BoxQuery::Client(id)) {
        return Ok(whole(rect.map_or(0., |rect| part.of(rect))));
    }
    Ok(match asked(context, id) {
        Some(found) => whole(found.client.map_or(0., |rect| part.of(rect))),
        None if part.is_size() => whole(part.of(painted(context, id))),
        None => 0.into(),
    })
}

/// `offsetTop`, `offsetLeft`, `offsetWidth` or `offsetHeight` of `this`.
pub(super) fn offset(this: &JsValue, context: &mut Context, part: Part) -> JsResult<JsValue> {
    let id = node_of(this)?;
    if let Some(BoxAnswer::Offset(place)) = ask_box(context, BoxQuery::Offset(id)) {
        return Ok(whole(place.map_or(0., |place| part.of(place.rect))));
    }
    Ok(match asked(context, id) {
        Some(found) => whole(found.offset.map_or(0., |place| part.of(place.rect))),
        None => whole(part.of(painted(context, id))),
    })
}

/// `offsetParent` of `this`.
pub(super) fn offset_parent(this: &JsValue, context: &mut Context) -> JsResult<JsValue> {
    let id = node_of(this)?;
    if shared(context).borrow().style_offset_parent {
        let _cause = verve::timing::cause_at(std::panic::Location::caller());
        return Ok(wrap_opt(
            context,
            crate::css::offset_parent::resolve(context, id),
        ));
    }
    let parent = if let Some(BoxAnswer::Offset(place)) = ask_box(context, BoxQuery::Offset(id)) {
        place.and_then(|place| place.parent)
    } else {
        match asked(context, id) {
            Some(found) => found.offset.and_then(|place| place.parent),
            None => read_dom(context, |dom| dom.is_connected(id).then_some(dom.body)),
        }
    };
    Ok(wrap_opt(context, parent))
}

/// `scrollLeft` (`axis == 0`) or `scrollTop` (`axis == 1`) of `id`, or `window.scrollX` /
/// `window.scrollY` for the root element. When the stored offset on `axis` is 0, clamping 0 to
/// any non-negative scroll range is still 0, so layout is skipped.
#[track_caller]
pub(super) fn scroll_offset(context: &Context, id: NodeId, axis: usize) -> f64 {
    if shared(context)
        .borrow()
        .scroll_offsets
        .get(&id)
        .is_none_or(|o| o[axis] == 0.)
    {
        return 0.;
    }
    let offset = fresh(context)
        .borrow()
        .scroll_offsets
        .get(&id)
        .map_or(0., |o| o[axis]);
    f64::from(offset)
}

/// How big what is inside `this` is on `axis`: `scrollWidth` or `scrollHeight`. An element the
/// layout gives no `client*` box (no box, or inline) holds nothing to scroll. Otherwise it is what
/// the layout says of the extent, else what the drawer painted of its content, at least its own box.
pub(super) fn scroll(this: &JsValue, context: &mut Context, axis: usize) -> JsResult<JsValue> {
    let id = node_of(this)?;
    let box_hook = {
        let state = fresh(context);
        state.borrow().box_query_hook.clone()
    };
    if let Some(hook) = box_hook {
        if matches!(hook(BoxQuery::Client(id)), BoxAnswer::Rect(None)) {
            return Ok(0.into());
        }
        if let BoxAnswer::Extent(Some(extent)) = hook(BoxQuery::ScrollExtent(id)) {
            return Ok(f64::from(extent[axis].round()).into());
        }
    } else if asked(context, id).is_some_and(|found| found.client.is_none()) {
        return Ok(0.into());
    }
    // The extent is the layout's; the painted box (which a scroll moved) is for what has none.
    if let Some(extent) = shared(context).borrow().scroll_extents.get(&id) {
        return Ok(f64::from(extent[axis].round()).into());
    }
    let own = painted(context, id);
    let state = shared(context);
    let state = state.borrow();
    let edge = |r: &Rect| {
        if axis == 0 {
            r.x + r.width
        } else {
            r.y + r.height
        }
    };
    let far = (state.rects.iter())
        .filter(|(node, _)| **node != id && state.dom.contains(id, **node))
        .fold(edge(&own), |far, (_, rect)| far.max(edge(rect)));
    let size = far - if axis == 0 { own.x } else { own.y };
    Ok(f64::from(size.max(0.).round()).into())
}

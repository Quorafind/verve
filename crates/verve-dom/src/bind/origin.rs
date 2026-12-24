//! Host extraction hook for WHATWG `Origin.from(value)`: extracts origins from `Window`,
//! `WindowProxy`, and hyperlink elements (HTML `<a>`/`<area>`, SVG `<a>`, MathML `<a>`).

use boa_engine::{Context, JsResult, JsValue, js_string};
use verve::origin::OriginValue;

use crate::dom::{Namespace, NodeId};
use crate::state::shared;

/// Extracts a WHATWG [`OriginValue`] from DOM/Window objects for `Origin.from(value)`.
///
/// Cross-origin or sandboxed windows return `Ok(None)` so `Origin.from()` throws a `TypeError`,
/// matching HTML's "extract an origin" steps.
pub(crate) fn extract(value: &JsValue, context: &mut Context) -> JsResult<Option<OriginValue>> {
    let Some(object) = value.as_object() else {
        return Ok(None);
    };

    if let Some(world) = verve::world_of_global(context, &object) {
        let target = {
            let state = shared(context);
            let state = state.borrow();
            state
                .load
                .frames
                .document_of_world(world)
                .unwrap_or(state.dom.document)
        };
        return Ok(window_origin(context, target));
    }

    if let Some(target) = super::window_proxy::document_of(context, &object) {
        return Ok(window_origin(context, target));
    }

    let Some(id) = super::node_id(value) else {
        return Ok(None);
    };

    let (namespace, tag, attr_href) = {
        let state = shared(context);
        let state = state.borrow();
        let Some(node) = state.dom.get(id) else {
            return Ok(None);
        };
        let namespace = node.namespace;
        let tag = node.tag().map(str::to_owned);
        let attr_href = match (namespace, tag.as_deref()) {
            (Namespace::Html, Some("a" | "area")) | (Namespace::MathMl, Some("a")) => {
                state.dom.get_attr(id, "href")
            }
            (Namespace::Svg, Some("a")) => state
                .dom
                .get_attr(id, "href")
                .or_else(|| {
                    state
                        .dom
                        .get_attr_ns(id, "http://www.w3.org/1999/xlink", "href")
                })
                .or_else(|| state.dom.get_attr(id, "xlink:href"))
                .or_else(|| {
                    state
                        .dom
                        .attributes(id)
                        .into_iter()
                        .find(|(k, _)| k.rsplit(':').next() == Some("href"))
                        .map(|(_, v)| v)
                }),
            _ => return Ok(None),
        };
        (namespace, tag, attr_href)
    };

    let href = match attr_href {
        Some(href) => href,
        None if namespace == Namespace::MathMl && tag.as_deref() == Some("a") => {
            match object.get_own_property(js_string!("href"), context)? {
                Some(desc) => match desc.value().and_then(JsValue::as_string) {
                    Some(text) => text.to_std_string_lossy(),
                    None => return Ok(None),
                },
                None => return Ok(None),
            }
        }
        None => return Ok(None),
    };

    let parsed = shared(context)
        .borrow()
        .parse_url_for(id, href.trim_ascii());
    Ok(parsed.ok().map(|url| OriginValue::from_url(&url)))
}

fn window_origin(context: &Context, target: NodeId) -> Option<OriginValue> {
    let viewer = super::frames::window_document(context);
    let state = shared(context);
    let mut state = state.borrow_mut();
    if !state.same_origin_documents(viewer, target) {
        return None;
    }
    Some(state.document_origin_value(target))
}

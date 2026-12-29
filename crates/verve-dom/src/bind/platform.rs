//! The rest of the web platform libraries take for granted, beside the DOM proper:
//!
//! - `attributes` (`NamedNodeMap`, `Attr`);
//! - shadow roots (held, and drawn as their host's content is not: see the crate's README);
//! - a `<template>`'s `content`;
//! - the CSSOM: a `<style>`'s `sheet`, `document.styleSheets`, `new CSSStyleSheet()` and
//!   `adoptedStyleSheets`, `CSS.escape`/`supports`;
//! - a `<canvas>`'s 2D context — one that keeps its state and measures text, but paints
//!   nothing — and no WebGL;
//! - `DOMMatrix`, `DOMPoint`, `DOMRect`, `Path2D`; `DataTransfer`; `Image`, `Audio`, `Option`;
//!   an element's `animate`.
//!
//! Lifted from su-editor's Obsidian host.

use boa_engine::{
    Context, JsObject, JsResult, JsString, JsValue, NativeFunction, js_string,
    object::{FunctionObjectBuilder, LegacyPlatformObject},
    property::{Attribute, PropertyDescriptor},
};
use verve::native::{
    self, arg, arg_text, function, get, hidden, illegal_constructor, js_text, text_of, type_error,
};

use super::node::{read_dom, with_dom, wrap, wrap_opt};
use super::{Accessor, Kind, Method, handle_of, native_instance, node_of, opt_string, set};
use crate::dom::{NodeId, ShadowMode, SlotAssignment};
use crate::state::shared;

mod dom_geometry;
use dom_geometry::install_geometry;
pub(in crate::bind) use dom_geometry::simple_class;
#[cfg(feature = "canvas")]
pub(crate) use dom_geometry::{Matrix, from_2d, make_matrix, matrix_of};
pub use dom_geometry::{identity_matrix, make_rect, new_point};

// ─── Attributes ─────────────────────────────────────────────────────────────────────────────

pub use super::attr::attr_object;

struct NamedNodeMapProperties;

fn attr_map_node(object: &JsObject) -> Option<NodeId> {
    let handle = object.downcast_ref::<super::Handle>()?;
    (handle.kind == Kind::Plain).then_some(handle.id)
}

impl LegacyPlatformObject for NamedNodeMapProperties {
    const UNENUMERABLE_NAMED: bool = true;
    const INDEXED: bool = true;
    const NAMED: bool = true;

    fn length(object: &JsObject, context: &mut Context) -> JsResult<u32> {
        let Some(id) = attr_map_node(object) else {
            return Ok(0);
        };
        Ok(u32::try_from(read_dom(context, |dom| dom.attributes(id).len())).unwrap_or(u32::MAX))
    }

    fn get_index(object: &JsObject, index: u32, context: &mut Context) -> JsResult<JsValue> {
        let Some(id) = attr_map_node(object) else {
            return Ok(JsValue::undefined());
        };
        let pairs = read_dom(context, |dom| dom.attributes(id));
        let Some((name, value)) = pairs.get(index as usize) else {
            return Ok(JsValue::undefined());
        };
        let owner = wrap(context, id);
        attr_object(context, &owner, name, value, &JsValue::undefined())
    }

    fn supports_name(object: &JsObject, name: &JsString, context: &mut Context) -> JsResult<bool> {
        let Some(id) = attr_map_node(object) else {
            return Ok(false);
        };
        let name_str = name.to_std_string_escaped();
        Ok(read_dom(context, |dom| {
            dom.attributes(id)
                .iter()
                .any(|(n, _)| n == &name_str || n.eq_ignore_ascii_case(&name_str))
        }))
    }

    fn get_named(
        object: &JsObject,
        name: &JsString,
        context: &mut Context,
    ) -> JsResult<Option<JsValue>> {
        let Some(id) = attr_map_node(object) else {
            return Ok(None);
        };
        let name_str = name.to_std_string_escaped();
        let pairs = read_dom(context, |dom| dom.attributes(id));
        let Some((attr_name, value)) = pairs
            .iter()
            .find(|(n, _)| n == &name_str || n.eq_ignore_ascii_case(&name_str))
        else {
            return Ok(None);
        };
        let owner = wrap(context, id);
        Ok(Some(attr_object(
            context,
            &owner,
            attr_name,
            value,
            &JsValue::undefined(),
        )?))
    }

    fn names(object: &JsObject, context: &mut Context) -> JsResult<Vec<JsString>> {
        let Some(id) = attr_map_node(object) else {
            return Ok(Vec::new());
        };
        Ok(read_dom(context, |dom| {
            dom.attributes(id)
                .into_iter()
                .map(|(n, _)| JsString::from(n.as_str()))
                .collect()
        }))
    }
}

/// `element.attributes`: a live `[SameObject]` `NamedNodeMap` over the element's attributes,
/// backed directly by [`LegacyPlatformObject`] (indexed access `attributes[0]`, `length`, named
/// lookup `attributes.href`, and iteration without a `Proxy` wrapper).
pub fn attributes(this: &JsValue, context: &mut Context) -> JsResult<JsValue> {
    let id = node_of(this)?;
    super::live::same_object(this, "__attributes", context, |cx| {
        let prototype = crate::state::class_prototype(cx, "NamedNodeMap");
        let object = JsObject::from_proto_and_data_legacy_platform_in::<NamedNodeMapProperties, _, _>(
            prototype,
            super::Handle {
                kind: Kind::Plain,
                id,
                target: super::computed::Target::default(),
                serial: 0,
            },
            cx.heap_mut(),
        );
        hidden(&object, js_string!("__owner"), wrap(cx, id), cx)?;
        Ok(object.into())
    })
}

const NAMED_NODE_MAP_ACCESSORS: &[Accessor] = &[(
    "length",
    Some(|this, _, cx| {
        let id = handle_of(this, Kind::Plain).unwrap_or_default();
        Ok(read_dom(cx, |dom| dom.attributes(id).len()).into())
    }),
    None,
)];

const NAMED_NODE_MAP_METHODS: &[Method] = &[
    ("item", 1, |this, args, cx| {
        let at = arg(args, 0).to_number(cx)? as u32;
        let found = match this.as_object() {
            Some(list) => list.get(at, cx)?,
            None => JsValue::undefined(),
        };
        Ok(if found.is_undefined() {
            JsValue::null()
        } else {
            found
        })
    }),
    ("getNamedItem", 1, |this, args, cx| {
        let name = arg_text(args, 0, cx)?;
        let owner = get(this, "__owner", cx)?;
        let id = node_of(&owner)?;
        let pairs = read_dom(cx, |dom| dom.attributes(id));
        if let Some((attr_name, value)) = pairs
            .iter()
            .find(|(n, _)| n == &name || n.eq_ignore_ascii_case(&name))
        {
            return attr_object(cx, &owner, attr_name, value, &JsValue::undefined());
        }
        Ok(JsValue::null())
    }),
    ("getNamedItemNS", 2, |this, args, cx| {
        super::call_method(this, "getNamedItem", &[arg(args, 1)], cx)
    }),
    ("removeNamedItem", 1, |this, args, cx| {
        let owner = get(this, "__owner", cx)?;
        super::call_method(&owner, "removeAttribute", &[arg(args, 0)], cx)
    }),
    ("setNamedItem", 1, |this, args, cx| {
        let owner = get(this, "__owner", cx)?;
        super::call_method(&owner, "setAttributeNode", &[arg(args, 0)], cx)
    }),
];

const ATTRIBUTE_METHODS: &[Method] = &[
    ("getAttributeNames", 0, |this, _, cx| {
        let id = node_of(this)?;
        let names: Vec<JsValue> = read_dom(cx, |dom| dom.attributes(id))
            .into_iter()
            .map(|(n, _)| js_text(&n))
            .collect();
        Ok(native::array(cx, names))
    }),
    ("hasAttributes", 0, |this, _, cx| {
        let id = node_of(this)?;
        Ok((!read_dom(cx, |dom| dom.attributes(id)).is_empty()).into())
    }),
    ("getAttributeNode", 1, |this, args, cx| {
        let id = node_of(this)?;
        let name = arg_text(args, 0, cx)?;
        match read_dom(cx, |dom| dom.get_attr(id, &name)) {
            Some(value) => attr_object(cx, this, &name, &value, &JsValue::undefined()),
            None => Ok(JsValue::null()),
        }
    }),
    ("setAttributeNode", 1, |this, args, cx| {
        let id = node_of(this)?;
        let attr = arg(args, 0);
        let name = get(&attr, "name", cx)?;
        let name_str = text_of(&name, cx)?;
        let value = get(&attr, "value", cx)?;
        super::call_method(this, "setAttribute", &[name, value], cx)?;
        if let Some(obj) = attr.as_object() {
            let serial = with_dom(cx, |dom| dom.attr_number(id, &name_str));
            if let Some(mut handle) = obj.downcast_mut::<super::Handle>()
                && handle.kind == Kind::Attr
            {
                handle.id = id;
                handle.serial = serial;
            }
            let _ = obj.set(js_string!("ownerElement"), this.clone(), false, cx);
        }
        Ok(JsValue::null())
    }),
    ("removeAttributeNode", 1, super::attr::remove_attribute_node),
    // The namespaced forms, for SVG's `xlink:href` and the like: the local name is the
    // attribute, as an HTML document keeps it.
    ("getAttributeNS", 2, |this, args, cx| {
        let id = node_of(this)?;
        let ns = arg(args, 0);
        let ns_str = if ns.is_null_or_undefined() {
            String::new()
        } else {
            text_of(&ns, cx)?
        };
        let name = arg_text(args, 1, cx)?;
        let found = read_dom(cx, |dom| {
            dom.get_attr_ns(id, &ns_str, &name)
                .or_else(|| dom.get_attr(id, &name))
                .or_else(|| {
                    dom.attributes(id)
                        .into_iter()
                        .find(|(k, _)| k.rsplit(':').next() == Some(name.as_str()))
                        .map(|(_, v)| v)
                })
        });
        Ok(found.map_or(JsValue::null(), |v| js_text(&v)))
    }),
    ("setAttributeNS", 3, |this, args, cx| {
        let id = node_of(this)?;
        let ns = arg(args, 0);
        let ns_str = if ns.is_null_or_undefined() {
            String::new()
        } else {
            text_of(&ns, cx)?
        };
        let qname = arg_text(args, 1, cx)?;
        let value = arg_text(args, 2, cx)?;
        if ns_str.is_empty() {
            if qname.bytes().any(|b| b.is_ascii_uppercase()) {
                with_dom(cx, |dom| dom.set_attr_ns(id, "", &qname, &value));
            } else {
                with_dom(cx, |dom| dom.set_attr(id, &qname, &value));
            }
        } else {
            let local = qname.rsplit(':').next().unwrap_or(&qname);
            with_dom(cx, |dom| dom.set_attr_ns(id, &ns_str, local, &value));
        }
        Ok(JsValue::undefined())
    }),
    ("removeAttributeNS", 2, |this, args, cx| {
        let id = node_of(this)?;
        let ns = arg(args, 0);
        let ns_str = if ns.is_null_or_undefined() {
            String::new()
        } else {
            text_of(&ns, cx)?
        };
        let name = arg_text(args, 1, cx)?;
        if !ns_str.is_empty() {
            with_dom(cx, |dom| dom.remove_attr_ns(id, &ns_str, &name));
            return Ok(JsValue::undefined());
        }
        with_dom(cx, |dom| dom.remove_attr_ns(id, "", &name));
        let qualified = read_dom(cx, |dom| {
            dom.attributes(id)
                .into_iter()
                .find(|(k, _)| *k == name || k.rsplit(':').next() == Some(name.as_str()))
                .map(|(k, _)| k)
        });
        let name = qualified.unwrap_or(name);
        with_dom(cx, |dom| dom.remove_attr(id, &name));
        Ok(JsValue::undefined())
    }),
    ("hasAttributeNS", 2, |this, args, cx| {
        let id = node_of(this)?;
        let ns = arg(args, 0);
        let ns_str = if ns.is_null_or_undefined() {
            String::new()
        } else {
            text_of(&ns, cx)?
        };
        let name = arg_text(args, 1, cx)?;
        Ok(read_dom(cx, |dom| {
            dom.get_attr_ns(id, &ns_str, &name).is_some()
                || dom.get_attr(id, &name).is_some()
                || dom
                    .attributes(id)
                    .iter()
                    .any(|(k, _)| k.rsplit(':').next() == Some(name.as_str()))
        })
        .into())
    }),
];

// ─── Shadow roots ───────────────────────────────────────────────────────────────────────────

/// The member `key` of `attachShadow`'s options as the enum `parse` reads, `default` when it
/// is absent (`None`: required).
fn shadow_option<T>(
    options: &JsValue,
    key: &str,
    parse: fn(&str) -> Option<T>,
    default: Option<T>,
    context: &mut Context,
) -> JsResult<T> {
    let given = get(options, key, context)?;
    if given.is_undefined() {
        return default.ok_or_else(|| {
            type_error(format!(
                "Failed to execute 'attachShadow' on 'Element': Failed to read the '{key}' property from 'ShadowRootInit': Required member is undefined."
            ))
        });
    }
    let name = text_of(&given, context)?;
    parse(&name).ok_or_else(|| {
        type_error(format!(
            "Failed to execute 'attachShadow' on 'Element': Failed to read the '{key}' property from 'ShadowRootInit': The provided value '{name}' is not a valid enum value."
        ))
    })
}

/// `element.attachShadow({ mode })`: a fragment of its own the element hosts, outside its
/// children.
pub fn attach_shadow(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let host = node_of(this)?;
    let options = arg(args, 0);
    let mode = shadow_option(&options, "mode", ShadowMode::parse, None, context)?;
    let assignment = shadow_option(
        &options,
        "slotAssignment",
        SlotAssignment::parse,
        Some(SlotAssignment::Named),
        context,
    )?;
    if !read_dom(context, |dom| dom.can_host_shadow(host)) {
        return Err(super::dom_error(
            context,
            "Failed to execute 'attachShadow' on 'Element': This element does not support attachShadow",
            "NotSupportedError",
        ));
    }
    let delegates_focus = get(&options, "delegatesFocus", context)?.to_boolean();
    let root = with_dom(context, |dom| {
        dom.attach_shadow(host, mode, delegates_focus, assignment)
    });
    let Some(root) = root else {
        return Err(super::dom_error(
            context,
            "Failed to execute 'attachShadow' on 'Element': Shadow root cannot be created on a host which already hosts a shadow tree.",
            "NotSupportedError",
        ));
    };
    let object = wrap(context, root);
    let root_object = object.as_object().expect("a shadow root");
    // The host keeps its root alive, and the root its host.
    if let Some(host_object) = this.as_object() {
        verve::dom_events::hold(&host_object, |held| held.push(root_object.clone().into()));
        verve::dom_events::hold(&root_object, |held| held.push(host_object.clone().into()));
    }
    Ok(object)
}

const SHADOW_ROOT_METHODS: &[Method] = &[
    ("elementFromPoint", 2, |this, args, cx| {
        let root = node_of(this)?;
        element_from_point(root, args, cx)
    }),
    ("elementsFromPoint", 2, |this, args, cx| {
        let root = node_of(this)?;
        elements_from_point(root, args, cx)
    }),
];

/// Retargets a hit-tested `node` into `root`'s document and tree scope: if `node` lives inside
/// a nested `<iframe>` under `root_doc`, climbs to the enclosing `<iframe>` element inside
/// `root_doc` before applying shadow retargeting; returns `None` if `node` belongs to an
/// unrelated document.
fn retarget_into_root(dom: &crate::dom::Dom, mut node: NodeId, root: NodeId) -> Option<NodeId> {
    let root_doc = dom.node_document(root);
    let mut depth = 0usize;
    while dom.node_document(node) != root_doc {
        let node_doc = dom.node_document(node);
        let host_iframe = dom.iframe_host(node_doc)?;
        if host_iframe == node || depth >= 32 {
            return None;
        }
        node = host_iframe;
        depth += 1;
    }
    let seen = dom.retarget(node, Some(root));
    (dom.root_of(seen) == root).then_some(seen)
}

/// `DocumentOrShadowRoot.elementFromPoint(x, y)`: translates local frame coordinates into layout
/// space and retargets hit results against `root` so a document or outer shadow tree cannot
/// pierce into an inner shadow tree or nested iframe.
pub(super) fn element_from_point(
    root: NodeId,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let x = arg(args, 0).to_number(cx)? as f32;
    let y = arg(args, 1).to_number(cx)? as f32;
    let shared = crate::layout_provider::fresh(cx);
    let state = shared.borrow();
    let (ox, oy) = super::frames::frame_viewport_origin(&state, state.dom.node_document(root));
    let hit = crate::hit_test(&state, x + ox, y + oy);
    let found = hit
        .first()
        .copied()
        .and_then(|node| retarget_into_root(&state.dom, node, root));
    drop(state);
    Ok(wrap_opt(cx, found))
}

/// `DocumentOrShadowRoot.elementsFromPoint(x, y)`: translates local frame coordinates, retargets
/// and deduplicates hit elements in `root`'s tree scope.
pub(super) fn elements_from_point(
    root: NodeId,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let x = arg(args, 0).to_number(cx)? as f32;
    let y = arg(args, 1).to_number(cx)? as f32;
    let shared = crate::layout_provider::fresh(cx);
    let (is_shadow, doc_el, hit, hook, gx, gy) = {
        let state = shared.borrow();
        let is_shadow = state.dom.is_shadow_root(root);
        let doc_el = (!is_shadow)
            .then(|| state.dom.document_element(root))
            .flatten();
        let (ox, oy) = super::frames::frame_viewport_origin(&state, state.dom.node_document(root));
        let (gx, gy) = (x + ox, y + oy);
        (
            is_shadow,
            doc_el,
            crate::hit_test(&state, gx, gy),
            state.box_query_hook.clone(),
            gx,
            gy,
        )
    };
    let mut found: Vec<NodeId> = Vec::new();
    for (at, node) in hit.into_iter().enumerate() {
        let include = if at == 0 {
            true
        } else if Some(node) == doc_el {
            false
        } else {
            let rect = if let Some(hook) = &hook {
                match hook(crate::BoxQuery::Rect(node)) {
                    crate::BoxAnswer::Rect(rect) => rect,
                    _ => None,
                }
            } else {
                shared.borrow().rects.get(&node).copied()
            };
            rect.is_some_and(|rect| rect.contains(gx, gy))
        };
        if !include {
            continue;
        }
        let seen = {
            let state = shared.borrow();
            retarget_into_root(&state.dom, node, root)
        };
        if let Some(seen) = seen
            && !found.contains(&seen)
        {
            found.push(seen);
        }
    }
    if !is_shadow
        && let Some(doc_el) = doc_el.filter(|r| !found.is_empty() && found.last() != Some(r))
    {
        found.push(doc_el);
    }
    let found = found.into_iter().map(|id| wrap(cx, id)).collect();
    Ok(native::array(cx, found))
}

/// `element.attachInternals()`: returns a single `ElementInternals` bound to `this` whose
/// `.shadowRoot` exposes both open and closed shadow roots hosted by the element.
pub(super) fn attach_internals(
    this: &JsValue,
    _: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let host = node_of(this)?;
    if !with_dom(cx, |dom| dom.attach_internals(host)) {
        return Err(super::dom_error(
            cx,
            "Failed to execute 'attachInternals' on 'HTMLElement': ElementInternals for the specified element was already attached.",
            "NotSupportedError",
        ));
    }
    Ok(native_instance(cx, "ElementInternals", Kind::ElementInternals, host).into())
}

fn internals_host(this: &JsValue) -> JsResult<NodeId> {
    handle_of(this, Kind::ElementInternals)
        .ok_or_else(|| type_error("Illegal invocation: not an ElementInternals"))
}

const ELEMENT_INTERNALS_ACCESSORS: &[Accessor] = &[
    (
        "shadowRoot",
        Some(|this, _, cx| {
            let host = internals_host(this)?;
            let root = read_dom(cx, |dom| dom.shadow_root(host));
            Ok(wrap_opt(cx, root))
        }),
        None,
    ),
    (
        "form",
        Some(|this, _, cx| {
            let host = internals_host(this)?;
            let form = read_dom(cx, |dom| {
                let mut at = dom.parent(host);
                while let Some(id) = at {
                    if dom.get(id).and_then(|n| n.tag()) == Some("form") {
                        return Some(id);
                    }
                    at = dom.parent(id);
                }
                None
            });
            Ok(wrap_opt(cx, form))
        }),
        None,
    ),
    (
        "labels",
        Some(|_, _, cx| Ok(native::array(cx, Vec::new()))),
        None,
    ),
    ("willValidate", Some(|_, _, _| Ok(false.into())), None),
    ("validationMessage", Some(|_, _, _| Ok(js_text(""))), None),
    (
        "validity",
        Some(|_, _, cx| {
            let obj = native::object(cx);
            for key in [
                "valueMissing",
                "typeMismatch",
                "patternMismatch",
                "tooLong",
                "tooShort",
                "rangeUnderflow",
                "rangeOverflow",
                "stepMismatch",
                "badInput",
                "customError",
            ] {
                set(&obj, key, false, cx)?;
            }
            set(&obj, "valid", true, cx)?;
            Ok(obj.into())
        }),
        None,
    ),
];

const ELEMENT_INTERNALS_METHODS: &[Method] = &[
    ("setFormValue", 1, |_, _, _| Ok(JsValue::undefined())),
    ("setValidity", 1, |_, _, _| Ok(JsValue::undefined())),
    ("checkValidity", 0, |_, _, _| Ok(true.into())),
    ("reportValidity", 0, |_, _, _| Ok(true.into())),
];

const SHADOW_ROOT_ACCESSORS: &[Accessor] = &[
    (
        "host",
        Some(|this, _, cx| {
            let root = node_of(this)?;
            let host = read_dom(cx, |dom| dom.shadow_host(root));
            Ok(wrap_opt(cx, host))
        }),
        None,
    ),
    (
        "mode",
        Some(|this, _, cx| {
            let root = node_of(this)?;
            let mode = read_dom(cx, |dom| dom.shadow(root).map(|s| s.mode.as_str()));
            Ok(mode.map_or(JsValue::null(), js_text))
        }),
        None,
    ),
    (
        "delegatesFocus",
        Some(|this, _, cx| {
            let root = node_of(this)?;
            Ok(read_dom(cx, |dom| {
                dom.shadow(root).is_some_and(|s| s.delegates_focus)
            })
            .into())
        }),
        None,
    ),
    (
        "slotAssignment",
        Some(|this, _, cx| {
            let root = node_of(this)?;
            let slot = read_dom(cx, |dom| dom.shadow(root).map(|s| s.assignment));
            Ok(js_text(slot.unwrap_or(SlotAssignment::Named).as_str()))
        }),
        None,
    ),
    (
        "innerHTML",
        Some(|this, _, cx| {
            let root = node_of(this)?;
            Ok(js_text(&read_dom(cx, |dom| crate::html::inner(dom, root))))
        }),
        Some(|this, args, cx| {
            let root = node_of(this)?;
            let markup = arg_text(args, 0, cx)?;
            with_dom(cx, |dom| {
                dom.empty(root);
                crate::html::parse_into(dom, root, &markup);
            });
            Ok(JsValue::undefined())
        }),
    ),
    (
        "activeElement",
        Some(|this, _, cx| {
            let root = node_of(this)?;
            let focused = read_dom(cx, |dom| {
                dom.focused
                    .filter(|f| dom.shadow_including_contains(root, *f))
                    .map(|f| dom.retarget(f, Some(root)))
            });
            Ok(wrap_opt(cx, focused))
        }),
        None,
    ),
    ("styleSheets", Some(super::cssom::style_sheets), None),
    (
        "adoptedStyleSheets",
        Some(super::cssom::adopted_sheets),
        Some(super::cssom::set_adopted_sheets),
    ),
];

// ─── The CSS namespace ─────────────────────────────────────────────────────────────────────

const CSS_FUNCTIONS: &[Method] = &[
    // CSS.escape, as the CSSOM writes it.
    ("escape", 1, |_, args, cx| {
        let value = arg_text(args, 0, cx)?;
        let mut out = String::new();
        let chars: Vec<char> = value.chars().collect();
        for (i, &c) in chars.iter().enumerate() {
            let code = c as u32;
            if code == 0 {
                out.push('\u{FFFD}');
            } else if (0x1..=0x1f).contains(&code)
                || code == 0x7f
                || (i == 0 && c.is_ascii_digit())
                || (i == 1 && c.is_ascii_digit() && chars[0] == '-')
            {
                out.push_str(&format!("\\{code:x} "));
            } else if i == 0 && c == '-' && chars.len() == 1 {
                out.push_str("\\-");
            } else if code >= 0x80 || c == '-' || c == '_' || c.is_ascii_alphanumeric() {
                out.push(c);
            } else {
                out.push('\\');
                out.push(c);
            }
        }
        Ok(js_text(&out))
    }),
    ("supports", 2, |_, args, cx| {
        if args.len() >= 2 && !args[1].is_undefined() {
            let prop = arg_text(args, 0, cx)?;
            let val = arg_text(args, 1, cx)?;
            return Ok(crate::css::supports::declaration_supported(&prop, &val).into());
        }
        let condition = arg_text(args, 0, cx)?;
        let trimmed = condition.trim();
        let supported = if trimmed.starts_with('(')
            || trimmed.to_ascii_lowercase().starts_with("not")
            || trimmed.to_ascii_lowercase().starts_with("selector(")
        {
            crate::css::supports::evaluate(trimmed)
        } else {
            // `CSS.supports("display: grid")` (single argument without outer parens).
            crate::css::supports::evaluate(&format!("({trimmed})"))
        };
        Ok(supported.into())
    }),
    ("registerProperty", 1, |_, args, cx| {
        let Some(def) = args.first().and_then(JsValue::as_object) else {
            return Ok(JsValue::undefined());
        };
        let def_val: JsValue = def.into();
        let name = get(&def_val, "name", cx)?
            .as_string()
            .map(|s| s.to_std_string_escaped())
            .unwrap_or_default();
        if !name.starts_with("--") || name.len() <= 2 {
            return Ok(JsValue::undefined());
        }
        let syntax = get(&def_val, "syntax", cx)?
            .as_string()
            .map(|s| s.to_std_string_escaped())
            .unwrap_or_else(|| "*".to_owned());
        let inherits = get(&def_val, "inherits", cx)?.to_boolean();
        let initial = get(&def_val, "initialValue", cx)?;
        let initial_decl = if !initial.is_undefined() && !initial.is_null() {
            let val = initial.to_string(cx)?.to_std_string_escaped();
            format!("initial-value: {val};")
        } else {
            String::new()
        };
        let css = format!(
            "@property {name} {{ syntax: \"{}\"; inherits: {}; {initial_decl} }}",
            syntax.replace('"', "\\\""),
            if inherits { "true" } else { "false" }
        );
        let shared_state = shared(cx);
        let mut state = shared_state.borrow_mut();
        state.put_sheet(
            crate::state::SheetOwner::Embedder(format!("__verve_property_{name}")),
            &css,
        );
        Ok(JsValue::undefined())
    }),
];

// ─── Geometry ───────────────────────────────────────────────────────────────────────────────

// ─── Media, animations, drag and drop ───────────────────────────────────────────────────────

/// A `TimeRanges` object backed by normalized `(start, end)` intervals in seconds.
pub fn time_ranges(context: &mut Context, intervals: &[(f64, f64)]) -> JsResult<JsValue> {
    let ranges = native::object(context);
    let mut flat = Vec::with_capacity(intervals.len() * 2);
    for &(start, end) in intervals {
        flat.push(start);
        flat.push(end);
    }
    set(&ranges, "length", intervals.len() as u32, context)?;
    let start_fn = native::closure(
        context,
        "start",
        1,
        |_, args, data: &Vec<f64>, cx| range_bound(data, args, cx, false),
        flat.clone(),
    );
    let end_fn = native::closure(
        context,
        "end",
        1,
        |_, args, data: &Vec<f64>, cx| range_bound(data, args, cx, true),
        flat,
    );
    set(&ranges, "start", start_fn, context)?;
    set(&ranges, "end", end_fn, context)?;
    Ok(ranges.into())
}

fn range_bound(
    flat: &[f64],
    args: &[JsValue],
    cx: &mut Context,
    is_end: bool,
) -> JsResult<JsValue> {
    let raw = native::arg(args, 0).to_number(cx)?;
    if !raw.is_finite() || raw < 0. {
        return Err(super::dom_error(
            cx,
            "The index provided is out of range.",
            "IndexSizeError",
        ));
    }
    let idx = raw.trunc() as usize;
    let slot = idx
        .checked_mul(2)
        .and_then(|base| base.checked_add(usize::from(is_end)));
    let Some(&value) = slot.and_then(|pos| flat.get(pos)) else {
        return Err(super::dom_error(
            cx,
            "The index provided is out of range.",
            "IndexSizeError",
        ));
    };
    Ok(value.into())
}

// ─── Element constructors ───────────────────────────────────────────────────────────────────

/// A constructor that makes an element of `tag`, whose prototype is its class's: `Image` is
/// `HTMLImageElement`'s, as in a browser.
fn element_constructor(
    context: &mut Context,
    name: &str,
    class: &str,
    make: boa_engine::native_function::NativeFunctionPointer,
) -> JsResult<()> {
    let prototype = crate::state::class_prototype(context, class);
    let realm = context.realm().clone();
    let constructor: JsObject =
        FunctionObjectBuilder::new(&realm, NativeFunction::from_fn_ptr(make))
            .name(JsString::from(name))
            .length(0)
            .constructor(true)
            .build_in(context.heap_mut())
            .into();
    constructor.define_property_or_throw(
        js_string!("prototype"),
        PropertyDescriptor::builder()
            .value(prototype)
            .writable(false)
            .enumerable(false)
            .configurable(false),
        context,
    )?;
    context.register_global_property(
        JsString::from(name),
        constructor,
        Attribute::WRITABLE | Attribute::CONFIGURABLE,
    )?;
    Ok(())
}

fn made_element(context: &mut Context, tag: &str) -> (NodeId, JsValue) {
    let id = with_dom(context, |dom| dom.create_element(tag));
    (id, wrap(context, id))
}

fn construct_image(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (id, object) = made_element(context, "img");
    for (index, name) in [(0, "width"), (1, "height")] {
        let size = arg(args, index);
        if !size.is_undefined() {
            let size = size.to_number(context)?;
            with_dom(context, |dom| dom.set_attr(id, name, &size.to_string()));
        }
    }
    Ok(object)
}

fn construct_audio(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (id, object) = made_element(context, "audio");
    if let Some(src) = opt_string(args, 0, context)? {
        with_dom(context, |dom| dom.set_attr(id, "src", &src));
    }
    Ok(object)
}

fn construct_option(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let (id, object) = made_element(context, "option");
    let label = opt_string(args, 0, context)?.unwrap_or_default();
    let value = opt_string(args, 1, context)?;
    let selected = arg(args, 3).to_boolean() || arg(args, 2).to_boolean();
    with_dom(context, |dom| {
        dom.set_text(id, &label);
        if let Some(value) = &value {
            dom.set_attr(id, "value", value);
        }
        if selected {
            dom.set_attr(id, "selected", "");
        }
    });
    Ok(object)
}

// ─── Installing ─────────────────────────────────────────────────────────────────────────────

pub fn install(context: &mut Context) -> JsResult<()> {
    install_nodes_and_registry(context)?;
    install_cssom(context)?;
    super::range::install(context)?;
    crate::canvas::install(context)?;
    super::data_transfer::install(context)?;
    super::clipboard::install(context)?;
    install_geometry(context)?;
    element_constructor(context, "Image", "HTMLImageElement", construct_image)?;
    element_constructor(context, "Audio", "HTMLAudioElement", construct_audio)?;
    element_constructor(context, "Option", "HTMLOptionElement", construct_option)?;
    Ok(())
}

fn install_nodes_and_registry(context: &mut Context) -> JsResult<()> {
    let element = crate::state::class_prototype(context, "Element");
    super::extend_prototype(context, &element, ATTRIBUTE_METHODS, &[])?;
    simple_class(
        context,
        "Attr",
        illegal_constructor,
        Some("Node"),
        &[],
        &[],
        true,
    )?;
    let map = simple_class(
        context,
        "NamedNodeMap",
        illegal_constructor,
        None,
        NAMED_NODE_MAP_METHODS,
        NAMED_NODE_MAP_ACCESSORS,
        true,
    )?;
    let array_prototype = context.intrinsics().constructors().array().prototype();
    map.set_prototype_in(Some(array_prototype), context.heap_mut());
    simple_class(
        context,
        "ShadowRoot",
        illegal_constructor,
        Some("DocumentFragment"),
        SHADOW_ROOT_METHODS,
        SHADOW_ROOT_ACCESSORS,
        true,
    )?;
    simple_class(
        context,
        "ElementInternals",
        illegal_constructor,
        None,
        ELEMENT_INTERNALS_METHODS,
        ELEMENT_INTERNALS_ACCESSORS,
        true,
    )?;
    simple_class(
        context,
        "CustomElementRegistry",
        illegal_constructor,
        None,
        super::custom::METHODS,
        &[],
        true,
    )?;
    super::fonts::install(context)?;
    let registry = native_instance(
        context,
        "CustomElementRegistry",
        Kind::CustomRegistry,
        verve::current_world(context),
    );
    context.register_global_property(js_string!("customElements"), registry, Attribute::all())?;
    Ok(())
}

fn install_cssom(context: &mut Context) -> JsResult<()> {
    super::cssom::install(context)?;
    let css = native::object(context);
    for (name, length, f) in CSS_FUNCTIONS {
        let made = function(context, name, *length, *f);
        set(&css, name, made, context)?;
    }
    context.register_global_property(js_string!("CSS"), css, Attribute::all())?;
    Ok(())
}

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
    object::FunctionObjectBuilder,
    object::builtins::JsProxyBuilder,
    property::{Attribute, PropertyDescriptor, PropertyKey},
};
use verve::native::{
    self, arg, arg_text, function, get, hidden, illegal_constructor, js_text, list_of, text_of,
    type_error,
};

use super::node::{read_dom, with_dom, wrap, wrap_opt};
use super::{
    Accessor, Kind, Method, handle_instance, handle_of, native_instance, node_of, opt_string, set,
};
use crate::dom::{NodeId, ShadowMode, SlotAssignment};
use crate::state::shared;

mod dom_geometry;
use dom_geometry::install_geometry;
pub(in crate::bind) use dom_geometry::simple_class;
pub(crate) use dom_geometry::{Matrix, from_2d, make_matrix, matrix_of};
pub use dom_geometry::{identity_matrix, make_rect, new_point};

// ─── Attributes ─────────────────────────────────────────────────────────────────────────────

pub use super::attr::attr_object;

/// `element.attributes`: a live `[SameObject]` `NamedNodeMap` proxy over the element's attributes,
/// supporting indexed access (`attributes[0]`), `length`, named lookup (`attributes.href`), and
/// iteration while reflecting mutations immediately (e.g. `removeAttributeNode` loops).
pub fn attributes(this: &JsValue, context: &mut Context) -> JsResult<JsValue> {
    let id = node_of(this)?;
    super::live::same_object(this, "__attributes", context, |cx| {
        let target = native_instance(cx, "NamedNodeMap", Kind::Plain, id);
        hidden(&target, js_string!("__owner"), wrap(cx, id), cx)?;
        let proxy = JsProxyBuilder::new(target)
            .get(attr_map_get)
            .has(attr_map_has)
            .own_keys(attr_map_own_keys)
            .get_own_property_descriptor(attr_map_get_own_descriptor)
            .build(cx)?;
        Ok(JsObject::from(proxy).into())
    })
}

fn attr_map_id(target: &JsValue) -> NodeId {
    handle_of(target, Kind::Plain).unwrap_or_default()
}

fn attr_map_index(key: &PropertyKey) -> Option<usize> {
    match key {
        PropertyKey::Index(i) => Some(i.get() as usize),
        _ => None,
    }
}

fn attr_map_get(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let target_val = arg(args, 0);
    let target = target_val.as_object().expect("a proxy's target");
    let key = arg(args, 1).to_property_key(cx)?;
    let id = attr_map_id(&target_val);
    if let Some(at) = attr_map_index(&key) {
        let pairs = read_dom(cx, |dom| dom.attributes(id));
        let Some((name, value)) = pairs.get(at) else {
            return Ok(JsValue::undefined());
        };
        let owner = wrap(cx, id);
        return attr_object(cx, &owner, name, value, &JsValue::undefined());
    }
    if key == PropertyKey::from(js_string!("length")) {
        let len = read_dom(cx, |dom| dom.attributes(id).len());
        return Ok(len.into());
    }
    let found = target.get(key.clone(), cx)?;
    if !found.is_undefined() {
        return Ok(found);
    }
    if let PropertyKey::String(name) = &key {
        let name_str = name.to_std_string_escaped();
        let pairs = read_dom(cx, |dom| dom.attributes(id));
        if let Some((attr_name, value)) = pairs
            .iter()
            .find(|(n, _)| n == &name_str || n.eq_ignore_ascii_case(&name_str))
        {
            let owner = wrap(cx, id);
            return attr_object(cx, &owner, attr_name, value, &JsValue::undefined());
        }
    }
    Ok(JsValue::undefined())
}

fn attr_map_has(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let target_val = arg(args, 0);
    let target = target_val.as_object().expect("a proxy's target");
    let key = arg(args, 1).to_property_key(cx)?;
    let id = attr_map_id(&target_val);
    if let Some(at) = attr_map_index(&key) {
        let len = read_dom(cx, |dom| dom.attributes(id).len());
        return Ok((at < len).into());
    }
    if key == PropertyKey::from(js_string!("length")) || target.has_property(key.clone(), cx)? {
        return Ok(true.into());
    }
    if let PropertyKey::String(name) = &key {
        let name_str = name.to_std_string_escaped();
        let has = read_dom(cx, |dom| {
            dom.attributes(id)
                .iter()
                .any(|(n, _)| n == &name_str || n.eq_ignore_ascii_case(&name_str))
        });
        return Ok(has.into());
    }
    Ok(false.into())
}

fn attr_map_own_keys(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let id = attr_map_id(&arg(args, 0));
    let len = read_dom(cx, |dom| dom.attributes(id).len());
    let keys: Vec<JsValue> = (0..len).map(|i| js_text(&i.to_string())).collect();
    Ok(native::array(cx, keys))
}

fn attr_map_get_own_descriptor(
    _: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let target_val = arg(args, 0);
    let key = arg(args, 1).to_property_key(cx)?;
    let Some(at) = attr_map_index(&key) else {
        return Ok(JsValue::undefined());
    };
    let id = attr_map_id(&target_val);
    let pairs = read_dom(cx, |dom| dom.attributes(id));
    let Some((name, value)) = pairs.get(at) else {
        return Ok(JsValue::undefined());
    };
    let owner = wrap(cx, id);
    let attr = attr_object(cx, &owner, name, value, &JsValue::undefined())?;
    let descriptor = native::object(cx);
    set(&descriptor, "value", attr, cx)?;
    set(&descriptor, "writable", false, cx)?;
    set(&descriptor, "enumerable", true, cx)?;
    set(&descriptor, "configurable", true, cx)?;
    Ok(descriptor.into())
}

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
        let name = arg_text(args, 1, cx)?;
        let found = read_dom(cx, |dom| {
            dom.get_attr(id, &name).or_else(|| {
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
        let name = arg_text(args, 1, cx)?;
        let value = arg_text(args, 2, cx)?;
        with_dom(cx, |dom| dom.set_attr(id, &name, &value));
        Ok(JsValue::undefined())
    }),
    ("removeAttributeNS", 2, |this, args, cx| {
        let id = node_of(this)?;
        let name = arg_text(args, 1, cx)?;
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
        let name = arg_text(args, 1, cx)?;
        Ok(read_dom(cx, |dom| {
            dom.get_attr(id, &name).is_some()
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
        verve::dom_events::hold(&host_object, |held| held.push(root_object.clone()));
        verve::dom_events::hold(&root_object, |held| held.push(host_object.clone()));
    }
    Ok(object)
}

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
    (
        "adoptedStyleSheets",
        Some(|this, _, cx| adopted_sheets(node_of(this)?, cx)),
        Some(|this, args, cx| set_adopted_sheets(node_of(this)?, "ShadowRoot", &arg(args, 0), cx)),
    ),
];

// ─── The CSSOM ──────────────────────────────────────────────────────────────────────────────

fn rule_object(context: &mut Context, rule: &str, sheet: &JsValue) -> JsResult<JsValue> {
    let object = native::object(context);
    set(&object, "cssText", js_text(rule), context)?;
    if let Some(brace) = rule.find('{') {
        let selector = rule[..brace].trim();
        set(&object, "selectorText", js_text(selector), context)?;
        let body = rule[brace + 1..].trim_end().trim_end_matches('}').trim();
        let style = native::object(context);
        set(&style, "cssText", js_text(body), context)?;
        for declaration in crate::css::declarations(body) {
            let value = js_text(&declaration.value);
            set(&style, &declaration.name, value.clone(), context)?;
            let camel = crate::dom::camel_name(&declaration.name);
            set(&style, &camel, value, context)?;
        }
        let get_value = function(context, "getPropertyValue", 1, |this, args, cx| {
            let name = arg_text(args, 0, cx)?;
            let value = get(this, &name, cx)?;
            Ok(if value.is_undefined() {
                js_text("")
            } else {
                value
            })
        });
        set(&style, "getPropertyValue", get_value, context)?;
        set(&object, "style", style, context)?;
        let kind = if selector.starts_with("@media") {
            4
        } else if selector.starts_with('@') {
            0
        } else {
            1
        };
        set(&object, "type", kind, context)?;
        if kind == 4 {
            set(
                &object,
                "conditionText",
                js_text(selector.trim_start_matches("@media").trim()),
                context,
            )?;
        }
    } else {
        set(
            &object,
            "type",
            if rule.starts_with("@import") { 3 } else { 0 },
            context,
        )?;
    }
    set(&object, "parentStyleSheet", sheet.clone(), context)?;
    Ok(object.into())
}

/// The element's rules, changed by `f`, written back as its text.
fn change_element_rules(context: &mut Context, id: NodeId, f: impl FnOnce(&mut Vec<String>)) {
    with_dom(context, |dom| {
        let mut rules = crate::css::split_rules(&dom.text_content(id));
        f(&mut rules);
        dom.set_text(id, &rules.join("\n"));
    });
}

fn sheet_rules(this: &JsValue, context: &mut Context) -> JsResult<Vec<String>> {
    if let Some(id) = handle_of(this, Kind::Sheet) {
        return Ok(crate::css::split_rules(&read_dom(context, |dom| {
            dom.text_content(id)
        })));
    }
    if let Some(id) = handle_of(this, Kind::Constructed) {
        let rules = shared(context)
            .borrow()
            .constructed_sheets
            .get(&id)
            .cloned()
            .unwrap_or_default();
        return Ok(rules
            .iter()
            .flat_map(|r| crate::css::split_rules(r))
            .collect());
    }
    Err(type_error("Illegal invocation: not a CSSStyleSheet"))
}

/// Changes a sheet's rules: a `<style>`'s text, or a made sheet's list.
fn change_rules(
    this: &JsValue,
    context: &mut Context,
    f: impl FnOnce(&mut Vec<String>),
) -> JsResult<()> {
    if let Some(id) = handle_of(this, Kind::Sheet) {
        change_element_rules(context, id, f);
        return Ok(());
    }
    if let Some(id) = handle_of(this, Kind::Constructed) {
        let state = shared(context);
        let mut state = state.borrow_mut();
        if let Some(rules) = state.constructed_sheets.get_mut(&id) {
            let mut split: Vec<String> = rules
                .iter()
                .flat_map(|r| crate::css::split_rules(r))
                .collect();
            f(&mut split);
            *rules = split;
        }
        state.sheets_changed();
        return Ok(());
    }
    Err(type_error("Illegal invocation: not a CSSStyleSheet"))
}

const SHEET_ACCESSORS: &[Accessor] = &[
    (
        "cssRules",
        Some(|this, _, cx| {
            let rules = sheet_rules(this, cx)?;
            let mut out = Vec::new();
            for rule in rules {
                out.push(rule_object(cx, &rule, this)?);
            }
            Ok(native::array(cx, out))
        }),
        None,
    ),
    (
        "rules",
        Some(|this, _, cx| {
            let rules = sheet_rules(this, cx)?;
            let mut out = Vec::new();
            for rule in rules {
                out.push(rule_object(cx, &rule, this)?);
            }
            Ok(native::array(cx, out))
        }),
        None,
    ),
    (
        "ownerNode",
        Some(|this, _, cx| {
            let id = handle_of(this, Kind::Sheet);
            Ok(wrap_opt(cx, id))
        }),
        None,
    ),
    ("href", Some(|_, _, _| Ok(JsValue::null())), None),
    ("type", Some(|_, _, _| Ok(js_text("text/css"))), None),
    ("title", Some(|_, _, _| Ok(JsValue::null())), None),
    (
        "parentStyleSheet",
        Some(|_, _, _| Ok(JsValue::null())),
        None,
    ),
    ("ownerRule", Some(|_, _, _| Ok(JsValue::null())), None),
    (
        "disabled",
        Some(|_, _, _| Ok(false.into())),
        Some(|_, _, _| Ok(JsValue::undefined())),
    ),
    (
        "media",
        Some(|_, _, cx| {
            let media = native::array(cx, Vec::new());
            if let Some(object) = media.as_object() {
                set(&object, "mediaText", js_text(""), cx)?;
            }
            Ok(media)
        }),
        None,
    ),
];

const SHEET_METHODS: &[Method] = &[
    ("insertRule", 2, |this, args, cx| {
        let rule = arg_text(args, 0, cx)?;
        let at = match arg(args, 1) {
            i if i.is_undefined() => 0,
            i => i.to_number(cx)? as usize,
        };
        let mut placed = 0;
        change_rules(this, cx, |rules| {
            placed = at.min(rules.len());
            rules.insert(placed, rule);
        })?;
        Ok(placed.into())
    }),
    ("deleteRule", 1, |this, args, cx| {
        let at = arg(args, 0).to_number(cx)? as usize;
        change_rules(this, cx, |rules| {
            if at < rules.len() {
                rules.remove(at);
            }
        })?;
        Ok(JsValue::undefined())
    }),
    ("addRule", 2, |this, args, cx| {
        let selector = arg_text(args, 0, cx)?;
        let body = arg_text(args, 1, cx)?;
        change_rules(this, cx, |rules| {
            rules.push(format!("{selector} {{ {body} }}"))
        })?;
        Ok((-1).into())
    }),
    ("removeRule", 1, |this, args, cx| {
        super::call_method(this, "deleteRule", args, cx)
    }),
    ("replaceSync", 1, |this, args, cx| {
        let css = arg_text(args, 0, cx)?;
        change_rules(this, cx, |rules| *rules = crate::css::split_rules(&css))?;
        Ok(JsValue::undefined())
    }),
    ("replace", 1, |this, args, cx| {
        let css = arg_text(args, 0, cx)?;
        change_rules(this, cx, |rules| *rules = crate::css::split_rules(&css))?;
        native::settled(Ok(this.clone()), cx)
    }),
];

/// The sheet of a `<style>` element: the same object each time it is asked for.
fn element_sheet(context: &mut Context, id: NodeId) -> JsResult<JsValue> {
    let element = wrap(context, id);
    let Some(element_object) = element.as_object() else {
        return Ok(JsValue::null());
    };
    let key = js_string!("__sheet");
    let known = element_object.get(key.clone(), context)?;
    if known.is_object() {
        return Ok(known);
    }
    let sheet = native_instance(context, "CSSStyleSheet", Kind::Sheet, id);
    hidden(&element_object, key, sheet.clone(), context)?;
    Ok(sheet.into())
}

pub const STYLE_ELEMENT_ACCESSORS: &[Accessor] = &[(
    "sheet",
    Some(|this, _, cx| {
        let id = node_of(this)?;
        // Only a `<style>` in a document has a sheet.
        if !read_dom(cx, |dom| dom.document_of(id).is_some()) {
            return Ok(JsValue::null());
        }
        element_sheet(cx, id)
    }),
    None,
)];

/// `document.styleSheets`: every `<style>` in the document's, in order.
pub fn style_sheets(context: &mut Context) -> JsResult<JsValue> {
    let ids: Vec<NodeId> = read_dom(context, |dom| {
        dom.style_sheets().into_iter().map(|(id, _)| id).collect()
    });
    let mut out = Vec::new();
    for id in ids {
        out.push(element_sheet(context, id)?);
    }
    let list = native::array(context, out);
    if let Some(object) = list.as_object() {
        let item = function(context, "item", 1, |this, args, cx| {
            let at = arg(args, 0).to_number(cx)? as u32;
            match this.as_object() {
                Some(list) => list.get(at, cx),
                None => Ok(JsValue::null()),
            }
        });
        hidden(&object, js_string!("item"), item, context)?;
    }
    Ok(list)
}

/// `adoptedStyleSheets` of the tree rooted at `tree` (a document or a shadow root).
pub fn adopted_sheets(tree: NodeId, context: &mut Context) -> JsResult<JsValue> {
    let sheets: Vec<JsValue> = shared(context)
        .borrow()
        .adopted
        .get(&tree)
        .map(|list| list.iter().map(|(_, s)| s.clone().into()).collect())
        .unwrap_or_default();
    Ok(native::array(context, sheets))
}

/// Sets the `adoptedStyleSheets` of the tree rooted at `tree`; `owner` names its class in the
/// error.
pub fn set_adopted_sheets(
    tree: NodeId,
    owner: &str,
    given: &JsValue,
    context: &mut Context,
) -> JsResult<JsValue> {
    let mut adopted = Vec::new();
    for sheet in list_of(given, context)? {
        match (handle_of(&sheet, Kind::Constructed), sheet.as_object()) {
            (Some(id), Some(object)) => adopted.push((id, object)),
            _ => {
                return Err(type_error(format!(
                    "Failed to set the 'adoptedStyleSheets' property on '{owner}': Failed to convert value to 'CSSStyleSheet'."
                )));
            }
        }
    }
    let state = shared(context);
    let mut state = state.borrow_mut();
    state.adopted.insert(tree, adopted);
    state.sheets_changed();
    Ok(JsValue::undefined())
}

fn construct_sheet(
    new_target: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let id = state.id();
        state.constructed_sheets.insert(id, Vec::new());
        id
    };
    Ok(handle_instance(new_target, Kind::Constructed, id, context)?.into())
}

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
    let constructor: JsObject =
        FunctionObjectBuilder::new(context.realm(), NativeFunction::from_fn_ptr(make))
            .name(JsString::from(name))
            .length(0)
            .constructor(true)
            .build()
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
        &[],
        true,
    )?;
    let array_prototype = context.intrinsics().constructors().array().prototype();
    map.set_prototype(Some(array_prototype));
    simple_class(
        context,
        "ShadowRoot",
        illegal_constructor,
        Some("DocumentFragment"),
        &[],
        SHADOW_ROOT_ACCESSORS,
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
    let registry = native_instance(context, "CustomElementRegistry", Kind::Plain, 0);
    context.register_global_property(js_string!("customElements"), registry, Attribute::all())?;
    Ok(())
}

fn install_cssom(context: &mut Context) -> JsResult<()> {
    simple_class(
        context,
        "StyleSheet",
        illegal_constructor,
        None,
        &[],
        &[],
        true,
    )?;
    simple_class(
        context,
        "CSSStyleSheet",
        construct_sheet,
        Some("StyleSheet"),
        SHEET_METHODS,
        SHEET_ACCESSORS,
        true,
    )?;
    for name in [
        "CSSRule",
        "CSSStyleRule",
        "CSSMediaRule",
        "StyleSheetList",
        "CSSRuleList",
        "MediaList",
    ] {
        simple_class(context, name, illegal_constructor, None, &[], &[], true)?;
    }
    let css = native::object(context);
    for (name, length, f) in CSS_FUNCTIONS {
        let made = function(context, name, *length, *f);
        set(&css, name, made, context)?;
    }
    context.register_global_property(js_string!("CSS"), css, Attribute::all())?;
    Ok(())
}

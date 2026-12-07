//! An element's `classList`: a `DOMTokenList` over the node's classes.

use boa_engine::{Context, JsObject, JsResult, JsValue, object::builtins::JsProxyBuilder};
use verve::native::{arg, arg_text, js_text, text_of, type_error};

use crate::bind::node::{read_dom, with_dom};
use crate::bind::{Accessor, Kind, Method, call_method, dom_error, handle_of, native_instance};
use crate::dom::NodeId;

fn class_args(args: &[JsValue], context: &mut Context) -> JsResult<Vec<String>> {
    let mut out = Vec::new();
    for value in args {
        let class = text_of(value, context)?;
        if class.is_empty() {
            return Err(dom_error(
                context,
                "Failed to execute 'add' on 'DOMTokenList': The token provided must not be empty.",
                "SyntaxError",
            ));
        }
        if class.contains(char::is_whitespace) {
            return Err(dom_error(
                context,
                &format!(
                    "Failed to execute 'add' on 'DOMTokenList': The token provided ('{class}') contains HTML space characters, which are not valid in tokens."
                ),
                "InvalidCharacterError",
            ));
        }
        out.push(class);
    }
    Ok(out)
}

fn list_target(this: &JsValue) -> JsResult<(NodeId, Kind)> {
    if let Some(id) = handle_of(this, Kind::ClassList) {
        return Ok((id, Kind::ClassList));
    }
    if let Some(id) = handle_of(this, Kind::SandboxList) {
        return Ok((id, Kind::SandboxList));
    }
    Err(type_error("Illegal invocation: not a DOMTokenList"))
}

fn attr_tokens(dom: &crate::dom::Dom, id: NodeId, attr: &str) -> Vec<String> {
    let Some(raw) = dom.get_attr(id, attr) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for token in raw.split_ascii_whitespace() {
        if !out.iter().any(|existing: &String| existing == token) {
            out.push(token.to_owned());
        }
    }
    out
}

fn read_tokens(dom: &crate::dom::Dom, id: NodeId, kind: Kind) -> Vec<String> {
    match kind {
        Kind::ClassList => dom
            .get(id)
            .map(|n| n.classes().iter().map(ToString::to_string).collect())
            .unwrap_or_default(),
        Kind::SandboxList => attr_tokens(dom, id, "sandbox"),
        _ => Vec::new(),
    }
}

fn write_tokens(
    dom: &mut crate::dom::Dom,
    id: NodeId,
    kind: Kind,
    mutate: impl FnOnce(&mut Vec<String>),
) {
    match kind {
        Kind::ClassList => dom.change_classes(id, mutate),
        Kind::SandboxList => {
            let mut list = attr_tokens(dom, id, "sandbox");
            mutate(&mut list);
            dom.set_attr(id, "sandbox", &list.join(" "));
        }
        _ => {}
    }
}

fn attr_name(kind: Kind) -> &'static str {
    match kind {
        Kind::SandboxList => "sandbox",
        _ => "class",
    }
}

pub(super) fn list_tokens(context: &Context, this: &JsValue) -> JsResult<Vec<String>> {
    let (id, kind) = list_target(this)?;
    Ok(read_dom(context, |dom| read_tokens(dom, id, kind)))
}

pub(super) const CLASS_LIST_METHODS: &[Method] = &[
    ("add", 1, |this, args, cx| {
        let (id, kind) = list_target(this)?;
        let tokens = class_args(args, cx)?;
        with_dom(cx, |dom| {
            write_tokens(dom, id, kind, |list| {
                for token in tokens {
                    if !list.contains(&token) {
                        list.push(token);
                    }
                }
            });
        });
        Ok(JsValue::undefined())
    }),
    ("remove", 1, |this, args, cx| {
        let (id, kind) = list_target(this)?;
        let tokens = class_args(args, cx)?;
        with_dom(cx, |dom| {
            write_tokens(dom, id, kind, |list| list.retain(|c| !tokens.contains(c)));
        });
        Ok(JsValue::undefined())
    }),
    ("contains", 1, |this, args, cx| {
        let (id, kind) = list_target(this)?;
        let token = arg_text(args, 0, cx)?;
        Ok(read_dom(cx, |dom| match kind {
            Kind::ClassList => dom.get(id).is_some_and(|n| n.has_class(&token)),
            _ => read_tokens(dom, id, kind).iter().any(|t| t == &token),
        })
        .into())
    }),
    ("toggle", 2, |this, args, cx| {
        let (id, kind) = list_target(this)?;
        let token = class_args(&args[..args.len().min(1)], cx)?
            .pop()
            .unwrap_or_default();
        let force = arg(args, 1);
        let on = with_dom(cx, |dom| {
            let has = match kind {
                Kind::ClassList => dom.get(id).is_some_and(|n| n.has_class(&token)),
                _ => read_tokens(dom, id, kind).iter().any(|t| t == &token),
            };
            let on = if force.is_undefined() {
                !has
            } else {
                force.to_boolean()
            };
            // Only a change writes the attribute.
            if on && !has {
                write_tokens(dom, id, kind, |list| list.push(token.clone()));
            } else if !on && has {
                write_tokens(dom, id, kind, |list| list.retain(|c| c != &token));
            }
            on
        });
        Ok(on.into())
    }),
    ("replace", 2, |this, args, cx| {
        let (id, kind) = list_target(this)?;
        let old = arg_text(args, 0, cx)?;
        let fresh = arg_text(args, 1, cx)?;
        let replaced = with_dom(cx, |dom| {
            let has = match kind {
                Kind::ClassList => dom.get(id).is_some_and(|n| n.has_class(&old)),
                _ => read_tokens(dom, id, kind).iter().any(|t| t == &old),
            };
            if !has {
                return false;
            }
            write_tokens(dom, id, kind, |list| {
                if let Some(at) = list.iter().position(|c| *c == old) {
                    list[at] = fresh.clone();
                }
                let mut seen = std::collections::HashSet::new();
                list.retain(|c| seen.insert(c.clone()));
            });
            true
        });
        Ok(replaced.into())
    }),
    ("item", 1, |this, args, cx| {
        let (id, kind) = list_target(this)?;
        let index = arg(args, 0).to_number(cx)? as usize;
        Ok(
            read_dom(cx, |dom| read_tokens(dom, id, kind).get(index).cloned())
                .map_or(JsValue::null(), |c| js_text(&c)),
        )
    }),
    ("supports", 1, |_, _, _| Ok(true.into())),
    ("forEach", 1, |this, args, cx| {
        let (id, kind) = list_target(this)?;
        let tokens = read_dom(cx, |dom| read_tokens(dom, id, kind));
        for (index, token) in tokens.iter().enumerate() {
            verve::call(
                cx,
                &arg(args, 0),
                &arg(args, 1),
                &[js_text(token), index.into(), this.clone()],
            )?;
        }
        Ok(JsValue::undefined())
    }),
    ("toString", 0, |this, _, cx| {
        let (id, kind) = list_target(this)?;
        Ok(js_text(&read_dom(cx, |dom| match kind {
            Kind::ClassList => dom.get(id).map(|n| n.classes_joined()).unwrap_or_default(),
            _ => dom.get_attr(id, attr_name(kind)).unwrap_or_default(),
        })))
    }),
];

pub(super) const CLASS_LIST_ACCESSORS: &[Accessor] = &[
    (
        "length",
        Some(|this, _, cx| {
            let (id, kind) = list_target(this)?;
            Ok(read_dom(cx, |dom| read_tokens(dom, id, kind).len()).into())
        }),
        None,
    ),
    (
        "value",
        Some(|this, _, cx| {
            let (id, kind) = list_target(this)?;
            Ok(js_text(&read_dom(cx, |dom| {
                dom.get_attr(id, attr_name(kind)).unwrap_or_default()
            })))
        }),
        Some(|this, args, cx| {
            let (id, kind) = list_target(this)?;
            let value = arg_text(args, 0, cx)?;
            with_dom(cx, |dom| dom.set_attr(id, attr_name(kind), &value));
            Ok(JsValue::undefined())
        }),
    ),
];

/// An element's `classList`: indexable (`el.classList[0]`) and iterable, as a browser's is.
pub(super) fn class_list(context: &mut Context, id: NodeId) -> JsResult<JsValue> {
    token_list(context, id, Kind::ClassList)
}

/// An `<iframe>`'s `sandbox`: a `DOMTokenList` reflecting its `sandbox` attribute.
pub(super) fn sandbox_list(context: &mut Context, id: NodeId) -> JsResult<JsValue> {
    token_list(context, id, Kind::SandboxList)
}

fn token_list(context: &mut Context, id: NodeId, kind: Kind) -> JsResult<JsValue> {
    let target = native_instance(context, "DOMTokenList", kind, id);
    let proxy = JsProxyBuilder::new(target)
        .get(|_, args, cx| {
            let target = arg(args, 0);
            let key = arg(args, 1);
            if let Some(name) = key.as_string() {
                let name = name.to_std_string_escaped();
                if let Ok(index) = name.parse::<usize>()
                    && let Ok((id, kind)) = list_target(&target)
                {
                    return Ok(
                        read_dom(cx, |dom| read_tokens(dom, id, kind).get(index).cloned())
                            .map_or(JsValue::undefined(), |c| js_text(&c)),
                    );
                }
            }
            let value = match target.as_object() {
                Some(object) => object.get(key.to_property_key(cx)?, cx)?,
                None => JsValue::undefined(),
            };
            // A method called through the list (including `[Symbol.iterator]`): on the list itself.
            if value.is_callable() && (key.as_string().is_some() || key.is_symbol()) {
                return call_method(&value, "bind", &[target], cx);
            }
            Ok(value)
        })
        .build(context)?;
    Ok(JsObject::from(proxy).into())
}

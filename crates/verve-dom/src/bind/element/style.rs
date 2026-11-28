//! What an element hands out as `style` and `dataset`: proxies onto the arena's inline style and `data-*` attributes.

use boa_engine::{Context, JsObject, JsResult, JsValue, object::builtins::JsProxyBuilder};
use verve::native::{self, arg, arg_text, get, js_text, text_of, type_error};

use crate::bind::node::{read_dom, with_dom};
use crate::bind::{Kind, Method, call_method, handle_of, native_instance, opt_string, set};
use crate::dom::{NodeId, camel_name, css_name};

fn style_node(this: &JsValue) -> JsResult<NodeId> {
    handle_of(this, Kind::Style)
        .ok_or_else(|| type_error("Illegal invocation: not a CSSStyleDeclaration"))
}

pub(super) const STYLE_METHODS: &[Method] = &[
    ("setProperty", 3, |this, args, cx| {
        let id = style_node(this)?;
        let name = arg_text(args, 0, cx)?;
        let name = if name.starts_with("--") {
            name
        } else {
            name.to_ascii_lowercase()
        };
        let value = opt_string(args, 1, cx)?.unwrap_or_default();
        let important =
            opt_string(args, 2, cx)?.is_some_and(|p| p.eq_ignore_ascii_case("important"));
        with_dom(cx, |dom| {
            dom.set_style_important(id, &name, value.trim(), important)
        });
        Ok(JsValue::undefined())
    }),
    ("getPropertyValue", 1, |this, args, cx| {
        let id = style_node(this)?;
        let name = arg_text(args, 0, cx)?;
        Ok(js_text(&read_dom(cx, |dom| {
            dom.get(id)
                .and_then(|n| n.style_value(&name))
                .unwrap_or("")
                .to_owned()
        })))
    }),
    ("getPropertyPriority", 1, |this, args, cx| {
        let id = style_node(this)?;
        let name = arg_text(args, 0, cx)?;
        let important = read_dom(cx, |dom| {
            dom.get(id).is_some_and(|n| n.important.contains(&name))
        });
        Ok(js_text(if important { "important" } else { "" }))
    }),
    ("removeProperty", 1, |this, args, cx| {
        let id = style_node(this)?;
        let name = arg_text(args, 0, cx)?;
        let old = read_dom(cx, |dom| {
            dom.get(id)
                .and_then(|n| n.style_value(&name))
                .unwrap_or("")
                .to_owned()
        });
        with_dom(cx, |dom| dom.set_style(id, &name, ""));
        Ok(js_text(&old))
    }),
    ("item", 1, |this, args, cx| {
        let id = style_node(this)?;
        let at = arg(args, 0).to_number(cx)? as usize;
        Ok(js_text(&read_dom(cx, |dom| {
            dom.get(id)
                .and_then(|n| n.style.get(at).map(|(k, _)| k.clone()))
                .unwrap_or_default()
        })))
    }),
];

/// An element's `style`: every property readable and writable by its camel-cased name
/// (`style.backgroundColor`), by its CSS name through the methods, and as `cssText`.
pub fn style_proxy(context: &mut Context, id: NodeId) -> JsResult<JsValue> {
    let target = native_instance(context, "CSSStyleDeclaration", Kind::Style, id);
    let proxy = JsProxyBuilder::new(target)
        .get(|_, args, cx| {
            let target = arg(args, 0);
            let key = arg(args, 1);
            let Some(name) = key.as_string() else {
                return match target.as_object() {
                    Some(object) => object.get(key.to_property_key(cx)?, cx),
                    None => Ok(JsValue::undefined()),
                };
            };
            let name = name.to_std_string_escaped();
            let id = handle_of(&target, Kind::Style).unwrap_or_default();
            if STYLE_METHODS.iter().any(|(m, _, _)| *m == name)
                || name == "constructor"
                || name == "toString"
            {
                let method = get(&target, &name, cx)?;
                if name == "constructor" {
                    return Ok(method);
                }
                return call_method(&method, "bind", &[target], cx);
            }
            match name.as_str() {
                "cssText" => {
                    return Ok(js_text(&read_dom(cx, |dom| {
                        dom.get_attr(id, "style").unwrap_or_default()
                    })));
                }
                "length" => {
                    return Ok(read_dom(cx, |dom| dom.get(id).map_or(0, |n| n.style.len())).into());
                }
                "parentRule" => return Ok(JsValue::null()),
                _ => {}
            }
            if let Ok(index) = name.parse::<usize>() {
                return Ok(read_dom(cx, |dom| {
                    dom.get(id)
                        .and_then(|n| n.style.get(index).map(|(k, _)| k.clone()))
                })
                .map_or(JsValue::undefined(), |k| js_text(&k)));
            }
            let property = if name.contains('-') {
                name
            } else {
                css_name(&name)
            };
            Ok(js_text(&read_dom(cx, |dom| {
                dom.get(id)
                    .and_then(|n| n.style_value(&property))
                    .unwrap_or("")
                    .to_owned()
            })))
        })
        .set(|_, args, cx| {
            let target = arg(args, 0);
            let Some(name) = arg(args, 1).as_string() else {
                return Ok(true.into());
            };
            let name = name.to_std_string_escaped();
            let id = handle_of(&target, Kind::Style).unwrap_or_default();
            let value = arg(args, 2);
            let value = if value.is_null_or_undefined() {
                String::new()
            } else {
                text_of(&value, cx)?
            };
            if name == "cssText" {
                with_dom(cx, |dom| dom.set_attr(id, "style", &value));
            } else {
                let property = if name.contains('-') {
                    name
                } else {
                    css_name(&name)
                };
                // A value with its own `!important` is not one `style.x` takes.
                if !value.to_ascii_lowercase().contains("!important") {
                    with_dom(cx, |dom| dom.set_style(id, &property, value.trim()));
                }
            }
            Ok(true.into())
        })
        .has(|_, args, _| {
            let Some(name) = arg(args, 1).as_string() else {
                return Ok(false.into());
            };
            let name = name.to_std_string_escaped();
            Ok(
                (!name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
                    .into(),
            )
        })
        .build(context)?;
    Ok(JsObject::from(proxy).into())
}

/// An element's `dataset`: `data-*` attributes by their camel-cased names.
pub(super) fn dataset_proxy(context: &mut Context, id: NodeId) -> JsResult<JsValue> {
    let target = native_instance(context, "DOMStringMap", Kind::Dataset, id);
    let proxy = JsProxyBuilder::new(target)
        .get(|_, args, cx| {
            let target = arg(args, 0);
            let Some(name) = arg(args, 1).as_string() else {
                return Ok(JsValue::undefined());
            };
            let id = handle_of(&target, Kind::Dataset).unwrap_or_default();
            let attr = format!("data-{}", css_name(&name.to_std_string_escaped()));
            Ok(read_dom(cx, |dom| dom.get_attr(id, &attr))
                .map_or(JsValue::undefined(), |v| js_text(&v)))
        })
        .set(|_, args, cx| {
            let target = arg(args, 0);
            let Some(name) = arg(args, 1).as_string() else {
                return Ok(true.into());
            };
            let id = handle_of(&target, Kind::Dataset).unwrap_or_default();
            let attr = format!("data-{}", css_name(&name.to_std_string_escaped()));
            let value = arg_text(args, 2, cx)?;
            with_dom(cx, |dom| dom.set_attr(id, &attr, &value));
            Ok(true.into())
        })
        .has(|_, args, cx| {
            let target = arg(args, 0);
            let Some(name) = arg(args, 1).as_string() else {
                return Ok(false.into());
            };
            let id = handle_of(&target, Kind::Dataset).unwrap_or_default();
            let attr = format!("data-{}", css_name(&name.to_std_string_escaped()));
            Ok(read_dom(cx, |dom| dom.get_attr(id, &attr).is_some()).into())
        })
        .delete_property(|_, args, cx| {
            let target = arg(args, 0);
            let Some(name) = arg(args, 1).as_string() else {
                return Ok(true.into());
            };
            let id = handle_of(&target, Kind::Dataset).unwrap_or_default();
            let attr = format!("data-{}", css_name(&name.to_std_string_escaped()));
            with_dom(cx, |dom| dom.remove_attr(id, &attr));
            Ok(true.into())
        })
        .own_keys(|_, args, cx| {
            let target = arg(args, 0);
            let id = handle_of(&target, Kind::Dataset).unwrap_or_default();
            let names: Vec<JsValue> = read_dom(cx, |dom| {
                dom.attributes(id)
                    .into_iter()
                    .filter_map(|(k, _)| k.strip_prefix("data-").map(camel_name))
                    .map(|k| js_text(&k))
                    .collect()
            });
            Ok(native::array(cx, names))
        })
        .get_own_property_descriptor(|_, args, cx| {
            let target = arg(args, 0);
            let Some(name) = arg(args, 1).as_string() else {
                return Ok(JsValue::undefined());
            };
            let id = handle_of(&target, Kind::Dataset).unwrap_or_default();
            let attr = format!("data-{}", css_name(&name.to_std_string_escaped()));
            match read_dom(cx, |dom| dom.get_attr(id, &attr)) {
                Some(value) => {
                    let descriptor = native::object(cx);
                    set(&descriptor, "value", js_text(&value), cx)?;
                    set(&descriptor, "writable", true, cx)?;
                    set(&descriptor, "enumerable", true, cx)?;
                    set(&descriptor, "configurable", true, cx)?;
                    Ok(descriptor.into())
                }
                None => Ok(JsValue::undefined()),
            }
        })
        .build(context)?;
    Ok(JsObject::from(proxy).into())
}

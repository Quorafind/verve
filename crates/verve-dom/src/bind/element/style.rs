//! What an element hands out as `style` and `dataset`: proxies onto the arena's inline style and `data-*` attributes.
//! A CSSOM style rule's `style` is the same `CSSStyleDeclaration` over the rule's declarations.

use boa_engine::{Context, JsObject, JsResult, JsValue, object::builtins::JsProxyBuilder};
use verve::native::{self, arg, arg_text, get, js_text, text_of, type_error};

use crate::bind::node::{read_dom, with_dom};
use crate::bind::{Kind, Method, call_method, handle_of, native_instance, opt_string, set};
use crate::cssom::{Decl, checked_value, shown_value};
use crate::dom::{NodeId, camel_name, css_name};
use crate::state::shared;

/// The declarations a `CSSStyleDeclaration` stands for.
#[derive(Clone, Copy)]
enum Block {
    /// An element's inline style.
    Inline(NodeId),
    /// A CSSOM rule's declarations, by the rule's number.
    Rule(u32),
}

fn block_of(this: &JsValue) -> JsResult<Block> {
    if let Some(id) = handle_of(this, Kind::Style) {
        return Ok(Block::Inline(id));
    }
    if let Some(id) = handle_of(this, Kind::RuleStyle) {
        return Ok(Block::Rule(id));
    }
    Err(type_error("Illegal invocation: not a CSSStyleDeclaration"))
}

/// Its declarations: each property's name, value as kept, and whether it is `!important`.
fn entries(context: &Context, block: Block) -> Vec<Decl> {
    match block {
        Block::Inline(id) => read_dom(context, |dom| {
            dom.get(id)
                .map(|node| {
                    node.style()
                        .iter()
                        .map(|(name, value)| Decl {
                            name: name.to_string(),
                            value: value.to_string(),
                            important: node.has_important(name),
                        })
                        .collect()
                })
                .unwrap_or_default()
        }),
        Block::Rule(id) => shared(context)
            .borrow()
            .cssom
            .decls(id)
            .cloned()
            .unwrap_or_default(),
    }
}

/// A property's value as kept, if it is declared.
fn value_of(context: &Context, block: Block, name: &str) -> Option<String> {
    match block {
        Block::Inline(id) => read_dom(context, |dom| {
            dom.get(id)
                .and_then(|n| n.style_value(name))
                .map(str::to_owned)
        }),
        Block::Rule(_) => entries(context, block)
            .into_iter()
            .find(|d| d.name == name)
            .map(|d| d.value),
    }
}

/// Sets a property (`value` empty: takes it out). A set property goes last, as CSSOM's "set a
/// CSS declaration" puts it.
fn put(context: &mut Context, block: Block, name: &str, value: &str, important: bool) {
    match block {
        Block::Inline(id) => with_dom(context, |dom| {
            dom.set_style_important(id, name, value, important)
        }),
        Block::Rule(id) => {
            let state = shared(context);
            let mut state = state.borrow_mut();
            state.cssom.change_decls(id, |decls| {
                decls.retain(|d| d.name != name);
                if !value.is_empty() {
                    decls.push(Decl {
                        name: name.to_owned(),
                        value: value.to_owned(),
                        important,
                    });
                }
            });
            state.touch();
        }
    }
}

fn css_text(context: &Context, block: Block) -> String {
    match block {
        Block::Inline(id) => read_dom(context, |dom| dom.style_text(id)),
        Block::Rule(_) => crate::cssom::declarations_text(&entries(context, block)),
    }
}

fn set_css_text(context: &mut Context, block: Block, text: &str) {
    match block {
        Block::Inline(id) => with_dom(context, |dom| dom.set_style_text(id, text)),
        Block::Rule(id) => {
            let state = shared(context);
            let mut state = state.borrow_mut();
            let decls = state.cssom.rule_declarations(id, text);
            state.cssom.change_decls(id, |own| *own = decls);
            state.touch();
        }
    }
}

/// What a property's name is in the block: a custom property's as written, others' in lower
/// case.
fn property_name(name: String) -> String {
    if name.starts_with("--") {
        name
    } else {
        name.to_ascii_lowercase()
    }
}

pub(super) const STYLE_METHODS: &[Method] = &[
    ("setProperty", 3, |this, args, cx| {
        let block = block_of(this)?;
        let name = property_name(arg_text(args, 0, cx)?);
        let value = opt_string(args, 1, cx)?.unwrap_or_default();
        let priority = opt_string(args, 2, cx)?.unwrap_or_default();
        // A priority other than `important` (or none) leaves the declaration as it is.
        if !priority.is_empty() && !priority.eq_ignore_ascii_case("important") {
            return Ok(JsValue::undefined());
        }
        if value.trim().is_empty() {
            put(cx, block, &name, "", false);
            return Ok(JsValue::undefined());
        }
        let checked = match block {
            Block::Inline(_) => checked_value(&name, &value),
            Block::Rule(id) => shared(cx)
                .borrow()
                .cssom
                .check_declaration(id, &name, &value),
        };
        let Some(value) = checked else {
            return Ok(JsValue::undefined());
        };
        put(cx, block, &name, &value, !priority.is_empty());
        Ok(JsValue::undefined())
    }),
    ("getPropertyValue", 1, |this, args, cx| {
        let block = block_of(this)?;
        let name = arg_text(args, 0, cx)?;
        Ok(js_text(
            &value_of(cx, block, &name)
                .map(|value| shown_value(&name, &value))
                .unwrap_or_default(),
        ))
    }),
    ("getPropertyPriority", 1, |this, args, cx| {
        let block = block_of(this)?;
        let name = arg_text(args, 0, cx)?;
        let important = entries(cx, block)
            .iter()
            .any(|d| d.name == name && d.important);
        Ok(js_text(if important { "important" } else { "" }))
    }),
    ("removeProperty", 1, |this, args, cx| {
        let block = block_of(this)?;
        let name = property_name(arg_text(args, 0, cx)?);
        let old = value_of(cx, block, &name)
            .map(|value| shown_value(&name, &value))
            .unwrap_or_default();
        put(cx, block, &name, "", false);
        Ok(js_text(&old))
    }),
    ("item", 1, |this, args, cx| {
        let block = block_of(this)?;
        let at = arg(args, 0).to_number(cx)? as usize;
        Ok(js_text(
            &entries(cx, block)
                .get(at)
                .map(|d| d.name.clone())
                .unwrap_or_default(),
        ))
    }),
];

/// An element's `style`: every property readable and writable by its camel-cased name
/// (`style.backgroundColor`), by its CSS name through the methods, and as `cssText`.
pub fn style_proxy(context: &mut Context, id: NodeId) -> JsResult<JsValue> {
    declaration_proxy(context, "CSSStyleDeclaration", Kind::Style, id)
}

/// A `CSSStyleDeclaration` over the declarations `kind` and `id` name: an element's inline
/// style ([`Kind::Style`]) or a CSSOM rule's ([`Kind::RuleStyle`]).
pub fn declaration_proxy(
    context: &mut Context,
    class: &str,
    kind: Kind,
    id: u32,
) -> JsResult<JsValue> {
    let target = native_instance(context, class, kind, id);
    let proxy = JsProxyBuilder::new(target)
        .get(style_get)
        .set(style_set)
        .has(style_has)
        .build(context)?;
    Ok(JsObject::from(proxy).into())
}

/// A property's name as the arena keeps it: `backgroundColor` is `background-color`, and a name
/// with a dash is a CSS one already.
fn css_property(name: String) -> String {
    if name.contains('-') {
        name
    } else {
        css_name(&name)
    }
}

/// The proxy's `get` trap: a method, `cssText`, `length`, an index or a property by its name.
fn style_get(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let target = arg(args, 0);
    let key = arg(args, 1);
    let Some(name) = key.as_string() else {
        return match target.as_object() {
            Some(object) => object.get(key.to_property_key(cx)?, cx),
            None => Ok(JsValue::undefined()),
        };
    };
    let name = name.to_std_string_escaped();
    let Ok(block) = block_of(&target) else {
        return Ok(JsValue::undefined());
    };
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
        "cssText" => return Ok(js_text(&css_text(cx, block))),
        "length" => return Ok(entries(cx, block).len().into()),
        "parentRule" => {
            return Ok(match block {
                Block::Inline(_) => JsValue::null(),
                Block::Rule(id) => crate::bind::cssom::rule_object(cx, id),
            });
        }
        _ => {}
    }
    if let Ok(index) = name.parse::<usize>() {
        return Ok(entries(cx, block)
            .get(index)
            .map_or(JsValue::undefined(), |d| js_text(&d.name)));
    }
    let property = css_property(name);
    Ok(js_text(
        &value_of(cx, block, &property)
            .map(|value| shown_value(&property, &value))
            .unwrap_or_default(),
    ))
}

/// The proxy's `set` trap: `cssText`, or one property.
fn style_set(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let target = arg(args, 0);
    let Some(name) = arg(args, 1).as_string() else {
        return Ok(true.into());
    };
    let name = name.to_std_string_escaped();
    let Ok(block) = block_of(&target) else {
        return Ok(true.into());
    };
    let value = arg(args, 2);
    let value = if value.is_null_or_undefined() {
        String::new()
    } else {
        text_of(&value, cx)?
    };
    if name == "cssText" {
        set_css_text(cx, block, &value);
    } else {
        let property = css_property(name);
        if value.trim().is_empty() {
            put(cx, block, &property, "", false);
        // A value with its own `!important` is not one `style.x` takes.
        } else if !value.to_ascii_lowercase().contains("!important")
            && let Some(value) = match block {
                Block::Inline(_) => checked_value(&property, &value),
                Block::Rule(id) => shared(cx)
                    .borrow()
                    .cssom
                    .check_declaration(id, &property, &value),
            }
        {
            put(cx, block, &property, &value, false);
        }
    }
    Ok(true.into())
}

/// The proxy's `has` trap: a name that could be a property.
fn style_has(_: &JsValue, args: &[JsValue], _: &mut Context) -> JsResult<JsValue> {
    let Some(name) = arg(args, 1).as_string() else {
        return Ok(false.into());
    };
    let name = name.to_std_string_escaped();
    Ok((!name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')).into())
}

/// The `data-*` attribute the dataset name `name` stands for; `None` for a name no attribute
/// is read as, one where a `-` is followed by a lowercase letter (`data-foo-bar` is `fooBar`).
fn data_attribute(name: &str) -> Option<String> {
    let bytes = name.as_bytes();
    if bytes
        .windows(2)
        .any(|w| w[0] == b'-' && w[1].is_ascii_lowercase())
    {
        return None;
    }
    Some(format!("data-{}", css_name(name)))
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
            let Some(attr) = data_attribute(&name.to_std_string_escaped()) else {
                return Ok(JsValue::undefined());
            };
            Ok(read_dom(cx, |dom| dom.get_attr(id, &attr))
                .map_or(JsValue::undefined(), |v| js_text(&v)))
        })
        .set(|_, args, cx| {
            let target = arg(args, 0);
            let Some(name) = arg(args, 1).as_string() else {
                return Ok(true.into());
            };
            let id = handle_of(&target, Kind::Dataset).unwrap_or_default();
            let Some(attr) = data_attribute(&name.to_std_string_escaped()) else {
                return Err(crate::bind::dom_error(
                    cx,
                    "Failed to set a named property on 'DOMStringMap': a '-' is followed by a lowercase letter.",
                    "SyntaxError",
                ));
            };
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
            let Some(attr) = data_attribute(&name.to_std_string_escaped()) else {
                return Ok(false.into());
            };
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
            let Some(attr) = data_attribute(&name.to_std_string_escaped()) else {
                return Ok(JsValue::undefined());
            };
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

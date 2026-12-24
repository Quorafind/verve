//! What an element hands out as `style` and `dataset`: proxies onto the arena's inline style and `data-*` attributes.
//! A CSSOM style rule's `style` is the same `CSSStyleDeclaration` over the rule's declarations.

use std::borrow::Cow;

use boa_engine::string::JsStrVariant;
use boa_engine::{Context, JsObject, JsResult, JsString, JsValue, object::LegacyPlatformObject};
use verve::native::{arg, arg_text, js_text, text_of, type_error};

use crate::bind::computed::{Target as ComputedTarget, computed_len, computed_value, property_at};
use crate::bind::node::{read_dom, with_dom};
use crate::bind::{
    Accessor, Handle, Kind, Method, dom_error, js_str_cow, opt_string, with_arg_str, with_value_str,
};
use crate::cssom::{Decl, checked_value_str, shown_value};
use crate::dom::{NodeId, camel_name, css_name};
use crate::state::shared;

/// The declarations a `CSSStyleDeclaration` stands for.
#[derive(Clone, Copy)]
enum Block {
    /// An element's inline style.
    Inline(NodeId),
    /// A CSSOM rule's declarations, by the rule's number.
    Rule(u32),
    /// A read-only `getComputedStyle(element[, pseudo])` declaration.
    Computed(NodeId, ComputedTarget),
}

fn block_of_object(object: &JsObject) -> Option<Block> {
    let handle = object.downcast_ref::<Handle>()?;
    match handle.kind {
        Kind::Style => Some(Block::Inline(handle.id)),
        Kind::RuleStyle => Some(Block::Rule(handle.id)),
        Kind::Computed => Some(Block::Computed(handle.id, handle.target)),
        _ => None,
    }
}

fn block_of(this: &JsValue) -> JsResult<Block> {
    this.as_object()
        .and_then(|obj| block_of_object(&obj))
        .ok_or_else(|| type_error("Illegal invocation: not a CSSStyleDeclaration"))
}

fn length_of(context: &Context, block: Block) -> usize {
    match block {
        Block::Inline(id) => read_dom(context, |dom| dom.get(id).map_or(0, |n| n.style().len())),
        Block::Rule(id) => shared(context).borrow().cssom.decls(id).map_or(0, Vec::len),
        Block::Computed(id, target) => computed_len(context, id, target),
    }
}

fn item_at(context: &Context, block: Block, at: usize) -> Option<String> {
    match block {
        Block::Inline(id) => read_dom(context, |dom| {
            dom.get(id)
                .and_then(|n| n.style().get(at))
                .map(|(k, _)| k.to_string())
        }),
        Block::Rule(id) => shared(context)
            .borrow()
            .cssom
            .decls(id)
            .and_then(|decls| decls.get(at))
            .map(|d| d.name.clone()),
        Block::Computed(id, target) => property_at(context, id, target, at),
    }
}

/// Whether `name` is reset by the CSS `all` shorthand (CSS Cascading 4 §3.1: every standard
/// property except `direction`, `unicode-bidi`, and custom properties `--*`).
fn affected_by_all(name: &str) -> bool {
    !name.starts_with("--") && !matches!(name, "all" | "direction" | "unicode-bidi")
}

fn is_css_wide_keyword(value: &str) -> bool {
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "initial" | "inherit" | "unset" | "revert" | "revert-layer"
    )
}

fn is_important(context: &Context, block: Block, name: &str) -> bool {
    if matches!(block, Block::Computed(..)) {
        return false;
    }
    // Fast path: when neither `name == "all"` nor an `all` declaration is present, avoid cloning
    // the full declaration list.
    if let Block::Inline(id) = block {
        let has_all = name == "all"
            || read_dom(context, |dom| {
                dom.get(id).is_some_and(|n| n.style_value("all").is_some())
            });
        if !has_all {
            return read_dom(context, |dom| {
                dom.get(id).is_some_and(|n| n.has_important(name))
            });
        }
    }
    let list = entries(context, block);
    if name == "all" {
        let Some((all_idx, all_decl)) =
            list.iter().enumerate().rev().find(|(_, d)| d.name == "all")
        else {
            return false;
        };
        let overridden = list[all_idx + 1..].iter().any(|d| {
            affected_by_all(&d.name)
                && (d.value != all_decl.value || d.important != all_decl.important)
        });
        return !overridden && all_decl.important;
    }
    if affected_by_all(name) {
        return list
            .iter()
            .rev()
            .find(|d| d.name == name || d.name == "all")
            .is_some_and(|d| d.important);
    }
    match block {
        Block::Inline(id) => read_dom(context, |dom| {
            dom.get(id).is_some_and(|n| n.has_important(name))
        }),
        Block::Rule(_) => list
            .iter()
            .find(|d| d.name == name)
            .is_some_and(|d| d.important),
        Block::Computed(..) => false,
    }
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
        Block::Computed(..) => Vec::new(),
    }
}

/// A property's value as kept, if it is declared (honoring `all` shorthand precedence).
fn value_of(context: &Context, block: Block, name: &str) -> Option<String> {
    if let Block::Computed(id, target) = block {
        return Some(computed_value(context, id, target, name.trim()));
    }
    if let Block::Inline(id) = block {
        let has_all = name == "all"
            || read_dom(context, |dom| {
                dom.get(id).is_some_and(|n| n.style_value("all").is_some())
            });
        if !has_all {
            return read_dom(context, |dom| {
                dom.get(id)
                    .and_then(|n| n.style_value(name))
                    .map(str::to_owned)
            });
        }
    }
    let list = entries(context, block);
    if name == "all" {
        let (all_idx, all_decl) = list
            .iter()
            .enumerate()
            .rev()
            .find(|(_, d)| d.name == "all")?;
        let overridden = list[all_idx + 1..].iter().any(|d| {
            affected_by_all(&d.name)
                && (d.value != all_decl.value || d.important != all_decl.important)
        });
        return (!overridden).then(|| all_decl.value.clone());
    }
    if affected_by_all(name) {
        return list
            .iter()
            .rev()
            .find(|d| d.name == name || d.name == "all")
            .map(|d| d.value.clone());
    }
    match block {
        Block::Inline(id) => read_dom(context, |dom| {
            dom.get(id)
                .and_then(|n| n.style_value(name))
                .map(str::to_owned)
        }),
        Block::Rule(_) => list
            .iter()
            .find(|d| d.name == name)
            .map(|d| d.value.clone()),
        Block::Computed(..) => None,
    }
}

/// Sets a property (`value` empty: takes it out). A set property goes last, as CSSOM's "set a
/// CSS declaration" puts it.
fn put(context: &mut Context, block: Block, name: &str, value: &str, important: bool) {
    if name == "all" {
        if !value.is_empty() && !is_css_wide_keyword(value) {
            return;
        }
        let lower = value.trim().to_ascii_lowercase();
        match block {
            Block::Inline(id) => {
                let to_remove: Vec<String> = read_dom(context, |dom| {
                    dom.get(id)
                        .map(|n| {
                            n.style()
                                .iter()
                                .filter(|(k, _)| k.as_ref() == "all" || affected_by_all(k))
                                .map(|(k, _)| k.to_string())
                                .collect()
                        })
                        .unwrap_or_default()
                });
                with_dom(context, |dom| {
                    for prop in &to_remove {
                        dom.set_style_important(id, prop, "", false);
                    }
                    if !lower.is_empty() {
                        dom.set_style_important(id, "all", &lower, important);
                    }
                });
            }
            Block::Rule(id) => {
                let state = shared(context);
                let mut state = state.borrow_mut();
                state.cssom.change_decls(id, |decls| {
                    decls.retain(|d| d.name != "all" && !affected_by_all(&d.name));
                    if !lower.is_empty() {
                        decls.push(Decl {
                            name: "all".to_owned(),
                            value: lower.clone(),
                            important,
                        });
                    }
                });
                state.touch();
            }
            Block::Computed(..) => {}
        }
        return;
    }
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
        Block::Computed(..) => {}
    }
}

fn css_text(context: &Context, block: Block) -> String {
    match block {
        Block::Inline(id) => read_dom(context, |dom| dom.style_text(id)),
        Block::Rule(_) => crate::cssom::declarations_text(&entries(context, block)),
        Block::Computed(..) => String::new(),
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
        Block::Computed(..) => {}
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
        if matches!(block, Block::Computed(..)) {
            return Err(dom_error(
                cx,
                "Failed to execute 'setProperty' on 'CSSStyleDeclaration': These styles are computed, and therefore read-only.",
                "NoModificationAllowedError",
            ));
        }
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
        match block {
            Block::Inline(_) => {
                if let Some(checked) = checked_value_str(&name, &value) {
                    put(cx, block, &name, checked, !priority.is_empty());
                }
            }
            Block::Rule(id) => {
                let checked = shared(cx)
                    .borrow()
                    .cssom
                    .check_declaration(id, &name, &value);
                if let Some(checked) = checked {
                    put(cx, block, &name, &checked, !priority.is_empty());
                }
            }
            Block::Computed(..) => {}
        }
        Ok(JsValue::undefined())
    }),
    ("getPropertyValue", 1, |this, args, cx| {
        let block = block_of(this)?;
        with_arg_str(args, 0, cx, |cx, name| {
            if let Block::Computed(id, target) = block {
                let prop = name.trim();
                let val = computed_value(cx, id, target, prop);
                let out = if prop.starts_with("--") {
                    val.as_str()
                } else {
                    val.trim()
                };
                return Ok(js_text(out));
            }
            Ok(js_text(
                &value_of(cx, block, name)
                    .map(|value| shown_value(name, &value))
                    .unwrap_or_default(),
            ))
        })
    }),
    ("getPropertyPriority", 1, |this, args, cx| {
        let block = block_of(this)?;
        with_arg_str(args, 0, cx, |cx, name| {
            let important = is_important(cx, block, name);
            Ok(js_text(if important { "important" } else { "" }))
        })
    }),
    ("removeProperty", 1, |this, args, cx| {
        let block = block_of(this)?;
        if matches!(block, Block::Computed(..)) {
            return Err(dom_error(
                cx,
                "Failed to execute 'removeProperty' on 'CSSStyleDeclaration': These styles are computed, and therefore read-only.",
                "NoModificationAllowedError",
            ));
        }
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
        Ok(js_text(&item_at(cx, block, at).unwrap_or_default()))
    }),
];

pub(super) const STYLE_ACCESSORS: &[Accessor] = &[
    (
        "cssText",
        Some(|this, _, cx| {
            let block = block_of(this)?;
            Ok(js_text(&css_text(cx, block)))
        }),
        Some(|this, args, cx| {
            let block = block_of(this)?;
            let value = arg(args, 0);
            let text = if value.is_null_or_undefined() {
                String::new()
            } else {
                text_of(&value, cx)?
            };
            set_css_text(cx, block, &text);
            Ok(JsValue::undefined())
        }),
    ),
    (
        "length",
        Some(|this, _, cx| {
            let block = block_of(this)?;
            Ok(length_of(cx, block).into())
        }),
        None,
    ),
    (
        "parentRule",
        Some(|this, _, cx| {
            let block = block_of(this)?;
            Ok(match block {
                Block::Inline(_) | Block::Computed(..) => JsValue::null(),
                Block::Rule(id) => crate::bind::cssom::rule_object(cx, id),
            })
        }),
        None,
    ),
];

/// A property's name as the arena keeps it: `backgroundColor` is `background-color`, while a
/// name already lowercase or containing `-` avoids allocating a copy.
fn css_property_cow(name: &str) -> Cow<'_, str> {
    if name.contains('-') || !name.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Borrowed(name)
    } else {
        Cow::Owned(css_name(name))
    }
}

fn contains_important(value: &str) -> bool {
    value.as_bytes().contains(&b'!') && value.to_ascii_lowercase().contains("!important")
}

struct StyleProperties;

impl LegacyPlatformObject for StyleProperties {
    const UNENUMERABLE_NAMED: bool = true;
    const INDEXED: bool = true;
    const NAMED: bool = true;
    const NAMED_SETTER: bool = true;

    fn length(object: &JsObject, context: &mut Context) -> JsResult<u32> {
        let Some(block) = block_of_object(object) else {
            return Ok(0);
        };
        Ok(u32::try_from(length_of(context, block)).unwrap_or(u32::MAX))
    }

    fn get_index(object: &JsObject, index: u32, context: &mut Context) -> JsResult<JsValue> {
        let Some(block) = block_of_object(object) else {
            return Ok(JsValue::undefined());
        };
        Ok(item_at(context, block, index as usize)
            .map_or(JsValue::undefined(), |name| js_text(&name)))
    }

    fn supports_name(
        _object: &JsObject,
        name: &JsString,
        _context: &mut Context,
    ) -> JsResult<bool> {
        let ok = match name.as_str().variant() {
            JsStrVariant::Latin1(bytes) => {
                !bytes.is_empty()
                    && bytes
                        .iter()
                        .all(|&b| b.is_ascii_alphanumeric() || b == b'-')
            }
            JsStrVariant::Utf16(units) => {
                !units.is_empty()
                    && units.iter().all(|&u| {
                        u <= 0x7F && ((u as u8).is_ascii_alphanumeric() || u as u8 == b'-')
                    })
            }
        };
        Ok(ok)
    }

    fn get_named(
        object: &JsObject,
        name: &JsString,
        context: &mut Context,
    ) -> JsResult<Option<JsValue>> {
        let Some(block) = block_of_object(object) else {
            return Ok(None);
        };
        let name = js_str_cow(name);
        let property = css_property_cow(&name);
        let value = value_of(context, block, &property)
            .map(|value| shown_value(&property, &value))
            .unwrap_or_default();
        Ok(Some(js_text(&value)))
    }

    fn set_named(
        object: &JsObject,
        name: &JsString,
        value: JsValue,
        context: &mut Context,
    ) -> JsResult<()> {
        let Some(block) = block_of_object(object) else {
            return Ok(());
        };
        let name = js_str_cow(name);
        if value.is_null_or_undefined() {
            if name == "cssText" {
                set_css_text(context, block, "");
            } else {
                let property = css_property_cow(&name);
                put(context, block, &property, "", false);
            }
            return Ok(());
        }
        with_value_str(&value, context, |context, value| {
            if name == "cssText" {
                set_css_text(context, block, value);
                return Ok(());
            }
            let property = css_property_cow(&name);
            if value.trim().is_empty() {
                put(context, block, &property, "", false);
            // A value with its own `!important` is not one `style.x` takes.
            } else if !contains_important(value) {
                match block {
                    Block::Inline(_) => {
                        if let Some(checked) = checked_value_str(&property, value) {
                            put(context, block, &property, checked, false);
                        }
                    }
                    Block::Rule(id) => {
                        let checked = shared(context)
                            .borrow()
                            .cssom
                            .check_declaration(id, &property, value);
                        if let Some(checked) = checked {
                            put(context, block, &property, &checked, false);
                        }
                    }
                    Block::Computed(..) => {}
                }
            }
            Ok(())
        })
    }
}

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
    let prototype = crate::state::class_prototype(context, class);
    let object = JsObject::from_proto_and_data_legacy_platform_in::<StyleProperties, _, _>(
        prototype,
        Handle {
            kind,
            id,
            target: crate::bind::computed::Target::default(),
            serial: 0,
        },
        context.heap_mut(),
    );
    Ok(object.into())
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

struct DatasetProperties;

fn dataset_node(object: &JsObject) -> Option<NodeId> {
    let handle = object.downcast_ref::<Handle>()?;
    (handle.kind == Kind::Dataset).then_some(handle.id)
}

impl LegacyPlatformObject for DatasetProperties {
    const NAMED: bool = true;
    const NAMED_SETTER: bool = true;
    const NAMED_DELETER: bool = true;

    fn supports_name(object: &JsObject, name: &JsString, context: &mut Context) -> JsResult<bool> {
        let Some(id) = dataset_node(object) else {
            return Ok(false);
        };
        let Some(attr) = data_attribute(&name.to_std_string_escaped()) else {
            return Ok(false);
        };
        Ok(read_dom(context, |dom| dom.get_attr(id, &attr).is_some()))
    }

    fn get_named(
        object: &JsObject,
        name: &JsString,
        context: &mut Context,
    ) -> JsResult<Option<JsValue>> {
        let Some(id) = dataset_node(object) else {
            return Ok(None);
        };
        let Some(attr) = data_attribute(&name.to_std_string_escaped()) else {
            return Ok(None);
        };
        Ok(read_dom(context, |dom| dom.get_attr(id, &attr)).map(|v| js_text(&v)))
    }

    fn names(object: &JsObject, context: &mut Context) -> JsResult<Vec<JsString>> {
        let Some(id) = dataset_node(object) else {
            return Ok(Vec::new());
        };
        Ok(read_dom(context, |dom| {
            dom.attributes(id)
                .into_iter()
                .filter_map(|(k, _)| k.strip_prefix("data-").map(camel_name))
                .map(|k| JsString::from(k.as_str()))
                .collect()
        }))
    }

    fn set_named(
        object: &JsObject,
        name: &JsString,
        value: JsValue,
        context: &mut Context,
    ) -> JsResult<()> {
        let Some(id) = dataset_node(object) else {
            return Ok(());
        };
        let Some(attr) = data_attribute(&name.to_std_string_escaped()) else {
            return Err(crate::bind::dom_error(
                context,
                "Failed to set a named property on 'DOMStringMap': a '-' is followed by a lowercase letter.",
                "SyntaxError",
            ));
        };
        let value = text_of(&value, context)?;
        with_dom(context, |dom| dom.set_attr(id, &attr, &value));
        Ok(())
    }

    fn delete_named(object: &JsObject, name: &JsString, context: &mut Context) -> JsResult<bool> {
        let Some(id) = dataset_node(object) else {
            return Ok(true);
        };
        let attr = format!("data-{}", css_name(&name.to_std_string_escaped()));
        with_dom(context, |dom| dom.remove_attr(id, &attr));
        Ok(true)
    }
}

/// An element's `dataset`: `data-*` attributes by their camel-cased names.
pub(super) fn dataset_proxy(context: &mut Context, id: NodeId) -> JsResult<JsValue> {
    let prototype = crate::state::class_prototype(context, "DOMStringMap");
    let object = JsObject::from_proto_and_data_legacy_platform_in::<DatasetProperties, _, _>(
        prototype,
        Handle {
            kind: Kind::Dataset,
            id,
            target: crate::bind::computed::Target::default(),
            serial: 0,
        },
        context.heap_mut(),
    );
    Ok(object.into())
}

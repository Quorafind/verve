//! What an element hands out as `style` and `dataset`: proxies onto the arena's inline style and `data-*` attributes.
//! A CSSOM style rule's `style` is the same `CSSStyleDeclaration` over the rule's declarations.

use std::borrow::Cow;

use boa_engine::string::JsStrVariant;
use boa_engine::{
    Context, JsObject, JsResult, JsString, JsValue, object::LegacyPlatformObject,
    property::PropertyDescriptor,
};
use verve::native::{arg, arg_text, closure, js_text, text_of, type_error};

use crate::bind::computed::{Target as ComputedTarget, computed_len, computed_value, property_at};
use crate::bind::node::{read_dom, with_dom};
use crate::bind::{
    Accessor, Handle, Kind, Method, dom_error, js_str_cow, opt_string, with_arg_str, with_value_str,
};
use crate::cssom::shorthand::{
    expand_shorthand, is_cssom_shorthand, parent_shorthands, serialize_shorthand,
    shorthand_longhands,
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

/// The longhands the declarations `names` set, each where it was last set (CSSOM 1 §6.6): a block
/// is indexed by these, though it keeps a shorthand as it was written.
fn longhands_of<'a>(names: impl DoubleEndedIterator<Item = &'a str>) -> Vec<&'a str> {
    let mut out = Vec::new();
    for name in names.rev() {
        let own = [name];
        let set = match shorthand_longhands(name) {
            [] => &own[..],
            longhands => longhands,
        };
        for longhand in set.iter().rev() {
            if !out.contains(longhand) {
                out.push(*longhand);
            }
        }
    }
    out.reverse();
    out
}

fn length_of(context: &Context, block: Block) -> usize {
    match block {
        Block::Inline(id) => read_dom(context, |dom| {
            dom.get(id).map_or(0, |n| {
                longhands_of(n.style().iter().map(|(name, _)| &**name)).len()
            })
        }),
        Block::Rule(id) => shared(context).borrow().cssom.decls(id).map_or(0, |decls| {
            longhands_of(decls.iter().map(|d| d.name.as_str())).len()
        }),
        Block::Computed(id, target) => computed_len(context, id, target),
    }
}

fn item_at(context: &Context, block: Block, at: usize) -> Option<String> {
    match block {
        Block::Inline(id) => read_dom(context, |dom| {
            let names = dom.get(id)?.style().iter().map(|(name, _)| &**name);
            longhands_of(names).get(at).map(|name| (*name).to_owned())
        }),
        Block::Rule(id) => shared(context).borrow().cssom.decls(id).and_then(|decls| {
            let names = decls.iter().map(|d| d.name.as_str());
            longhands_of(names).get(at).map(|name| (*name).to_owned())
        }),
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
    let name = crate::css::unaliased(name);
    if matches!(block, Block::Computed(..)) {
        return false;
    }
    let shorthand = is_cssom_shorthand(name);
    // Fast path: when neither a shorthand nor `all` is involved, avoid cloning the declaration list.
    if let Block::Inline(id) = block {
        let has_all = name == "all"
            || read_dom(context, |dom| {
                dom.get(id).is_some_and(|n| n.style_value("all").is_some())
            });
        if !has_all && !shorthand {
            return read_dom(context, |dom| {
                dom.get(id).is_some_and(|n| {
                    if n.style_value(name).is_some() {
                        return n.has_important(name);
                    }
                    parent_shorthands(name)
                        .iter()
                        .any(|&p| n.style_value(p).is_some() && n.has_important(p))
                })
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
    if shorthand {
        if let Some(direct) = list.iter().rev().find(|d| d.name == name) {
            return direct.important;
        }
        if let Some((_, imp)) = serialize_shorthand(name, &list) {
            return imp;
        }
        return false;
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

/// A property's value as kept, if it is declared (honoring `all` and CSSOM shorthands).
fn value_of(context: &Context, block: Block, name: &str) -> Option<String> {
    let name = crate::css::unaliased(name);
    if let Block::Computed(id, target) = block {
        return Some(computed_value(context, id, target, name.trim()));
    }
    let shorthand = is_cssom_shorthand(name);
    if let Block::Inline(id) = block {
        let has_all = name == "all"
            || read_dom(context, |dom| {
                dom.get(id).is_some_and(|n| n.style_value("all").is_some())
            });
        if !has_all && !shorthand {
            let direct = read_dom(context, |dom| {
                dom.get(id)
                    .and_then(|n| n.style_value(name))
                    .map(str::to_owned)
            });
            if direct.is_some() {
                return direct;
            }
            let parents = parent_shorthands(name);
            if parents.is_empty() {
                return None;
            }
            return read_dom(context, |dom| {
                if !dom.has_raw_inline_style() {
                    return None;
                }
                let node = dom.get(id)?;
                for &p in parents {
                    if let Some(raw) = node.style_value(p)
                        && let Some(pairs) = expand_shorthand(p, raw)
                        && let Some((_, val)) = pairs.into_iter().find(|(lh, _)| *lh == name)
                    {
                        return Some(val);
                    }
                }
                None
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
    if shorthand {
        // Any declaration before the last `all` is overridden by that `all` declaration.
        if let Some((all_idx, all_decl)) =
            list.iter().enumerate().rev().find(|(_, d)| d.name == "all")
            && affected_by_all(name)
        {
            let tail = &list[all_idx + 1..];
            if let Some(direct) = tail.iter().rev().find(|d| d.name == name) {
                return Some(direct.value.clone());
            }
            let mut effective: Vec<Decl> = tail.to_vec();
            for &lh in shorthand_longhands(name) {
                if !effective.iter().any(|d| d.name == lh) {
                    effective.push(Decl {
                        name: lh.to_owned(),
                        value: all_decl.value.clone(),
                        important: all_decl.important,
                    });
                }
            }
            return serialize_shorthand(name, &effective).map(|(text, _)| text);
        }
        if let Some(direct) = list.iter().rev().find(|d| d.name == name) {
            return Some(direct.value.clone());
        }
        return serialize_shorthand(name, &list).map(|(text, _)| text);
    }
    if affected_by_all(name)
        && let Some(d) = list
            .iter()
            .rev()
            .find(|d| d.name == name || d.name == "all")
    {
        return Some(d.value.clone());
    }
    if let Some(d) = list.iter().rev().find(|d| d.name == name) {
        return Some(d.value.clone());
    }
    let parents = parent_shorthands(name);
    if !parents.is_empty() {
        for d in list.iter().rev() {
            if parents.contains(&d.name.as_str())
                && let Some(pairs) = expand_shorthand(&d.name, &d.value)
                && let Some((_, val)) = pairs.into_iter().find(|(lh, _)| *lh == name)
            {
                return Some(val);
            }
        }
    }
    None
}

/// Lazily expands any unexpanded parent shorthand in a CSSOM rule before a child longhand is written.
fn expand_existing_rule_parent_shorthands(context: &mut Context, id: u32, longhand: &str) {
    let parents = parent_shorthands(longhand);
    if parents.is_empty() {
        return;
    }
    let state = shared(context);
    let mut state = state.borrow_mut();
    let mut changed = false;
    state.cssom.change_decls(id, |decls| {
        let mut i = 0;
        while i < decls.len() {
            if parents.contains(&decls[i].name.as_str())
                && let Some(pairs) = expand_shorthand(&decls[i].name, &decls[i].value)
            {
                let imp = decls[i].important;
                decls.remove(i);
                for (lh, lv) in pairs {
                    decls.retain(|d| d.name != lh);
                    decls.push(Decl {
                        name: lh.to_owned(),
                        value: lv,
                        important: imp,
                    });
                }
                changed = true;
                continue;
            }
            i += 1;
        }
    });
    if changed {
        state.touch();
    }
}

/// Sets a property (`value` empty: takes it out). A set property goes last, as CSSOM's "set a
/// CSS declaration" puts it.
fn put(context: &mut Context, block: Block, name: &str, value: &str, important: bool) {
    let name = crate::css::unaliased(name);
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
    if is_cssom_shorthand(name) {
        let lhs = shorthand_longhands(name);
        if value.is_empty() {
            match block {
                Block::Inline(id) => with_dom(context, |dom| {
                    let mut remove = Vec::with_capacity(lhs.len() + 1);
                    remove.push(name);
                    remove.extend_from_slice(lhs);
                    dom.set_style_batch(id, &remove, &[], false);
                }),
                Block::Rule(id) => {
                    let state = shared(context);
                    let mut state = state.borrow_mut();
                    state.cssom.change_decls(id, |decls| {
                        decls.retain(|d| d.name != name && !lhs.contains(&d.name.as_str()));
                    });
                    state.touch();
                }
                Block::Computed(..) => {}
            }
            return;
        }
        if let Some(pairs) = expand_shorthand(name, value) {
            match block {
                Block::Inline(id) => with_dom(context, |dom| {
                    dom.set_style_batch(id, &[name], &pairs, important);
                }),
                Block::Rule(id) => {
                    let state = shared(context);
                    let mut state = state.borrow_mut();
                    state.cssom.change_decls(id, |decls| {
                        decls.retain(|d| d.name != name && !lhs.contains(&d.name.as_str()));
                        for (lh, lv) in &pairs {
                            decls.push(Decl {
                                name: (*lh).to_owned(),
                                value: lv.clone(),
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
        // Unexpanded shorthand (e.g. `var()` or system font keyword): clear old longhands and keep shorthand.
        match block {
            Block::Inline(id) => with_dom(context, |dom| {
                dom.set_style_batch(id, lhs, &[(name, value.to_owned())], important);
            }),
            Block::Rule(id) => {
                let state = shared(context);
                let mut state = state.borrow_mut();
                state.cssom.change_decls(id, |decls| {
                    decls.retain(|d| d.name != name && !lhs.contains(&d.name.as_str()));
                    decls.push(Decl {
                        name: name.to_owned(),
                        value: value.to_owned(),
                        important,
                    });
                });
                state.touch();
            }
            Block::Computed(..) => {}
        }
        return;
    }
    match block {
        Block::Inline(id) => with_dom(context, |dom| {
            if dom.has_raw_inline_style() {
                let parents = parent_shorthands(name);
                if !parents.is_empty()
                    && let Some(node) = dom.get(id)
                    && parents.iter().any(|&p| node.style_value(p).is_some())
                {
                    let to_expand: Vec<(String, String, bool)> = parents
                        .iter()
                        .filter_map(|&p| {
                            let v = node.style_value(p)?;
                            Some((p.to_owned(), v.to_owned(), node.has_important(p)))
                        })
                        .collect();
                    for (p, v, imp) in to_expand {
                        if let Some(pairs) = expand_shorthand(&p, &v) {
                            dom.set_style_important(id, &p, "", false);
                            for (lh, lv) in pairs {
                                dom.set_style_important(id, lh, &lv, imp);
                            }
                        }
                    }
                }
            }
            dom.set_style_important(id, name, value, important)
        }),
        Block::Rule(id) => {
            expand_existing_rule_parent_shorthands(context, id, name);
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
        Block::Inline(id) => {
            let empty = read_dom(context, |dom| {
                dom.get(id).is_none_or(|n| n.style().is_empty())
            });
            if empty {
                String::new()
            } else {
                crate::cssom::declarations_text(&entries(context, block))
            }
        }
        Block::Rule(_) => crate::cssom::declarations_text(&entries(context, block)),
        Block::Computed(..) => String::new(),
    }
}

fn upsert_decl(out: &mut Vec<Decl>, prop: &str, val: &str, imp: bool) {
    if let Some(pos) = out.iter().position(|d| d.name == prop) {
        if out[pos].important && !imp {
            return;
        }
        out.remove(pos);
    }
    out.push(Decl {
        name: prop.to_owned(),
        value: val.to_owned(),
        important: imp,
    });
}

fn apply_decl_into_vec(out: &mut Vec<Decl>, name: &str, value: &str, important: bool) {
    let name = crate::css::unaliased(name);
    if name == "all" {
        if !is_css_wide_keyword(value) {
            return;
        }
        let lower = value.trim().to_ascii_lowercase();
        out.retain(|d| {
            if d.name == "all" || affected_by_all(&d.name) {
                d.important && !important
            } else {
                true
            }
        });
        out.push(Decl {
            name: "all".to_owned(),
            value: lower,
            important,
        });
        return;
    }
    if is_cssom_shorthand(name) {
        let lhs = shorthand_longhands(name);
        if let Some(pairs) = expand_shorthand(name, value) {
            if let Some(pos) = out.iter().position(|d| d.name == name)
                && (!out[pos].important || important)
            {
                out.remove(pos);
            }
            for (lh, lv) in pairs {
                upsert_decl(out, lh, &lv, important);
            }
        } else {
            out.retain(|d| !(lhs.contains(&d.name.as_str()) && (!d.important || important)));
            upsert_decl(out, name, value, important);
        }
        return;
    }
    upsert_decl(out, name, value, important);
}

fn set_css_text(context: &mut Context, block: Block, text: &str) {
    match block {
        Block::Inline(id) => {
            let trimmed = text.trim();
            let mut decls: Vec<Decl> = Vec::new();
            if !trimmed.is_empty() {
                for decl in crate::cssom::split_declarations(trimmed) {
                    let name = if decl.name.starts_with("--") {
                        decl.name
                    } else {
                        decl.name.to_ascii_lowercase()
                    };
                    if let Some(checked) = checked_value_str(&name, &decl.value) {
                        apply_decl_into_vec(&mut decls, &name, checked, decl.important);
                    }
                }
            }
            let style: Vec<(String, String)> = decls
                .iter()
                .map(|d| (d.name.clone(), d.value.clone()))
                .collect();
            let important: Vec<String> = decls
                .iter()
                .filter(|d| d.important)
                .map(|d| d.name.clone())
                .collect();
            with_dom(context, |dom| {
                dom.replace_inline_style(id, style, important)
            });
        }
        Block::Rule(id) => {
            let parsed = {
                let state = shared(context);
                let state = state.borrow();
                state.cssom.rule_declarations(id, text)
            };
            let mut decls: Vec<Decl> = Vec::new();
            for decl in parsed {
                apply_decl_into_vec(&mut decls, &decl.name, &decl.value, decl.important);
            }
            let state = shared(context);
            let mut state = state.borrow_mut();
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
        if (!priority.is_empty() && !priority.eq_ignore_ascii_case("important"))
            || !matches!(crate::css::split_important(&value), Some((_, false)))
        {
            return Ok(JsValue::undefined());
        }
        // White space is a value of a custom property's; only nothing at all takes one out.
        if value.is_empty() || (value.trim().is_empty() && !name.starts_with("--")) {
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

struct StyleProperties;

pub(super) fn install_logical_longhands(
    context: &mut Context,
    prototype: &JsObject,
) -> JsResult<()> {
    for property in crate::css::supports::logical_longhands() {
        let key = JsString::from(property);
        let get = closure(
            context,
            &format!("get {property}"),
            0,
            |this, _, key: &JsString, context| {
                let object = this
                    .as_object()
                    .ok_or_else(|| type_error("Illegal invocation"))?;
                Ok(StyleProperties::get_named(&object, key, context)?.unwrap_or_default())
            },
            key.clone(),
        );
        let set = closure(
            context,
            &format!("set {property}"),
            1,
            |this, args, key: &JsString, context| {
                let object = this
                    .as_object()
                    .ok_or_else(|| type_error("Illegal invocation"))?;
                StyleProperties::set_named(&object, key, arg(args, 0), context)?;
                Ok(JsValue::undefined())
            },
            key.clone(),
        );
        prototype.define_property_or_throw(
            key,
            PropertyDescriptor::builder()
                .get(get)
                .set(set)
                .enumerable(true)
                .configurable(true),
            context,
        )?;
    }
    Ok(())
}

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
            } else if matches!(crate::css::split_important(value), Some((_, false))) {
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

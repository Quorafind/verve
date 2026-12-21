//! Rules written out as CSSOM writes them (§ 6.7.2, "serialize a CSS rule"): what `cssText`
//! answers, and the text the cascade reads for a sheet a script changed.

use super::media_text::media_text;
use super::selector_text::{serialize_identifier, serialize_string};
use super::{Body, Cssom, Decl, Id, shown_value};

/// A declaration block written out: `color: red; margin: 0px !important;`.
pub(crate) fn declarations_text(decls: &[Decl]) -> String {
    decls
        .iter()
        .map(|decl| {
            let value = if decl.name.starts_with("--") {
                decl.value.clone()
            } else {
                shown_value(&decl.name, &decl.value)
            };
            let important = if decl.important { " !important" } else { "" };
            format!("{}: {value}{important};", decl.name)
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `head { decls }`, or `head { }` for none.
fn with_block(head: &str, decls: &[Decl]) -> String {
    if decls.is_empty() {
        return format!("{head} {{ }}");
    }
    format!("{head} {{ {} }}", declarations_text(decls))
}

/// `head {`, each rule on its own line two spaces in, then `}`.
fn group(store: &Cssom, head: &str, rules: &[Id]) -> String {
    let mut out = format!("{head} {{");
    for rule in rules {
        let text = rule_text(store, *rule);
        if !text.is_empty() {
            out.push_str("\n  ");
            out.push_str(&text);
        }
    }
    out.push_str("\n}");
    out
}

/// A name written as an identifier when it reads as one, else as a string.
fn name_text(name: &str) -> String {
    let digit_first = |s: &str| s.starts_with(|c: char| c.is_ascii_digit());
    let ident =
        !(name.is_empty() || digit_first(name) || name.strip_prefix('-').is_some_and(digit_first))
            && name
                .chars()
                .all(|c| c.is_alphanumeric() || c == '-' || c == '_' || !c.is_ascii());
    if ident {
        serialize_identifier(name)
    } else {
        serialize_string(name)
    }
}

#[allow(clippy::too_many_lines)]
pub(super) fn rule_text(store: &Cssom, id: Id) -> String {
    let Some(rule) = store.rule(id) else {
        return String::new();
    };
    match &rule.body {
        Body::Style {
            selector,
            decls,
            rules,
        } => {
            if rules.is_empty() {
                return with_block(selector, decls);
            }
            let mut out = format!("{selector} {{");
            if !decls.is_empty() {
                out.push_str("\n  ");
                out.push_str(&declarations_text(decls));
            }
            for rule in rules {
                let text = rule_text(store, *rule);
                if !text.is_empty() {
                    out.push_str("\n  ");
                    out.push_str(&text);
                }
            }
            out.push_str("\n}");
            out
        }
        Body::FontFeatureValues {
            families,
            font_display,
            values,
        } => {
            let mut parts = Vec::new();
            if let Some(display) = font_display {
                parts.push(format!("font-display: {display};"));
            }
            for (kind, entries) in super::FEATURE_KINDS.iter().zip(values) {
                if entries.is_empty() {
                    continue;
                }
                let inner: Vec<String> = entries
                    .iter()
                    .map(|(name, numbers)| {
                        let numbers: Vec<String> = numbers.iter().map(u32::to_string).collect();
                        format!("{}: {};", serialize_identifier(name), numbers.join(" "))
                    })
                    .collect();
                parts.push(format!("@{kind} {{ {} }}", inner.join(" ")));
            }
            let families = families.join(", ");
            if parts.is_empty() {
                format!("@font-feature-values {families} {{ }}")
            } else {
                format!("@font-feature-values {families} {{ {} }}", parts.join(" "))
            }
        }
        Body::Import {
            href,
            modifiers,
            layer,
            supports,
            media,
        } => {
            let mut out = format!("@import url({}", serialize_string(href));
            for modifier in modifiers {
                out.push(' ');
                out.push_str(modifier);
            }
            out.push(')');
            match layer.as_deref() {
                Some("") => out.push_str(" layer"),
                Some(name) => out.push_str(&format!(" layer({name})")),
                None => {}
            }
            if let Some(condition) = supports {
                out.push_str(&format!(" supports({condition})"));
            }
            if !media.is_empty() {
                out.push(' ');
                out.push_str(&media_text(media));
            }
            out.push(';');
            out
        }
        Body::Namespace { prefix, uri } => {
            if prefix.is_empty() {
                format!("@namespace url({});", serialize_string(uri))
            } else {
                format!(
                    "@namespace {} url({});",
                    serialize_identifier(prefix),
                    serialize_string(uri)
                )
            }
        }
        Body::Media { media, rules } => {
            group(store, &format!("@media {}", media_text(media)), rules)
        }
        Body::Supports { condition, rules } => {
            group(store, &format!("@supports {condition}"), rules)
        }
        Body::Container { condition, rules } => {
            group(store, &format!("@container {condition}"), rules)
        }
        Body::LayerBlock { name, rules } => {
            if name.is_empty() {
                group(store, "@layer", rules)
            } else {
                group(store, &format!("@layer {name}"), rules)
            }
        }
        Body::LayerStatement { names } => format!("@layer {};", names.join(", ")),
        Body::Scope { start, end, rules } => {
            let mut head = "@scope".to_owned();
            if let Some(start) = start {
                head.push_str(&format!(" ({start})"));
            }
            if let Some(end) = end {
                head.push_str(&format!(" to ({end})"));
            }
            group(store, &head, rules)
        }
        Body::StartingStyle { rules } => group(store, "@starting-style", rules),
        Body::FontFace { decls } => with_block("@font-face", decls),
        Body::Page { selector, decls } => {
            if selector.is_empty() {
                with_block("@page", decls)
            } else {
                with_block(&format!("@page {selector}"), decls)
            }
        }
        Body::Keyframes { name, rules } => {
            group(store, &format!("@keyframes {}", name_text(name)), rules)
        }
        Body::Keyframe { keys, decls } => with_block(&keys.join(", "), decls),
        Body::CounterStyle { name, decls } => with_block(
            &format!("@counter-style {}", serialize_identifier(name)),
            decls,
        ),
        Body::Property { name, decls } => {
            with_block(&format!("@property {}", serialize_identifier(name)), decls)
        }
        Body::FontPaletteValues { name, decls } => with_block(
            &format!("@font-palette-values {}", serialize_identifier(name)),
            decls,
        ),
        Body::NestedDeclarations { decls } => declarations_text(decls),
    }
}

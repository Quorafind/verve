//! `CSSRule` and each kind of rule under it: their accessors, methods and constants.

use boa_engine::property::PropertyDescriptor;
use boa_engine::{Context, JsObject, JsResult, JsString, JsValue, js_string};
use verve::native::{self, arg, arg_text, js_text};

use super::lists::set_media_text;
use super::sheets::imported_sheet;
use super::{
    changed, delete_from, insert_into, media_list, read_rule, refusal, rule_list, rule_object,
    rule_of, rule_style, sheet_object, sync_rules, text_or_null, with_cssom,
};
use crate::bind::{Accessor, Method};
use crate::cssom::{Body, media_text};

pub(super) const RULE_ACCESSORS: &[Accessor] = &[
    (
        "type",
        Some(|this, _, cx| Ok(read_rule(this, cx, Body::type_code)?.into())),
        None,
    ),
    (
        "cssText",
        Some(|this, _, cx| {
            let id = rule_of(this)?;
            Ok(js_text(&with_cssom(cx, |c| c.css_text(id))))
        }),
        Some(|_, _, _| Ok(JsValue::undefined())),
    ),
    (
        "parentRule",
        Some(|this, _, cx| {
            let id = rule_of(this)?;
            Ok(match with_cssom(cx, |c| c.parent_rule(id)) {
                Some(parent) => rule_object(cx, parent),
                None => JsValue::null(),
            })
        }),
        None,
    ),
    (
        "parentStyleSheet",
        Some(|this, _, cx| {
            let id = rule_of(this)?;
            Ok(match with_cssom(cx, |c| c.sheet_of(id)) {
                Some(sheet) => sheet_object(cx, sheet),
                None => JsValue::null(),
            })
        }),
        None,
    ),
];

/// `CSSRule`'s constants, on the interface and its prototype.
const RULE_TYPES: &[(&str, u32)] = &[
    ("STYLE_RULE", 1),
    ("CHARSET_RULE", 2),
    ("IMPORT_RULE", 3),
    ("MEDIA_RULE", 4),
    ("FONT_FACE_RULE", 5),
    ("PAGE_RULE", 6),
    ("KEYFRAMES_RULE", 7),
    ("KEYFRAME_RULE", 8),
    ("MARGIN_RULE", 9),
    ("NAMESPACE_RULE", 10),
    ("COUNTER_STYLE_RULE", 11),
    ("SUPPORTS_RULE", 12),
    ("FONT_FEATURE_VALUES_RULE", 14),
];

pub(super) const GROUPING_ACCESSORS: &[Accessor] = &[(
    "cssRules",
    Some(|this, _, cx| rule_list(cx, rule_of(this)?)),
    None,
)];

pub(super) const GROUPING_METHODS: &[Method] = &[
    ("insertRule", 1, |this, args, cx| {
        insert_into(rule_of(this)?, args, "insertRule", cx)
    }),
    ("deleteRule", 1, |this, args, cx| {
        delete_from(rule_of(this)?, args, "deleteRule", cx)
    }),
];

/// `style` of a rule with declarations; setting it sets its `cssText`.
const STYLE_ACCESSOR: Accessor = (
    "style",
    Some(|this, _, cx| rule_style(cx, rule_of(this)?)),
    Some(|this, args, cx| {
        let style = rule_style(cx, rule_of(this)?)?;
        if let Some(style) = style.as_object() {
            let text = arg(args, 0).to_string(cx)?;
            style.set(js_string!("cssText"), text, true, cx)?;
        }
        Ok(JsValue::undefined())
    }),
);

/// `selectorText` of a style rule or a page rule.
const SELECTOR_ACCESSOR: Accessor = (
    "selectorText",
    Some(|this, _, cx| {
        read_rule(this, cx, |body| match body {
            Body::Style { selector, .. } | Body::Page { selector, .. } => js_text(selector),
            _ => js_text(""),
        })
    }),
    Some(|this, args, cx| {
        let id = rule_of(this)?;
        let text = arg_text(args, 0, cx)?;
        with_cssom(cx, |c| c.set_selector(id, &text));
        changed(cx);
        Ok(JsValue::undefined())
    }),
);

pub(super) const STYLE_RULE_ACCESSORS: &[Accessor] = &[SELECTOR_ACCESSOR, STYLE_ACCESSOR];
pub(super) const PAGE_RULE_ACCESSORS: &[Accessor] = &[SELECTOR_ACCESSOR, STYLE_ACCESSOR];
pub(super) const DECLARATIONS_ACCESSORS: &[Accessor] = &[STYLE_ACCESSOR];

pub(super) const CONDITION_ACCESSORS: &[Accessor] = &[(
    "conditionText",
    Some(|this, _, cx| {
        read_rule(this, cx, |body| match body {
            Body::Media { media, .. } => js_text(&media_text(media)),
            Body::Supports { condition, .. } | Body::Container { condition, .. } => {
                js_text(condition)
            }
            _ => js_text(""),
        })
    }),
    None,
)];

pub(super) const MEDIA_RULE_ACCESSORS: &[Accessor] = &[(
    "media",
    Some(|this, _, cx| media_list(cx, rule_of(this)?)),
    Some(|this, args, cx| {
        let owner = rule_of(this)?;
        let text = arg_text(args, 0, cx)?;
        set_media_text(owner, &text, cx)
    }),
)];

/// A container rule's name and query: `@container sidebar (min-width: 0)`.
fn container_parts(condition: &str) -> (String, String) {
    let first = condition.split_whitespace().next().unwrap_or_default();
    let named = !first.is_empty()
        && !first.starts_with('(')
        && !first.eq_ignore_ascii_case("not")
        && !first.contains('(');
    if named {
        (first.to_owned(), condition[first.len()..].trim().to_owned())
    } else {
        (String::new(), condition.to_owned())
    }
}

pub(super) const CONTAINER_RULE_ACCESSORS: &[Accessor] = &[
    (
        "containerName",
        Some(|this, _, cx| {
            read_rule(this, cx, |body| match body {
                Body::Container { condition, .. } => js_text(&container_parts(condition).0),
                _ => js_text(""),
            })
        }),
        None,
    ),
    (
        "containerQuery",
        Some(|this, _, cx| {
            read_rule(this, cx, |body| match body {
                Body::Container { condition, .. } => js_text(&container_parts(condition).1),
                _ => js_text(""),
            })
        }),
        None,
    ),
];

pub(super) const IMPORT_RULE_ACCESSORS: &[Accessor] = &[
    (
        "href",
        Some(|this, _, cx| {
            read_rule(this, cx, |body| match body {
                Body::Import { href, .. } => js_text(href),
                _ => js_text(""),
            })
        }),
        None,
    ),
    (
        "media",
        Some(|this, _, cx| media_list(cx, rule_of(this)?)),
        Some(|this, args, cx| {
            let owner = rule_of(this)?;
            let text = arg_text(args, 0, cx)?;
            set_media_text(owner, &text, cx)
        }),
    ),
    (
        "styleSheet",
        Some(|this, _, cx| {
            let rule = rule_of(this)?;
            Ok(imported_sheet(cx, rule))
        }),
        None,
    ),
    (
        "layerName",
        Some(|this, _, cx| {
            read_rule(this, cx, |body| match body {
                Body::Import { layer, .. } => text_or_null(layer.as_deref()),
                _ => JsValue::null(),
            })
        }),
        None,
    ),
    (
        "supportsText",
        Some(|this, _, cx| {
            read_rule(this, cx, |body| match body {
                Body::Import { supports, .. } => text_or_null(supports.as_deref()),
                _ => JsValue::null(),
            })
        }),
        None,
    ),
];

pub(super) const NAMESPACE_RULE_ACCESSORS: &[Accessor] = &[
    (
        "namespaceURI",
        Some(|this, _, cx| {
            read_rule(this, cx, |body| match body {
                Body::Namespace { uri, .. } => js_text(uri),
                _ => js_text(""),
            })
        }),
        None,
    ),
    (
        "prefix",
        Some(|this, _, cx| {
            read_rule(this, cx, |body| match body {
                Body::Namespace { prefix, .. } => js_text(prefix),
                _ => js_text(""),
            })
        }),
        None,
    ),
];

/// The name of a rule that has one: a keyframes', a layer's, a counter style's…
fn rule_name(body: &Body) -> JsValue {
    match body {
        Body::Keyframes { name, .. }
        | Body::LayerBlock { name, .. }
        | Body::CounterStyle { name, .. }
        | Body::Property { name, .. }
        | Body::FontPaletteValues { name, .. } => js_text(name),
        _ => js_text(""),
    }
}

const NAME_ACCESSOR: Accessor = (
    "name",
    Some(|this, _, cx| read_rule(this, cx, rule_name)),
    None,
);

pub(super) const LAYER_STATEMENT_ACCESSORS: &[Accessor] = &[(
    "nameList",
    Some(|this, _, cx| {
        let names = read_rule(this, cx, |body| match body {
            Body::LayerStatement { names } => names.clone(),
            _ => Vec::new(),
        })?;
        let array = native::array(cx, names.iter().map(|n| js_text(n)).collect());
        if let Some(object) = array.as_object() {
            object.set_integrity_level(boa_engine::object::IntegrityLevel::Frozen, cx)?;
        }
        Ok(array)
    }),
    None,
)];

pub(super) const SCOPE_RULE_ACCESSORS: &[Accessor] = &[
    (
        "start",
        Some(|this, _, cx| {
            read_rule(this, cx, |body| match body {
                Body::Scope { start, .. } => text_or_null(start.as_deref()),
                _ => JsValue::null(),
            })
        }),
        None,
    ),
    (
        "end",
        Some(|this, _, cx| {
            read_rule(this, cx, |body| match body {
                Body::Scope { end, .. } => text_or_null(end.as_deref()),
                _ => JsValue::null(),
            })
        }),
        None,
    ),
];

pub(super) const KEYFRAMES_ACCESSORS: &[Accessor] = &[
    (
        "name",
        Some(|this, _, cx| read_rule(this, cx, rule_name)),
        Some(|this, args, cx| {
            let id = rule_of(this)?;
            let name = arg_text(args, 0, cx)?;
            with_cssom(cx, |c| c.set_keyframes_name(id, &name));
            changed(cx);
            Ok(JsValue::undefined())
        }),
    ),
    (
        "cssRules",
        Some(|this, _, cx| rule_list(cx, rule_of(this)?)),
        None,
    ),
    (
        "length",
        Some(|this, _, cx| {
            let id = rule_of(this)?;
            Ok((with_cssom(cx, |c| c.children(id).map_or(0, Vec::len)) as u32).into())
        }),
        None,
    ),
];

pub(super) const KEYFRAMES_METHODS: &[Method] = &[
    ("appendRule", 1, |this, args, cx| {
        let id = rule_of(this)?;
        let text = arg_text(args, 0, cx)?;
        with_cssom(cx, |c| c.append_keyframe(id, &text));
        sync_rules(cx, id)?;
        changed(cx);
        Ok(JsValue::undefined())
    }),
    ("deleteRule", 1, |this, args, cx| {
        let id = rule_of(this)?;
        let key = arg_text(args, 0, cx)?;
        with_cssom(cx, |c| c.delete_keyframe(id, &key));
        sync_rules(cx, id)?;
        changed(cx);
        Ok(JsValue::undefined())
    }),
    ("findRule", 1, |this, args, cx| {
        let id = rule_of(this)?;
        let key = arg_text(args, 0, cx)?;
        Ok(match with_cssom(cx, |c| c.find_keyframe(id, &key)) {
            Some(found) => rule_object(cx, found),
            None => JsValue::null(),
        })
    }),
];

pub(super) const KEYFRAME_ACCESSORS: &[Accessor] = &[
    (
        "keyText",
        Some(|this, _, cx| {
            read_rule(this, cx, |body| match body {
                Body::Keyframe { keys, .. } => js_text(&keys.join(", ")),
                _ => js_text(""),
            })
        }),
        Some(|this, args, cx| {
            let id = rule_of(this)?;
            let text = arg_text(args, 0, cx)?;
            with_cssom(cx, |c| c.set_key_text(id, &text)).map_err(|r| refusal(cx, r, "keyText"))?;
            changed(cx);
            Ok(JsValue::undefined())
        }),
    ),
    STYLE_ACCESSOR,
];

/// A descriptor of a rule's block by its name: `""` when it is not given.
fn descriptor(this: &JsValue, name: &str, context: &Context) -> JsResult<JsValue> {
    read_rule(this, context, |body| {
        body.decls()
            .and_then(|decls| decls.iter().find(|d| d.name == name))
            .map_or(js_text(""), |d| js_text(&d.value))
    })
}

pub(super) const COUNTER_STYLE_ACCESSORS: &[Accessor] = &[
    NAME_ACCESSOR,
    (
        "system",
        Some(|this, _, cx| descriptor(this, "system", cx)),
        None,
    ),
    (
        "symbols",
        Some(|this, _, cx| descriptor(this, "symbols", cx)),
        None,
    ),
    (
        "additiveSymbols",
        Some(|this, _, cx| descriptor(this, "additive-symbols", cx)),
        None,
    ),
    (
        "negative",
        Some(|this, _, cx| descriptor(this, "negative", cx)),
        None,
    ),
    (
        "prefix",
        Some(|this, _, cx| descriptor(this, "prefix", cx)),
        None,
    ),
    (
        "suffix",
        Some(|this, _, cx| descriptor(this, "suffix", cx)),
        None,
    ),
    (
        "range",
        Some(|this, _, cx| descriptor(this, "range", cx)),
        None,
    ),
    ("pad", Some(|this, _, cx| descriptor(this, "pad", cx)), None),
    (
        "speakAs",
        Some(|this, _, cx| descriptor(this, "speak-as", cx)),
        None,
    ),
    (
        "fallback",
        Some(|this, _, cx| descriptor(this, "fallback", cx)),
        None,
    ),
];

pub(super) const PROPERTY_RULE_ACCESSORS: &[Accessor] = &[
    NAME_ACCESSOR,
    (
        "syntax",
        Some(|this, _, cx| {
            let text = descriptor(this, "syntax", cx)?
                .to_string(cx)?
                .to_std_string_escaped();
            let text = text
                .strip_prefix('"')
                .and_then(|t| t.strip_suffix('"'))
                .map(str::to_owned)
                .unwrap_or(text);
            Ok(js_text(&text))
        }),
        None,
    ),
    (
        "inherits",
        Some(|this, _, cx| {
            let text = descriptor(this, "inherits", cx)?
                .to_string(cx)?
                .to_std_string_escaped();
            Ok(text.trim().eq_ignore_ascii_case("true").into())
        }),
        None,
    ),
    (
        "initialValue",
        Some(|this, _, cx| {
            read_rule(this, cx, |body| {
                body.decls()
                    .and_then(|decls| decls.iter().find(|d| d.name == "initial-value"))
                    .map_or(JsValue::null(), |d| js_text(&d.value))
            })
        }),
        None,
    ),
];

pub(super) const PALETTE_RULE_ACCESSORS: &[Accessor] = &[
    NAME_ACCESSOR,
    (
        "fontFamily",
        Some(|this, _, cx| descriptor(this, "font-family", cx)),
        None,
    ),
    (
        "basePalette",
        Some(|this, _, cx| descriptor(this, "base-palette", cx)),
        None,
    ),
    (
        "overrideColors",
        Some(|this, _, cx| descriptor(this, "override-colors", cx)),
        None,
    ),
];

pub(super) const LAYER_BLOCK_ACCESSORS: &[Accessor] = &[NAME_ACCESSOR];

/// Puts `CSSRule`'s constants on its interface object and prototype.
pub(super) fn rule_constants(
    constructor: &JsObject,
    prototype: &JsObject,
    context: &mut Context,
) -> JsResult<()> {
    for (name, value) in RULE_TYPES {
        for target in [constructor, prototype] {
            target.define_property_or_throw(
                JsString::from(*name),
                PropertyDescriptor::builder()
                    .value(*value)
                    .writable(false)
                    .enumerable(true)
                    .configurable(false),
                context,
            )?;
        }
    }
    Ok(())
}

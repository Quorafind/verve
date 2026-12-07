//! `@font-feature-values`: the maps of `CSSFontFeatureValuesRule`, one per kind of block.

use boa_engine::{Context, JsResult, JsValue};
use verve::native::{self, arg, arg_text, js_text, list_of, type_error};

use super::{cached, changed, read_rule, remember, rule_of, with_cssom};
use crate::bind::{Accessor, Kind, Method, dom_error, handle_of, native_instance};
use crate::cssom::{Body, Id};

/// How many numbers a name in each kind of block may have.
const FEATURE_MAP_LIMITS: [usize; 7] = [1, 1, 1, 1, 2, usize::MAX, 1];

/// The map of the `kind`-th block of the `@font-feature-values` rule `rule`: one object each.
fn feature_map(context: &mut Context, rule: Id, kind: usize) -> JsValue {
    let id = rule.wrapping_mul(8) | kind as u32;
    let facet = 8;
    if let Some(object) = cached(context, facet, id) {
        return object.into();
    }
    let map = native_instance(context, "CSSFontFeatureValuesMap", Kind::FeatureMap, id);
    remember(context, facet, id, &map);
    map.into()
}

fn map_of(this: &JsValue) -> JsResult<(Id, usize)> {
    let id = handle_of(this, Kind::FeatureMap)
        .ok_or_else(|| type_error("Illegal invocation: not a CSSFontFeatureValuesMap"))?;
    Ok((id / 8, (id % 8) as usize))
}

fn feature_entries(this: &JsValue, context: &Context) -> JsResult<crate::cssom::FeatureValues> {
    let (rule, kind) = map_of(this)?;
    Ok(with_cssom(context, |c| c.feature_values(rule, kind)))
}

fn numbers_value(context: &mut Context, numbers: &[u32]) -> JsValue {
    native::array(context, numbers.iter().map(|n| JsValue::from(*n)).collect())
}

/// The map's entries as `[name, numbers]` pairs, keys or values, iterated as an array is.
fn feature_iterator(this: &JsValue, which: u8, context: &mut Context) -> JsResult<JsValue> {
    let entries = feature_entries(this, context)?;
    let items: Vec<JsValue> = entries
        .iter()
        .map(|(name, numbers)| match which {
            0 => js_text(name),
            1 => numbers_value(context, numbers),
            _ => {
                let numbers = numbers_value(context, numbers);
                native::array(context, vec![js_text(name), numbers])
            }
        })
        .collect();
    let array = native::array(context, items);
    crate::bind::call_method(&array, "values", &[], context)
}

pub(super) const FEATURE_MAP_ACCESSORS: &[Accessor] = &[(
    "size",
    Some(|this, _, cx| Ok((feature_entries(this, cx)?.len() as u32).into())),
    None,
)];

pub(super) const FEATURE_MAP_METHODS: &[Method] = &[
    ("get", 1, |this, args, cx| {
        let name = arg_text(args, 0, cx)?;
        let entries = feature_entries(this, cx)?;
        Ok(match entries.iter().find(|(known, _)| *known == name) {
            Some((_, numbers)) => numbers_value(cx, numbers),
            None => JsValue::undefined(),
        })
    }),
    ("has", 1, |this, args, cx| {
        let name = arg_text(args, 0, cx)?;
        Ok(feature_entries(this, cx)?
            .iter()
            .any(|(known, _)| *known == name)
            .into())
    }),
    ("set", 2, |this, args, cx| {
        let (rule, kind) = map_of(this)?;
        let name = arg_text(args, 0, cx)?;
        let value = arg(args, 1);
        let numbers: Vec<u32> = if value.is_object() {
            list_of(&value, cx)?
                .iter()
                .map(|n| n.to_u32(cx))
                .collect::<JsResult<_>>()?
        } else {
            vec![value.to_u32(cx)?]
        };
        if numbers.is_empty() || numbers.len() > FEATURE_MAP_LIMITS[kind] {
            return Err(dom_error(
                cx,
                "Too many values for this feature.",
                "InvalidAccessError",
            ));
        }
        with_cssom(cx, |c| {
            c.change_feature_values(rule, kind, |entries| {
                match entries.iter_mut().find(|(known, _)| *known == name) {
                    Some(entry) => entry.1 = numbers,
                    None => entries.push((name, numbers)),
                }
            })
        });
        changed(cx);
        Ok(this.clone())
    }),
    ("delete", 1, |this, args, cx| {
        let (rule, kind) = map_of(this)?;
        let name = arg_text(args, 0, cx)?;
        let removed = with_cssom(cx, |c| {
            c.change_feature_values(rule, kind, |entries| {
                let before = entries.len();
                entries.retain(|(known, _)| *known != name);
                entries.len() != before
            })
        })
        .unwrap_or(false);
        changed(cx);
        Ok(removed.into())
    }),
    ("clear", 0, |this, _, cx| {
        let (rule, kind) = map_of(this)?;
        with_cssom(cx, |c| c.change_feature_values(rule, kind, Vec::clear));
        changed(cx);
        Ok(JsValue::undefined())
    }),
    ("forEach", 1, |this, args, cx| {
        let callback = arg(args, 0);
        let Some(callback) = callback.as_callable() else {
            return Err(type_error(
                "CSSFontFeatureValuesMap.forEach: not a function",
            ));
        };
        for (name, numbers) in feature_entries(this, cx)? {
            let numbers = numbers_value(cx, &numbers);
            callback.call(&arg(args, 1), &[numbers, js_text(&name), this.clone()], cx)?;
        }
        Ok(JsValue::undefined())
    }),
    ("keys", 0, |this, _, cx| feature_iterator(this, 0, cx)),
    ("values", 0, |this, _, cx| feature_iterator(this, 1, cx)),
    ("entries", 0, |this, _, cx| feature_iterator(this, 2, cx)),
];

pub(super) const FEATURE_VALUES_ACCESSORS: &[Accessor] = &[
    (
        "fontFamily",
        Some(|this, _, cx| {
            read_rule(this, cx, |body| match body {
                Body::FontFeatureValues { families, .. } => js_text(&families.join(", ")),
                _ => js_text(""),
            })
        }),
        Some(|this, args, cx| {
            let id = rule_of(this)?;
            let text = arg_text(args, 0, cx)?;
            with_cssom(cx, |c| c.set_feature_families(id, &text));
            changed(cx);
            Ok(JsValue::undefined())
        }),
    ),
    (
        "swash",
        Some(|this, _, cx| Ok(feature_map(cx, rule_of(this)?, 0))),
        None,
    ),
    (
        "stylistic",
        Some(|this, _, cx| Ok(feature_map(cx, rule_of(this)?, 1))),
        None,
    ),
    (
        "ornaments",
        Some(|this, _, cx| Ok(feature_map(cx, rule_of(this)?, 2))),
        None,
    ),
    (
        "annotation",
        Some(|this, _, cx| Ok(feature_map(cx, rule_of(this)?, 3))),
        None,
    ),
    (
        "characterVariant",
        Some(|this, _, cx| Ok(feature_map(cx, rule_of(this)?, 4))),
        None,
    ),
    (
        "styleset",
        Some(|this, _, cx| Ok(feature_map(cx, rule_of(this)?, 5))),
        None,
    ),
    (
        "historicalForms",
        Some(|this, _, cx| Ok(feature_map(cx, rule_of(this)?, 6))),
        None,
    ),
];

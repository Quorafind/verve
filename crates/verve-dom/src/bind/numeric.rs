//! `valueAsNumber`, `valueAsDate`, `stepUp()` and `stepDown()` of `<input>`, over
//! [`crate::controls::stepping`].

use boa_engine::object::builtins::JsDate;
use boa_engine::{Context, JsResult, JsValue};
use verve::native::{arg, type_error};

use super::node::{read_dom, with_dom};
use super::{Accessor, Method, dom_error, extend_prototype, node_of};
use crate::bind::element::input_type;
use crate::controls::input_value::number_of;
use crate::controls::stepping::{DATED, NUMERIC, date_ms, number_of_date, string_of};
use crate::dom::NodeId;
use crate::state::{class_prototype, shared};

pub fn install(context: &mut Context) -> JsResult<()> {
    let prototype = class_prototype(context, "HTMLInputElement");
    extend_prototype(context, &prototype, METHODS, ACCESSORS)?;
    let meter = class_prototype(context, "HTMLMeterElement");
    extend_prototype(context, &meter, &[], METER_ACCESSORS)
}

/// A meter's numbers as its IDL attributes read them: `[value, min, max, low, high, optimum]`,
/// each its attribute's when that parses, else its default, and kept in order: the maximum not
/// below the minimum, the value, low and optimum between them, and high between low and the
/// maximum.
fn meter_numbers(context: &Context, id: NodeId) -> [f64; 6] {
    read_dom(context, |dom| {
        let parsed = |name: &str| {
            dom.get_attr(id, name)
                .and_then(|text| crate::bind::element::parse_float(&text))
        };
        let between = |n: f64, low: f64, high: f64| n.max(low).min(high);
        let min = parsed("min").unwrap_or(0.);
        let max = parsed("max").unwrap_or(1.).max(min);
        let value = between(parsed("value").unwrap_or(0.), min, max);
        let low = between(parsed("low").unwrap_or(min), min, max);
        let high = between(parsed("high").unwrap_or(max), low, max);
        let optimum = between(parsed("optimum").unwrap_or((min + max) / 2.), min, max);
        [value, min, max, low, high, optimum]
    })
}

/// Sets the meter attribute `name` to `value`, which must be a finite number.
fn set_meter_number(
    this: &JsValue,
    value: &JsValue,
    context: &mut Context,
    name: &str,
) -> JsResult<JsValue> {
    let id = node_of(this)?;
    let number = value.to_number(context)?;
    if !number.is_finite() {
        return Err(type_error("The provided double value is non-finite."));
    }
    let text = crate::controls::range_drag::js_number(number);
    with_dom(context, |dom| dom.set_attr(id, name, &text));
    Ok(JsValue::undefined())
}

const METER_ACCESSORS: &[Accessor] = &[
    (
        "value",
        Some(|t, _, cx| Ok(meter_numbers(cx, node_of(t)?)[0].into())),
        Some(|t, a, cx| set_meter_number(t, &arg(a, 0), cx, "value")),
    ),
    (
        "min",
        Some(|t, _, cx| Ok(meter_numbers(cx, node_of(t)?)[1].into())),
        Some(|t, a, cx| set_meter_number(t, &arg(a, 0), cx, "min")),
    ),
    (
        "max",
        Some(|t, _, cx| Ok(meter_numbers(cx, node_of(t)?)[2].into())),
        Some(|t, a, cx| set_meter_number(t, &arg(a, 0), cx, "max")),
    ),
    (
        "low",
        Some(|t, _, cx| Ok(meter_numbers(cx, node_of(t)?)[3].into())),
        Some(|t, a, cx| set_meter_number(t, &arg(a, 0), cx, "low")),
    ),
    (
        "high",
        Some(|t, _, cx| Ok(meter_numbers(cx, node_of(t)?)[4].into())),
        Some(|t, a, cx| set_meter_number(t, &arg(a, 0), cx, "high")),
    ),
    (
        "optimum",
        Some(|t, _, cx| Ok(meter_numbers(cx, node_of(t)?)[5].into())),
        Some(|t, a, cx| set_meter_number(t, &arg(a, 0), cx, "optimum")),
    ),
];

/// The type of the input `id`, when it is one of `types`.
fn type_among(context: &Context, id: NodeId, types: &[&str]) -> Option<String> {
    let kind = read_dom(context, |dom| input_type(dom, id));
    types.contains(&kind.as_str()).then_some(kind)
}

/// The type of the input `id`, and the number its value stands for, when it is of one of `types`
/// and has a value.
fn value_number(context: &Context, id: NodeId, types: &[&str]) -> Option<(String, f64)> {
    let kind = type_among(context, id, types)?;
    let number = read_dom(context, |dom| number_of(&kind, &dom.input_value(id)))?;
    Some((kind, number))
}

/// Sets the value of the input `id` as a script's `value` does.
fn set_value(context: &mut Context, id: NodeId, value: &str) {
    shared(context).borrow_mut().field_history.remove(&id);
    with_dom(context, |dom| {
        dom.sync_draft(id);
        if let Some(node) = dom.get_mut(id) {
            node.set_dirty_value(true);
        }
        dom.set_value(id, value);
    });
}

fn does_not_apply(context: &mut Context, what: &str) -> boa_engine::JsError {
    dom_error(
        context,
        &format!(
            "Failed to execute '{what}' on 'HTMLInputElement': This input element does not support it."
        ),
        "InvalidStateError",
    )
}

const ACCESSORS: &[Accessor] = &[
    (
        "valueAsNumber",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(value_number(cx, id, NUMERIC)
                .map_or(f64::NAN, |(_, n)| n)
                .into())
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let number = arg(args, 0).to_number(cx)?;
            if number.is_infinite() {
                return Err(type_error(
                    "Failed to set the 'valueAsNumber' property on 'HTMLInputElement': The value provided is infinite.",
                ));
            }
            let Some(kind) = type_among(cx, id, NUMERIC) else {
                return Err(does_not_apply(cx, "valueAsNumber"));
            };
            set_value(cx, id, &string_of(&kind, number).unwrap_or_default());
            Ok(JsValue::undefined())
        }),
    ),
    (
        "valueAsDate",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            let Some(ms) = value_number(cx, id, DATED).and_then(|(kind, n)| date_ms(&kind, n))
            else {
                return Ok(JsValue::null());
            };
            let date = JsDate::new(cx);
            date.set_time(ms, cx)?;
            Ok(date.into())
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let Some(kind) = type_among(cx, id, DATED) else {
                return Err(does_not_apply(cx, "valueAsDate"));
            };
            let value = arg(args, 0);
            let ms = if value.is_null() {
                f64::NAN
            } else {
                let date = value
                    .as_object()
                    .and_then(|object| JsDate::from_object(object).ok())
                    .ok_or_else(|| {
                        type_error(
                            "Failed to set the 'valueAsDate' property on 'HTMLInputElement': The provided value is not a Date.",
                        )
                    })?;
                date.get_time(cx)?.to_number(cx)?
            };
            let text = number_of_date(&kind, ms)
                .filter(|n| n.is_finite())
                .and_then(|n| string_of(&kind, n))
                .unwrap_or_default();
            set_value(cx, id, &text);
            Ok(JsValue::undefined())
        }),
    ),
];

const METHODS: &[Method] = &[
    ("stepUp", 0, |this, args, cx| step(this, args, cx, true)),
    ("stepDown", 0, |this, args, cx| step(this, args, cx, false)),
];

fn step(this: &JsValue, args: &[JsValue], context: &mut Context, up: bool) -> JsResult<JsValue> {
    let id = node_of(this)?;
    let n = match arg(args, 0) {
        value if value.is_undefined() => 1.,
        value => f64::from(value.to_i32(context)?),
    };
    match read_dom(context, |dom| dom.stepped_value(id, n, up)) {
        Err(_) => Err(does_not_apply(
            context,
            if up { "stepUp" } else { "stepDown" },
        )),
        Ok(Some(text)) => {
            set_value(context, id, &text);
            Ok(JsValue::undefined())
        }
        Ok(None) => Ok(JsValue::undefined()),
    }
}

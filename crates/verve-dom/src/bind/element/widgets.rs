//! The media, dialog, details and progress elements.

use boa_engine::{JsValue, js_string};
use verve::native::{arg, arg_text, get, hidden, js_text};

use crate::bind::node::{read_dom, with_dom};
use crate::bind::{Accessor, Method, call_method, node_of, opt_string};

pub(super) const DIALOG_METHODS: &[Method] = &[
    ("show", 0, |this, _, cx| {
        let id = node_of(this)?;
        with_dom(cx, |dom| dom.set_attr(id, "open", ""));
        Ok(JsValue::undefined())
    }),
    ("showModal", 0, |this, _, cx| {
        let id = node_of(this)?;
        with_dom(cx, |dom| {
            dom.set_attr(id, "open", "");
            dom.push_top_layer(id);
        });
        Ok(JsValue::undefined())
    }),
    ("close", 1, |this, args, cx| {
        let id = node_of(this)?;
        let was_open = read_dom(cx, |dom| dom.get_attr(id, "open").is_some());
        if let Some(value) = opt_string(args, 0, cx)?
            && let Some(object) = this.as_object()
        {
            hidden(&object, js_string!("__returnValue"), js_text(&value), cx)?;
        }
        with_dom(cx, |dom| {
            dom.remove_attr(id, "open");
            dom.remove_top_layer(id);
        });
        if was_open {
            crate::bind::events::fire(cx, this, "Event", "close", &[])?;
        }
        Ok(JsValue::undefined())
    }),
    ("requestClose", 1, |this, args, cx| {
        call_method(this, "close", args, cx)
    }),
];

pub(super) const DIALOG_ACCESSORS: &[Accessor] = &[(
    "returnValue",
    Some(|this, _, cx| {
        let value = get(this, "__returnValue", cx)?;
        Ok(if value.is_undefined() {
            js_text("")
        } else {
            value
        })
    }),
    Some(|this, args, cx| {
        if let Some(object) = this.as_object() {
            let value = arg_text(args, 0, cx)?;
            hidden(&object, js_string!("__returnValue"), js_text(&value), cx)?;
        }
        Ok(JsValue::undefined())
    }),
)];

/// A progress bar's maximum and current value, by HTML's rules: the maximum is its `max` when
/// that is a positive number, else 1; the value its `value` when that is a number, kept between
/// 0 and the maximum; `None` for an indeterminate bar, one with no `value` attribute.
fn progress_numbers(dom: &crate::dom::Dom, id: crate::dom::NodeId) -> (f64, Option<f64>) {
    let parsed = |name: &str| {
        dom.get_attr(id, name)
            .map(|text| crate::bind::element::parse_float(&text))
    };
    let max = parsed("max").flatten().filter(|n| *n > 0.).unwrap_or(1.);
    let value = parsed("value").map(|n| n.unwrap_or(0.).max(0.).min(max));
    (max, value)
}

pub(super) const PROGRESS_ACCESSORS: &[Accessor] = &[
    (
        "value",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(read_dom(cx, |dom| progress_numbers(dom, id).1.unwrap_or(0.)).into())
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let value = arg(args, 0).to_number(cx)?;
            if !value.is_finite() {
                return Err(verve::native::type_error(
                    "The provided double value is non-finite.",
                ));
            }
            let text = crate::controls::range_drag::js_number(value);
            with_dom(cx, |dom| dom.set_attr(id, "value", &text));
            Ok(JsValue::undefined())
        }),
    ),
    (
        "position",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            let (max, value) = read_dom(cx, |dom| progress_numbers(dom, id));
            Ok(value.map_or(-1., |value| value / max).into())
        }),
        None,
    ),
];

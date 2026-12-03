//! The media, dialog, details and progress elements.

use boa_engine::{JsValue, js_string};
use verve::native::{arg, arg_text, get, hidden, js_text};

use super::Reflect;
use crate::bind::node::{read_dom, with_dom};
use crate::bind::{Accessor, Method, call_method, node_of, opt_string};

pub(super) const MEDIA_REFLECTED: &[(&str, &str, Reflect)] = &[
    ("src", "src", Reflect::Url),
    ("autoplay", "autoplay", Reflect::Flag),
    ("loop", "loop", Reflect::Flag),
    ("controls", "controls", Reflect::Flag),
    ("defaultMuted", "muted", Reflect::Flag),
    ("preload", "preload", Reflect::Keyword("auto")),
    ("poster", "poster", Reflect::Url),
    ("crossOrigin", "crossorigin", Reflect::Text),
    ("playsInline", "playsinline", Reflect::Flag),
];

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

pub(super) const OPEN_REFLECTED: &[(&str, &str, Reflect)] = &[("open", "open", Reflect::Flag)];

pub(super) const PROGRESS_ACCESSORS: &[Accessor] = &[
    (
        "value",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(read_dom(cx, |dom| {
                dom.get_attr(id, "value")
                    .and_then(|v| v.parse::<f64>().ok())
                    .unwrap_or(0.)
            })
            .into())
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let value = arg(args, 0).to_number(cx)?;
            with_dom(cx, |dom| dom.set_attr(id, "value", &value.to_string()));
            Ok(JsValue::undefined())
        }),
    ),
    (
        "max",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(read_dom(cx, |dom| {
                dom.get_attr(id, "max")
                    .and_then(|v| v.parse::<f64>().ok())
                    .unwrap_or(1.)
            })
            .into())
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let value = arg(args, 0).to_number(cx)?;
            with_dom(cx, |dom| dom.set_attr(id, "max", &value.to_string()));
            Ok(JsValue::undefined())
        }),
    ),
    (
        "position",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(read_dom(cx, |dom| {
                let value = dom
                    .get_attr(id, "value")
                    .and_then(|v| v.parse::<f64>().ok());
                let max = dom
                    .get_attr(id, "max")
                    .and_then(|v| v.parse::<f64>().ok())
                    .unwrap_or(1.);
                value.map_or(-1., |v| v / max)
            })
            .into())
        }),
        None,
    ),
];

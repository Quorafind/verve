//! The constraint validation API: `willValidate`, `validity`, `validationMessage`,
//! `checkValidity()`, `reportValidity()` and `setCustomValidity()` on the form controls, and
//! the checks of a whole form, over [`crate::controls::validation`].

use boa_engine::heap::HeapVal;
use boa_engine::{Context, JsData, JsObject, JsResult, JsValue, js_string};
use boa_heap::Trace;
use verve::native::{self, arg_text, js_text, type_error};

use super::node::{read_dom, with_dom};
use super::{Accessor, Method, extend_prototype, node_of};
use crate::controls::validation::Validity;
use crate::dom::NodeId;
use crate::state::class_prototype;

/// The interfaces with the constraint validation API.
const CONTROLS: &[&str] = &[
    "HTMLInputElement",
    "HTMLTextAreaElement",
    "HTMLSelectElement",
    "HTMLButtonElement",
    "HTMLFieldSetElement",
    "HTMLOutputElement",
    "HTMLObjectElement",
];

/// A `ValidityState`: the states of its control, read each time they are asked for.
#[derive(Trace, JsData)]
struct States {
    control: HeapVal,
}

pub fn install(context: &mut Context) -> JsResult<()> {
    super::platform::simple_class(
        context,
        "ValidityState",
        native::illegal_constructor,
        None,
        &[],
        STATE_ACCESSORS,
        true,
    )?;
    for name in CONTROLS {
        let prototype = class_prototype(context, name);
        extend_prototype(context, &prototype, CONTROL_METHODS, CONTROL_ACCESSORS)?;
    }
    for name in AUTOFILLED {
        let prototype = class_prototype(context, name);
        extend_prototype(context, &prototype, &[], AUTOFILL_ACCESSORS)?;
    }
    // The form-associated elements whose `form` is their form owner and nothing more.
    for name in [
        "HTMLFieldSetElement",
        "HTMLObjectElement",
        "HTMLOutputElement",
    ] {
        let prototype = class_prototype(context, name);
        extend_prototype(
            context,
            &prototype,
            &[],
            &[(
                "form",
                Some(|this, _, cx| crate::bind::element::form_of(this, cx)),
                None,
            )],
        )?;
    }
    Ok(())
}

const STATE_ACCESSORS: &[Accessor] = &[
    (
        "valueMissing",
        Some(|t, _, cx| state(t, cx, "valueMissing")),
        None,
    ),
    (
        "typeMismatch",
        Some(|t, _, cx| state(t, cx, "typeMismatch")),
        None,
    ),
    (
        "patternMismatch",
        Some(|t, _, cx| state(t, cx, "patternMismatch")),
        None,
    ),
    ("tooLong", Some(|t, _, cx| state(t, cx, "tooLong")), None),
    ("tooShort", Some(|t, _, cx| state(t, cx, "tooShort")), None),
    (
        "rangeUnderflow",
        Some(|t, _, cx| state(t, cx, "rangeUnderflow")),
        None,
    ),
    (
        "rangeOverflow",
        Some(|t, _, cx| state(t, cx, "rangeOverflow")),
        None,
    ),
    (
        "stepMismatch",
        Some(|t, _, cx| state(t, cx, "stepMismatch")),
        None,
    ),
    ("badInput", Some(|t, _, cx| state(t, cx, "badInput")), None),
    (
        "customError",
        Some(|t, _, cx| state(t, cx, "customError")),
        None,
    ),
    ("valid", Some(|t, _, cx| state(t, cx, "valid")), None),
];

fn state(this: &JsValue, context: &mut Context, name: &str) -> JsResult<JsValue> {
    let control = this
        .as_object()
        .and_then(|o| o.downcast_ref::<States>().map(|s| s.control.to_js_value()))
        .ok_or_else(|| type_error("Illegal invocation"))?;
    let id = node_of(&control)?;
    Ok(validity_of(context, id).get(name).unwrap_or(false).into())
}

/// The controls whose `autocomplete` reads as their autofill field.
const AUTOFILLED: &[&str] = &[
    "HTMLInputElement",
    "HTMLTextAreaElement",
    "HTMLSelectElement",
];

const AUTOFILL_ACCESSORS: &[Accessor] = &[(
    "autocomplete",
    Some(|this, _, cx| {
        let id = node_of(this)?;
        Ok(js_text(&read_dom(cx, |dom| dom.autofill_value(id))))
    }),
    Some(|this, args, cx| {
        let id = node_of(this)?;
        let value = arg_text(args, 0, cx)?;
        with_dom(cx, |dom| dom.set_attr(id, "autocomplete", &value));
        Ok(JsValue::undefined())
    }),
)];

const CONTROL_ACCESSORS: &[Accessor] = &[
    (
        "willValidate",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(read_dom(cx, |dom| dom.will_validate(id)).into())
        }),
        None,
    ),
    (
        "validity",
        Some(|this, _, cx| {
            node_of(this)?;
            let prototype = class_prototype(cx, "ValidityState");
            let states = States {
                control: HeapVal::from_js_value(this.clone()),
            };
            Ok(JsObject::from_proto_and_data_in(prototype, states, cx.heap_mut()).into())
        }),
        None,
    ),
    (
        "validationMessage",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(js_text(&validation_message(cx, id)))
        }),
        None,
    ),
];

const CONTROL_METHODS: &[Method] = &[
    ("checkValidity", 0, |this, _, cx| {
        let id = node_of(this)?;
        Ok(check(cx, id)?.into())
    }),
    // Nothing shows the problem to the person: the event is the report.
    ("reportValidity", 0, |this, _, cx| {
        let id = node_of(this)?;
        Ok(check(cx, id)?.into())
    }),
    ("setCustomValidity", 1, |this, args, cx| {
        let id = node_of(this)?;
        let message = arg_text(args, 0, cx)?;
        with_dom(cx, |dom| {
            if message.is_empty() {
                dom.custom_validity.remove(&id);
            } else {
                dom.custom_validity.insert(id, message);
            }
        });
        Ok(JsValue::undefined())
    }),
];

/// The validity states of the control `id`, `patternMismatch` with them.
pub(crate) fn validity_of(context: &mut Context, id: NodeId) -> Validity {
    let (mut validity, pattern) = read_dom(context, |dom| {
        (dom.validity_states(id), dom.pattern_subject(id))
    });
    if let Some((pattern, values)) = pattern {
        validity.pattern_mismatch = !matches_whole(context, &pattern, &values);
    }
    validity
}

/// Whether each of `values` matches `pattern` whole, the pattern compiled as HTML compiles it:
/// with the `v` flag (`u` where the engine has no `v`). A pattern that does not compile is no
/// constraint.
fn matches_whole(context: &mut Context, pattern: &str, values: &[String]) -> bool {
    let Some(constructor) = native::global(context, "RegExp")
        .ok()
        .and_then(|c| c.as_object())
    else {
        return true;
    };
    let flag = if constructor
        .construct(&[js_text(""), js_text("v")], None, context)
        .is_ok()
    {
        "v"
    } else {
        "u"
    };
    // A pattern that is no expression on its own (`a)(b`) is no constraint, though the group
    // around it would make one.
    if constructor
        .construct(&[js_text(pattern), js_text(flag)], None, context)
        .is_err()
    {
        return true;
    }
    let source = js_text(&format!("^(?:{pattern})$"));
    let Ok(regex) = constructor.construct(&[source, js_text(flag)], None, context) else {
        return true;
    };
    let Ok(test) = regex.get(js_string!("test"), context) else {
        return true;
    };
    let regex = JsValue::from(regex);
    values.iter().all(|value| {
        verve::call(context, &test, &regex, &[js_text(value)]).is_ok_and(|r| r.to_boolean())
    })
}

/// `checkValidity()` of the control `id`: whether it passes its constraints (or is no
/// candidate for them), with a cancelable `invalid` event at it when it does not.
pub(crate) fn check(context: &mut Context, id: NodeId) -> JsResult<bool> {
    if !read_dom(context, |dom| dom.will_validate(id)) || validity_of(context, id).valid() {
        return Ok(true);
    }
    let init = [("cancelable", JsValue::from(true))];
    super::events::fire_at(context, id, "Event", "invalid", &init, true)?;
    Ok(false)
}

/// `checkValidity()` of the form `form`: whether every control it owns passes, each that does
/// not sent its `invalid` event, in tree order.
pub(crate) fn check_form(context: &mut Context, form: NodeId) -> JsResult<bool> {
    let controls = read_dom(context, |dom| dom.form_listed(form));
    let mut failing = Vec::new();
    for id in controls {
        if read_dom(context, |dom| dom.will_validate(id)) && !validity_of(context, id).valid() {
            failing.push(id);
        }
    }
    let init = [("cancelable", JsValue::from(true))];
    for id in &failing {
        super::events::fire_at(context, *id, "Event", "invalid", &init, true)?;
    }
    Ok(failing.is_empty())
}

/// What `validationMessage` says: nothing for a control that passes or is no candidate, the
/// script's own message for a custom error, and otherwise what is wrong, as Chromium words it.
fn validation_message(context: &mut Context, id: NodeId) -> String {
    if !read_dom(context, |dom| dom.will_validate(id)) {
        return String::new();
    }
    let validity = validity_of(context, id);
    if validity.custom_error {
        return read_dom(context, |dom| dom.custom_validity.get(&id).cloned()).unwrap_or_default();
    }
    let (tag, kind, min, max) = read_dom(context, |dom| {
        (
            dom.get(id)
                .and_then(|n| n.tag())
                .unwrap_or_default()
                .to_owned(),
            crate::bind::element::input_type(dom, id),
            dom.get_attr(id, "min").unwrap_or_default(),
            dom.get_attr(id, "max").unwrap_or_default(),
        )
    });
    match validity.first_failure() {
        Some("valueMissing") => match (tag.as_str(), kind.as_str()) {
            ("select", _) => "Please select an item in the list.",
            ("input", "checkbox") => "Please check this box if you want to proceed.",
            ("input", "radio") => "Please select one of these options.",
            ("input", "file") => "Please select a file.",
            _ => "Please fill out this field.",
        }
        .to_owned(),
        Some("typeMismatch") if kind == "email" => "Please enter an email address.".to_owned(),
        Some("typeMismatch") => "Please enter a URL.".to_owned(),
        Some("patternMismatch") => "Please match the requested format.".to_owned(),
        Some("rangeUnderflow") => format!("Value must be greater than or equal to {min}."),
        Some("rangeOverflow") => format!("Value must be less than or equal to {max}."),
        Some("stepMismatch") => "Please enter a valid value.".to_owned(),
        Some("badInput") => "Please enter a number.".to_owned(),
        Some(_) => "Please enter a valid value.".to_owned(),
        None => String::new(),
    }
}

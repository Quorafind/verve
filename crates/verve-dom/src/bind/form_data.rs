//! A form's `FormData` (HTML's "constructing the entry list"): the entries its submittable
//! controls give, in tree order, then its `formdata` event, whose `FormData` the listeners may
//! add to. `new FormData(form, submitter)` checks its submitter and reads the form so; a
//! submission does too. The class is the kernel's: a constructor in front of it reads the form.

use boa_engine::heap::HeapObj;
use boa_engine::native_function::NativeCallBehavior;
use boa_engine::object::FunctionObjectBuilder;
use boa_engine::property::{Attribute, PropertyDescriptor};
use boa_engine::{Context, JsObject, JsResult, JsValue, NativeFunction, js_string};
use verve::native::{self, arg, js_text, list_of, type_error};

use super::element::{input_type, option_selected};
use super::node::read_dom;
use super::{call_method, dom_error, node_id};
use crate::dom::{Dom, NodeId};
use crate::state::shared;

mod navigation;
pub(super) use navigation::navigation_entries;

/// What an entry holds before the context makes it a value.
enum Value {
    Text(String),
    /// The files of a file input: a `File` each, or an empty one for none.
    Files(NodeId),
}

/// Whether `id` is a submit button: a `<button>` of type `submit` (its default), or an
/// `<input>` of type `submit` or `image`.
pub(crate) fn is_submit_button(dom: &Dom, id: NodeId) -> bool {
    match dom.get(id).and_then(|n| n.tag()) {
        Some("button") => !matches!(
            dom.get_attr(id, "type")
                .map(|t| t.to_ascii_lowercase())
                .as_deref(),
            Some("button" | "reset")
        ),
        Some("input") => matches!(input_type(dom, id).as_str(), "submit" | "image"),
        _ => false,
    }
}

fn is_button(dom: &Dom, id: NodeId) -> bool {
    match dom.get(id).and_then(|n| n.tag()) {
        Some("button") => true,
        Some("input") => matches!(
            input_type(dom, id).as_str(),
            "submit" | "image" | "reset" | "button"
        ),
        _ => false,
    }
}

fn in_datalist(dom: &Dom, id: NodeId) -> bool {
    let mut at = dom.parent(id);
    while let Some(node) = at {
        if dom.tag_is(node, "datalist") {
            return true;
        }
        at = dom.parent(node);
    }
    false
}

/// `rtl` when the element's `dir` (or the nearest ancestor's that has one) says so; else `ltr`.
fn direction(dom: &Dom, id: NodeId) -> &'static str {
    let mut at = Some(id);
    while let Some(node) = at {
        if let Some(dir) = dom.get_attr(node, "dir") {
            if dir.eq_ignore_ascii_case("rtl") {
                return "rtl";
            }
            if dir.eq_ignore_ascii_case("ltr") {
                return "ltr";
            }
        }
        at = dom.parent(node);
    }
    "ltr"
}

/// The entries of `form`'s submittable controls, in tree order, as HTML's "constructing the
/// entry list" makes them before its `formdata` event.
#[allow(clippy::too_many_lines)]
fn entries(dom: &Dom, form: NodeId, submitter: Option<NodeId>) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    for field in dom.form_listed(form) {
        let Some(node) = dom.get(field) else {
            continue;
        };
        let tag = node.tag().unwrap_or_default();
        if !matches!(tag, "input" | "select" | "textarea" | "button")
            || in_datalist(dom, field)
            || dom.is_disabled(field)
            || (is_button(dom, field) && submitter != Some(field))
        {
            continue;
        }
        let kind = if tag == "input" {
            input_type(dom, field)
        } else {
            String::new()
        };
        if matches!(kind.as_str(), "checkbox" | "radio") && !node.checked() {
            continue;
        }
        if kind == "image" {
            let prefix = match node.attr("name").filter(|n| !n.is_empty()) {
                Some(name) => format!("{name}."),
                None => String::new(),
            };
            // The coordinate a click selected; a click with none (`click()`) selects 0, 0.
            out.push((format!("{prefix}x"), Value::Text("0".to_owned())));
            out.push((format!("{prefix}y"), Value::Text("0".to_owned())));
            continue;
        }
        let Some(name) = node.attr("name").filter(|n| !n.is_empty()) else {
            continue;
        };
        let name = name.to_owned();
        match (tag, kind.as_str()) {
            ("select", _) => {
                for option in dom.options(field) {
                    let disabled = dom.get_attr(option, "disabled").is_some()
                        || dom.parent(option).is_some_and(|group| {
                            dom.tag_is(group, "optgroup")
                                && dom.get_attr(group, "disabled").is_some()
                        });
                    if option_selected(dom, option) && !disabled {
                        out.push((name.clone(), Value::Text(dom.option_value(option))));
                    }
                }
            }
            (_, "checkbox" | "radio") => {
                let value = node.attr("value").unwrap_or("on").to_owned();
                out.push((name.clone(), Value::Text(value)));
            }
            (_, "file") => out.push((name.clone(), Value::Files(field))),
            (_, "hidden") if name.eq_ignore_ascii_case("_charset_") => {
                out.push((name.clone(), Value::Text("UTF-8".to_owned())));
            }
            ("button", _) => {
                let value = node.attr("value").unwrap_or("").to_owned();
                out.push((name.clone(), Value::Text(value)));
            }
            _ => out.push((name.clone(), Value::Text(dom.value(field)))),
        }
        let text_like = tag == "textarea"
            || matches!(
                kind.as_str(),
                "hidden"
                    | "text"
                    | "search"
                    | "tel"
                    | "url"
                    | "email"
                    | "password"
                    | "submit"
                    | "reset"
                    | "button"
            );
        if text_like && let Some(dirname) = node.attr("dirname").filter(|d| !d.is_empty()) {
            let dir = direction(dom, field);
            out.push((dirname.to_owned(), Value::Text(dir.to_owned())));
        }
    }
    out
}

/// Whether `form` is constructing its entry list: a `formdata` listener's `new FormData(form)`
/// throws, and its `submit()` does nothing.
pub(crate) fn constructing(context: &Context, form: NodeId) -> bool {
    shared(context).borrow().forms_constructing.contains(&form)
}

/// HTML's "constructing the entry list" of `form` for `submitter`: the entries, then the
/// `formdata` event with a `FormData` of them, which its listeners may change. Answers the
/// entries as the event left them, each a name and a value (a string or a `File`).
pub(crate) fn entry_list(
    context: &mut Context,
    form: NodeId,
    submitter: Option<NodeId>,
) -> JsResult<Vec<(JsValue, JsValue)>> {
    let listed = read_dom(context, |dom| entries(dom, form, submitter));
    let data = native::construct_global(context, "FormData", &[])?;
    let data: JsValue = data.into();
    for (name, value) in listed {
        let values = match value {
            Value::Text(text) => vec![js_text(&text)],
            Value::Files(input) => {
                let files = crate::controls::file_input::files_of(context, input);
                let files = list_of(&files, context)?;
                if files.is_empty() {
                    let options = native::object(context);
                    options.set(
                        js_string!("type"),
                        js_text("application/octet-stream"),
                        false,
                        context,
                    )?;
                    let parts = native::array(context, Vec::new());
                    let empty = native::construct_global(
                        context,
                        "File",
                        &[parts, js_text(""), options.into()],
                    )?;
                    vec![empty.into()]
                } else {
                    files
                }
            }
        };
        for value in values {
            call_method(&data, "append", &[js_text(&name), value], context)?;
        }
    }
    shared(context).borrow_mut().forms_constructing.push(form);
    let fired = super::events::fire_at(
        context,
        form,
        "FormDataEvent",
        "formdata",
        &[
            ("bubbles", true.into()),
            ("cancelable", false.into()),
            ("formData", data.clone()),
        ],
        false,
    );
    shared(context)
        .borrow_mut()
        .forms_constructing
        .retain(|f| *f != form);
    fired?;
    let iterator = call_method(&data, "entries", &[], context)?;
    let mut out = Vec::new();
    loop {
        let step = call_method(&iterator, "next", &[], context)?;
        if native::get(&step, "done", context)?.to_boolean() {
            break;
        }
        let pair = native::get(&step, "value", context)?;
        let name = native::get(&pair, "0", context)?;
        let value = native::get(&pair, "1", context)?;
        out.push((name, value));
    }
    Ok(out)
}

/// `new FormData(form, submitter)`: the kernel's `FormData`, filled with `form`'s entry list.
/// A submitter that is no submit button is a `TypeError`, one of another form a `NotFoundError`,
/// and a form constructing its entry list already an `InvalidStateError`.
fn construct(
    target: &JsObject,
    given: &[JsValue],
    new_target: &JsValue,
    cx: &mut Context,
) -> JsResult<JsValue> {
    let (form, submitter) = (arg(given, 0), arg(given, 1));
    let new_target = new_target.as_object();
    let Some(form) = node_id(&form).filter(|id| read_dom(cx, |dom| dom.tag_is(*id, "form"))) else {
        // No form: the kernel's own constructor says what it makes of what was given.
        let given: Vec<JsValue> = given.iter().take(1).cloned().collect();
        return Ok(target.construct(&given, new_target.as_ref(), cx)?.into());
    };
    let submitter = if submitter.is_null_or_undefined() {
        None
    } else {
        let Some(id) = node_id(&submitter)
            .filter(|id| read_dom(cx, |dom| dom.get(*id).is_some_and(|n| n.is_element())))
        else {
            return Err(type_error(
                "Failed to construct 'FormData': parameter 2 is not of type 'HTMLElement'.",
            ));
        };
        if !read_dom(cx, |dom| is_submit_button(dom, id)) {
            return Err(type_error(
                "Failed to construct 'FormData': The specified element is not a submit button.",
            ));
        }
        if read_dom(cx, |dom| dom.form_owner(id)) != Some(form) {
            return Err(dom_error(
                cx,
                "Failed to construct 'FormData': The specified element is not owned by this form element.",
                "NotFoundError",
            ));
        }
        Some(id)
    };
    if constructing(cx, form) {
        return Err(dom_error(
            cx,
            "Failed to construct 'FormData': The form is constructing its entry list.",
            "InvalidStateError",
        ));
    }
    let list = entry_list(cx, form, submitter)?;
    let made = target.construct(&[], new_target.as_ref(), cx)?;
    let made_value: JsValue = made.clone().into();
    for (name, value) in list {
        call_method(&made_value, "append", &[name, value], cx)?;
    }
    Ok(made.into())
}

/// Puts the native constructor that reads a form in the place of the kernel's `FormData`
/// (no `Proxy` wrapper).
pub(crate) fn install(context: &mut Context) -> JsResult<()> {
    let original = context
        .global_object()
        .get(js_string!("FormData"), context)?;
    let Some(original) = original.as_object() else {
        return Ok(());
    };
    let original_proto = original.get(js_string!("prototype"), context)?;
    let length = original
        .get(js_string!("length"), context)?
        .as_number()
        .map_or(0, |n| n.max(0.0) as usize);
    let realm = context.realm().clone();
    let wrapper: JsObject = FunctionObjectBuilder::new(
        &realm,
        NativeFunction::from_copy_closure_with_captures(
            |new_target, args, target_obj: &HeapObj, cx| {
                let target = target_obj.to_js_object();
                construct(&target, args, new_target, cx)
            },
            HeapObj::from_js_object(original.clone()),
        ),
    )
    .name(js_string!("FormData"))
    .length(length)
    .constructor(true)
    .call_behavior(NativeCallBehavior::RejectClass)
    .build_in(context.heap_mut())
    .into();
    wrapper.set_prototype_in(Some(original), context.heap_mut());
    wrapper.define_property_or_throw(
        js_string!("prototype"),
        PropertyDescriptor::builder()
            .value(original_proto)
            .writable(false)
            .enumerable(false)
            .configurable(false),
        context,
    )?;
    context.register_global_property(
        js_string!("FormData"),
        wrapper,
        Attribute::WRITABLE | Attribute::CONFIGURABLE,
    )?;
    Ok(())
}

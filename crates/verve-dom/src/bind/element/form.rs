//! The form controls: `<input>`, `<textarea>`, `<select>`, `<option>`, `<button>`, `<form>` and `<label>`, and what a field keeps.

use boa_engine::{Context, JsResult, JsValue};
use verve::native::{self, arg, arg_text, js_text};

use super::{Reflect, tag_of};
use crate::bind::node::{read_dom, with_dom, wrap_opt};
use crate::bind::{Accessor, Method, node_id, node_of, opt_string, set};
use crate::dom::{Dom, NodeId};

fn selection_part(this: &JsValue, context: &mut Context, end: bool) -> JsResult<JsValue> {
    let id = node_of(this)?;
    Ok(read_dom(context, |dom| {
        dom.get(id).and_then(|n| n.draft()).map(|d| {
            let range = d.selection();
            d.offset_to_utf16(if end { range.end } else { range.start })
        })
    })
    .map_or(JsValue::null(), JsValue::from))
}

/// Makes the field's draft the text it shows, before an edit to it.
pub fn ensure_draft(dom: &mut Dom, id: NodeId) {
    let value = dom.value(id);
    if let Some(node) = dom.get_mut(id)
        && node.draft().is_some()
        && !node.dirty_value()
    {
        let at = value.len();
        let mut draft = crate::field::Draft::new(value);
        draft.place(at);
        node.set_draft(Some(draft));
        node.set_dirty_value(true);
    }
}

fn set_selection(context: &mut Context, id: NodeId, start: Option<f64>, end: Option<f64>) {
    with_dom(context, |dom| {
        ensure_draft(dom, id);
        if let Some(draft) = dom.get_mut(id).and_then(|n| n.draft_mut()) {
            let range = draft.selection();
            let start = start.map_or(range.start, |s| draft.offset_from_utf16(s.max(0.) as usize));
            let end = end
                .map_or(range.end, |e| draft.offset_from_utf16(e.max(0.) as usize))
                .max(start);
            draft.place(start);
            draft.extend_to(end);
        }
    });
}

pub(super) const FIELD_ACCESSORS: &[Accessor] = &[
    (
        "value",
        Some(|this, _, cx| crate::controls::file_input::field_value(this, cx)),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let value = opt_string(args, 0, cx)?.unwrap_or_default();
            crate::controls::file_input::set_value(cx, id, &value)?;
            // A field's text never holds a line break unless it is a textarea's.
            let value = if tag_of(cx, id).as_deref() == Some("input") {
                value.replace(['\r', '\n'], "")
            } else {
                value
            };
            // A script's value ends the field's undo history, also when it is the text it had.
            crate::state::shared(cx)
                .borrow_mut()
                .field_history
                .remove(&id);
            with_dom(cx, |dom| {
                if let Some(node) = dom.get_mut(id) {
                    node.set_dirty_value(true);
                }
                dom.set_value(id, &value)
            });
            Ok(JsValue::undefined())
        }),
    ),
    (
        "defaultValue",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(js_text(&read_dom(cx, |dom| {
                if dom.get(id).and_then(|n| n.tag()) == Some("textarea") {
                    dom.text_content(id)
                } else {
                    dom.get_attr(id, "value").unwrap_or_default()
                }
            })))
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let value = arg_text(args, 0, cx)?;
            with_dom(cx, |dom| {
                if dom.get(id).and_then(|n| n.tag()) == Some("textarea") {
                    dom.set_text(id, &value)
                } else {
                    dom.set_attr(id, "value", &value)
                }
            });
            Ok(JsValue::undefined())
        }),
    ),
    (
        "selectionStart",
        Some(|this, _, cx| selection_part(this, cx, false)),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let start = arg(args, 0).to_number(cx)?;
            set_selection(cx, id, Some(start), None);
            Ok(JsValue::undefined())
        }),
    ),
    (
        "selectionEnd",
        Some(|this, _, cx| selection_part(this, cx, true)),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let end = arg(args, 0).to_number(cx)?;
            set_selection(cx, id, None, Some(end));
            Ok(JsValue::undefined())
        }),
    ),
    (
        "selectionDirection",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(js_text(read_dom(cx, |dom| {
                if dom
                    .get(id)
                    .and_then(|n| n.draft())
                    .is_some_and(|d| d.is_reversed())
                {
                    "backward"
                } else {
                    "forward"
                }
            })))
        }),
        Some(|_, _, _| Ok(JsValue::undefined())),
    ),
    (
        "textLength",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(read_dom(cx, |dom| dom.value(id).encode_utf16().count()).into())
        }),
        None,
    ),
    ("form", Some(|this, _, cx| form_of(this, cx)), None),
    ("labels", Some(|this, _, cx| labels_of(this, cx)), None),
    ("validity", Some(|_, _, cx| validity(cx)), None),
    ("validationMessage", Some(|_, _, _| Ok(js_text(""))), None),
    ("willValidate", Some(|_, _, _| Ok(true.into())), None),
];

pub(super) const FIELD_METHODS: &[Method] = &[
    ("select", 0, |this, _, cx| {
        let id = node_of(this)?;
        with_dom(cx, |dom| {
            ensure_draft(dom, id);
            if let Some(draft) = dom.get_mut(id).and_then(|n| n.draft_mut()) {
                draft.select_all();
            }
        });
        crate::bind::events::fire(cx, this, "Event", "select", &[("bubbles", true.into())])?;
        Ok(JsValue::undefined())
    }),
    ("setSelectionRange", 3, |this, args, cx| {
        let id = node_of(this)?;
        let start = arg(args, 0).to_number(cx)?;
        let end = arg(args, 1).to_number(cx)?;
        set_selection(cx, id, Some(start), Some(end));
        Ok(JsValue::undefined())
    }),
    ("setRangeText", 4, |this, args, cx| {
        let id = node_of(this)?;
        let replacement = arg_text(args, 0, cx)?;
        let (start, end) = (arg(args, 1), arg(args, 2));
        with_dom(cx, |dom| {
            ensure_draft(dom, id);
            if let Some(draft) = dom.get_mut(id).and_then(|n| n.draft_mut()) {
                if !start.is_undefined() {
                    let s = start.as_number().unwrap_or(0.) as usize;
                    let e = end.as_number().unwrap_or(s as f64) as usize;
                    let (s, e) = (draft.offset_from_utf16(s), draft.offset_from_utf16(e));
                    draft.place(s);
                    draft.extend_to(e.max(s));
                }
                draft.insert(&replacement);
            }
            dom.mark(id);
        });
        Ok(JsValue::undefined())
    }),
    ("checkValidity", 0, |_, _, _| Ok(true.into())),
    ("reportValidity", 0, |_, _, _| Ok(true.into())),
    ("setCustomValidity", 1, |_, _, _| Ok(JsValue::undefined())),
];

fn validity(context: &mut Context) -> JsResult<JsValue> {
    let object = native::object(context);
    for key in [
        "badInput",
        "customError",
        "patternMismatch",
        "rangeOverflow",
        "rangeUnderflow",
        "stepMismatch",
        "tooLong",
        "tooShort",
        "typeMismatch",
        "valueMissing",
    ] {
        set(&object, key, false, context)?;
    }
    set(&object, "valid", true, context)?;
    Ok(object.into())
}

/// The form an element is in, or the one its `form` attribute names.
fn form_of(this: &JsValue, context: &mut Context) -> JsResult<JsValue> {
    let id = node_of(this)?;
    let form = read_dom(context, |dom| {
        if let Some(named) = dom.get_attr(id, "form") {
            return dom
                .descendants(dom.document)
                .into_iter()
                .find(|n| dom.get_attr(*n, "id").as_deref() == Some(named.as_str()));
        }
        let mut at = dom.parent(id);
        while let Some(node) = at {
            if dom.get(node).and_then(|n| n.tag()) == Some("form") {
                return Some(node);
            }
            at = dom.parent(node);
        }
        None
    });
    Ok(wrap_opt(context, form))
}

fn labels_of(this: &JsValue, context: &mut Context) -> JsResult<JsValue> {
    let id = node_of(this)?;
    let labels = read_dom(context, |dom| {
        let own = dom.get_attr(id, "id");
        let root = dom.root_of(id);
        dom.descendants(root)
            .into_iter()
            .filter(|l| {
                dom.get(*l).and_then(|n| n.tag()) == Some("label")
                    && (dom.get_attr(*l, "for").is_some_and(|f| Some(f) == own)
                        || dom.contains(*l, id))
            })
            .collect()
    });
    Ok(crate::bind::node::node_list(labels, context))
}

pub(super) const INPUT_ACCESSORS: &[Accessor] = &[
    (
        "checked",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(read_dom(cx, |dom| dom.get(id).is_some_and(|n| n.checked())).into())
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let on = arg(args, 0).to_boolean();
            crate::bind::events::set_checked(cx, id, on);
            Ok(JsValue::undefined())
        }),
    ),
    (
        "defaultChecked",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(read_dom(cx, |dom| dom.get_attr(id, "checked").is_some()).into())
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let on = arg(args, 0).to_boolean();
            with_dom(cx, |dom| {
                if on {
                    dom.set_attr(id, "checked", "")
                } else {
                    dom.remove_attr(id, "checked")
                }
            });
            Ok(JsValue::undefined())
        }),
    ),
    (
        "indeterminate",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(read_dom(cx, |dom| dom.get(id).is_some_and(|n| n.indeterminate())).into())
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let on = arg(args, 0).to_boolean();
            with_dom(cx, |dom| {
                if let Some(node) = dom.get_mut(id) {
                    node.set_indeterminate(on);
                }
                dom.mark(id);
            });
            Ok(JsValue::undefined())
        }),
    ),
    (
        "type",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(js_text(&read_dom(cx, |dom| input_type(dom, id))))
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let value = arg_text(args, 0, cx)?;
            with_dom(cx, |dom| dom.set_attr(id, "type", &value));
            Ok(JsValue::undefined())
        }),
    ),
    (
        "valueAsNumber",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(read_dom(cx, |dom| {
                dom.value(id).trim().parse::<f64>().unwrap_or(f64::NAN)
            })
            .into())
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let n = arg(args, 0).to_number(cx)?;
            with_dom(cx, |dom| {
                dom.set_value(
                    id,
                    &if n.is_nan() {
                        String::new()
                    } else {
                        n.to_string()
                    },
                )
            });
            Ok(JsValue::undefined())
        }),
    ),
    (
        "files",
        Some(|this, _, cx| Ok(crate::controls::file_input::files_of(cx, node_of(this)?))),
        Some(|this, args, cx| {
            crate::controls::file_input::set_files(cx, node_of(this)?, &arg(args, 0))
        }),
    ),
    (
        "list",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            let list = read_dom(cx, |dom| {
                let named = dom.get_attr(id, "list")?;
                dom.descendants(dom.document)
                    .into_iter()
                    .find(|n| dom.get_attr(*n, "id").as_deref() == Some(named.as_str()))
            });
            Ok(wrap_opt(cx, list))
        }),
        None,
    ),
];

/// An `<input>`'s type, as the `type` property answers it: one of the known, lower-cased; `text`
/// for any other.
pub fn input_type(dom: &Dom, id: NodeId) -> String {
    let declared = dom
        .get_attr(id, "type")
        .unwrap_or_default()
        .to_ascii_lowercase();
    match declared.as_str() {
        "hidden" | "text" | "search" | "tel" | "url" | "email" | "password" | "date" | "month"
        | "week" | "time" | "datetime-local" | "number" | "range" | "color" | "checkbox"
        | "radio" | "file" | "submit" | "image" | "reset" | "button" => declared,
        _ => "text".to_owned(),
    }
}

pub(super) const INPUT_REFLECTED: &[(&str, &str, Reflect)] = &[
    ("name", "name", Reflect::Text),
    ("placeholder", "placeholder", Reflect::Text),
    ("min", "min", Reflect::Text),
    ("max", "max", Reflect::Text),
    ("step", "step", Reflect::Text),
    ("pattern", "pattern", Reflect::Text),
    ("minLength", "minlength", Reflect::Number(-1)),
    ("maxLength", "maxlength", Reflect::Number(-1)),
    ("size", "size", Reflect::Number(20)),
    ("required", "required", Reflect::Flag),
    ("disabled", "disabled", Reflect::Flag),
    ("readOnly", "readonly", Reflect::Flag),
    ("multiple", "multiple", Reflect::Flag),
    ("spellcheck", "spellcheck", Reflect::Flag),
    ("autocomplete", "autocomplete", Reflect::Text),
    ("accept", "accept", Reflect::Text),
    ("alt", "alt", Reflect::Text),
    ("src", "src", Reflect::Url),
    ("formAction", "formaction", Reflect::Url),
    ("formMethod", "formmethod", Reflect::Text),
    ("formNoValidate", "formnovalidate", Reflect::Flag),
    ("formTarget", "formtarget", Reflect::Text),
    ("width", "width", Reflect::Number(0)),
    ("height", "height", Reflect::Number(0)),
];

pub(super) const TEXTAREA_ACCESSORS: &[Accessor] =
    &[("type", Some(|_, _, _| Ok(js_text("textarea"))), None)];

pub(super) const TEXTAREA_REFLECTED: &[(&str, &str, Reflect)] = &[
    ("name", "name", Reflect::Text),
    ("placeholder", "placeholder", Reflect::Text),
    ("rows", "rows", Reflect::Number(2)),
    ("cols", "cols", Reflect::Number(20)),
    ("wrap", "wrap", Reflect::Text),
    ("minLength", "minlength", Reflect::Number(-1)),
    ("maxLength", "maxlength", Reflect::Number(-1)),
    ("required", "required", Reflect::Flag),
    ("disabled", "disabled", Reflect::Flag),
    ("readOnly", "readonly", Reflect::Flag),
    ("autocomplete", "autocomplete", Reflect::Text),
    ("spellcheck", "spellcheck", Reflect::Flag),
];

// ─── Select and option ──────────────────────────────────────────────────────────────────────

fn select_of_option(dom: &Dom, option: NodeId) -> Option<NodeId> {
    let parent = dom.parent(option)?;
    match dom.get(parent).and_then(|n| n.tag()) {
        Some("select") => Some(parent),
        Some("optgroup") | Some("datalist") => dom
            .parent(parent)
            .filter(|p| dom.get(*p).and_then(|n| n.tag()) == Some("select")),
        _ => None,
    }
}

fn is_multiple(dom: &Dom, select: NodeId) -> bool {
    dom.get_attr(select, "multiple").is_some()
}

/// Whether `option` is selected.
pub fn option_selected(dom: &Dom, option: NodeId) -> bool {
    match select_of_option(dom, option) {
        Some(select) if is_multiple(dom, select) => dom
            .get(option)
            .is_some_and(|n| n.checked() || (!n.dirty_checked() && n.attr("selected").is_some())),
        Some(select) => dom.selected_option(select) == Some(option),
        None => dom
            .get(option)
            .is_some_and(|n| n.attr("selected").is_some()),
    }
}

/// Selects `option` (or takes it out of the selection, for a multiple select).
pub fn set_option_selected(dom: &mut Dom, option: NodeId, on: bool) {
    match select_of_option(dom, option) {
        Some(select) if is_multiple(dom, select) => {
            if let Some(node) = dom.get_mut(option) {
                node.set_checked(on);
                node.set_dirty_checked(true);
            }
            dom.mark(select);
        }
        Some(select) => {
            let index = dom.options(select).iter().position(|o| *o == option);
            if on {
                dom.select_index(select, index);
            } else if dom.selected_option(select) == Some(option) {
                dom.select_index(select, None);
            }
        }
        None => {}
    }
}

pub(super) const SELECT_ACCESSORS: &[Accessor] = &[
    (
        "value",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(js_text(&read_dom(cx, |dom| {
                if is_multiple(dom, id) {
                    dom.options(id)
                        .into_iter()
                        .find(|o| option_selected(dom, *o))
                        .map(|o| dom.option_value(o))
                        .unwrap_or_default()
                } else {
                    dom.value(id)
                }
            })))
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let value = arg_text(args, 0, cx)?;
            with_dom(cx, |dom| {
                if is_multiple(dom, id) {
                    for option in dom.options(id) {
                        let on = dom.option_value(option) == value;
                        set_option_selected(dom, option, on);
                    }
                } else {
                    dom.set_value(id, &value);
                }
            });
            Ok(JsValue::undefined())
        }),
    ),
    (
        "options",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            crate::bind::live::same_collection(this, "options", cx, move |dom| dom.options(id))
        }),
        None,
    ),
    (
        "selectedOptions",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            crate::bind::live::same_collection(this, "selectedOptions", cx, move |dom| {
                dom.options(id)
                    .into_iter()
                    .filter(|o| option_selected(dom, *o))
                    .collect()
            })
        }),
        None,
    ),
    (
        "length",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(read_dom(cx, |dom| dom.options(id).len()).into())
        }),
        None,
    ),
    (
        "selectedIndex",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(read_dom(cx, |dom| {
                let options = dom.options(id);
                options
                    .iter()
                    .position(|o| option_selected(dom, *o))
                    .map_or(-1, |i| i as i32)
            })
            .into())
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let index = arg(args, 0).to_number(cx)?;
            with_dom(cx, |dom| {
                let options = dom.options(id);
                if is_multiple(dom, id) {
                    for (i, option) in options.iter().enumerate() {
                        set_option_selected(dom, *option, index >= 0. && i == index as usize);
                    }
                } else {
                    let index =
                        (index >= 0. && (index as usize) < options.len()).then_some(index as usize);
                    dom.select_index(id, index);
                }
            });
            Ok(JsValue::undefined())
        }),
    ),
    (
        "type",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(js_text(if read_dom(cx, |dom| is_multiple(dom, id)) {
                "select-multiple"
            } else {
                "select-one"
            }))
        }),
        None,
    ),
    ("form", Some(|this, _, cx| form_of(this, cx)), None),
    ("labels", Some(|this, _, cx| labels_of(this, cx)), None),
    ("validity", Some(|_, _, cx| validity(cx)), None),
];

pub(super) const SELECT_METHODS: &[Method] = &[
    ("item", 1, |this, args, cx| {
        let id = node_of(this)?;
        let at = arg(args, 0).to_number(cx)? as usize;
        let option = read_dom(cx, |dom| dom.options(id).get(at).copied());
        Ok(wrap_opt(cx, option))
    }),
    ("add", 2, |this, args, cx| {
        let id = node_of(this)?;
        let option = crate::bind::node_arg(args, 0, "add", "HTMLSelectElement")?;
        let before = node_id(&arg(args, 1)).or_else(|| {
            arg(args, 1)
                .as_number()
                .and_then(|i| read_dom(cx, |dom| dom.options(id).get(i as usize).copied()))
        });
        let parent = match before {
            Some(b) => read_dom(cx, |dom| dom.parent(b)).unwrap_or(id),
            None => id,
        };
        crate::bind::node::insert(cx, parent, option, before, "add")?;
        Ok(JsValue::undefined())
    }),
    ("remove", 1, |this, args, cx| {
        let id = node_of(this)?;
        let index = arg(args, 0);
        if index.is_undefined() {
            with_dom(cx, |dom| dom.detach(id));
        } else {
            let at = index.to_number(cx)? as usize;
            with_dom(cx, |dom| {
                if let Some(option) = dom.options(id).get(at).copied() {
                    dom.detach(option);
                }
            });
        }
        Ok(JsValue::undefined())
    }),
    ("checkValidity", 0, |_, _, _| Ok(true.into())),
    ("reportValidity", 0, |_, _, _| Ok(true.into())),
    ("setCustomValidity", 1, |_, _, _| Ok(JsValue::undefined())),
];

pub(super) const SELECT_REFLECTED: &[(&str, &str, Reflect)] = &[
    ("name", "name", Reflect::Text),
    ("multiple", "multiple", Reflect::Flag),
    ("disabled", "disabled", Reflect::Flag),
    ("required", "required", Reflect::Flag),
    ("size", "size", Reflect::Number(0)),
    ("autocomplete", "autocomplete", Reflect::Text),
];

pub(super) const OPTION_ACCESSORS: &[Accessor] = &[
    (
        "value",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(js_text(&read_dom(cx, |dom| dom.option_value(id))))
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let value = arg_text(args, 0, cx)?;
            with_dom(cx, |dom| dom.set_attr(id, "value", &value));
            Ok(JsValue::undefined())
        }),
    ),
    (
        "text",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(js_text(&read_dom(cx, |dom| {
                dom.text_content(id)
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            })))
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let value = arg_text(args, 0, cx)?;
            with_dom(cx, |dom| dom.set_text(id, &value));
            Ok(JsValue::undefined())
        }),
    ),
    (
        "label",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(js_text(&read_dom(cx, |dom| {
                dom.get_attr(id, "label")
                    .unwrap_or_else(|| dom.text_content(id).trim().to_owned())
            })))
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let value = arg_text(args, 0, cx)?;
            with_dom(cx, |dom| dom.set_attr(id, "label", &value));
            Ok(JsValue::undefined())
        }),
    ),
    (
        "selected",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(read_dom(cx, |dom| option_selected(dom, id)).into())
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let on = arg(args, 0).to_boolean();
            with_dom(cx, |dom| set_option_selected(dom, id, on));
            Ok(JsValue::undefined())
        }),
    ),
    (
        "index",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(read_dom(cx, |dom| {
                select_of_option(dom, id)
                    .and_then(|s| dom.options(s).iter().position(|o| *o == id))
                    .unwrap_or(0)
            })
            .into())
        }),
        None,
    ),
    ("form", Some(|this, _, cx| form_of(this, cx)), None),
];

pub(super) const OPTION_REFLECTED: &[(&str, &str, Reflect)] = &[
    ("defaultSelected", "selected", Reflect::Flag),
    ("disabled", "disabled", Reflect::Flag),
];

// ─── Buttons, forms, labels ─────────────────────────────────────────────────────────────────

pub(super) const BUTTON_ACCESSORS: &[Accessor] = &[
    (
        "type",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(js_text(&read_dom(cx, |dom| {
                match dom
                    .get_attr(id, "type")
                    .map(|t| t.to_ascii_lowercase())
                    .as_deref()
                {
                    Some("button") => "button",
                    Some("reset") => "reset",
                    _ => "submit",
                }
                .to_owned()
            })))
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let value = arg_text(args, 0, cx)?;
            with_dom(cx, |dom| dom.set_attr(id, "type", &value));
            Ok(JsValue::undefined())
        }),
    ),
    ("form", Some(|this, _, cx| form_of(this, cx)), None),
    ("labels", Some(|this, _, cx| labels_of(this, cx)), None),
    ("validity", Some(|_, _, cx| validity(cx)), None),
];

pub(super) const BUTTON_REFLECTED: &[(&str, &str, Reflect)] = &[
    ("name", "name", Reflect::Text),
    ("value", "value", Reflect::Text),
    ("disabled", "disabled", Reflect::Flag),
    ("autofocus", "autofocus", Reflect::Flag),
    ("formAction", "formaction", Reflect::Url),
    ("formNoValidate", "formnovalidate", Reflect::Flag),
];

/// The controls a form holds, in document order.
pub(crate) fn form_controls(dom: &Dom, form: NodeId) -> Vec<NodeId> {
    dom.descendants(form)
        .into_iter()
        .filter(|n| {
            matches!(
                dom.get(*n).and_then(|x| x.tag()),
                Some("input" | "select" | "textarea" | "button" | "fieldset" | "output" | "object")
            )
        })
        .collect()
}

pub(super) const FORM_ACCESSORS: &[Accessor] = &[
    (
        "elements",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            crate::bind::live::same_collection(this, "elements", cx, move |dom| {
                form_controls(dom, id)
            })
        }),
        None,
    ),
    (
        "length",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(read_dom(cx, |dom| form_controls(dom, id).len()).into())
        }),
        None,
    ),
];

pub(super) const FORM_METHODS: &[Method] = &[
    // `submit()` sends no `submit` event, as a browser's does not; the drawer hears it.
    ("submit", 0, |this, _, cx| {
        let id = node_of(this)?;
        crate::bind::events::queue_submit(cx, id)?;
        Ok(JsValue::undefined())
    }),
    ("requestSubmit", 1, |this, args, cx| {
        let id = node_of(this)?;
        crate::bind::events::submit(cx, id, node_id(&arg(args, 0)))?;
        Ok(JsValue::undefined())
    }),
    ("reset", 0, |this, _, cx| {
        let id = node_of(this)?;
        let allowed = crate::bind::events::fire(
            cx,
            this,
            "Event",
            "reset",
            &[("bubbles", true.into()), ("cancelable", true.into())],
        )?;
        if allowed {
            with_dom(cx, |dom| {
                for control in form_controls(dom, id) {
                    if let Some(node) = dom.get_mut(control) {
                        node.set_dirty_value(false);
                        node.set_dirty_checked(false);
                        let is_checked = node.attr("checked").is_some();
                        node.set_checked(is_checked);
                        node.set_selected(None);
                        let default = node.attr("value").unwrap_or("").to_owned();
                        if let Some(draft) = node.draft_mut() {
                            *draft = crate::field::Draft::new(default);
                        }
                    }
                }
            });
            crate::controls::file_input::reset(cx, id);
        }
        Ok(JsValue::undefined())
    }),
    ("checkValidity", 0, |_, _, _| Ok(true.into())),
    ("reportValidity", 0, |_, _, _| Ok(true.into())),
];

pub(super) const FORM_REFLECTED: &[(&str, &str, Reflect)] = &[
    ("action", "action", Reflect::Url),
    ("method", "method", Reflect::Keyword("get")),
    ("name", "name", Reflect::Text),
    ("target", "target", Reflect::Text),
    (
        "enctype",
        "enctype",
        Reflect::Keyword("application/x-www-form-urlencoded"),
    ),
    ("noValidate", "novalidate", Reflect::Flag),
    ("autocomplete", "autocomplete", Reflect::Keyword("on")),
    ("acceptCharset", "accept-charset", Reflect::Text),
];

/// What a `<label>` is for: the control its `for` names, or the first one inside it.
pub fn label_control(dom: &Dom, label: NodeId) -> Option<NodeId> {
    if let Some(named) = dom.get_attr(label, "for") {
        let root = dom.root_of(label);
        return dom
            .descendants(root)
            .into_iter()
            .find(|n| dom.get_attr(*n, "id").as_deref() == Some(named.as_str()));
    }
    dom.descendants(label).into_iter().find(|n| {
        matches!(
            dom.get(*n).and_then(|x| x.tag()),
            Some("input" | "select" | "textarea" | "button" | "meter" | "output" | "progress")
        )
    })
}

pub(super) const LABEL_ACCESSORS: &[Accessor] = &[
    (
        "control",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            let control = read_dom(cx, |dom| label_control(dom, id));
            Ok(wrap_opt(cx, control))
        }),
        None,
    ),
    ("form", Some(|this, _, cx| form_of(this, cx)), None),
];

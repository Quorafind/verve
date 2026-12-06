//! The form controls: `<input>`, `<textarea>`, `<select>`, `<option>`, `<button>`, `<form>` and `<label>`, and what a field keeps.

use boa_engine::{Context, JsResult, JsValue};
use verve::native::{self, arg, arg_text, js_text};

use super::tag_of;
use crate::bind::node::{read_dom, with_dom, wrap_opt};
use crate::bind::{Accessor, Method, node_id, node_of, opt_string};
use crate::controls::input_value::{Facets, Mode, mode, sanitize, selection_applies};
use crate::controls::text_selection::{RangeMode, Selection};
use crate::dom::{Dom, NodeId};

/// The selection of the field `id`, `None` where the selection APIs do not apply.
fn selection_of(context: &mut Context, id: NodeId) -> Option<Selection> {
    with_dom(context, |dom| {
        selection_applies(dom, id)
            .then(|| dom.text_selection(id))
            .flatten()
    })
}

fn selection_part(this: &JsValue, context: &mut Context, end: bool) -> JsResult<JsValue> {
    let id = node_of(this)?;
    Ok(selection_of(context, id).map_or(JsValue::null(), |s| {
        JsValue::from(if end { s.end } else { s.start } as f64)
    }))
}

/// A WebIDL `unsigned long`: what is past the end of a field's text is its end.
fn offset(value: &JsValue, context: &mut Context) -> JsResult<usize> {
    Ok(value.to_u32(context)? as usize)
}

/// Makes the field's draft the text it shows, before an edit to it, where its caret and
/// selection are; the value is the field's own from then on.
pub fn ensure_draft(dom: &mut Dom, id: NodeId) {
    dom.sync_draft(id);
    if let Some(node) = dom.get_mut(id)
        && node.draft().is_some()
    {
        node.set_dirty_value(true);
    }
}

/// Refuses the selection APIs where they do not apply: an input of a type with no text to
/// select (`number`, `email`, a checkbox, …).
fn check_selectable(context: &mut Context, id: NodeId) -> JsResult<()> {
    if read_dom(context, |dom| selection_applies(dom, id)) {
        return Ok(());
    }
    let kind = read_dom(context, |dom| input_type(dom, id));
    Err(crate::bind::dom_error(
        context,
        &format!("The input element's type ('{kind}') does not support selection."),
        "InvalidStateError",
    ))
}

/// HTML's "set the selection range" of `this`, with a `select` event queued when it changed
/// the selection.
fn set_selection(
    this: &JsValue,
    context: &mut Context,
    start: usize,
    end: usize,
    backward: bool,
) -> JsResult<JsValue> {
    let id = node_of(this)?;
    if with_dom(context, |dom| {
        dom.set_selection_range(id, start, end, backward)
    }) {
        queue_select(this, context)?;
    }
    Ok(JsValue::undefined())
}

/// Queues the `select` event of a field whose selection changed, as a task of its own.
fn queue_select(this: &JsValue, context: &mut Context) -> JsResult<()> {
    let task = native::closure(
        context,
        "",
        0,
        |_, _, field: &boa_engine::heap::HeapVal, cx| {
            let field = field.to_js_value();
            crate::bind::events::fire_event(cx, &field, "Event", "select", &[], true)?;
            Ok(JsValue::undefined())
        },
        boa_engine::heap::HeapVal::from_js_value(this.clone()),
    );
    let timer = native::global(context, "setTimeout")?;
    verve::call(
        context,
        &timer,
        &JsValue::undefined(),
        &[task.into(), 0.into()],
    )?;
    Ok(())
}

pub(super) const FIELD_ACCESSORS: &[Accessor] = &[
    (
        "value",
        Some(|this, _, cx| crate::controls::file_input::field_value(this, cx)),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let value = opt_string(args, 0, cx)?.unwrap_or_default();
            crate::controls::file_input::set_value(cx, id, &value)?;
            // A field's text never holds a line break unless it is a textarea's; an input's is
            // what its type makes of it, and a button's or a checkbox's is its attribute.
            let value = if tag_of(cx, id).as_deref() == Some("input") {
                let (kind, facets) = read_dom(cx, |dom| (input_type(dom, id), Facets::of(dom, id)));
                if matches!(mode(&kind), Mode::Default | Mode::DefaultOn) {
                    with_dom(cx, |dom| dom.set_attr(id, "value", &value));
                    return Ok(JsValue::undefined());
                }
                if kind == "range" {
                    value.replace(['\r', '\n'], "")
                } else {
                    sanitize(&kind, &value, facets)
                }
            } else {
                // A textarea's value has its line breaks as line feeds.
                value.replace("\r\n", "\n").replace('\r', "\n")
            };
            // A script's value ends the field's undo history, also when it is the text it had.
            crate::state::shared(cx)
                .borrow_mut()
                .field_history
                .remove(&id);
            with_dom(cx, |dom| {
                // What the field held is what the new value is told apart from, for whether the
                // caret goes to the end.
                dom.sync_draft(id);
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
            let start = offset(&arg(args, 0), cx)?;
            check_selectable(cx, id)?;
            let Some(now) = selection_of(cx, id) else {
                return Ok(JsValue::undefined());
            };
            set_selection(this, cx, start, now.end.max(start), now.backward)
        }),
    ),
    (
        "selectionEnd",
        Some(|this, _, cx| selection_part(this, cx, true)),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let end = offset(&arg(args, 0), cx)?;
            check_selectable(cx, id)?;
            let Some(now) = selection_of(cx, id) else {
                return Ok(JsValue::undefined());
            };
            set_selection(this, cx, now.start, end, now.backward)
        }),
    ),
    (
        "selectionDirection",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(selection_of(cx, id).map_or(JsValue::null(), |s| {
                js_text(if s.backward { "backward" } else { "forward" })
            }))
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let backward = opt_string(args, 0, cx)?.is_some_and(|d| d == "backward");
            check_selectable(cx, id)?;
            let Some(now) = selection_of(cx, id) else {
                return Ok(JsValue::undefined());
            };
            set_selection(this, cx, now.start, now.end, backward)
        }),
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
];

pub(super) const FIELD_METHODS: &[Method] = &[
    ("select", 0, |this, _, cx| {
        let id = node_of(this)?;
        if selection_of(cx, id).is_some() {
            return set_selection(this, cx, 0, usize::MAX, false);
        }
        // A field of a type with no selection to script (`email`, `number`) still selects
        // what it shows.
        with_dom(cx, |dom| {
            if let Some(draft) = dom.get_mut(id).and_then(|n| n.draft_mut()) {
                draft.select_all();
            }
        });
        Ok(JsValue::undefined())
    }),
    ("setSelectionRange", 2, |this, args, cx| {
        let id = node_of(this)?;
        let start = offset(&arg(args, 0), cx)?;
        let end = offset(&arg(args, 1), cx)?;
        let backward = opt_string(args, 2, cx)?.is_some_and(|d| d == "backward");
        check_selectable(cx, id)?;
        set_selection(this, cx, start, end, backward)
    }),
    ("setRangeText", 1, |this, args, cx| {
        let id = node_of(this)?;
        // The two overloads: the replacement alone, or with a start, an end and a mode.
        if args.is_empty() || args.len() == 2 {
            return Err(boa_engine::JsNativeError::typ()
                .with_message("setRangeText() takes a replacement, and a start and an end")
                .into());
        }
        let replacement = arg_text(args, 0, cx)?;
        let (range, mode) = if args.len() == 1 {
            (None, RangeMode::Preserve)
        } else {
            let (start, end) = (offset(&args[1], cx)?, offset(&args[2], cx)?);
            let mode = match args.get(3).filter(|m| !m.is_undefined()) {
                Some(mode) => {
                    let mode = mode.to_string(cx)?.to_std_string_escaped();
                    RangeMode::parse(&mode).ok_or_else(|| {
                        boa_engine::JsNativeError::typ().with_message(format!(
                            "'{mode}' is not a valid value for enumeration SelectionMode"
                        ))
                    })?
                }
                None => RangeMode::Preserve,
            };
            (Some((start, end)), mode)
        };
        check_selectable(cx, id)?;
        if let Some((start, end)) = range
            && start > end
        {
            return Err(crate::bind::dom_error(
                cx,
                "The provided start is after the end.",
                "IndexSizeError",
            ));
        }
        if with_dom(cx, |dom| dom.set_range_text(id, &replacement, range, mode)) {
            queue_select(this, cx)?;
        }
        Ok(JsValue::undefined())
    }),
];

/// The form an element is in, or the one its `form` attribute names.
/// The `form` of a form-associated element: its form owner.
pub(crate) fn form_of(this: &JsValue, context: &mut Context) -> JsResult<JsValue> {
    let id = node_of(this)?;
    let form = read_dom(context, |dom| dom.form_owner(id));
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
    crate::controls::input_value::type_of(dom.get_attr(id, "type").as_deref())
}

pub(super) const TEXTAREA_ACCESSORS: &[Accessor] =
    &[("type", Some(|_, _, _| Ok(js_text("textarea"))), None)];

// ─── Select and option ──────────────────────────────────────────────────────────────────────

/// The `<select>` whose options `option` is among.
fn select_of_option(dom: &Dom, option: NodeId) -> Option<NodeId> {
    dom.select_of_option(option)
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
        None => dom.option_own_selectedness(option),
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
        // An option in no select keeps what it is set to, for the select it joins.
        None => {
            if let Some(node) = dom.get_mut(option) {
                node.set_checked(on);
                node.set_dirty_checked(true);
            }
        }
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
            crate::bind::live::options_collection(this, cx, move |dom| dom.options(id))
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
        Some(|this, args, cx| {
            let select = this
                .as_object()
                .ok_or_else(|| verve::native::type_error("Illegal invocation"))?;
            let length = arg(args, 0).to_u32(cx)?;
            crate::bind::live::set_length(&select, length, cx)?;
            Ok(JsValue::undefined())
        }),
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
];

/// The controls in `form`'s `elements`, in tree order: the listed elements it owns, but no
/// image button.
pub(crate) fn form_elements(dom: &Dom, form: NodeId) -> Vec<NodeId> {
    let mut listed = dom.form_listed(form);
    listed.retain(|id| {
        !(dom.get(*id).and_then(|n| n.tag()) == Some("input") && input_type(dom, *id) == "image")
    });
    listed
}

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
            crate::bind::live::form_controls_collection(this, cx, move |dom| form_elements(dom, id))
        }),
        None,
    ),
    (
        "length",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(read_dom(cx, |dom| form_elements(dom, id).len()).into())
        }),
        None,
    ),
];

pub(super) const FORM_METHODS: &[Method] = &[
    // `submit()` sends no `submit` event, as a browser's does not; the drawer hears it.
    ("submit", 0, |this, _, cx| {
        let id = node_of(this)?;
        crate::bind::events::queue_submit(cx, id, None)?;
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
                    // A select's reset: each option's selectedness back to its attribute's.
                    if dom.get(control).and_then(|n| n.tag()) == Some("select") {
                        for option in dom.options(control) {
                            if let Some(node) = dom.get_mut(option) {
                                node.set_dirty_checked(false);
                                node.set_checked(false);
                            }
                        }
                    }
                }
            });
            crate::controls::file_input::reset(cx, id);
        }
        Ok(JsValue::undefined())
    }),
    ("checkValidity", 0, |this, _, cx| {
        let id = node_of(this)?;
        Ok(crate::bind::validation::check_form(cx, id)?.into())
    }),
    // Nothing shows the problems to the person: the events are the report.
    ("reportValidity", 0, |this, _, cx| {
        let id = node_of(this)?;
        Ok(crate::bind::validation::check_form(cx, id)?.into())
    }),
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
    // The form owner of the control it labels, when that is form-associated.
    (
        "form",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            let form = read_dom(cx, |dom| {
                let control = label_control(dom, id)?;
                let associated = matches!(
                    dom.get(control).and_then(|n| n.tag()),
                    Some("button" | "input" | "output" | "select" | "textarea")
                );
                associated.then(|| dom.form_owner(control)).flatten()
            });
            Ok(wrap_opt(cx, form))
        }),
        None,
    ),
];

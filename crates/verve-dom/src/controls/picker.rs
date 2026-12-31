//! The pop-ups of `<input type=color|date|time|datetime-local>`: which inputs have one, what a
//! value they take looks like, and what a value chosen in the pop-up does (P32).
//!
//! A click opens the pop-up ([`crate::Document::take_open_select`] hands the node to the shell,
//! which draws it); the shell answers with [`Document::pick_value`]. In Electron 39.8.10 a hidden
//! window shows no pop-up and the page hears nothing of it beyond the click, so what Chromium
//! fires when a value is chosen is not observed: Verve fires `input` and then `change` once, if
//! the value changed.

use boa_engine::{Context, JsResult, JsValue};

use crate::Document;
use crate::bind::element::input_type;
use crate::bind::node::{read_dom, with_dom};
use crate::dom::{Dom, NodeId};

/// Whether `id` is an input with a pop-up of its own that a person can use: a `color`, `date`,
/// `time` or `datetime-local` input that is not disabled or read-only.
pub(crate) fn has_picker(dom: &Dom, id: NodeId) -> bool {
    let Some(node) = dom.get(id) else {
        return false;
    };
    node.tag() == Some("input")
        && !dom.is_disabled(id)
        && node.attr("readonly").is_none()
        && matches!(
            input_type(dom, id).as_str(),
            "color" | "date" | "time" | "datetime-local"
        )
}

/// The days in a month of the proleptic Gregorian calendar.
fn days_in(year: u32, month: u32) -> u32 {
    match month {
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => {
            29
        }
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

fn digits(text: &str, len: usize) -> Option<u32> {
    (text.len() == len && text.bytes().all(|b| b.is_ascii_digit())).then(|| text.parse().ok())?
}

fn is_date(text: &str) -> bool {
    let mut parts = text.splitn(3, '-');
    let (Some(y), Some(m), Some(d)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    match (digits(y, 4), digits(m, 2), digits(d, 2)) {
        (Some(year @ 1..), Some(month @ 1..=12), Some(day @ 1..)) => day <= days_in(year, month),
        _ => false,
    }
}

/// `HH:MM`, with the seconds and the fraction of one that a script may have written
/// (`HH:MM:SS` and `HH:MM:SS.fff`, one to three digits).
fn is_time(text: &str) -> bool {
    let mut parts = text.splitn(3, ':');
    let (Some(h), Some(m), seconds) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let seconds = seconds.is_none_or(|rest| {
        let (whole, fraction) = rest.split_once('.').unwrap_or((rest, ""));
        matches!(digits(whole, 2), Some(0..=59))
            && (fraction.is_empty() && !rest.contains('.')
                || (1..=3).contains(&fraction.len())
                    && fraction.bytes().all(|b| b.is_ascii_digit()))
    });
    seconds && matches!((digits(h, 2), digits(m, 2)), (Some(0..=23), Some(0..=59)))
}

/// Whether `value` is how an input of `kind` (its `type`) writes a value a pop-up can choose.
pub(crate) fn is_value(kind: &str, value: &str) -> bool {
    match kind {
        "color" => {
            value.len() == 7
                && value.starts_with('#')
                && value[1..].bytes().all(|b| b.is_ascii_hexdigit())
        }
        "date" => is_date(value),
        "time" => is_time(value),
        "datetime-local" => value
            .split_once('T')
            .is_some_and(|(date, time)| is_date(date) && is_time(time)),
        _ => false,
    }
}

impl Document {
    /// A value chosen in the pop-up of the input `node`: it becomes the input's value, and the
    /// page hears `input` and then `change`. Nothing happens when the input is gone, disabled
    /// or read-only, when it is not the element with the focus, when the value is not written as
    /// the type writes it, or when it is the value already there. The shell opens a pop-up for
    /// the focused input and closes it as the focus leaves, so an answer for an input without the
    /// focus is stale: a reload may have given the same number to another document's input.
    pub fn pick_value(&self, runtime: &mut verve::Runtime, node: NodeId, value: &str) {
        let changed = with_dom(runtime.context(), |dom| {
            if dom.focused != Some(node)
                || !has_picker(dom, node)
                || !is_value(&input_type(dom, node), value)
            {
                return false;
            }
            let value = if value.starts_with('#') {
                value.to_ascii_lowercase()
            } else {
                value.to_owned()
            };
            if dom.value(node) == value {
                return false;
            }
            if let Some(n) = dom.get_mut(node) {
                n.set_dirty_value(true);
            }
            dom.set_value(node, &value)
        });
        if changed {
            self.fire(
                runtime,
                node,
                "Event",
                "input",
                &[("bubbles", true.into()), ("composed", true.into())],
            );
            self.fire(
                runtime,
                node,
                "Event",
                "change",
                &[("bubbles", true.into())],
            );
        }
        runtime.run_microtasks();
    }
}

/// A click the page did not prevent landed on `id` or what it is inside: the nearest input with
/// a pop-up asks for it to open. The shell opens it for the focused input and takes its answer
/// from that input only, so an input a script clicked (the swatch pattern: a button's handler
/// clicks a colour input) takes the focus. That is Verve's choice: Chromium opens the chooser
/// without moving the focus. An input with no box (`display: none`, the `hidden` attribute,
/// `visibility: hidden`) opens nothing and takes no focus: the shell has nothing to hang a pop-up
/// on, and Chromium's `ColorInputType` returns early without a layout object (read from its
/// source, not observed; its `visibility: hidden` case may open, which Verve cannot draw).
pub(crate) fn ask(context: &mut boa_engine::Context, id: NodeId) {
    let shown = read_dom(context, |dom| {
        has_picker(dom, id)
            && dom.is_shown(id)
            && dom.get(id).and_then(|n| n.style_value("visibility")) != Some("hidden")
    });
    if shown {
        if let Err(error) = crate::bind::events::set_focus_from(context, Some(id), false) {
            verve::report(context, &error);
        }
        crate::state::shared(context).borrow_mut().picker_open = Some(id);
    }
}

/// `input.showPicker()`: opens what a click on the input opens (the file dialog, a pop-up), inside
/// a person's activation only. An input with neither does nothing.
pub(crate) fn show_picker(
    this: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let id = crate::bind::node_of(this)?;
    let (kind, fixed) = read_dom(context, |dom| {
        let fixed = dom.is_disabled(id) || dom.get_attr(id, "readonly").is_some();
        (input_type(dom, id), fixed)
    });
    let refused = if fixed {
        let why = "HTMLInputElement::showPicker() cannot be used on immutable controls.";
        Some((why, "InvalidStateError"))
    } else if !crate::state::shared(context).borrow().has_activation() {
        let why = "HTMLInputElement::showPicker() requires a user gesture.";
        Some((why, "NotAllowedError"))
    } else {
        None
    };
    if let Some((why, name)) = refused {
        let message = format!("Failed to execute 'showPicker' on 'HTMLInputElement': {why}");
        return Err(crate::bind::dom_error(context, &message, name));
    }
    if kind == "file" {
        super::file_input::ask(context, id);
    } else {
        ask(context, id);
    }
    Ok(JsValue::undefined())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_is_written_the_way_the_type_writes_it() {
        assert!(is_value("color", "#00ff7F"));
        assert!(!is_value("color", "00ff7f"));
        assert!(!is_value("color", "#00ff7"));
        assert!(!is_value("color", "#00ff7g"));
        assert!(is_value("date", "2020-02-29"));
        assert!(!is_value("date", "2021-02-29"));
        assert!(!is_value("date", "1900-02-29"));
        assert!(is_value("date", "2000-02-29"));
        assert!(!is_value("date", "2020-13-01"));
        assert!(!is_value("date", "2020-1-01"));
        assert!(is_value("time", "23:59"));
        assert!(!is_value("time", "24:00"));
        assert!(!is_value("time", "9:00"));
        assert!(is_value("time", "13:05:30"));
        assert!(is_value("time", "13:05:30.5"));
        assert!(is_value("datetime-local", "2020-03-04T13:05:30.125"));
        assert!(!is_value("time", "13:05:60"));
        assert!(!is_value("time", "13:05:30."));
        assert!(!is_value("time", "13:05:30.1234"));
        assert!(!is_value("time", "13:05:3"));
        assert!(is_value("datetime-local", "2020-03-04T13:05"));
        assert!(!is_value("datetime-local", "2020-03-04 13:05"));
        assert!(!is_value("text", "2020-03-04"));
    }
}

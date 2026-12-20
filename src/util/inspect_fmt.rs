//! Formatting helpers for `util.inspect`: functions, errors, collection entries, properties,
//! and multi-column array layout.

use boa_engine::{
    Context, JsObject, JsResult, JsValue, builtins::promise::PromiseState, js_string,
    property::PropertyKey,
};

use crate::native::{get, text_of};

use super::inspect::{Entries, Extras, Walk, format_primitive, format_value, width};
use super::types::{
    Descriptor, descriptor, function_kind, function_name, has_own, is_class, is_index, items,
};
use super::{Compact, quote};

pub(super) fn function_base(
    target: &JsObject,
    constructor: &Option<String>,
    tag: &str,
    context: &mut Context,
) -> JsResult<String> {
    let name = function_name(target, context)?;
    if is_class(target, context)? {
        let mut base = if name.is_empty() {
            "[class (anonymous)".to_owned()
        } else {
            format!("[class {name}")
        };
        if let Some(parent) = target.prototype() {
            let function_prototype = context.intrinsics().constructors().function().prototype();
            if !JsObject::equals(&parent, &function_prototype) && parent.is_callable() {
                let parent_name = function_name(&parent, context)?;
                if !parent_name.is_empty() {
                    base.push_str(&format!(" extends {parent_name}"));
                }
            }
        }
        base.push(']');
        if let Some(c) = constructor
            && c != "Function"
        {
            base.push_str(&format!(" [{c}]"));
        }
        return Ok(base);
    }
    let kind = function_kind(target, context)?;
    let mut base = format!("[{kind}");
    if constructor.is_none() {
        base.push_str(" (null prototype)");
    }
    if name.is_empty() {
        base.push_str(" (anonymous)");
    } else {
        base.push_str(&format!(": {name}"));
    }
    base.push(']');
    if let Some(c) = constructor
        && *c != kind
        && c != "Function"
    {
        base.push_str(&format!(" {c}"));
    }
    if !tag.is_empty() && constructor.as_deref() != Some(tag) {
        base.push_str(&format!(" [{tag}]"));
    }
    Ok(base)
}

/// An error as Node writes one: its stack, headed `Name: message`, or `[Name: message]` when
/// it has no stack; the keys its stack already says are left out.
pub(super) fn format_error(
    walk: &Walk,
    target: &JsObject,
    keys: &mut Vec<PropertyKey>,
    context: &mut Context,
) -> JsResult<String> {
    let name = match target.get(js_string!("name"), context)? {
        n if n.is_null_or_undefined() => "Error".to_owned(),
        n => text_of(&n, context)?,
    };
    let message = match target.get(js_string!("message"), context)? {
        m if m.is_undefined() => String::new(),
        m => text_of(&m, context)?,
    };
    let header = if message.is_empty() {
        name.clone()
    } else {
        format!("{name}: {message}")
    };
    let stack = match target.get(js_string!("stack"), context)? {
        s if s.is_string() => crate::print(&s),
        _ => String::new(),
    };
    // Boa's stack is the frames alone; another engine's starts with the header.
    let frames_only = stack.trim_start().starts_with("at ");
    let mut text = if stack.trim().is_empty() {
        header.clone()
    } else if frames_only {
        format!("{header}\n{}", stack.trim_end())
    } else {
        stack.trim_end().to_owned()
    };
    keys.retain(|key| {
        let PropertyKey::String(k) = key else {
            return true;
        };
        let k = k.to_std_string_escaped();
        !(k == "stack"
            || (k == "message" && text.contains(&message))
            || (k == "name" && text.contains(&name)))
    });
    if has_own(target, js_string!("cause"), context)?
        && !keys
            .iter()
            .any(|k| matches!(k, PropertyKey::String(s) if s.to_std_string_escaped() == "cause"))
    {
        keys.push(js_string!("cause").into());
    }
    if get(&target.clone().into(), "errors", context)?.is_object()
        && target
            .get(js_string!("errors"), context)?
            .as_object()
            .is_some_and(|e| e.is_array())
        && !keys
            .iter()
            .any(|k| matches!(k, PropertyKey::String(s) if s.to_std_string_escaped() == "errors"))
    {
        keys.push(js_string!("errors").into());
    }
    let from = text.find(&message).map_or(0, |at| at + message.len());
    if !text[from.min(text.len())..].contains("\n    at") {
        text = format!("[{text}]");
    }
    if walk.indentation != 0 {
        text = text.replace('\n', &format!("\n{}", " ".repeat(walk.indentation)));
    }
    Ok(text)
}

pub(super) fn format_entries(
    walk: &mut Walk,
    value: &JsValue,
    entries: &Entries,
    recurse: usize,
    context: &mut Context,
) -> JsResult<Vec<String>> {
    let mut output = Vec::new();
    match entries {
        Entries::None => {}
        Entries::Array(target) => {
            let length = target
                .get(js_string!("length"), context)?
                .to_length(context)? as usize;
            let max = walk.options.max_array_length.min(length as f64) as usize;
            let mut at = 0;
            let mut shown = 0;
            while at < length && shown < max {
                if !has_own(target, at as u32, context)? {
                    let mut holes = 0;
                    while at < length && !has_own(target, at as u32, context)? {
                        holes += 1;
                        at += 1;
                    }
                    output.push(walk.stylize(
                        &format!("<{holes} empty item{}>", if holes > 1 { "s" } else { "" }),
                        "undefined",
                    ));
                } else {
                    let key: PropertyKey = (at as u32).into();
                    output.push(format_property(
                        walk,
                        target,
                        &key,
                        recurse,
                        Extras::Array,
                        context,
                    )?);
                    at += 1;
                }
                shown += 1;
            }
            let remaining = length - at;
            if remaining > 0 {
                output.push(format!(
                    "... {remaining} more item{}",
                    if remaining > 1 { "s" } else { "" }
                ));
            }
        }
        Entries::TypedArray(target) => {
            let length = target
                .get(js_string!("length"), context)?
                .to_length(context)? as usize;
            let max = walk.options.max_array_length.min(length as f64) as usize;
            for at in 0..max {
                let item = target.get(at as u32, context)?;
                output.push(format_primitive(walk, &item, context)?);
            }
            if length > max {
                let remaining = length - max;
                output.push(format!(
                    "... {remaining} more item{}",
                    if remaining > 1 { "s" } else { "" }
                ));
            }
        }
        Entries::Set => {
            walk.indentation += 2;
            let all = items(value, context)?;
            let max = walk.options.max_array_length.min(all.len() as f64) as usize;
            for item in &all[..max] {
                output.push(format_value(walk, item, recurse, context)?);
            }
            if all.len() > max {
                let remaining = all.len() - max;
                output.push(format!(
                    "... {remaining} more item{}",
                    if remaining > 1 { "s" } else { "" }
                ));
            }
            walk.indentation -= 2;
        }
        Entries::Map => {
            walk.indentation += 2;
            let all = items(value, context)?;
            let max = walk.options.max_array_length.min(all.len() as f64) as usize;
            for pair in &all[..max] {
                let pair = crate::native::list_of(pair, context)?;
                let key = format_value(
                    walk,
                    &pair.first().cloned().unwrap_or_default(),
                    recurse,
                    context,
                )?;
                let item = format_value(
                    walk,
                    &pair.get(1).cloned().unwrap_or_default(),
                    recurse,
                    context,
                )?;
                output.push(format!("{key} => {item}"));
            }
            if all.len() > max {
                let remaining = all.len() - max;
                output.push(format!(
                    "... {remaining} more item{}",
                    if remaining > 1 { "s" } else { "" }
                ));
            }
            walk.indentation -= 2;
        }
        Entries::ArrayBuffer(bytes) => {
            let max = (walk.options.max_array_length as usize).min(bytes.len());
            let mut hex: Vec<String> = bytes[..max].iter().map(|b| format!("{b:02x}")).collect();
            if bytes.len() > max {
                hex.push(format!(
                    "... {} more byte{}",
                    bytes.len() - max,
                    if bytes.len() - max > 1 { "s" } else { "" }
                ));
            }
            output.push(format!(
                "{}: <{}>",
                walk.stylize("[Uint8Contents]", "special"),
                hex.join(" ")
            ));
        }
        Entries::Promise(promise) => match promise.state() {
            PromiseState::Pending => output.push(walk.stylize("<pending>", "special")),
            PromiseState::Fulfilled(result) => {
                walk.indentation += 2;
                let shown = format_value(walk, &result, recurse, context)?;
                walk.indentation -= 2;
                output.push(shown);
            }
            PromiseState::Rejected(reason) => {
                walk.indentation += 2;
                let shown = format_value(walk, &reason, recurse, context)?;
                walk.indentation -= 2;
                output.push(format!("{} {shown}", walk.stylize("<rejected>", "special")));
            }
        },
        Entries::Weak => output.push(walk.stylize("<items unknown>", "special")),
    }
    Ok(output)
}

/// A key as Node writes it: bare when it is an identifier, quoted otherwise, in brackets when
/// it is a symbol or not enumerable.
fn key_text(walk: &Walk, key: &PropertyKey, enumerable: bool) -> String {
    match key {
        PropertyKey::Symbol(symbol) => {
            let text = symbol.descriptive_string().to_std_string_escaped();
            format!("[{}]", walk.stylize(&text, "symbol"))
        }
        _ => {
            let text = match key {
                PropertyKey::String(s) => s.to_std_string_escaped(),
                PropertyKey::Index(i) => i.get().to_string(),
                PropertyKey::Symbol(_) => unreachable!(),
            };
            if text == "__proto__" {
                "['__proto__']".into()
            } else if !enumerable {
                format!("[{text}]")
            } else if is_identifier(&text) {
                walk.stylize(&text, "name")
            } else {
                walk.stylize(&quote(&text), "string")
            }
        }
    }
}

fn is_identifier(text: &str) -> bool {
    let mut chars = text.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub(super) fn format_property(
    walk: &mut Walk,
    target: &JsObject,
    key: &PropertyKey,
    recurse: usize,
    extras: Extras,
    context: &mut Context,
) -> JsResult<String> {
    let found = descriptor(target, key, context)?;
    let found = match found {
        Some(found) => found,
        // A key listed but not own — `byteLength` of an `ArrayBuffer` — read as a value.
        None => Descriptor {
            value: Some(target.get(key.clone(), context)?),
            get: None,
            set: None,
            enumerable: true,
        },
    };
    let shown = if let Some(value) = &found.value {
        let diff = if walk.options.compact != Compact::True || extras != Extras::Object {
            2
        } else {
            3
        };
        walk.indentation += diff;
        let shown = format_value(walk, value, recurse, context);
        walk.indentation -= diff;
        shown?
    } else if let Some(getter) = &found.get {
        let label = if found.set.is_some() {
            "Getter/Setter"
        } else {
            "Getter"
        };
        if walk.options.getters {
            match crate::call(context, getter, &target.clone().into(), &[]) {
                Ok(value) => {
                    walk.indentation += 2;
                    let shown = format_value(walk, &value, recurse, context);
                    walk.indentation -= 2;
                    format!(
                        "{} {}",
                        walk.stylize(&format!("[{label}:"), "special"),
                        shown?
                    ) + &walk.stylize("]", "special")
                }
                Err(error) => {
                    let message = crate::describe(context, &error);
                    walk.stylize(
                        &format!("[{label}: <Inspection threw ({message})>]"),
                        "special",
                    )
                }
            }
        } else {
            walk.stylize(&format!("[{label}]"), "special")
        }
    } else if found.set.is_some() {
        walk.stylize("[Setter]", "special")
    } else {
        walk.stylize("undefined", "undefined")
    };
    if extras == Extras::Array && is_index(key) {
        return Ok(shown);
    }
    Ok(format!(
        "{}: {shown}",
        key_text(walk, key, found.enumerable)
    ))
}

/// Long arrays of short entries in columns, as Node lays them out.
fn group_array_elements(
    walk: &Walk,
    output: Vec<String>,
    value: Option<&JsValue>,
    context: &mut Context,
) -> JsResult<Vec<String>> {
    let mut total = 0usize;
    let mut max_length = 0usize;
    let mut output_length = output.len();
    let more_items = (walk.options.max_array_length as usize) < output.len()
        || output.last().is_some_and(|l| {
            l.starts_with("... ") && l.ends_with("more items") || l.ends_with("more item")
        });
    if more_items && output_length > 0 {
        output_length -= 1;
    }
    let separator_space = 2;
    let mut lengths = Vec::with_capacity(output_length);
    for entry in &output[..output_length] {
        let len = width(entry);
        lengths.push(len);
        total += len + separator_space;
        max_length = max_length.max(len);
    }
    let actual_max = max_length + separator_space;
    let break_length = walk.options.break_length;
    if (actual_max * 3 + walk.indentation) as f64 >= break_length
        || !((total as f64 / actual_max as f64) > 5. || max_length <= 6)
    {
        return Ok(output);
    }
    let average_bias = (actual_max as f64 - total as f64 / output.len() as f64).sqrt();
    let biased_max = (actual_max as f64 - 3. - average_bias).max(1.);
    let compact = match walk.options.compact {
        Compact::Level(n) => n as f64,
        Compact::True => 3.,
    };
    let columns = ((2.5 * biased_max * output_length as f64).sqrt() / biased_max)
        .round()
        .min(((break_length - walk.indentation as f64) / actual_max as f64).floor())
        .min(compact * 4.)
        .min(15.);
    if columns <= 1. {
        return Ok(output);
    }
    let columns = columns as usize;
    let mut max_line_length = Vec::with_capacity(columns);
    for i in 0..columns {
        let mut line_length = 0;
        let mut j = i;
        while j < output_length {
            line_length = line_length.max(lengths[j]);
            j += columns;
        }
        max_line_length.push(line_length + separator_space);
    }
    // Numbers line up on the right, everything else on the left.
    let mut pad_start = value.is_some();
    if let Some(value) = value.and_then(|v| v.as_object()) {
        for at in 0..output_length {
            let item = value.get(at as u32, context)?;
            if !item.is_number() && !item.is_bigint() {
                pad_start = false;
                break;
            }
        }
    }
    let pad = |text: &str, to: usize, start: bool| -> String {
        let len = width(text);
        if len >= to {
            return text.to_owned();
        }
        let fill = " ".repeat(to - len);
        if start {
            format!("{fill}{text}")
        } else {
            format!("{text}{fill}")
        }
    };
    let mut grouped = Vec::new();
    let mut i = 0;
    while i < output_length {
        let max = (i + columns).min(output_length);
        let mut line = String::new();
        let mut j = i;
        while j < max - 1 {
            line.push_str(&pad(
                &format!("{}, ", output[j]),
                max_line_length[j - i],
                pad_start,
            ));
            j += 1;
        }
        if pad_start {
            line.push_str(&pad(
                &output[j],
                max_line_length[j - i] - separator_space,
                true,
            ));
        } else {
            line.push_str(&output[j]);
        }
        grouped.push(line);
        i += columns;
    }
    if more_items {
        grouped.push(output[output_length].clone());
    }
    Ok(grouped)
}

fn below_break_length(walk: &Walk, output: &[String], start: usize, base: &str) -> bool {
    let mut total = output.len() + start;
    if (total + output.len()) as f64 > walk.options.break_length {
        return false;
    }
    for entry in output {
        total += width(entry);
        if total as f64 > walk.options.break_length {
            return false;
        }
    }
    base.is_empty() || !base.contains('\n')
}

#[allow(clippy::too_many_arguments)]
pub(super) fn reduce(
    walk: &mut Walk,
    mut output: Vec<String>,
    base: &str,
    braces: &(String, String),
    extras: Extras,
    recurse: usize,
    value: Option<&JsValue>,
    context: &mut Context,
) -> String {
    let base_space = if base.is_empty() {
        String::new()
    } else {
        format!("{base} ")
    };
    match walk.options.compact {
        Compact::Level(level) => {
            if level >= 1 {
                let entries = output.len();
                if extras == Extras::Array && entries > 6 {
                    output = group_array_elements(walk, output, value, context).unwrap_or_default();
                }
                if (walk.current_depth - recurse) < level as usize && entries == output.len() {
                    let start = output.len() + walk.indentation + braces.0.len() + base.len() + 10;
                    if below_break_length(walk, &output, start, base) {
                        let joined = output.join(", ");
                        if !joined.contains('\n') {
                            return format!("{base_space}{} {joined} {}", braces.0, braces.1);
                        }
                    }
                }
            }
            let indentation = format!("\n{}", " ".repeat(walk.indentation));
            format!(
                "{base_space}{}{indentation}  {}{indentation}{}",
                braces.0,
                output.join(&format!(",{indentation}  ")),
                braces.1
            )
        }
        Compact::True => {
            if below_break_length(walk, &output, 0, base) {
                let base = if base.is_empty() {
                    String::new()
                } else {
                    format!(" {base}")
                };
                return format!("{}{base} {} {}", braces.0, output.join(", "), braces.1);
            }
            let indentation = " ".repeat(walk.indentation);
            let line = if base.is_empty() && braces.0.len() == 1 {
                " ".to_owned()
            } else {
                let base = if base.is_empty() {
                    String::new()
                } else {
                    format!(" {base}")
                };
                format!("{base}\n{indentation}  ")
            };
            format!(
                "{}{line}{} {}",
                braces.0,
                output.join(&format!(",\n{indentation}  ")),
                braces.1
            )
        }
    }
}

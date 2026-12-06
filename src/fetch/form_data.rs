//! `FormData`: its entries, the WebIDL overloads of `append` and `set`, its live iterator, and
//! the `multipart/form-data` it is sent as and read back from.

use boa_engine::heap::{HeapObj, HeapVal};
use boa_engine::property::PropertyDescriptor;
use boa_engine::{
    Context, JsData, JsObject, JsResult, JsSymbol, JsValue, js_string,
    native_function::NativeFunctionPointer,
};
use boa_heap::Trace;

use super::{classes, is_blob, is_instance_of_global};
use crate::native::{arg, arg_text, array, get, js_text, object, text_of, type_error};
use crate::streams::{prototype_for, u8array};

#[derive(Trace)]
struct Entry {
    #[boa_heap(ignore)]
    name: String,
    value: HeapVal,
}
#[derive(Trace, JsData)]
pub(super) struct FormData {
    entries: Vec<Entry>,
}

fn form_of(value: &JsValue) -> JsResult<JsObject> {
    value
        .as_object()
        .filter(|o| o.is::<FormData>())
        .ok_or_else(|| type_error("not a FormData"))
}

pub(super) fn construct_form_data(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    // A form element to read the fields of is the DOM's, which the host owns: a host with a DOM
    // reads it and calls this with none. Anything else given is no `HTMLFormElement`.
    if !arg(args, 0).is_undefined() {
        return Err(type_error(
            "Failed to construct 'FormData': parameter 1 is not of type 'HTMLFormElement'.",
        ));
    }
    let proto = classes(context)?.form_data_proto.to_js_object();
    let proto = prototype_for(this, "FormData", proto, context)?;
    let data = FormData {
        entries: Vec::new(),
    };
    Ok(JsObject::from_proto_and_data_in(Some(proto), data, context.heap_mut()).into())
}

/// What `append` or `set` (`what`) was given as an entry's value, by WebIDL's overloads: with a
/// third argument the value must be a `Blob`; with two, a `Blob` is one and anything else is a
/// string.
fn entry_of(args: &[JsValue], what: &str, context: &mut Context) -> JsResult<(String, JsValue)> {
    if args.len() < 2 {
        return Err(type_error(format!(
            "Failed to execute '{what}' on 'FormData': 2 arguments required, but only {} present.",
            args.len()
        )));
    }
    let blob = is_blob(&args[1], context);
    if args.len() > 2 && !blob {
        return Err(type_error(format!(
            "Failed to execute '{what}' on 'FormData': parameter 2 is not of type 'Blob'."
        )));
    }
    let name = arg_text(args, 0, context)?;
    let value = if blob {
        entry_value(&args[1], &arg(args, 2), context)?
    } else {
        js_text(&text_of(&args[1], context)?)
    };
    Ok((name, value))
}

/// What an entry holds of a blob: a `File`, named by `filename`, its own name, or `blob`.
fn entry_value(value: &JsValue, filename: &JsValue, context: &mut Context) -> JsResult<JsValue> {
    let is_file = is_instance_of_global(value, "File", context)?;
    if is_file && filename.is_undefined() {
        return Ok(value.clone());
    }
    let name = if !filename.is_undefined() {
        text_of(filename, context)?
    } else if is_file {
        text_of(&get(value, "name", context)?, context)?
    } else {
        "blob".to_owned()
    };
    let options = object(context);
    options.set(
        js_string!("type"),
        get(value, "type", context)?,
        false,
        context,
    )?;
    if is_file {
        options.set(
            js_string!("lastModified"),
            get(value, "lastModified", context)?,
            false,
            context,
        )?;
    }
    let parts = array(context, vec![value.clone()]);
    Ok(
        crate::native::construct_global(context, "File", &[parts, js_text(&name), options.into()])?
            .into(),
    )
}

fn form_entries(form: &JsObject) -> Vec<(String, JsValue)> {
    form.downcast_ref::<FormData>()
        .map(|f| {
            f.entries
                .iter()
                .map(|e| (e.name.clone(), e.value.to_js_value()))
                .collect()
        })
        .unwrap_or_default()
}

/// An iterator over a `FormData` (WebIDL's pair iterator): `kind` 0 for its names, 1 for its
/// values, 2 for both. It reads the entries as they are at each `next()`, so one removed or
/// added while iterating counts.
#[derive(Trace, JsData)]
struct Iterating {
    form: HeapObj,
    #[boa_heap(ignore)]
    kind: u8,
    #[boa_heap(ignore)]
    index: usize,
}

pub(super) fn iterator(this: &JsValue, context: &mut Context, kind: u8) -> JsResult<JsValue> {
    let form = form_of(this)?;
    let proto = classes(context)?.form_data_iterator.to_js_object();
    let data = Iterating {
        form: HeapObj::from(form),
        kind,
        index: 0,
    };
    Ok(JsObject::from_proto_and_data_in(Some(proto), data, context.heap_mut()).into())
}

/// `%FormDataIteratorPrototype%`: `next()` and its tag, over `%IteratorPrototype%`.
pub(super) fn iterator_prototype(context: &mut Context) -> JsResult<JsObject> {
    let prototype = object(context);
    // `%IteratorPrototype%`, which `%ArrayIteratorPrototype%` is made on.
    let array_iterator = context.intrinsics().objects().iterator_prototypes().array();
    prototype.set_prototype_in(array_iterator.prototype(), context.heap_mut());
    crate::native::methods(context, &prototype, &[("next", 0, next)])?;
    prototype.define_property_or_throw(
        JsSymbol::to_string_tag(),
        PropertyDescriptor::builder()
            .value(js_text("FormData Iterator"))
            .writable(false)
            .enumerable(false)
            .configurable(true),
        context,
    )?;
    Ok(prototype)
}

fn next(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let iterating = this
        .as_object()
        .filter(|o| o.is::<Iterating>())
        .ok_or_else(|| type_error("next() called on an object that is not a FormData Iterator"))?;
    let (form, kind, index) = {
        let it = iterating.downcast_ref::<Iterating>().expect("an iterator");
        (it.form.to_js_object(), it.kind, it.index)
    };
    let result = object(context);
    match form_entries(&form).into_iter().nth(index) {
        Some((name, value)) => {
            iterating
                .downcast_mut::<Iterating>()
                .expect("an iterator")
                .index += 1;
            let value = match kind {
                0 => js_text(&name),
                1 => value,
                _ => array(context, vec![js_text(&name), value]),
            };
            result.set(js_string!("value"), value, false, context)?;
            result.set(js_string!("done"), false, false, context)?;
        }
        None => {
            result.set(js_string!("value"), JsValue::undefined(), false, context)?;
            result.set(js_string!("done"), true, false, context)?;
        }
    }
    Ok(result.into())
}

pub(super) const FORM_DATA_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("append", 2, |this, args, cx| {
        let form = form_of(this)?;
        let (name, value) = entry_of(args, "append", cx)?;
        let value = HeapVal::from(value);
        form.downcast_mut::<FormData>()
            .expect("a FormData")
            .entries
            .push(Entry { name, value });
        Ok(JsValue::undefined())
    }),
    ("set", 2, |this, args, cx| {
        let form = form_of(this)?;
        let (name, value) = entry_of(args, "set", cx)?;
        let value = HeapVal::from(value);
        let mut f = form.downcast_mut::<FormData>().expect("a FormData");
        match f.entries.iter().position(|e| e.name == name) {
            Some(at) => {
                f.entries[at].value = value;
                let mut index = 0;
                f.entries.retain(|e| {
                    let keep = index <= at || e.name != name;
                    index += 1;
                    keep
                });
            }
            None => f.entries.push(Entry { name, value }),
        }
        Ok(JsValue::undefined())
    }),
    ("get", 1, |this, args, cx| {
        let form = form_of(this)?;
        let name = arg_text(args, 0, cx)?;
        Ok(form_entries(&form)
            .into_iter()
            .find(|(n, _)| *n == name)
            .map_or(JsValue::null(), |(_, v)| v))
    }),
    ("getAll", 1, |this, args, cx| {
        let form = form_of(this)?;
        let name = arg_text(args, 0, cx)?;
        let all: Vec<JsValue> = form_entries(&form)
            .into_iter()
            .filter(|(n, _)| *n == name)
            .map(|(_, v)| v)
            .collect();
        Ok(array(cx, all))
    }),
    ("has", 1, |this, args, cx| {
        let form = form_of(this)?;
        let name = arg_text(args, 0, cx)?;
        Ok(form_entries(&form).iter().any(|(n, _)| *n == name).into())
    }),
    ("delete", 1, |this, args, cx| {
        let form = form_of(this)?;
        let name = arg_text(args, 0, cx)?;
        form.downcast_mut::<FormData>()
            .expect("a FormData")
            .entries
            .retain(|e| e.name != name);
        Ok(JsValue::undefined())
    }),
    ("forEach", 2, |this, args, cx| {
        let form = form_of(this)?;
        let (callback, this_arg) = (arg(args, 0), arg(args, 1));
        for (name, value) in form_entries(&form) {
            crate::call(
                cx,
                &callback,
                &this_arg,
                &[value, js_text(&name), form.clone().into()],
            )?;
        }
        Ok(JsValue::undefined())
    }),
    ("keys", 0, |this, _, cx| iterator(this, cx, 0)),
    ("values", 0, |this, _, cx| iterator(this, cx, 1)),
    ("entries", 0, |this, _, cx| iterator(this, cx, 2)),
];

/// A name or file name in a part's `Content-Disposition`, escaped as browsers escape it.
fn escape_disposition(text: &str) -> String {
    text.replace('"', "%22")
        .replace('\r', "%0D")
        .replace('\n', "%0A")
}

/// The form as `multipart/form-data`: its bytes, and the boundary between its parts.
pub(super) fn multipart(form: &JsObject, context: &mut Context) -> JsResult<(Vec<u8>, String)> {
    let mut random = [0u8; 12];
    let _ = getrandom::fill(&mut random);
    let boundary = format!(
        "----RuntimeFormBoundary{}",
        random
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    let mut out = Vec::new();
    for (name, value) in form_entries(form) {
        out.extend(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{}\"",
                escape_disposition(&name)
            )
            .into_bytes(),
        );
        if is_blob(&value, context) {
            let filename = text_of(&get(&value, "name", context)?, context)?;
            let kind = text_of(&get(&value, "type", context)?, context)?;
            let kind = if kind.is_empty() {
                "application/octet-stream".to_owned()
            } else {
                kind
            };
            out.extend(
                format!(
                    "; filename=\"{}\"\r\nContent-Type: {kind}\r\n\r\n",
                    escape_disposition(&filename)
                )
                .into_bytes(),
            );
            out.extend(crate::web::blob_bytes(&value, context)?);
        } else {
            out.extend(b"\r\n\r\n");
            let text = text_of(&value, context)?;
            out.extend(
                text.replace("\r\n", "\n")
                    .replace('\r', "\n")
                    .replace('\n', "\r\n")
                    .into_bytes(),
            );
        }
        out.extend(b"\r\n");
    }
    out.extend(format!("--{boundary}--\r\n").into_bytes());
    Ok((out, boundary))
}

fn find(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    (from..=haystack.len() - needle.len()).find(|&at| &haystack[at..at + needle.len()] == needle)
}

/// A parameter of a header value: `boundary` of `multipart/form-data; boundary=x`.
fn parameter(header: &str, key: &str) -> Option<String> {
    header.split(';').skip(1).find_map(|part| {
        let (k, v) = part.split_once('=')?;
        (k.trim().eq_ignore_ascii_case(key)).then(|| v.trim().trim_matches('"').to_owned())
    })
}

/// `formData()`: a body read back as a `FormData`, from `multipart/form-data` or a urlencoded
/// body.
pub(super) fn parse_form(kind: &str, bytes: &[u8], context: &mut Context) -> JsResult<JsObject> {
    let proto = classes(context)?.form_data_proto.to_js_object();
    let mut entries = Vec::new();
    let essence = kind
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if essence == "application/x-www-form-urlencoded" {
        for (name, value) in form_urlencoded::parse(bytes) {
            entries.push(Entry {
                name: name.into_owned(),
                value: HeapVal::from(js_text(&value)),
            });
        }
    } else if essence == "multipart/form-data" {
        let boundary = parameter(kind, "boundary")
            .ok_or_else(|| type_error("formData: the multipart body names no boundary"))?;
        let delimiter = format!("--{boundary}").into_bytes();
        let mut at = find(bytes, &delimiter, 0)
            .ok_or_else(|| type_error("formData: the multipart body is malformed"))?;
        loop {
            at += delimiter.len();
            if bytes[at..].starts_with(b"--") {
                break;
            }
            let start = at
                + if bytes[at..].starts_with(b"\r\n") {
                    2
                } else {
                    0
                };
            let Some(end) = find(bytes, &delimiter, start) else {
                break;
            };
            let part = &bytes[start..end];
            let part = part.strip_suffix(b"\r\n").unwrap_or(part);
            let split = find(part, b"\r\n\r\n", 0)
                .ok_or_else(|| type_error("formData: a multipart part is malformed"))?;
            let head = String::from_utf8_lossy(&part[..split]).into_owned();
            let body = &part[split + 4..];
            let mut name = None;
            let mut filename = None;
            let mut content_type = String::new();
            for line in head.split("\r\n") {
                let Some((key, value)) = line.split_once(':') else {
                    continue;
                };
                if key.trim().eq_ignore_ascii_case("content-disposition") {
                    let value = format!("x;{}", value.split_once(';').map_or("", |(_, rest)| rest));
                    name = parameter(&value, "name");
                    filename = parameter(&value, "filename");
                } else if key.trim().eq_ignore_ascii_case("content-type") {
                    content_type = value.trim().to_owned();
                }
            }
            let Some(name) = name else {
                at = end;
                continue;
            };
            let value = match filename {
                Some(filename) => {
                    let options = object(context);
                    options.set(js_string!("type"), js_text(&content_type), false, context)?;
                    let data = u8array(body.to_vec(), context)?;
                    let parts = array(context, vec![data]);
                    crate::native::construct_global(
                        context,
                        "File",
                        &[parts, js_text(&filename), options.into()],
                    )?
                    .into()
                }
                None => js_text(&String::from_utf8_lossy(body)),
            };
            entries.push(Entry {
                name,
                value: HeapVal::from(value),
            });
            at = end;
        }
    } else {
        return Err(type_error(format!(
            "formData: cannot read a body of type '{kind}'"
        )));
    }
    let data = FormData { entries };
    Ok(JsObject::from_proto_and_data_in(
        Some(proto),
        data,
        context.heap_mut(),
    ))
}

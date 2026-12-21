//! `FileReader` (File API § 6): a `Blob`'s bytes read as an `ArrayBuffer`, a binary string,
//! text or a `data:` URL. The bytes are had at once; what the reader tells of them comes later,
//! in a task, as Chromium tells it: `loadstart`, `progress`, then `load` and `loadend`.
//! `abort()` and a read that ends the one under way are heard by the tasks that were queued
//! before them: those find their read is no longer the reader's own, and say nothing.

use boa_engine::heap::{HeapObj, HeapRefCell, HeapVal};
use boa_engine::object::builtins::{AlignedVec, JsArrayBuffer};
use boa_engine::{Context, JsData, JsObject, JsResult, JsValue, js_string};
use boa_heap::Trace;
use encoding_rs::{Encoding, UTF_8};
use verve::native::{self, arg, closure, js_text, text_of, type_error};

use super::{Accessor, Method, WebIdlClass, dom_error, webidl_class};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ready {
    Empty,
    Loading,
    Done,
}

/// What a read makes of the bytes.
#[derive(Clone, Copy)]
enum Format {
    ArrayBuffer,
    BinaryString,
    Text,
    DataUrl,
}

#[derive(Trace)]
struct Reader {
    #[boa_heap(ignore)]
    state: Ready,
    result: HeapVal,
    error: HeapVal,
    /// Moves on whenever a read starts or is aborted: the tasks of an older read are not heard.
    #[boa_heap(ignore)]
    generation: u32,
}

#[derive(Trace, JsData)]
struct ReaderData(HeapRefCell<Reader>);

fn data_of(this: &JsValue, cx: &mut Context) -> JsResult<JsObject> {
    native::get(this, "__reader", cx)?
        .as_object()
        .filter(|o| o.is::<ReaderData>())
        .ok_or_else(|| type_error("Illegal invocation"))
}

fn with<R>(data: &JsObject, f: impl FnOnce(&mut Reader) -> R) -> R {
    // `downcast_mut` triggers the generational write barrier for `HeapVal` fields inside `Reader`.
    let data = data.downcast_mut::<ReaderData>().expect("a FileReader");
    f(&mut data.0.borrow_mut())
}

fn construct(new_target: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    if new_target.is_undefined() {
        return Err(type_error(
            "Failed to construct 'FileReader': Please use the 'new' operator, this DOM object constructor cannot be called as a function.",
        ));
    }
    let target = crate::state::class_of(cx, "EventTarget").expect("made").0;
    let object = target.construct(&[], new_target.as_object().as_ref(), cx)?;
    let reader = Reader {
        state: Ready::Empty,
        result: HeapVal::null(),
        error: HeapVal::null(),
        generation: 0,
    };
    let data =
        JsObject::from_proto_and_data_in(None, ReaderData(HeapRefCell::new(reader)), cx.heap_mut());
    native::hidden(&object, js_string!("__reader"), data, cx)?;
    Ok(object.into())
}

/// The bytes as `format` makes them: the read's result. `kind` is the blob's type, `label` the
/// encoding `readAsText` was given.
fn package(
    format: Format,
    bytes: &[u8],
    kind: &str,
    label: Option<&str>,
    cx: &mut Context,
) -> JsResult<JsValue> {
    Ok(match format {
        Format::ArrayBuffer => {
            let block = AlignedVec::from_iter(64, bytes.iter().copied());
            JsArrayBuffer::from_byte_block(block, cx)?.into()
        }
        Format::BinaryString => {
            let text: String = bytes.iter().map(|&b| char::from(b)).collect();
            js_text(&text)
        }
        Format::Text => {
            // The encoding given, else the type's `charset`, else UTF-8; a byte order mark
            // overrides each.
            let charset = || {
                kind.split(';').skip(1).find_map(|param| {
                    let (name, value) = param.split_once('=')?;
                    name.trim()
                        .eq_ignore_ascii_case("charset")
                        .then(|| value.trim().trim_matches('"'))
                })
            };
            let encoding = label
                .and_then(|label| Encoding::for_label(label.as_bytes()))
                .or_else(|| charset().and_then(|c| Encoding::for_label(c.as_bytes())))
                .unwrap_or(UTF_8);
            js_text(&encoding.decode(bytes).0)
        }
        Format::DataUrl => {
            // Chromium's: a blob of no type is `application/octet-stream`.
            let kind = if kind.is_empty() {
                "application/octet-stream"
            } else {
                kind
            };
            let encoded = verve::encoding::base64(bytes, false);
            js_text(&format!("data:{kind};base64,{encoded}"))
        }
    })
}

/// Fires the `ProgressEvent` `kind` at the reader: `loaded` bytes of `total`.
fn progress(
    reader: &JsValue,
    kind: &str,
    loaded: u64,
    total: u64,
    cx: &mut Context,
) -> JsResult<()> {
    let init = [
        ("bubbles", false.into()),
        ("cancelable", false.into()),
        ("composed", false.into()),
        ("lengthComputable", true.into()),
        ("loaded", (loaded as f64).into()),
        ("total", (total as f64).into()),
    ];
    super::events::fire(cx, reader, "ProgressEvent", kind, &init)?;
    Ok(())
}

/// The File API's read operation, for `what` (the method's name).
fn read(
    this: &JsValue,
    args: &[JsValue],
    format: Format,
    what: &str,
    cx: &mut Context,
) -> JsResult<JsValue> {
    let data = data_of(this, cx)?;
    if args.is_empty() {
        return Err(type_error(format!(
            "Failed to execute '{what}' on 'FileReader': 1 argument required, but only 0 present."
        )));
    }
    let blob = arg(args, 0);
    if !verve::blob::is_blob(&blob, cx) {
        return Err(type_error(format!(
            "Failed to execute '{what}' on 'FileReader': parameter 1 is not of type 'Blob'."
        )));
    }
    let label = match (format, args.get(1)) {
        (Format::Text, Some(label)) if !label.is_undefined() => Some(text_of(label, cx)?),
        _ => None,
    };
    if with(&data, |r| r.state == Ready::Loading) {
        return Err(dom_error(
            cx,
            &format!(
                "Failed to execute '{what}' on 'FileReader': The object is already busy reading Blobs."
            ),
            "InvalidStateError",
        ));
    }
    let bytes = verve::blob::blob_bytes(&blob, cx)?;
    let kind = text_of(&native::get(&blob, "type", cx)?, cx)?;
    let made = package(format, &bytes, &kind, label.as_deref(), cx)?;
    let generation = with(&data, |r| {
        r.state = Ready::Loading;
        r.result = HeapVal::null();
        r.error = HeapVal::null();
        r.generation = r.generation.wrapping_add(1);
        r.generation
    });
    let Some(object) = this.as_object() else {
        return Ok(JsValue::undefined());
    };
    let captures = (
        HeapObj::from_js_object(object),
        generation,
        HeapVal::from(made),
        bytes.len() as u64,
    );
    let callback = closure(cx, "", 0, on_read, captures);
    verve::set_timeout(cx, callback.into(), 0., false, Vec::new());
    Ok(JsValue::undefined())
}

/// The read's task: what the reader tells of it, unless it was aborted (or another read began)
/// meanwhile.
fn on_read(
    _: &JsValue,
    _: &[JsValue],
    captures: &(HeapObj, u32, HeapVal, u64),
    cx: &mut Context,
) -> JsResult<JsValue> {
    let (object, generation, made, total) = captures;
    let reader: JsValue = object.to_js_object().into();
    let data = data_of(&reader, cx)?;
    let live = |data: &JsObject| with(data, |r| r.generation == *generation);
    for kind in ["loadstart", "progress"] {
        if !live(&data) {
            return Ok(JsValue::undefined());
        }
        let loaded = if kind == "progress" { *total } else { 0 };
        progress(&reader, kind, loaded, *total, cx)?;
    }
    if !live(&data) {
        return Ok(JsValue::undefined());
    }
    with(&data, |r| {
        r.state = Ready::Done;
        r.result = made.clone();
    });
    progress(&reader, "load", *total, *total, cx)?;
    // A `load` listener that read again has a read under way, whose own `loadend` comes.
    if with(&data, |r| r.state != Ready::Loading) {
        progress(&reader, "loadend", *total, *total, cx)?;
    }
    Ok(JsValue::undefined())
}

fn abort(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let data = data_of(this, cx)?;
    let loading = with(&data, |r| {
        let loading = r.state == Ready::Loading;
        if loading {
            r.state = Ready::Done;
            r.generation = r.generation.wrapping_add(1);
        }
        r.result = HeapVal::null();
        loading
    });
    if !loading {
        return Ok(JsValue::undefined());
    }
    progress(this, "abort", 0, 0, cx)?;
    if with(&data, |r| r.state != Ready::Loading) {
        progress(this, "loadend", 0, 0, cx)?;
    }
    Ok(JsValue::undefined())
}

const METHODS: &[Method] = &[
    ("readAsArrayBuffer", 1, |this, args, cx| {
        read(this, args, Format::ArrayBuffer, "readAsArrayBuffer", cx)
    }),
    ("readAsBinaryString", 1, |this, args, cx| {
        read(this, args, Format::BinaryString, "readAsBinaryString", cx)
    }),
    ("readAsText", 1, |this, args, cx| {
        read(this, args, Format::Text, "readAsText", cx)
    }),
    ("readAsDataURL", 1, |this, args, cx| {
        read(this, args, Format::DataUrl, "readAsDataURL", cx)
    }),
    ("abort", 0, abort),
];

const ACCESSORS: &[Accessor] = &[
    (
        "readyState",
        Some(|this, _, cx| {
            let data = data_of(this, cx)?;
            Ok(with(&data, |r| match r.state {
                Ready::Empty => 0,
                Ready::Loading => 1,
                Ready::Done => 2,
            })
            .into())
        }),
        None,
    ),
    (
        "result",
        Some(|this, _, cx| {
            let data = data_of(this, cx)?;
            Ok(with(&data, |r| r.result.to_js_value()))
        }),
        None,
    ),
    (
        "error",
        Some(|this, _, cx| {
            let data = data_of(this, cx)?;
            Ok(with(&data, |r| r.error.to_js_value()))
        }),
        None,
    ),
];

pub fn install(context: &mut Context) -> JsResult<()> {
    let (constructor, prototype) = webidl_class(
        context,
        WebIdlClass {
            name: "FileReader",
            length: 0,
            construct,
            parent: Some("EventTarget"),
            methods: METHODS,
            accessors: ACCESSORS,
            statics: &[],
            global: true,
        },
    )?;
    verve::dom_events::handler_accessors(
        context,
        &prototype,
        &["loadstart", "progress", "load", "abort", "error", "loadend"],
    )?;
    for (name, value) in [("EMPTY", 0), ("LOADING", 1), ("DONE", 2)] {
        // WebIDL constants: read-only, enumerable, not configurable.
        for holder in [&constructor, &prototype] {
            holder.define_property_or_throw(
                boa_engine::JsString::from(name),
                boa_engine::property::PropertyDescriptor::builder()
                    .value(value)
                    .writable(false)
                    .enumerable(true)
                    .configurable(false),
                context,
            )?;
        }
    }
    Ok(())
}

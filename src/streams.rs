//! The WHATWG Streams standard: `ReadableStream`, `WritableStream` and `TransformStream`, their
//! readers, writers and controllers, the two queuing strategies, and `TextEncoderStream` and
//! `TextDecoderStream` — what bundled npm code reaches for when it streams bytes the web's way
//! (zip.js's codecs are `TransformStream`s, the AI SDKs read responses with `getReader()`,
//! `eventsource-parser` pipes through a `TransformStream`).
//!
//! Each stream keeps its state in Rust, on the object JavaScript holds: a `ReadableStream` is an
//! object made with a [`readable::Readable`] inside it, so a subclass (`class Lines extends
//! TransformStream`) is one too — `super()` hands the subclass's `new.target` to the native
//! constructor, which makes the object on its prototype. The algorithms are the standard's,
//! simplified where nothing observable changes: queues, backpressure by `highWaterMark` and
//! `size()`, `pull` called while the queue wants more, `pipeTo` and `tee` built on the same
//! readers and writers a script would use. Byte streams (`type: "bytes"`) queue their chunks as
//! bytes, and a BYOB reader's `read(view)` fills the view from them; a controller's
//! `byobRequest` is always `null`, which sources written for both kinds read as "enqueue".
//!
//! Every class is made the first time any of them is read from the global object, and kept for
//! the realm.

mod infra;
mod pipe;
mod readable;
mod readers;
mod transform;
mod writable;

use boa_engine::{Context, JsResult, JsString, JsValue};

use crate::native::object;

use infra::classes;
pub(crate) use infra::{
    error_value, pending, prototype_for, reject, resolve, rethrow, symbol_method, type_error_value,
    u8array, web_class, when,
};
pub(crate) use readable::{
    cancel_stream, errored_reason, is_disturbed, is_locked, is_readable, new_readable,
    readable_of_chunks, source_close, source_desired_size, source_enqueue, source_error,
};
pub(crate) use readers::{acquire_reader, read, release_reader, tee_with_clone};
#[cfg(feature = "compression-streams")]
pub(crate) use transform::{native_transform, pair_class, pair_instance, transform_enqueue};
#[cfg(feature = "native-http")]
pub(crate) use writable::{is_writable, new_writable};

// ─── Installing them ────────────────────────────────────────────────────────────────────────

macro_rules! global_class {
    ($name:expr, $field:ident) => {
        ($name, |cx| Ok(classes(cx)?.$field.to_js_object().into()))
    };
}

/// The globals, each made (with the rest) the first time one is read.
const GLOBALS: &[(&str, crate::native::GlobalMaker)] = &[
    global_class!("ReadableStream", readable),
    global_class!("ReadableStreamDefaultReader", default_reader),
    global_class!("ReadableStreamBYOBReader", byob_reader),
    global_class!("ReadableStreamDefaultController", default_controller),
    global_class!("ReadableByteStreamController", byte_controller),
    global_class!("WritableStream", writable),
    global_class!("WritableStreamDefaultWriter", writer),
    global_class!("WritableStreamDefaultController", writable_controller),
    global_class!("TransformStream", transform),
    global_class!("TransformStreamDefaultController", transform_controller),
    global_class!("CountQueuingStrategy", count_strategy),
    global_class!("ByteLengthQueuingStrategy", byte_strategy),
    global_class!("TextEncoderStream", text_encoder_stream),
    global_class!("TextDecoderStream", text_decoder_stream),
];

pub fn install(context: &mut Context) -> JsResult<()> {
    for (name, make) in GLOBALS {
        crate::native::lazy_global(context, name, *make)?;
    }
    Ok(())
}

/// `require('stream/web')`: the classes, as the globals are now — with `CompressionStream` and
/// `DecompressionStream` when the realm has them.
pub(crate) fn module(context: &mut Context, _: &str) -> JsResult<JsValue> {
    let module = object(context);
    let names = GLOBALS
        .iter()
        .map(|(name, _)| *name)
        .chain(["CompressionStream", "DecompressionStream"]);
    for name in names {
        let value = crate::native::global(context, name)?;
        if !value.is_undefined() {
            module.set(JsString::from(name), value, false, context)?;
        }
    }
    Ok(module.into())
}

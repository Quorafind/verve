//! `TextDecoder` and the decoding `TextDecoderStream` shares with it (Encoding Standard §7):
//! every encoding the standard names, through `encoding_rs`, with streaming, `fatal` and
//! `ignoreBOM`.

use std::cell::RefCell;

use boa_engine::{
    Context, JsData, JsNativeError, JsObject, JsResult, JsString, JsValue, js_string,
    native_function::NativeFunctionPointer, property::PropertyDescriptor,
};
use boa_heap::Trace;
use encoding_rs::{CoderResult, Decoder, DecoderResult, Encoding};

use crate::native::{arg, function, text_of, type_error};

/// A decoder's state: its encoding and flags, and the `encoding_rs` decoder a `stream` call
/// leaves for the next one.
pub(crate) struct TextDecoding {
    encoding: &'static Encoding,
    fatal: bool,
    ignore_bom: bool,
    decoder: Option<Decoder>,
    /// The standard's "do not flush": the last call streamed, so the next one continues.
    do_not_flush: bool,
}

impl TextDecoding {
    /// The decoder `label` names, or `None` when it names no encoding or the replacement
    /// encoding (a `RangeError` for the caller).
    pub(crate) fn new(label: &str, fatal: bool, ignore_bom: bool) -> Option<Self> {
        let encoding = Encoding::for_label_no_replacement(label.as_bytes())?;
        Some(Self {
            encoding,
            fatal,
            ignore_bom,
            decoder: None,
            do_not_flush: false,
        })
    }

    /// The encoding's name as `TextDecoder.prototype.encoding` gives it: lowercase.
    pub(crate) fn name(&self) -> String {
        self.encoding.name().to_ascii_lowercase()
    }

    pub(crate) fn fatal(&self) -> bool {
        self.fatal
    }

    pub(crate) fn ignore_bom(&self) -> bool {
        self.ignore_bom
    }

    /// Zero-copy fast decode directly to [`JsString`]: handles non-streaming pure-ASCII UTF-8
    /// without instantiating an `encoding_rs::Decoder` or allocating an intermediate `String`.
    pub(crate) fn decode_js(&mut self, bytes: &[u8], stream: bool) -> Result<JsString, ()> {
        if !stream && !self.do_not_flush && std::ptr::eq(self.encoding, encoding_rs::UTF_8) {
            let slice = if !self.ignore_bom && bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
                &bytes[3..]
            } else {
                bytes
            };
            if slice.is_ascii() {
                self.decoder = None;
                // SAFETY: `copy_from_slice` initializes all `slice.len()` bytes of `dst`.
                return Ok(unsafe {
                    JsString::from_latin1_uninit_with(slice.len(), |dst| dst.copy_from_slice(slice))
                });
            }
        }
        let text = self.decode(bytes, stream)?;
        Ok(JsString::from(text.as_str()))
    }

    /// Decodes `bytes` after what earlier streaming calls left. With `stream`, a character split
    /// at the end waits for the next call; without it, the decoder ends and the next call starts
    /// afresh. `Err` is a fatal decoder's error (a `TypeError` for the caller).
    pub(crate) fn decode(&mut self, bytes: &[u8], stream: bool) -> Result<String, ()> {
        // 1. If this's do not flush is false, then set this's decoder to a new instance of this's
        //    encoding's decoder, this's I/O queue to empty, and this's BOM seen to false.
        if !self.do_not_flush || self.decoder.is_none() {
            self.decoder = Some(if self.ignore_bom {
                self.encoding.new_decoder_without_bom_handling()
            } else {
                // The BOM of UTF-8 and UTF-16 is dropped once, at the start, as the serialize
                // I/O queue steps do; other encodings have none.
                self.encoding.new_decoder_with_bom_removal()
            });
        }
        // 2. Set this's do not flush to options["stream"].
        self.do_not_flush = stream;
        let last = !stream;
        let decoder = self.decoder.as_mut().expect("made above");
        let mut out = String::new();
        let mut input = bytes;
        loop {
            let room = if self.fatal {
                decoder.max_utf8_buffer_length_without_replacement(input.len())
            } else {
                decoder.max_utf8_buffer_length(input.len())
            };
            out.reserve(room.unwrap_or(input.len().saturating_mul(3)).max(4));
            let read = if self.fatal {
                let (result, read) =
                    decoder.decode_to_string_without_replacement(input, &mut out, last);
                match result {
                    DecoderResult::InputEmpty => {
                        break;
                    }
                    DecoderResult::Malformed(_, _) => {
                        if last {
                            self.decoder = None;
                        }
                        return Err(());
                    }
                    DecoderResult::OutputFull => read,
                }
            } else {
                let (result, read, _) = decoder.decode_to_string(input, &mut out, last);
                if result == CoderResult::InputEmpty {
                    break;
                }
                read
            };
            input = &input[read..];
        }
        if last {
            self.decoder = None;
        }
        Ok(out)
    }
}

/// A `TextDecoder`'s state, or a `TextDecoderStream`'s.
#[derive(Trace, JsData)]
pub(crate) struct DecoderState(#[boa_heap(ignore)] pub(crate) RefCell<TextDecoding>);

/// The decoder `label` and `options` (`fatal`, `ignoreBOM`) describe, for `class`'s
/// constructor: a `RangeError` when the label names no encoding a decoder has.
pub(crate) fn decoding_from(
    class: &str,
    label: &JsValue,
    options: &JsValue,
    context: &mut Context,
) -> JsResult<TextDecoding> {
    let label = if label.is_undefined() {
        "utf-8".to_owned()
    } else {
        text_of(label, context)?
    };
    let flag = |name: &str, context: &mut Context| -> JsResult<bool> {
        match options.as_object() {
            Some(options) => Ok(options.get(JsString::from(name), context)?.to_boolean()),
            None if options.is_null_or_undefined() => Ok(false),
            None => Err(type_error(format!(
                "{class}: the options must be an object"
            ))),
        }
    };
    let fatal = flag("fatal", context)?;
    let ignore_bom = flag("ignoreBOM", context)?;
    TextDecoding::new(&label, fatal, ignore_bom).ok_or_else(|| {
        JsNativeError::range()
            .with_message(format!(
                "{class}: the encoding '{}' is not supported",
                label.trim()
            ))
            .into()
    })
}

/// `new TextDecoder(label, options)`: on `new_target`'s prototype.
pub(super) fn construct_decoder(
    new_target: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let decoding = decoding_from("TextDecoder", &arg(args, 0), &arg(args, 1), context)?;
    let prototype = match new_target.as_object() {
        Some(target) => target.get(js_string!("prototype"), context)?.as_object(),
        None => None,
    };
    let prototype =
        prototype.unwrap_or_else(|| context.intrinsics().constructors().object().prototype());
    let state = DecoderState(RefCell::new(decoding));
    Ok(crate::native::native_object(context, prototype, state).into())
}

/// Runs `f` on the decoder `this` is, or answers a `TypeError` naming `what`.
fn with_state<R>(
    this: &JsValue,
    what: &str,
    f: impl FnOnce(&mut TextDecoding) -> R,
) -> JsResult<R> {
    let object = this.as_object();
    let state = object
        .as_ref()
        .and_then(|object| object.downcast_ref::<DecoderState>())
        .ok_or_else(|| type_error(format!("TextDecoder.prototype.{what}: not a TextDecoder")))?;
    Ok(f(&mut state.0.borrow_mut()))
}

/// `TextDecoder.prototype`'s `decode` and its `encoding`, `fatal` and `ignoreBOM` getters.
pub(super) fn decoder_methods(context: &mut Context, prototype: &JsObject) -> JsResult<()> {
    let decode = function(context, "decode", 0, |this, args, cx| {
        if args.len() <= 1
            && let Some(first) = args.first()
            && !first.is_undefined()
            && let Some(res) = first
                .with_object(|obj| {
                    boa_engine::object::cell::cell_view_byte_slice_with(obj.cell_ptr(), |bytes| {
                        with_state(this, "decode", |state| state.decode_js(bytes, false))
                    })
                })
                .flatten()
        {
            let text = res?
                .map_err(|()| type_error("TextDecoder.decode: The encoded data was not valid."))?;
            return Ok(text.into());
        }
        let input = arg(args, 0);
        let options = arg(args, 1);
        let stream = match options.as_object() {
            Some(options) => options.get(js_string!("stream"), cx)?.to_boolean(),
            None if options.is_null_or_undefined() => false,
            None => {
                return Err(type_error(
                    "TextDecoder.decode: the options must be an object",
                ));
            }
        };
        let decoded = if input.is_undefined() {
            with_state(this, "decode", |state| state.decode_js(&[], stream))?
        } else {
            super::with_bytes_of(&input, cx, |bytes| {
                with_state(this, "decode", |state| state.decode_js(bytes, stream))
            })?
            .ok_or_else(|| {
                type_error("TextDecoder.decode: not an ArrayBuffer or a view of one")
            })??
        };
        let text = decoded
            .map_err(|()| type_error("TextDecoder.decode: The encoded data was not valid."))?;
        Ok(text.into())
    });
    prototype.set(js_string!("decode"), decode, false, context)?;
    let getters: [(&str, NativeFunctionPointer); 3] = [
        ("encoding", |this, _, _| {
            let name = with_state(this, "encoding", |state| state.name())?;
            Ok(JsString::from(name.as_str()).into())
        }),
        ("fatal", |this, _, _| {
            Ok(with_state(this, "fatal", |state| state.fatal())?.into())
        }),
        ("ignoreBOM", |this, _, _| {
            Ok(with_state(this, "ignoreBOM", |state| state.ignore_bom())?.into())
        }),
    ];
    // WebIDL attributes: enumerable accessors on the prototype.
    for (name, get) in getters {
        let getter = function(context, &format!("get {name}"), 0, get);
        prototype.define_property_or_throw(
            JsString::from(name),
            PropertyDescriptor::builder()
                .get(getter)
                .enumerable(true)
                .configurable(true),
            context,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;

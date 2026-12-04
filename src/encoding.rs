//! Bytes and text: `atob` and `btoa`, `TextEncoder` and `TextDecoder`, and Node's `Buffer` —
//! what a plugin bundles expect from a browser and from Electron's Node.
//!
//! A `Buffer` is a `Uint8Array`, as Node's is: its prototype is `Buffer.prototype`, which
//! inherits `Uint8Array.prototype`, so indexing, `length`, `subarray` and the rest are the
//! engine's own, and only what Node adds is here.
//!
//! Base64, percent-decoding and `data:` URLs are public (`verve::encoding`) so that no other
//! crate writes its own (docs/electron/style.md §1).

use boa_engine::{
    Context, JsNativeError, JsObject, JsResult, JsString, JsValue, NativeFunction, js_string,
    native_function::NativeFunctionPointer,
    object::builtins::{JsArrayBuffer, JsUint8Array},
    property::Attribute,
};

use crate::native::{arg, arg_text, constructor, function, text_of, type_error};

// ─── Base64 and the rest ────────────────────────────────────────────────────────────────────

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// `bytes` as lowercase hexadecimal: the digests and names that are written in hex.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Base64 as `btoa` and Node write it; `url` for the URL-safe alphabet without padding.
pub fn base64(data: &[u8], url: bool) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | (u32::from(*b) << (16 - i * 8)));
        for i in 0..4 {
            if i <= chunk.len() {
                let c = B64[((n >> (18 - i * 6)) & 63) as usize];
                out.push(match (url, c) {
                    (true, b'+') => '-',
                    (true, b'/') => '_',
                    _ => c as char,
                });
            } else if !url {
                out.push('=');
            }
        }
    }
    out
}

/// Base64 read forgivingly, as `atob` and Node read it: either alphabet, padding or none,
/// white space ignored. `None` for a character that is not base64.
pub fn unbase64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut buffer = 0u32;
    let mut bits = 0;
    for c in text.bytes() {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            b' ' | b'\n' | b'\r' | b'\t' | b'\x0c' => continue,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    Some(out)
}

/// The bytes of an `ArrayBuffer`, a typed array or a `DataView`.
pub fn bytes_of(value: &JsValue, context: &mut Context) -> JsResult<Option<Vec<u8>>> {
    let Some(object) = value.as_object() else {
        return Ok(None);
    };
    if let Ok(buffer) = JsArrayBuffer::from_object(object.clone()) {
        return Ok(Some(buffer.data().map(|d| d.to_vec()).unwrap_or_default()));
    }
    let buffer = object.get(js_string!("buffer"), context)?;
    let Some(buffer) = buffer.as_object() else {
        return Ok(None);
    };
    let Ok(buffer) = JsArrayBuffer::from_object(buffer.clone()) else {
        return Ok(None);
    };
    let offset = object
        .get(js_string!("byteOffset"), context)?
        .to_number(context)? as usize;
    let length = object
        .get(js_string!("byteLength"), context)?
        .to_number(context)? as usize;
    let Some(all) = buffer.data() else {
        return Ok(Some(Vec::new()));
    };
    let end = (offset + length).min(all.len());
    Ok(Some(all[offset.min(end)..end].to_vec()))
}

// ─── data: and percent-encoding ──────────────────────────────────────────────────────────────────────────────────

/// A `data:` address's type and bytes, by the standard's data: URL processor.
pub fn data_url(url: &url::Url) -> Result<(String, Vec<u8>), String> {
    data_url_with(url, |body| Ok(percent_decode(body)))
}

/// [`data_url`] where a malformed `%` escape is an error, as Verve's module loader takes it,
/// not kept as it is.
pub fn data_url_strict(url: &url::Url) -> Result<(String, Vec<u8>), String> {
    data_url_with(url, |body| {
        percent_decode_strict(body).map_err(str::to_owned)
    })
}

fn data_url_with(
    url: &url::Url,
    decode: fn(&str) -> Result<Vec<u8>, String>,
) -> Result<(String, Vec<u8>), String> {
    if url.scheme() != "data" {
        return Err("not a data: URL".to_owned());
    }
    let mut url = url.clone();
    url.set_fragment(None);
    let rest = &url.as_str()["data:".len()..];
    let (kind, body) = rest
        .split_once(',')
        .ok_or_else(|| "invalid data: URL".to_owned())?;
    let mut kind = kind
        .trim_matches([' ', '\t', '\n', '\r', '\x0c'])
        .to_owned();
    let mut bytes = decode(body)?;
    let lower = kind.to_ascii_lowercase();
    if let Some(head) = lower.strip_suffix("base64")
        && head.trim_end_matches(' ').ends_with(';')
    {
        let text: String = String::from_utf8_lossy(&bytes)
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        bytes = unbase64(&text).ok_or_else(|| "invalid base64 in data: URL".to_owned())?;
        let cut = head.trim_end_matches(' ').len() - 1;
        kind.truncate(cut);
    }
    if kind.starts_with(';') {
        kind.insert_str(0, "text/plain");
    }
    if kind.is_empty() || !kind.contains('/') {
        kind = "text/plain;charset=US-ASCII".into();
    }
    Ok((kind, bytes))
}

/// `%XX` escapes undone, byte for byte; a `%` that does not start one is kept as it is.
pub fn percent_decode(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let hex = |b: Option<&u8>| b.and_then(|b| (*b as char).to_digit(16));
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(high), Some(low)) = (hex(bytes.get(i + 1)), hex(bytes.get(i + 2)))
        {
            out.push((high * 16 + low) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

/// [`percent_decode`] where a `%` must start two hex digits (nothing else: not a sign), or the
/// text is refused, naming what is wrong.
pub fn percent_decode_strict(text: &str) -> Result<Vec<u8>, &'static str> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let escape = bytes.get(i + 1..i + 3).ok_or("Incomplete percent escape")?;
            let digit = |b: u8| (b as char).to_digit(16);
            match (digit(escape[0]), digit(escape[1])) {
                (Some(high), Some(low)) => out.push((high * 16 + low) as u8),
                _ => return Err("Invalid percent escape"),
            }
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Ok(out)
}

// ─── atob and btoa ──────────────────────────────────────────────────────────────────────────

fn atob(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let text = arg_text(args, 0, context)?;
    let bytes = unbase64(&text).ok_or_else(|| {
        JsNativeError::error()
            .with_message("atob: the string to be decoded is not correctly encoded")
    })?;
    // A "binary string": one character per byte.
    let out: String = bytes.iter().map(|b| char::from(*b)).collect();
    Ok(JsString::from(out.as_str()).into())
}

fn btoa(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let text = arg_text(args, 0, context)?;
    let mut bytes = Vec::with_capacity(text.len());
    for c in text.chars() {
        let code = c as u32;
        if code > 0xff {
            return Err(JsNativeError::error()
                .with_message("btoa: the string contains characters outside of the Latin1 range")
                .into());
        }
        bytes.push(code as u8);
    }
    Ok(JsString::from(base64(&bytes, false).as_str()).into())
}

// ─── TextEncoder and TextDecoder ────────────────────────────────────────────────────────────

fn uint8(context: &mut Context, bytes: Vec<u8>) -> JsResult<JsValue> {
    Ok(JsUint8Array::from_iter(bytes, context)?.into())
}

/// The object a constructor makes: on `new_target`'s prototype, so `TextDecoder.prototype.decode`
/// is the method an instance has, and a subclass's methods are found.
fn instance_of(new_target: &JsValue, context: &mut Context) -> JsResult<JsObject> {
    let proto = context.intrinsics().constructors().object().prototype();
    let object = JsObject::with_object_proto_in(proto, context.heap_mut());
    if let Some(target) = new_target.as_object()
        && let Some(prototype) = target.get(js_string!("prototype"), context)?.as_object()
    {
        object.set_prototype_in(Some(prototype), context.heap_mut());
    }
    Ok(object)
}

fn construct_encoder(
    new_target: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let encoder = instance_of(new_target, context)?;
    encoder.set(js_string!("encoding"), js_string!("utf-8"), false, context)?;
    Ok(encoder.into())
}

fn encoder_methods(context: &mut Context, prototype: &JsObject) -> JsResult<()> {
    let encoder = prototype;
    let encode = function(context, "encode", 1, |_, args, cx| {
        let input = arg(args, 0);
        let text = if input.is_undefined() {
            String::new()
        } else {
            input.to_string(cx)?.to_std_string_lossy()
        };
        uint8(cx, text.into_bytes())
    });
    encoder.set(js_string!("encode"), encode, false, context)?;
    let encode_into = function(context, "encodeInto", 2, |_, args, cx| {
        let text = arg(args, 0).to_string(cx)?.to_std_string_lossy();
        let target = arg(args, 1);
        let target = target
            .as_object()
            .and_then(|o| JsUint8Array::from_object(o.clone()).ok())
            .ok_or_else(|| type_error("encodeInto: the destination is not a Uint8Array"))?;
        let room = target.length(cx)?;
        let mut written = 0usize;
        let mut read = 0usize;
        for c in text.chars() {
            let mut piece = [0u8; 4];
            let piece = c.encode_utf8(&mut piece).as_bytes();
            if written + piece.len() > room {
                break;
            }
            for byte in piece {
                target.set(written, *byte, true, cx)?;
                written += 1;
            }
            read += c.len_utf16();
        }
        let proto = cx.intrinsics().constructors().object().prototype();
        let out = JsObject::with_object_proto_in(proto, cx.heap_mut());
        out.set(js_string!("read"), read, false, cx)?;
        out.set(js_string!("written"), written, false, cx)?;
        Ok(out.into())
    });
    encoder.set(js_string!("encodeInto"), encode_into, false, context)?;
    Ok(())
}

fn construct_decoder(
    new_target: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let label = match arg(args, 0) {
        value if value.is_undefined() => "utf-8".to_owned(),
        value => text_of(&value, context)?.trim().to_ascii_lowercase(),
    };
    let encoding = match label.as_str() {
        "utf-8" | "utf8" | "unicode-1-1-utf-8" => "utf-8",
        "utf-16le" | "utf-16" => "utf-16le",
        "latin1" | "iso-8859-1" | "windows-1252" | "ascii" | "us-ascii" => "windows-1252",
        other => {
            return Err(JsNativeError::range()
                .with_message(format!(
                    "TextDecoder: the encoding '{other}' is not supported"
                ))
                .into());
        }
    };
    let options = arg(args, 1);
    let fatal = match options.as_object() {
        Some(o) => o.get(js_string!("fatal"), context)?.to_boolean(),
        None => false,
    };
    let ignore_bom = match options.as_object() {
        Some(o) => o.get(js_string!("ignoreBOM"), context)?.to_boolean(),
        None => false,
    };
    let decoder = instance_of(new_target, context)?;
    decoder.set(
        js_string!("encoding"),
        JsString::from(encoding),
        false,
        context,
    )?;
    decoder.set(js_string!("fatal"), fatal, false, context)?;
    decoder.set(js_string!("ignoreBOM"), ignore_bom, false, context)?;
    Ok(decoder.into())
}

fn decoder_methods(context: &mut Context, prototype: &JsObject) -> JsResult<()> {
    let decoder = prototype;
    let decode_fn = function(context, "decode", 1, |this, args, cx| {
        let input = arg(args, 0);
        let bytes = if input.is_undefined() {
            Vec::new()
        } else {
            bytes_of(&input, cx)?.ok_or_else(|| {
                type_error("TextDecoder.decode: not an ArrayBuffer or a view of one")
            })?
        };
        let field = |name: &str, cx: &mut Context| -> JsResult<JsValue> {
            match this.as_object() {
                Some(o) => o.get(JsString::from(name), cx),
                None => Ok(JsValue::undefined()),
            }
        };
        let encoding = text_of(&field("encoding", cx)?, cx)?;
        let fatal = field("fatal", cx)?.to_boolean();
        let ignore_bom = field("ignoreBOM", cx)?.to_boolean();
        let text = match encoding.as_str() {
            "utf-16le" => {
                let mut units: Vec<u16> = bytes
                    .chunks_exact(2)
                    .map(|p| u16::from_le_bytes([p[0], p[1]]))
                    .collect();
                if !ignore_bom && units.first() == Some(&0xfeff) {
                    units.remove(0);
                }
                String::from_utf16_lossy(&units)
            }
            "windows-1252" => bytes.iter().map(|b| char::from(*b)).collect(),
            _ => {
                let body = if !ignore_bom && bytes.starts_with(&[0xef, 0xbb, 0xbf]) {
                    &bytes[3..]
                } else {
                    &bytes[..]
                };
                if fatal {
                    std::str::from_utf8(body)
                        .map_err(|_| type_error("TextDecoder: the data is not valid utf-8"))?
                        .to_owned()
                } else {
                    String::from_utf8_lossy(body).into_owned()
                }
            }
        };
        Ok(JsString::from(text.as_str()).into())
    });
    decoder.set(js_string!("decode"), decode_fn, false, context)?;
    Ok(())
}

/// Gives `constructor` a prototype of its own, with `methods` on it.
fn with_prototype(
    context: &mut Context,
    constructor: &JsObject,
    methods: fn(&mut Context, &JsObject) -> JsResult<()>,
) -> JsResult<()> {
    let proto = context.intrinsics().constructors().object().prototype();
    let prototype = JsObject::with_object_proto_in(proto, context.heap_mut());
    methods(context, &prototype)?;
    prototype.define_property_or_throw(
        js_string!("constructor"),
        boa_engine::property::PropertyDescriptor::builder()
            .value(constructor.clone())
            .writable(true)
            .enumerable(false)
            .configurable(true),
        context,
    )?;
    constructor.define_property_or_throw(
        js_string!("prototype"),
        boa_engine::property::PropertyDescriptor::builder()
            .value(prototype)
            .writable(false)
            .enumerable(false)
            .configurable(false),
        context,
    )?;
    Ok(())
}

// ─── Buffer ─────────────────────────────────────────────────────────────────────────────────

/// A `Uint8Array` of `bytes`, made a `Buffer` (see `crate::buffer`).
pub(crate) fn make_buffer(context: &mut Context, bytes: Vec<u8>) -> JsResult<JsValue> {
    crate::buffer::make(context, bytes)
}

pub(crate) fn install(context: &mut Context) -> JsResult<()> {
    for (name, f) in [("atob", atob as NativeFunctionPointer), ("btoa", btoa)] {
        context.register_global_callable(
            JsString::from(name),
            1,
            NativeFunction::from_fn_ptr(f),
        )?;
    }
    let encoder = constructor(context, "TextEncoder", 0, construct_encoder);
    with_prototype(context, &encoder, encoder_methods)?;
    context.register_global_property(
        js_string!("TextEncoder"),
        encoder,
        Attribute::WRITABLE | Attribute::CONFIGURABLE,
    )?;
    let decoder = constructor(context, "TextDecoder", 0, construct_decoder);
    with_prototype(context, &decoder, decoder_methods)?;
    context.register_global_property(
        js_string!("TextDecoder"),
        decoder,
        Attribute::WRITABLE | Attribute::CONFIGURABLE,
    )?;

    crate::buffer::install(context)?;
    crate::native::keep_buffer_class(context)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_urls_decode_as_the_standard_says() {
        let parse = |s: &str| data_url(&url::Url::parse(s).unwrap()).unwrap();
        assert_eq!(
            parse("data:,Hello%2C%20World"),
            (
                "text/plain;charset=US-ASCII".into(),
                b"Hello, World".to_vec()
            )
        );
        assert_eq!(
            parse("data:text/plain;base64,SGVsbG8=#frag"),
            ("text/plain".into(), b"Hello".to_vec())
        );
        assert_eq!(
            parse("data:;charset=utf-8,x"),
            ("text/plain;charset=utf-8".into(), b"x".to_vec())
        );
        assert!(data_url(&url::Url::parse("data:;base64,%%%").unwrap()).is_err());
    }

    #[test]
    fn the_strict_reading_refuses_only_a_stray_percent() {
        let parse = |s: &str| data_url_strict(&url::Url::parse(s).unwrap()).unwrap().1;
        // The fragment is no part of it, the query is, and `base64` is any case.
        assert_eq!(parse("data:text/javascript;BASE64,SGk=#frag"), b"Hi");
        assert_eq!(parse("data:,a?b=1#c"), b"a?b=1");
        // `%+1` is not an escape: the strict reading refuses it, the standard's keeps it.
        assert!(data_url_strict(&url::Url::parse("data:,%+1").unwrap()).is_err());
        assert_eq!(
            data_url(&url::Url::parse("data:,%+1").unwrap()).unwrap().1,
            b"%+1"
        );
    }

    #[test]
    fn only_a_data_url_is_one() {
        for other in ["https://h/a,b.js", "a:", "file:///x,y"] {
            assert!(
                data_url(&url::Url::parse(other).unwrap()).is_err(),
                "{other}"
            );
            assert!(
                data_url_strict(&url::Url::parse(other).unwrap()).is_err(),
                "{other}"
            );
        }
    }

    #[test]
    fn base64_reads_both_alphabets_and_round_trips() {
        assert_eq!(base64(b"hello, world", false), "aGVsbG8sIHdvcmxk");
        assert_eq!(base64(&[0xfb, 0xff], false), "+/8=");
        assert_eq!(base64(&[0xfb, 0xff], true), "-_8");
        assert_eq!(unbase64("-_8").unwrap(), [0xfb, 0xff]);
        assert_eq!(unbase64("aGVs bG8=\n").unwrap(), b"hello");
        assert!(unbase64("not*base64").is_none());
    }
}

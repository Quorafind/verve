//! Cryptography: the web's `crypto` (`getRandomValues`, `randomUUID`, `crypto.subtle`) and
//! Node's `crypto` module — hashes, HMAC, PBKDF2, HKDF, scrypt, AES (GCM/CBC/CTR/ECB/KW),
//! RSA (generate, PKCS#1 v1.5, PSS, OAEP), ECDSA/ECDH (P-256, P-384), Ed25519, and X25519.
//!
//! Two features assemble it, and neither changes an algorithm:
//!
//! - `web-crypto` compiles the `crypto` global: `Crypto`, `SubtleCrypto`, `CryptoKey`,
//!   `getRandomValues`, `randomUUID` and `crypto.subtle`.
//! - `node` compiles `require('crypto')` — `Hash`, `Hmac`, `Cipher`, `KeyObject`, the key pair
//!   functions and `X509Certificate` — and turns on `web-crypto` as well, since
//!   `crypto.webcrypto` and `crypto.subtle` are the same objects.
//!
//! Whatever the features, the layer with no JavaScript value in front of it stays compiled:
//! the ciphers and digests of `symmetric`, the codecs of `keys`, `encrypted` and `pkcs12`, and
//! `primitives`. `node:tls` reads passphrase-protected keys and PKCS#12 bundles through the
//! codecs, and `verve-electron` reaches `safeStorage`'s AES through `primitives`.

// ─── Always: the primitives `node:tls` and `safeStorage` stand on ───────────────────────────

mod encrypted;
mod keys;
mod pkcs12;
pub mod primitives;
mod symmetric;

pub(crate) use keys::decrypt_private_key_pkcs8_der;
pub(crate) use pkcs12::parse_pfx;
pub(crate) use symmetric::random_bytes;
use symmetric::{
    Aes, HashAlg, Mac, cbc_blocks, from_hex, gcm_open, gcm_seal, pad, pbkdf2, same_bytes, unpad,
};

// ─── WebCrypto: the `crypto` global ─────────────────────────────────────────────────────────

#[cfg(feature = "web-crypto")]
mod ops;
#[cfg(feature = "web-crypto")]
mod subtle;
#[cfg(feature = "web-crypto")]
mod subtle_asym;

#[cfg(feature = "web-crypto")]
use crate::native::{get, type_error};
#[cfg(feature = "web-crypto")]
use boa_engine::{Context, JsResult, JsValue, js_string, object::builtins::JsUint8Array};
#[cfg(feature = "web-crypto")]
use subtle::{
    algorithm_name, buffer_member, dom_error, hash_member, make_illegal_class, not_supported,
    usages_of, web_crypto,
};

// ─── Node's `crypto` module: `node` turns `web-crypto` on too ───────────────────────────────

#[cfg(feature = "node")]
mod node_asym;
#[cfg(feature = "node")]
mod node_cipher;
#[cfg(feature = "node")]
#[cfg_attr(not(feature = "x509"), path = "crypto/x509_off.rs")]
mod x509;

#[cfg(feature = "node")]
use crate::native::{arg, arg_text, array, coded_error, hidden, js_text, methods, object, text_of};
#[cfg(feature = "node")]
use boa_engine::{
    JsError, JsObject, JsString, heap::HeapObj, native_function::NativeFunctionPointer,
};
#[cfg(feature = "node")]
use node_cipher::{
    CIPHERS, HASHES, KEY_OBJECT_METHODS, SecretKey, key_bytes, make_secret, secret_of,
};
#[cfg(feature = "node")]
use symmetric::{hkdf, random_uuid};

// ─── Shared helpers: randomness, bytes, arguments, prototypes ───────────────────────────────

/// Fills the bytes of a typed array (or `DataView`, or `ArrayBuffer`) in place with random ones.
#[cfg(feature = "web-crypto")]
fn fill_random(
    target: &JsValue,
    offset: Option<usize>,
    size: Option<usize>,
    context: &mut Context,
) -> JsResult<()> {
    let object = target.as_object().ok_or_else(|| {
        type_error("The \"buf\" argument must be an ArrayBuffer or ArrayBufferView")
    })?;
    if crate::encoding::with_bytes_mut_of(target, offset, size, context, |slice| {
        let _ = getrandom::fill(slice);
    })? {
        return Ok(());
    }
    let buffer = object.get(js_string!("buffer"), context)?;
    let start = object
        .get(js_string!("byteOffset"), context)?
        .to_number(context)? as usize;
    let length = object
        .get(js_string!("byteLength"), context)?
        .to_number(context)? as usize;
    let from = offset.unwrap_or(0).min(length);
    let count = size.unwrap_or(length - from).min(length - from);
    let view = context
        .intrinsics()
        .constructors()
        .typed_uint8_array()
        .constructor()
        .construct(
            &[buffer, (start + from).into(), count.into()],
            None,
            context,
        )?;
    let view = JsUint8Array::from_object(view)?;
    for (at, byte) in random_bytes(count).into_iter().enumerate() {
        view.set(at, byte, true, context)?;
    }
    Ok(())
}

/// A string as bytes in one of Node's encodings.
#[cfg(feature = "node")]
fn encode_text(text: &str, encoding: &str) -> JsResult<Vec<u8>> {
    Ok(match encoding.to_ascii_lowercase().as_str() {
        "" | "utf8" | "utf-8" | "buffer" => text.as_bytes().to_vec(),
        "hex" => from_hex(text),
        "base64" | "base64url" => crate::encoding::unbase64(text).unwrap_or_default(),
        "latin1" | "binary" | "ascii" => text.chars().map(|c| c as u32 as u8).collect(),
        "utf16le" | "utf-16le" | "ucs2" | "ucs-2" => {
            text.encode_utf16().flat_map(u16::to_le_bytes).collect()
        }
        other => return Err(type_error(format!("Unknown encoding: {other}"))),
    })
}

/// What `data` is as bytes: a string in `encoding` (UTF-8 by default), or a buffer, typed array,
/// `DataView` or `ArrayBuffer` as it is.
#[cfg(feature = "node")]
fn data_bytes(data: &JsValue, encoding: &JsValue, context: &mut Context) -> JsResult<Vec<u8>> {
    if data.is_string() {
        let text = text_of(data, context)?;
        let encoding = if encoding.is_string() {
            text_of(encoding, context)?
        } else {
            String::new()
        };
        return encode_text(&text, &encoding);
    }
    if let Some(bytes) = crate::encoding::bytes_of(data, context)? {
        return Ok(bytes);
    }
    // A `KeyObject`.
    if let Some(bytes) = secret_of(data) {
        return Ok(bytes);
    }
    Err(coded_error(
        context,
        &format!(
            "The \"data\" argument must be of type string or an instance of Buffer, TypedArray, or DataView. Received {}",
            data.type_of()
        ),
        "ERR_INVALID_ARG_TYPE",
    ))
}

/// Bytes as Node answers them: a `Buffer`, or a string in `encoding` (stack-buffered for slices).
#[cfg(feature = "node")]
fn bytes_out_slice(bytes: &[u8], encoding: &JsValue, context: &mut Context) -> JsResult<JsValue> {
    if !encoding.is_string() {
        return crate::encoding::make_buffer(context, bytes.to_vec());
    }
    if let Some(s) = encoding.as_string()
        && let boa_engine::string::JsStrVariant::Latin1(enc) = s.as_str().variant()
    {
        if enc.eq_ignore_ascii_case(b"hex") {
            let out_len = bytes.len() * 2;
            if out_len <= 128 {
                let mut stack = [0u8; 128];
                crate::encoding::hex_encode_into(bytes, &mut stack[..out_len]);
                return Ok(boa_engine::JsString::from(boa_engine::JsStr::latin1(
                    &stack[..out_len],
                ))
                .into());
            }
            // SAFETY: `hex_encode_into` initializes every byte of `dst`.
            let s = unsafe {
                boa_engine::JsString::from_latin1_uninit_with(out_len, |dst| {
                    crate::encoding::hex_encode_into(bytes, dst);
                })
            };
            return Ok(s.into());
        }
        if enc.eq_ignore_ascii_case(b"base64") || enc.eq_ignore_ascii_case(b"base64url") {
            let url = enc.len() == 9;
            let out_len = crate::encoding::base64_encoded_len(bytes.len(), url);
            if out_len <= 128 {
                let mut stack = [0u8; 128];
                crate::encoding::base64_encode_into(bytes, &mut stack[..out_len], url);
                return Ok(boa_engine::JsString::from(boa_engine::JsStr::latin1(
                    &stack[..out_len],
                ))
                .into());
            }
            // SAFETY: `base64_encode_into` initializes every byte of `dst`.
            let s = unsafe {
                boa_engine::JsString::from_latin1_uninit_with(out_len, |dst| {
                    crate::encoding::base64_encode_into(bytes, dst, url);
                })
            };
            return Ok(s.into());
        }
        if enc.eq_ignore_ascii_case(b"buffer") {
            return crate::encoding::make_buffer(context, bytes.to_vec());
        }
    }
    bytes_out(bytes.to_vec(), encoding, context)
}

/// Bytes as Node answers them: a `Buffer`, or a string in `encoding`.
#[cfg(feature = "node")]
fn bytes_out(bytes: Vec<u8>, encoding: &JsValue, context: &mut Context) -> JsResult<JsValue> {
    if !encoding.is_string() {
        return crate::encoding::make_buffer(context, bytes);
    }
    let encoding = text_of(encoding, context)?.to_ascii_lowercase();
    let text = match encoding.as_str() {
        "buffer" => return crate::encoding::make_buffer(context, bytes),
        "hex" => crate::encoding::hex(&bytes),
        "base64" => crate::encoding::base64(&bytes, false),
        "base64url" => crate::encoding::base64(&bytes, true),
        "latin1" | "binary" => bytes.iter().map(|b| char::from(*b)).collect(),
        "ascii" => bytes.iter().map(|b| char::from(b & 0x7f)).collect(),
        "utf16le" | "utf-16le" | "ucs2" | "ucs-2" => {
            let units: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(u16::from_le_bytes)
                .collect();
            String::from_utf16_lossy(&units)
        }
        _ => String::from_utf8_lossy(&bytes).into_owned(),
    };
    Ok(js_text(&text))
}

#[cfg(feature = "web-crypto")]
fn array_buffer(bytes: Vec<u8>, context: &mut Context) -> JsResult<JsValue> {
    JsUint8Array::from_iter(bytes, context)?.buffer(context)
}

#[cfg(feature = "web-crypto")]
fn number_member(algorithm: &JsValue, key: &str, context: &mut Context) -> JsResult<Option<f64>> {
    let value = get(algorithm, key, context)?;
    if value.is_undefined() {
        return Ok(None);
    }
    Ok(Some(value.to_number(context)?))
}

#[cfg(feature = "node")]
fn hash_alg_arg(value: &JsValue, context: &mut Context) -> JsResult<HashAlg> {
    if let Some(s) = value.as_string()
        && let boa_engine::string::JsStrVariant::Latin1(bytes) = s.as_str().variant()
        && let Ok(ascii) = std::str::from_utf8(bytes)
        && let Some(alg) = HashAlg::named(ascii)
    {
        return Ok(alg);
    }
    let name = text_of(value, context)?;
    HashAlg::named(&name).ok_or_else(|| {
        coded_error(
            context,
            &format!("Digest method not supported: {name}"),
            "ERR_CRYPTO_INVALID_DIGEST",
        )
    })
}

#[cfg(feature = "node")]
fn length_arg(value: &JsValue, name: &str, context: &mut Context) -> JsResult<usize> {
    let n = value.to_number(context)?;
    if !n.is_finite() || n < 0. || n.fract() != 0. || n > 2_147_483_647. {
        return Err(crate::native::range_error(format!(
            "The value of \"{name}\" is out of range. Received {n}"
        )));
    }
    Ok(n as usize)
}

/// Calls `callback(error, value)` or `callback(null, value)` once this turn is over: Node's
/// asynchronous forms, done synchronously and answered later.
#[cfg(feature = "node")]
fn answer_later(
    callback: &JsValue,
    outcome: JsResult<JsValue>,
    context: &mut Context,
) -> JsResult<JsValue> {
    let args = match outcome {
        Ok(value) => vec![JsValue::null(), value],
        Err(error) => vec![error.into_opaque(context)?],
    };
    crate::microtask(context, callback.clone(), args);
    Ok(JsValue::undefined())
}

/// A prototype inheriting `EventEmitter.prototype`, with `list` on it.
#[cfg(feature = "node")]
fn emitter_prototype(
    context: &mut Context,
    list: &[(&str, usize, NativeFunctionPointer)],
) -> JsResult<JsObject> {
    let emitter = crate::modules::node_module(context, "events")?;
    let parent = get(&emitter, "prototype", context)?.as_object();
    let prototype = crate::native::prototype_object(context, parent);
    methods(context, &prototype, list)?;
    Ok(prototype)
}

/// A function of the module that makes objects on `prototype` (`createHash`), and the class
/// Node exports for them (`Hash`) — which makes them too.
#[cfg(feature = "node")]
fn maker(
    context: &mut Context,
    module: &JsObject,
    names: (&str, &str),
    prototype: &JsObject,
    make: fn(&JsValue, &[JsValue], &JsObject, &mut Context) -> JsResult<JsValue>,
) -> JsResult<()> {
    let realm = context.realm().clone();
    let build = |name: &str, ctor: bool, cx: &mut Context| -> JsObject {
        let f = boa_engine::NativeFunction::from_copy_closure_with_captures(
            move |_, args, proto: &HeapObj, cx| {
                make(&JsValue::undefined(), args, &proto.to_js_object(), cx)
            },
            HeapObj::from(prototype.clone()),
        );
        boa_engine::object::FunctionObjectBuilder::new(&realm, f)
            .name(JsString::from(name))
            .length(2)
            .constructor(ctor)
            .build_in(cx.heap_mut())
            .into()
    };
    let function = build(names.0, false, context);
    module.set(JsString::from(names.0), function, false, context)?;
    let class = build(names.1, true, context);
    class.set(js_string!("prototype"), prototype.clone(), false, context)?;
    hidden(prototype, js_string!("constructor"), class.clone(), context)?;
    module.set(JsString::from(names.1), class, false, context)?;
    Ok(())
}

// ─── Global WebCrypto installation ──────────────────────────────────────────────────────────

#[cfg(feature = "web-crypto")]
pub(crate) fn install(context: &mut Context) -> JsResult<()> {
    crate::native::lazy_global(context, "Crypto", |cx| make_illegal_class(cx, "Crypto"))?;
    crate::native::lazy_global(context, "SubtleCrypto", |cx| {
        make_illegal_class(cx, "SubtleCrypto")
    })?;
    crate::native::lazy_global(context, "CryptoKey", |cx| {
        make_illegal_class(cx, "CryptoKey")
    })?;
    crate::native::lazy_global(context, "crypto", |cx| Ok(web_crypto(cx)?.into()))
}

// ─── Node's crypto: the module ──────────────────────────────────────────────────────────────

#[cfg(feature = "node")]
fn unsupported(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    Err(coded_error(
        context,
        "Public-key cryptography (RSA, elliptic curves, Diffie-Hellman) is not available in this runtime",
        "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM",
    ))
}

#[cfg(feature = "node")]
fn random_int(args: &[JsValue], context: &mut Context) -> JsResult<f64> {
    let numbers: Vec<&JsValue> = args.iter().filter(|a| a.is_number()).collect();
    let (min, max) = match numbers.as_slice() {
        [max] => (0., max.to_number(context)?),
        [min, max, ..] => (min.to_number(context)?, max.to_number(context)?),
        [] => {
            return Err(coded_error(
                context,
                "The \"max\" argument must be a safe integer",
                "ERR_INVALID_ARG_TYPE",
            ));
        }
    };
    if !(min.fract() == 0. && max.fract() == 0.) || max <= min || max - min > 281_474_976_710_655. {
        return Err(crate::native::range_error(format!(
            "The value of \"max\" is out of range. It must be greater than the value of \"min\" ({min}). Received {max}"
        )));
    }
    let range = (max - min) as u64;
    // Rejection sampling, so every value is as likely.
    let limit = u64::MAX - u64::MAX % range;
    loop {
        let bytes: [u8; 8] = random_bytes(8).try_into().expect("eight bytes");
        let n = u64::from_le_bytes(bytes);
        if n < limit {
            return Ok(min + (n % range) as f64);
        }
    }
}

#[cfg(feature = "node")]
fn scrypt_args(args: &[JsValue], context: &mut Context) -> JsResult<Vec<u8>> {
    let password = data_bytes(&arg(args, 0), &JsValue::undefined(), context)?;
    let salt = data_bytes(&arg(args, 1), &JsValue::undefined(), context)?;
    let length = length_arg(&arg(args, 2), "keylen", context)?;
    let options = arg(args, 3);
    let option = |keys: [&str; 2], default: f64, context: &mut Context| -> JsResult<f64> {
        for key in keys {
            if let Some(n) = number_member(&options, key, context)? {
                return Ok(n);
            }
        }
        Ok(default)
    };
    let n = option(["N", "cost"], 16384., context)?;
    let r = option(["r", "blockSize"], 8., context)?;
    let p = option(["p", "parallelization"], 1., context)?;
    let maxmem = option(["maxmem", "maxmem"], 32. * 1024. * 1024., context)?;
    if n < 2. || (n as u64).count_ones() != 1 {
        return Err(coded_error(
            context,
            "Invalid scrypt params: N must be a power of 2 greater than 1",
            "ERR_CRYPTO_INVALID_SCRYPT_PARAMS",
        ));
    }
    if 128. * n * r > maxmem {
        return Err(coded_error(
            context,
            "Invalid scrypt params: memory limit exceeded",
            "ERR_CRYPTO_INVALID_SCRYPT_PARAMS",
        ));
    }
    let log_n = (n as u64).trailing_zeros() as u8;
    let params = scrypt::Params::new(log_n, r as u32, p as u32, length.max(10)).map_err(|e| {
        coded_error(
            context,
            &format!("Invalid scrypt params: {e}"),
            "ERR_CRYPTO_INVALID_SCRYPT_PARAMS",
        )
    })?;
    let mut out = vec![0u8; length];
    scrypt::scrypt(&password, &salt, &params, &mut out).map_err(|e| {
        coded_error(
            context,
            &format!("scrypt: {e}"),
            "ERR_CRYPTO_INVALID_SCRYPT_PARAMS",
        )
    })?;
    Ok(out)
}

#[cfg(feature = "node")]
fn pbkdf2_args(args: &[JsValue], context: &mut Context) -> JsResult<Vec<u8>> {
    let password = data_bytes(&arg(args, 0), &JsValue::undefined(), context)?;
    let salt = data_bytes(&arg(args, 1), &JsValue::undefined(), context)?;
    let iterations = length_arg(&arg(args, 2), "iterations", context)?;
    if iterations == 0 {
        return Err(crate::native::range_error(
            "The value of \"iterations\" is out of range. It must be >= 1",
        ));
    }
    let length = length_arg(&arg(args, 3), "keylen", context)?;
    let digest = arg(args, 4);
    if !digest.is_string() {
        return Err(coded_error(
            context,
            "The \"digest\" argument must be of type string",
            "ERR_INVALID_ARG_TYPE",
        ));
    }
    let alg = hash_alg_arg(&digest, context)?;
    Ok(pbkdf2(alg, &password, &salt, iterations as u32, length))
}

#[cfg(feature = "node")]
fn hkdf_args(args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let alg = hash_alg_arg(&arg(args, 0), context)?;
    let key = key_bytes(&arg(args, 1), &JsValue::undefined(), context)?;
    let salt = data_bytes(&arg(args, 2), &JsValue::undefined(), context)?;
    let info = data_bytes(&arg(args, 3), &JsValue::undefined(), context)?;
    let length = length_arg(&arg(args, 4), "keylen", context)?;
    let out = hkdf(alg, &key, &salt, &info, length)
        .ok_or_else(|| coded_error(context, "Invalid key length", "ERR_CRYPTO_INVALID_KEYLEN"))?;
    array_buffer(out, context)
}

#[cfg(feature = "node")]
const CRYPTO_FUNCTIONS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("hash", 3, |_, args, cx| {
        let alg = hash_alg_arg(&arg(args, 0), cx)?;
        let data = data_bytes(&arg(args, 1), &JsValue::undefined(), cx)?;
        let encoding = match arg(args, 2) {
            e if e.is_undefined() => js_text("hex"),
            e => e,
        };
        bytes_out(alg.digest(&data), &encoding, cx)
    }),
    ("randomBytes", 2, |_, args, cx| {
        let size = length_arg(&arg(args, 0), "size", cx)?;
        let buffer = crate::encoding::make_buffer(cx, random_bytes(size));
        match args.get(1).filter(|c| c.is_callable()) {
            Some(callback) => answer_later(callback, buffer, cx),
            None => buffer,
        }
    }),
    ("randomFillSync", 3, |_, args, cx| {
        let offset = args
            .get(1)
            .filter(|v| !v.is_undefined())
            .map(|v| length_arg(v, "offset", cx))
            .transpose()?;
        let size = args
            .get(2)
            .filter(|v| !v.is_undefined())
            .map(|v| length_arg(v, "size", cx))
            .transpose()?;
        fill_random(&arg(args, 0), offset, size, cx)?;
        Ok(arg(args, 0))
    }),
    ("randomFill", 4, |_, args, cx| {
        let callback = args
            .iter()
            .rev()
            .find(|a| a.is_callable())
            .cloned()
            .ok_or_else(|| type_error("The \"callback\" argument must be of type function"))?;
        let numbers: Vec<JsValue> = args[1..]
            .iter()
            .filter(|a| a.is_number())
            .cloned()
            .collect();
        let offset = numbers
            .first()
            .map(|v| length_arg(v, "offset", cx))
            .transpose()?;
        let size = numbers
            .get(1)
            .map(|v| length_arg(v, "size", cx))
            .transpose()?;
        let outcome = fill_random(&arg(args, 0), offset, size, cx).map(|_| arg(args, 0));
        answer_later(&callback, outcome, cx)
    }),
    ("randomUUID", 1, |_, _, _| Ok(js_text(&random_uuid()))),
    ("randomInt", 3, |_, args, cx| {
        let outcome = random_int(args, cx).map(JsValue::from);
        match args.iter().rev().find(|a| a.is_callable()) {
            Some(callback) => answer_later(&callback.clone(), outcome, cx),
            None => outcome,
        }
    }),
    ("getRandomValues", 1, |_, args, cx| {
        fill_random(&arg(args, 0), None, None, cx)?;
        Ok(arg(args, 0))
    }),
    ("timingSafeEqual", 2, |_, args, cx| {
        let a = crate::encoding::bytes_of(&arg(args, 0), cx)?.ok_or_else(|| type_error("The \"buf1\" argument must be an instance of ArrayBuffer, Buffer, TypedArray, or DataView"))?;
        let b = crate::encoding::bytes_of(&arg(args, 1), cx)?.ok_or_else(|| type_error("The \"buf2\" argument must be an instance of ArrayBuffer, Buffer, TypedArray, or DataView"))?;
        if a.len() != b.len() {
            let error = crate::native::range_error("Input buffers must have the same byte length")
                .into_opaque(cx)?;
            if let Some(object) = error.as_object() {
                object.set(
                    js_string!("code"),
                    js_text("ERR_CRYPTO_TIMING_SAFE_EQUAL_LENGTH"),
                    false,
                    cx,
                )?;
            }
            return Err(JsError::from_opaque(error));
        }
        Ok(same_bytes(&a, &b).into())
    }),
    ("pbkdf2Sync", 5, |_, args, cx| {
        let out = pbkdf2_args(args, cx)?;
        crate::encoding::make_buffer(cx, out)
    }),
    ("pbkdf2", 6, |_, args, cx| {
        let callback = arg(args, 5);
        if !callback.is_callable() {
            return Err(coded_error(
                cx,
                "The \"callback\" argument must be of type function",
                "ERR_INVALID_ARG_TYPE",
            ));
        }
        let outcome = pbkdf2_args(args, cx).and_then(|out| crate::encoding::make_buffer(cx, out));
        answer_later(&callback, outcome, cx)
    }),
    ("scryptSync", 4, |_, args, cx| {
        let out = scrypt_args(args, cx)?;
        crate::encoding::make_buffer(cx, out)
    }),
    ("scrypt", 5, |_, args, cx| {
        let callback = args
            .iter()
            .rev()
            .find(|a| a.is_callable())
            .cloned()
            .ok_or_else(|| type_error("The \"callback\" argument must be of type function"))?;
        let given: Vec<JsValue> = args.iter().filter(|a| !a.is_callable()).cloned().collect();
        let outcome = scrypt_args(&given, cx).and_then(|out| crate::encoding::make_buffer(cx, out));
        answer_later(&callback, outcome, cx)
    }),
    ("hkdfSync", 5, |_, args, cx| hkdf_args(args, cx)),
    ("hkdf", 6, |_, args, cx| {
        let callback = arg(args, 5);
        if !callback.is_callable() {
            return Err(coded_error(
                cx,
                "The \"callback\" argument must be of type function",
                "ERR_INVALID_ARG_TYPE",
            ));
        }
        let outcome = hkdf_args(args, cx);
        answer_later(&callback, outcome, cx)
    }),
    ("getHashes", 0, |_, _, cx| {
        let names: Vec<JsValue> = HASHES.iter().map(|n| js_text(n)).collect();
        Ok(array(cx, names))
    }),
    ("getCiphers", 0, |_, _, cx| {
        let names: Vec<JsValue> = CIPHERS.iter().map(|n| js_text(n)).collect();
        Ok(array(cx, names))
    }),
    ("getCurves", 0, node_asym::get_curves),
    ("getFips", 0, |_, _, _| Ok(0.into())),
    ("setFips", 1, |_, _, _| Ok(JsValue::undefined())),
    ("setEngine", 2, |_, _, _| Ok(JsValue::undefined())),
    ("secureHeapUsed", 0, |_, _, cx| Ok(object(cx).into())),
    ("createSecretKey", 2, |_, args, cx| {
        let bytes = data_bytes(&arg(args, 0), &arg(args, 1), cx)?;
        make_secret(bytes, cx)
    }),
    ("generateKeySync", 2, |_, args, cx| {
        let kind = arg_text(args, 0, cx)?;
        let length = number_member(&arg(args, 1), "length", cx)?.unwrap_or(0.) as usize;
        if !matches!(kind.as_str(), "hmac" | "aes") || length == 0 || !length.is_multiple_of(8) {
            return Err(coded_error(
                cx,
                "generateKeySync: only 'hmac' and 'aes' keys of a whole number of bytes",
                "ERR_INVALID_ARG_VALUE",
            ));
        }
        make_secret(random_bytes(length / 8), cx)
    }),
    ("generateKey", 3, |_, args, cx| {
        let callback = arg(args, 2);
        let kind = arg_text(args, 0, cx)?;
        let length = number_member(&arg(args, 1), "length", cx)?.unwrap_or(0.) as usize;
        let outcome =
            if matches!(kind.as_str(), "hmac" | "aes") && length > 0 && length.is_multiple_of(8) {
                make_secret(random_bytes(length / 8), cx)
            } else {
                Err(coded_error(
                    cx,
                    "generateKey: only 'hmac' and 'aes' keys of a whole number of bytes",
                    "ERR_INVALID_ARG_VALUE",
                ))
            };
        answer_later(&callback, outcome, cx)
    }),
    ("createPublicKey", 1, node_asym::create_public_key),
    ("createPrivateKey", 1, node_asym::create_private_key),
    ("sign", 4, node_asym::one_shot_sign),
    ("verify", 5, node_asym::one_shot_verify),
    ("generateKeyPair", 3, node_asym::generate_key_pair),
    ("generateKeyPairSync", 2, node_asym::generate_key_pair_sync),
    ("publicEncrypt", 2, node_asym::public_encrypt),
    ("privateDecrypt", 2, node_asym::private_decrypt),
    ("privateEncrypt", 2, node_asym::private_encrypt),
    ("publicDecrypt", 2, node_asym::public_decrypt),
    ("createECDH", 1, node_asym::create_ecdh),
    ("createDiffieHellman", 2, unsupported),
    ("createDiffieHellmanGroup", 1, unsupported),
    ("getDiffieHellman", 1, unsupported),
    ("diffieHellman", 1, node_asym::diffie_hellman),
    ("generatePrime", 3, unsupported),
    ("generatePrimeSync", 2, unsupported),
    ("checkPrime", 3, unsupported),
    ("checkPrimeSync", 2, unsupported),
];

/// `require('crypto')`.
#[cfg(feature = "node")]
pub(crate) fn module(context: &mut Context, _: &str) -> JsResult<JsValue> {
    let module = object(context);
    crate::native::exports(context, &module, CRYPTO_FUNCTIONS)?;

    node_cipher::install_ciphers(context, &module)?;
    node_asym::install_classes(context, &module)?;
    x509::install(context, &module)?;

    let (key_object, _) = crate::native::class(
        context,
        crate::native::ClassSpec {
            name: "KeyObject",
            init: |_, _, _| Err(type_error("Illegal constructor")),
            methods: KEY_OBJECT_METHODS,
            statics: &[("from", 1, node_asym::key_object_from)],
            ..Default::default()
        },
    )?;
    module.set(js_string!("KeyObject"), key_object, false, context)?;

    let web = crate::native::global(context, "crypto")?;
    module.set(js_string!("webcrypto"), web.clone(), false, context)?;
    let subtle = get(&web, "subtle", context)?;
    module.set(js_string!("subtle"), subtle, false, context)?;
    let constants = object(context);
    for (name, value) in [
        ("OPENSSL_VERSION_NUMBER", 0x3000_0000_u32),
        ("SSL_OP_ALL", 0x8000_0850),
        ("SSL_OP_NO_SSLv2", 0),
        ("SSL_OP_NO_SSLv3", 0x0200_0000),
        ("SSL_OP_NO_TLSv1", 0x0400_0000),
        ("RSA_PKCS1_PADDING", 1),
        ("RSA_NO_PADDING", 3),
        ("RSA_PKCS1_OAEP_PADDING", 4),
        ("RSA_PKCS1_PSS_PADDING", 6),
        ("RSA_PSS_SALTLEN_DIGEST", 0xffff_ffff),
        ("POINT_CONVERSION_COMPRESSED", 2),
        ("POINT_CONVERSION_UNCOMPRESSED", 4),
    ] {
        constants.set(JsString::from(name), value, false, context)?;
    }
    module.set(js_string!("constants"), constants, false, context)?;
    Ok(module.into())
}

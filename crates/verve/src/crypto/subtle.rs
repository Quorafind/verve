//! WebCrypto bindings: `Crypto`, `SubtleCrypto`, `CryptoKey`, `crypto.getRandomValues`,
//! `crypto.randomUUID`, and `crypto.subtle` symmetric / HMAC / KDF operations.

use boa_engine::{
    Context, JsData, JsError, JsNativeError, JsObject, JsResult, JsValue, js_string,
    native_function::NativeFunctionPointer, object::builtins::JsUint8Array,
};
use boa_heap::Trace;

use super::subtle_asym;
use super::symmetric::{
    Aes, Block, Ctr, HashAlg, Mac, cbc_blocks, gcm_open, gcm_seal, hkdf, key_unwrap, key_wrap, pad,
    pbkdf2, random_bytes, random_uuid, same_bytes, unpad,
};
use super::{array_buffer, fill_random, number_member};
use crate::native::{
    arg, arg_text, array, function, get, hidden, js_text, methods, object, text_of, type_error,
};

/// A `DOMException` named `name` when the realm has one, an `Error` so named otherwise.
pub(super) fn dom_error(context: &mut Context, name: &str, message: &str) -> JsError {
    if let Ok(class) = crate::native::global(context, "DOMException")
        && let Some(class) = class.as_object().filter(|c| c.is_constructor())
        && let Ok(error) = class.construct(&[js_text(message), js_text(name)], None, context)
    {
        return JsError::from_opaque(error.into());
    }
    let error = JsNativeError::error()
        .with_message(message.to_owned())
        .into_opaque(context);
    let _ = error.set(js_string!("name"), js_text(name), false, context);
    JsError::from_opaque(error.into())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyAlg {
    AesGcm,
    AesCbc,
    AesCtr,
    AesKw,
    Hmac(HashAlg),
    Pbkdf2,
    Hkdf,
}

impl KeyAlg {
    fn name(self) -> &'static str {
        match self {
            KeyAlg::AesGcm => "AES-GCM",
            KeyAlg::AesCbc => "AES-CBC",
            KeyAlg::AesCtr => "AES-CTR",
            KeyAlg::AesKw => "AES-KW",
            KeyAlg::Hmac(_) => "HMAC",
            KeyAlg::Pbkdf2 => "PBKDF2",
            KeyAlg::Hkdf => "HKDF",
        }
    }

    fn is_aes(self) -> bool {
        matches!(
            self,
            KeyAlg::AesGcm | KeyAlg::AesCbc | KeyAlg::AesCtr | KeyAlg::AesKw
        )
    }
}

/// A `CryptoKey`'s secret, kept natively where script cannot read it.
#[derive(Trace, JsData)]
pub(super) struct KeyData {
    #[boa_heap(ignore)]
    alg: KeyAlg,
    #[boa_heap(ignore)]
    pub(super) bytes: Vec<u8>,
    extractable: bool,
    #[boa_heap(ignore)]
    usages: Vec<String>,
}

/// An algorithm as the web names it: a string, or an object with a `name`.
pub(super) fn algorithm_name(algorithm: &JsValue, context: &mut Context) -> JsResult<String> {
    let name = match algorithm.as_object() {
        Some(o) if !algorithm.is_string() => o.get(js_string!("name"), context)?,
        _ => algorithm.clone(),
    };
    if name.is_undefined() {
        return Err(type_error("Algorithm: name is missing"));
    }
    Ok(text_of(&name, context)?.to_ascii_uppercase())
}

/// The `hash` member of an algorithm: `"SHA-256"` or `{ name: "SHA-256" }`.
pub(super) fn hash_member(algorithm: &JsValue, context: &mut Context) -> JsResult<HashAlg> {
    let hash = get(algorithm, "hash", context)?;
    if hash.is_undefined() {
        return Err(type_error("Algorithm: hash is missing"));
    }
    let name = algorithm_name(&hash, context)?;
    match HashAlg::named(&name) {
        Some(alg) if alg != HashAlg::Md5 => Ok(alg),
        _ => Err(dom_error(
            context,
            "NotSupportedError",
            &format!("Unrecognized hash: {name}"),
        )),
    }
}

pub(super) fn buffer_member(
    algorithm: &JsValue,
    key: &str,
    context: &mut Context,
) -> JsResult<Option<Vec<u8>>> {
    let value = get(algorithm, key, context)?;
    if value.is_undefined() {
        return Ok(None);
    }
    crate::encoding::bytes_of(&value, context)?
        .map(Some)
        .ok_or_else(|| type_error(format!("Algorithm: {key} is not a BufferSource")))
}

pub(super) fn not_supported(context: &mut Context, name: &str) -> JsError {
    dom_error(
        context,
        "NotSupportedError",
        &format!("Algorithm not supported: {name}"),
    )
}

/// The key algorithm a name and its parameters ask for, when it is one there are keys of here.
fn key_alg(algorithm: &JsValue, context: &mut Context) -> JsResult<KeyAlg> {
    let name = algorithm_name(algorithm, context)?;
    Ok(match name.as_str() {
        "AES-GCM" => KeyAlg::AesGcm,
        "AES-CBC" => KeyAlg::AesCbc,
        "AES-CTR" => KeyAlg::AesCtr,
        "AES-KW" => KeyAlg::AesKw,
        "HMAC" => KeyAlg::Hmac(hash_member(algorithm, context)?),
        "PBKDF2" => KeyAlg::Pbkdf2,
        "HKDF" => KeyAlg::Hkdf,
        other => return Err(not_supported(context, other)),
    })
}

pub(super) fn usages_of(value: &JsValue, context: &mut Context) -> JsResult<Vec<String>> {
    crate::native::list_of(value, context)?
        .iter()
        .map(|u| text_of(u, context))
        .collect()
}

/// A `CryptoKey`: its secret natively, and `type`, `extractable`, `algorithm` and `usages` for
/// script to read.
fn make_key(
    alg: KeyAlg,
    bytes: Vec<u8>,
    extractable: bool,
    usages: Vec<String>,
    context: &mut Context,
) -> JsResult<JsValue> {
    let prototype = crate::native::global(context, "CryptoKey")
        .and_then(|class| get(&class, "prototype", context))
        .ok()
        .and_then(|p| p.as_object());
    let algorithm = object(context);
    algorithm.set(js_string!("name"), js_text(alg.name()), false, context)?;
    match alg {
        KeyAlg::Hmac(hash) => {
            let hash_object = object(context);
            hash_object.set(js_string!("name"), js_text(hash.web_name()), false, context)?;
            algorithm.set(js_string!("hash"), hash_object, false, context)?;
            algorithm.set(js_string!("length"), bytes.len() * 8, false, context)?;
        }
        alg if alg.is_aes() => {
            algorithm.set(js_string!("length"), bytes.len() * 8, false, context)?;
        }
        _ => {}
    }
    let usage_values: Vec<JsValue> = usages.iter().map(|u| js_text(u)).collect();
    let usage_list = array(context, usage_values);
    let key = JsObject::from_proto_and_data_in(
        prototype,
        KeyData {
            alg,
            bytes,
            extractable,
            usages,
        },
        context.heap_mut(),
    );
    key.set(js_string!("type"), js_text("secret"), false, context)?;
    key.set(js_string!("extractable"), extractable, false, context)?;
    key.set(js_string!("algorithm"), algorithm, false, context)?;
    key.set(js_string!("usages"), usage_list, false, context)?;
    Ok(key.into())
}

/// The key `value` is, checked to be of `allowed` algorithms and to allow `usage`.
fn key_for(value: &JsValue, usage: &str, context: &mut Context) -> JsResult<(KeyAlg, Vec<u8>)> {
    let object = value
        .as_object()
        .ok_or_else(|| type_error("The key is not a CryptoKey"))?;
    let data = object
        .downcast_ref::<KeyData>()
        .ok_or_else(|| type_error("The key is not a CryptoKey"))?;
    if !data.usages.iter().any(|u| u == usage) {
        let message = format!("The key does not allow '{usage}'");
        drop(data);
        return Err(dom_error(context, "InvalidAccessError", &message));
    }
    Ok((data.alg, data.bytes.clone()))
}

/// Checks that the operation's algorithm is the key's own.
fn same_alg(algorithm: &str, key: KeyAlg, context: &mut Context) -> JsResult<()> {
    if algorithm != key.name() {
        return Err(dom_error(
            context,
            "InvalidAccessError",
            &format!("The key is for {}, not {algorithm}", key.name()),
        ));
    }
    Ok(())
}

fn check_aes_length(bytes: &[u8], context: &mut Context) -> JsResult<()> {
    if ![16, 24, 32].contains(&bytes.len()) {
        return Err(dom_error(
            context,
            "DataError",
            "AES keys must be 128, 192 or 256 bits long",
        ));
    }
    Ok(())
}

/// The JWK `alg` of a key: `A256GCM`, `HS256`.
fn jwk_alg(alg: KeyAlg, length: usize) -> Option<String> {
    let bits = length * 8;
    Some(match alg {
        KeyAlg::AesGcm => format!("A{bits}GCM"),
        KeyAlg::AesCbc => format!("A{bits}CBC"),
        KeyAlg::AesCtr => format!("A{bits}CTR"),
        KeyAlg::AesKw => format!("A{bits}KW"),
        KeyAlg::Hmac(HashAlg::Sha1) => "HS1".into(),
        KeyAlg::Hmac(HashAlg::Sha256) => "HS256".into(),
        KeyAlg::Hmac(HashAlg::Sha384) => "HS384".into(),
        KeyAlg::Hmac(HashAlg::Sha512) => "HS512".into(),
        _ => return None,
    })
}

/// `importKey(format, keyData, algorithm, extractable, usages)`, done now.
fn import_key(args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if subtle_asym::is_asym_alg_name(&algorithm_name(&arg(args, 2), context)?) {
        return subtle_asym::import_key(args, context);
    }
    let format = arg_text(args, 0, context)?;
    let alg = key_alg(&arg(args, 2), context)?;
    let extractable = arg(args, 3).to_boolean();
    let usages = usages_of(&arg(args, 4), context)?;
    let bytes = match format.as_str() {
        "raw" => crate::encoding::bytes_of(&arg(args, 1), context)?
            .ok_or_else(|| type_error("importKey: the key data is not a BufferSource"))?,
        "jwk" => {
            let jwk = arg(args, 1);
            let kty = get(&jwk, "kty", context)?;
            if crate::print(&kty) != "oct" {
                return Err(dom_error(
                    context,
                    "DataError",
                    "importKey: only 'oct' JSON Web Keys are supported",
                ));
            }
            let k = text_of(&get(&jwk, "k", context)?, context)?;
            crate::encoding::unbase64(&k)
                .ok_or_else(|| dom_error(context, "DataError", "importKey: 'k' is not base64url"))?
        }
        other => {
            return Err(dom_error(
                context,
                "NotSupportedError",
                &format!("importKey: the '{other}' format is not supported"),
            ));
        }
    };
    if alg.is_aes() {
        check_aes_length(&bytes, context)?;
    }
    if matches!(alg, KeyAlg::Pbkdf2 | KeyAlg::Hkdf) && extractable {
        return Err(dom_error(
            context,
            "SyntaxError",
            "importKey: PBKDF2 and HKDF keys cannot be extractable",
        ));
    }
    make_key(alg, bytes, extractable, usages, context)
}

fn export_key(format: &str, key: &JsValue, context: &mut Context) -> JsResult<JsValue> {
    if subtle_asym::is_asym_crypto_key(key) {
        return subtle_asym::export_key(format, key, context);
    }
    let object = key
        .as_object()
        .ok_or_else(|| type_error("exportKey: not a CryptoKey"))?;
    let (alg, bytes, extractable, usages) = {
        let data = object
            .downcast_ref::<KeyData>()
            .ok_or_else(|| type_error("exportKey: not a CryptoKey"))?;
        (
            data.alg,
            data.bytes.clone(),
            data.extractable,
            data.usages.clone(),
        )
    };
    if !extractable {
        return Err(dom_error(
            context,
            "InvalidAccessError",
            "exportKey: the key is not extractable",
        ));
    }
    match format {
        "raw" => array_buffer(bytes, context),
        "jwk" => {
            let jwk = object_with_jwk(alg, &bytes, &usages, context)?;
            Ok(jwk.into())
        }
        other => Err(dom_error(
            context,
            "NotSupportedError",
            &format!("exportKey: the '{other}' format is not supported"),
        )),
    }
}

fn object_with_jwk(
    alg: KeyAlg,
    bytes: &[u8],
    usages: &[String],
    context: &mut Context,
) -> JsResult<JsObject> {
    let jwk = object(context);
    jwk.set(js_string!("kty"), js_text("oct"), false, context)?;
    jwk.set(
        js_string!("k"),
        js_text(&crate::encoding::base64(bytes, true)),
        false,
        context,
    )?;
    if let Some(name) = jwk_alg(alg, bytes.len()) {
        jwk.set(js_string!("alg"), js_text(&name), false, context)?;
    }
    jwk.set(js_string!("ext"), true, false, context)?;
    let ops: Vec<JsValue> = usages.iter().map(|u| js_text(u)).collect();
    let ops = array(context, ops);
    jwk.set(js_string!("key_ops"), ops, false, context)?;
    Ok(jwk)
}

/// How long a key of `algorithm` is, in bytes, when made by `generateKey` or `deriveKey`.
fn key_length(algorithm: &JsValue, alg: KeyAlg, context: &mut Context) -> JsResult<usize> {
    let length = number_member(algorithm, "length", context)?;
    match alg {
        KeyAlg::Hmac(hash) => Ok(length.map_or(hash.block_size(), |bits| bits as usize / 8)),
        alg if alg.is_aes() => match length {
            Some(bits) if [128., 192., 256.].contains(&bits) => Ok(bits as usize / 8),
            _ => Err(dom_error(
                context,
                "OperationError",
                "AES key length must be 128, 192 or 256 bits",
            )),
        },
        other => Err(not_supported(context, other.name())),
    }
}

fn derive_bits(
    algorithm: &JsValue,
    key: &JsValue,
    bits: usize,
    usage: &str,
    context: &mut Context,
) -> JsResult<Vec<u8>> {
    let name = algorithm_name(algorithm, context)?;
    let (alg, secret) = key_for(key, usage, context)?;
    same_alg(&name, alg, context)?;
    if !bits.is_multiple_of(8) {
        return Err(dom_error(
            context,
            "OperationError",
            "deriveBits: the length must be a multiple of 8",
        ));
    }
    let hash = hash_member(algorithm, context)?;
    let salt = buffer_member(algorithm, "salt", context)?.unwrap_or_default();
    match alg {
        KeyAlg::Pbkdf2 => {
            let iterations = number_member(algorithm, "iterations", context)?.unwrap_or(0.);
            if iterations < 1. {
                return Err(dom_error(
                    context,
                    "OperationError",
                    "PBKDF2: iterations must be at least 1",
                ));
            }
            Ok(pbkdf2(hash, &secret, &salt, iterations as u32, bits / 8))
        }
        KeyAlg::Hkdf => {
            let info = buffer_member(algorithm, "info", context)?.unwrap_or_default();
            hkdf(hash, &secret, &salt, &info, bits / 8).ok_or_else(|| {
                dom_error(
                    context,
                    "OperationError",
                    "HKDF: the length asked for is too long",
                )
            })
        }
        other => Err(not_supported(context, other.name())),
    }
}

/// `encrypt` and `decrypt` with an AES key.
fn aes_crypt(
    algorithm: &JsValue,
    key: &JsValue,
    data: &[u8],
    encrypt: bool,
    context: &mut Context,
) -> JsResult<Vec<u8>> {
    let name = algorithm_name(algorithm, context)?;
    let (alg, secret) = key_for(key, if encrypt { "encrypt" } else { "decrypt" }, context)?;
    same_alg(&name, alg, context)?;
    let aes = Aes::new(&secret).ok_or_else(|| dom_error(context, "DataError", "Bad AES key"))?;
    match alg {
        KeyAlg::AesGcm => {
            let iv = buffer_member(algorithm, "iv", context)?
                .ok_or_else(|| type_error("AES-GCM: iv is missing"))?;
            if iv.is_empty() {
                return Err(dom_error(
                    context,
                    "OperationError",
                    "AES-GCM: the iv is empty",
                ));
            }
            let aad = buffer_member(algorithm, "additionalData", context)?.unwrap_or_default();
            let tag_bits = number_member(algorithm, "tagLength", context)?.unwrap_or(128.);
            if ![32., 64., 96., 104., 112., 120., 128.].contains(&tag_bits) {
                return Err(dom_error(
                    context,
                    "OperationError",
                    "AES-GCM: bad tagLength",
                ));
            }
            let tag = tag_bits as usize / 8;
            if encrypt {
                Ok(gcm_seal(&secret, &iv, &aad, data, tag).expect("an AES key"))
            } else {
                gcm_open(&secret, &iv, &aad, data, tag).ok_or_else(|| {
                    dom_error(
                        context,
                        "OperationError",
                        "The operation failed for an operation-specific reason",
                    )
                })
            }
        }
        KeyAlg::AesCbc => {
            let iv = buffer_member(algorithm, "iv", context)?
                .ok_or_else(|| type_error("AES-CBC: iv is missing"))?;
            let mut iv: Block = iv.try_into().map_err(|_| {
                dom_error(
                    context,
                    "OperationError",
                    "AES-CBC: the iv must be 16 bytes",
                )
            })?;
            if encrypt {
                let mut padded = data.to_vec();
                pad(&mut padded);
                Ok(cbc_blocks(&aes, Some(&mut iv), &padded, true))
            } else {
                if data.is_empty() || !data.len().is_multiple_of(16) {
                    return Err(dom_error(
                        context,
                        "OperationError",
                        "AES-CBC: the data is not whole blocks",
                    ));
                }
                unpad(cbc_blocks(&aes, Some(&mut iv), data, false))
                    .ok_or_else(|| dom_error(context, "OperationError", "AES-CBC: bad padding"))
            }
        }
        KeyAlg::AesCtr => {
            let counter = buffer_member(algorithm, "counter", context)?
                .ok_or_else(|| type_error("AES-CTR: counter is missing"))?;
            let counter: Block = counter.try_into().map_err(|_| {
                dom_error(
                    context,
                    "OperationError",
                    "AES-CTR: the counter must be 16 bytes",
                )
            })?;
            let bits = number_member(algorithm, "length", context)?.unwrap_or(0.);
            if !(1. ..=128.).contains(&bits) {
                return Err(dom_error(
                    context,
                    "OperationError",
                    "AES-CTR: length must be between 1 and 128",
                ));
            }
            let mut out = data.to_vec();
            Ctr::new(aes, counter, bits as u32, false).apply(&mut out);
            Ok(out)
        }
        other => Err(not_supported(context, other.name())),
    }
}

/// Each `crypto.subtle` method answers a promise; this one settles it with what `op` gives.
macro_rules! subtle_method {
    ($name:literal, $length:literal, $op:expr) => {
        ($name, $length, |_, args, cx| {
            let op: fn(&[JsValue], &mut Context) -> JsResult<JsValue> = $op;
            let outcome = op(args, cx);
            crate::native::settled(outcome, cx)
        })
    };
}

const SUBTLE_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    subtle_method!("digest", 2, |args, cx| {
        let name = algorithm_name(&arg(args, 0), cx)?;
        let alg = match HashAlg::named(&name) {
            Some(alg) if alg != HashAlg::Md5 => alg,
            _ => return Err(not_supported(cx, &name)),
        };
        let data = crate::encoding::bytes_of(&arg(args, 1), cx)?
            .ok_or_else(|| type_error("digest: the data is not an ArrayBuffer or a view of one"))?;
        array_buffer(alg.digest(&data), cx)
    }),
    subtle_method!("importKey", 5, import_key),
    subtle_method!("exportKey", 2, |args, cx| {
        let format = arg_text(args, 0, cx)?;
        export_key(&format, &arg(args, 1), cx)
    }),
    subtle_method!("generateKey", 3, |args, cx| {
        let algorithm = arg(args, 0);
        if subtle_asym::is_asym_alg_name(&algorithm_name(&algorithm, cx)?) {
            return subtle_asym::generate_key(args, cx);
        }
        let alg = key_alg(&algorithm, cx)?;
        let length = key_length(&algorithm, alg, cx)?;
        let usages = usages_of(&arg(args, 2), cx)?;
        make_key(
            alg,
            random_bytes(length),
            arg(args, 1).to_boolean(),
            usages,
            cx,
        )
    }),
    subtle_method!("deriveBits", 3, |args, cx| {
        if let Some(out) = subtle_asym::try_derive_bits(args, cx)? {
            return Ok(out);
        }
        let bits = arg(args, 2).to_number(cx)? as usize;
        array_buffer(
            derive_bits(&arg(args, 0), &arg(args, 1), bits, "deriveBits", cx)?,
            cx,
        )
    }),
    subtle_method!("deriveKey", 5, |args, cx| {
        let target = arg(args, 2);
        let alg = key_alg(&target, cx)?;
        let length = key_length(&target, alg, cx)?;
        let base_key = arg(args, 1);
        let bytes = if subtle_asym::is_asym_crypto_key(&base_key) {
            subtle_asym::derive_bits(&arg(args, 0), &base_key, Some(length * 8), "deriveKey", cx)?
        } else {
            derive_bits(&arg(args, 0), &base_key, length * 8, "deriveKey", cx)?
        };
        make_key(
            alg,
            bytes,
            arg(args, 3).to_boolean(),
            usages_of(&arg(args, 4), cx)?,
            cx,
        )
    }),
    subtle_method!("encrypt", 3, |args, cx| {
        if subtle_asym::is_asym_crypto_key(&arg(args, 1)) {
            return subtle_asym::encrypt(args, cx);
        }
        let data = crate::encoding::bytes_of(&arg(args, 2), cx)?
            .ok_or_else(|| type_error("encrypt: the data is not a BufferSource"))?;
        let out = aes_crypt(&arg(args, 0), &arg(args, 1), &data, true, cx)?;
        array_buffer(out, cx)
    }),
    subtle_method!("decrypt", 3, |args, cx| {
        if subtle_asym::is_asym_crypto_key(&arg(args, 1)) {
            return subtle_asym::decrypt(args, cx);
        }
        let data = crate::encoding::bytes_of(&arg(args, 2), cx)?
            .ok_or_else(|| type_error("decrypt: the data is not a BufferSource"))?;
        let out = aes_crypt(&arg(args, 0), &arg(args, 1), &data, false, cx)?;
        array_buffer(out, cx)
    }),
    subtle_method!("sign", 3, |args, cx| {
        if subtle_asym::is_asym_crypto_key(&arg(args, 1)) {
            return subtle_asym::sign(args, cx);
        }
        let name = algorithm_name(&arg(args, 0), cx)?;
        let (alg, secret) = key_for(&arg(args, 1), "sign", cx)?;
        same_alg(&name, alg, cx)?;
        let KeyAlg::Hmac(hash) = alg else {
            return Err(not_supported(cx, &name));
        };
        let data = crate::encoding::bytes_of(&arg(args, 2), cx)?
            .ok_or_else(|| type_error("sign: the data is not a BufferSource"))?;
        array_buffer(Mac::once(hash, &secret, &data), cx)
    }),
    subtle_method!("verify", 4, |args, cx| {
        if subtle_asym::is_asym_crypto_key(&arg(args, 1)) {
            return subtle_asym::verify(args, cx);
        }
        let name = algorithm_name(&arg(args, 0), cx)?;
        let (alg, secret) = key_for(&arg(args, 1), "verify", cx)?;
        same_alg(&name, alg, cx)?;
        let KeyAlg::Hmac(hash) = alg else {
            return Err(not_supported(cx, &name));
        };
        let signature = crate::encoding::bytes_of(&arg(args, 2), cx)?
            .ok_or_else(|| type_error("verify: the signature is not a BufferSource"))?;
        let data = crate::encoding::bytes_of(&arg(args, 3), cx)?
            .ok_or_else(|| type_error("verify: the data is not a BufferSource"))?;
        Ok(same_bytes(&Mac::once(hash, &secret, &data), &signature).into())
    }),
    subtle_method!("wrapKey", 4, |args, cx| {
        let format = arg_text(args, 0, cx)?;
        let exported = export_key(&format, &arg(args, 1), cx)?;
        let bytes = if format == "jwk" {
            let json = cx.intrinsics().objects().json();
            let stringify = json.get(js_string!("stringify"), cx)?;
            let text = crate::call(cx, &stringify, &json.into(), &[exported])?;
            text_of(&text, cx)?.into_bytes()
        } else {
            crate::encoding::bytes_of(&exported, cx)?.unwrap_or_default()
        };
        let algorithm = arg(args, 3);
        let name = algorithm_name(&algorithm, cx)?;
        let out = if name == "AES-KW" {
            let (alg, kek) = key_for(&arg(args, 2), "wrapKey", cx)?;
            same_alg(&name, alg, cx)?;
            key_wrap(&kek, &bytes).ok_or_else(|| {
                dom_error(
                    cx,
                    "OperationError",
                    "AES-KW: the key must be a multiple of 8 bytes, at least 16",
                )
            })?
        } else {
            wrap_with_cipher(&algorithm, &arg(args, 2), &bytes, true, cx)?
        };
        array_buffer(out, cx)
    }),
    subtle_method!("unwrapKey", 7, |args, cx| {
        let format = arg_text(args, 0, cx)?;
        let wrapped = crate::encoding::bytes_of(&arg(args, 1), cx)?
            .ok_or_else(|| type_error("unwrapKey: the data is not a BufferSource"))?;
        let algorithm = arg(args, 3);
        let name = algorithm_name(&algorithm, cx)?;
        let bytes = if name == "AES-KW" {
            let (alg, kek) = key_for(&arg(args, 2), "unwrapKey", cx)?;
            same_alg(&name, alg, cx)?;
            key_unwrap(&kek, &wrapped).ok_or_else(|| {
                dom_error(
                    cx,
                    "OperationError",
                    "AES-KW: the wrapped key does not unwrap",
                )
            })?
        } else {
            wrap_with_cipher(&algorithm, &arg(args, 2), &wrapped, false, cx)?
        };
        let key_data: JsValue = if format == "jwk" {
            let json = cx.intrinsics().objects().json();
            let parse = json.get(js_string!("parse"), cx)?;
            crate::call(
                cx,
                &parse,
                &json.into(),
                &[js_text(&String::from_utf8_lossy(&bytes))],
            )?
        } else {
            JsUint8Array::from_iter(bytes, cx)?.into()
        };
        import_key(
            &[
                js_text(&format),
                key_data,
                arg(args, 4),
                arg(args, 5),
                arg(args, 6),
            ],
            cx,
        )
    }),
];

/// `wrapKey`/`unwrapKey` with an encryption algorithm (AES-GCM, AES-CBC, AES-CTR): the key's
/// bytes encrypted under the wrapping key, which must allow `wrapKey`/`unwrapKey`.
fn wrap_with_cipher(
    algorithm: &JsValue,
    key: &JsValue,
    data: &[u8],
    wrap: bool,
    context: &mut Context,
) -> JsResult<Vec<u8>> {
    let usage = if wrap { "wrapKey" } else { "unwrapKey" };
    let (alg, secret) = key_for(key, usage, context)?;
    // The same key, allowed to encrypt for this once.
    let usages = vec![if wrap {
        "encrypt".to_owned()
    } else {
        "decrypt".to_owned()
    }];
    let stand_in = make_key(alg, secret, false, usages, context)?;
    aes_crypt(algorithm, &stand_in, data, wrap, context)
}

/// The web's `crypto`: `getRandomValues`, `randomUUID`, `subtle`.
pub(super) fn web_crypto(context: &mut Context) -> JsResult<JsObject> {
    let crypto = object(context);
    if let Ok(prototype) = class_prototype(context, "Crypto") {
        crypto.set_prototype_in(Some(prototype), context.heap_mut());
    }
    let get_random_values = function(context, "getRandomValues", 1, |_, args, cx| {
        // Fills the typed array it is given and answers it.
        let array = arg(args, 0);
        let length = get(&array, "byteLength", cx)?;
        if !array.is_object() || length.is_undefined() {
            return Err(type_error("getRandomValues: not a typed array"));
        }
        if length.to_number(cx)? > 65536. {
            return Err(dom_error(
                cx,
                "QuotaExceededError",
                "getRandomValues: more than 65536 bytes asked for",
            ));
        }
        fill_random(&array, None, None, cx)?;
        Ok(array)
    });
    hidden(
        &crypto,
        js_string!("getRandomValues"),
        get_random_values,
        context,
    )?;
    let uuid = function(context, "randomUUID", 0, |_, _, _| {
        Ok(js_text(&random_uuid()))
    });
    hidden(&crypto, js_string!("randomUUID"), uuid, context)?;
    let subtle = object(context);
    if let Ok(prototype) = class_prototype(context, "SubtleCrypto") {
        subtle.set_prototype_in(Some(prototype), context.heap_mut());
    }
    methods(context, &subtle, SUBTLE_METHODS)?;
    crypto.set(js_string!("subtle"), subtle, false, context)?;
    Ok(crypto)
}

fn class_prototype(context: &mut Context, name: &str) -> JsResult<JsObject> {
    let class = crate::native::global(context, name)?;
    get(&class, "prototype", context)?
        .as_object()
        .ok_or_else(|| type_error(format!("{name} is not a class")))
}

/// The web's classes that cannot be made from script — `Crypto`, `SubtleCrypto`, `CryptoKey` —
/// for `instanceof`.
pub(super) fn make_illegal_class(context: &mut Context, name: &str) -> JsResult<JsValue> {
    let (class, _) = crate::native::class(
        context,
        crate::native::ClassSpec {
            name,
            init: |_, _, _| Err(type_error("Illegal constructor")),
            ..Default::default()
        },
    )?;
    Ok(class.into())
}

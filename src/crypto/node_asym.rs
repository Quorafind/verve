//! Node `node:crypto` asymmetric bindings: `KeyObject` (public/private), `createPublicKey`,
//! `createPrivateKey`, `createSign`/`Sign`, `createVerify`/`Verify`, `sign`, `verify`,
//! `generateKeyPairSync`/`generateKeyPair`, `publicEncrypt`, `privateDecrypt`, `diffieHellman`,
//! and `createECDH`.

use std::cell::RefCell;

use boa_engine::{
    Context, Finalize, JsBigInt, JsData, JsObject, JsResult, JsString, JsValue, Trace, js_string,
    native_function::NativeFunctionPointer,
};
use p256::elliptic_curve::sec1::ToEncodedPoint as _;
use rsa::traits::PublicKeyParts as _;

use super::encrypted::{EncCipher, encrypt_legacy_pem, encrypt_pkcs8_der};
use super::keys::{
    AsymKey, Curve, encode_pem, key_from_jwk, key_to_jwk_fields, parse_private_bytes,
    parse_public_bytes,
};
use super::ops::{
    RsaEncPadding, RsaPrivEncPadding, RsaSignPadding, derive_shared_secret, generate_ec,
    generate_ed25519, generate_rsa, generate_x25519, rsa_decrypt, rsa_encrypt, rsa_private_encrypt,
    rsa_public_decrypt, sign_asymmetric, verify_asymmetric,
};
use super::subtle_asym::AsymCryptoKey;
use super::{
    HashAlg, KeyData, SecretKey, answer_later, bytes_out, data_bytes, emitter_prototype,
    hash_alg_arg, make_secret, maker, number_member, same_bytes, secret_of,
};
use crate::native::{
    arg, arg_text, array, coded_error, get, js_text, methods, object, text_of, type_error,
};

const RSA_PKCS1_PADDING: i32 = 1;
const RSA_NO_PADDING: i32 = 3;
const RSA_PKCS1_OAEP_PADDING: i32 = 4;
const RSA_PKCS1_PSS_PADDING: i32 = 6;
const RSA_PSS_SALTLEN_DIGEST: i64 = -1;

/// Native storage for a public or private `crypto.KeyObject`.
#[derive(Trace, Finalize, JsData)]
pub(super) struct AsymKeyObject {
    #[unsafe_ignore_trace]
    pub(super) key: AsymKey,
}

pub(super) fn asym_key_of(value: &JsValue) -> Option<AsymKey> {
    let obj = value.as_object()?;
    let data = obj.downcast_ref::<AsymKeyObject>()?;
    Some(data.key.clone())
}

fn key_object_prototype(context: &mut Context) -> Option<JsObject> {
    crate::modules::node_module(context, "crypto")
        .and_then(|crypto| get(&crypto, "KeyObject", context))
        .and_then(|class| get(&class, "prototype", context))
        .ok()
        .and_then(|p| p.as_object())
}

fn biguint_to_u64(n: &rsa::BigUint) -> u64 {
    let bytes = n.to_bytes_be();
    if bytes.len() > 8 {
        return 65537;
    }
    let mut out = 0u64;
    for b in bytes {
        out = (out << 8) | (b as u64);
    }
    out
}

pub(super) fn make_asym_key_object(key: AsymKey, context: &mut Context) -> JsResult<JsValue> {
    let prototype = key_object_prototype(context);
    let kind = key.kind_str();
    let asym_type = key.node_type();
    let details = object(context);
    match &key {
        AsymKey::RsaPrivate(sk) => {
            details.set(js_string!("modulusLength"), sk.size() * 8, false, context)?;
            details.set(
                js_string!("publicExponent"),
                JsBigInt::from(biguint_to_u64(sk.e())),
                false,
                context,
            )?;
        }
        AsymKey::RsaPublic(pk) => {
            details.set(js_string!("modulusLength"), pk.size() * 8, false, context)?;
            details.set(
                js_string!("publicExponent"),
                JsBigInt::from(biguint_to_u64(pk.e())),
                false,
                context,
            )?;
        }
        AsymKey::P256Private(_) | AsymKey::P256Public(_) => {
            details.set(
                js_string!("namedCurve"),
                js_text("prime256v1"),
                false,
                context,
            )?;
        }
        AsymKey::P384Private(_) | AsymKey::P384Public(_) => {
            details.set(
                js_string!("namedCurve"),
                js_text("secp384r1"),
                false,
                context,
            )?;
        }
        _ => {}
    }
    let obj =
        JsObject::from_proto_and_data_in(prototype, AsymKeyObject { key }, context.heap_mut());
    obj.set(js_string!("type"), js_text(kind), false, context)?;
    obj.set(
        js_string!("asymmetricKeyType"),
        js_text(asym_type),
        false,
        context,
    )?;
    obj.set(js_string!("asymmetricKeyDetails"), details, false, context)?;
    Ok(obj.into())
}

pub(super) fn jwk_object_from_key(key: &AsymKey, context: &mut Context) -> JsResult<JsObject> {
    let fields = key_to_jwk_fields(key)
        .map_err(|m| coded_error(context, &m, "ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE"))?;
    let jwk = object(context);
    for (k, v) in fields {
        jwk.set(JsString::from(k), js_text(&v), false, context)?;
    }
    Ok(jwk)
}

pub(super) fn key_from_jwk_object(jwk: &JsValue, context: &mut Context) -> Result<AsymKey, String> {
    let mut fields = std::collections::HashMap::<String, String>::new();
    for name in [
        "kty", "crv", "x", "y", "d", "n", "e", "p", "q", "dp", "dq", "qi",
    ] {
        if let Ok(val) = get(jwk, name, context)
            && let Some(s) = val.as_string()
        {
            fields.insert(name.to_owned(), s.to_std_string_escaped());
        }
    }
    key_from_jwk(|k| fields.get(k).cloned())
}

pub(super) fn export_asym_key(
    key: &AsymKey,
    options: &JsValue,
    context: &mut Context,
) -> JsResult<JsValue> {
    let format = opt_str(options, "format", context)?.unwrap_or_else(|| "pem".to_owned());
    let key_type = opt_str(options, "type", context)?;
    let cipher_name = opt_str(options, "cipher", context)?;
    let passphrase = opt_bytes(options, "passphrase", context)?;
    if format == "jwk" {
        return Ok(jwk_object_from_key(key, context)?.into());
    }
    let (der, pem_label, resolved_type) = if key.is_private() {
        let resolved = key_type.as_deref().unwrap_or("pkcs8");
        match resolved {
            "pkcs8" => (key.to_pkcs8_der(), "PRIVATE KEY", "pkcs8"),
            "pkcs1" => (key.to_pkcs1_der(), "RSA PRIVATE KEY", "pkcs1"),
            "sec1" => (key.to_sec1_der(), "EC PRIVATE KEY", "sec1"),
            other => {
                return Err(coded_error(
                    context,
                    &format!("unsupported private key export type: {other}"),
                    "ERR_INVALID_ARG_VALUE",
                ));
            }
        }
    } else {
        let resolved = key_type.as_deref().unwrap_or("spki");
        match resolved {
            "spki" => (key.to_spki_der(), "PUBLIC KEY", "spki"),
            "pkcs1" => (key.to_pkcs1_der(), "RSA PUBLIC KEY", "pkcs1"),
            other => {
                return Err(coded_error(
                    context,
                    &format!("unsupported public key export type: {other}"),
                    "ERR_INVALID_ARG_VALUE",
                ));
            }
        }
    };
    let der = der.map_err(|m| coded_error(context, &m, "ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE"))?;
    if cipher_name.is_some() || passphrase.is_some() {
        if !key.is_private() {
            return Err(coded_error(
                context,
                "cannot encrypt a public key",
                "ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE",
            ));
        }
        let Some(cname) = cipher_name else {
            return Err(coded_error(
                context,
                "passphrase requires a cipher option",
                "ERR_INVALID_ARG_VALUE",
            ));
        };
        let Some(pass) = passphrase else {
            return Err(coded_error(
                context,
                "cipher requires a passphrase option",
                "ERR_INVALID_ARG_VALUE",
            ));
        };
        let cipher = EncCipher::from_name(&cname).ok_or_else(|| {
            coded_error(
                context,
                &format!("Unknown cipher: {cname}"),
                "ERR_CRYPTO_UNKNOWN_CIPHER",
            )
        })?;
        return match (resolved_type, format.as_str()) {
            ("pkcs8", "der") => {
                let enc = encrypt_pkcs8_der(&der, cipher, &pass)
                    .map_err(|m| coded_error(context, &m, "ERR_CRYPTO_OPERATION_FAILED"))?;
                crate::encoding::make_buffer(context, enc)
            }
            ("pkcs8", "pem") => {
                let enc = encrypt_pkcs8_der(&der, cipher, &pass)
                    .map_err(|m| coded_error(context, &m, "ERR_CRYPTO_OPERATION_FAILED"))?;
                Ok(js_text(&encode_pem("ENCRYPTED PRIVATE KEY", &enc)))
            }
            ("pkcs1" | "sec1", "pem") => {
                let pem = encrypt_legacy_pem(pem_label, &der, cipher, &pass)
                    .map_err(|m| coded_error(context, &m, "ERR_CRYPTO_OPERATION_FAILED"))?;
                Ok(js_text(&pem))
            }
            (_, "der") => Err(coded_error(
                context,
                "encrypted DER export is only supported for pkcs8",
                "ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE",
            )),
            (_, other) => Err(coded_error(
                context,
                &format!("unsupported key export format: {other}"),
                "ERR_INVALID_ARG_VALUE",
            )),
        };
    }
    match format.as_str() {
        "der" => crate::encoding::make_buffer(context, der),
        "pem" => Ok(js_text(&encode_pem(pem_label, &der))),
        other => Err(coded_error(
            context,
            &format!("unsupported key export format: {other}"),
            "ERR_INVALID_ARG_VALUE",
        )),
    }
}

pub(super) fn key_object_export(
    this: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    if let Some(bytes) = secret_of(this) {
        let format = get(&arg(args, 0), "format", cx)?;
        if crate::print(&format) == "jwk" {
            let jwk = object(cx);
            jwk.set(js_string!("kty"), js_text("oct"), false, cx)?;
            jwk.set(
                js_string!("k"),
                js_text(&crate::encoding::base64(&bytes, true)),
                false,
                cx,
            )?;
            return Ok(jwk.into());
        }
        return crate::encoding::make_buffer(cx, bytes);
    }
    if let Some(key) = asym_key_of(this) {
        return export_asym_key(&key, &arg(args, 0), cx);
    }
    Err(type_error("not a KeyObject"))
}

pub(super) fn key_object_equals(
    this: &JsValue,
    args: &[JsValue],
    _: &mut Context,
) -> JsResult<JsValue> {
    let other = arg(args, 0);
    if let Some(a) = secret_of(this) {
        return Ok(secret_of(&other).is_some_and(|b| same_bytes(&a, &b)).into());
    }
    if let (Some(a), Some(b)) = (asym_key_of(this), asym_key_of(&other)) {
        let same = a.is_private() == b.is_private()
            && a.canonical_bytes()
                .ok()
                .zip(b.canonical_bytes().ok())
                .is_some_and(|(x, y)| same_bytes(&x, &y));
        return Ok(same.into());
    }
    Ok(false.into())
}

pub(super) fn key_object_from(
    _: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let key = arg(args, 0);
    if let Some(obj) = key.as_object() {
        if let Some(sym) = obj.downcast_ref::<KeyData>() {
            return make_secret(sym.bytes.clone(), cx);
        }
        if let Some(asym) = obj.downcast_ref::<AsymCryptoKey>() {
            return make_asym_key_object(asym.key.clone(), cx);
        }
        if obj.downcast_ref::<SecretKey>().is_some()
            || obj.downcast_ref::<AsymKeyObject>().is_some()
        {
            return Ok(key);
        }
    }
    Err(type_error(
        "The \"key\" argument must be an instance of CryptoKey",
    ))
}

fn opt_str(val: &JsValue, name: &str, context: &mut Context) -> JsResult<Option<String>> {
    if !val.is_object() {
        return Ok(None);
    }
    let prop = get(val, name, context)?;
    if prop.is_undefined() || prop.is_null() {
        return Ok(None);
    }
    Ok(Some(text_of(&prop, context)?))
}

fn opt_bytes(val: &JsValue, name: &str, context: &mut Context) -> JsResult<Option<Vec<u8>>> {
    if !val.is_object() {
        return Ok(None);
    }
    let prop = get(val, name, context)?;
    if prop.is_undefined() || prop.is_null() {
        return Ok(None);
    }
    Ok(Some(data_bytes(&prop, &JsValue::undefined(), context)?))
}

fn parse_key_input(input: &JsValue, private: bool, context: &mut Context) -> JsResult<AsymKey> {
    if let Some(existing) = asym_key_of(input) {
        if private && !existing.is_private() {
            return Err(coded_error(
                context,
                "Expected a private key",
                "ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE",
            ));
        }
        return if private {
            Ok(existing)
        } else {
            existing
                .to_public()
                .map_err(|m| coded_error(context, &m, "ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE"))
        };
    }
    if input.is_object()
        && !input.is_string()
        && crate::encoding::bytes_of(input, context)?.is_none()
    {
        let inner = get(input, "key", context)?;
        if !inner.is_undefined() {
            let format = opt_str(input, "format", context)?;
            let key_type = opt_str(input, "type", context)?;
            if format.as_deref() == Some("jwk") {
                let parsed = key_from_jwk_object(&inner, context)
                    .map_err(|m| coded_error(context, &m, "ERR_CRYPTO_INVALID_JWK"))?;
                if private && !parsed.is_private() {
                    return Err(coded_error(
                        context,
                        "Expected a private JWK",
                        "ERR_CRYPTO_INVALID_JWK",
                    ));
                }
                return if private {
                    Ok(parsed)
                } else {
                    parsed
                        .to_public()
                        .map_err(|m| coded_error(context, &m, "ERR_CRYPTO_INVALID_JWK"))
                };
            }
            if let Some(existing) = asym_key_of(&inner) {
                return if private {
                    if !existing.is_private() {
                        return Err(coded_error(
                            context,
                            "Expected a private key",
                            "ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE",
                        ));
                    }
                    Ok(existing)
                } else {
                    existing
                        .to_public()
                        .map_err(|m| coded_error(context, &m, "ERR_CRYPTO_INVALID_KEY_OBJECT_TYPE"))
                };
            }
            let enc = get(input, "encoding", context)?;
            let passphrase = opt_bytes(input, "passphrase", context)?;
            let bytes = data_bytes(&inner, &enc, context)?;
            return if private {
                parse_private_bytes(
                    &bytes,
                    format.as_deref(),
                    key_type.as_deref(),
                    passphrase.as_deref(),
                )
            } else {
                parse_public_bytes(
                    &bytes,
                    format.as_deref(),
                    key_type.as_deref(),
                    passphrase.as_deref(),
                )
            }
            .map_err(|m| coded_error(context, &m, "ERR_OSSL_UNSUPPORTED"));
        }
    }
    let bytes = data_bytes(input, &JsValue::undefined(), context)?;
    if private {
        parse_private_bytes(&bytes, None, None, None)
    } else {
        parse_public_bytes(&bytes, None, None, None)
    }
    .map_err(|m| coded_error(context, &m, "ERR_OSSL_UNSUPPORTED"))
}

fn sign_options(key_arg: &JsValue, context: &mut Context) -> JsResult<(RsaSignPadding, bool)> {
    let mut rsa_padding = RsaSignPadding::Pkcs1v15;
    let mut p1363 = false;
    if key_arg.is_object()
        && !key_arg.is_string()
        && asym_key_of(key_arg).is_none()
        && crate::encoding::bytes_of(key_arg, context)?.is_none()
    {
        if let Some(pad) = number_member(key_arg, "padding", context)?
            && pad as i32 == RSA_PKCS1_PSS_PADDING
        {
            let salt_len = number_member(key_arg, "saltLength", context)?
                .map(|n| n as i64)
                .and_then(|n| {
                    if n == RSA_PSS_SALTLEN_DIGEST || n < 0 {
                        None
                    } else {
                        Some(n as usize)
                    }
                });
            rsa_padding = RsaSignPadding::Pss { salt_len };
        }
        if let Some(dsa) = opt_str(key_arg, "dsaEncoding", context)? {
            p1363 = dsa.eq_ignore_ascii_case("ieee-p1363");
        }
    }
    Ok((rsa_padding, p1363))
}

// ─── createPublicKey / createPrivateKey ─────────────────────────────────────────────────────

pub(super) fn create_public_key(
    _: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let key = parse_key_input(&arg(args, 0), false, cx)?;
    make_asym_key_object(key, cx)
}

pub(super) fn create_private_key(
    _: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let key = parse_key_input(&arg(args, 0), true, cx)?;
    make_asym_key_object(key, cx)
}

// ─── createSign / Sign & createVerify / Verify ──────────────────────────────────────────────

#[derive(Trace, Finalize, JsData)]
struct SignVerifyState {
    #[unsafe_ignore_trace]
    alg: HashAlg,
    #[unsafe_ignore_trace]
    buf: RefCell<Vec<u8>>,
}

fn sv_update(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let bytes = data_bytes(&arg(args, 0), &arg(args, 1), cx)?;
    let obj = this
        .as_object()
        .ok_or_else(|| type_error("not a Sign/Verify object"))?;
    let state = obj
        .downcast_ref::<SignVerifyState>()
        .ok_or_else(|| type_error("not a Sign/Verify object"))?;
    state.buf.borrow_mut().extend_from_slice(&bytes);
    Ok(this.clone())
}

const SIGN_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("update", 2, sv_update),
    ("write", 2, |this, args, cx| {
        sv_update(this, args, cx)?;
        Ok(true.into())
    }),
    ("end", 2, |this, args, cx| {
        if !arg(args, 0).is_undefined() && !arg(args, 0).is_callable() {
            sv_update(this, args, cx)?;
        }
        Ok(this.clone())
    }),
    ("sign", 2, |this, args, cx| {
        let key_arg = arg(args, 0);
        let key = parse_key_input(&key_arg, true, cx)?;
        let (rsa_padding, p1363) = sign_options(&key_arg, cx)?;
        let (alg, data) = {
            let obj = this
                .as_object()
                .ok_or_else(|| type_error("not a Sign object"))?;
            let state = obj
                .downcast_ref::<SignVerifyState>()
                .ok_or_else(|| type_error("not a Sign object"))?;
            (state.alg, state.buf.borrow().clone())
        };
        let sig = sign_asymmetric(&key, Some(alg), &data, rsa_padding, p1363)
            .map_err(|m| coded_error(cx, &m, "ERR_CRYPTO_SIGN_KEY_REQUIRED"))?;
        bytes_out(sig, &arg(args, 1), cx)
    }),
];

const VERIFY_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("update", 2, sv_update),
    ("write", 2, |this, args, cx| {
        sv_update(this, args, cx)?;
        Ok(true.into())
    }),
    ("end", 2, |this, args, cx| {
        if !arg(args, 0).is_undefined() && !arg(args, 0).is_callable() {
            sv_update(this, args, cx)?;
        }
        Ok(this.clone())
    }),
    ("verify", 3, |this, args, cx| {
        let key_arg = arg(args, 0);
        let key = parse_key_input(&key_arg, false, cx)?;
        let (rsa_padding, p1363) = sign_options(&key_arg, cx)?;
        let sig = data_bytes(&arg(args, 1), &arg(args, 2), cx)?;
        let (alg, data) = {
            let obj = this
                .as_object()
                .ok_or_else(|| type_error("not a Verify object"))?;
            let state = obj
                .downcast_ref::<SignVerifyState>()
                .ok_or_else(|| type_error("not a Verify object"))?;
            (state.alg, state.buf.borrow().clone())
        };
        let ok = verify_asymmetric(&key, Some(alg), &data, &sig, rsa_padding, p1363)
            .map_err(|m| coded_error(cx, &m, "ERR_CRYPTO_SIGN_KEY_REQUIRED"))?;
        Ok(ok.into())
    }),
];

pub(super) fn install_classes(context: &mut Context, module: &JsObject) -> JsResult<()> {
    let sign_proto = emitter_prototype(context, SIGN_METHODS)?;
    maker(
        context,
        module,
        ("createSign", "Sign"),
        &sign_proto,
        |_, args, prototype, cx| {
            let alg = hash_alg_arg(&arg(args, 0), cx)?;
            let obj = JsObject::from_proto_and_data_in(
                Some(prototype.clone()),
                SignVerifyState {
                    alg,
                    buf: RefCell::new(Vec::new()),
                },
                cx.heap_mut(),
            );
            Ok(obj.into())
        },
    )?;
    let verify_proto = emitter_prototype(context, VERIFY_METHODS)?;
    maker(
        context,
        module,
        ("createVerify", "Verify"),
        &verify_proto,
        |_, args, prototype, cx| {
            let alg = hash_alg_arg(&arg(args, 0), cx)?;
            let obj = JsObject::from_proto_and_data_in(
                Some(prototype.clone()),
                SignVerifyState {
                    alg,
                    buf: RefCell::new(Vec::new()),
                },
                cx.heap_mut(),
            );
            Ok(obj.into())
        },
    )?;
    Ok(())
}

// ─── One-shot crypto.sign / crypto.verify ───────────────────────────────────────────────────

pub(super) fn one_shot_sign(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let alg_val = arg(args, 0);
    let hash = if alg_val.is_null_or_undefined() {
        None
    } else {
        Some(hash_alg_arg(&alg_val, cx)?)
    };
    let data = data_bytes(&arg(args, 1), &JsValue::undefined(), cx)?;
    let key_arg = arg(args, 2);
    let callback = args.get(3).filter(|c| c.is_callable()).cloned();
    let outcome = parse_key_input(&key_arg, true, cx).and_then(|key| {
        let (pad, p1363) = sign_options(&key_arg, cx)?;
        let sig = sign_asymmetric(&key, hash, &data, pad, p1363)
            .map_err(|m| coded_error(cx, &m, "ERR_CRYPTO_SIGN_KEY_REQUIRED"))?;
        crate::encoding::make_buffer(cx, sig)
    });
    match callback {
        Some(cb) => answer_later(&cb, outcome, cx),
        None => outcome,
    }
}

pub(super) fn one_shot_verify(
    _: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let alg_val = arg(args, 0);
    let hash = if alg_val.is_null_or_undefined() {
        None
    } else {
        Some(hash_alg_arg(&alg_val, cx)?)
    };
    let data = data_bytes(&arg(args, 1), &JsValue::undefined(), cx)?;
    let key_arg = arg(args, 2);
    let sig = data_bytes(&arg(args, 3), &JsValue::undefined(), cx)?;
    let callback = args.get(4).filter(|c| c.is_callable()).cloned();
    let outcome = parse_key_input(&key_arg, false, cx).and_then(|key| {
        let (pad, p1363) = sign_options(&key_arg, cx)?;
        let ok = verify_asymmetric(&key, hash, &data, &sig, pad, p1363)
            .map_err(|m| coded_error(cx, &m, "ERR_CRYPTO_SIGN_KEY_REQUIRED"))?;
        Ok(JsValue::from(ok))
    });
    match callback {
        Some(cb) => answer_later(&cb, outcome, cx),
        None => outcome,
    }
}

// ─── generateKeyPairSync / generateKeyPair ──────────────────────────────────────────────────

fn do_generate_key_pair(
    kind: &str,
    options: &JsValue,
    cx: &mut Context,
) -> JsResult<(JsValue, JsValue)> {
    let (pub_key, priv_key) = match kind.to_ascii_lowercase().as_str() {
        "rsa" | "rsa-pss" => {
            let bits = number_member(options, "modulusLength", cx)?.unwrap_or(2048.) as usize;
            let exp = number_member(options, "publicExponent", cx)?.unwrap_or(65537.) as u64;
            generate_rsa(bits, exp).map_err(|m| coded_error(cx, &m, "ERR_INVALID_ARG_VALUE"))?
        }
        "ec" => {
            let curve_name = opt_str(options, "namedCurve", cx)?.ok_or_else(|| {
                coded_error(cx, "EC requires namedCurve", "ERR_INVALID_ARG_VALUE")
            })?;
            let curve = Curve::named(&curve_name).ok_or_else(|| {
                coded_error(
                    cx,
                    &format!("unsupported curve: {curve_name}"),
                    "ERR_CRYPTO_INVALID_CURVE",
                )
            })?;
            generate_ec(curve)
        }
        "ed25519" => {
            generate_ed25519().map_err(|m| coded_error(cx, &m, "ERR_CRYPTO_OPERATION_FAILED"))?
        }
        "x25519" => {
            generate_x25519().map_err(|m| coded_error(cx, &m, "ERR_CRYPTO_OPERATION_FAILED"))?
        }
        other => {
            return Err(coded_error(
                cx,
                &format!("Unsupported key type: {other}"),
                "ERR_INVALID_ARG_VALUE",
            ));
        }
    };
    let pub_enc = if options.is_object() {
        get(options, "publicKeyEncoding", cx)?
    } else {
        JsValue::undefined()
    };
    let priv_enc = if options.is_object() {
        get(options, "privateKeyEncoding", cx)?
    } else {
        JsValue::undefined()
    };
    let pub_out = if pub_enc.is_object() {
        export_asym_key(&pub_key, &pub_enc, cx)?
    } else {
        make_asym_key_object(pub_key, cx)?
    };
    let priv_out = if priv_enc.is_object() {
        export_asym_key(&priv_key, &priv_enc, cx)?
    } else {
        make_asym_key_object(priv_key, cx)?
    };
    Ok((pub_out, priv_out))
}

pub(super) fn generate_key_pair_sync(
    _: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let kind = arg_text(args, 0, cx)?;
    let (pub_out, priv_out) = do_generate_key_pair(&kind, &arg(args, 1), cx)?;
    let pair = object(cx);
    pair.set(js_string!("publicKey"), pub_out, false, cx)?;
    pair.set(js_string!("privateKey"), priv_out, false, cx)?;
    Ok(pair.into())
}

pub(super) fn generate_key_pair(
    _: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let kind = arg_text(args, 0, cx)?;
    let (options, callback) = if arg(args, 1).is_callable() {
        (JsValue::undefined(), arg(args, 1))
    } else {
        (arg(args, 1), arg(args, 2))
    };
    if !callback.is_callable() {
        return Err(coded_error(
            cx,
            "The \"callback\" argument must be of type function",
            "ERR_INVALID_ARG_TYPE",
        ));
    }
    let cb_args = match do_generate_key_pair(&kind, &options, cx) {
        Ok((pub_out, priv_out)) => vec![JsValue::null(), pub_out, priv_out],
        Err(err) => vec![err.into_opaque(cx)?],
    };
    crate::microtask(cx, callback, cb_args);
    Ok(JsValue::undefined())
}

// ─── publicEncrypt / privateDecrypt ─────────────────────────────────────────────────────────

fn enc_options(key_arg: &JsValue, cx: &mut Context) -> JsResult<(RsaEncPadding, Option<Vec<u8>>)> {
    let mut padding = RSA_PKCS1_OAEP_PADDING;
    let mut oaep_hash = HashAlg::Sha1;
    let mut label = None;
    if key_arg.is_object()
        && !key_arg.is_string()
        && asym_key_of(key_arg).is_none()
        && crate::encoding::bytes_of(key_arg, cx)?.is_none()
    {
        if let Some(p) = number_member(key_arg, "padding", cx)? {
            padding = p as i32;
        }
        if let Some(h) = opt_str(key_arg, "oaepHash", cx)? {
            oaep_hash = HashAlg::named(&h).ok_or_else(|| {
                coded_error(
                    cx,
                    &format!("Digest method not supported: {h}"),
                    "ERR_CRYPTO_INVALID_DIGEST",
                )
            })?;
        }
        let lbl_val = get(key_arg, "oaepLabel", cx)?;
        if !lbl_val.is_undefined() && !lbl_val.is_null() {
            label = crate::encoding::bytes_of(&lbl_val, cx)?;
        }
    }
    let scheme = match padding {
        RSA_PKCS1_PADDING => RsaEncPadding::Pkcs1v15,
        RSA_PKCS1_OAEP_PADDING => RsaEncPadding::Oaep { hash: oaep_hash },
        other => {
            return Err(coded_error(
                cx,
                &format!("unsupported RSA padding: {other}"),
                "ERR_INVALID_ARG_VALUE",
            ));
        }
    };
    Ok((scheme, label))
}

pub(super) fn public_encrypt(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let key_arg = arg(args, 0);
    let key = parse_key_input(&key_arg, false, cx)?;
    let (scheme, label) = enc_options(&key_arg, cx)?;
    let data = data_bytes(&arg(args, 1), &JsValue::undefined(), cx)?;
    let out = rsa_encrypt(&key, &data, scheme, label.as_deref())
        .map_err(|m| coded_error(cx, &m, "ERR_OSSL_RSA_DATA_TOO_LARGE_FOR_KEY_SIZE"))?;
    crate::encoding::make_buffer(cx, out)
}

pub(super) fn private_decrypt(
    _: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let key_arg = arg(args, 0);
    let key = parse_key_input(&key_arg, true, cx)?;
    let (scheme, label) = enc_options(&key_arg, cx)?;
    let data = data_bytes(&arg(args, 1), &JsValue::undefined(), cx)?;
    let out = rsa_decrypt(&key, &data, scheme, label.as_deref())
        .map_err(|m| coded_error(cx, &m, "ERR_OSSL_RSA_OAEP_DECODING_ERROR"))?;
    crate::encoding::make_buffer(cx, out)
}

fn priv_enc_padding(key_arg: &JsValue, cx: &mut Context) -> JsResult<RsaPrivEncPadding> {
    let mut padding = RSA_PKCS1_PADDING;
    if key_arg.is_object()
        && !key_arg.is_string()
        && asym_key_of(key_arg).is_none()
        && crate::encoding::bytes_of(key_arg, cx)?.is_none()
        && let Some(p) = number_member(key_arg, "padding", cx)?
    {
        padding = p as i32;
    }
    match padding {
        RSA_PKCS1_PADDING => Ok(RsaPrivEncPadding::Pkcs1v15),
        RSA_NO_PADDING => Ok(RsaPrivEncPadding::NoPadding),
        other => Err(coded_error(
            cx,
            &format!("unsupported RSA padding: {other}"),
            "ERR_INVALID_ARG_VALUE",
        )),
    }
}

pub(super) fn private_encrypt(
    _: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let key_arg = arg(args, 0);
    let key = parse_key_input(&key_arg, true, cx)?;
    let padding = priv_enc_padding(&key_arg, cx)?;
    let data = data_bytes(&arg(args, 1), &JsValue::undefined(), cx)?;
    let out = rsa_private_encrypt(&key, &data, padding)
        .map_err(|m| coded_error(cx, &m, "ERR_OSSL_RSA_DATA_TOO_LARGE_FOR_KEY_SIZE"))?;
    crate::encoding::make_buffer(cx, out)
}

pub(super) fn public_decrypt(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let key_arg = arg(args, 0);
    let key = parse_key_input(&key_arg, false, cx)?;
    let padding = priv_enc_padding(&key_arg, cx)?;
    let data = data_bytes(&arg(args, 1), &JsValue::undefined(), cx)?;
    let out = rsa_public_decrypt(&key, &data, padding)
        .map_err(|m| coded_error(cx, &m, "ERR_OSSL_RSA_PADDING_CHECK_FAILED"))?;
    crate::encoding::make_buffer(cx, out)
}

// ─── diffieHellman & createECDH ─────────────────────────────────────────────────────────────

pub(super) fn diffie_hellman(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let opts = arg(args, 0);
    let priv_key = parse_key_input(&get(&opts, "privateKey", cx)?, true, cx)?;
    let pub_key = parse_key_input(&get(&opts, "publicKey", cx)?, false, cx)?;
    let secret = derive_shared_secret(&priv_key, &pub_key)
        .map_err(|m| coded_error(cx, &m, "ERR_CRYPTO_ECDH_INVALID_PUBLIC_KEY"))?;
    crate::encoding::make_buffer(cx, secret)
}

#[derive(Trace, Finalize, JsData)]
struct EcdhState {
    #[unsafe_ignore_trace]
    curve: Curve,
    #[unsafe_ignore_trace]
    key: RefCell<Option<AsymKey>>,
}

fn ecdh_public_bytes(key: &AsymKey, compressed: bool) -> Result<Vec<u8>, String> {
    match key {
        AsymKey::P256Private(sk) => Ok(sk
            .public_key()
            .to_encoded_point(compressed)
            .as_bytes()
            .to_vec()),
        AsymKey::P384Private(sk) => Ok(sk
            .public_key()
            .to_encoded_point(compressed)
            .as_bytes()
            .to_vec()),
        _ => Err("ECDH key not initialized".to_owned()),
    }
}

fn ecdh_private_bytes(key: &AsymKey) -> Result<Vec<u8>, String> {
    match key {
        AsymKey::P256Private(sk) => Ok(sk.to_bytes().to_vec()),
        AsymKey::P384Private(sk) => Ok(sk.to_bytes().to_vec()),
        _ => Err("ECDH key not initialized".to_owned()),
    }
}

const ECDH_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("generateKeys", 2, |this, args, cx| {
        let compressed = opt_str_val(&arg(args, 1), cx)?.is_some_and(|s| s == "compressed");
        let bytes = {
            let obj = this.as_object().ok_or_else(|| type_error("not an ECDH"))?;
            let state = obj
                .downcast_ref::<EcdhState>()
                .ok_or_else(|| type_error("not an ECDH"))?;
            let (_, priv_key) = generate_ec(state.curve);
            let pub_bytes = ecdh_public_bytes(&priv_key, compressed)
                .map_err(|m| coded_error(cx, &m, "ERR_CRYPTO_ECDH_INVALID_PUBLIC_KEY"))?;
            *state.key.borrow_mut() = Some(priv_key);
            pub_bytes
        };
        bytes_out(bytes, &arg(args, 0), cx)
    }),
    ("getPublicKey", 2, |this, args, cx| {
        let compressed = opt_str_val(&arg(args, 1), cx)?.is_some_and(|s| s == "compressed");
        let bytes = {
            let obj = this.as_object().ok_or_else(|| type_error("not an ECDH"))?;
            let state = obj
                .downcast_ref::<EcdhState>()
                .ok_or_else(|| type_error("not an ECDH"))?;
            let guard = state.key.borrow();
            let k = guard.as_ref().ok_or_else(|| {
                coded_error(
                    cx,
                    "Failed to get ECDH public key",
                    "ERR_CRYPTO_ECDH_INVALID_PUBLIC_KEY",
                )
            })?;
            ecdh_public_bytes(k, compressed)
                .map_err(|m| coded_error(cx, &m, "ERR_CRYPTO_ECDH_INVALID_PUBLIC_KEY"))?
        };
        bytes_out(bytes, &arg(args, 0), cx)
    }),
    ("getPrivateKey", 1, |this, args, cx| {
        let bytes = {
            let obj = this.as_object().ok_or_else(|| type_error("not an ECDH"))?;
            let state = obj
                .downcast_ref::<EcdhState>()
                .ok_or_else(|| type_error("not an ECDH"))?;
            let guard = state.key.borrow();
            let k = guard.as_ref().ok_or_else(|| {
                coded_error(
                    cx,
                    "Failed to get ECDH private key",
                    "ERR_CRYPTO_ECDH_INVALID_PUBLIC_KEY",
                )
            })?;
            ecdh_private_bytes(k)
                .map_err(|m| coded_error(cx, &m, "ERR_CRYPTO_ECDH_INVALID_PUBLIC_KEY"))?
        };
        bytes_out(bytes, &arg(args, 0), cx)
    }),
    ("setPrivateKey", 2, |this, args, cx| {
        let raw = data_bytes(&arg(args, 0), &arg(args, 1), cx)?;
        let obj = this.as_object().ok_or_else(|| type_error("not an ECDH"))?;
        let state = obj
            .downcast_ref::<EcdhState>()
            .ok_or_else(|| type_error("not an ECDH"))?;
        let key = match state.curve {
            Curve::P256 => p256::SecretKey::from_slice(&raw)
                .map(AsymKey::P256Private)
                .map_err(|_| {
                    coded_error(
                        cx,
                        "Invalid P-256 private key",
                        "ERR_CRYPTO_ECDH_INVALID_PUBLIC_KEY",
                    )
                })?,
            Curve::P384 => p384::SecretKey::from_slice(&raw)
                .map(AsymKey::P384Private)
                .map_err(|_| {
                    coded_error(
                        cx,
                        "Invalid P-384 private key",
                        "ERR_CRYPTO_ECDH_INVALID_PUBLIC_KEY",
                    )
                })?,
        };
        *state.key.borrow_mut() = Some(key);
        Ok(JsValue::undefined())
    }),
    ("computeSecret", 3, |this, args, cx| {
        let peer_bytes = data_bytes(&arg(args, 0), &arg(args, 1), cx)?;
        let (curve, priv_key) = {
            let obj = this.as_object().ok_or_else(|| type_error("not an ECDH"))?;
            let state = obj
                .downcast_ref::<EcdhState>()
                .ok_or_else(|| type_error("not an ECDH"))?;
            let k = state.key.borrow().clone().ok_or_else(|| {
                coded_error(
                    cx,
                    "ECDH key not initialized",
                    "ERR_CRYPTO_ECDH_INVALID_PUBLIC_KEY",
                )
            })?;
            (state.curve, k)
        };
        let peer = match curve {
            Curve::P256 => p256::PublicKey::from_sec1_bytes(&peer_bytes)
                .map(AsymKey::P256Public)
                .map_err(|_| {
                    coded_error(
                        cx,
                        "Invalid peer P-256 public key",
                        "ERR_CRYPTO_ECDH_INVALID_PUBLIC_KEY",
                    )
                })?,
            Curve::P384 => p384::PublicKey::from_sec1_bytes(&peer_bytes)
                .map(AsymKey::P384Public)
                .map_err(|_| {
                    coded_error(
                        cx,
                        "Invalid peer P-384 public key",
                        "ERR_CRYPTO_ECDH_INVALID_PUBLIC_KEY",
                    )
                })?,
        };
        let secret = derive_shared_secret(&priv_key, &peer)
            .map_err(|m| coded_error(cx, &m, "ERR_CRYPTO_ECDH_INVALID_PUBLIC_KEY"))?;
        bytes_out(secret, &arg(args, 2), cx)
    }),
];

fn opt_str_val(val: &JsValue, cx: &mut Context) -> JsResult<Option<String>> {
    if val.is_undefined() || val.is_null() {
        Ok(None)
    } else {
        Ok(Some(text_of(val, cx)?))
    }
}

pub(super) fn create_ecdh(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let name = arg_text(args, 0, cx)?;
    let curve = Curve::named(&name).ok_or_else(|| {
        coded_error(
            cx,
            &format!("Invalid EC curve name: {name}"),
            "ERR_CRYPTO_INVALID_CURVE",
        )
    })?;
    let proto = object(cx);
    methods(cx, &proto, ECDH_METHODS)?;
    let obj = JsObject::from_proto_and_data_in(
        Some(proto),
        EcdhState {
            curve,
            key: RefCell::new(None),
        },
        cx.heap_mut(),
    );
    Ok(obj.into())
}

pub(super) fn get_curves(_: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    Ok(array(
        cx,
        vec![
            js_text("prime256v1"),
            js_text("secp256r1"),
            js_text("secp384r1"),
        ],
    ))
}

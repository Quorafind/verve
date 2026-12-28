//! WebCrypto `crypto.subtle` asymmetric support: RSASSA-PKCS1-v1_5, RSA-PSS, RSA-OAEP,
//! ECDSA (P-256 / P-384), ECDH (P-256 / P-384), Ed25519, and X25519 — and the JWK objects that
//! `node:crypto`'s `KeyObject.export({ format: 'jwk' })` shares with `subtle.exportKey`.

use boa_engine::{
    Context, JsData, JsObject, JsResult, JsString, JsValue, js_string,
    object::builtins::JsUint8Array,
};
use boa_heap::Trace;
use rsa::traits::PublicKeyParts as _;

use super::keys::{
    AsymKey, Curve, key_from_jwk, key_to_jwk_fields, parse_pkcs8_der, parse_raw_public,
    parse_spki_der,
};
use super::ops::{
    RsaEncPadding, RsaSignPadding, derive_shared_secret, generate_ec, generate_ed25519,
    generate_rsa, generate_x25519, rsa_decrypt, rsa_encrypt, sign_asymmetric, verify_asymmetric,
};
use super::{
    HashAlg, algorithm_name, array_buffer, buffer_member, dom_error, hash_member, not_supported,
    number_member, usages_of,
};
use crate::native::{arg, array, coded_error, get, js_text, object, text_of, type_error};

// ─── JWK objects ────────────────────────────────────────────────────────────────────────────
// `node:crypto`'s `KeyObject.export({ format: 'jwk' })` and `crypto.subtle`'s
// `importKey`/`exportKey` both speak JWK, so the two directions live with the web bindings that
// `node` compiles too.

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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AsymWebAlg {
    RsaPkcs1(HashAlg),
    RsaPss(HashAlg),
    RsaOaep(HashAlg),
    Ecdsa(Curve),
    Ecdh(Curve),
    Ed25519,
    X25519,
}

impl AsymWebAlg {
    pub(super) fn web_name(self) -> &'static str {
        match self {
            Self::RsaPkcs1(_) => "RSASSA-PKCS1-v1_5",
            Self::RsaPss(_) => "RSA-PSS",
            Self::RsaOaep(_) => "RSA-OAEP",
            Self::Ecdsa(_) => "ECDSA",
            Self::Ecdh(_) => "ECDH",
            Self::Ed25519 => "Ed25519",
            Self::X25519 => "X25519",
        }
    }

    fn jwk_alg(self) -> Option<&'static str> {
        Some(match self {
            Self::RsaPkcs1(HashAlg::Sha1) => "RS1",
            Self::RsaPkcs1(HashAlg::Sha256) => "RS256",
            Self::RsaPkcs1(HashAlg::Sha384) => "RS384",
            Self::RsaPkcs1(HashAlg::Sha512) => "RS512",
            Self::RsaPss(HashAlg::Sha1) => "PS1",
            Self::RsaPss(HashAlg::Sha256) => "PS256",
            Self::RsaPss(HashAlg::Sha384) => "PS384",
            Self::RsaPss(HashAlg::Sha512) => "PS512",
            Self::RsaOaep(HashAlg::Sha1) => "RSA-OAEP",
            Self::RsaOaep(HashAlg::Sha256) => "RSA-OAEP-256",
            Self::RsaOaep(HashAlg::Sha384) => "RSA-OAEP-384",
            Self::RsaOaep(HashAlg::Sha512) => "RSA-OAEP-512",
            Self::Ecdsa(Curve::P256) => "ES256",
            Self::Ecdsa(Curve::P384) => "ES384",
            Self::Ed25519 => "EdDSA",
            _ => return None,
        })
    }
}

/// Native storage for asymmetric `CryptoKey` objects.
#[derive(Trace, JsData)]
pub(super) struct AsymCryptoKey {
    #[boa_heap(ignore)]
    pub(super) alg: AsymWebAlg,
    #[boa_heap(ignore)]
    pub(super) key: AsymKey,
    pub(super) extractable: bool,
    #[boa_heap(ignore)]
    pub(super) usages: Vec<String>,
}

pub(super) fn is_asym_alg_name(name: &str) -> bool {
    matches!(
        name,
        "RSASSA-PKCS1-V1_5" | "RSA-PSS" | "RSA-OAEP" | "ECDSA" | "ECDH" | "ED25519" | "X25519"
    )
}

pub(super) fn is_asym_crypto_key(value: &JsValue) -> bool {
    value
        .as_object()
        .is_some_and(|o| o.downcast_ref::<AsymCryptoKey>().is_some())
}

fn curve_member(algorithm: &JsValue, cx: &mut Context) -> JsResult<Curve> {
    let val = get(algorithm, "namedCurve", cx)?;
    if val.is_undefined() {
        return Err(type_error("Algorithm: namedCurve is missing"));
    }
    let name = text_of(&val, cx)?;
    Curve::named(&name).ok_or_else(|| not_supported(cx, &name))
}

fn parse_asym_alg(algorithm: &JsValue, cx: &mut Context) -> JsResult<AsymWebAlg> {
    let name = algorithm_name(algorithm, cx)?;
    Ok(match name.as_str() {
        "RSASSA-PKCS1-V1_5" => AsymWebAlg::RsaPkcs1(hash_member(algorithm, cx)?),
        "RSA-PSS" => AsymWebAlg::RsaPss(hash_member(algorithm, cx)?),
        "RSA-OAEP" => AsymWebAlg::RsaOaep(hash_member(algorithm, cx)?),
        "ECDSA" => AsymWebAlg::Ecdsa(curve_member(algorithm, cx)?),
        "ECDH" => AsymWebAlg::Ecdh(curve_member(algorithm, cx)?),
        "ED25519" => AsymWebAlg::Ed25519,
        "X25519" => AsymWebAlg::X25519,
        other => return Err(not_supported(cx, other)),
    })
}

fn make_asym_crypto_key(
    alg: AsymWebAlg,
    key: AsymKey,
    extractable: bool,
    usages: Vec<String>,
    cx: &mut Context,
) -> JsResult<JsValue> {
    let prototype = crate::native::global(cx, "CryptoKey")
        .and_then(|class| get(&class, "prototype", cx))
        .ok()
        .and_then(|p| p.as_object());
    let alg_obj = object(cx);
    alg_obj.set(js_string!("name"), js_text(alg.web_name()), false, cx)?;
    match alg {
        AsymWebAlg::RsaPkcs1(hash) | AsymWebAlg::RsaPss(hash) | AsymWebAlg::RsaOaep(hash) => {
            let hash_obj = object(cx);
            hash_obj.set(js_string!("name"), js_text(hash.web_name()), false, cx)?;
            alg_obj.set(js_string!("hash"), hash_obj, false, cx)?;
            let (bits, exp_bytes) = match &key {
                AsymKey::RsaPrivate(sk) => (sk.size() * 8, sk.e().to_bytes_be()),
                AsymKey::RsaPublic(pk) => (pk.size() * 8, pk.e().to_bytes_be()),
                _ => (0, Vec::new()),
            };
            alg_obj.set(js_string!("modulusLength"), bits, false, cx)?;
            let exp_arr = JsUint8Array::from_iter(exp_bytes, cx)?;
            alg_obj.set(js_string!("publicExponent"), exp_arr, false, cx)?;
        }
        AsymWebAlg::Ecdsa(curve) | AsymWebAlg::Ecdh(curve) => {
            alg_obj.set(
                js_string!("namedCurve"),
                js_text(curve.web_name()),
                false,
                cx,
            )?;
        }
        AsymWebAlg::Ed25519 | AsymWebAlg::X25519 => {}
    }
    let kind = key.kind_str();
    let usage_list = array(cx, usages.iter().map(|u| js_text(u)).collect());
    let obj = JsObject::from_proto_and_data_in(
        prototype,
        AsymCryptoKey {
            alg,
            key,
            extractable,
            usages,
        },
        cx.heap_mut(),
    );
    obj.set(js_string!("type"), js_text(kind), false, cx)?;
    obj.set(js_string!("extractable"), extractable, false, cx)?;
    obj.set(js_string!("algorithm"), alg_obj, false, cx)?;
    obj.set(js_string!("usages"), usage_list, false, cx)?;
    Ok(obj.into())
}

fn split_pair_usages(alg: AsymWebAlg, usages: &[String]) -> (Vec<String>, Vec<String>) {
    let (pub_allowed, priv_allowed): (&[&str], &[&str]) = match alg {
        AsymWebAlg::RsaPkcs1(_)
        | AsymWebAlg::RsaPss(_)
        | AsymWebAlg::Ecdsa(_)
        | AsymWebAlg::Ed25519 => (&["verify"], &["sign"]),
        AsymWebAlg::RsaOaep(_) => (&["encrypt", "wrapKey"], &["decrypt", "unwrapKey"]),
        AsymWebAlg::Ecdh(_) | AsymWebAlg::X25519 => (&[], &["deriveBits", "deriveKey"]),
    };
    let pub_u = usages
        .iter()
        .filter(|u| pub_allowed.contains(&u.as_str()))
        .cloned()
        .collect();
    let priv_u = usages
        .iter()
        .filter(|u| priv_allowed.contains(&u.as_str()))
        .cloned()
        .collect();
    (pub_u, priv_u)
}

fn parse_public_exponent(algorithm: &JsValue, cx: &mut Context) -> JsResult<u64> {
    let Some(bytes) = buffer_member(algorithm, "publicExponent", cx)? else {
        return Ok(65537);
    };
    if bytes.is_empty() || bytes.len() > 8 {
        return Err(dom_error(cx, "OperationError", "Invalid publicExponent"));
    }
    let mut exp = 0u64;
    for b in bytes {
        exp = (exp << 8) | (b as u64);
    }
    Ok(exp)
}

pub(super) fn generate_key(args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let algorithm = arg(args, 0);
    let alg = parse_asym_alg(&algorithm, cx)?;
    let extractable = arg(args, 1).to_boolean();
    let usages = usages_of(&arg(args, 2), cx)?;
    let (pub_u, priv_u) = split_pair_usages(alg, &usages);
    let (pub_key, priv_key) = match alg {
        AsymWebAlg::RsaPkcs1(_) | AsymWebAlg::RsaPss(_) | AsymWebAlg::RsaOaep(_) => {
            let bits = number_member(&algorithm, "modulusLength", cx)?
                .ok_or_else(|| type_error("RSA generateKey: modulusLength is missing"))?
                as usize;
            let exp = parse_public_exponent(&algorithm, cx)?;
            generate_rsa(bits, exp).map_err(|m| dom_error(cx, "OperationError", &m))?
        }
        AsymWebAlg::Ecdsa(c) | AsymWebAlg::Ecdh(c) => generate_ec(c),
        AsymWebAlg::Ed25519 => {
            generate_ed25519().map_err(|m| dom_error(cx, "OperationError", &m))?
        }
        AsymWebAlg::X25519 => generate_x25519().map_err(|m| dom_error(cx, "OperationError", &m))?,
    };
    let pub_js = make_asym_crypto_key(alg, pub_key, true, pub_u, cx)?;
    let priv_js = make_asym_crypto_key(alg, priv_key, extractable, priv_u, cx)?;
    let pair = object(cx);
    pair.set(js_string!("publicKey"), pub_js, false, cx)?;
    pair.set(js_string!("privateKey"), priv_js, false, cx)?;
    Ok(pair.into())
}

fn check_key_matches_alg(alg: AsymWebAlg, key: &AsymKey, cx: &mut Context) -> JsResult<()> {
    let ok = match (alg, key) {
        (
            AsymWebAlg::RsaPkcs1(_) | AsymWebAlg::RsaPss(_) | AsymWebAlg::RsaOaep(_),
            AsymKey::RsaPrivate(_) | AsymKey::RsaPublic(_),
        ) => true,
        (AsymWebAlg::Ecdsa(c) | AsymWebAlg::Ecdh(c), k) => k.curve() == Some(c),
        (AsymWebAlg::Ed25519, AsymKey::Ed25519Private(_) | AsymKey::Ed25519Public(_)) => true,
        (AsymWebAlg::X25519, AsymKey::X25519Private(_) | AsymKey::X25519Public(_)) => true,
        _ => false,
    };
    if !ok {
        return Err(dom_error(
            cx,
            "DataError",
            &format!("Key data does not match algorithm {}", alg.web_name()),
        ));
    }
    Ok(())
}

pub(super) fn import_key(args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let format = text_of(&arg(args, 0), cx)?;
    let alg = parse_asym_alg(&arg(args, 2), cx)?;
    let extractable = arg(args, 3).to_boolean();
    let usages = usages_of(&arg(args, 4), cx)?;
    let key = match format.as_str() {
        "spki" => {
            let bytes = crate::encoding::bytes_of(&arg(args, 1), cx)?
                .ok_or_else(|| type_error("importKey: keyData is not a BufferSource"))?;
            parse_spki_der(&bytes).map_err(|m| dom_error(cx, "DataError", &m))?
        }
        "pkcs8" => {
            let bytes = crate::encoding::bytes_of(&arg(args, 1), cx)?
                .ok_or_else(|| type_error("importKey: keyData is not a BufferSource"))?;
            parse_pkcs8_der(&bytes).map_err(|m| dom_error(cx, "DataError", &m))?
        }
        "raw" => {
            let bytes = crate::encoding::bytes_of(&arg(args, 1), cx)?
                .ok_or_else(|| type_error("importKey: keyData is not a BufferSource"))?;
            let target = match alg {
                AsymWebAlg::Ecdsa(c) | AsymWebAlg::Ecdh(c) => c.web_name(),
                AsymWebAlg::Ed25519 => "Ed25519",
                AsymWebAlg::X25519 => "X25519",
                _ => {
                    return Err(dom_error(
                        cx,
                        "NotSupportedError",
                        "importKey: raw format is not supported for RSA",
                    ));
                }
            };
            parse_raw_public(target, &bytes).map_err(|m| dom_error(cx, "DataError", &m))?
        }
        "jwk" => {
            key_from_jwk_object(&arg(args, 1), cx).map_err(|m| dom_error(cx, "DataError", &m))?
        }
        other => {
            return Err(dom_error(
                cx,
                "NotSupportedError",
                &format!("importKey: format '{other}' is not supported"),
            ));
        }
    };
    check_key_matches_alg(alg, &key, cx)?;
    make_asym_crypto_key(alg, key, extractable, usages, cx)
}

pub(super) fn export_key(format: &str, key_val: &JsValue, cx: &mut Context) -> JsResult<JsValue> {
    let (alg, key, extractable, usages) = {
        let obj = key_val
            .as_object()
            .ok_or_else(|| type_error("exportKey: not a CryptoKey"))?;
        let data = obj
            .downcast_ref::<AsymCryptoKey>()
            .ok_or_else(|| type_error("exportKey: not a CryptoKey"))?;
        (
            data.alg,
            data.key.clone(),
            data.extractable,
            data.usages.clone(),
        )
    };
    if !extractable {
        return Err(dom_error(
            cx,
            "InvalidAccessError",
            "exportKey: the key is not extractable",
        ));
    }
    match format {
        "spki" => {
            if key.is_private() {
                return Err(dom_error(
                    cx,
                    "InvalidAccessError",
                    "spki requires a public key",
                ));
            }
            let der = key
                .to_spki_der()
                .map_err(|m| dom_error(cx, "OperationError", &m))?;
            array_buffer(der, cx)
        }
        "pkcs8" => {
            if !key.is_private() {
                return Err(dom_error(
                    cx,
                    "InvalidAccessError",
                    "pkcs8 requires a private key",
                ));
            }
            let der = key
                .to_pkcs8_der()
                .map_err(|m| dom_error(cx, "OperationError", &m))?;
            array_buffer(der, cx)
        }
        "raw" => {
            if key.is_private() {
                return Err(dom_error(
                    cx,
                    "InvalidAccessError",
                    "raw export requires a public key",
                ));
            }
            let raw = key
                .to_raw_public()
                .map_err(|m| dom_error(cx, "NotSupportedError", &m))?;
            array_buffer(raw, cx)
        }
        "jwk" => {
            let jwk = jwk_object_from_key(&key, cx)?;
            if let Some(jwk_alg) = alg.jwk_alg() {
                jwk.set(js_string!("alg"), js_text(jwk_alg), false, cx)?;
            }
            jwk.set(js_string!("ext"), true, false, cx)?;
            let ops = array(cx, usages.iter().map(|u| js_text(u)).collect());
            jwk.set(js_string!("key_ops"), ops, false, cx)?;
            Ok(jwk.into())
        }
        other => Err(dom_error(
            cx,
            "NotSupportedError",
            &format!("exportKey: format '{other}' is not supported"),
        )),
    }
}

fn extract_key_for_usage(
    val: &JsValue,
    usage: &str,
    expected_name: &str,
    cx: &mut Context,
) -> JsResult<(AsymWebAlg, AsymKey)> {
    let obj = val
        .as_object()
        .ok_or_else(|| type_error("The key is not a CryptoKey"))?;
    let data = obj
        .downcast_ref::<AsymCryptoKey>()
        .ok_or_else(|| type_error("The key is not a CryptoKey"))?;
    if !data.usages.iter().any(|u| u == usage) {
        let msg = format!("The key does not allow '{usage}'");
        drop(data);
        return Err(dom_error(cx, "InvalidAccessError", &msg));
    }
    if data.alg.web_name().to_ascii_uppercase() != expected_name {
        let msg = format!(
            "The key is for {}, not {expected_name}",
            data.alg.web_name()
        );
        drop(data);
        return Err(dom_error(cx, "InvalidAccessError", &msg));
    }
    Ok((data.alg, data.key.clone()))
}

pub(super) fn sign(args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let alg_val = arg(args, 0);
    let name = algorithm_name(&alg_val, cx)?;
    let (alg, key) = extract_key_for_usage(&arg(args, 1), "sign", &name, cx)?;
    let data = crate::encoding::bytes_of(&arg(args, 2), cx)?
        .ok_or_else(|| type_error("sign: data is not a BufferSource"))?;
    let (hash, rsa_pad) = match alg {
        AsymWebAlg::RsaPkcs1(h) => (Some(h), RsaSignPadding::Pkcs1v15),
        AsymWebAlg::RsaPss(h) => {
            let salt_len = number_member(&alg_val, "saltLength", cx)?.map(|n| n as usize);
            (Some(h), RsaSignPadding::Pss { salt_len })
        }
        AsymWebAlg::Ecdsa(_) => (Some(hash_member(&alg_val, cx)?), RsaSignPadding::Pkcs1v15),
        AsymWebAlg::Ed25519 => (None, RsaSignPadding::Pkcs1v15),
        _ => return Err(not_supported(cx, &name)),
    };
    let sig = sign_asymmetric(&key, hash, &data, rsa_pad, true)
        .map_err(|m| dom_error(cx, "OperationError", &m))?;
    array_buffer(sig, cx)
}

pub(super) fn verify(args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let alg_val = arg(args, 0);
    let name = algorithm_name(&alg_val, cx)?;
    let (alg, key) = extract_key_for_usage(&arg(args, 1), "verify", &name, cx)?;
    let sig = crate::encoding::bytes_of(&arg(args, 2), cx)?
        .ok_or_else(|| type_error("verify: signature is not a BufferSource"))?;
    let data = crate::encoding::bytes_of(&arg(args, 3), cx)?
        .ok_or_else(|| type_error("verify: data is not a BufferSource"))?;
    let (hash, rsa_pad) = match alg {
        AsymWebAlg::RsaPkcs1(h) => (Some(h), RsaSignPadding::Pkcs1v15),
        AsymWebAlg::RsaPss(h) => {
            let salt_len = number_member(&alg_val, "saltLength", cx)?.map(|n| n as usize);
            (Some(h), RsaSignPadding::Pss { salt_len })
        }
        AsymWebAlg::Ecdsa(_) => (Some(hash_member(&alg_val, cx)?), RsaSignPadding::Pkcs1v15),
        AsymWebAlg::Ed25519 => (None, RsaSignPadding::Pkcs1v15),
        _ => return Err(not_supported(cx, &name)),
    };
    let ok = verify_asymmetric(&key, hash, &data, &sig, rsa_pad, true)
        .map_err(|m| dom_error(cx, "OperationError", &m))?;
    Ok(ok.into())
}

pub(super) fn encrypt(args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let alg_val = arg(args, 0);
    let name = algorithm_name(&alg_val, cx)?;
    let (alg, key) = extract_key_for_usage(&arg(args, 1), "encrypt", &name, cx)?;
    let AsymWebAlg::RsaOaep(hash) = alg else {
        return Err(not_supported(cx, &name));
    };
    let data = crate::encoding::bytes_of(&arg(args, 2), cx)?
        .ok_or_else(|| type_error("encrypt: data is not a BufferSource"))?;
    let label = buffer_member(&alg_val, "label", cx)?;
    let out = rsa_encrypt(&key, &data, RsaEncPadding::Oaep { hash }, label.as_deref())
        .map_err(|m| dom_error(cx, "OperationError", &m))?;
    array_buffer(out, cx)
}

pub(super) fn decrypt(args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let alg_val = arg(args, 0);
    let name = algorithm_name(&alg_val, cx)?;
    let (alg, key) = extract_key_for_usage(&arg(args, 1), "decrypt", &name, cx)?;
    let AsymWebAlg::RsaOaep(hash) = alg else {
        return Err(not_supported(cx, &name));
    };
    let data = crate::encoding::bytes_of(&arg(args, 2), cx)?
        .ok_or_else(|| type_error("decrypt: data is not a BufferSource"))?;
    let label = buffer_member(&alg_val, "label", cx)?;
    let out = rsa_decrypt(&key, &data, RsaEncPadding::Oaep { hash }, label.as_deref())
        .map_err(|m| dom_error(cx, "OperationError", &m))?;
    array_buffer(out, cx)
}

pub(super) fn try_derive_bits(args: &[JsValue], cx: &mut Context) -> JsResult<Option<JsValue>> {
    let key = arg(args, 1);
    if !is_asym_crypto_key(&key) {
        return Ok(None);
    }
    let len_arg = arg(args, 2);
    let bits = (!len_arg.is_null_or_undefined())
        .then(|| len_arg.to_number(cx))
        .transpose()?
        .map(|n| n as usize);
    let bytes = derive_bits(&arg(args, 0), &key, bits, "deriveBits", cx)?;
    Ok(Some(array_buffer(bytes, cx)?))
}

pub(super) fn derive_bits(
    algorithm: &JsValue,
    key_val: &JsValue,
    bits: Option<usize>,
    usage: &str,
    cx: &mut Context,
) -> JsResult<Vec<u8>> {
    let name = algorithm_name(algorithm, cx)?;
    let (alg, priv_key) = extract_key_for_usage(key_val, usage, &name, cx)?;
    if !matches!(alg, AsymWebAlg::Ecdh(_) | AsymWebAlg::X25519) {
        return Err(not_supported(cx, &name));
    }
    let peer_val = get(algorithm, "public", cx)?;
    let peer_obj = peer_val
        .as_object()
        .ok_or_else(|| type_error("ECDH/X25519 deriveBits: 'public' must be a CryptoKey"))?;
    let peer_key = peer_obj
        .downcast_ref::<AsymCryptoKey>()
        .ok_or_else(|| type_error("ECDH/X25519 deriveBits: 'public' must be a CryptoKey"))?
        .key
        .clone();
    let secret = derive_shared_secret(&priv_key, &peer_key)
        .map_err(|m| dom_error(cx, "OperationError", &m))?;
    match bits {
        None => Ok(secret),
        Some(b) => {
            if !b.is_multiple_of(8) || b / 8 > secret.len() {
                return Err(dom_error(
                    cx,
                    "OperationError",
                    "deriveBits: requested length exceeds shared secret",
                ));
            }
            Ok(secret[..b / 8].to_vec())
        }
    }
}

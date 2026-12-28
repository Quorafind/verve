//! Node `node:crypto` streaming symmetric objects and secret keys:
//! `Hash`, `Hmac`, `Cipheriv`, `Decipheriv`, and secret `KeyObject`.

use std::cell::RefCell;

use boa_engine::{
    Context, JsData, JsError, JsObject, JsResult, JsValue, js_string,
    native_function::NativeFunctionPointer,
};
use boa_heap::Trace;

use super::node_asym;
use super::subtle::KeyData;
use super::symmetric::{
    Aes, Block, Ctr, DigestBuf, Gcm, Hasher, Mac, cbc_blocks, pad, same_bytes, unpad,
};
use super::{
    bytes_out, bytes_out_slice, data_bytes, emitter_prototype, hash_alg_arg, maker, number_member,
};
use crate::native::{arg, arg_text, coded_error, get, js_text, type_error};

// ─── Node's crypto: hashes, HMACs, ciphers ──────────────────────────────────────────────────

/// What a `Hash`, `Hmac`, `Cipher` or `Decipher` is, natively. Each is an `EventEmitter` too,
/// and has `write`/`end`/`read` as the stream Node's is would, gathering what it made for `read`.
#[derive(Trace, JsData)]
struct NodeCrypto {
    #[boa_heap(ignore)]
    state: RefCell<State>,
    #[boa_heap(ignore)]
    output: RefCell<Vec<u8>>,
}

enum State {
    Hash(Hasher),
    Hmac(Mac),
    Cipher(Box<Cipher>),
    Done,
}

#[inline]
fn with_state<R>(this: &JsValue, f: impl FnOnce(&mut State, &mut Vec<u8>) -> R) -> JsResult<R> {
    this.with_object(|object| {
        let data = object.downcast_ref::<NodeCrypto>()?;
        let mut state = data.state.borrow_mut();
        let mut output = data.output.borrow_mut();
        Some(f(&mut state, &mut output))
    })
    .flatten()
    .ok_or_else(|| type_error("not a crypto object"))
}

fn finalized(context: &mut Context) -> JsError {
    coded_error(
        context,
        "Digest already called",
        "ERR_CRYPTO_HASH_FINALIZED",
    )
}

/// An object on `prototype` holding `state`.
fn node_object(proto: Option<&JsObject>, state: State, context: &mut Context) -> JsValue {
    let data = NodeCrypto {
        state: RefCell::new(state),
        output: RefCell::new(Vec::new()),
    };
    crate::native::native_object(context, proto.cloned(), data).into()
}

/// Fast path creating a `Hash` or `Hmac` object using a cached shared [`ShapeCell`].
#[inline]
fn alloc_cached_crypto(
    cached_shape: Option<boa_heap::CellPtr>,
    proto: &JsObject,
    state: State,
    context: &mut Context,
) -> JsValue {
    let data = NodeCrypto {
        state: RefCell::new(state),
        output: RefCell::new(Vec::new()),
    };
    if let Some(shape_ptr) = cached_shape {
        return JsObject::from_cached_shape_ptr_and_data_in(shape_ptr, data, &mut context.heap)
            .upcast()
            .into();
    }
    crate::native::native_object(context, proto.clone(), data).into()
}

#[inline]
fn feed_hash_state(this: &JsValue, bytes: &[u8], context: &mut Context) -> JsResult<JsValue> {
    let ok = with_state(this, |state, _| match state {
        State::Hash(hasher) => {
            hasher.update(bytes);
            true
        }
        State::Hmac(mac) => {
            mac.update(bytes);
            true
        }
        _ => false,
    })?;
    if !ok {
        return Err(finalized(context));
    }
    Ok(this.clone())
}

fn hash_update(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if let Some(first) = args.first() {
        // Zero-copy fast path for `Buffer` / `TypedArray` / `DataView` / `ArrayBuffer`.
        if let Some(res) = first
            .with_object(|obj| {
                boa_engine::object::cell::cell_view_byte_slice_with(obj.cell_ptr(), |bytes| {
                    feed_hash_state(this, bytes, context)
                })
            })
            .flatten()
        {
            return res;
        }
        // Zero-copy fast path for ASCII / Latin-1 strings with default or utf8/latin1 encoding.
        if let Some(s) = first.as_string()
            && let boa_engine::string::JsStrVariant::Latin1(bytes) = s.as_str().variant()
        {
            let enc = args.get(1);
            let default_utf8 = enc.is_none_or(|v| !v.is_string());
            let fast_bytes = if default_utf8 {
                bytes.is_ascii()
            } else if let Some(es) = enc.and_then(JsValue::as_string)
                && let boa_engine::string::JsStrVariant::Latin1(eb) = es.as_str().variant()
            {
                if eb.eq_ignore_ascii_case(b"utf8") || eb.eq_ignore_ascii_case(b"utf-8") {
                    bytes.is_ascii()
                } else {
                    eb.eq_ignore_ascii_case(b"latin1") || eb.eq_ignore_ascii_case(b"binary")
                }
            } else {
                false
            };
            if fast_bytes {
                return feed_hash_state(this, bytes, context);
            }
        }
    }
    let data = data_bytes(&arg(args, 0), &arg(args, 1), context)?;
    feed_hash_state(this, &data, context)
}

fn hash_finish_stack(this: &JsValue, context: &mut Context) -> JsResult<DigestBuf> {
    let state = with_state(this, |state, _| std::mem::replace(state, State::Done))?;
    match state {
        State::Hash(hasher) => Ok(hasher.finish_stack()),
        State::Hmac(mac) => Ok(mac.finish_stack()),
        _ => Err(finalized(context)),
    }
}

const HASH_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("update", 2, hash_update),
    ("digest", 1, |this, args, cx| {
        let digest = hash_finish_stack(this, cx)?;
        bytes_out_slice(
            digest.as_slice(),
            args.first().unwrap_or(&JsValue::undefined()),
            cx,
        )
    }),
    ("copy", 1, |this, _, cx| {
        let copy = with_state(this, |state, _| match state {
            State::Hash(hasher) => Some(State::Hash(hasher.copy())),
            State::Hmac(mac) => Some(State::Hmac(mac.copy())),
            _ => None,
        })?;
        let copy = copy.ok_or_else(|| finalized(cx))?;
        let prototype = this.as_object().and_then(|o| o.prototype());
        Ok(node_object(prototype.as_ref(), copy, cx))
    }),
    ("write", 3, |this, args, cx| {
        hash_update(this, args, cx)?;
        callback_soon(args, cx);
        Ok(true.into())
    }),
    ("end", 3, |this, args, cx| {
        let first = arg(args, 0);
        if !first.is_undefined() && !first.is_callable() {
            hash_update(this, args, cx)?;
        }
        let digest = hash_finish_stack(this, cx)?;
        with_state(this, |_, output| {
            output.extend_from_slice(digest.as_slice())
        })?;
        callback_soon(args, cx);
        Ok(this.clone())
    }),
    ("read", 1, read_output),
    ("setEncoding", 1, |this, _, _| Ok(this.clone())),
];

/// The callback given last to `write` or `end`, called once this turn is over.
fn callback_soon(args: &[JsValue], context: &mut Context) {
    if let Some(callback) = args.iter().rev().find(|a| a.is_callable()) {
        crate::microtask(context, callback.clone(), Vec::new());
    }
}

fn read_output(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let bytes = with_state(this, |_, output| std::mem::take(output))?;
    if bytes.is_empty() {
        return Ok(JsValue::null());
    }
    crate::encoding::make_buffer(context, bytes)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Gcm,
    Cbc,
    Ctr,
    Ecb,
}

/// A cipher as Node runs it: fed a piece at a time, answering what it can at once.
struct Cipher {
    mode: Mode,
    encrypt: bool,
    aes: Aes,
    padding: bool,
    /// CBC's chaining block.
    chain: Block,
    /// Bytes waiting for a whole block (CBC, ECB).
    pending: Vec<u8>,
    ctr: Option<Ctr>,
    gcm: Option<Gcm>,
    tag_len: usize,
    /// GCM: the tag made (encrypting) or to be checked (decrypting).
    tag: Option<Vec<u8>>,
}

/// `aes-256-gcm` and the rest: the key length in bytes and the mode.
fn cipher_named(name: &str) -> Option<(usize, Mode)> {
    let lower = name.to_ascii_lowercase();
    let lower = match lower.as_str() {
        "aes128" => "aes-128-cbc",
        "aes192" => "aes-192-cbc",
        "aes256" => "aes-256-cbc",
        "id-aes128-gcm" => "aes-128-gcm",
        "id-aes192-gcm" => "aes-192-gcm",
        "id-aes256-gcm" => "aes-256-gcm",
        other => other,
    };
    let mut parts = lower.split('-');
    if parts.next()? != "aes" {
        return None;
    }
    let size = match parts.next()? {
        "128" => 16,
        "192" => 24,
        "256" => 32,
        _ => return None,
    };
    let mode = match parts.next()? {
        "gcm" => Mode::Gcm,
        "cbc" => Mode::Cbc,
        "ctr" => Mode::Ctr,
        "ecb" => Mode::Ecb,
        _ => return None,
    };
    parts.next().is_none().then_some((size, mode))
}

pub(super) const CIPHERS: &[&str] = &[
    "aes-128-cbc",
    "aes-128-ctr",
    "aes-128-ecb",
    "aes-128-gcm",
    "aes-192-cbc",
    "aes-192-ctr",
    "aes-192-ecb",
    "aes-192-gcm",
    "aes-256-cbc",
    "aes-256-ctr",
    "aes-256-ecb",
    "aes-256-gcm",
    "aes128",
    "aes192",
    "aes256",
    "id-aes128-gcm",
    "id-aes192-gcm",
    "id-aes256-gcm",
];

pub(super) const HASHES: &[&str] = &[
    "RSA-MD5",
    "RSA-SHA1",
    "RSA-SHA224",
    "RSA-SHA256",
    "RSA-SHA384",
    "RSA-SHA512",
    "md5",
    "sha1",
    "sha224",
    "sha256",
    "sha384",
    "sha512",
    "sha512-224",
    "sha512-256",
];

impl Cipher {
    fn update(&mut self, data: &[u8]) -> Vec<u8> {
        match self.mode {
            Mode::Gcm => self.gcm.as_mut().expect("a GCM cipher").update(data),
            Mode::Ctr => {
                let mut out = data.to_vec();
                self.ctr.as_mut().expect("a CTR cipher").apply(&mut out);
                out
            }
            Mode::Cbc | Mode::Ecb => {
                self.pending.extend_from_slice(data);
                let mut whole = self.pending.len() / 16 * 16;
                // Decrypting with padding, the last block waits for `final`: it holds the padding.
                if !self.encrypt && self.padding && whole == self.pending.len() && whole > 0 {
                    whole -= 16;
                }
                let blocks: Vec<u8> = self.pending.drain(..whole).collect();
                let chain = (self.mode == Mode::Cbc).then_some(&mut self.chain);
                cbc_blocks(&self.aes, chain, &blocks, self.encrypt)
            }
        }
    }

    fn finish(&mut self) -> Result<Vec<u8>, &'static str> {
        match self.mode {
            Mode::Gcm => {
                let gcm = self.gcm.take().ok_or("Unsupported state")?;
                let tag = gcm.tag();
                if self.encrypt {
                    self.tag = Some(tag[..self.tag_len].to_vec());
                    Ok(Vec::new())
                } else {
                    match &self.tag {
                        Some(expected) if same_bytes(&tag[..expected.len()], expected) => {
                            Ok(Vec::new())
                        }
                        _ => Err("Unsupported state or unable to authenticate data"),
                    }
                }
            }
            Mode::Ctr => Ok(Vec::new()),
            Mode::Cbc | Mode::Ecb => {
                let mut rest = std::mem::take(&mut self.pending);
                if self.encrypt {
                    if self.padding {
                        pad(&mut rest);
                    } else if !rest.len().is_multiple_of(16) {
                        return Err("wrong final block length");
                    }
                } else if !rest.len().is_multiple_of(16) || (self.padding && rest.is_empty()) {
                    return Err("wrong final block length");
                }
                let chain = (self.mode == Mode::Cbc).then_some(&mut self.chain);
                let out = cbc_blocks(&self.aes, chain, &rest, self.encrypt);
                if !self.encrypt && self.padding {
                    return unpad(out).ok_or("bad decrypt");
                }
                Ok(out)
            }
        }
    }
}

pub(super) fn key_bytes(
    value: &JsValue,
    encoding: &JsValue,
    context: &mut Context,
) -> JsResult<Vec<u8>> {
    if let Some(object) = value.as_object()
        && let Some(data) = object.downcast_ref::<KeyData>()
    {
        return Ok(data.bytes.clone());
    }
    data_bytes(value, encoding, context)
}

fn create_cipher(
    args: &[JsValue],
    encrypt: bool,
    prototype: &JsObject,
    context: &mut Context,
) -> JsResult<JsValue> {
    let name = arg_text(args, 0, context)?;
    let (size, mode) = cipher_named(&name)
        .ok_or_else(|| coded_error(context, "Invalid cipher type", "ERR_CRYPTO_UNKNOWN_CIPHER"))?;
    let key = key_bytes(&arg(args, 1), &JsValue::undefined(), context)?;
    if key.len() != size {
        return Err(coded_error(
            context,
            "Invalid key length",
            "ERR_CRYPTO_INVALID_KEYLEN",
        ));
    }
    let iv_value = arg(args, 2);
    let iv = if iv_value.is_null_or_undefined() {
        Vec::new()
    } else {
        data_bytes(&iv_value, &JsValue::undefined(), context)?
    };
    let iv_ok = match mode {
        Mode::Ecb => true,
        Mode::Gcm => !iv.is_empty(),
        Mode::Cbc | Mode::Ctr => iv.len() == 16,
    };
    if !iv_ok {
        return Err(coded_error(
            context,
            "Invalid initialization vector",
            "ERR_CRYPTO_INVALID_IV",
        ));
    }
    let tag_len = match number_member(&arg(args, 3), "authTagLength", context)? {
        Some(n) if (4. ..=16.).contains(&n) => n as usize,
        Some(_) => {
            return Err(coded_error(
                context,
                "Invalid authentication tag length",
                "ERR_CRYPTO_INVALID_AUTH_TAG",
            ));
        }
        None => 16,
    };
    let aes = Aes::new(&key).expect("a checked key length");
    let chain: Block = iv
        .get(..16)
        .and_then(|b| b.try_into().ok())
        .unwrap_or([0; 16]);
    let cipher = Cipher {
        mode,
        encrypt,
        padding: true,
        chain,
        pending: Vec::new(),
        ctr: (mode == Mode::Ctr).then(|| Ctr::new(aes.clone(), chain, 128, false)),
        gcm: (mode == Mode::Gcm).then(|| Gcm::new(aes.clone(), &iv, encrypt)),
        aes,
        tag_len,
        tag: None,
    };
    Ok(node_object(
        Some(prototype),
        State::Cipher(Box::new(cipher)),
        context,
    ))
}

fn with_cipher<R>(
    this: &JsValue,
    context: &mut Context,
    f: impl FnOnce(&mut Cipher) -> R,
) -> JsResult<R> {
    let outcome = with_state(this, |state, _| match state {
        State::Cipher(cipher) => Some(f(cipher)),
        _ => None,
    })?;
    outcome.ok_or_else(|| coded_error(context, "Unsupported state", "ERR_CRYPTO_INVALID_STATE"))
}

fn cipher_update(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let data = data_bytes(&arg(args, 0), &arg(args, 1), context)?;
    let out = with_cipher(this, context, |c| c.update(&data))?;
    bytes_out(out, &arg(args, 2), context)
}

fn cipher_final(this: &JsValue, context: &mut Context) -> JsResult<Vec<u8>> {
    let outcome = with_cipher(this, context, |c| c.finish())?;
    let out = outcome.map_err(|message| {
        let code = if message == "bad decrypt" {
            "ERR_OSSL_BAD_DECRYPT"
        } else {
            "ERR_CRYPTO_INVALID_STATE"
        };
        coded_error(context, message, code)
    })?;
    // Kept for `getAuthTag`; nothing more can be fed it.
    Ok(out)
}

const CIPHER_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("update", 3, cipher_update),
    ("final", 1, |this, args, cx| {
        let out = cipher_final(this, cx)?;
        bytes_out(out, &arg(args, 0), cx)
    }),
    ("setAAD", 2, |this, args, cx| {
        let aad = data_bytes(&arg(args, 0), &JsValue::undefined(), cx)?;
        with_cipher(this, cx, |c| {
            if let Some(gcm) = c.gcm.as_mut() {
                gcm.aad.extend_from_slice(&aad);
            }
        })?;
        Ok(this.clone())
    }),
    ("getAuthTag", 0, |this, _, cx| {
        let tag = with_cipher(this, cx, |c| if c.encrypt { c.tag.clone() } else { None })?;
        match tag {
            Some(tag) => crate::encoding::make_buffer(cx, tag),
            None => Err(coded_error(
                cx,
                "Invalid state for operation getAuthTag",
                "ERR_CRYPTO_INVALID_STATE",
            )),
        }
    }),
    ("setAuthTag", 2, |this, args, cx| {
        let tag = data_bytes(&arg(args, 0), &arg(args, 1), cx)?;
        if tag.is_empty() || tag.len() > 16 {
            return Err(coded_error(
                cx,
                "Invalid authentication tag length",
                "ERR_CRYPTO_INVALID_AUTH_TAG",
            ));
        }
        with_cipher(this, cx, |c| c.tag = Some(tag))?;
        Ok(this.clone())
    }),
    ("setAutoPadding", 1, |this, args, cx| {
        let on = args.first().is_none_or(JsValue::to_boolean);
        with_cipher(this, cx, |c| c.padding = on)?;
        Ok(this.clone())
    }),
    ("write", 3, |this, args, cx| {
        let data = data_bytes(&arg(args, 0), &arg(args, 1), cx)?;
        let out = with_cipher(this, cx, |c| c.update(&data))?;
        with_state(this, |_, output| output.extend(out))?;
        callback_soon(args, cx);
        Ok(true.into())
    }),
    ("end", 3, |this, args, cx| {
        let first = arg(args, 0);
        if !first.is_undefined() && !first.is_callable() {
            let data = data_bytes(&first, &arg(args, 1), cx)?;
            let out = with_cipher(this, cx, |c| c.update(&data))?;
            with_state(this, |_, output| output.extend(out))?;
        }
        match cipher_final(this, cx) {
            Ok(out) => {
                with_state(this, |_, output| output.extend(out))?;
            }
            // As a stream, the failure is an `error` event.
            Err(error) => {
                let error = error.into_opaque(cx)?;
                crate::native::invoke(this, "emit", &[js_text("error"), error], cx)?;
            }
        }
        callback_soon(args, cx);
        Ok(this.clone())
    }),
    ("read", 1, read_output),
    ("setEncoding", 1, |this, _, _| Ok(this.clone())),
];

// ─── Node's crypto: keys ────────────────────────────────────────────────────────────────────

/// A secret `KeyObject`'s bytes.
#[derive(Trace, JsData)]
pub(super) struct SecretKey {
    #[boa_heap(ignore)]
    bytes: Vec<u8>,
}

pub(super) fn secret_of(value: &JsValue) -> Option<Vec<u8>> {
    let object = value.as_object()?;
    let data = object.downcast_ref::<SecretKey>()?;
    Some(data.bytes.clone())
}

pub(super) fn make_secret(bytes: Vec<u8>, context: &mut Context) -> JsResult<JsValue> {
    let prototype = crate::modules::node_module(context, "crypto")
        .and_then(|crypto| get(&crypto, "KeyObject", context))
        .and_then(|class| get(&class, "prototype", context))
        .ok()
        .and_then(|p| p.as_object());
    let size = bytes.len();
    let key = JsObject::from_proto_and_data_in(prototype, SecretKey { bytes }, context.heap_mut());
    key.set(js_string!("type"), js_text("secret"), false, context)?;
    key.set(js_string!("symmetricKeySize"), size, false, context)?;
    Ok(key.into())
}

pub(super) const KEY_OBJECT_METHODS: &[(&str, usize, NativeFunctionPointer)] = &[
    ("export", 1, node_asym::key_object_export),
    ("equals", 1, node_asym::key_object_equals),
];

/// Installs `createHash`/`Hash`, `createHmac`/`Hmac`, `createCipheriv`/`Cipheriv`, and
/// `createDecipheriv`/`Decipheriv` onto the `crypto` module object.
pub(super) fn install_ciphers(context: &mut Context, module: &JsObject) -> JsResult<()> {
    let hash = emitter_prototype(context, HASH_METHODS)?;
    let hash_shape = JsObject::<NodeCrypto>::shared_shape_for_proto_in(
        &context.root_shape,
        hash.clone(),
        &mut context.heap,
    );
    *crate::shared(context).crypto_hash_shape.borrow_mut() = hash_shape;
    maker(
        context,
        module,
        ("createHash", "Hash"),
        &hash,
        |_, args, prototype, cx| {
            let alg = hash_alg_arg(args.first().unwrap_or(&JsValue::undefined()), cx)?;
            let shape_ptr = crate::shared(cx)
                .crypto_hash_shape
                .borrow()
                .as_ref()
                .map(boa_engine::object::shape::Shape::cell_ptr);
            Ok(alloc_cached_crypto(
                shape_ptr,
                prototype,
                State::Hash(Hasher::new(alg)),
                cx,
            ))
        },
    )?;
    let hmac = emitter_prototype(context, HASH_METHODS)?;
    let hmac_shape = JsObject::<NodeCrypto>::shared_shape_for_proto_in(
        &context.root_shape,
        hmac.clone(),
        &mut context.heap,
    );
    *crate::shared(context).crypto_hmac_shape.borrow_mut() = hmac_shape;
    maker(
        context,
        module,
        ("createHmac", "Hmac"),
        &hmac,
        |_, args, prototype, cx| {
            let alg = hash_alg_arg(args.first().unwrap_or(&JsValue::undefined()), cx)?;
            let key_val = args.get(1);
            let mac = if let Some(kv) = key_val {
                if let Some(m) = kv
                    .with_object(|obj| {
                        boa_engine::object::cell::cell_view_byte_slice_with(obj.cell_ptr(), |b| {
                            Mac::new(alg, b)
                        })
                    })
                    .flatten()
                {
                    m
                } else if let Some(s) = kv.as_string()
                    && let boa_engine::string::JsStrVariant::Latin1(b) = s.as_str().variant()
                    && b.is_ascii()
                {
                    Mac::new(alg, b)
                } else {
                    let key = key_bytes(kv, &JsValue::undefined(), cx)?;
                    Mac::new(alg, &key)
                }
            } else {
                let key = key_bytes(&JsValue::undefined(), &JsValue::undefined(), cx)?;
                Mac::new(alg, &key)
            };
            let shape_ptr = crate::shared(cx)
                .crypto_hmac_shape
                .borrow()
                .as_ref()
                .map(boa_engine::object::shape::Shape::cell_ptr);
            Ok(alloc_cached_crypto(
                shape_ptr,
                prototype,
                State::Hmac(mac),
                cx,
            ))
        },
    )?;
    let cipher = emitter_prototype(context, CIPHER_METHODS)?;
    maker(
        context,
        module,
        ("createCipheriv", "Cipheriv"),
        &cipher,
        |_, args, prototype, cx| create_cipher(args, true, prototype, cx),
    )?;
    let decipher = emitter_prototype(context, CIPHER_METHODS)?;
    maker(
        context,
        module,
        ("createDecipheriv", "Decipheriv"),
        &decipher,
        |_, args, prototype, cx| create_cipher(args, false, prototype, cx),
    )?;
    Ok(())
}

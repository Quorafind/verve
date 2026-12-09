//! `crypto.X509Certificate`: a certificate read from PEM or DER, answering what Node's class
//! answers: its names, validity, fingerprints, key and extensions, and whether it matches a
//! host, an address or another certificate.
//!
//! The certificate is kept as its DER on a hidden property; every member parses it again, which
//! costs microseconds for the few kilobytes a certificate is. What is read from it and how it
//! is written is [`cert`]'s.
//!
//! Where OpenSSL can do what this runtime cannot — the public key of a curve or algorithm it has
//! no key for, a signature algorithm it cannot check — the member throws
//! `ERR_FEATURE_UNAVAILABLE_ON_PLATFORM` instead of answering wrongly.

mod cert;

use boa_engine::{
    Context, JsData, JsError, JsNativeError, JsObject, JsResult, JsString, JsValue, js_string,
    native_function::NativeFunctionPointer,
    object::builtins::{JsArray, JsDataView, JsDate, JsTypedArray},
};
use boa_heap::Trace;
use x509_parser::certificate::X509Certificate;

use super::HashAlg;
use super::keys::encode_pem;
use super::node_asym::{asym_key_of, make_asym_key_object};
use super::secret_of;
use crate::native::{
    ClassSpec, NewOnly, arg, array, coded_error, coded_type_error, function, get, hidden,
    invalid_arg_type, js_text, object, text_of,
};
use cert::{Kind, NameStyle};

/// The certificate behind an `X509Certificate`: its DER.
#[derive(Trace, JsData)]
struct Handle {
    #[boa_heap(ignore)]
    der: Vec<u8>,
}

/// The property a certificate keeps its [`Handle`] under.
fn handle_key(context: &mut Context) -> JsResult<boa_engine::property::PropertyKey> {
    crate::util::symbol_for(context, "verve.x509.handle")?.to_property_key(context)
}

/// The DER of the certificate `value` is, or `None` if it is not one.
fn der_of(value: &JsValue, context: &mut Context) -> JsResult<Option<Vec<u8>>> {
    let Some(object) = value.as_object() else {
        return Ok(None);
    };
    let key = handle_key(context)?;
    let handle = object.get(key, context)?;
    Ok(handle.as_object().and_then(|handle| {
        handle
            .downcast_ref::<Handle>()
            .map(|handle| handle.der.clone())
    }))
}

/// Runs `f` on the certificate `this` is, with its DER.
fn with_cert<T>(
    this: &JsValue,
    context: &mut Context,
    f: impl FnOnce(&X509Certificate<'_>, &[u8], &mut Context) -> JsResult<T>,
) -> JsResult<T> {
    let Some(der) = der_of(this, context)? else {
        return Err(coded_type_error(
            context,
            "Value of \"this\" must be of type X509Certificate",
            "ERR_INVALID_THIS",
        ));
    };
    let Some(certificate) = cert::parse(&der) else {
        return Err(crate::native::error("The certificate cannot be read again"));
    };
    f(&certificate, &der, context)
}

fn unavailable(context: &mut Context, what: &str) -> JsError {
    coded_error(
        context,
        &format!("{what} is not supported by this runtime"),
        "ERR_FEATURE_UNAVAILABLE_ON_PLATFORM",
    )
}

/// `ERR_INVALID_ARG_VALUE`: the argument has the right type and a value that will not do.
fn invalid_value(context: &mut Context, name: &str, value: &JsValue) -> JsError {
    let kind = if name.contains('.') {
        "property"
    } else {
        "argument"
    };
    let shown = crate::util::default_options(context)
        .and_then(|options| crate::util::inspect(value, &options, context))
        .unwrap_or_default();
    coded_type_error(
        context,
        &format!("The {kind} '{name}' is invalid. Received {shown}"),
        "ERR_INVALID_ARG_VALUE",
    )
}

// ─── The constructor ──────────────────────────────────────────────────────────────────────────

fn is_view(value: &JsValue) -> bool {
    value.as_object().is_some_and(|object| {
        JsTypedArray::from_object(object.clone()).is_ok()
            || JsDataView::from_object(object.clone()).is_ok()
    })
}

/// An OpenSSL failure as an `Error` with Node's `library`, `reason` and `code`.
fn ossl_error(context: &mut Context, failure: cert::Failure) -> JsError {
    let error = JsNativeError::error()
        .with_message(failure.message)
        .into_opaque(context);
    for (key, value) in [
        ("library", failure.library),
        ("reason", failure.reason),
        ("code", failure.code),
    ] {
        let _ = error.set(JsString::from(key), js_text(value), false, context);
    }
    JsError::from_opaque(error.into())
}

fn init(target: &JsObject, args: &[JsValue], context: &mut Context) -> JsResult<()> {
    let input = arg(args, 0);
    let bytes = if input.is_string() {
        text_of(&input, context)?.into_bytes()
    } else if is_view(&input) {
        crate::encoding::bytes_of(&input, context)?.unwrap_or_default()
    } else {
        return Err(invalid_arg_type(
            context,
            "buffer",
            "of type string or an instance of Buffer, TypedArray, or DataView",
            &input,
        ));
    };
    let der = cert::certificate_der(&bytes).map_err(|failure| ossl_error(context, failure))?;
    let handle = JsObject::from_proto_and_data_in(None, Handle { der }, context.heap_mut());
    let key = handle_key(context)?;
    hidden(target, key, handle, context)
}

// ─── Getters ──────────────────────────────────────────────────────────────────────────────────

fn text_getter(
    this: &JsValue,
    context: &mut Context,
    read: fn(&X509Certificate<'_>, &[u8]) -> Option<String>,
) -> JsResult<JsValue> {
    with_cert(this, context, |x, der, _| {
        Ok(read(x, der).map_or_else(JsValue::undefined, |text| js_text(&text)))
    })
}

fn date(time: x509_parser::time::ASN1Time, context: &mut Context) -> JsResult<JsValue> {
    let date = JsDate::new(context);
    date.set_time(time.timestamp() as f64 * 1000.0, context)?;
    Ok(date.into())
}

/// What a getter answers, made once and kept: Node answers the same object every time.
fn cached(
    this: &JsValue,
    name: &str,
    context: &mut Context,
    make: impl FnOnce(&X509Certificate<'_>, &[u8], &mut Context) -> JsResult<JsValue>,
) -> JsResult<JsValue> {
    let slot = crate::util::symbol_for(context, &format!("verve.x509.{name}"))?
        .to_property_key(context)?;
    with_cert(this, context, |x, der, context| {
        let Some(owner) = this.as_object() else {
            return Ok(JsValue::undefined());
        };
        let kept = owner.get(slot.clone(), context)?;
        if !kept.is_undefined() {
            return Ok(kept);
        }
        let made = make(x, der, context)?;
        if !made.is_undefined() {
            hidden(&owner, slot, made.clone(), context)?;
        }
        Ok(made)
    })
}

fn public_key(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    cached(this, "publicKey", context, |x, _, context| {
        let key = cert::public_key(x)
            .map_err(|what| unavailable(context, &format!("The certificate's {what}")))?;
        make_asym_key_object(key, context)
    })
}

fn getters(context: &mut Context, prototype: &JsObject) -> JsResult<()> {
    let list: &[(&str, NativeFunctionPointer, Option<NativeFunctionPointer>)] = &[
        (
            "subject",
            |this, _, cx| {
                text_getter(this, cx, |x, _| {
                    Some(cert::print_name(x.subject(), NameStyle::Multiline))
                })
            },
            None,
        ),
        (
            "subjectAltName",
            |this, _, cx| text_getter(this, cx, |x, _| cert::subject_alt_name(x)),
            None,
        ),
        (
            "issuer",
            |this, _, cx| {
                text_getter(this, cx, |x, _| {
                    Some(cert::print_name(x.issuer(), NameStyle::Multiline))
                })
            },
            None,
        ),
        (
            "issuerCertificate",
            |_, _, _| Ok(JsValue::undefined()),
            None,
        ),
        (
            "infoAccess",
            |this, _, cx| text_getter(this, cx, |x, _| cert::info_access(x)),
            None,
        ),
        (
            "validFrom",
            |this, _, cx| {
                text_getter(this, cx, |x, _| {
                    Some(cert::time_text(x.validity().not_before))
                })
            },
            None,
        ),
        (
            "validTo",
            |this, _, cx| {
                text_getter(this, cx, |x, _| {
                    Some(cert::time_text(x.validity().not_after))
                })
            },
            None,
        ),
        (
            "validFromDate",
            |this, _, cx| {
                cached(this, "validFromDate", cx, |x, _, cx| {
                    date(x.validity().not_before, cx)
                })
            },
            None,
        ),
        (
            "validToDate",
            |this, _, cx| {
                cached(this, "validToDate", cx, |x, _, cx| {
                    date(x.validity().not_after, cx)
                })
            },
            None,
        ),
        (
            "fingerprint",
            |this, _, cx| {
                text_getter(this, cx, |_, der| {
                    Some(cert::fingerprint(der, HashAlg::Sha1))
                })
            },
            None,
        ),
        (
            "fingerprint256",
            |this, _, cx| {
                text_getter(this, cx, |_, der| {
                    Some(cert::fingerprint(der, HashAlg::Sha256))
                })
            },
            None,
        ),
        (
            "fingerprint512",
            |this, _, cx| {
                text_getter(this, cx, |_, der| {
                    Some(cert::fingerprint(der, HashAlg::Sha512))
                })
            },
            None,
        ),
        (
            "keyUsage",
            |this, _, cx| {
                cached(this, "keyUsage", cx, |x, _, cx| {
                    Ok(
                        cert::extended_key_usage(x).map_or_else(JsValue::undefined, |usages| {
                            array(cx, usages.iter().map(|usage| js_text(usage)).collect())
                        }),
                    )
                })
            },
            None,
        ),
        (
            "serialNumber",
            |this, _, cx| text_getter(this, cx, |x, _| Some(cert::serial_number(x))),
            None,
        ),
        (
            "raw",
            |this, _, cx| {
                cached(this, "raw", cx, |_, der, cx| {
                    crate::encoding::make_buffer(cx, der.to_vec())
                })
            },
            None,
        ),
        ("publicKey", public_key, None),
        (
            "ca",
            |this, _, cx| with_cert(this, cx, |x, _, _| Ok(cert::is_ca(x).into())),
            None,
        ),
    ];
    crate::native::accessors(context, prototype, list)
}

// ─── Methods ──────────────────────────────────────────────────────────────────────────────────

fn to_pem(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    with_cert(this, context, |_, der, _| {
        Ok(js_text(&encode_pem("CERTIFICATE", der)))
    })
}

/// The string argument `name`, or Node's `ERR_INVALID_ARG_TYPE`.
fn string_arg(args: &[JsValue], at: usize, name: &str, context: &mut Context) -> JsResult<String> {
    let value = arg(args, at);
    if !value.is_string() {
        return Err(invalid_arg_type(context, name, "of type string", &value));
    }
    text_of(&value, context)
}

/// Node's `getFlags`: the options of `checkHost`, `checkEmail` and `checkIP` as OpenSSL's flags.
fn flags_of(options: &JsValue, context: &mut Context) -> JsResult<u32> {
    if options.is_undefined() {
        return Ok(0);
    }
    let is_plain = options.as_object().is_some_and(|object| {
        !object.is_callable() && JsArray::from_object(object.clone()).is_err()
    });
    if !is_plain {
        return Err(invalid_arg_type(
            context,
            "options",
            "of type object",
            options,
        ));
    }
    let subject = get(options, "subject", context)?;
    let subject = if subject.is_undefined() {
        "default".to_owned()
    } else if subject.is_string() {
        text_of(&subject, context)?
    } else {
        return Err(invalid_arg_type(
            context,
            "options.subject",
            "of type string",
            &subject,
        ));
    };
    let mut flag = |name: &str, default: bool| -> JsResult<bool> {
        let value = get(options, name, context)?;
        match value.as_boolean() {
            _ if value.is_undefined() => Ok(default),
            Some(flag) => Ok(flag),
            None => Err(invalid_arg_type(
                context,
                &format!("options.{name}"),
                "of type boolean",
                &value,
            )),
        }
    };
    let wildcards = flag("wildcards", true)?;
    let partial = flag("partialWildcards", true)?;
    let multi_label = flag("multiLabelWildcards", false)?;
    let single_label = flag("singleLabelSubdomains", false)?;
    let mut flags = match subject.as_str() {
        "default" => 0,
        "always" => cert::ALWAYS_CHECK_SUBJECT,
        "never" => cert::NEVER_CHECK_SUBJECT,
        _ => {
            let value = js_text(&subject);
            return Err(invalid_value(context, "options.subject", &value));
        }
    };
    for (set, bit) in [
        (!wildcards, cert::NO_WILDCARDS),
        (!partial, cert::NO_PARTIAL_WILDCARDS),
        (multi_label, cert::MULTI_LABEL_WILDCARDS),
        (single_label, cert::SINGLE_LABEL_SUBDOMAINS),
    ] {
        if set {
            flags |= bit;
        }
    }
    Ok(flags)
}

fn check_host(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let name = string_arg(args, 0, "name", context)?;
    let flags = flags_of(&arg(args, 1), context)?;
    with_cert(this, context, |x, _, cx| {
        match cert::check_name(x, Kind::Host, name.as_bytes(), flags) {
            // The name is answered the way OpenSSL hands it over: one byte to a character.
            Ok(Some(found)) => Ok(js_text(
                &found.iter().map(|b| char::from(*b)).collect::<String>(),
            )),
            Ok(None) => Ok(JsValue::undefined()),
            Err(()) => Err(coded_type_error(
                cx,
                "Invalid name",
                "ERR_INVALID_ARG_VALUE",
            )),
        }
    })
}

fn check_email(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let email = string_arg(args, 0, "email", context)?;
    let flags = flags_of(&arg(args, 1), context)?;
    with_cert(this, context, |x, _, cx| {
        match cert::check_name(x, Kind::Email, email.as_bytes(), flags) {
            Ok(Some(_)) => Ok(js_text(&email)),
            Ok(None) => Ok(JsValue::undefined()),
            Err(()) => Err(coded_type_error(
                cx,
                "Invalid name",
                "ERR_INVALID_ARG_VALUE",
            )),
        }
    })
}

fn check_ip(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let ip = string_arg(args, 0, "ip", context)?;
    let flags = flags_of(&arg(args, 1), context)?;
    with_cert(this, context, |x, _, cx| {
        let Some(address) = cert::parse_ip(&ip) else {
            return Err(coded_type_error(cx, "Invalid IP", "ERR_INVALID_ARG_VALUE"));
        };
        match cert::check_name(x, Kind::Address, &address, flags) {
            Ok(Some(_)) => Ok(js_text(&ip)),
            _ => Ok(JsValue::undefined()),
        }
    })
}

fn check_issued(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let other = arg(args, 0);
    let Some(other_der) = der_of(&other, context)? else {
        return Err(invalid_arg_type(
            context,
            "otherCert",
            "an instance of X509Certificate",
            &other,
        ));
    };
    with_cert(this, context, |x, _, _| {
        let issuer = cert::parse(&other_der)
            .ok_or_else(|| crate::native::error("The certificate cannot be read again"))?;
        Ok(cert::check_issued(&issuer, x).into())
    })
}

/// A `KeyObject` argument that must be a `kind` key: Node's checks, in Node's words.
fn key_arg(
    value: &JsValue,
    private: bool,
    context: &mut Context,
) -> JsResult<super::keys::AsymKey> {
    if let Some(key) = asym_key_of(value) {
        if key.is_private() == private {
            return Ok(key);
        }
        return Err(invalid_value(context, "pkey", value));
    }
    if secret_of(value).is_some() {
        return Err(invalid_value(context, "pkey", value));
    }
    Err(invalid_arg_type(
        context,
        "pkey",
        "an instance of KeyObject",
        value,
    ))
}

fn check_private_key(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let key = key_arg(&arg(args, 0), true, context)?;
    with_cert(this, context, |x, _, cx| {
        cert::has_public_key(x, &key)
            .map(JsValue::from)
            .map_err(|what| unavailable(cx, &format!("The certificate's {what}")))
    })
}

fn verify(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let key = key_arg(&arg(args, 0), false, context)?;
    with_cert(this, context, |x, _, cx| {
        cert::verify_signature(x, &key)
            .map(JsValue::from)
            .map_err(|what| unavailable(cx, &format!("Checking a {what}")))
    })
}

// ─── toLegacyObject ───────────────────────────────────────────────────────────────────────────

/// An object with no prototype: what Node's legacy certificate objects use for names.
fn bare_object(context: &mut Context) -> JsObject {
    let made = object(context);
    made.set_prototype_in(None, context.heap_mut());
    made
}

/// `values` under `key`, an array of the values when there is more than one.
fn push_value(target: &JsObject, key: &str, value: &str, context: &mut Context) -> JsResult<()> {
    let key = JsString::from(key);
    let existing = target.get(key.clone(), context)?;
    let next = match existing.as_object() {
        Some(list) => {
            JsArray::from_object(list.clone())?.push(js_text(value), context)?;
            return Ok(());
        }
        _ if existing.is_undefined() => js_text(value),
        _ => array(context, vec![existing, js_text(value)]),
    };
    target.set(key, next, false, context)?;
    Ok(())
}

fn name_object(name: &x509_parser::x509::X509Name<'_>, context: &mut Context) -> JsResult<JsValue> {
    let target = bare_object(context);
    for (key, value) in cert::name_entries(name) {
        push_value(&target, &key, &value, context)?;
    }
    Ok(target.into())
}

fn to_legacy(this: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    with_cert(this, context, |x, der, cx| {
        let legacy = object(cx);
        let put = |key: &str, value: JsValue, cx: &mut Context| -> JsResult<()> {
            legacy.set(JsString::from(key), value, false, cx)?;
            Ok(())
        };
        put("subject", name_object(x.subject(), cx)?, cx)?;
        put("issuer", name_object(x.issuer(), cx)?, cx)?;
        if let Some(names) = cert::subject_alt_name(x) {
            put("subjectaltname", js_text(&names), cx)?;
        }
        if let Some(access) = cert::info_access(x) {
            let table = bare_object(cx);
            for (key, value) in cert::info_access_pairs(&access) {
                push_array_value(&table, &key, &value, cx)?;
            }
            put("infoAccess", table.into(), cx)?;
        }
        put("ca", cert::is_ca(x).into(), cx)?;
        match cert::key_fields(x) {
            cert::KeyFields::Rsa {
                modulus,
                bits,
                exponent,
                spki,
            } => {
                put("modulus", js_text(&modulus), cx)?;
                put("bits", bits.into(), cx)?;
                put("exponent", js_text(&exponent), cx)?;
                put("pubkey", crate::encoding::make_buffer(cx, spki)?, cx)?;
            }
            cert::KeyFields::Ec {
                bits,
                point,
                curve,
                nist,
            } => {
                put("bits", bits.into(), cx)?;
                put("pubkey", crate::encoding::make_buffer(cx, point)?, cx)?;
                put("asn1Curve", js_text(curve), cx)?;
                if let Some(nist) = nist {
                    put("nistCurve", js_text(nist), cx)?;
                }
            }
            cert::KeyFields::None => {}
        }
        put(
            "valid_from",
            js_text(&cert::time_text(x.validity().not_before)),
            cx,
        )?;
        put(
            "valid_to",
            js_text(&cert::time_text(x.validity().not_after)),
            cx,
        )?;
        for (key, hash) in [
            ("fingerprint", HashAlg::Sha1),
            ("fingerprint256", HashAlg::Sha256),
            ("fingerprint512", HashAlg::Sha512),
        ] {
            put(key, js_text(&cert::fingerprint(der, hash)), cx)?;
        }
        if let Some(usages) = cert::extended_key_usage(x) {
            let items = usages.iter().map(|usage| js_text(usage)).collect();
            put("ext_key_usage", array(cx, items), cx)?;
        }
        put("serialNumber", js_text(&cert::serial_number(x)), cx)?;
        put("raw", crate::encoding::make_buffer(cx, der.to_vec())?, cx)?;
        Ok(legacy.into())
    })
}

/// Pushes `value` on the array under `key`, making the array first.
fn push_array_value(
    target: &JsObject,
    key: &str,
    value: &str,
    context: &mut Context,
) -> JsResult<()> {
    let key = JsString::from(key);
    let existing = target.get(key.clone(), context)?;
    match existing.as_object() {
        Some(list) => {
            JsArray::from_object(list.clone())?.push(js_text(value), context)?;
        }
        None => {
            let list = array(context, vec![js_text(value)]);
            target.set(key, list, false, context)?;
        }
    }
    Ok(())
}

// ─── Inspecting ───────────────────────────────────────────────────────────────────────────────

/// `[util.inspect.custom](depth, options, inspect)`: the members Node shows, under the class's name.
fn inspect_custom(this: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if arg(args, 0).to_number(context)? < 0.0 {
        return Ok(this.clone());
    }
    let given = arg(args, 1);
    let options = object(context);
    if let Some(given) = given.as_object() {
        for key in given.own_property_keys(context)? {
            let value = given.get(key.clone(), context)?;
            options.set(key, value, false, context)?;
        }
    }
    let depth = get(&given, "depth", context)?;
    let depth = if depth.is_null_or_undefined() {
        JsValue::null()
    } else {
        (depth.to_number(context)? - 1.0).into()
    };
    options.set(js_string!("depth"), depth, false, context)?;
    let shown = object(context);
    for name in [
        "subject",
        "subjectAltName",
        "issuer",
        "infoAccess",
        "validFrom",
        "validTo",
        "validFromDate",
        "validToDate",
        "fingerprint",
        "fingerprint256",
        "fingerprint512",
        "keyUsage",
        "serialNumber",
    ] {
        let value = get(this, name, context)?;
        shown.set(JsString::from(name), value, false, context)?;
    }
    let inspect = arg(args, 2);
    let text = if inspect.is_callable() {
        let outcome = crate::call(
            context,
            &inspect,
            &JsValue::undefined(),
            &[shown.into(), options.into()],
        )?;
        text_of(&outcome, context)?
    } else {
        let defaults = crate::util::default_options(context)?;
        crate::util::inspect(&shown.into(), &defaults, context)?
    };
    Ok(js_text(&format!("X509Certificate {text}")))
}

// ─── The class ────────────────────────────────────────────────────────────────────────────────

pub(super) fn install(context: &mut Context, module: &JsObject) -> JsResult<()> {
    let (class, prototype) = crate::native::class(
        context,
        ClassSpec {
            name: "X509Certificate",
            length: 1,
            init,
            methods: &[
                ("toString", 0, to_pem),
                ("toJSON", 0, to_pem),
                ("checkHost", 2, check_host),
                ("checkEmail", 2, check_email),
                ("checkIP", 2, check_ip),
                ("checkIssued", 1, check_issued),
                ("checkPrivateKey", 1, check_private_key),
                ("verify", 1, verify),
                ("toLegacyObject", 0, to_legacy),
            ],
            new_only: Some(NewOnly::Class),
            ..Default::default()
        },
    )?;
    getters(context, &prototype)?;
    let custom =
        crate::util::symbol_for(context, "nodejs.util.inspect.custom")?.to_property_key(context)?;
    let inspect = function(context, "[nodejs.util.inspect.custom]", 2, inspect_custom);
    hidden(&prototype, custom, inspect, context)?;
    module.set(js_string!("X509Certificate"), class, false, context)?;
    Ok(())
}

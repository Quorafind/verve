//! What an X.509 certificate says, read the way OpenSSL reads it and Node reports it: names and
//! alternative names as text, validity, fingerprints, `ca`, the key's legacy fields, and the
//! matching `checkHost`, `checkEmail`, `checkIP`, `checkIssued` and signature checks.
//!
//! Everything here works on a parsed [`X509Certificate`] and plain bytes; the JavaScript class is
//! `super`'s.

use x509_parser::asn1_rs::ToDer;
use x509_parser::certificate::X509Certificate;
use x509_parser::extensions::{GeneralName, ParsedExtension};
use x509_parser::prelude::FromDer;
use x509_parser::x509::X509Name;

use crate::crypto::HashAlg;
use crate::crypto::keys::{AsymKey, Tlv, read_tlv};
use crate::crypto::ops::{self, RsaSignPadding};

// ─── Reading a certificate from PEM or DER ────────────────────────────────────────────────────

/// An OpenSSL error as Node shows it: `error:0480006C:PEM routines::no start line`.
pub(super) struct Failure {
    pub(super) message: String,
    pub(super) library: &'static str,
    pub(super) reason: &'static str,
    pub(super) code: &'static str,
}

fn failure(
    library_id: u32,
    library: &'static str,
    reason_id: u32,
    reason: &'static str,
    code: &'static str,
) -> Failure {
    Failure {
        message: format!(
            "error:{:08X}:{library}::{reason}",
            (library_id << 23) | reason_id
        ),
        library,
        reason,
        code,
    }
}

fn no_start_line() -> Failure {
    failure(
        9,
        "PEM routines",
        108,
        "no start line",
        "ERR_OSSL_PEM_NO_START_LINE",
    )
}

fn bad_end_line() -> Failure {
    failure(
        9,
        "PEM routines",
        102,
        "bad end line",
        "ERR_OSSL_PEM_BAD_END_LINE",
    )
}

fn bad_base64() -> Failure {
    failure(
        9,
        "PEM routines",
        100,
        "bad base64 decode",
        "ERR_OSSL_PEM_BAD_BASE64_DECODE",
    )
}

fn wrong_tag() -> Failure {
    failure(
        13,
        "asn1 encoding routines",
        168,
        "wrong tag",
        "ERR_OSSL_ASN1_WRONG_TAG",
    )
}

/// The first certificate PEM block of `input`: blocks of other kinds are passed over, as
/// `PEM_read_bio_X509_AUX` passes them. `None` when there is no such block.
fn pem_block(input: &[u8]) -> Result<Option<Vec<u8>>, Failure> {
    let text = String::from_utf8_lossy(input);
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let Some(label) = line
            .trim_end()
            .strip_prefix("-----BEGIN ")
            .and_then(|rest| rest.strip_suffix("-----"))
        else {
            continue;
        };
        let mut body = String::new();
        let mut closed = false;
        for line in lines.by_ref() {
            let line = line.trim();
            if let Some(end) = line.strip_prefix("-----END ") {
                if end.strip_suffix("-----") != Some(label) {
                    return Err(bad_end_line());
                }
                closed = true;
                break;
            }
            body.push_str(line);
        }
        if !closed {
            return Err(bad_end_line());
        }
        if matches!(
            label,
            "CERTIFICATE" | "X509 CERTIFICATE" | "TRUSTED CERTIFICATE"
        ) {
            return crate::encoding::unbase64(&body)
                .map(Some)
                .ok_or_else(bad_base64);
        }
    }
    Ok(None)
}

pub(super) fn parse(der: &[u8]) -> Option<X509Certificate<'_>> {
    X509Certificate::from_der(der)
        .ok()
        .map(|(_, certificate)| certificate)
}

/// The DER of the certificate `input` holds: its first PEM block, or the DER itself (anything
/// after the certificate is ignored, as OpenSSL ignores it).
pub(super) fn certificate_der(input: &[u8]) -> Result<Vec<u8>, Failure> {
    match pem_block(input)? {
        Some(der) => parse(&der)
            .map(|certificate| certificate.as_raw().to_vec())
            .ok_or_else(wrong_tag),
        None => parse(input)
            .map(|certificate| certificate.as_raw().to_vec())
            .ok_or_else(no_start_line),
    }
}

// ─── Small DER helpers ────────────────────────────────────────────────────────────────────────

/// An object identifier's contents as its dotted text.
fn oid_text(bytes: &[u8]) -> String {
    let Some((&first, rest)) = bytes.split_first() else {
        return String::new();
    };
    let mut text = format!("{}.{}", first / 40, first % 40);
    let mut arc = 0u64;
    for &byte in rest {
        arc = (arc << 7) | u64::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            text.push_str(&format!(".{arc}"));
            arc = 0;
        }
    }
    text
}

/// The elements of a DER `SEQUENCE OF` given whole.
fn elements(sequence: &[u8]) -> Vec<Tlv<'_>> {
    let mut found = Vec::new();
    let Some(outer) = read_tlv(sequence) else {
        return found;
    };
    let mut rest = outer.body;
    while let Some(tlv) = read_tlv(rest) {
        rest = tlv.rest;
        found.push(tlv);
    }
    found
}

fn hex_upper(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect()
}

fn without_leading_zeros(bytes: &[u8]) -> &[u8] {
    let skip = bytes.iter().take_while(|b| **b == 0).count();
    &bytes[skip..]
}

/// The contents of the extension `oid`, a DER value.
fn extension<'a>(x: &'a X509Certificate<'_>, oid: &str) -> Option<&'a [u8]> {
    x.tbs_certificate
        .iter_extensions()
        .find(|extension| extension.oid.to_id_string() == oid)
        .map(|extension| extension.value)
}

// ─── Names ────────────────────────────────────────────────────────────────────────────────────

/// OpenSSL's short names for the attribute types names are mostly made of.
const SHORT_NAMES: &[(&str, &str)] = &[
    ("2.5.4.3", "CN"),
    ("2.5.4.4", "SN"),
    ("2.5.4.5", "serialNumber"),
    ("2.5.4.6", "C"),
    ("2.5.4.7", "L"),
    ("2.5.4.8", "ST"),
    ("2.5.4.9", "street"),
    ("2.5.4.10", "O"),
    ("2.5.4.11", "OU"),
    ("2.5.4.12", "title"),
    ("2.5.4.13", "description"),
    ("2.5.4.15", "businessCategory"),
    ("2.5.4.16", "postalAddress"),
    ("2.5.4.17", "postalCode"),
    ("2.5.4.42", "GN"),
    ("2.5.4.43", "initials"),
    ("2.5.4.44", "generationQualifier"),
    ("2.5.4.45", "x500UniqueIdentifier"),
    ("2.5.4.46", "dnQualifier"),
    ("2.5.4.65", "pseudonym"),
    ("2.5.4.97", "organizationIdentifier"),
    ("0.9.2342.19200300.100.1.1", "UID"),
    ("0.9.2342.19200300.100.1.25", "DC"),
    ("1.2.840.113549.1.9.1", "emailAddress"),
    ("1.2.840.113549.1.9.2", "unstructuredName"),
    ("1.3.6.1.4.1.311.60.2.1.1", "jurisdictionL"),
    ("1.3.6.1.4.1.311.60.2.1.2", "jurisdictionST"),
    ("1.3.6.1.4.1.311.60.2.1.3", "jurisdictionC"),
];

fn short_name(oid: &str) -> String {
    SHORT_NAMES
        .iter()
        .find(|(known, _)| *known == oid)
        .map_or_else(|| oid.to_owned(), |(_, name)| (*name).to_owned())
}

/// What an attribute's string says, as UTF-8 text: any of ASN.1's string types. `None` for a
/// value that is not a string.
fn attribute_text(tag: u32, bytes: &[u8]) -> Option<String> {
    Some(match tag {
        12 => String::from_utf8_lossy(bytes).into_owned(),
        18 | 19 | 20 | 22 | 26 => bytes.iter().map(|b| char::from(*b)).collect(),
        30 => String::from_utf16_lossy(
            &bytes
                .as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(u16::from_be_bytes)
                .collect::<Vec<_>>(),
        ),
        28 => bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|quad| {
                char::from_u32(u32::from_be_bytes(*quad)).unwrap_or(char::REPLACEMENT_CHARACTER)
            })
            .collect(),
        _ => return None,
    })
}

/// How a printed name is laid out: Node's subject and issuer text, or the RFC 2253 form that
/// `DirName` alternative names are written in.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum NameStyle {
    Multiline,
    Rfc2253,
}

/// `text` with the characters RFC 2253 reserves escaped, and control characters as `\XX`
/// where `control` says so.
fn escape(text: &str, control: bool) -> String {
    let count = text.chars().count();
    let mut out = String::new();
    for (at, c) in text.chars().enumerate() {
        match c {
            '"' | '+' | ',' | ';' | '<' | '>' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            ' ' if at == 0 || at + 1 == count => out.push_str("\\ "),
            '#' if at == 0 => out.push_str("\\#"),
            c if control && (c < ' ' || c == '\x7f') => {
                out.push_str(&format!("\\{:02X}", u32::from(c)));
            }
            c => out.push(c),
        }
    }
    out
}

/// A name as `X509_NAME_print_ex` prints it with Node's flags.
pub(super) fn print_name(name: &X509Name<'_>, style: NameStyle) -> String {
    let mut rdns: Vec<String> = name
        .iter_rdn()
        .map(|rdn| {
            rdn.iter()
                .map(|attribute| {
                    let value = attribute.attr_value();
                    let shown = match attribute_text(value.tag().0, value.as_bytes()) {
                        Some(text) => escape(&text, style == NameStyle::Multiline),
                        None => format!("#{}", hex_upper(&value.to_der_vec().unwrap_or_default())),
                    };
                    format!(
                        "{}={shown}",
                        short_name(&attribute.attr_type().to_id_string())
                    )
                })
                .collect::<Vec<_>>()
                .join(if style == NameStyle::Multiline {
                    " + "
                } else {
                    "+"
                })
        })
        .collect();
    match style {
        NameStyle::Multiline => rdns.join("\n"),
        NameStyle::Rfc2253 => {
            rdns.reverse();
            rdns.join(",")
        }
    }
}

/// A name's attributes as `key`, text pairs, for the legacy object's `subject` and `issuer`.
pub(super) fn name_entries(name: &X509Name<'_>) -> Vec<(String, String)> {
    name.iter_attributes()
        .filter_map(|attribute| {
            let value = attribute.attr_value();
            Some((
                short_name(&attribute.attr_type().to_id_string()),
                attribute_text(value.tag().0, value.as_bytes())?,
            ))
        })
        .collect()
}

// ─── Alternative names ────────────────────────────────────────────────────────────────────────

/// Whether `name` can be written into a list of names as it is: no quote, backslash, comma or
/// control character, and for ASCII-only names nothing beyond `~`.
fn is_safe(name: &[u8], utf8: bool) -> bool {
    name.iter().all(|&c| match c {
        b'"' | b'\\' | b',' | b'\'' => false,
        c if utf8 => c >= b' ' && c != 0x7f,
        c => (b' '..=b'~').contains(&c),
    })
}

/// `name` into `out` as Node writes one into a list: as it is when that is safe, else in
/// quotes with JSON escapes. `prefix` goes inside the quotes.
fn push_name(out: &mut Vec<u8>, name: &[u8], utf8: bool, prefix: Option<&str>) {
    if is_safe(name, utf8) {
        if let Some(prefix) = prefix {
            out.extend_from_slice(prefix.as_bytes());
            out.push(b':');
        }
        out.extend_from_slice(name);
        return;
    }
    out.push(b'"');
    if let Some(prefix) = prefix {
        out.extend_from_slice(prefix.as_bytes());
        out.push(b':');
    }
    for &c in name {
        match c {
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'"' => out.extend_from_slice(b"\\\""),
            c if (b' '..=b'~').contains(&c) && c != b',' || (utf8 && c & 0x80 != 0) => out.push(c),
            c => out.extend_from_slice(format!("\\u00{c:02x}").as_bytes()),
        }
    }
    out.push(b'"');
}

/// A `GeneralName` as Node prints it: `DNS:example.com`, `IP Address:127.0.0.1`.
fn general_name_text(name: &Tlv<'_>) -> Vec<u8> {
    let mut out = Vec::new();
    let labelled = |out: &mut Vec<u8>, label: &str, value: &[u8], utf8: bool| {
        out.extend_from_slice(label.as_bytes());
        push_name(out, value, utf8, None);
    };
    match name.tag {
        0x82 => labelled(&mut out, "DNS:", name.body, false),
        0x81 => labelled(&mut out, "email:", name.body, false),
        0x86 => labelled(&mut out, "URI:", name.body, false),
        0xa4 => {
            let text = X509Name::from_der(name.body)
                .map(|(_, parsed)| print_name(&parsed, NameStyle::Rfc2253))
                .unwrap_or_default();
            labelled(&mut out, "DirName:", text.as_bytes(), true);
        }
        0x87 => out.extend_from_slice(ip_text(name.body).as_bytes()),
        0x88 => out.extend_from_slice(format!("Registered ID:{}", oid_text(name.body)).as_bytes()),
        0xa3 => out.extend_from_slice(b"X400Name:<unsupported>"),
        0xa5 => out.extend_from_slice(b"EdiPartyName:<unsupported>"),
        0xa0 => other_name_text(&mut out, name),
        _ => {}
    }
    out
}

fn ip_text(bytes: &[u8]) -> String {
    match bytes.len() {
        4 => format!(
            "IP Address:{}.{}.{}.{}",
            bytes[0], bytes[1], bytes[2], bytes[3]
        ),
        16 => format!(
            "IP Address:{}",
            bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| format!("{:X}", u16::from_be_bytes(*pair)))
                .collect::<Vec<_>>()
                .join(":")
        ),
        _ => "IP Address:<invalid>".to_owned(),
    }
}

/// An `otherName`: the few kinds Node knows by name are printed, the rest are `<unsupported>`.
fn other_name_text(out: &mut Vec<u8>, name: &Tlv<'_>) {
    let known = read_tlv(name.body).and_then(|kind| {
        let value = read_tlv(read_tlv(kind.rest)?.body)?;
        let (label, string_tag, utf8) = match oid_text(kind.body).as_str() {
            "1.3.6.1.4.1.311.20.2.3" => ("UPN", 0x0c, true),
            "1.3.6.1.5.5.7.8.9" => ("SmtpUTF8Mailbox", 0x0c, true),
            "1.3.6.1.5.5.7.8.5" => ("XmppAddr", 0x0c, true),
            "1.3.6.1.5.5.7.8.7" => ("SRVName", 0x16, false),
            "1.3.6.1.5.5.7.8.8" => ("NAIRealm", 0x0c, true),
            _ => return None,
        };
        (value.tag == string_tag).then_some((label, value.body, utf8))
    });
    match known {
        Some((label, value, utf8)) => {
            out.extend_from_slice(b"othername:");
            push_name(out, value, utf8, Some(label));
        }
        None => out.extend_from_slice(b"othername:<unsupported>"),
    }
}

fn names_list(value: &[u8]) -> String {
    let parts: Vec<Vec<u8>> = elements(value).iter().map(general_name_text).collect();
    String::from_utf8_lossy(&parts.join(&b", "[..])).into_owned()
}

/// `subjectAltName` as Node writes it, or `None` without the extension.
pub(super) fn subject_alt_name(x: &X509Certificate<'_>) -> Option<String> {
    extension(x, "2.5.29.17").map(names_list)
}

/// `infoAccess`: one `Method - Name` line per access description.
pub(super) fn info_access(x: &X509Certificate<'_>) -> Option<String> {
    let lines: Vec<Vec<u8>> = elements(extension(x, "1.3.6.1.5.5.7.1.1")?)
        .iter()
        .filter_map(|description| {
            let method = read_tlv(description.body)?;
            let location = read_tlv(method.rest)?;
            let name = match oid_text(method.body).as_str() {
                "1.3.6.1.5.5.7.48.1" => "OCSP".to_owned(),
                "1.3.6.1.5.5.7.48.2" => "CA Issuers".to_owned(),
                "1.3.6.1.5.5.7.48.3" => "AD Time Stamping".to_owned(),
                "1.3.6.1.5.5.7.48.4" => "ad dvcs".to_owned(),
                "1.3.6.1.5.5.7.48.5" => "CA Repository".to_owned(),
                other => other.to_owned(),
            };
            let mut line = format!("{name} - ").into_bytes();
            line.extend(general_name_text(&location));
            Some(line)
        })
        .collect();
    Some(String::from_utf8_lossy(&lines.join(&b'\n')).into_owned())
}

/// The legacy object's `infoAccess`: `key:value` lines, split and unquoted the way Node's
/// `translatePeerCertificate` splits them.
pub(super) fn info_access_pairs(text: &str) -> Vec<(String, String)> {
    text.split('\n')
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            let value = if value.starts_with('"') {
                json_unquote(value)?
            } else {
                value.to_owned()
            };
            Some((key.to_owned(), value))
        })
        .collect()
}

fn json_unquote(quoted: &str) -> Option<String> {
    let inner = quoted.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next()? {
            'u' => {
                let code: String = chars.by_ref().take(4).collect();
                out.push(char::from_u32(u32::from_str_radix(&code, 16).ok()?)?);
            }
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            'b' => out.push('\u{8}'),
            'f' => out.push('\u{c}'),
            other => out.push(other),
        }
    }
    Some(out)
}

/// The extended key usages as dotted object identifiers, in the order the certificate lists
/// them: what Node calls `keyUsage`.
pub(super) fn extended_key_usage(x: &X509Certificate<'_>) -> Option<Vec<String>> {
    Some(
        elements(extension(x, "2.5.29.37")?)
            .iter()
            .map(|usage| oid_text(usage.body))
            .collect(),
    )
}

// ─── Identity and validity ────────────────────────────────────────────────────────────────────

/// The serial number as an upper-case hex number with no leading zero bytes.
pub(super) fn serial_number(x: &X509Certificate<'_>) -> String {
    match without_leading_zeros(x.raw_serial()) {
        [] => "00".to_owned(),
        bytes => hex_upper(bytes),
    }
}

/// A validity time as OpenSSL prints it: `Dec  9 02:01:47 2026 GMT`.
pub(super) fn time_text(time: x509_parser::time::ASN1Time) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let at = time.to_datetime();
    format!(
        "{} {:2} {:02}:{:02}:{:02} {} GMT",
        MONTHS[(at.month() as usize).saturating_sub(1) % 12],
        at.day(),
        at.hour(),
        at.minute(),
        at.second(),
        at.year()
    )
}

/// A fingerprint: the digest of the DER, as upper-case hex pairs joined by colons.
pub(super) fn fingerprint(der: &[u8], hash: HashAlg) -> String {
    hash.digest(der)
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// `X509_check_ca(x) == 1`: a CA by its basic constraints, and not barred from signing
/// certificates by a key usage that leaves that out.
pub(super) fn is_ca(x: &X509Certificate<'_>) -> bool {
    let may_sign = match x.tbs_certificate.key_usage() {
        Ok(Some(usage)) => usage.value.key_cert_sign(),
        _ => true,
    };
    may_sign && x.tbs_certificate.is_ca()
}

// ─── The public key ───────────────────────────────────────────────────────────────────────────

const RSA_ENCRYPTION: &str = "1.2.840.113549.1.1.1";
const RSA_PSS: &str = "1.2.840.113549.1.1.10";
const EC_PUBLIC_KEY: &str = "1.2.840.10045.2.1";
const ED25519: &str = "1.3.101.112";

/// The curves a certificate's EC key may name: object identifier, OpenSSL's name, NIST's name,
/// and the field size in bits.
const CURVES: &[(&str, &str, Option<&str>, u32)] = &[
    ("1.2.840.10045.3.1.1", "prime192v1", Some("P-192"), 192),
    ("1.3.132.0.33", "secp224r1", Some("P-224"), 224),
    ("1.2.840.10045.3.1.7", "prime256v1", Some("P-256"), 256),
    ("1.3.132.0.10", "secp256k1", None, 256),
    ("1.3.132.0.34", "secp384r1", Some("P-384"), 384),
    ("1.3.132.0.35", "secp521r1", Some("P-521"), 521),
];

/// The fields the legacy object has for a key, in the order it lists them.
pub(super) enum KeyFields {
    Rsa {
        modulus: String,
        bits: usize,
        exponent: String,
        spki: Vec<u8>,
    },
    Ec {
        bits: u32,
        point: Vec<u8>,
        curve: &'static str,
        nist: Option<&'static str>,
    },
    None,
}

/// The curve an EC key's algorithm parameters name.
fn curve_oid(key: &x509_parser::x509::SubjectPublicKeyInfo<'_>) -> Option<String> {
    let parameters = key.algorithm.parameters.as_ref()?;
    (parameters.tag().0 == 6).then(|| oid_text(parameters.data))
}

pub(super) fn key_fields(x: &X509Certificate<'_>) -> KeyFields {
    let key = x.public_key();
    let algorithm = key.algorithm.algorithm.to_id_string();
    if algorithm == RSA_ENCRYPTION {
        if let Ok(x509_parser::public_key::PublicKey::RSA(rsa)) = key.parsed() {
            let modulus = without_leading_zeros(rsa.modulus);
            let top = modulus
                .first()
                .map_or(0, |b| 8 - b.leading_zeros() as usize);
            return KeyFields::Rsa {
                modulus: hex_upper(modulus).trim_start_matches('0').to_owned(),
                bits: modulus.len().saturating_sub(1) * 8 + top,
                exponent: format!(
                    "0x{}",
                    hex_upper(without_leading_zeros(rsa.exponent)).trim_start_matches('0')
                ),
                spki: key.raw.to_vec(),
            };
        }
    } else if algorithm == EC_PUBLIC_KEY {
        let curve = curve_oid(key);
        if let Some((_, name, nist, bits)) = CURVES
            .iter()
            .find(|(oid, ..)| curve.as_deref() == Some(*oid))
        {
            return KeyFields::Ec {
                bits: *bits,
                point: key.subject_public_key.data.to_vec(),
                curve: name,
                nist: *nist,
            };
        }
    }
    KeyFields::None
}

/// The certificate's public key as a key this runtime has, or the description of the key it
/// has none for.
pub(super) fn public_key(x: &X509Certificate<'_>) -> Result<AsymKey, String> {
    let key = x.public_key();
    crate::crypto::keys::parse_spki_der(key.raw).map_err(|_| {
        let algorithm = key.algorithm.algorithm.to_id_string();
        match curve_oid(key) {
            Some(oid) => {
                let curve = CURVES.iter().find(|(known, ..)| *known == oid);
                format!(
                    "EC public key on curve {}",
                    curve.map_or(oid.as_str(), |(_, name, ..)| name)
                )
            }
            None => format!("public key algorithm {algorithm}"),
        }
    })
}

/// Whether the certificate's own public key is `key`.
pub(super) fn has_public_key(x: &X509Certificate<'_>, key: &AsymKey) -> Result<bool, String> {
    let own = public_key(x)?;
    let (own, other) = (own.canonical_bytes()?, key.to_public()?.canonical_bytes()?);
    Ok(own == other)
}

// ─── checkHost, checkEmail, checkIP ───────────────────────────────────────────────────────────

pub(super) const ALWAYS_CHECK_SUBJECT: u32 = 0x1;
pub(super) const NO_WILDCARDS: u32 = 0x2;
pub(super) const NO_PARTIAL_WILDCARDS: u32 = 0x4;
pub(super) const MULTI_LABEL_WILDCARDS: u32 = 0x8;
pub(super) const SINGLE_LABEL_SUBDOMAINS: u32 = 0x10;
pub(super) const NEVER_CHECK_SUBJECT: u32 = 0x20;
const DOT_SUBDOMAINS: u32 = 0x8000;

/// What a name is checked against.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Kind {
    Host,
    Email,
    Address,
}

/// Skips the leading labels of `pattern` that a name starting with a dot has no counterpart for.
fn skip_prefix(pattern: &[u8], subject_len: usize, flags: u32) -> &[u8] {
    if flags & DOT_SUBDOMAINS == 0 {
        return pattern;
    }
    let mut skipped = pattern;
    while skipped.len() > subject_len && skipped[0] != 0 {
        if flags & SINGLE_LABEL_SUBDOMAINS != 0 && skipped[0] == b'.' {
            break;
        }
        skipped = &skipped[1..];
    }
    if skipped.len() == subject_len {
        skipped
    } else {
        pattern
    }
}

fn equal_nocase(pattern: &[u8], subject: &[u8], flags: u32) -> bool {
    let pattern = skip_prefix(pattern, subject.len(), flags);
    pattern.len() == subject.len()
        && pattern
            .iter()
            .zip(subject)
            .all(|(l, r)| *l != 0 && l.eq_ignore_ascii_case(r))
}

fn equal_case(pattern: &[u8], subject: &[u8], flags: u32) -> bool {
    skip_prefix(pattern, subject.len(), flags) == subject
}

/// RFC 5280: only the domain of an address is compared without regard to case.
fn equal_email(a: &[u8], b: &[u8], _: u32) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut at = a.len();
    while at > 0 {
        at -= 1;
        if a[at] == b'@' || b[at] == b'@' {
            if !equal_nocase(&a[at..], &b[at..], 0) {
                return false;
            }
            break;
        }
    }
    if at == 0 {
        at = a.len();
    }
    a[..at] == b[..at]
}

/// Where the one legal wildcard of `pattern` is: at the start or end of a first label that is
/// not an internationalised one, in a name of at least three labels.
fn valid_star(pattern: &[u8], flags: u32) -> Option<usize> {
    const LABEL_START: u8 = 1;
    const LABEL_HYPHEN: u8 = 2;
    const LABEL_IDNA: u8 = 4;
    let mut star = None;
    let mut state = LABEL_START;
    let mut dots = 0;
    for (at, &c) in pattern.iter().enumerate() {
        match c {
            b'*' => {
                let at_start = state & LABEL_START != 0;
                let at_end = at + 1 == pattern.len() || pattern[at + 1] == b'.';
                if star.is_some() || state & LABEL_IDNA != 0 || dots > 0 {
                    return None;
                }
                if flags & NO_PARTIAL_WILDCARDS != 0 && (!at_start || !at_end) {
                    return None;
                }
                if !at_start && !at_end {
                    return None;
                }
                star = Some(at);
                state &= !LABEL_START;
            }
            c if c.is_ascii_alphanumeric() => {
                if state & LABEL_START != 0
                    && pattern.len() - at >= 4
                    && pattern[at..at + 4].eq_ignore_ascii_case(b"xn--")
                {
                    state |= LABEL_IDNA;
                }
                state &= !(LABEL_HYPHEN | LABEL_START);
            }
            b'.' => {
                if state & (LABEL_HYPHEN | LABEL_START) != 0 {
                    return None;
                }
                state = LABEL_START;
                dots += 1;
            }
            b'-' => {
                if state & LABEL_START != 0 {
                    return None;
                }
                state |= LABEL_HYPHEN;
            }
            _ => return None,
        }
    }
    if state & (LABEL_START | LABEL_HYPHEN) != 0 || dots < 2 {
        return None;
    }
    star
}

fn wildcard_match(prefix: &[u8], suffix: &[u8], subject: &[u8], flags: u32) -> bool {
    if subject.len() < prefix.len() + suffix.len() {
        return false;
    }
    let (start, end) = (prefix.len(), subject.len() - suffix.len());
    if !equal_nocase(prefix, &subject[..start], flags)
        || !equal_nocase(&subject[end..], suffix, flags)
    {
        return false;
    }
    let (mut allow_multi, mut allow_idna) = (false, false);
    if prefix.is_empty() && suffix.first() == Some(&b'.') {
        if start == end {
            return false;
        }
        allow_idna = true;
        allow_multi = flags & MULTI_LABEL_WILDCARDS != 0;
    }
    if !allow_idna && subject.len() >= 4 && subject[..4].eq_ignore_ascii_case(b"xn--") {
        return false;
    }
    if end == start + 1 && subject[start] == b'*' {
        return true;
    }
    subject[start..end]
        .iter()
        .all(|&c| c.is_ascii_alphanumeric() || c == b'-' || (allow_multi && c == b'.'))
}

fn equal_wildcard(pattern: &[u8], subject: &[u8], flags: u32) -> bool {
    let star = if subject.len() > 1 && subject[0] == b'.' {
        None
    } else {
        valid_star(pattern, flags)
    };
    match star {
        Some(at) => wildcard_match(&pattern[..at], &pattern[at + 1..], subject, flags),
        None => equal_nocase(pattern, subject, flags),
    }
}

/// `X509_check_host`, `X509_check_email` and `X509_check_ip`: the bytes of the certificate's
/// own name that `wanted` matches, or `None`. `Err` is a name OpenSSL refuses outright.
pub(super) fn check_name(
    x: &X509Certificate<'_>,
    kind: Kind,
    wanted: &[u8],
    mut flags: u32,
) -> Result<Option<Vec<u8>>, ()> {
    let mut wanted = wanted;
    if kind != Kind::Address && !wanted.is_empty() {
        // A trailing NUL is the caller's terminator; one inside is refused.
        let inside = if wanted.len() > 1 {
            &wanted[..wanted.len() - 1]
        } else {
            wanted
        };
        if inside.contains(&0) {
            return Err(());
        }
        if wanted.len() > 1 && wanted[wanted.len() - 1] == 0 {
            wanted = &wanted[..wanted.len() - 1];
        }
    }
    if kind == Kind::Host && wanted.len() > 1 && wanted[0] == b'.' {
        flags |= DOT_SUBDOMAINS;
    }
    let equal: fn(&[u8], &[u8], u32) -> bool = match kind {
        Kind::Email => equal_email,
        Kind::Host if flags & NO_WILDCARDS != 0 => equal_nocase,
        Kind::Host => equal_wildcard,
        Kind::Address => equal_case,
    };
    let tag = match kind {
        Kind::Host => 0x82,
        Kind::Email => 0x81,
        Kind::Address => 0x87,
    };
    let mut present = false;
    if let Some(names) = extension(x, "2.5.29.17") {
        for name in elements(names).iter().filter(|name| name.tag == tag) {
            present = true;
            if !name.body.is_empty() && equal(name.body, wanted, flags) {
                return Ok(Some(name.body.to_vec()));
            }
        }
    }
    if present && flags & ALWAYS_CHECK_SUBJECT == 0 {
        return Ok(None);
    }
    let attribute = match kind {
        Kind::Host => "2.5.4.3",
        Kind::Email => "1.2.840.113549.1.9.1",
        Kind::Address => return Ok(None),
    };
    if flags & NEVER_CHECK_SUBJECT != 0 {
        return Ok(None);
    }
    for entry in x.subject().iter_attributes() {
        if entry.attr_type().to_id_string() != attribute {
            continue;
        }
        let value = entry.attr_value();
        if let Some(text) = attribute_text(value.tag().0, value.as_bytes())
            && !text.is_empty()
            && equal(text.as_bytes(), wanted, flags)
        {
            return Ok(Some(text.into_bytes()));
        }
    }
    Ok(None)
}

/// The bytes of an IP address in text, as OpenSSL reads one: dotted-quad IPv4 or IPv6.
pub(super) fn parse_ip(text: &str) -> Option<Vec<u8>> {
    match text.parse::<std::net::IpAddr>().ok()? {
        std::net::IpAddr::V4(v4) => Some(v4.octets().to_vec()),
        std::net::IpAddr::V6(v6) => Some(v6.octets().to_vec()),
    }
}

// ─── checkIssued ──────────────────────────────────────────────────────────────────────────────

/// A name in the form two names are compared in: types that are strings folded to lower case
/// with their spaces collapsed.
fn canonical(name: &X509Name<'_>) -> Vec<Vec<(String, Vec<u8>)>> {
    name.iter_rdn()
        .map(|rdn| {
            rdn.iter()
                .map(|attribute| {
                    let value = attribute.attr_value();
                    let folded = match value.tag().0 {
                        18 => value.as_bytes().to_vec(),
                        tag => match attribute_text(tag, value.as_bytes()) {
                            Some(text) => text
                                .split_whitespace()
                                .collect::<Vec<_>>()
                                .join(" ")
                                .to_ascii_lowercase()
                                .into_bytes(),
                            None => value.as_bytes().to_vec(),
                        },
                    };
                    (attribute.attr_type().to_id_string(), folded)
                })
                .collect()
        })
        .collect()
}

/// The kind of key a certificate's signature algorithm is made with: `1` RSA, `2` elliptic
/// curve, `3` Ed25519, `4` DSA, `5` Ed448.
fn signature_family(oid: &str) -> Option<u8> {
    match oid {
        "1.2.840.113549.1.1.4"
        | "1.2.840.113549.1.1.5"
        | "1.2.840.113549.1.1.11"
        | "1.2.840.113549.1.1.12"
        | "1.2.840.113549.1.1.13"
        | "1.2.840.113549.1.1.14"
        | "2.16.840.1.101.3.4.3.13"
        | "2.16.840.1.101.3.4.3.14"
        | "2.16.840.1.101.3.4.3.15"
        | "2.16.840.1.101.3.4.3.16"
        | RSA_PSS => Some(1),
        "1.2.840.10045.4.1"
        | "1.2.840.10045.4.3.1"
        | "1.2.840.10045.4.3.2"
        | "1.2.840.10045.4.3.3"
        | "1.2.840.10045.4.3.4"
        | "2.16.840.1.101.3.4.3.9"
        | "2.16.840.1.101.3.4.3.10"
        | "2.16.840.1.101.3.4.3.11"
        | "2.16.840.1.101.3.4.3.12" => Some(2),
        ED25519 => Some(3),
        "1.2.840.10040.4.3" | "2.16.840.1.101.3.4.3.1" | "2.16.840.1.101.3.4.3.2" => Some(4),
        "1.3.101.113" => Some(5),
        _ => None,
    }
}

/// The kind of key a public key is, numbered as [`signature_family`] numbers them.
fn key_family(oid: &str) -> Option<u8> {
    match oid {
        RSA_ENCRYPTION | RSA_PSS => Some(1),
        EC_PUBLIC_KEY => Some(2),
        ED25519 => Some(3),
        "1.2.840.10040.4.1" => Some(4),
        "1.3.101.113" => Some(5),
        _ => None,
    }
}

/// `X509_check_issued(issuer, subject) == X509_V_OK`: the subject names the issuer, its
/// authority key identifier fits the issuer, the issuer may sign certificates, and the
/// signature algorithm is one for the issuer's kind of key.
pub(super) fn check_issued(issuer: &X509Certificate<'_>, subject: &X509Certificate<'_>) -> bool {
    if canonical(issuer.subject()) != canonical(subject.issuer()) {
        return false;
    }
    let skid = issuer
        .tbs_certificate
        .iter_extensions()
        .find_map(|extension| match extension.parsed_extension() {
            ParsedExtension::SubjectKeyIdentifier(id) => Some(id.0),
            _ => None,
        });
    let akid = subject
        .tbs_certificate
        .iter_extensions()
        .find_map(|extension| match extension.parsed_extension() {
            ParsedExtension::AuthorityKeyIdentifier(akid) => Some(akid),
            _ => None,
        });
    if let Some(akid) = akid {
        if let (Some(id), Some(skid)) = (&akid.key_identifier, skid)
            && id.0 != skid
        {
            return false;
        }
        if let Some(serial) = akid.authority_cert_serial
            && without_leading_zeros(serial) != without_leading_zeros(issuer.raw_serial())
        {
            return false;
        }
        if let Some(names) = &akid.authority_cert_issuer {
            let wanted = canonical(issuer.issuer());
            let listed = names.iter().any(|name| {
                matches!(name, GeneralName::DirectoryName(directory) if canonical(directory) == wanted)
            });
            if !listed {
                return false;
            }
        }
    }
    if let Ok(Some(usage)) = issuer.tbs_certificate.key_usage()
        && !usage.value.key_cert_sign()
    {
        return false;
    }
    let signed_with = signature_family(&subject.signature_algorithm.algorithm.to_id_string());
    signed_with.is_some()
        && signed_with == key_family(&issuer.public_key().algorithm.algorithm.to_id_string())
}

// ─── verify ───────────────────────────────────────────────────────────────────────────────────

fn hash_named(oid: &str) -> Option<HashAlg> {
    Some(match oid {
        "1.3.14.3.2.26" => HashAlg::Sha1,
        "2.16.840.1.101.3.4.2.4" => HashAlg::Sha224,
        "2.16.840.1.101.3.4.2.1" => HashAlg::Sha256,
        "2.16.840.1.101.3.4.2.2" => HashAlg::Sha384,
        "2.16.840.1.101.3.4.2.3" => HashAlg::Sha512,
        _ => return None,
    })
}

/// The hash an `AlgorithmIdentifier` (given by its contents) names.
fn algorithm_hash(contents: &[u8]) -> Option<HashAlg> {
    hash_named(&oid_text(read_tlv(contents)?.body))
}

/// The hash and salt length of an RSASSA-PSS signature's parameters, by RFC 4055's defaults
/// where they are left out. The mask generation must be MGF1 over the same hash.
fn pss_parameters(parameters: Option<&[u8]>) -> Result<(HashAlg, usize), String> {
    let (mut hash, mut mask, mut salt) = (HashAlg::Sha1, HashAlg::Sha1, 20usize);
    let unsupported = || "unsupported RSASSA-PSS parameters".to_owned();
    let mut rest = parameters.unwrap_or_default();
    while let Some(field) = read_tlv(rest) {
        rest = field.rest;
        match field.tag {
            0xa0 => {
                hash = algorithm_hash(read_tlv(field.body).ok_or_else(unsupported)?.body)
                    .ok_or_else(unsupported)?;
            }
            0xa1 => {
                let mgf = read_tlv(field.body).ok_or_else(unsupported)?;
                let kind = read_tlv(mgf.body).ok_or_else(unsupported)?;
                if oid_text(kind.body) != "1.2.840.113549.1.1.8" {
                    return Err(unsupported());
                }
                mask = algorithm_hash(read_tlv(kind.rest).ok_or_else(unsupported)?.body)
                    .ok_or_else(unsupported)?;
            }
            0xa2 => {
                let value = read_tlv(field.body).ok_or_else(unsupported)?;
                salt = value
                    .body
                    .iter()
                    .fold(0usize, |acc, b| (acc << 8) | usize::from(*b));
            }
            0xa3 => {}
            _ => return Err(unsupported()),
        }
    }
    if mask != hash {
        return Err(unsupported());
    }
    Ok((hash, salt))
}

/// `X509_verify(x, key)`: whether `key` made the certificate's signature. `Err` is a signature
/// algorithm this runtime cannot check.
pub(super) fn verify_signature(x: &X509Certificate<'_>, key: &AsymKey) -> Result<bool, String> {
    let algorithm = x.signature_algorithm.algorithm.to_id_string();
    let (hash, padding, family) = match algorithm.as_str() {
        "1.2.840.113549.1.1.4" => (Some(HashAlg::Md5), RsaSignPadding::Pkcs1v15, 1),
        "1.2.840.113549.1.1.5" => (Some(HashAlg::Sha1), RsaSignPadding::Pkcs1v15, 1),
        "1.2.840.113549.1.1.14" => (Some(HashAlg::Sha224), RsaSignPadding::Pkcs1v15, 1),
        "1.2.840.113549.1.1.11" => (Some(HashAlg::Sha256), RsaSignPadding::Pkcs1v15, 1),
        "1.2.840.113549.1.1.12" => (Some(HashAlg::Sha384), RsaSignPadding::Pkcs1v15, 1),
        "1.2.840.113549.1.1.13" => (Some(HashAlg::Sha512), RsaSignPadding::Pkcs1v15, 1),
        RSA_PSS => {
            let parameters = x
                .signature_algorithm
                .parameters
                .as_ref()
                .map(|parameters| parameters.data);
            let (hash, salt) = pss_parameters(parameters)?;
            (
                Some(hash),
                RsaSignPadding::Pss {
                    salt_len: Some(salt),
                },
                1,
            )
        }
        "1.2.840.10045.4.1" => (Some(HashAlg::Sha1), RsaSignPadding::Pkcs1v15, 2),
        "1.2.840.10045.4.3.1" => (Some(HashAlg::Sha224), RsaSignPadding::Pkcs1v15, 2),
        "1.2.840.10045.4.3.2" => (Some(HashAlg::Sha256), RsaSignPadding::Pkcs1v15, 2),
        "1.2.840.10045.4.3.3" => (Some(HashAlg::Sha384), RsaSignPadding::Pkcs1v15, 2),
        "1.2.840.10045.4.3.4" => (Some(HashAlg::Sha512), RsaSignPadding::Pkcs1v15, 2),
        ED25519 => (None, RsaSignPadding::Pkcs1v15, 3),
        other => return Err(format!("signature algorithm {other}")),
    };
    let kind = match key {
        AsymKey::RsaPublic(_) | AsymKey::RsaPrivate(_) => 1,
        AsymKey::P256Public(_)
        | AsymKey::P256Private(_)
        | AsymKey::P384Public(_)
        | AsymKey::P384Private(_) => 2,
        AsymKey::Ed25519Public(_) | AsymKey::Ed25519Private(_) => 3,
        _ => 0,
    };
    if kind != family {
        return Ok(false);
    }
    ops::verify_asymmetric(
        key,
        hash,
        x.tbs_certificate.as_ref(),
        &x.signature_value.data,
        padding,
        false,
    )
    .map_err(|reason| format!("signature algorithm {algorithm} ({reason})"))
}

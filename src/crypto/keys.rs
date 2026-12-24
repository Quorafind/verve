//! Asymmetric key representations and format codecs (PEM, SPKI/PKCS#8/PKCS#1/SEC1 DER, raw, JWK,
//! and X.509 certificate public-key extraction).

use p256::elliptic_curve::sec1::ToEncodedPoint as _;
use p256::pkcs8::{
    DecodePrivateKey as _, DecodePublicKey as _, EncodePrivateKey as _, EncodePublicKey as _,
};
use rand_core::{CryptoRng, RngCore};
#[cfg(not(target_arch = "wasm32"))]
use ring::signature::KeyPair as _;
use rsa::BigUint;
use rsa::pkcs1::{
    DecodeRsaPrivateKey as _, DecodeRsaPublicKey as _, EncodeRsaPrivateKey as _,
    EncodeRsaPublicKey as _,
};
use rsa::traits::{PrivateKeyParts as _, PublicKeyParts as _};

/// Cryptographic RNG bridging `getrandom` to `rand_core 0.6` without pulling in `rand`.
pub(crate) struct OsRng;

impl RngCore for OsRng {
    fn next_u32(&mut self) -> u32 {
        let mut buf = [0u8; 4];
        self.fill_bytes(&mut buf);
        u32::from_le_bytes(buf)
    }

    fn next_u64(&mut self) -> u64 {
        let mut buf = [0u8; 8];
        self.fill_bytes(&mut buf);
        u64::from_le_bytes(buf)
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        let _ = getrandom::fill(dest);
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand_core::Error> {
        getrandom::fill(dest).map_err(|_| rand_core::Error::from(core::num::NonZeroU32::MIN))
    }
}

impl CryptoRng for OsRng {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Curve {
    P256,
    P384,
}

impl Curve {
    pub(crate) fn named(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "p-256" | "p256" | "prime256v1" | "secp256r1" => Some(Self::P256),
            "p-384" | "p384" | "secp384r1" => Some(Self::P384),
            _ => None,
        }
    }

    pub(crate) fn web_name(self) -> &'static str {
        match self {
            Self::P256 => "P-256",
            Self::P384 => "P-384",
        }
    }

    pub(crate) fn coord_len(self) -> usize {
        match self {
            Self::P256 => 32,
            Self::P384 => 48,
        }
    }
}

#[derive(Clone)]
pub(crate) enum AsymKey {
    RsaPrivate(Box<rsa::RsaPrivateKey>),
    RsaPublic(Box<rsa::RsaPublicKey>),
    P256Private(p256::SecretKey),
    P256Public(p256::PublicKey),
    P384Private(p384::SecretKey),
    P384Public(p384::PublicKey),
    Ed25519Private([u8; 32]),
    Ed25519Public([u8; 32]),
    X25519Private([u8; 32]),
    X25519Public([u8; 32]),
}

// RFC 8410 DER prefixes for Ed25519 (OID 1.3.101.112) and X25519 (OID 1.3.101.110).
const ED25519_SPKI_PREFIX: &[u8] = &[
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];
const ED25519_PKCS8_PREFIX: &[u8] = &[
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04, 0x20,
];
const X25519_SPKI_PREFIX: &[u8] = &[
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x6e, 0x03, 0x21, 0x00,
];
const X25519_PKCS8_PREFIX: &[u8] = &[
    0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x6e, 0x04, 0x22, 0x04, 0x20,
];

impl AsymKey {
    pub(crate) fn is_private(&self) -> bool {
        matches!(
            self,
            Self::RsaPrivate(_)
                | Self::P256Private(_)
                | Self::P384Private(_)
                | Self::Ed25519Private(_)
                | Self::X25519Private(_)
        )
    }

    pub(crate) fn kind_str(&self) -> &'static str {
        if self.is_private() {
            "private"
        } else {
            "public"
        }
    }

    pub(crate) fn node_type(&self) -> &'static str {
        match self {
            Self::RsaPrivate(_) | Self::RsaPublic(_) => "rsa",
            Self::P256Private(_)
            | Self::P256Public(_)
            | Self::P384Private(_)
            | Self::P384Public(_) => "ec",
            Self::Ed25519Private(_) | Self::Ed25519Public(_) => "ed25519",
            Self::X25519Private(_) | Self::X25519Public(_) => "x25519",
        }
    }

    pub(crate) fn curve(&self) -> Option<Curve> {
        match self {
            Self::P256Private(_) | Self::P256Public(_) => Some(Curve::P256),
            Self::P384Private(_) | Self::P384Public(_) => Some(Curve::P384),
            _ => None,
        }
    }

    /// Returns the public counterpart of any key (idempotent for public keys).
    pub(crate) fn to_public(&self) -> Result<Self, String> {
        Ok(match self {
            Self::RsaPrivate(k) => Self::RsaPublic(Box::new(k.to_public_key())),
            Self::RsaPublic(k) => Self::RsaPublic(k.clone()),
            Self::P256Private(k) => Self::P256Public(k.public_key()),
            Self::P256Public(k) => Self::P256Public(*k),
            Self::P384Private(k) => Self::P384Public(k.public_key()),
            Self::P384Public(k) => Self::P384Public(*k),
            Self::Ed25519Private(seed) => {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    let kp = ring::signature::Ed25519KeyPair::from_seed_unchecked(seed)
                        .map_err(|_| "invalid Ed25519 seed".to_owned())?;
                    let mut out = [0u8; 32];
                    out.copy_from_slice(kp.public_key().as_ref());
                    Self::Ed25519Public(out)
                }
                #[cfg(target_arch = "wasm32")]
                {
                    let _ = seed;
                    return Err("Ed25519 is unavailable on wasm32".to_owned());
                }
            }
            Self::Ed25519Public(pk) => Self::Ed25519Public(*pk),
            Self::X25519Private(sk) => {
                let secret = x25519_dalek::StaticSecret::from(*sk);
                let pk = x25519_dalek::PublicKey::from(&secret);
                Self::X25519Public(pk.to_bytes())
            }
            Self::X25519Public(pk) => Self::X25519Public(*pk),
        })
    }

    pub(crate) fn to_spki_der(&self) -> Result<Vec<u8>, String> {
        match self {
            Self::RsaPublic(k) => k
                .to_public_key_der()
                .map(|d| d.into_vec())
                .map_err(|e| format!("RSA SPKI encode failed: {e}")),
            Self::P256Public(k) => k
                .to_public_key_der()
                .map(|d| d.into_vec())
                .map_err(|e| format!("P-256 SPKI encode failed: {e}")),
            Self::P384Public(k) => k
                .to_public_key_der()
                .map(|d| d.into_vec())
                .map_err(|e| format!("P-384 SPKI encode failed: {e}")),
            Self::Ed25519Public(pk) => {
                let mut out = Vec::with_capacity(44);
                out.extend_from_slice(ED25519_SPKI_PREFIX);
                out.extend_from_slice(pk);
                Ok(out)
            }
            Self::X25519Public(pk) => {
                let mut out = Vec::with_capacity(44);
                out.extend_from_slice(X25519_SPKI_PREFIX);
                out.extend_from_slice(pk);
                Ok(out)
            }
            other => other.to_public()?.to_spki_der(),
        }
    }

    pub(crate) fn to_pkcs8_der(&self) -> Result<Vec<u8>, String> {
        match self {
            Self::RsaPrivate(k) => k
                .to_pkcs8_der()
                .map(|d| d.as_bytes().to_vec())
                .map_err(|e| format!("RSA PKCS#8 encode failed: {e}")),
            Self::P256Private(k) => k
                .to_pkcs8_der()
                .map(|d| d.as_bytes().to_vec())
                .map_err(|e| format!("P-256 PKCS#8 encode failed: {e}")),
            Self::P384Private(k) => k
                .to_pkcs8_der()
                .map(|d| d.as_bytes().to_vec())
                .map_err(|e| format!("P-384 PKCS#8 encode failed: {e}")),
            Self::Ed25519Private(seed) => {
                let mut out = Vec::with_capacity(48);
                out.extend_from_slice(ED25519_PKCS8_PREFIX);
                out.extend_from_slice(seed);
                Ok(out)
            }
            Self::X25519Private(sk) => {
                let mut out = Vec::with_capacity(48);
                out.extend_from_slice(X25519_PKCS8_PREFIX);
                out.extend_from_slice(sk);
                Ok(out)
            }
            _ => Err("cannot export a public key as PKCS#8".to_owned()),
        }
    }

    pub(crate) fn to_pkcs1_der(&self) -> Result<Vec<u8>, String> {
        match self {
            Self::RsaPrivate(k) => k
                .to_pkcs1_der()
                .map(|d| d.as_bytes().to_vec())
                .map_err(|e| format!("RSA PKCS#1 encode failed: {e}")),
            Self::RsaPublic(k) => k
                .to_pkcs1_der()
                .map(|d| d.into_vec())
                .map_err(|e| format!("RSA PKCS#1 encode failed: {e}")),
            _ => Err("PKCS#1 encoding is only supported for RSA keys".to_owned()),
        }
    }

    pub(crate) fn to_sec1_der(&self) -> Result<Vec<u8>, String> {
        match self {
            Self::P256Private(k) => k
                .to_sec1_der()
                .map(|d| d.to_vec())
                .map_err(|e| format!("P-256 SEC1 encode failed: {e}")),
            Self::P384Private(k) => k
                .to_sec1_der()
                .map(|d| d.to_vec())
                .map_err(|e| format!("P-384 SEC1 encode failed: {e}")),
            _ => Err("SEC1 encoding is only supported for EC private keys".to_owned()),
        }
    }

    pub(crate) fn to_raw_public(&self) -> Result<Vec<u8>, String> {
        match self {
            Self::P256Public(k) => Ok(k.to_encoded_point(false).as_bytes().to_vec()),
            Self::P384Public(k) => Ok(k.to_encoded_point(false).as_bytes().to_vec()),
            Self::Ed25519Public(pk) | Self::X25519Public(pk) => Ok(pk.to_vec()),
            other if other.is_private() => other.to_public()?.to_raw_public(),
            _ => Err("raw key export is only supported for EC, Ed25519 and X25519 keys".to_owned()),
        }
    }

    /// Canonical bytes for `KeyObject.prototype.equals`.
    pub(crate) fn canonical_bytes(&self) -> Result<Vec<u8>, String> {
        if self.is_private() {
            self.to_pkcs8_der()
        } else {
            self.to_spki_der()
        }
    }
}

pub(crate) fn encode_pem(label: &str, der: &[u8]) -> String {
    let b64 = crate::encoding::base64(der, false);
    let mut out = format!("-----BEGIN {label}-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        if let Ok(line) = std::str::from_utf8(chunk) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

/// Decoded PEM block: `(label, headers, der_bytes)`.
pub(crate) type PemBlock = (String, Vec<(String, String)>, Vec<u8>);

/// Decodes the first PEM block from `input`, returning `(label, headers, der_bytes)`.
pub(crate) fn decode_pem_block(input: &[u8]) -> Option<PemBlock> {
    let text = std::str::from_utf8(input).ok()?;
    let begin = text.find("-----BEGIN ")?;
    let after_begin = &text[begin + 11..];
    let header_end = after_begin.find("-----")?;
    let label = after_begin[..header_end].trim().to_owned();
    let body_start = &after_begin[header_end + 5..];
    let end_marker = format!("-----END {label}-----");
    let end = body_start.find(&end_marker)?;
    let mut headers = Vec::new();
    let mut b64 = String::new();
    let mut in_headers = true;
    for raw_line in body_start[..end].lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            if !headers.is_empty() {
                in_headers = false;
            }
            continue;
        }
        if in_headers && let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_owned(), v.trim().to_owned()));
            continue;
        }
        in_headers = false;
        b64.push_str(line);
    }
    let der = crate::encoding::unbase64(&b64)?;
    Some((label, headers, der))
}

pub(super) struct Tlv<'a> {
    pub(super) tag: u8,
    pub(super) full: &'a [u8],
    pub(super) body: &'a [u8],
    pub(super) rest: &'a [u8],
}

/// Minimal ASN.1 DER tag-length-value cursor, used to extract SPKI from X.509 certificates and
/// handle RFC 8410 Ed25519/X25519 PKCS#8 v1/v2 without extra dependencies.
pub(super) fn read_tlv(input: &[u8]) -> Option<Tlv<'_>> {
    let &tag = input.first()?;
    let &first_len = input.get(1)?;
    let (len, header_len) = if first_len & 0x80 == 0 {
        (first_len as usize, 2usize)
    } else {
        let count = (first_len & 0x7f) as usize;
        if count == 0 || count > 4 || input.len() < 2 + count {
            return None;
        }
        let mut len = 0usize;
        for &b in &input[2..2 + count] {
            len = (len << 8) | (b as usize);
        }
        (len, 2 + count)
    };
    let end = header_len.checked_add(len)?;
    if end > input.len() {
        return None;
    }
    Some(Tlv {
        tag,
        full: &input[..end],
        body: &input[header_len..end],
        rest: &input[end..],
    })
}

fn read_tlv_tag(input: &[u8], expected: u8) -> Option<Tlv<'_>> {
    let tlv = read_tlv(input)?;
    (tlv.tag == expected).then_some(tlv)
}

/// Extracts the `SubjectPublicKeyInfo` DER slice from an X.509 certificate DER.
pub(crate) fn spki_from_x509_der(cert_der: &[u8]) -> Option<&[u8]> {
    let cert_body = read_tlv_tag(cert_der, 0x30)?.body;
    let mut tbs = read_tlv_tag(cert_body, 0x30)?.body;
    // TBSCertificate: optional [0] version, serialNumber, signature, issuer, validity, subject,
    // subjectPublicKeyInfo.
    if tbs.first() == Some(&0xa0) {
        tbs = read_tlv(tbs)?.rest;
    }
    for _ in 0..5 {
        tbs = read_tlv(tbs)?.rest;
    }
    Some(read_tlv_tag(tbs, 0x30)?.full)
}

/// Parses RFC 8410 Ed25519 (0x70) or X25519 (0x6e) SPKI DER.
fn parse_okp_spki(der: &[u8]) -> Option<AsymKey> {
    let outer = read_tlv_tag(der, 0x30)?;
    if !outer.rest.is_empty() {
        return None;
    }
    let alg = read_tlv_tag(outer.body, 0x30)?;
    let oid = read_tlv_tag(alg.body, 0x06)?.body;
    let bit_str = read_tlv_tag(alg.rest, 0x03)?.body;
    if bit_str.len() != 33 || bit_str[0] != 0 {
        return None;
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&bit_str[1..]);
    match oid {
        [0x2b, 0x65, 0x70] => Some(AsymKey::Ed25519Public(key)),
        [0x2b, 0x65, 0x6e] => Some(AsymKey::X25519Public(key)),
        _ => None,
    }
}

/// Parses RFC 8410 Ed25519 (0x70) or X25519 (0x6e) PKCS#8 v1 or v2 DER.
fn parse_okp_pkcs8(der: &[u8]) -> Option<AsymKey> {
    let outer = read_tlv_tag(der, 0x30)?;
    if !outer.rest.is_empty() {
        return None;
    }
    let ver = read_tlv_tag(outer.body, 0x02)?;
    let alg = read_tlv_tag(ver.rest, 0x30)?;
    let oid = read_tlv_tag(alg.body, 0x06)?.body;
    let priv_outer = read_tlv_tag(alg.rest, 0x04)?.body;
    let seed = read_tlv_tag(priv_outer, 0x04)?.body;
    if seed.len() != 32 {
        return None;
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(seed);
    match oid {
        [0x2b, 0x65, 0x70] => Some(AsymKey::Ed25519Private(key)),
        [0x2b, 0x65, 0x6e] => Some(AsymKey::X25519Private(key)),
        _ => None,
    }
}

pub(crate) fn parse_spki_der(der: &[u8]) -> Result<AsymKey, String> {
    if let Some(okp) = parse_okp_spki(der) {
        return Ok(okp);
    }
    if let Ok(k) = p256::PublicKey::from_public_key_der(der) {
        return Ok(AsymKey::P256Public(k));
    }
    if let Ok(k) = p384::PublicKey::from_public_key_der(der) {
        return Ok(AsymKey::P384Public(k));
    }
    if let Ok(k) = rsa::RsaPublicKey::from_public_key_der(der) {
        return Ok(AsymKey::RsaPublic(Box::new(k)));
    }
    Err("unsupported or invalid SPKI public key".to_owned())
}

pub(crate) fn parse_pkcs8_der(der: &[u8]) -> Result<AsymKey, String> {
    if let Some(okp) = parse_okp_pkcs8(der) {
        return Ok(okp);
    }
    if let Ok(k) = p256::SecretKey::from_pkcs8_der(der) {
        return Ok(AsymKey::P256Private(k));
    }
    if let Ok(k) = p384::SecretKey::from_pkcs8_der(der) {
        return Ok(AsymKey::P384Private(k));
    }
    if let Ok(k) = rsa::RsaPrivateKey::from_pkcs8_der(der) {
        return Ok(AsymKey::RsaPrivate(Box::new(k)));
    }
    Err("unsupported or invalid PKCS#8 private key".to_owned())
}

pub(crate) fn parse_public_bytes(
    bytes: &[u8],
    format: Option<&str>,
    key_type: Option<&str>,
    passphrase: Option<&[u8]>,
) -> Result<AsymKey, String> {
    if format == Some("der") {
        return match key_type {
            Some("pkcs1") => rsa::RsaPublicKey::from_pkcs1_der(bytes)
                .map(|k| AsymKey::RsaPublic(Box::new(k)))
                .map_err(|e| format!("invalid RSA PKCS#1 public key: {e}")),
            _ => parse_spki_der(bytes)
                .or_else(|_| {
                    spki_from_x509_der(bytes)
                        .ok_or_else(|| "invalid X.509 DER".to_owned())
                        .and_then(parse_spki_der)
                })
                .or_else(|_| {
                    rsa::RsaPublicKey::from_pkcs1_der(bytes)
                        .map(|k| AsymKey::RsaPublic(Box::new(k)))
                        .map_err(|e| format!("invalid public key DER: {e}"))
                }),
        };
    }
    if let Some((label, _, der)) = decode_pem_block(bytes) {
        return match label.as_str() {
            "PUBLIC KEY" => parse_spki_der(&der),
            "RSA PUBLIC KEY" => rsa::RsaPublicKey::from_pkcs1_der(&der)
                .map(|k| AsymKey::RsaPublic(Box::new(k)))
                .map_err(|e| format!("invalid RSA PUBLIC KEY: {e}")),
            "CERTIFICATE" | "X509 CERTIFICATE" | "TRUSTED CERTIFICATE" => {
                let spki = spki_from_x509_der(&der).ok_or_else(|| {
                    "unable to extract public key from X.509 certificate".to_owned()
                })?;
                parse_spki_der(spki)
            }
            "PRIVATE KEY" | "ENCRYPTED PRIVATE KEY" | "RSA PRIVATE KEY" | "EC PRIVATE KEY" => {
                parse_private_bytes(bytes, Some("pem"), None, passphrase)?.to_public()
            }
            other => Err(format!("unsupported PEM label: {other}")),
        };
    }
    parse_spki_der(bytes).or_else(|_| {
        parse_private_bytes(bytes, Some("der"), None, passphrase).and_then(|k| k.to_public())
    })
}

fn require_passphrase(passphrase: Option<&[u8]>) -> Result<&[u8], String> {
    passphrase.ok_or_else(|| "encrypted private key requires a passphrase".to_owned())
}

pub(crate) fn parse_private_bytes(
    bytes: &[u8],
    format: Option<&str>,
    key_type: Option<&str>,
    passphrase: Option<&[u8]>,
) -> Result<AsymKey, String> {
    if format == Some("der") {
        return match key_type {
            Some("pkcs1") => rsa::RsaPrivateKey::from_pkcs1_der(bytes)
                .map(|k| AsymKey::RsaPrivate(Box::new(k)))
                .map_err(|e| format!("invalid RSA PKCS#1 private key: {e}")),
            Some("sec1") => p256::SecretKey::from_sec1_der(bytes)
                .map(AsymKey::P256Private)
                .or_else(|_| p384::SecretKey::from_sec1_der(bytes).map(AsymKey::P384Private))
                .map_err(|e| format!("invalid SEC1 private key: {e}")),
            _ => parse_pkcs8_der(bytes)
                .or_else(|e| {
                    if let Some(pass) = passphrase
                        && let Ok(plain) = super::encrypted::decrypt_pkcs8_der(bytes, pass)
                    {
                        return parse_pkcs8_der(&plain);
                    }
                    Err(e)
                })
                .or_else(|_| {
                    rsa::RsaPrivateKey::from_pkcs1_der(bytes)
                        .map(|k| AsymKey::RsaPrivate(Box::new(k)))
                        .map_err(|e| e.to_string())
                })
                .or_else(|_| {
                    p256::SecretKey::from_sec1_der(bytes)
                        .map(AsymKey::P256Private)
                        .or_else(|_| {
                            p384::SecretKey::from_sec1_der(bytes).map(AsymKey::P384Private)
                        })
                        .map_err(|e| format!("invalid private key DER: {e}"))
                }),
        };
    }
    if let Some((label, headers, raw_der)) = decode_pem_block(bytes) {
        let dek_info = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("DEK-Info"))
            .map(|(_, v)| v.as_str());
        let der = if let Some(dek) = dek_info {
            super::encrypted::decrypt_legacy_pem(dek, &raw_der, require_passphrase(passphrase)?)?
        } else {
            raw_der
        };
        return match label.as_str() {
            "PRIVATE KEY" => parse_pkcs8_der(&der),
            "ENCRYPTED PRIVATE KEY" => {
                let plain =
                    super::encrypted::decrypt_pkcs8_der(&der, require_passphrase(passphrase)?)?;
                parse_pkcs8_der(&plain)
            }
            "RSA PRIVATE KEY" => rsa::RsaPrivateKey::from_pkcs1_der(&der)
                .map(|k| AsymKey::RsaPrivate(Box::new(k)))
                .map_err(|e| format!("invalid RSA PRIVATE KEY: {e}")),
            "EC PRIVATE KEY" => p256::SecretKey::from_sec1_der(&der)
                .map(AsymKey::P256Private)
                .or_else(|_| p384::SecretKey::from_sec1_der(&der).map(AsymKey::P384Private))
                .map_err(|e| format!("invalid EC PRIVATE KEY: {e}")),
            other => Err(format!("unsupported private PEM label: {other}")),
        };
    }
    parse_private_bytes(bytes, Some("der"), key_type, passphrase)
}

/// Parses and decrypts any supported PEM or DER private key into a plaintext PKCS#8 DER blob,
/// used by `node:tls` when loading passphrase-protected private keys.
pub(crate) fn decrypt_private_key_pkcs8_der(
    bytes: &[u8],
    passphrase: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    parse_private_bytes(bytes, None, None, passphrase)?.to_pkcs8_der()
}

pub(crate) fn parse_raw_public(curve_or_okp: &str, bytes: &[u8]) -> Result<AsymKey, String> {
    match curve_or_okp {
        "P-256" => p256::PublicKey::from_sec1_bytes(bytes)
            .map(AsymKey::P256Public)
            .map_err(|_| "invalid P-256 raw public key".to_owned()),
        "P-384" => p384::PublicKey::from_sec1_bytes(bytes)
            .map(AsymKey::P384Public)
            .map_err(|_| "invalid P-384 raw public key".to_owned()),
        "Ed25519" => {
            let arr: [u8; 32] = bytes
                .try_into()
                .map_err(|_| "Ed25519 public key must be 32 bytes".to_owned())?;
            Ok(AsymKey::Ed25519Public(arr))
        }
        "X25519" => {
            let arr: [u8; 32] = bytes
                .try_into()
                .map_err(|_| "X25519 public key must be 32 bytes".to_owned())?;
            Ok(AsymKey::X25519Public(arr))
        }
        other => Err(format!("raw public key not supported for {other}")),
    }
}

pub(crate) fn b64url_encode(bytes: &[u8]) -> String {
    crate::encoding::base64(bytes, true)
}

pub(crate) fn b64url_decode(s: &str) -> Result<Vec<u8>, String> {
    crate::encoding::unbase64(s).ok_or_else(|| "invalid base64url field in JWK".to_owned())
}

fn pad_coord(bytes: Vec<u8>, len: usize) -> Result<Vec<u8>, String> {
    if bytes.len() > len {
        return Err("JWK coordinate is too long".to_owned());
    }
    let mut out = vec![0u8; len - bytes.len()];
    out.extend_from_slice(&bytes);
    Ok(out)
}

/// Fields needed to build a JSON Web Key for any [`AsymKey`].
pub(crate) fn key_to_jwk_fields(key: &AsymKey) -> Result<Vec<(&'static str, String)>, String> {
    match key {
        AsymKey::Ed25519Public(pk) => Ok(vec![
            ("kty", "OKP".into()),
            ("crv", "Ed25519".into()),
            ("x", b64url_encode(pk)),
        ]),
        AsymKey::Ed25519Private(sk) => {
            let AsymKey::Ed25519Public(pk) = key.to_public()? else {
                unreachable!()
            };
            Ok(vec![
                ("kty", "OKP".into()),
                ("crv", "Ed25519".into()),
                ("x", b64url_encode(&pk)),
                ("d", b64url_encode(sk)),
            ])
        }
        AsymKey::X25519Public(pk) => Ok(vec![
            ("kty", "OKP".into()),
            ("crv", "X25519".into()),
            ("x", b64url_encode(pk)),
        ]),
        AsymKey::X25519Private(sk) => {
            let AsymKey::X25519Public(pk) = key.to_public()? else {
                unreachable!()
            };
            Ok(vec![
                ("kty", "OKP".into()),
                ("crv", "X25519".into()),
                ("x", b64url_encode(&pk)),
                ("d", b64url_encode(sk)),
            ])
        }
        AsymKey::P256Public(pk) => {
            let pt = pk.to_encoded_point(false);
            Ok(vec![
                ("kty", "EC".into()),
                ("crv", "P-256".into()),
                ("x", b64url_encode(pt.x().ok_or("missing x")?.as_slice())),
                ("y", b64url_encode(pt.y().ok_or("missing y")?.as_slice())),
            ])
        }
        AsymKey::P256Private(sk) => {
            let pt = sk.public_key().to_encoded_point(false);
            Ok(vec![
                ("kty", "EC".into()),
                ("crv", "P-256".into()),
                ("x", b64url_encode(pt.x().ok_or("missing x")?.as_slice())),
                ("y", b64url_encode(pt.y().ok_or("missing y")?.as_slice())),
                ("d", b64url_encode(sk.to_bytes().as_slice())),
            ])
        }
        AsymKey::P384Public(pk) => {
            let pt = pk.to_encoded_point(false);
            Ok(vec![
                ("kty", "EC".into()),
                ("crv", "P-384".into()),
                ("x", b64url_encode(pt.x().ok_or("missing x")?.as_slice())),
                ("y", b64url_encode(pt.y().ok_or("missing y")?.as_slice())),
            ])
        }
        AsymKey::P384Private(sk) => {
            let pt = sk.public_key().to_encoded_point(false);
            Ok(vec![
                ("kty", "EC".into()),
                ("crv", "P-384".into()),
                ("x", b64url_encode(pt.x().ok_or("missing x")?.as_slice())),
                ("y", b64url_encode(pt.y().ok_or("missing y")?.as_slice())),
                ("d", b64url_encode(sk.to_bytes().as_slice())),
            ])
        }
        AsymKey::RsaPublic(pk) => Ok(vec![
            ("kty", "RSA".into()),
            ("n", b64url_encode(&pk.n().to_bytes_be())),
            ("e", b64url_encode(&pk.e().to_bytes_be())),
        ]),
        AsymKey::RsaPrivate(sk) => {
            let mut fields = vec![
                ("kty", "RSA".into()),
                ("n", b64url_encode(&sk.n().to_bytes_be())),
                ("e", b64url_encode(&sk.e().to_bytes_be())),
                ("d", b64url_encode(&sk.d().to_bytes_be())),
            ];
            let primes = sk.primes();
            if primes.len() >= 2 {
                fields.push(("p", b64url_encode(&primes[0].to_bytes_be())));
                fields.push(("q", b64url_encode(&primes[1].to_bytes_be())));
            }
            if let Some(dp) = sk.dp() {
                fields.push(("dp", b64url_encode(&dp.to_bytes_be())));
            }
            if let Some(dq) = sk.dq() {
                fields.push(("dq", b64url_encode(&dq.to_bytes_be())));
            }
            if let Some(qi) = sk.qinv()
                && let Ok(qi_bytes) = qi.to_biguint().ok_or(())
            {
                fields.push(("qi", b64url_encode(&qi_bytes.to_bytes_be())));
            }
            Ok(fields)
        }
    }
}

/// Parses an asymmetric key from a JWK's string fields.
pub(crate) fn key_from_jwk<F>(get_field: F) -> Result<AsymKey, String>
where
    F: Fn(&str) -> Option<String>,
{
    let kty = get_field("kty").ok_or("JWK is missing 'kty'")?;
    match kty.as_str() {
        "OKP" => {
            let crv = get_field("crv").ok_or("OKP JWK is missing 'crv'")?;
            if let Some(d) = get_field("d") {
                let raw: [u8; 32] = b64url_decode(&d)?
                    .try_into()
                    .map_err(|_| "OKP private key 'd' must be 32 bytes".to_owned())?;
                return match crv.as_str() {
                    "Ed25519" => Ok(AsymKey::Ed25519Private(raw)),
                    "X25519" => Ok(AsymKey::X25519Private(raw)),
                    other => Err(format!("unsupported OKP curve: {other}")),
                };
            }
            let x = get_field("x").ok_or("OKP JWK is missing 'x'")?;
            let raw: [u8; 32] = b64url_decode(&x)?
                .try_into()
                .map_err(|_| "OKP public key 'x' must be 32 bytes".to_owned())?;
            match crv.as_str() {
                "Ed25519" => Ok(AsymKey::Ed25519Public(raw)),
                "X25519" => Ok(AsymKey::X25519Public(raw)),
                other => Err(format!("unsupported OKP curve: {other}")),
            }
        }
        "EC" => {
            let crv = get_field("crv").ok_or("EC JWK is missing 'crv'")?;
            let curve = Curve::named(&crv).ok_or_else(|| format!("unsupported EC curve: {crv}"))?;
            let len = curve.coord_len();
            if let Some(d) = get_field("d") {
                let d_bytes = pad_coord(b64url_decode(&d)?, len)?;
                return match curve {
                    Curve::P256 => p256::SecretKey::from_slice(&d_bytes)
                        .map(AsymKey::P256Private)
                        .map_err(|_| "invalid P-256 private JWK".to_owned()),
                    Curve::P384 => p384::SecretKey::from_slice(&d_bytes)
                        .map(AsymKey::P384Private)
                        .map_err(|_| "invalid P-384 private JWK".to_owned()),
                };
            }
            let x = pad_coord(
                b64url_decode(&get_field("x").ok_or("EC JWK missing 'x'")?)?,
                len,
            )?;
            let y = pad_coord(
                b64url_decode(&get_field("y").ok_or("EC JWK missing 'y'")?)?,
                len,
            )?;
            let mut sec1 = Vec::with_capacity(1 + len * 2);
            sec1.push(0x04);
            sec1.extend_from_slice(&x);
            sec1.extend_from_slice(&y);
            match curve {
                Curve::P256 => p256::PublicKey::from_sec1_bytes(&sec1)
                    .map(AsymKey::P256Public)
                    .map_err(|_| "invalid P-256 public JWK".to_owned()),
                Curve::P384 => p384::PublicKey::from_sec1_bytes(&sec1)
                    .map(AsymKey::P384Public)
                    .map_err(|_| "invalid P-384 public JWK".to_owned()),
            }
        }
        "RSA" => {
            let n = BigUint::from_bytes_be(&b64url_decode(
                &get_field("n").ok_or("RSA JWK missing 'n'")?,
            )?);
            let e = BigUint::from_bytes_be(&b64url_decode(
                &get_field("e").ok_or("RSA JWK missing 'e'")?,
            )?);
            if let Some(d_str) = get_field("d") {
                let d = BigUint::from_bytes_be(&b64url_decode(&d_str)?);
                let p = BigUint::from_bytes_be(&b64url_decode(
                    &get_field("p").ok_or("RSA private JWK missing 'p'")?,
                )?);
                let q = BigUint::from_bytes_be(&b64url_decode(
                    &get_field("q").ok_or("RSA private JWK missing 'q'")?,
                )?);
                let mut key = rsa::RsaPrivateKey::from_components(n, e, d, vec![p, q])
                    .map_err(|err| format!("invalid RSA private JWK: {err}"))?;
                let _ = key.precompute();
                return Ok(AsymKey::RsaPrivate(Box::new(key)));
            }
            rsa::RsaPublicKey::new(n, e)
                .map(|k| AsymKey::RsaPublic(Box::new(k)))
                .map_err(|err| format!("invalid RSA public JWK: {err}"))
        }
        other => Err(format!("unsupported JWK kty: {other}")),
    }
}

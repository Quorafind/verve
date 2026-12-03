//! PKCS#12 (`.pfx` / `.p12`, RFC 7292) bundle parser extracting private keys and X.509
//! certificate chains for `node:tls` and `node:https`.

use super::encrypted::{
    BerTlv, decrypt_pbe, decrypt_pkcs8_der, read_asn1_u64, read_ber, read_ber_tag,
    read_octet_string,
};
use super::{HashAlg, Mac, same_bytes};

// PKCS#7 / CMS ContentType OIDs.
const OID_DATA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x01];
const OID_ENCRYPTED_DATA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x06];

// PKCS#12 SafeBag OIDs.
const OID_KEY_BAG: &[u8] = &[
    0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x0c, 0x0a, 0x01, 0x01,
];
const OID_SHROUDED_KEY_BAG: &[u8] = &[
    0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x0c, 0x0a, 0x01, 0x02,
];
const OID_CERT_BAG: &[u8] = &[
    0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x0c, 0x0a, 0x01, 0x03,
];
const OID_SAFE_CONTENTS_BAG: &[u8] = &[
    0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x0c, 0x0a, 0x01, 0x06,
];

// PKCS#12 CertTypes: x509Certificate (1.2.840.113549.1.9.22.1).
const OID_X509_CERT: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x16, 0x01];

// Digest OIDs for MacData verification.
const OID_SHA1: &[u8] = &[0x2b, 0x0e, 0x03, 0x02, 0x1a];
const OID_SHA256: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];
const OID_SHA384: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x02];
const OID_SHA512: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x03];
const OID_SHA224: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x04];

/// Extracted credentials from a PKCS#12 bundle.
#[derive(Default)]
pub(crate) struct Pkcs12Bundle {
    pub(crate) private_key_pkcs8: Option<Vec<u8>>,
    pub(crate) certs_der: Vec<Vec<u8>>,
}

/// Parses a PKCS#12 (`.pfx` / `.p12`) DER/BER container, verifying its MAC when present and
/// extracting the private key (as plaintext PKCS#8 DER) and all X.509 certificates.
pub(crate) fn parse_pfx(pfx_der: &[u8], passphrase: &[u8]) -> Result<Pkcs12Bundle, String> {
    let outer = read_ber_tag(pfx_der, 0x30).ok_or("invalid PKCS#12 PFX container")?;
    let (version, cur) = read_asn1_u64(outer.body).ok_or("missing PKCS#12 version")?;
    if version != 3 {
        return Err(format!("unsupported PKCS#12 version: {version}"));
    }
    let auth_safe = read_ber_tag(cur, 0x30).ok_or("missing PKCS#12 authSafe")?;
    let auth_oid = read_ber_tag(auth_safe.body, 0x06).ok_or("missing authSafe OID")?;
    if auth_oid.body != OID_DATA {
        return Err("unsupported PKCS#12 authSafe content type".to_owned());
    }
    let explicit = read_ber_tag(auth_oid.rest, 0xa0).ok_or("missing authSafe content")?;
    let (auth_bytes, _) =
        read_octet_string(explicit.body).ok_or("invalid authSafe OCTET STRING")?;

    if !auth_safe.rest.is_empty()
        && let Some(mac_data) = read_ber_tag(auth_safe.rest, 0x30)
    {
        verify_mac(mac_data.body, &auth_bytes, passphrase)?;
    }

    let safe_seq = read_ber_tag(&auth_bytes, 0x30).ok_or("invalid AuthenticatedSafe SEQUENCE")?;
    let mut bundle = Pkcs12Bundle::default();
    let mut item_cur = safe_seq.body;
    while !item_cur.is_empty() {
        let ci = read_ber_tag(item_cur, 0x30).ok_or("invalid ContentInfo in AuthenticatedSafe")?;
        process_content_info(ci.body, passphrase, &mut bundle)?;
        item_cur = ci.rest;
    }
    Ok(bundle)
}

fn process_content_info(
    body: &[u8],
    passphrase: &[u8],
    bundle: &mut Pkcs12Bundle,
) -> Result<(), String> {
    let oid = read_ber_tag(body, 0x06).ok_or("missing ContentInfo OID")?;
    let Some(explicit) = read_ber_tag(oid.rest, 0xa0) else {
        return Ok(());
    };
    match oid.body {
        OID_DATA => {
            let (raw, _) = read_octet_string(explicit.body).ok_or("invalid data ContentInfo")?;
            parse_safe_contents(&raw, passphrase, bundle)
        }
        OID_ENCRYPTED_DATA => {
            let enc_data =
                read_ber_tag(explicit.body, 0x30).ok_or("invalid EncryptedData SEQUENCE")?;
            let (_ver, cur) =
                read_asn1_u64(enc_data.body).ok_or("missing EncryptedData version")?;
            let eci = read_ber_tag(cur, 0x30).ok_or("missing EncryptedContentInfo")?;
            let _ct_oid = read_ber_tag(eci.body, 0x06).ok_or("missing encrypted contentType")?;
            let alg = read_ber_tag(_ct_oid.rest, 0x30).ok_or("missing contentEncryptionAlg")?;
            let ciphertext = read_implicit_octet_string(alg.rest)
                .ok_or("missing encryptedContent in EncryptedData")?;
            let plain = decrypt_pbe(alg.body, &ciphertext, passphrase)?;
            parse_safe_contents(&plain, passphrase, bundle)
        }
        _ => Ok(()),
    }
}

/// Reads an IMPLICIT `[0]` OCTET STRING (`0x80` primitive or `0xa0` constructed BER).
fn read_implicit_octet_string(input: &[u8]) -> Option<Vec<u8>> {
    let tlv = read_ber(input)?;
    if tlv.tag == 0x80 {
        return Some(tlv.body.to_vec());
    }
    if tlv.tag == 0xa0 {
        let mut out = Vec::new();
        let mut cur = tlv.body;
        while !cur.is_empty() {
            let (chunk, next) = read_octet_string(cur)?;
            out.extend_from_slice(&chunk);
            cur = next;
        }
        return Some(out);
    }
    None
}

fn parse_safe_contents(
    der: &[u8],
    passphrase: &[u8],
    bundle: &mut Pkcs12Bundle,
) -> Result<(), String> {
    let seq = read_ber_tag(der, 0x30).ok_or("invalid SafeContents SEQUENCE")?;
    let mut cur = seq.body;
    while !cur.is_empty() {
        let bag = read_ber_tag(cur, 0x30).ok_or("invalid SafeBag SEQUENCE")?;
        process_safe_bag(bag, passphrase, bundle)?;
        cur = bag.rest;
    }
    Ok(())
}

fn process_safe_bag(
    bag: BerTlv<'_>,
    passphrase: &[u8],
    bundle: &mut Pkcs12Bundle,
) -> Result<(), String> {
    let bag_id = read_ber_tag(bag.body, 0x06).ok_or("missing SafeBag OID")?;
    let bag_val = read_ber_tag(bag_id.rest, 0xa0).ok_or("missing SafeBag value")?;
    match bag_id.body {
        OID_KEY_BAG => {
            if bundle.private_key_pkcs8.is_none() {
                bundle.private_key_pkcs8 = Some(bag_val.body.to_vec());
            }
        }
        OID_SHROUDED_KEY_BAG => {
            let plain = decrypt_pkcs8_der(bag_val.body, passphrase)?;
            if bundle.private_key_pkcs8.is_none() {
                bundle.private_key_pkcs8 = Some(plain);
            }
        }
        OID_CERT_BAG => {
            let cert_bag = read_ber_tag(bag_val.body, 0x30).ok_or("invalid CertBag SEQUENCE")?;
            let cert_id = read_ber_tag(cert_bag.body, 0x06).ok_or("missing CertBag certId")?;
            if cert_id.body == OID_X509_CERT {
                let explicit = read_ber_tag(cert_id.rest, 0xa0).ok_or("missing certValue")?;
                let (cert_der, _) =
                    read_octet_string(explicit.body).ok_or("invalid X.509 certValue")?;
                bundle.certs_der.push(cert_der);
            }
        }
        OID_SAFE_CONTENTS_BAG => {
            parse_safe_contents(bag_val.body, passphrase, bundle)?;
        }
        _ => {}
    }
    Ok(())
}

// ─── RFC 7292 §B.2 KDF & MacData verification ───────────────────────────────────────────────

fn digest_from_oid(oid: &[u8]) -> Option<(HashAlg, usize)> {
    match oid {
        OID_SHA1 => Some((HashAlg::Sha1, 20)),
        OID_SHA224 => Some((HashAlg::Sha224, 28)),
        OID_SHA256 => Some((HashAlg::Sha256, 32)),
        OID_SHA384 => Some((HashAlg::Sha384, 48)),
        OID_SHA512 => Some((HashAlg::Sha512, 64)),
        _ => None,
    }
}

fn verify_mac(mac_data_body: &[u8], auth_bytes: &[u8], passphrase: &[u8]) -> Result<(), String> {
    let digest_info = read_ber_tag(mac_data_body, 0x30).ok_or("invalid MacData DigestInfo")?;
    let alg_seq = read_ber_tag(digest_info.body, 0x30).ok_or("missing MacData algorithm")?;
    let alg_oid = read_ber_tag(alg_seq.body, 0x06).ok_or("missing MacData digest OID")?;
    let (alg, key_len) =
        digest_from_oid(alg_oid.body).ok_or("unsupported PKCS#12 MAC digest algorithm")?;
    let (expected_mac, _) =
        read_octet_string(alg_seq.rest).ok_or("missing MacData digest bytes")?;
    let (salt, rest) = read_octet_string(digest_info.rest).ok_or("missing MacData salt")?;
    let iterations = read_asn1_u64(rest).map_or(1u32, |(n, _)| n as u32);
    if iterations == 0 {
        return Err("PKCS#12 MAC iteration count must be positive".to_owned());
    }

    let pw_bmp = encode_bmp_password(passphrase);
    let key = pkcs12_kdf(alg, 3, &pw_bmp, &salt, iterations, key_len);
    let computed = Mac::once(alg, &key, auth_bytes);
    if same_bytes(&computed, &expected_mac) {
        return Ok(());
    }
    // RFC 7292 allows an empty password to be encoded as zero bytes instead of two NUL bytes.
    if passphrase.is_empty() {
        let key_empty = pkcs12_kdf(alg, 3, &[], &salt, iterations, key_len);
        if same_bytes(&Mac::once(alg, &key_empty, auth_bytes), &expected_mac) {
            return Ok(());
        }
    }
    Err("PKCS#12 MAC verify failure (invalid password or corrupted file)".to_owned())
}

fn encode_bmp_password(passphrase: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(passphrase);
    let mut out: Vec<u8> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
    out.extend_from_slice(&[0, 0]);
    out
}

/// RFC 7292 Appendix B.2 general key derivation function.
fn pkcs12_kdf(
    alg: HashAlg,
    id: u8,
    pass_bmp: &[u8],
    salt: &[u8],
    iterations: u32,
    out_len: usize,
) -> Vec<u8> {
    let v = alg.block_size();
    let d = vec![id; v];
    let pad_repeat = |src: &[u8]| -> Vec<u8> {
        if src.is_empty() {
            return Vec::new();
        }
        let target = src.len().div_ceil(v) * v;
        src.iter().copied().cycle().take(target).collect()
    };
    let mut i_buf = pad_repeat(salt);
    i_buf.extend_from_slice(&pad_repeat(pass_bmp));
    let mut derived = Vec::with_capacity(out_len);
    while derived.len() < out_len {
        let mut a = Vec::with_capacity(d.len() + i_buf.len());
        a.extend_from_slice(&d);
        a.extend_from_slice(&i_buf);
        let mut hash = alg.digest(&a);
        for _ in 1..iterations {
            hash = alg.digest(&hash);
        }
        derived.extend_from_slice(&hash);
        if derived.len() >= out_len {
            break;
        }
        let b: Vec<u8> = hash.iter().copied().cycle().take(v).collect();
        for chunk in i_buf.chunks_exact_mut(v) {
            add_be_plus_one(chunk, &b);
        }
    }
    derived.truncate(out_len);
    derived
}

/// Computes `dst = (dst + rhs + 1) mod 2^(8*v)` on equal-length big-endian byte slices.
fn add_be_plus_one(dst: &mut [u8], rhs: &[u8]) {
    let mut carry: u16 = 1;
    for (a, &b) in dst.iter_mut().rev().zip(rhs.iter().rev()) {
        let sum = u16::from(*a) + u16::from(b) + carry;
        *a = sum as u8;
        carry = sum >> 8;
    }
}

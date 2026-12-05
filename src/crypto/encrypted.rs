//! Encrypted private key codecs: PKCS#8 `EncryptedPrivateKeyInfo` (RFC 5958 / PBES2 RFC 8018)
//! and legacy OpenSSL PEM encryption (`Proc-Type: 4,ENCRYPTED` / `DEK-Info`), plus a BER/DER
//! cursor shared with [`super::pkcs12`].

use super::{HashAlg, pbkdf2, primitives, random_bytes};

// ─── OID constants (DER content bytes without tag/length) ───────────────────────────────────

const OID_PBES2: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x05, 0x0d];
const OID_PBKDF2: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x05, 0x0c];
const OID_SCRYPT: &[u8] = &[0x2b, 0x06, 0x01, 0x04, 0x01, 0xda, 0x47, 0x04, 0x0b];

const OID_HMAC_SHA1: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x02, 0x07];
const OID_HMAC_SHA224: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x02, 0x08];
const OID_HMAC_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x02, 0x09];
const OID_HMAC_SHA384: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x02, 0x0a];
const OID_HMAC_SHA512: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x02, 0x0b];

const OID_AES_128_CBC: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x01, 0x02];
const OID_AES_192_CBC: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x01, 0x16];
const OID_AES_256_CBC: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x01, 0x2a];
const OID_AES_128_GCM: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x01, 0x06];
const OID_AES_192_GCM: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x01, 0x1a];
const OID_AES_256_GCM: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x01, 0x2e];

// ─── Minimal BER/DER cursor and DER encoder ─────────────────────────────────────────────────

/// A single parsed ASN.1 BER/DER element, supporting both definite and constructed indefinite
/// lengths (the latter emitted by OpenSSL for PKCS#12 containers).
#[derive(Clone, Copy)]
pub(crate) struct BerTlv<'a> {
    pub(crate) tag: u8,
    pub(crate) body: &'a [u8],
    pub(crate) rest: &'a [u8],
}

/// Reads one BER/DER TLV from `input`.
pub(crate) fn read_ber(input: &[u8]) -> Option<BerTlv<'_>> {
    let &tag = input.first()?;
    let &first_len = input.get(1)?;
    if first_len == 0x80 {
        // Indefinite length is only valid for constructed tags (bit 5 set).
        if tag & 0x20 == 0 {
            return None;
        }
        let body_start = &input[2..];
        let mut cursor = body_start;
        loop {
            if cursor.len() < 2 {
                return None;
            }
            if cursor[0] == 0x00 && cursor[1] == 0x00 {
                let body_len = body_start.len() - cursor.len();
                return Some(BerTlv {
                    tag,
                    body: &body_start[..body_len],
                    rest: &cursor[2..],
                });
            }
            cursor = read_ber(cursor)?.rest;
        }
    }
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
    Some(BerTlv {
        tag,
        body: &input[header_len..end],
        rest: &input[end..],
    })
}

pub(crate) fn read_ber_tag(input: &[u8], expected: u8) -> Option<BerTlv<'_>> {
    let tlv = read_ber(input)?;
    (tlv.tag == expected).then_some(tlv)
}

/// Reads an ASN.1 OCTET STRING (primitive `0x04` or constructed BER `0x24`), flattening chunks.
pub(crate) fn read_octet_string(input: &[u8]) -> Option<(Vec<u8>, &[u8])> {
    let tlv = read_ber(input)?;
    if tlv.tag == 0x04 {
        return Some((tlv.body.to_vec(), tlv.rest));
    }
    if tlv.tag == 0x24 {
        let mut out = Vec::new();
        let mut cur = tlv.body;
        while !cur.is_empty() {
            let (chunk, next) = read_octet_string(cur)?;
            out.extend_from_slice(&chunk);
            cur = next;
        }
        return Some((out, tlv.rest));
    }
    None
}

/// Reads a non-negative DER/BER INTEGER into a `u64`.
pub(crate) fn read_asn1_u64(input: &[u8]) -> Option<(u64, &[u8])> {
    let tlv = read_ber_tag(input, 0x02)?;
    if tlv.body.is_empty() || (tlv.body[0] & 0x80) != 0 {
        return None;
    }
    let trimmed = if tlv.body.len() > 1 && tlv.body[0] == 0 {
        &tlv.body[1..]
    } else {
        tlv.body
    };
    if trimmed.len() > 8 {
        return None;
    }
    let mut val = 0u64;
    for &b in trimmed {
        val = (val << 8) | u64::from(b);
    }
    Some((val, tlv.rest))
}

fn der_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 6);
    out.push(tag);
    let len = body.len();
    if len < 0x80 {
        out.push(len as u8);
    } else {
        let bytes = len.to_be_bytes();
        let first = bytes
            .iter()
            .position(|&b| b != 0)
            .unwrap_or(bytes.len() - 1);
        let count = bytes.len() - first;
        out.push(0x80 | (count as u8));
        out.extend_from_slice(&bytes[first..]);
    }
    out.extend_from_slice(body);
    out
}

fn der_seq(parts: &[Vec<u8>]) -> Vec<u8> {
    let mut body = Vec::new();
    for part in parts {
        body.extend_from_slice(part);
    }
    der_tlv(0x30, &body)
}

fn der_oid(oid: &[u8]) -> Vec<u8> {
    der_tlv(0x06, oid)
}

fn der_octet(bytes: &[u8]) -> Vec<u8> {
    der_tlv(0x04, bytes)
}

fn der_u64(value: u64) -> Vec<u8> {
    if value == 0 {
        return der_tlv(0x02, &[0]);
    }
    let bytes = value.to_be_bytes();
    let first = bytes
        .iter()
        .position(|&b| b != 0)
        .unwrap_or(bytes.len() - 1);
    let slice = &bytes[first..];
    if slice[0] & 0x80 != 0 {
        let mut prefixed = Vec::with_capacity(slice.len() + 1);
        prefixed.push(0);
        prefixed.extend_from_slice(slice);
        der_tlv(0x02, &prefixed)
    } else {
        der_tlv(0x02, slice)
    }
}

fn der_null() -> Vec<u8> {
    vec![0x05, 0x00]
}

// ─── Cipher description ─────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EncCipher {
    Aes128Cbc,
    Aes192Cbc,
    Aes256Cbc,
    Aes128Gcm,
    Aes192Gcm,
    Aes256Gcm,
}

impl EncCipher {
    /// Parses a Node/OpenSSL cipher name (e.g. `aes-256-cbc`, `aes-128-gcm`).
    pub(crate) fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "aes-128-cbc" | "aes128" => Some(Self::Aes128Cbc),
            "aes-192-cbc" | "aes192" => Some(Self::Aes192Cbc),
            "aes-256-cbc" | "aes256" => Some(Self::Aes256Cbc),
            "aes-128-gcm" => Some(Self::Aes128Gcm),
            "aes-192-gcm" => Some(Self::Aes192Gcm),
            "aes-256-gcm" => Some(Self::Aes256Gcm),
            _ => None,
        }
    }

    fn from_oid(oid: &[u8]) -> Option<Self> {
        match oid {
            OID_AES_128_CBC => Some(Self::Aes128Cbc),
            OID_AES_192_CBC => Some(Self::Aes192Cbc),
            OID_AES_256_CBC => Some(Self::Aes256Cbc),
            OID_AES_128_GCM => Some(Self::Aes128Gcm),
            OID_AES_192_GCM => Some(Self::Aes192Gcm),
            OID_AES_256_GCM => Some(Self::Aes256Gcm),
            _ => None,
        }
    }

    fn oid(self) -> &'static [u8] {
        match self {
            Self::Aes128Cbc => OID_AES_128_CBC,
            Self::Aes192Cbc => OID_AES_192_CBC,
            Self::Aes256Cbc => OID_AES_256_CBC,
            Self::Aes128Gcm => OID_AES_128_GCM,
            Self::Aes192Gcm => OID_AES_192_GCM,
            Self::Aes256Gcm => OID_AES_256_GCM,
        }
    }

    fn key_len(self) -> usize {
        match self {
            Self::Aes128Cbc | Self::Aes128Gcm => 16,
            Self::Aes192Cbc | Self::Aes192Gcm => 24,
            Self::Aes256Cbc | Self::Aes256Gcm => 32,
        }
    }

    fn is_gcm(self) -> bool {
        matches!(self, Self::Aes128Gcm | Self::Aes192Gcm | Self::Aes256Gcm)
    }

    fn dek_name(self) -> Option<&'static str> {
        match self {
            Self::Aes128Cbc => Some("AES-128-CBC"),
            Self::Aes192Cbc => Some("AES-192-CBC"),
            Self::Aes256Cbc => Some("AES-256-CBC"),
            _ => None,
        }
    }
}

// ─── PBES2 encryption & decryption ──────────────────────────────────────────────────────────

fn derive_pbes2_key(kdf_alg: &[u8], passphrase: &[u8], key_len: usize) -> Result<Vec<u8>, String> {
    let oid = read_ber_tag(kdf_alg, 0x06).ok_or("missing KDF OID in PBES2")?;
    let params = read_ber_tag(oid.rest, 0x30).ok_or("missing KDF parameters in PBES2")?;
    match oid.body {
        OID_PBKDF2 => {
            let (salt, cur) = read_octet_string(params.body).ok_or("invalid PBKDF2 salt")?;
            let (iters, mut cur) = read_asn1_u64(cur).ok_or("invalid PBKDF2 iteration count")?;
            let mut derived_len = key_len;
            if let Some((explicit_len, next)) = read_asn1_u64(cur) {
                derived_len = explicit_len as usize;
                cur = next;
            }
            if derived_len != key_len {
                return Err(format!(
                    "PBKDF2 key length {derived_len} does not match cipher key length {key_len}"
                ));
            }
            let prf = if let Some(prf_seq) = read_ber_tag(cur, 0x30) {
                let prf_oid = read_ber_tag(prf_seq.body, 0x06).ok_or("missing PBKDF2 PRF OID")?;
                match prf_oid.body {
                    OID_HMAC_SHA1 => HashAlg::Sha1,
                    OID_HMAC_SHA224 => HashAlg::Sha224,
                    OID_HMAC_SHA256 => HashAlg::Sha256,
                    OID_HMAC_SHA384 => HashAlg::Sha384,
                    OID_HMAC_SHA512 => HashAlg::Sha512,
                    _ => return Err("unsupported PBKDF2 PRF algorithm".to_owned()),
                }
            } else {
                HashAlg::Sha1
            };
            let iterations = u32::try_from(iters).map_err(|_| "PBKDF2 iterations overflow")?;
            if iterations == 0 {
                return Err("PBKDF2 iterations must be positive".to_owned());
            }
            Ok(pbkdf2(prf, passphrase, &salt, iterations, key_len))
        }
        OID_SCRYPT => {
            let (salt, cur) = read_octet_string(params.body).ok_or("invalid scrypt salt")?;
            let (cost, cur) = read_asn1_u64(cur).ok_or("invalid scrypt cost")?;
            let (block_size, cur) = read_asn1_u64(cur).ok_or("invalid scrypt block size")?;
            let (parallel, cur) = read_asn1_u64(cur).ok_or("invalid scrypt parallelization")?;
            if let Some((explicit_len, _)) = read_asn1_u64(cur)
                && explicit_len as usize != key_len
            {
                return Err("scrypt key length does not match cipher".to_owned());
            }
            if cost < 2 || !cost.is_power_of_two() {
                return Err("invalid scrypt cost parameter".to_owned());
            }
            let log_n = cost.trailing_zeros() as u8;
            let scrypt_params =
                scrypt::Params::new(log_n, block_size as u32, parallel as u32, key_len)
                    .map_err(|_| "invalid scrypt parameters".to_owned())?;
            let mut out = vec![0u8; key_len];
            scrypt::scrypt(passphrase, &salt, &scrypt_params, &mut out)
                .map_err(|_| "scrypt key derivation failed".to_owned())?;
            Ok(out)
        }
        _ => Err("unsupported PBES2 key derivation algorithm".to_owned()),
    }
}

/// Decrypts ciphertext using an `AlgorithmIdentifier` body (PBES2). Shared by PKCS#8 and PKCS#12.
pub(crate) fn decrypt_pbe(
    alg_id_body: &[u8],
    ciphertext: &[u8],
    passphrase: &[u8],
) -> Result<Vec<u8>, String> {
    let alg_oid = read_ber_tag(alg_id_body, 0x06).ok_or("missing encryption algorithm OID")?;
    if alg_oid.body != OID_PBES2 {
        return Err("unsupported PBE encryption algorithm (only PBES2 is supported)".to_owned());
    }
    let pbes2_params = read_ber_tag(alg_oid.rest, 0x30).ok_or("missing PBES2 parameters")?;
    let kdf_seq = read_ber_tag(pbes2_params.body, 0x30).ok_or("missing PBES2 KDF")?;
    let enc_seq = read_ber_tag(kdf_seq.rest, 0x30).ok_or("missing PBES2 encryption scheme")?;
    let enc_oid = read_ber_tag(enc_seq.body, 0x06).ok_or("missing PBES2 cipher OID")?;
    let cipher = EncCipher::from_oid(enc_oid.body)
        .ok_or_else(|| "unsupported PBES2 encryption cipher".to_owned())?;
    let key = derive_pbes2_key(kdf_seq.body, passphrase, cipher.key_len())?;
    if cipher.is_gcm() {
        let (nonce, tag_len) = if let Some(gcm_seq) = read_ber_tag(enc_oid.rest, 0x30) {
            let (nonce, rest) = read_octet_string(gcm_seq.body).ok_or("invalid AES-GCM nonce")?;
            let tag_len = read_asn1_u64(rest).map_or(12, |(n, _)| n as usize);
            (nonce, tag_len)
        } else {
            let (nonce, _) = read_octet_string(enc_oid.rest).ok_or("invalid AES-GCM nonce")?;
            (nonce, 16)
        };
        super::gcm_open(&key, &nonce, &[], ciphertext, tag_len)
            .ok_or_else(|| "bad decrypt (wrong passphrase or corrupted AES-GCM key)".to_owned())
    } else {
        let (iv, _) = read_octet_string(enc_oid.rest).ok_or("missing AES-CBC IV in PBES2")?;
        let iv: [u8; 16] = iv
            .try_into()
            .map_err(|_| "AES-CBC IV in PBES2 must be 16 bytes".to_owned())?;
        primitives::aes_cbc_decrypt(&key, &iv, ciphertext)
            .ok_or_else(|| "bad decrypt (wrong passphrase or invalid padding)".to_owned())
    }
}

/// Decrypts a PKCS#8 `EncryptedPrivateKeyInfo` DER blob into a plaintext PKCS#8 DER blob.
pub(crate) fn decrypt_pkcs8_der(der: &[u8], passphrase: &[u8]) -> Result<Vec<u8>, String> {
    let outer = read_ber_tag(der, 0x30).ok_or("invalid EncryptedPrivateKeyInfo SEQUENCE")?;
    let alg = read_ber_tag(outer.body, 0x30).ok_or("missing encryptionAlgorithm in PKCS#8")?;
    let (ciphertext, _) =
        read_octet_string(alg.rest).ok_or("missing encryptedData in EncryptedPrivateKeyInfo")?;
    decrypt_pbe(alg.body, &ciphertext, passphrase)
}

/// Encrypts a plaintext PKCS#8 DER blob into an RFC 5958 `EncryptedPrivateKeyInfo` DER blob using
/// PBES2 with PBKDF2-HMAC-SHA256.
pub(crate) fn encrypt_pkcs8_der(
    plain_der: &[u8],
    cipher: EncCipher,
    passphrase: &[u8],
) -> Result<Vec<u8>, String> {
    let salt = random_bytes(16);
    let iterations: u32 = 2048;
    let key = pbkdf2(
        HashAlg::Sha256,
        passphrase,
        &salt,
        iterations,
        cipher.key_len(),
    );
    let (enc_scheme, ciphertext) = if cipher.is_gcm() {
        let nonce = random_bytes(12);
        let sealed = super::gcm_seal(&key, &nonce, &[], plain_der, 16)
            .ok_or_else(|| "AES-GCM encryption failed".to_owned())?;
        let gcm_params = der_seq(&[der_octet(&nonce), der_u64(16)]);
        (der_seq(&[der_oid(cipher.oid()), gcm_params]), sealed)
    } else {
        let iv_vec = random_bytes(16);
        let iv: [u8; 16] = iv_vec
            .as_slice()
            .try_into()
            .map_err(|_| "IV length error".to_owned())?;
        let sealed = primitives::aes_cbc_encrypt(&key, &iv, plain_der)
            .ok_or_else(|| "AES-CBC encryption failed".to_owned())?;
        (der_seq(&[der_oid(cipher.oid()), der_octet(&iv)]), sealed)
    };
    let prf = der_seq(&[der_oid(OID_HMAC_SHA256), der_null()]);
    let kdf_params = der_seq(&[der_octet(&salt), der_u64(u64::from(iterations)), prf]);
    let kdf = der_seq(&[der_oid(OID_PBKDF2), kdf_params]);
    let pbes2_params = der_seq(&[kdf, enc_scheme]);
    let alg_id = der_seq(&[der_oid(OID_PBES2), pbes2_params]);
    Ok(der_seq(&[alg_id, der_octet(&ciphertext)]))
}

// ─── Legacy OpenSSL PEM encryption (`Proc-Type: 4,ENCRYPTED` + `DEK-Info`) ──────────────────

/// OpenSSL `EVP_BytesToKey` using MD5 with an 8-byte salt (the first 8 bytes of the IV).
fn evp_bytes_to_key(passphrase: &[u8], salt: &[u8], key_len: usize) -> Vec<u8> {
    let mut key = Vec::with_capacity(key_len + 16);
    let mut prev: Vec<u8> = Vec::new();
    while key.len() < key_len {
        let mut input = Vec::with_capacity(prev.len() + passphrase.len() + salt.len());
        input.extend_from_slice(&prev);
        input.extend_from_slice(passphrase);
        input.extend_from_slice(salt);
        prev = HashAlg::Md5.digest(&input);
        key.extend_from_slice(&prev);
    }
    key.truncate(key_len);
    key
}

/// Decrypts a legacy PEM body given its `DEK-Info` header value (`<CIPHER>,<HEX_IV>`).
pub(crate) fn decrypt_legacy_pem(
    dek_info: &str,
    ciphertext: &[u8],
    passphrase: &[u8],
) -> Result<Vec<u8>, String> {
    let (alg_name, iv_hex) = dek_info
        .split_once(',')
        .ok_or("malformed PEM DEK-Info header")?;
    let cipher = EncCipher::from_name(alg_name.trim())
        .filter(|c| !c.is_gcm())
        .ok_or_else(|| format!("unsupported legacy PEM cipher: {}", alg_name.trim()))?;
    let iv_bytes = super::from_hex(iv_hex.trim());
    let iv: [u8; 16] = iv_bytes
        .try_into()
        .map_err(|_| "legacy PEM IV must be 16 bytes for AES-CBC".to_owned())?;
    let key = evp_bytes_to_key(passphrase, &iv[..8], cipher.key_len());
    primitives::aes_cbc_decrypt(&key, &iv, ciphertext)
        .ok_or_else(|| "bad decrypt (wrong passphrase for encrypted PEM)".to_owned())
}

/// Encrypts a PKCS#1 or SEC1 DER key into a legacy OpenSSL PEM block (`Proc-Type: 4,ENCRYPTED`).
pub(crate) fn encrypt_legacy_pem(
    label: &str,
    plain_der: &[u8],
    cipher: EncCipher,
    passphrase: &[u8],
) -> Result<String, String> {
    let dek_name = cipher
        .dek_name()
        .ok_or("legacy PKCS#1/SEC1 PEM encryption requires an AES-CBC cipher")?;
    let iv_vec = random_bytes(16);
    let iv: [u8; 16] = iv_vec
        .as_slice()
        .try_into()
        .map_err(|_| "IV length error".to_owned())?;
    let key = evp_bytes_to_key(passphrase, &iv[..8], cipher.key_len());
    let ciphertext = primitives::aes_cbc_encrypt(&key, &iv, plain_der)
        .ok_or_else(|| "AES-CBC encryption failed".to_owned())?;
    let iv_hex = crate::encoding::hex(&iv).to_ascii_uppercase();
    let b64 = crate::encoding::base64(&ciphertext, false);
    let mut out = format!(
        "-----BEGIN {label}-----\nProc-Type: 4,ENCRYPTED\nDEK-Info: {dek_name},{iv_hex}\n\n"
    );
    for chunk in b64.as_bytes().chunks(64) {
        if let Ok(line) = std::str::from_utf8(chunk) {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push_str(&format!("-----END {label}-----\n"));
    Ok(out)
}

//! Pure cryptographic operations on [`AsymKey`]: key generation, signing, verification,
//! RSA encryption/decryption (OAEP & PKCS#1 v1.5), and ECDH / X25519 key agreement.

use p256::ecdsa::signature::hazmat::{PrehashSigner as _, PrehashVerifier as _};
#[cfg(feature = "node")]
use rsa::traits::{PrivateKeyParts as _, PublicKeyParts as _};
use rsa::{BigUint, Oaep, Pkcs1v15Encrypt, Pkcs1v15Sign, Pss, RsaPrivateKey};
use sha1::Sha1;
use sha2::{Sha256, Sha384, Sha512};

use super::HashAlg;
use super::keys::{AsymKey, Curve, OsRng};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RsaSignPadding {
    Pkcs1v15,
    Pss { salt_len: Option<usize> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RsaEncPadding {
    Pkcs1v15,
    Oaep { hash: HashAlg },
}

/// The padding of `privateEncrypt`/`publicDecrypt`, which only `node:crypto` has.
#[cfg(feature = "node")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RsaPrivEncPadding {
    Pkcs1v15,
    NoPadding,
}

pub(crate) fn generate_rsa(
    modulus_bits: usize,
    public_exponent: u64,
) -> Result<(AsymKey, AsymKey), String> {
    if !(512..=8192).contains(&modulus_bits) || !modulus_bits.is_multiple_of(8) {
        return Err(format!("unsupported RSA modulusLength: {modulus_bits}"));
    }
    if public_exponent < 3 || public_exponent.is_multiple_of(2) {
        return Err(format!("invalid RSA publicExponent: {public_exponent}"));
    }
    let exp = BigUint::from(public_exponent);
    let priv_key = RsaPrivateKey::new_with_exp(&mut OsRng, modulus_bits, &exp)
        .map_err(|e| format!("RSA key generation failed: {e}"))?;
    let pub_key = priv_key.to_public_key();
    Ok((
        AsymKey::RsaPublic(Box::new(pub_key)),
        AsymKey::RsaPrivate(Box::new(priv_key)),
    ))
}

pub(crate) fn generate_ec(curve: Curve) -> (AsymKey, AsymKey) {
    match curve {
        Curve::P256 => {
            let sk = p256::SecretKey::random(&mut OsRng);
            let pk = sk.public_key();
            (AsymKey::P256Public(pk), AsymKey::P256Private(sk))
        }
        Curve::P384 => {
            let sk = p384::SecretKey::random(&mut OsRng);
            let pk = sk.public_key();
            (AsymKey::P384Public(pk), AsymKey::P384Private(sk))
        }
    }
}

pub(crate) fn generate_ed25519() -> Result<(AsymKey, AsymKey), String> {
    let mut seed = [0u8; 32];
    let _ = getrandom::fill(&mut seed);
    let priv_key = AsymKey::Ed25519Private(seed);
    let pub_key = priv_key.to_public()?;
    Ok((pub_key, priv_key))
}

pub(crate) fn generate_x25519() -> Result<(AsymKey, AsymKey), String> {
    let mut bytes = [0u8; 32];
    let _ = getrandom::fill(&mut bytes);
    let priv_key = AsymKey::X25519Private(bytes);
    let pub_key = priv_key.to_public()?;
    Ok((pub_key, priv_key))
}

fn rsa_pkcs1_scheme(hash: HashAlg) -> Result<Pkcs1v15Sign, String> {
    Ok(match hash {
        HashAlg::Sha1 => Pkcs1v15Sign::new::<Sha1>(),
        HashAlg::Sha256 => Pkcs1v15Sign::new::<Sha256>(),
        HashAlg::Sha384 => Pkcs1v15Sign::new::<Sha384>(),
        HashAlg::Sha512 => Pkcs1v15Sign::new::<Sha512>(),
        _ => {
            return Err(format!(
                "unsupported RSA signature digest: {}",
                hash.web_name()
            ));
        }
    })
}

fn rsa_pss_sign(
    priv_key: &RsaPrivateKey,
    hash: HashAlg,
    digest: &[u8],
    salt_len: Option<usize>,
) -> Result<Vec<u8>, String> {
    let salt = salt_len.unwrap_or(digest.len());
    let res = match hash {
        HashAlg::Sha1 => {
            priv_key.sign_with_rng(&mut OsRng, Pss::new_with_salt::<Sha1>(salt), digest)
        }
        HashAlg::Sha256 => {
            priv_key.sign_with_rng(&mut OsRng, Pss::new_with_salt::<Sha256>(salt), digest)
        }
        HashAlg::Sha384 => {
            priv_key.sign_with_rng(&mut OsRng, Pss::new_with_salt::<Sha384>(salt), digest)
        }
        HashAlg::Sha512 => {
            priv_key.sign_with_rng(&mut OsRng, Pss::new_with_salt::<Sha512>(salt), digest)
        }
        _ => return Err(format!("unsupported RSA-PSS digest: {}", hash.web_name())),
    };
    res.map_err(|e| format!("RSA-PSS sign failed: {e}"))
}

fn rsa_pss_verify(
    pub_key: &rsa::RsaPublicKey,
    hash: HashAlg,
    digest: &[u8],
    sig: &[u8],
    salt_len: Option<usize>,
) -> Result<bool, String> {
    let ok = match (hash, salt_len) {
        (HashAlg::Sha1, Some(s)) => pub_key
            .verify(Pss::new_with_salt::<Sha1>(s), digest, sig)
            .is_ok(),
        (HashAlg::Sha256, Some(s)) => pub_key
            .verify(Pss::new_with_salt::<Sha256>(s), digest, sig)
            .is_ok(),
        (HashAlg::Sha384, Some(s)) => pub_key
            .verify(Pss::new_with_salt::<Sha384>(s), digest, sig)
            .is_ok(),
        (HashAlg::Sha512, Some(s)) => pub_key
            .verify(Pss::new_with_salt::<Sha512>(s), digest, sig)
            .is_ok(),
        (HashAlg::Sha1, None) => pub_key.verify(Pss::new::<Sha1>(), digest, sig).is_ok(),
        (HashAlg::Sha256, None) => pub_key.verify(Pss::new::<Sha256>(), digest, sig).is_ok(),
        (HashAlg::Sha384, None) => pub_key.verify(Pss::new::<Sha384>(), digest, sig).is_ok(),
        (HashAlg::Sha512, None) => pub_key.verify(Pss::new::<Sha512>(), digest, sig).is_ok(),
        _ => return Err(format!("unsupported RSA-PSS digest: {}", hash.web_name())),
    };
    Ok(ok)
}

pub(crate) fn sign_asymmetric(
    key: &AsymKey,
    hash: Option<HashAlg>,
    data: &[u8],
    rsa_padding: RsaSignPadding,
    ieee_p1363: bool,
) -> Result<Vec<u8>, String> {
    match key {
        AsymKey::Ed25519Private(seed) => {
            #[cfg(not(target_arch = "wasm32"))]
            {
                let kp = ring::signature::Ed25519KeyPair::from_seed_unchecked(seed)
                    .map_err(|_| "invalid Ed25519 private key".to_owned())?;
                Ok(kp.sign(data).as_ref().to_vec())
            }
            #[cfg(target_arch = "wasm32")]
            {
                let _ = seed;
                Err("Ed25519 is unavailable on wasm32".to_owned())
            }
        }
        AsymKey::P256Private(sk) => {
            let hash = hash.unwrap_or(HashAlg::Sha256);
            let digest = hash.digest(data);
            let signer = p256::ecdsa::SigningKey::from(sk);
            let sig: p256::ecdsa::Signature = signer
                .sign_prehash(&digest)
                .map_err(|e| format!("ECDSA P-256 sign failed: {e}"))?;
            Ok(if ieee_p1363 {
                sig.to_bytes().to_vec()
            } else {
                sig.to_der().as_bytes().to_vec()
            })
        }
        AsymKey::P384Private(sk) => {
            let hash = hash.unwrap_or(HashAlg::Sha384);
            let digest = hash.digest(data);
            let signer = p384::ecdsa::SigningKey::from(sk);
            let sig: p384::ecdsa::Signature = signer
                .sign_prehash(&digest)
                .map_err(|e| format!("ECDSA P-384 sign failed: {e}"))?;
            Ok(if ieee_p1363 {
                sig.to_bytes().to_vec()
            } else {
                sig.to_der().as_bytes().to_vec()
            })
        }
        AsymKey::RsaPrivate(sk) => {
            let hash = hash.ok_or("RSA signing requires a hash algorithm")?;
            let digest = hash.digest(data);
            match rsa_padding {
                RsaSignPadding::Pkcs1v15 => sk
                    .sign(rsa_pkcs1_scheme(hash)?, &digest)
                    .map_err(|e| format!("RSA sign failed: {e}")),
                RsaSignPadding::Pss { salt_len } => rsa_pss_sign(sk, hash, &digest, salt_len),
            }
        }
        _ => Err("key cannot be used for signing".to_owned()),
    }
}

pub(crate) fn verify_asymmetric(
    key: &AsymKey,
    hash: Option<HashAlg>,
    data: &[u8],
    signature: &[u8],
    rsa_padding: RsaSignPadding,
    ieee_p1363: bool,
) -> Result<bool, String> {
    let pub_key = key.to_public()?;
    match &pub_key {
        AsymKey::Ed25519Public(pk) => {
            #[cfg(not(target_arch = "wasm32"))]
            {
                let verifier = ring::signature::UnparsedPublicKey::new(
                    &ring::signature::ED25519,
                    pk.as_slice(),
                );
                Ok(verifier.verify(data, signature).is_ok())
            }
            #[cfg(target_arch = "wasm32")]
            {
                let _ = pk;
                Err("Ed25519 is unavailable on wasm32".to_owned())
            }
        }
        AsymKey::P256Public(pk) => {
            let hash = hash.unwrap_or(HashAlg::Sha256);
            let digest = hash.digest(data);
            let verifier = p256::ecdsa::VerifyingKey::from(pk);
            let sig = if ieee_p1363 {
                p256::ecdsa::Signature::from_slice(signature)
            } else {
                p256::ecdsa::Signature::from_der(signature)
            };
            Ok(sig.is_ok_and(|s| verifier.verify_prehash(&digest, &s).is_ok()))
        }
        AsymKey::P384Public(pk) => {
            let hash = hash.unwrap_or(HashAlg::Sha384);
            let digest = hash.digest(data);
            let verifier = p384::ecdsa::VerifyingKey::from(pk);
            let sig = if ieee_p1363 {
                p384::ecdsa::Signature::from_slice(signature)
            } else {
                p384::ecdsa::Signature::from_der(signature)
            };
            Ok(sig.is_ok_and(|s| verifier.verify_prehash(&digest, &s).is_ok()))
        }
        AsymKey::RsaPublic(pk) => {
            let hash = hash.ok_or("RSA verification requires a hash algorithm")?;
            let digest = hash.digest(data);
            match rsa_padding {
                RsaSignPadding::Pkcs1v15 => Ok(pk
                    .verify(rsa_pkcs1_scheme(hash)?, &digest, signature)
                    .is_ok()),
                RsaSignPadding::Pss { salt_len } => {
                    rsa_pss_verify(pk, hash, &digest, signature, salt_len)
                }
            }
        }
        _ => Err("key cannot be used for verification".to_owned()),
    }
}

fn oaep_scheme(hash: HashAlg, label: Option<&[u8]>) -> Result<Oaep, String> {
    let label_str = label
        .filter(|b| !b.is_empty())
        .map(|b| String::from_utf8_lossy(b).into_owned());
    Ok(match (hash, label_str) {
        (HashAlg::Sha1, None) => Oaep::new::<Sha1>(),
        (HashAlg::Sha256, None) => Oaep::new::<Sha256>(),
        (HashAlg::Sha384, None) => Oaep::new::<Sha384>(),
        (HashAlg::Sha512, None) => Oaep::new::<Sha512>(),
        (HashAlg::Sha1, Some(l)) => Oaep::new_with_label::<Sha1, _>(l),
        (HashAlg::Sha256, Some(l)) => Oaep::new_with_label::<Sha256, _>(l),
        (HashAlg::Sha384, Some(l)) => Oaep::new_with_label::<Sha384, _>(l),
        (HashAlg::Sha512, Some(l)) => Oaep::new_with_label::<Sha512, _>(l),
        _ => return Err(format!("unsupported RSA-OAEP hash: {}", hash.web_name())),
    })
}

pub(crate) fn rsa_encrypt(
    key: &AsymKey,
    data: &[u8],
    padding: RsaEncPadding,
    label: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    let pub_key = key.to_public()?;
    let AsymKey::RsaPublic(pk) = pub_key else {
        return Err("RSA encryption requires an RSA key".to_owned());
    };
    match padding {
        RsaEncPadding::Pkcs1v15 => pk
            .encrypt(&mut OsRng, Pkcs1v15Encrypt, data)
            .map_err(|e| format!("RSA encrypt failed: {e}")),
        RsaEncPadding::Oaep { hash } => pk
            .encrypt(&mut OsRng, oaep_scheme(hash, label)?, data)
            .map_err(|e| format!("RSA-OAEP encrypt failed: {e}")),
    }
}

pub(crate) fn rsa_decrypt(
    key: &AsymKey,
    data: &[u8],
    padding: RsaEncPadding,
    label: Option<&[u8]>,
) -> Result<Vec<u8>, String> {
    let AsymKey::RsaPrivate(sk) = key else {
        return Err("RSA decryption requires an RSA private key".to_owned());
    };
    match padding {
        RsaEncPadding::Pkcs1v15 => sk
            .decrypt(Pkcs1v15Encrypt, data)
            .map_err(|e| format!("RSA decrypt failed: {e}")),
        RsaEncPadding::Oaep { hash } => sk
            .decrypt(oaep_scheme(hash, label)?, data)
            .map_err(|e| format!("RSA-OAEP decrypt failed: {e}")),
    }
}

fn fixed_be(n: &BigUint, width: usize) -> Vec<u8> {
    let raw = n.to_bytes_be();
    if raw.len() >= width {
        return raw[raw.len() - width..].to_vec();
    }
    let mut out = vec![0u8; width - raw.len()];
    out.extend_from_slice(&raw);
    out
}

/// RSA private-key encryption (`RSA_private_encrypt`, PKCS#1 v1.5 type-1 block or raw).
#[cfg(feature = "node")]
pub(crate) fn rsa_private_encrypt(
    key: &AsymKey,
    data: &[u8],
    padding: RsaPrivEncPadding,
) -> Result<Vec<u8>, String> {
    let AsymKey::RsaPrivate(sk) = key else {
        return Err("RSA privateEncrypt requires an RSA private key".to_owned());
    };
    let k = sk.size();
    let em = match padding {
        RsaPrivEncPadding::Pkcs1v15 => {
            if data.len() + 11 > k {
                return Err("data too large for key size".to_owned());
            }
            let ps_len = k - data.len() - 3;
            let mut em = Vec::with_capacity(k);
            em.push(0x00);
            em.push(0x01);
            em.extend(std::iter::repeat_n(0xff, ps_len));
            em.push(0x00);
            em.extend_from_slice(data);
            em
        }
        RsaPrivEncPadding::NoPadding => {
            if data.len() != k {
                return Err("data length must match RSA modulus size for RSA_NO_PADDING".to_owned());
            }
            data.to_vec()
        }
    };
    let m = BigUint::from_bytes_be(&em);
    if &m >= sk.n() {
        return Err("data too large for RSA modulus".to_owned());
    }
    let c = m.modpow(sk.d(), sk.n());
    Ok(fixed_be(&c, k))
}

/// RSA public-key decryption (`RSA_public_decrypt`, PKCS#1 v1.5 type-1 block or raw).
#[cfg(feature = "node")]
pub(crate) fn rsa_public_decrypt(
    key: &AsymKey,
    data: &[u8],
    padding: RsaPrivEncPadding,
) -> Result<Vec<u8>, String> {
    let pub_key = key.to_public()?;
    let AsymKey::RsaPublic(pk) = pub_key else {
        return Err("RSA publicDecrypt requires an RSA key".to_owned());
    };
    let k = pk.size();
    if data.len() != k {
        return Err("ciphertext length must match RSA modulus size".to_owned());
    }
    let c = BigUint::from_bytes_be(data);
    if &c >= pk.n() {
        return Err("ciphertext too large for RSA modulus".to_owned());
    }
    let em = fixed_be(&c.modpow(pk.e(), pk.n()), k);
    match padding {
        RsaPrivEncPadding::NoPadding => Ok(em),
        RsaPrivEncPadding::Pkcs1v15 => {
            if em.len() < 11 || em[0] != 0x00 || em[1] != 0x01 {
                return Err("invalid PKCS#1 type-1 padding".to_owned());
            }
            let sep = em[2..]
                .iter()
                .position(|&b| b != 0xff)
                .ok_or("missing PKCS#1 padding separator")?;
            if sep < 8 || em[2 + sep] != 0x00 {
                return Err("invalid PKCS#1 padding".to_owned());
            }
            Ok(em[2 + sep + 1..].to_vec())
        }
    }
}

pub(crate) fn derive_shared_secret(
    private_key: &AsymKey,
    public_key: &AsymKey,
) -> Result<Vec<u8>, String> {
    let public_key = public_key.to_public()?;
    match (private_key, &public_key) {
        (AsymKey::X25519Private(sk), AsymKey::X25519Public(pk)) => {
            let secret = x25519_dalek::StaticSecret::from(*sk);
            let peer = x25519_dalek::PublicKey::from(*pk);
            Ok(secret.diffie_hellman(&peer).to_bytes().to_vec())
        }
        (AsymKey::P256Private(sk), AsymKey::P256Public(pk)) => {
            let shared = p256::ecdh::diffie_hellman(sk.to_nonzero_scalar(), pk.as_affine());
            Ok(shared.raw_secret_bytes().to_vec())
        }
        (AsymKey::P384Private(sk), AsymKey::P384Public(pk)) => {
            let shared = p384::ecdh::diffie_hellman(sk.to_nonzero_scalar(), pk.as_affine());
            Ok(shared.raw_secret_bytes().to_vec())
        }
        _ => Err("private and public keys must be matching ECDH or X25519 keys".to_owned()),
    }
}

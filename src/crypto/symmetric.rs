//! Symmetric cryptography primitives: randomness, digests, HMAC, PBKDF2, HKDF,
//! AES (ECB, CBC, CTR, GCM), and AES key wrap (RFC 3394).

use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit, generic_array::GenericArray};
use ghash::universal_hash::UniversalHash;
use sha2::digest::DynDigest;

// ─── Randomness and hex ─────────────────────────────────────────────────────────────────────

pub(crate) fn random_bytes(count: usize) -> Vec<u8> {
    let mut bytes = vec![0u8; count];
    let _ = getrandom::fill(&mut bytes);
    bytes
}

pub(super) fn random_uuid() -> String {
    let mut b = random_bytes(16);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex = crate::encoding::hex(&b);
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

pub(super) fn from_hex(text: &str) -> Vec<u8> {
    text.as_bytes()
        .chunks(2)
        .map_while(|pair| u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok())
        .collect()
}

// ─── Digests and HMAC ───────────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HashAlg {
    Md5,
    Sha1,
    Sha224,
    Sha256,
    Sha384,
    Sha512,
    Sha512_224,
    Sha512_256,
}

/// Runs `$body` with `$H` the RustCrypto type of the hash `$alg`.
macro_rules! with_hash {
    ($alg:expr, $H:ident => $body:expr) => {
        match $alg {
            HashAlg::Md5 => {
                type $H = md5::Md5;
                $body
            }
            HashAlg::Sha1 => {
                type $H = sha1::Sha1;
                $body
            }
            HashAlg::Sha224 => {
                type $H = sha2::Sha224;
                $body
            }
            HashAlg::Sha256 => {
                type $H = sha2::Sha256;
                $body
            }
            HashAlg::Sha384 => {
                type $H = sha2::Sha384;
                $body
            }
            HashAlg::Sha512 => {
                type $H = sha2::Sha512;
                $body
            }
            HashAlg::Sha512_224 => {
                type $H = sha2::Sha512_224;
                $body
            }
            HashAlg::Sha512_256 => {
                type $H = sha2::Sha512_256;
                $body
            }
        }
    };
}

impl HashAlg {
    /// A hash by any of the names Node and the web call it: `sha256`, `SHA-256`, `RSA-SHA256`,
    /// `sha-256`. Uses a zero-allocation ASCII fast path for standard lowercase/uppercase names.
    pub(super) fn named(name: &str) -> Option<HashAlg> {
        let b = name.as_bytes();
        if b.eq_ignore_ascii_case(b"sha256") || b.eq_ignore_ascii_case(b"sha-256") {
            return Some(HashAlg::Sha256);
        }
        if b.eq_ignore_ascii_case(b"sha512") || b.eq_ignore_ascii_case(b"sha-512") {
            return Some(HashAlg::Sha512);
        }
        if b.eq_ignore_ascii_case(b"sha1") || b.eq_ignore_ascii_case(b"sha-1") {
            return Some(HashAlg::Sha1);
        }
        if b.eq_ignore_ascii_case(b"md5") {
            return Some(HashAlg::Md5);
        }
        if b.eq_ignore_ascii_case(b"sha384") || b.eq_ignore_ascii_case(b"sha-384") {
            return Some(HashAlg::Sha384);
        }
        if b.eq_ignore_ascii_case(b"sha224") || b.eq_ignore_ascii_case(b"sha-224") {
            return Some(HashAlg::Sha224);
        }
        let lower = name.to_ascii_lowercase();
        let lower = lower.strip_prefix("rsa-").unwrap_or(&lower);
        Some(match lower.replace(['-', '_'], "").as_str() {
            "md5" => HashAlg::Md5,
            "sha1" => HashAlg::Sha1,
            "sha224" => HashAlg::Sha224,
            "sha256" => HashAlg::Sha256,
            "sha384" => HashAlg::Sha384,
            "sha512" => HashAlg::Sha512,
            "sha512/224" | "sha512224" => HashAlg::Sha512_224,
            "sha512/256" | "sha512256" => HashAlg::Sha512_256,
            _ => return None,
        })
    }

    /// The name the web gives it (`SHA-256`), for a key's `algorithm.hash.name`.
    pub(super) fn web_name(self) -> &'static str {
        match self {
            HashAlg::Md5 => "MD5",
            HashAlg::Sha1 => "SHA-1",
            HashAlg::Sha224 => "SHA-224",
            HashAlg::Sha256 => "SHA-256",
            HashAlg::Sha384 => "SHA-384",
            HashAlg::Sha512 => "SHA-512",
            HashAlg::Sha512_224 => "SHA-512/224",
            HashAlg::Sha512_256 => "SHA-512/256",
        }
    }

    pub(super) fn block_size(self) -> usize {
        match self {
            HashAlg::Md5 | HashAlg::Sha1 | HashAlg::Sha224 | HashAlg::Sha256 => 64,
            _ => 128,
        }
    }

    pub(super) fn hasher(self) -> Box<dyn DynDigest> {
        with_hash!(self, H => Box::new(H::default()))
    }

    pub(super) fn digest(self, data: &[u8]) -> Vec<u8> {
        use sha2::Digest;
        match self {
            HashAlg::Sha256 => sha2::Sha256::digest(data).to_vec(),
            HashAlg::Sha512 => sha2::Sha512::digest(data).to_vec(),
            HashAlg::Sha1 => sha1::Sha1::digest(data).to_vec(),
            HashAlg::Md5 => md5::Md5::digest(data).to_vec(),
            _ => {
                let mut hasher = self.hasher();
                hasher.update(data);
                hasher.finalize().into_vec()
            }
        }
    }
}

/// Fixed-capacity stack digest output (`<= 64` bytes for all supported hash algorithms).
pub(super) struct DigestBuf {
    pub(super) buf: [u8; 64],
    pub(super) len: usize,
}

impl DigestBuf {
    #[inline]
    pub(super) fn as_slice(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

/// Inline streaming hash avoiding `Box<dyn DynDigest>` allocation for common algorithms.
#[cfg(feature = "node")]
pub(super) enum Hasher {
    Sha256(sha2::Sha256),
    Sha512(sha2::Sha512),
    Sha1(sha1::Sha1),
    Md5(md5::Md5),
    Dyn(Box<dyn DynDigest>),
}

#[cfg(feature = "node")]
impl Hasher {
    #[inline]
    pub(super) fn new(alg: HashAlg) -> Self {
        use sha2::Digest;
        match alg {
            HashAlg::Sha256 => Self::Sha256(sha2::Sha256::new()),
            HashAlg::Sha512 => Self::Sha512(sha2::Sha512::new()),
            HashAlg::Sha1 => Self::Sha1(sha1::Sha1::new()),
            HashAlg::Md5 => Self::Md5(md5::Md5::new()),
            other => Self::Dyn(other.hasher()),
        }
    }

    #[inline]
    pub(super) fn update(&mut self, data: &[u8]) {
        match self {
            Self::Sha256(h) => sha2::Digest::update(h, data),
            Self::Sha512(h) => sha2::Digest::update(h, data),
            Self::Sha1(h) => sha2::Digest::update(h, data),
            Self::Md5(h) => sha2::Digest::update(h, data),
            Self::Dyn(h) => DynDigest::update(h.as_mut(), data),
        }
    }

    #[inline]
    pub(super) fn finish_stack(self) -> DigestBuf {
        use sha2::Digest;
        let mut buf = [0u8; 64];
        let len = match self {
            Self::Sha256(h) => {
                let d = h.finalize();
                buf[..32].copy_from_slice(&d);
                32
            }
            Self::Sha512(h) => {
                let d = h.finalize();
                buf[..64].copy_from_slice(&d);
                64
            }
            Self::Sha1(h) => {
                let d = h.finalize();
                buf[..20].copy_from_slice(&d);
                20
            }
            Self::Md5(h) => {
                let d = h.finalize();
                buf[..16].copy_from_slice(&d);
                16
            }
            Self::Dyn(h) => {
                let d = h.finalize();
                let n = d.len().min(64);
                buf[..n].copy_from_slice(&d[..n]);
                n
            }
        };
        DigestBuf { buf, len }
    }

    pub(super) fn copy(&self) -> Self {
        match self {
            Self::Sha256(h) => Self::Sha256(h.clone()),
            Self::Sha512(h) => Self::Sha512(h.clone()),
            Self::Sha1(h) => Self::Sha1(h.clone()),
            Self::Md5(h) => Self::Md5(h.clone()),
            Self::Dyn(h) => Self::Dyn(h.box_clone()),
        }
    }
}

/// HMAC over any of the hashes, with zero-allocation inline variants for common algorithms.
pub(super) enum Mac {
    Sha256(hmac::Hmac<sha2::Sha256>),
    Sha512(hmac::Hmac<sha2::Sha512>),
    Sha1(hmac::Hmac<sha1::Sha1>),
    Md5(hmac::Hmac<md5::Md5>),
    Dyn {
        inner: Box<dyn DynDigest>,
        outer: Box<dyn DynDigest>,
    },
}

impl Mac {
    #[inline]
    pub(super) fn new(alg: HashAlg, key: &[u8]) -> Mac {
        match alg {
            HashAlg::Sha256 => {
                if let Ok(m) = <hmac::Hmac<sha2::Sha256> as hmac::Mac>::new_from_slice(key) {
                    return Mac::Sha256(m);
                }
            }
            HashAlg::Sha512 => {
                if let Ok(m) = <hmac::Hmac<sha2::Sha512> as hmac::Mac>::new_from_slice(key) {
                    return Mac::Sha512(m);
                }
            }
            HashAlg::Sha1 => {
                if let Ok(m) = <hmac::Hmac<sha1::Sha1> as hmac::Mac>::new_from_slice(key) {
                    return Mac::Sha1(m);
                }
            }
            HashAlg::Md5 => {
                if let Ok(m) = <hmac::Hmac<md5::Md5> as hmac::Mac>::new_from_slice(key) {
                    return Mac::Md5(m);
                }
            }
            _ => {}
        }
        let block = alg.block_size();
        let mut key_buf = [0u8; 128];
        if key.len() > block {
            let d = alg.digest(key);
            key_buf[..d.len()].copy_from_slice(&d);
        } else {
            key_buf[..key.len()].copy_from_slice(key);
        }
        let mut ipad = [0u8; 128];
        let mut opad = [0u8; 128];
        for i in 0..block {
            ipad[i] = key_buf[i] ^ 0x36;
            opad[i] = key_buf[i] ^ 0x5c;
        }
        let mut inner = alg.hasher();
        let mut outer = alg.hasher();
        inner.update(&ipad[..block]);
        outer.update(&opad[..block]);
        Mac::Dyn { inner, outer }
    }

    #[inline]
    pub(super) fn update(&mut self, data: &[u8]) {
        match self {
            Mac::Sha256(m) => hmac::Mac::update(m, data),
            Mac::Sha512(m) => hmac::Mac::update(m, data),
            Mac::Sha1(m) => hmac::Mac::update(m, data),
            Mac::Md5(m) => hmac::Mac::update(m, data),
            Mac::Dyn { inner, .. } => DynDigest::update(inner.as_mut(), data),
        }
    }

    #[inline]
    pub(super) fn finish_stack(self) -> DigestBuf {
        use hmac::Mac as _;
        let mut buf = [0u8; 64];
        let len = match self {
            Mac::Sha256(m) => {
                let d = m.finalize().into_bytes();
                buf[..32].copy_from_slice(&d);
                32
            }
            Mac::Sha512(m) => {
                let d = m.finalize().into_bytes();
                buf[..64].copy_from_slice(&d);
                64
            }
            Mac::Sha1(m) => {
                let d = m.finalize().into_bytes();
                buf[..20].copy_from_slice(&d);
                20
            }
            Mac::Md5(m) => {
                let d = m.finalize().into_bytes();
                buf[..16].copy_from_slice(&d);
                16
            }
            Mac::Dyn { inner, mut outer } => {
                outer.update(&inner.finalize());
                let d = outer.finalize();
                let n = d.len().min(64);
                buf[..n].copy_from_slice(&d[..n]);
                n
            }
        };
        DigestBuf { buf, len }
    }

    pub(super) fn finish(self) -> Vec<u8> {
        self.finish_stack().as_slice().to_vec()
    }

    pub(super) fn copy(&self) -> Mac {
        match self {
            Mac::Sha256(m) => Mac::Sha256(m.clone()),
            Mac::Sha512(m) => Mac::Sha512(m.clone()),
            Mac::Sha1(m) => Mac::Sha1(m.clone()),
            Mac::Md5(m) => Mac::Md5(m.clone()),
            Mac::Dyn { inner, outer } => Mac::Dyn {
                inner: inner.box_clone(),
                outer: outer.box_clone(),
            },
        }
    }

    pub(super) fn once(alg: HashAlg, key: &[u8], data: &[u8]) -> Vec<u8> {
        let mut mac = Mac::new(alg, key);
        mac.update(data);
        mac.finish()
    }
}

pub(super) fn pbkdf2(
    alg: HashAlg,
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    length: usize,
) -> Vec<u8> {
    let mut out = vec![0u8; length];
    with_hash!(alg, H => pbkdf2::pbkdf2_hmac::<H>(password, salt, iterations, &mut out));
    out
}

pub(super) fn hkdf(
    alg: HashAlg,
    key: &[u8],
    salt: &[u8],
    info: &[u8],
    length: usize,
) -> Option<Vec<u8>> {
    let mut out = vec![0u8; length];
    let ok =
        with_hash!(alg, H => hkdf::Hkdf::<H>::new(Some(salt), key).expand(info, &mut out).is_ok());
    ok.then_some(out)
}

/// Whether two byte strings are the same, taking as long whichever byte differs.
pub(super) fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// ─── AES and its modes ──────────────────────────────────────────────────────────────────────

/// The AES block cipher at whichever of its three key sizes the key is.
#[derive(Clone)]
pub(super) enum Aes {
    A128(aes::Aes128),
    A192(aes::Aes192),
    A256(aes::Aes256),
}

pub(super) type Block = [u8; 16];

impl Aes {
    pub(super) fn new(key: &[u8]) -> Option<Aes> {
        Some(match key.len() {
            16 => Aes::A128(aes::Aes128::new(GenericArray::from_slice(key))),
            24 => Aes::A192(aes::Aes192::new(GenericArray::from_slice(key))),
            32 => Aes::A256(aes::Aes256::new(GenericArray::from_slice(key))),
            _ => return None,
        })
    }

    pub(super) fn encrypt(&self, block: &mut Block) {
        let block = GenericArray::from_mut_slice(block);
        match self {
            Aes::A128(c) => c.encrypt_block(block),
            Aes::A192(c) => c.encrypt_block(block),
            Aes::A256(c) => c.encrypt_block(block),
        }
    }

    pub(super) fn decrypt(&self, block: &mut Block) {
        let block = GenericArray::from_mut_slice(block);
        match self {
            Aes::A128(c) => c.decrypt_block(block),
            Aes::A192(c) => c.decrypt_block(block),
            Aes::A256(c) => c.decrypt_block(block),
        }
    }
}

/// Adds one to the rightmost `bits` bits of a counter block, wrapping within them — AES-CTR's
/// `length`, and GCM's 32.
fn increment(counter: &mut Block, bits: u32) {
    let mut carry = true;
    let mut left = bits;
    for byte in counter.iter_mut().rev() {
        if !carry || left == 0 {
            break;
        }
        let width = left.min(8);
        let mask: u16 = (1u16 << width) - 1;
        let low = u16::from(*byte) & mask;
        let next = low + 1;
        *byte = (*byte & !(mask as u8)) | ((next & mask) as u8);
        carry = next > mask;
        left -= width;
    }
}

/// A keystream from a counter: CTR mode, and the encryption half of GCM.
#[derive(Clone)]
pub(super) struct Ctr {
    aes: Aes,
    counter: Block,
    bits: u32,
    stream: Block,
    used: usize,
    /// Whether the counter is incremented before its first block (GCM) or after (CTR).
    pre_increment: bool,
}

impl Ctr {
    pub(super) fn new(aes: Aes, counter: Block, bits: u32, pre_increment: bool) -> Ctr {
        Ctr {
            aes,
            counter,
            bits,
            stream: [0; 16],
            used: 16,
            pre_increment,
        }
    }

    pub(super) fn apply(&mut self, data: &mut [u8]) {
        for byte in data {
            if self.used == 16 {
                if self.pre_increment {
                    increment(&mut self.counter, self.bits);
                }
                self.stream = self.counter;
                self.aes.encrypt(&mut self.stream);
                if !self.pre_increment {
                    increment(&mut self.counter, self.bits);
                }
                self.used = 0;
            }
            *byte ^= self.stream[self.used];
            self.used += 1;
        }
    }
}

/// GCM: CTR from the IV's counter block, and GHASH over the additional data and the ciphertext,
/// fed a piece at a time.
pub(super) struct Gcm {
    aes: Aes,
    ctr: Ctr,
    j0: Block,
    ghash: ghash::GHash,
    pub(super) aad: Vec<u8>,
    aad_done: bool,
    aad_len: u64,
    text_len: u64,
    pending: Vec<u8>,
    encrypt: bool,
}

impl Gcm {
    pub(super) fn new(aes: Aes, iv: &[u8], encrypt: bool) -> Gcm {
        let mut h = [0u8; 16];
        aes.encrypt(&mut h);
        let ghash_key = GenericArray::from(h);
        let j0: Block = if iv.len() == 12 {
            let mut j0 = [0u8; 16];
            j0[..12].copy_from_slice(iv);
            j0[15] = 1;
            j0
        } else {
            let mut g = <ghash::GHash as KeyInit>::new(&ghash_key);
            g.update_padded(iv);
            let mut lengths = [0u8; 16];
            lengths[8..].copy_from_slice(&((iv.len() as u64) * 8).to_be_bytes());
            g.update(&[GenericArray::from(lengths)]);
            g.finalize().into()
        };
        Gcm {
            ctr: Ctr::new(aes.clone(), j0, 32, true),
            aes,
            j0,
            ghash: <ghash::GHash as KeyInit>::new(&ghash_key),
            aad: Vec::new(),
            aad_done: false,
            aad_len: 0,
            text_len: 0,
            pending: Vec::new(),
            encrypt,
        }
    }

    fn end_aad(&mut self) {
        if !self.aad_done {
            self.ghash.update_padded(&self.aad);
            self.aad_len = self.aad.len() as u64;
            self.aad_done = true;
        }
    }

    fn hash_text(&mut self, text: &[u8]) {
        self.pending.extend_from_slice(text);
        let whole = self.pending.len() / 16 * 16;
        if whole > 0 {
            let blocks: Vec<_> = self.pending[..whole]
                .chunks_exact(16)
                .map(GenericArray::clone_from_slice)
                .collect();
            self.ghash.update(&blocks);
            self.pending.drain(..whole);
        }
    }

    pub(super) fn update(&mut self, data: &[u8]) -> Vec<u8> {
        self.end_aad();
        let mut out = data.to_vec();
        if !self.encrypt {
            self.hash_text(data);
        }
        self.ctr.apply(&mut out);
        if self.encrypt {
            let copy = out.clone();
            self.hash_text(&copy);
        }
        self.text_len += data.len() as u64;
        out
    }

    /// The full sixteen-byte tag; a shorter one is its first bytes.
    pub(super) fn tag(mut self) -> Block {
        self.end_aad();
        let pending = std::mem::take(&mut self.pending);
        self.ghash.update_padded(&pending);
        let mut lengths = [0u8; 16];
        lengths[..8].copy_from_slice(&(self.aad_len * 8).to_be_bytes());
        lengths[8..].copy_from_slice(&(self.text_len * 8).to_be_bytes());
        self.ghash.update(&[GenericArray::from(lengths)]);
        let s: Block = self.ghash.finalize().into();
        let mut e = self.j0;
        self.aes.encrypt(&mut e);
        let mut tag = [0u8; 16];
        for i in 0..16 {
            tag[i] = s[i] ^ e[i];
        }
        tag
    }
}

/// AES-GCM all at once: the ciphertext with the tag after it, as the web answers it.
pub(super) fn gcm_seal(
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    data: &[u8],
    tag_len: usize,
) -> Option<Vec<u8>> {
    let mut gcm = Gcm::new(Aes::new(key)?, iv, true);
    gcm.aad = aad.to_vec();
    let mut out = gcm.update(data);
    out.extend_from_slice(&gcm.tag()[..tag_len]);
    Some(out)
}

/// The other way: `None` when the tag is not the data's.
pub(super) fn gcm_open(
    key: &[u8],
    iv: &[u8],
    aad: &[u8],
    sealed: &[u8],
    tag_len: usize,
) -> Option<Vec<u8>> {
    if sealed.len() < tag_len {
        return None;
    }
    let (data, tag) = sealed.split_at(sealed.len() - tag_len);
    let mut gcm = Gcm::new(Aes::new(key)?, iv, false);
    gcm.aad = aad.to_vec();
    let out = gcm.update(data);
    same_bytes(&gcm.tag()[..tag_len], tag).then_some(out)
}

pub(super) fn pad(data: &mut Vec<u8>) {
    let fill = 16 - data.len() % 16;
    data.extend(std::iter::repeat_n(fill as u8, fill));
}

pub(super) fn unpad(mut data: Vec<u8>) -> Option<Vec<u8>> {
    let fill = *data.last()? as usize;
    if fill == 0
        || fill > 16
        || fill > data.len()
        || !data[data.len() - fill..]
            .iter()
            .all(|b| *b as usize == fill)
    {
        return None;
    }
    data.truncate(data.len() - fill);
    Some(data)
}

/// CBC (or, with no IV, ECB) over whole blocks.
pub(super) fn cbc_blocks(aes: &Aes, iv: Option<&mut Block>, data: &[u8], encrypt: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut chain = iv;
    for chunk in data.chunks_exact(16) {
        let mut block: Block = chunk.try_into().expect("a whole block");
        if encrypt {
            if let Some(prev) = chain.as_deref() {
                for i in 0..16 {
                    block[i] ^= prev[i];
                }
            }
            aes.encrypt(&mut block);
            if let Some(prev) = chain.as_deref_mut() {
                *prev = block;
            }
        } else {
            let cipher = block;
            aes.decrypt(&mut block);
            if let Some(prev) = chain.as_deref_mut() {
                for i in 0..16 {
                    block[i] ^= prev[i];
                }
                *prev = cipher;
            }
        }
        out.extend_from_slice(&block);
    }
    out
}

/// AES key wrap (RFC 3394), which `wrapKey` with `AES-KW` uses.
pub(super) fn key_wrap(kek: &[u8], plain: &[u8]) -> Option<Vec<u8>> {
    let aes = Aes::new(kek)?;
    if !plain.len().is_multiple_of(8) || plain.len() < 16 {
        return None;
    }
    let n = plain.len() / 8;
    let mut a = [0xa6u8; 8];
    let mut r: Vec<[u8; 8]> = plain
        .chunks_exact(8)
        .map(|c| c.try_into().expect("eight bytes"))
        .collect();
    for j in 0..6 {
        for (i, half) in r.iter_mut().enumerate() {
            let mut b = [0u8; 16];
            b[..8].copy_from_slice(&a);
            b[8..].copy_from_slice(half);
            aes.encrypt(&mut b);
            let t = (n * j + i + 1) as u64;
            a.copy_from_slice(&b[..8]);
            for (x, y) in a.iter_mut().zip(t.to_be_bytes()) {
                *x ^= y;
            }
            half.copy_from_slice(&b[8..]);
        }
    }
    let mut out = a.to_vec();
    for block in r {
        out.extend_from_slice(&block);
    }
    Some(out)
}

pub(super) fn key_unwrap(kek: &[u8], wrapped: &[u8]) -> Option<Vec<u8>> {
    let aes = Aes::new(kek)?;
    if !wrapped.len().is_multiple_of(8) || wrapped.len() < 24 {
        return None;
    }
    let n = wrapped.len() / 8 - 1;
    let mut a: [u8; 8] = wrapped[..8].try_into().ok()?;
    let mut r: Vec<[u8; 8]> = wrapped[8..]
        .chunks_exact(8)
        .map(|c| c.try_into().expect("eight bytes"))
        .collect();
    for j in (0..6).rev() {
        for i in (0..n).rev() {
            let t = (n * j + i + 1) as u64;
            for (x, y) in a.iter_mut().zip(t.to_be_bytes()) {
                *x ^= y;
            }
            let mut b = [0u8; 16];
            b[..8].copy_from_slice(&a);
            b[8..].copy_from_slice(&r[i]);
            aes.decrypt(&mut b);
            a.copy_from_slice(&b[..8]);
            r[i].copy_from_slice(&b[8..]);
        }
    }
    if a != [0xa6; 8] {
        return None;
    }
    Some(r.concat())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_wrap_within_their_bits() {
        let mut c = [0u8; 16];
        c[15] = 0xff;
        increment(&mut c, 8);
        assert_eq!((c[14], c[15]), (0, 0));
        c[15] = 0xff;
        increment(&mut c, 16);
        assert_eq!((c[14], c[15]), (1, 0));
        let mut c = [0xffu8; 16];
        increment(&mut c, 128);
        assert_eq!(c, [0; 16]);
    }

    #[test]
    fn key_wrap_matches_rfc_3394() {
        let kek = from_hex("000102030405060708090a0b0c0d0e0f");
        let key = from_hex("00112233445566778899aabbccddeeff");
        let wrapped = key_wrap(&kek, &key).unwrap();
        assert_eq!(
            crate::encoding::hex(&wrapped),
            "1fa68b0a8112b447aef34bd8fb5a7b829d3e862371d2cfe5"
        );
        assert_eq!(key_unwrap(&kek, &wrapped).unwrap(), key);
    }

    #[test]
    fn gcm_matches_the_specs_vectors() {
        // Test case 4 of the GCM specification (McGrew & Viega), AES-128.
        let key = from_hex("feffe9928665731c6d6a8f9467308308");
        let iv = from_hex("cafebabefacedbaddecaf888");
        let plain = from_hex(
            "d9313225f88406e5a55909c5aff5269a86a7a9531534f7da2e4c303d8a318a721c3c0c95956809532fcf0e2449a6b525b16aedf5aa0de657ba637b39",
        );
        let aad = from_hex("feedfacedeadbeeffeedfacedeadbeefabaddad2");
        let sealed = gcm_seal(&key, &iv, &aad, &plain, 16).unwrap();
        assert_eq!(
            crate::encoding::hex(&sealed),
            "42831ec2217774244b7221b784d0d49ce3aa212f2c02a4e035c17e2329aca12e21d514b25466931c7d8f6a5aac84aa051ba30b396a0aac973d58e0915bc94fbc3221a5db94fae95ae7121a47"
        );
        assert_eq!(gcm_open(&key, &iv, &aad, &sealed, 16).unwrap(), plain);
        // Test case 6: a 60-byte IV, hashed to its counter block.
        let iv = from_hex(
            "9313225df88406e555909c5aff5269aa6a7a9538534f7da1e4c303d2a318a728c3c0c95156809539fcf0e2429a6b525416aedbf5a0de6a57a637b39b",
        );
        let sealed = gcm_seal(&key, &iv, &aad, &plain, 16).unwrap();
        assert_eq!(
            crate::encoding::hex(&sealed[sealed.len() - 16..]),
            "619cc5aefffe0bfa462af43c1699d050"
        );
    }
}

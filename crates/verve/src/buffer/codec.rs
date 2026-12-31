//! Buffer string encodings (`utf8`, `ucs2`, `latin1`, `ascii`, `hex`, `base64`, `base64url`).

use boa_engine::{
    Context, JsNativeError, JsResult, JsString, JsValue,
    object::builtins::AlignedVec,
    string::{JsStr, JsStrVariant},
};

use crate::encoding::{base64_encode_into, base64_encoded_len, hex_encode_into};
use crate::native::text_of;

use super::coded;

/// Fast ASCII case-insensitive encoding lookup with zero heap allocation.
#[inline]
fn encoding_name_bytes(bytes: &[u8]) -> Option<&'static str> {
    if bytes.eq_ignore_ascii_case(b"utf8") || bytes.eq_ignore_ascii_case(b"utf-8") {
        Some("utf8")
    } else if bytes.eq_ignore_ascii_case(b"base64") {
        Some("base64")
    } else if bytes.eq_ignore_ascii_case(b"hex") {
        Some("hex")
    } else if bytes.eq_ignore_ascii_case(b"latin1") || bytes.eq_ignore_ascii_case(b"binary") {
        Some("latin1")
    } else if bytes.eq_ignore_ascii_case(b"ascii") {
        Some("ascii")
    } else if bytes.eq_ignore_ascii_case(b"base64url") {
        Some("base64url")
    } else if bytes.eq_ignore_ascii_case(b"ucs2")
        || bytes.eq_ignore_ascii_case(b"ucs-2")
        || bytes.eq_ignore_ascii_case(b"utf16le")
        || bytes.eq_ignore_ascii_case(b"utf-16le")
    {
        Some("ucs2")
    } else {
        None
    }
}

/// An encoding's one name: `utf8`, `ucs2`, `latin1`, `ascii`, `hex`, `base64`, `base64url`.
pub(crate) fn encoding_name(name: &str) -> Option<&'static str> {
    encoding_name_bytes(name.as_bytes())
}

/// The encoding an argument names: `utf8` when it is left out.
pub(super) fn encoding_arg(value: &JsValue, context: &mut Context) -> JsResult<&'static str> {
    if value.is_null_or_undefined() {
        return Ok("utf8");
    }
    if let Some(s) = value.as_string()
        && let JsStrVariant::Latin1(bytes) = s.as_str().variant()
        && let Some(enc) = encoding_name_bytes(bytes)
    {
        return Ok(enc);
    }
    let name = text_of(value, context)?;
    encoding_name(&name).ok_or_else(|| {
        coded(
            JsNativeError::typ(),
            format!("Unknown encoding: {name}"),
            "ERR_UNKNOWN_ENCODING",
            context,
        )
    })
}

/// Lookup table for lenient Base64 decoding (`0..=63` valid, `254` for `=`, `255` skip).
const B64_DEC_LUT: [u8; 256] = {
    let mut t = [255u8; 256];
    let mut i = 0u8;
    while i < 26 {
        t[(b'A' + i) as usize] = i;
        t[(b'a' + i) as usize] = i + 26;
        i += 1;
    }
    let mut d = 0u8;
    while d < 10 {
        t[(b'0' + d) as usize] = d + 52;
        d += 1;
    }
    t[b'+' as usize] = 62;
    t[b'-' as usize] = 62;
    t[b'/' as usize] = 63;
    t[b'_' as usize] = 63;
    t[b'=' as usize] = 254;
    t
};

/// Lookup table for hex decoding (`0..=15` valid, `255` invalid).
const HEX_DEC_LUT: [u8; 256] = {
    let mut t = [255u8; 256];
    let mut d = 0u8;
    while d < 10 {
        t[(b'0' + d) as usize] = d;
        d += 1;
    }
    let mut h = 0u8;
    while h < 6 {
        t[(b'a' + h) as usize] = h + 10;
        t[(b'A' + h) as usize] = h + 10;
        h += 1;
    }
    t
};

/// Base64 as Node reads it (Latin-1 fast path): either alphabet, padding or none, anything else
/// skipped. Uses AVX2/SSSE3 vectorization on x86_64 and decodes directly into a pooled [`AlignedVec`].
fn decode_base64_latin1_to_aligned(bytes: &[u8]) -> AlignedVec<u8> {
    let reserve = bytes.len() * 3 / 4 + 8;
    let mut out = boa_engine::object::builtins::alloc_pooled_aligned_vec(reserve);
    let len = bytes.len();
    let mut i = 0usize;
    #[cfg(target_arch = "x86_64")]
    {
        let has_avx2 = len >= 32 && std::arch::is_x86_feature_detected!("avx2");
        let has_ssse3 = len >= 24 && std::arch::is_x86_feature_detected!("ssse3");
        if has_avx2 || has_ssse3 {
            let mut written = 0usize;
            // SAFETY: `out.capacity() >= reserve` and `MaybeUninit<u8>` allows uninitialized bytes.
            let spare = unsafe {
                std::slice::from_raw_parts_mut(
                    out.as_mut_ptr().cast::<std::mem::MaybeUninit<u8>>(),
                    out.capacity(),
                )
            };
            if has_avx2 {
                // SAFETY: `avx2` feature verified above; `spare` has at least `reserve` bytes and
                // `base64_decode_avx2` only writes to `dst` without reading uninitialized memory.
                let (c, w) = unsafe { crate::encoding::base64_decode_avx2(bytes, spare) };
                i = c;
                written = w;
            }
            if has_ssse3 && len - i >= 16 {
                // SAFETY: `ssse3` feature verified above; `&mut spare[written..]` has slack.
                let (c, w) = unsafe {
                    crate::encoding::base64_decode_ssse3(&bytes[i..], &mut spare[written..])
                };
                i += c;
                written += w;
            }
            // SAFETY: `base64_decode_{avx2,ssse3}` initialized `out[..written]`.
            unsafe { out.set_len(written) };
        }
    }
    let mut buffer = 0u32;
    let mut bits = 0u32;
    while i < len {
        if bits == 0 {
            while i + 4 <= len {
                let v0 = B64_DEC_LUT[bytes[i] as usize];
                let v1 = B64_DEC_LUT[bytes[i + 1] as usize];
                let v2 = B64_DEC_LUT[bytes[i + 2] as usize];
                let v3 = B64_DEC_LUT[bytes[i + 3] as usize];
                if (v0 | v1 | v2 | v3) < 64 {
                    let n = (u32::from(v0) << 18)
                        | (u32::from(v1) << 12)
                        | (u32::from(v2) << 6)
                        | u32::from(v3);
                    out.extend_from_slice(&[(n >> 16) as u8, (n >> 8) as u8, n as u8]);
                    i += 4;
                } else {
                    break;
                }
            }
            if i >= len {
                break;
            }
        }
        let v = B64_DEC_LUT[bytes[i] as usize];
        i += 1;
        if v == 254 {
            break;
        }
        if v == 255 {
            continue;
        }
        buffer = (buffer << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    out
}

fn decode_base64_utf16_to_aligned(units: &[u16]) -> AlignedVec<u8> {
    let mut out = AlignedVec::<u8>::with_capacity(0, units.len() * 3 / 4);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for &unit in units {
        if unit > 0x7f {
            continue;
        }
        let v = B64_DEC_LUT[unit as usize];
        if v == 254 {
            break;
        }
        if v == 255 {
            continue;
        }
        buffer = (buffer << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    out
}

fn decode_hex_latin1_to_aligned(bytes: &[u8]) -> AlignedVec<u8> {
    let mut out = AlignedVec::<u8>::with_capacity(0, bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = HEX_DEC_LUT[pair[0] as usize];
        let lo = HEX_DEC_LUT[pair[1] as usize];
        if (hi | lo) >= 16 {
            break;
        }
        out.push((hi << 4) | lo);
    }
    out
}

fn decode_hex_utf16_to_aligned(units: &[u16]) -> AlignedVec<u8> {
    let mut out = AlignedVec::<u8>::with_capacity(0, units.len() / 2);
    for pair in units.as_chunks::<2>().0 {
        if (pair[0] | pair[1]) > 0x7f {
            break;
        }
        let hi = HEX_DEC_LUT[pair[0] as usize];
        let lo = HEX_DEC_LUT[pair[1] as usize];
        if (hi | lo) >= 16 {
            break;
        }
        out.push((hi << 4) | lo);
    }
    out
}

/// Encodes `text` directly into an [`AlignedVec`] using `encoding` with zero intermediate copies
/// on the common ASCII/Latin-1/UTF-16/Base64/Hex paths.
pub(super) fn string_to_aligned(text: &JsString, encoding: &str) -> AlignedVec<u8> {
    match encoding {
        "ucs2" => {
            let mut out = AlignedVec::<u8>::with_capacity(0, text.len() * 2);
            match text.as_str().variant() {
                JsStrVariant::Latin1(bytes) => {
                    for &b in bytes {
                        out.extend_from_slice(&[b, 0]);
                    }
                }
                JsStrVariant::Utf16(units) => {
                    for &u in units {
                        out.extend_from_slice(&u.to_le_bytes());
                    }
                }
            }
            out
        }
        "latin1" | "ascii" => match text.as_str().variant() {
            JsStrVariant::Latin1(bytes) => AlignedVec::from_slice(0, bytes),
            JsStrVariant::Utf16(units) => {
                let mut out = AlignedVec::<u8>::with_capacity(0, units.len());
                for &u in units {
                    out.push(u as u8);
                }
                out
            }
        },
        "hex" => match text.as_str().variant() {
            JsStrVariant::Latin1(bytes) => decode_hex_latin1_to_aligned(bytes),
            JsStrVariant::Utf16(units) => decode_hex_utf16_to_aligned(units),
        },
        "base64" | "base64url" => match text.as_str().variant() {
            JsStrVariant::Latin1(bytes) => decode_base64_latin1_to_aligned(bytes),
            JsStrVariant::Utf16(units) => decode_base64_utf16_to_aligned(units),
        },
        _ => match text.as_str().variant() {
            JsStrVariant::Latin1(latin1) => {
                if latin1.is_ascii() {
                    AlignedVec::from_slice(0, latin1)
                } else {
                    let mut out = AlignedVec::<u8>::with_capacity(0, latin1.len() * 2);
                    out.resize(latin1.len() * 2, 0);
                    let (_, written) = crate::encoding::encode_latin1_into(latin1, &mut out);
                    out.truncate(written);
                    out
                }
            }
            JsStrVariant::Utf16(units) => {
                let mut out = AlignedVec::<u8>::with_capacity(0, units.len() * 3);
                out.resize(units.len() * 3, 0);
                let (_, written) = crate::encoding::encode_utf16_into(units, &mut out);
                out.truncate(written);
                out
            }
        },
    }
}

/// What a string is in `encoding`. UTF-8 writes a lone surrogate as U+FFFD, as Node does;
/// `latin1` and `ascii` keep each UTF-16 unit's low byte.
pub(crate) fn string_bytes(text: &JsString, encoding: &str) -> Vec<u8> {
    string_to_aligned(text, encoding).to_vec()
}

/// The bytes read as text in `encoding`.
pub(crate) fn bytes_string(data: &[u8], encoding: &str) -> JsString {
    match encoding {
        "ucs2" => {
            let units: Vec<u16> = data
                .as_chunks::<2>()
                .0
                .iter()
                .copied()
                .map(u16::from_le_bytes)
                .collect();
            JsString::from(units.as_slice())
        }
        "latin1" => JsString::from(JsStr::latin1(data)),
        "ascii" => {
            if data.is_ascii() {
                JsString::from(JsStr::latin1(data))
            } else {
                let masked: Vec<u8> = data.iter().map(|b| b & 0x7f).collect();
                JsString::from(JsStr::latin1(&masked))
            }
        }
        "hex" => {
            // SAFETY: `hex_encode_into` initializes all `data.len() * 2` bytes of `dst`.
            unsafe {
                JsString::from_latin1_uninit_with(data.len() * 2, |dst| hex_encode_into(data, dst))
            }
        }
        "base64" => {
            let out_len = base64_encoded_len(data.len(), false);
            // SAFETY: `base64_encode_into` initializes all `out_len` bytes of `dst`.
            unsafe {
                JsString::from_latin1_uninit_with(out_len, |dst| {
                    base64_encode_into(data, dst, false);
                })
            }
        }
        "base64url" => {
            let out_len = base64_encoded_len(data.len(), true);
            // SAFETY: `base64_encode_into` initializes all `out_len` bytes of `dst`.
            unsafe {
                JsString::from_latin1_uninit_with(out_len, |dst| {
                    base64_encode_into(data, dst, true);
                })
            }
        }
        _ => {
            if data.is_ascii() {
                JsString::from(JsStr::latin1(data))
            } else {
                JsString::from(String::from_utf8_lossy(data).as_ref())
            }
        }
    }
}

pub(super) fn js_string_arg(value: &JsValue, context: &mut Context) -> JsResult<JsString> {
    value.to_string(context)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoding::base64_bytes;

    #[test]
    fn hex_and_base64_read_as_node_reads_them() {
        let units = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        assert_eq!(decode_hex_latin1_to_aligned(b"abc").as_slice(), [0xab]);
        assert_eq!(decode_hex_latin1_to_aligned(b"abzz12").as_slice(), [0xab]);
        assert_eq!(
            decode_base64_latin1_to_aligned(b"aGVs bG8=\n").as_slice(),
            b"hello"
        );
        assert_eq!(
            decode_base64_latin1_to_aligned(b"aGVsbG8").as_slice(),
            b"hello"
        );
        assert_eq!(
            decode_base64_latin1_to_aligned(b"-_8").as_slice(),
            [0xfb, 0xff]
        );
        assert_eq!(
            decode_hex_utf16_to_aligned(&units("abc")).as_slice(),
            [0xab]
        );
        assert_eq!(
            decode_hex_utf16_to_aligned(&units("abzz12")).as_slice(),
            [0xab]
        );
        assert_eq!(
            decode_base64_utf16_to_aligned(&units("aGVs bG8=\n")).as_slice(),
            b"hello"
        );
        assert_eq!(
            decode_base64_utf16_to_aligned(&units("aGVsbG8")).as_slice(),
            b"hello"
        );
        assert_eq!(
            decode_base64_utf16_to_aligned(&units("-_8")).as_slice(),
            [0xfb, 0xff]
        );
        // Exercise SSSE3 vectorized encode/decode paths across all 256 byte values and lengths.
        for len in [
            0usize, 1, 2, 3, 12, 15, 16, 17, 23, 24, 25, 31, 32, 33, 48, 63, 64, 65, 257,
        ] {
            let raw: Vec<u8> = (0..len).map(|i| ((i * 73 + 19) & 0xff) as u8).collect();
            let b64_std = base64_bytes(&raw, false);
            assert_eq!(
                decode_base64_latin1_to_aligned(&b64_std).as_slice(),
                raw.as_slice()
            );
            let b64_url = base64_bytes(&raw, true);
            assert_eq!(
                decode_base64_latin1_to_aligned(&b64_url).as_slice(),
                raw.as_slice()
            );
            let hex = crate::encoding::hex_bytes(&raw);
            assert_eq!(
                decode_hex_latin1_to_aligned(&hex).as_slice(),
                raw.as_slice()
            );
        }
        // Embedded whitespace + mixed standard/url symbols inside >24B SIMD stream.
        let mixed = b"YWJjZGVmZ2hpamtsbW5vcHFyc3R1dnd4\n-_8=";
        let mut expected = b"abcdefghijklmnopqrstuvwx".to_vec();
        expected.extend_from_slice(&[0xfb, 0xff]);
        assert_eq!(
            decode_base64_latin1_to_aligned(mixed).as_slice(),
            expected.as_slice()
        );
    }
}

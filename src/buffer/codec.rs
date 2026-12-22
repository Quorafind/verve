//! Buffer string encodings (`utf8`, `ucs2`, `latin1`, `ascii`, `hex`, `base64`, `base64url`).

use boa_engine::{
    Context, JsNativeError, JsResult, JsString, JsValue,
    object::builtins::AlignedVec,
    string::{JsStr, JsStrVariant},
};

use crate::encoding::base64_bytes;
use crate::native::text_of;

use super::coded;

/// An encoding's one name: `utf8`, `ucs2`, `latin1`, `ascii`, `hex`, `base64`, `base64url`.
pub(crate) fn encoding_name(name: &str) -> Option<&'static str> {
    Some(match name.to_ascii_lowercase().as_str() {
        "utf8" | "utf-8" => "utf8",
        "ucs2" | "ucs-2" | "utf16le" | "utf-16le" => "ucs2",
        "latin1" | "binary" => "latin1",
        "ascii" => "ascii",
        "hex" => "hex",
        "base64" => "base64",
        "base64url" => "base64url",
        _ => return None,
    })
}

/// The encoding an argument names: `utf8` when it is left out.
pub(super) fn encoding_arg(value: &JsValue, context: &mut Context) -> JsResult<&'static str> {
    if value.is_null_or_undefined() {
        return Ok("utf8");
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
/// skipped. Uses SSSE3 vectorization on x86_64 and decodes directly into an [`AlignedVec`].
fn decode_base64_latin1_to_aligned(bytes: &[u8]) -> AlignedVec<u8> {
    let max_out = bytes.len() * 3 / 4 + 4;
    let mut out = AlignedVec::<u8>::with_capacity(0, max_out);
    let len = bytes.len();
    let mut i = 0usize;
    #[cfg(target_arch = "x86_64")]
    if len >= 24 && std::arch::is_x86_feature_detected!("ssse3") {
        let reserve = len * 3 / 4 + 4;
        out.resize(reserve, 0);
        // SAFETY: `ssse3` feature verified above; `out` is sized for all decoded bytes + 4B slack.
        let (consumed, written) = unsafe { crate::encoding::base64_decode_ssse3(bytes, &mut out) };
        out.truncate(written);
        i = consumed;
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
    for pair in bytes.chunks_exact(2) {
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
    for pair in units.chunks_exact(2) {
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
                .chunks_exact(2)
                .map(|p| u16::from_le_bytes([p[0], p[1]]))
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
            let hex = crate::encoding::hex_bytes(data);
            JsString::from(JsStr::latin1(&hex))
        }
        "base64" => {
            let encoded = base64_bytes(data, false);
            JsString::from(JsStr::latin1(&encoded))
        }
        "base64url" => {
            let encoded = base64_bytes(data, true);
            JsString::from(JsStr::latin1(&encoded))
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

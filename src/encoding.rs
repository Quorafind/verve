//! Bytes and text: `atob` and `btoa`, `TextEncoder` and `TextDecoder`, and Node's `Buffer` —
//! what a plugin bundles expect from a browser and from Electron's Node.
//!
//! A `Buffer` is a `Uint8Array`, as Node's is: its prototype is `Buffer.prototype`, which
//! inherits `Uint8Array.prototype`, so indexing, `length`, `subarray` and the rest are the
//! engine's own, and only what Node adds is here.
//!
//! Base64, percent-decoding and `data:` URLs are public (`verve::encoding`) so that no other
//! crate writes its own (docs/electron/style.md §1).

use boa_engine::{
    Context, JsNativeError, JsObject, JsResult, JsString, JsValue, NativeFunction, js_string,
    native_function::NativeFunctionPointer,
    object::builtins::{AlignedVec, JsArrayBuffer, JsDataView, JsTypedArray, JsUint8Array},
    property::Attribute,
    string::JsStrVariant,
};

use crate::native::{arg, arg_text, constructor, function, type_error};

mod decoding;

pub(crate) use self::decoding::{DecoderState, decoding_from};
use self::decoding::{construct_decoder, decoder_methods};

// ─── Base64 and the rest ────────────────────────────────────────────────────────────────────

const B64_STD: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const B64_URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// Writes `bytes` as lowercase hexadecimal ASCII bytes directly into `dst` (`dst.len() == bytes.len() * 2`).
pub(crate) fn hex_encode_into(bytes: &[u8], dst: &mut [u8]) {
    debug_assert_eq!(dst.len(), bytes.len() * 2);
    let mut i = 0usize;
    #[cfg(target_arch = "x86_64")]
    {
        if bytes.len() >= 32 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: `avx2` feature verified above; slices have exact matching bounds.
            i = unsafe { hex_encode_avx2(bytes, dst) };
        }
        if bytes.len() - i >= 16 && std::arch::is_x86_feature_detected!("ssse3") {
            // SAFETY: `ssse3` feature verified above; slices have exact matching bounds.
            i += unsafe { hex_encode_ssse3(&bytes[i..], &mut dst[i * 2..]) };
        }
    }
    for (pair, &byte) in dst[i * 2..].chunks_exact_mut(2).zip(&bytes[i..]) {
        pair[0] = HEX_DIGITS[(byte >> 4) as usize];
        pair[1] = HEX_DIGITS[(byte & 0x0f) as usize];
    }
}

/// Writes `bytes` as lowercase hexadecimal ASCII bytes into a freshly allocated buffer.
pub(crate) fn hex_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; bytes.len() * 2];
    hex_encode_into(bytes, &mut out);
    out
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn hex_encode_avx2(src: &[u8], dst: &mut [u8]) -> usize {
    use std::arch::x86_64::{
        __m256i, _mm_setr_epi8, _mm256_and_si256, _mm256_broadcastsi128_si256, _mm256_loadu_si256,
        _mm256_permute2x128_si256, _mm256_set1_epi8, _mm256_shuffle_epi8, _mm256_srli_epi16,
        _mm256_storeu_si256, _mm256_unpackhi_epi8, _mm256_unpacklo_epi8,
    };
    let lut128 = _mm_setr_epi8(
        b'0' as i8, b'1' as i8, b'2' as i8, b'3' as i8, b'4' as i8, b'5' as i8, b'6' as i8,
        b'7' as i8, b'8' as i8, b'9' as i8, b'a' as i8, b'b' as i8, b'c' as i8, b'd' as i8,
        b'e' as i8, b'f' as i8,
    );
    let lut = _mm256_broadcastsi128_si256(lut128);
    let mask = _mm256_set1_epi8(0x0f);
    let mut i = 0usize;
    let len = src.len();
    let src_ptr = src.as_ptr();
    let dst_ptr = dst.as_mut_ptr();
    while i + 32 <= len {
        // SAFETY: `i + 32 <= src.len()` and `(i + 32) * 2 <= dst.len()`.
        unsafe {
            let v = _mm256_loadu_si256(src_ptr.add(i).cast::<__m256i>());
            let lo = _mm256_and_si256(v, mask);
            let hi = _mm256_and_si256(_mm256_srli_epi16(v, 4), mask);
            let lo_hex = _mm256_shuffle_epi8(lut, lo);
            let hi_hex = _mm256_shuffle_epi8(lut, hi);
            let u0 = _mm256_unpacklo_epi8(hi_hex, lo_hex);
            let u1 = _mm256_unpackhi_epi8(hi_hex, lo_hex);
            let out0 = _mm256_permute2x128_si256::<0x20>(u0, u1);
            let out1 = _mm256_permute2x128_si256::<0x31>(u0, u1);
            _mm256_storeu_si256(dst_ptr.add(i * 2).cast::<__m256i>(), out0);
            _mm256_storeu_si256(dst_ptr.add(i * 2 + 32).cast::<__m256i>(), out1);
        }
        i += 32;
    }
    i
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn hex_encode_ssse3(src: &[u8], dst: &mut [u8]) -> usize {
    use std::arch::x86_64::{
        __m128i, _mm_and_si128, _mm_loadu_si128, _mm_set1_epi8, _mm_setr_epi8, _mm_shuffle_epi8,
        _mm_srli_epi16, _mm_storeu_si128, _mm_unpackhi_epi8, _mm_unpacklo_epi8,
    };
    let lut = _mm_setr_epi8(
        b'0' as i8, b'1' as i8, b'2' as i8, b'3' as i8, b'4' as i8, b'5' as i8, b'6' as i8,
        b'7' as i8, b'8' as i8, b'9' as i8, b'a' as i8, b'b' as i8, b'c' as i8, b'd' as i8,
        b'e' as i8, b'f' as i8,
    );
    let mask = _mm_set1_epi8(0x0f);
    let mut i = 0usize;
    let len = src.len();
    let src_ptr = src.as_ptr();
    let dst_ptr = dst.as_mut_ptr();
    while i + 16 <= len {
        // SAFETY: `i + 16 <= src.len()` and `(i + 16) * 2 <= dst.len()`.
        unsafe {
            let v = _mm_loadu_si128(src_ptr.add(i).cast::<__m128i>());
            let lo = _mm_and_si128(v, mask);
            let hi = _mm_and_si128(_mm_srli_epi16(v, 4), mask);
            let lo_hex = _mm_shuffle_epi8(lut, lo);
            let hi_hex = _mm_shuffle_epi8(lut, hi);
            let out0 = _mm_unpacklo_epi8(hi_hex, lo_hex);
            let out1 = _mm_unpackhi_epi8(hi_hex, lo_hex);
            _mm_storeu_si128(dst_ptr.add(i * 2).cast::<__m128i>(), out0);
            _mm_storeu_si128(dst_ptr.add(i * 2 + 16).cast::<__m128i>(), out1);
        }
        i += 16;
    }
    i
}

/// `bytes` as lowercase hexadecimal: the digests and names that are written in hex.
pub fn hex(bytes: &[u8]) -> String {
    String::from_utf8(hex_bytes(bytes)).unwrap_or_default()
}

/// Exact output byte length for Base64 encoding `data_len` bytes.
#[inline]
pub(crate) const fn base64_encoded_len(data_len: usize, url: bool) -> usize {
    let full = data_len / 3;
    let rem = data_len % 3;
    full * 4
        + match rem {
            0 => 0,
            1 => {
                if url {
                    2
                } else {
                    4
                }
            }
            _ => {
                if url {
                    3
                } else {
                    4
                }
            }
        }
}

/// Encodes `data` into Base64 ASCII bytes directly inside `out`
/// (`out.len() == base64_encoded_len(data.len(), url)`).
pub(crate) fn base64_encode_into(data: &[u8], out: &mut [u8], url: bool) {
    debug_assert_eq!(out.len(), base64_encoded_len(data.len(), url));
    let table = if url { B64_URL } else { B64_STD };
    let mut i = 0usize;
    let mut o = 0usize;
    #[cfg(target_arch = "x86_64")]
    {
        if data.len() >= 28 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: `avx2` feature verified above; output has exact capacity for `data`.
            let (consumed, written) = unsafe { base64_encode_avx2(data, out, url) };
            i = consumed;
            o = written;
        }
        if data.len() - i >= 16 && std::arch::is_x86_feature_detected!("ssse3") {
            // SAFETY: `ssse3` feature verified above; output has exact capacity for `&data[i..]`.
            let (consumed, written) =
                unsafe { base64_encode_ssse3(&data[i..], &mut out[o..], url) };
            i += consumed;
            o += written;
        }
    }
    let in_chunks = data[i..].chunks_exact(3);
    let tail = in_chunks.remainder();
    let rem_full = (data.len() - i) / 3;
    let (head_out, tail_out) = out[o..].split_at_mut(rem_full * 4);
    for (dst, src) in head_out.chunks_exact_mut(4).zip(in_chunks) {
        let n = (u32::from(src[0]) << 16) | (u32::from(src[1]) << 8) | u32::from(src[2]);
        dst[0] = table[((n >> 18) & 63) as usize];
        dst[1] = table[((n >> 12) & 63) as usize];
        dst[2] = table[((n >> 6) & 63) as usize];
        dst[3] = table[(n & 63) as usize];
    }
    match tail {
        [a] => {
            let n = u32::from(*a) << 16;
            tail_out[0] = table[((n >> 18) & 63) as usize];
            tail_out[1] = table[((n >> 12) & 63) as usize];
            if !url {
                tail_out[2] = b'=';
                tail_out[3] = b'=';
            }
        }
        [a, b] => {
            let n = (u32::from(*a) << 16) | (u32::from(*b) << 8);
            tail_out[0] = table[((n >> 18) & 63) as usize];
            tail_out[1] = table[((n >> 12) & 63) as usize];
            tail_out[2] = table[((n >> 6) & 63) as usize];
            if !url {
                tail_out[3] = b'=';
            }
        }
        _ => {}
    }
}

/// Base64 ASCII bytes as `btoa` and Node write them; `url` for the URL-safe alphabet without
/// padding.
pub(crate) fn base64_bytes(data: &[u8], url: bool) -> Vec<u8> {
    let mut out = vec![0u8; base64_encoded_len(data.len(), url)];
    base64_encode_into(data, &mut out, url);
    out
}

/// Vectorized AVX2 Base64 encoder (Muła–Lemire algorithm, 24B -> 32B per iteration).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn base64_encode_avx2(src: &[u8], dst: &mut [u8], url: bool) -> (usize, usize) {
    use std::arch::x86_64::{
        __m128i, __m256i, _mm_loadu_si128, _mm_setr_epi8, _mm256_add_epi8, _mm256_and_si256,
        _mm256_broadcastsi128_si256, _mm256_cmpgt_epi8, _mm256_mulhi_epu16, _mm256_mullo_epi16,
        _mm256_or_si256, _mm256_set_m128i, _mm256_set1_epi8, _mm256_set1_epi32,
        _mm256_shuffle_epi8, _mm256_storeu_si256, _mm256_subs_epu8,
    };
    let shuf = _mm256_broadcastsi128_si256(_mm_setr_epi8(
        1, 0, 2, 1, 4, 3, 5, 4, 7, 6, 8, 7, 10, 9, 11, 10,
    ));
    let mask0 = _mm256_set1_epi32(0x0fc0_fc00_u32 as i32);
    let mul0 = _mm256_set1_epi32(0x0400_0040_u32 as i32);
    let mask1 = _mm256_set1_epi32(0x003f_03f0_u32 as i32);
    let mul1 = _mm256_set1_epi32(0x0100_0010_u32 as i32);
    let v51 = _mm256_set1_epi8(51);
    let v26 = _mm256_set1_epi8(26);
    let v13 = _mm256_set1_epi8(13);
    let lut128 = if url {
        _mm_setr_epi8(
            71, -4, -4, -4, -4, -4, -4, -4, -4, -4, -4, -17, 32, 65, 0, 0,
        )
    } else {
        _mm_setr_epi8(
            71, -4, -4, -4, -4, -4, -4, -4, -4, -4, -4, -19, -16, 65, 0, 0,
        )
    };
    let lut = _mm256_broadcastsi128_si256(lut128);
    let mut i = 0usize;
    let mut o = 0usize;
    let src_len = src.len();
    let src_ptr = src.as_ptr();
    let dst_ptr = dst.as_mut_ptr();
    while i + 28 <= src_len {
        // SAFETY: `i + 28 <= src.len()` guarantees `src[i..i+16]` and `src[i+12..i+28]` are valid,
        // and `o + 32 <= dst.len()`.
        unsafe {
            let lo = _mm_loadu_si128(src_ptr.add(i).cast::<__m128i>());
            let hi = _mm_loadu_si128(src_ptr.add(i + 12).cast::<__m128i>());
            let input = _mm256_set_m128i(hi, lo);
            let v = _mm256_shuffle_epi8(input, shuf);
            let t0 = _mm256_and_si256(v, mask0);
            let t1 = _mm256_mulhi_epu16(t0, mul0);
            let t2 = _mm256_and_si256(v, mask1);
            let t3 = _mm256_mullo_epi16(t2, mul1);
            let indices = _mm256_or_si256(t1, t3);
            let hi_idx = _mm256_subs_epu8(indices, v51);
            let less = _mm256_cmpgt_epi8(v26, indices);
            let lut_idx = _mm256_or_si256(hi_idx, _mm256_and_si256(less, v13));
            let ascii = _mm256_add_epi8(indices, _mm256_shuffle_epi8(lut, lut_idx));
            _mm256_storeu_si256(dst_ptr.add(o).cast::<__m256i>(), ascii);
        }
        i += 24;
        o += 32;
    }
    (i, o)
}

/// Vectorized SSSE3 Base64 encoder (Muła–Lemire algorithm, 12B -> 16B per iteration).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn base64_encode_ssse3(src: &[u8], dst: &mut [u8], url: bool) -> (usize, usize) {
    use std::arch::x86_64::{
        __m128i, _mm_add_epi8, _mm_and_si128, _mm_cmpgt_epi8, _mm_loadu_si128, _mm_mulhi_epu16,
        _mm_mullo_epi16, _mm_or_si128, _mm_set1_epi8, _mm_set1_epi32, _mm_setr_epi8,
        _mm_shuffle_epi8, _mm_storeu_si128, _mm_subs_epu8,
    };
    let shuf = _mm_setr_epi8(1, 0, 2, 1, 4, 3, 5, 4, 7, 6, 8, 7, 10, 9, 11, 10);
    let mask0 = _mm_set1_epi32(0x0fc0_fc00_u32 as i32);
    let mul0 = _mm_set1_epi32(0x0400_0040_u32 as i32);
    let mask1 = _mm_set1_epi32(0x003f_03f0_u32 as i32);
    let mul1 = _mm_set1_epi32(0x0100_0010_u32 as i32);
    let v51 = _mm_set1_epi8(51);
    let v26 = _mm_set1_epi8(26);
    let v13 = _mm_set1_epi8(13);
    let lut = if url {
        _mm_setr_epi8(
            71, -4, -4, -4, -4, -4, -4, -4, -4, -4, -4, -17, 32, 65, 0, 0,
        )
    } else {
        _mm_setr_epi8(
            71, -4, -4, -4, -4, -4, -4, -4, -4, -4, -4, -19, -16, 65, 0, 0,
        )
    };
    let mut i = 0usize;
    let mut o = 0usize;
    let src_len = src.len();
    let src_ptr = src.as_ptr();
    let dst_ptr = dst.as_mut_ptr();
    // Require 16 readable bytes in `src` so `_mm_loadu_si128` never over-reads past `src`.
    while i + 16 <= src_len {
        // SAFETY: `i + 16 <= src.len()` and `o + 16 <= dst.len()`.
        unsafe {
            let input = _mm_loadu_si128(src_ptr.add(i).cast::<__m128i>());
            let v = _mm_shuffle_epi8(input, shuf);
            let t0 = _mm_and_si128(v, mask0);
            let t1 = _mm_mulhi_epu16(t0, mul0);
            let t2 = _mm_and_si128(v, mask1);
            let t3 = _mm_mullo_epi16(t2, mul1);
            let indices = _mm_or_si128(t1, t3);
            let hi = _mm_subs_epu8(indices, v51);
            let less = _mm_cmpgt_epi8(v26, indices);
            let lut_idx = _mm_or_si128(hi, _mm_and_si128(less, v13));
            let ascii = _mm_add_epi8(indices, _mm_shuffle_epi8(lut, lut_idx));
            _mm_storeu_si128(dst_ptr.add(o).cast::<__m128i>(), ascii);
        }
        i += 12;
        o += 16;
    }
    (i, o)
}

/// Vectorized SSSE3 Base64 decoder for both standard (`+/`) and URL-safe (`-_`) alphabets.
/// Decodes contiguous valid 16-byte chunks into 12-byte outputs directly into `dst`, stopping at
/// the first chunk containing whitespace, padding `=`, or any non-base64 byte so the caller's
/// lenient scalar loop handles it identically to Node.js.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
pub(crate) unsafe fn base64_decode_ssse3(
    src: &[u8],
    dst: &mut [std::mem::MaybeUninit<u8>],
) -> (usize, usize) {
    use std::arch::x86_64::{
        __m128i, _mm_add_epi8, _mm_and_si128, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_madd_epi16,
        _mm_maddubs_epi16, _mm_movemask_epi8, _mm_set1_epi8, _mm_set1_epi32, _mm_setr_epi8,
        _mm_setzero_si128, _mm_shuffle_epi8, _mm_srli_epi32, _mm_storeu_si128,
    };
    let mask_0f = _mm_set1_epi8(0x0f);
    let zero = _mm_setzero_si128();
    // Bitmask validation across all 66 valid chars (`A-Z`, `a-z`, `0-9`, `+`, `-`, `/`, `_`).
    let lo_lut = _mm_setr_epi8(
        0x28, 0x38, 0x38, 0x38, 0x38, 0x38, 0x38, 0x38, 0x38, 0x38, 0x30, 0x11, 0x10, 0x12, 0x10,
        0x54,
    );
    let hi_lut = _mm_setr_epi8(
        0x00, 0x00, 0x07, 0x08, 0x10, 0x60, 0x10, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00,
    );
    let shift_hi_lut = _mm_setr_epi8(0, 0, 16, 4, -65, -65, -71, -71, 0, 0, 0, 0, 0, 0, 0, 0);
    let c_plus = _mm_set1_epi8(b'+' as i8);
    let c_minus = _mm_set1_epi8(b'-' as i8);
    let c_under = _mm_set1_epi8(b'_' as i8);
    let v3 = _mm_set1_epi8(3);
    let v1 = _mm_set1_epi8(1);
    let v33 = _mm_set1_epi8(33);
    let merge0 = _mm_set1_epi32(0x0140_0140);
    let merge1 = _mm_set1_epi32(0x0001_1000);
    let pack_shuf = _mm_setr_epi8(2, 1, 0, 6, 5, 4, 10, 9, 8, 14, 13, 12, -1, -1, -1, -1);

    let mut i = 0usize;
    let mut o = 0usize;
    let src_len = src.len();
    let dst_len = dst.len();
    let src_ptr = src.as_ptr();
    let dst_ptr = dst.as_mut_ptr().cast::<u8>();
    // Require `o + 16 <= dst_len` so `_mm_storeu_si128` never writes past `dst`.
    while i + 16 <= src_len && o + 16 <= dst_len {
        // SAFETY: Bounds verified by loop condition above.
        unsafe {
            let v = _mm_loadu_si128(src_ptr.add(i).cast::<__m128i>());
            if _mm_movemask_epi8(v) != 0 {
                break;
            }
            let lo = _mm_and_si128(v, mask_0f);
            let hi = _mm_and_si128(_mm_srli_epi32(v, 4), mask_0f);
            let ok = _mm_and_si128(_mm_shuffle_epi8(lo_lut, lo), _mm_shuffle_epi8(hi_lut, hi));
            if _mm_movemask_epi8(_mm_cmpeq_epi8(ok, zero)) != 0 {
                break;
            }
            let base_shift = _mm_shuffle_epi8(shift_hi_lut, hi);
            let adj_plus = _mm_and_si128(_mm_cmpeq_epi8(v, c_plus), v3);
            let adj_minus = _mm_and_si128(_mm_cmpeq_epi8(v, c_minus), v1);
            let adj_under = _mm_and_si128(_mm_cmpeq_epi8(v, c_under), v33);
            let shift = _mm_add_epi8(
                _mm_add_epi8(base_shift, adj_plus),
                _mm_add_epi8(adj_minus, adj_under),
            );
            let vals = _mm_add_epi8(v, shift);
            let m0 = _mm_maddubs_epi16(vals, merge0);
            let m1 = _mm_madd_epi16(m0, merge1);
            let packed = _mm_shuffle_epi8(m1, pack_shuf);
            _mm_storeu_si128(dst_ptr.add(o).cast::<__m128i>(), packed);
        }
        i += 16;
        o += 12;
    }
    (i, o)
}

/// Vectorized AVX2 Base64 decoder (32B -> 24B per iteration) for both standard (`+/`) and
/// URL-safe (`-_`) alphabets.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
pub(crate) unsafe fn base64_decode_avx2(
    src: &[u8],
    dst: &mut [std::mem::MaybeUninit<u8>],
) -> (usize, usize) {
    use std::arch::x86_64::{
        __m128i, __m256i, _mm_setr_epi8, _mm_storeu_si128, _mm256_add_epi8, _mm256_and_si256,
        _mm256_broadcastsi128_si256, _mm256_castsi256_si128, _mm256_cmpeq_epi8,
        _mm256_extracti128_si256, _mm256_loadu_si256, _mm256_madd_epi16, _mm256_maddubs_epi16,
        _mm256_movemask_epi8, _mm256_set1_epi8, _mm256_set1_epi32, _mm256_setzero_si256,
        _mm256_shuffle_epi8, _mm256_srli_epi32,
    };
    let mask_0f = _mm256_set1_epi8(0x0f);
    let zero = _mm256_setzero_si256();
    let lo_lut = _mm256_broadcastsi128_si256(_mm_setr_epi8(
        0x28, 0x38, 0x38, 0x38, 0x38, 0x38, 0x38, 0x38, 0x38, 0x38, 0x30, 0x11, 0x10, 0x12, 0x10,
        0x54,
    ));
    let hi_lut = _mm256_broadcastsi128_si256(_mm_setr_epi8(
        0x00, 0x00, 0x07, 0x08, 0x10, 0x60, 0x10, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00,
    ));
    let shift_hi_lut = _mm256_broadcastsi128_si256(_mm_setr_epi8(
        0, 0, 16, 4, -65, -65, -71, -71, 0, 0, 0, 0, 0, 0, 0, 0,
    ));
    let c_plus = _mm256_set1_epi8(b'+' as i8);
    let c_minus = _mm256_set1_epi8(b'-' as i8);
    let c_under = _mm256_set1_epi8(b'_' as i8);
    let v3 = _mm256_set1_epi8(3);
    let v1 = _mm256_set1_epi8(1);
    let v33 = _mm256_set1_epi8(33);
    let merge0 = _mm256_set1_epi32(0x0140_0140);
    let merge1 = _mm256_set1_epi32(0x0001_1000);
    let pack_shuf = _mm256_broadcastsi128_si256(_mm_setr_epi8(
        2, 1, 0, 6, 5, 4, 10, 9, 8, 14, 13, 12, -1, -1, -1, -1,
    ));

    let mut i = 0usize;
    let mut o = 0usize;
    let src_len = src.len();
    let dst_len = dst.len();
    let src_ptr = src.as_ptr();
    let dst_ptr = dst.as_mut_ptr().cast::<u8>();
    while i + 32 <= src_len && o + 28 <= dst_len {
        // SAFETY: Loop condition ensures `i + 32 <= src_len` and `o + 28 <= dst_len`.
        unsafe {
            let v = _mm256_loadu_si256(src_ptr.add(i).cast::<__m256i>());
            if _mm256_movemask_epi8(v) != 0 {
                break;
            }
            let lo = _mm256_and_si256(v, mask_0f);
            let hi = _mm256_and_si256(_mm256_srli_epi32(v, 4), mask_0f);
            let ok = _mm256_and_si256(
                _mm256_shuffle_epi8(lo_lut, lo),
                _mm256_shuffle_epi8(hi_lut, hi),
            );
            if _mm256_movemask_epi8(_mm256_cmpeq_epi8(ok, zero)) != 0 {
                break;
            }
            let base_shift = _mm256_shuffle_epi8(shift_hi_lut, hi);
            let adj_plus = _mm256_and_si256(_mm256_cmpeq_epi8(v, c_plus), v3);
            let adj_minus = _mm256_and_si256(_mm256_cmpeq_epi8(v, c_minus), v1);
            let adj_under = _mm256_and_si256(_mm256_cmpeq_epi8(v, c_under), v33);
            let shift = _mm256_add_epi8(
                _mm256_add_epi8(base_shift, adj_plus),
                _mm256_add_epi8(adj_minus, adj_under),
            );
            let vals = _mm256_add_epi8(v, shift);
            let m0 = _mm256_maddubs_epi16(vals, merge0);
            let m1 = _mm256_madd_epi16(m0, merge1);
            let packed = _mm256_shuffle_epi8(m1, pack_shuf);
            _mm_storeu_si128(
                dst_ptr.add(o).cast::<__m128i>(),
                _mm256_castsi256_si128(packed),
            );
            _mm_storeu_si128(
                dst_ptr.add(o + 12).cast::<__m128i>(),
                _mm256_extracti128_si256::<1>(packed),
            );
        }
        i += 32;
        o += 24;
    }
    (i, o)
}

/// Base64 as `btoa` and Node write it; `url` for the URL-safe alphabet without padding.
pub fn base64(data: &[u8], url: bool) -> String {
    String::from_utf8(base64_bytes(data, url)).unwrap_or_default()
}

/// Base64 read forgivingly, as `atob` and Node read it: either alphabet, padding or none,
/// white space ignored. `None` for a character that is not base64.
pub fn unbase64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let mut buffer = 0u32;
    let mut bits = 0;
    for c in text.bytes() {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            b' ' | b'\n' | b'\r' | b'\t' | b'\x0c' => continue,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    Some(out)
}

/// Base64 by the standard's forgiving-base64 decode, as a browser reads a `data:` address: ASCII
/// white space ignored, the `+/` alphabet only, padding whole or none, and no bits left over in
/// a way padding could not explain. `None` when it is not base64 so.
pub fn forgiving_base64(text: &str) -> Option<Vec<u8>> {
    let text: Vec<u8> = text
        .bytes()
        .filter(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\x0c' | b'\r'))
        .collect();
    let mut body = text.as_slice();
    if body.len().is_multiple_of(4) {
        body = body
            .strip_suffix(b"==")
            .or_else(|| body.strip_suffix(b"="))
            .unwrap_or(body);
    }
    if body.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(body.len() * 3 / 4);
    let (mut buffer, mut bits) = (0u32, 0);
    for &c in body {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    Some(out)
}

/// Borrows the backing `ArrayBuffer` slice of an `ArrayBuffer`, typed array or `DataView`
/// without copying, passing `&[u8]` to `f`. Returns `Ok(None)` if `value` is not a byte view.
pub(crate) fn with_bytes_of<R>(
    value: &JsValue,
    context: &mut Context,
    f: impl FnOnce(&[u8]) -> R,
) -> JsResult<Option<R>> {
    let Some(object) = value.as_object() else {
        return Ok(None);
    };
    let mut f = Some(f);
    if let Some(res) =
        boa_engine::object::cell::cell_view_byte_slice_with(object.cell_ptr(), |slice| {
            f.take().expect("called once")(slice)
        })
    {
        return Ok(Some(res));
    }
    let f = f.expect("not consumed");
    let (buffer_val, offset, length) = if let Ok(typed) = JsTypedArray::from_object(object.clone())
    {
        (
            typed.buffer(context)?,
            typed.byte_offset(context)?,
            typed.byte_length(context)?,
        )
    } else if let Ok(view) = JsDataView::from_object(object.clone()) {
        (
            view.buffer(context)?,
            view.byte_offset(context)? as usize,
            view.byte_length(context)? as usize,
        )
    } else {
        let buffer = object.get(js_string!("buffer"), context)?;
        if !buffer.is_object() {
            return Ok(None);
        }
        let offset = object
            .get(js_string!("byteOffset"), context)?
            .to_number(context)? as usize;
        let length = object
            .get(js_string!("byteLength"), context)?
            .to_number(context)? as usize;
        (buffer, offset, length)
    };
    let Some(buffer_obj) = buffer_val.as_object() else {
        return Ok(None);
    };
    let Ok(buffer) = JsArrayBuffer::from_object(buffer_obj) else {
        return Ok(None);
    };
    let Some(all) = buffer.data() else {
        return Ok(Some(f(&[])));
    };
    let end = offset.saturating_add(length).min(all.len());
    Ok(Some(f(&all[offset.min(end)..end])))
}

/// The bytes of an `ArrayBuffer`, a typed array or a `DataView`.
pub fn bytes_of(value: &JsValue, context: &mut Context) -> JsResult<Option<Vec<u8>>> {
    with_bytes_of(value, context, <[u8]>::to_vec)
}

/// Borrows a mutable sub-range `[offset..offset+size]` of an `ArrayBuffer`, typed array or
/// `DataView` directly in place, returning `Ok(true)` if the fast path handled it and `Ok(false)`
/// if the caller should fall back to generic JS property access (e.g. `SharedArrayBuffer`).
pub(crate) fn with_bytes_mut_of(
    value: &JsValue,
    sub_offset: Option<usize>,
    sub_size: Option<usize>,
    context: &mut Context,
    f: impl FnOnce(&mut [u8]),
) -> JsResult<bool> {
    let Some(object) = value.as_object() else {
        return Ok(false);
    };
    let mut f = Some(f);
    if boa_engine::object::cell::cell_view_byte_slice_mut_with(object.cell_ptr(), |slice| {
        let length = slice.len();
        let from = sub_offset.unwrap_or(0).min(length);
        let count = sub_size.unwrap_or(length - from).min(length - from);
        if count > 0 {
            f.take().expect("called once")(&mut slice[from..from + count]);
        }
    })
    .is_some()
    {
        return Ok(true);
    }
    let f = f.expect("not consumed");
    let (buffer_val, start, length) = if let Ok(buffer) = JsArrayBuffer::from_object(object.clone())
    {
        let length = buffer.data().map_or(0, |d| d.len());
        (JsValue::from(object), 0, length)
    } else if let Ok(typed) = JsTypedArray::from_object(object.clone()) {
        (
            typed.buffer(context)?,
            typed.byte_offset(context)?,
            typed.byte_length(context)?,
        )
    } else if let Ok(view) = JsDataView::from_object(object.clone()) {
        (
            view.buffer(context)?,
            view.byte_offset(context)? as usize,
            view.byte_length(context)? as usize,
        )
    } else {
        return Ok(false);
    };
    let Some(buffer_obj) = buffer_val.as_object() else {
        return Ok(false);
    };
    let Ok(ab) = JsArrayBuffer::from_object(buffer_obj) else {
        return Ok(false);
    };
    let from = sub_offset.unwrap_or(0).min(length);
    let count = sub_size.unwrap_or(length - from).min(length - from);
    if count > 0
        && let Some(mut data) = ab.data_mut()
    {
        let begin = start.saturating_add(from).min(data.len());
        let end = begin.saturating_add(count).min(data.len());
        f(&mut data[begin..end]);
    }
    Ok(true)
}

// ─── data: and percent-encoding ──────────────────────────────────────────────────────────────────────────────────

/// A `data:` address's type and bytes, by the standard's data: URL processor: its base64 is
/// [`forgiving_base64`].
pub fn data_url(url: &url::Url) -> Result<(String, Vec<u8>), String> {
    data_url_with(url, |body| Ok(percent_decode(body)), forgiving_base64)
}

/// [`data_url`] where a malformed `%` escape is an error, as Verve's module loader takes it,
/// not kept as it is, and base64 is read as Node's `Buffer` reads it ([`unbase64`]).
pub fn data_url_strict(url: &url::Url) -> Result<(String, Vec<u8>), String> {
    data_url_with(
        url,
        |body| percent_decode_strict(body).map_err(str::to_owned),
        unbase64,
    )
}

fn data_url_with(
    url: &url::Url,
    decode: fn(&str) -> Result<Vec<u8>, String>,
    base64: fn(&str) -> Option<Vec<u8>>,
) -> Result<(String, Vec<u8>), String> {
    if url.scheme() != "data" {
        return Err("not a data: URL".to_owned());
    }
    let mut url = url.clone();
    url.set_fragment(None);
    let rest = &url.as_str()["data:".len()..];
    let (kind, body) = rest
        .split_once(',')
        .ok_or_else(|| "invalid data: URL".to_owned())?;
    let mut kind = kind
        .trim_matches([' ', '\t', '\n', '\r', '\x0c'])
        .to_owned();
    let mut bytes = decode(body)?;
    let lower = kind.to_ascii_lowercase();
    if let Some(head) = lower.strip_suffix("base64")
        && head.trim_end_matches(' ').ends_with(';')
    {
        let text: String = String::from_utf8_lossy(&bytes)
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        bytes = base64(&text).ok_or_else(|| "invalid base64 in data: URL".to_owned())?;
        let cut = head.trim_end_matches(' ').len() - 1;
        kind.truncate(cut);
    }
    if kind.starts_with(';') {
        kind.insert_str(0, "text/plain");
    }
    if kind.is_empty() || !kind.contains('/') {
        kind = "text/plain;charset=US-ASCII".into();
    }
    Ok((kind, bytes))
}

/// `%XX` escapes undone, byte for byte; a `%` that does not start one is kept as it is.
pub fn percent_decode(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let hex = |b: Option<&u8>| b.and_then(|b| (*b as char).to_digit(16));
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(high), Some(low)) = (hex(bytes.get(i + 1)), hex(bytes.get(i + 2)))
        {
            out.push((high * 16 + low) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

/// [`percent_decode`] where a `%` must start two hex digits (nothing else: not a sign), or the
/// text is refused, naming what is wrong.
pub fn percent_decode_strict(text: &str) -> Result<Vec<u8>, &'static str> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let escape = bytes.get(i + 1..i + 3).ok_or("Incomplete percent escape")?;
            let digit = |b: u8| (b as char).to_digit(16);
            match (digit(escape[0]), digit(escape[1])) {
                (Some(high), Some(low)) => out.push((high * 16 + low) as u8),
                _ => return Err("Invalid percent escape"),
            }
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    Ok(out)
}

// ─── atob and btoa ──────────────────────────────────────────────────────────────────────────

fn atob(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let text = arg_text(args, 0, context)?;
    let bytes = unbase64(&text).ok_or_else(|| {
        JsNativeError::error()
            .with_message("atob: the string to be decoded is not correctly encoded")
    })?;
    // A "binary string": one character per byte.
    let out: String = bytes.iter().map(|b| char::from(*b)).collect();
    Ok(JsString::from(out.as_str()).into())
}

fn btoa(_: &JsValue, args: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    let text = arg_text(args, 0, context)?;
    let mut bytes = Vec::with_capacity(text.len());
    for c in text.chars() {
        let code = c as u32;
        if code > 0xff {
            return Err(JsNativeError::error()
                .with_message("btoa: the string contains characters outside of the Latin1 range")
                .into());
        }
        bytes.push(code as u8);
    }
    Ok(JsString::from(base64(&bytes, false).as_str()).into())
}

// ─── TextEncoder and TextDecoder ────────────────────────────────────────────────────────────

/// Creates a `Uint8Array` backed by an existing `AlignedVec` `ArrayBuffer` without copying.
pub(crate) fn uint8_array_from_aligned(
    context: &mut Context,
    block: AlignedVec<u8>,
) -> JsResult<JsUint8Array> {
    let buffer = JsArrayBuffer::from_byte_block(block, context)?;
    JsUint8Array::from_array_buffer(buffer, context)
}

/// Creates a `Uint8Array` backed by a single `memcpy` into an `AlignedVec` `ArrayBuffer`.
pub(crate) fn uint8_array_from_slice(
    context: &mut Context,
    bytes: &[u8],
) -> JsResult<JsUint8Array> {
    uint8_array_from_aligned(context, AlignedVec::from_slice(0, bytes))
}

fn uint8(context: &mut Context, bytes: &[u8]) -> JsResult<JsValue> {
    Ok(uint8_array_from_slice(context, bytes)?.into())
}

/// The object a constructor makes: on `new_target`'s prototype, so `TextDecoder.prototype.decode`
/// is the method an instance has, and a subclass's methods are found.
fn instance_of(new_target: &JsValue, context: &mut Context) -> JsResult<JsObject> {
    let proto = if let Some(target) = new_target.as_object()
        && let Some(prototype) = target.get(js_string!("prototype"), context)?.as_object()
    {
        prototype
    } else {
        context.intrinsics().constructors().object().prototype()
    };
    Ok(crate::native::object_with_proto(context, proto))
}

fn construct_encoder(
    new_target: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let encoder = instance_of(new_target, context)?;
    encoder.set(js_string!("encoding"), js_string!("utf-8"), false, context)?;
    Ok(encoder.into())
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn encode_latin1_into_avx2(src: &[u8], dst: &mut [u8]) -> (usize, usize) {
    use std::arch::x86_64::{
        __m256i, _mm256_loadu_si256, _mm256_movemask_epi8, _mm256_storeu_si256,
    };
    let src_len = src.len();
    let dst_len = dst.len();
    let src_ptr = src.as_ptr();
    let dst_ptr = dst.as_mut_ptr();
    let mut i = 0usize;
    let mut w = 0usize;
    'simd: while i + 32 <= src_len && w + 32 <= dst_len {
        // SAFETY: loop bounds guarantee 32 readable bytes in `src` and 32 writable bytes in `dst`.
        unsafe {
            let v = _mm256_loadu_si256(src_ptr.add(i).cast::<__m256i>());
            let mask = _mm256_movemask_epi8(v) as u32;
            if mask == 0 {
                _mm256_storeu_si256(dst_ptr.add(w).cast::<__m256i>(), v);
                i += 32;
                w += 32;
                continue;
            }
            let ascii_prefix = mask.trailing_zeros() as usize;
            if ascii_prefix > 0 {
                std::ptr::copy_nonoverlapping(src_ptr.add(i), dst_ptr.add(w), ascii_prefix);
                i += ascii_prefix;
                w += ascii_prefix;
            }
            while i < src_len && w + 2 <= dst_len {
                let b = *src_ptr.add(i);
                if b < 0x80 {
                    continue 'simd;
                }
                *dst_ptr.add(w) = 0xC0 | (b >> 6);
                *dst_ptr.add(w + 1) = 0x80 | (b & 0x3F);
                w += 2;
                i += 1;
            }
            break;
        }
    }
    (i, w)
}

/// Single-pass SIMD/SWAR UTF-8 encoder for Latin-1 (`0x00..=0xFF`) strings writing directly into
/// `dst`. Returns `(read_code_units, written_bytes)`.
#[inline]
pub(crate) fn encode_latin1_into(src: &[u8], dst: &mut [u8]) -> (usize, usize) {
    let src_len = src.len();
    let dst_len = dst.len();
    let src_ptr = src.as_ptr();
    let dst_ptr = dst.as_mut_ptr();
    let mut i = 0usize;
    let mut w = 0usize;

    #[cfg(target_arch = "x86_64")]
    if src_len >= 32 && dst_len >= 32 && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: `avx2` feature verified above.
        let (ai, aw) = unsafe { encode_latin1_into_avx2(src, dst) };
        i = ai;
        w = aw;
    }

    #[cfg(target_arch = "x86_64")]
    // SAFETY: x86_64 always supports SSE2; bounds `i + 16 <= src_len` and `w + 16 <= dst_len`
    // guarantee all unaligned 16-byte loads/stores stay within `src` and `dst`, and `ascii_prefix`
    // (`0..=15`) copies only exact leading ASCII bytes without writing past `dst[w + ascii_prefix]`.
    unsafe {
        use std::arch::x86_64::{__m128i, _mm_loadu_si128, _mm_movemask_epi8, _mm_storeu_si128};
        'simd: while i + 16 <= src_len && w + 16 <= dst_len {
            let v = _mm_loadu_si128(src_ptr.add(i).cast::<__m128i>());
            let mask = _mm_movemask_epi8(v) as u32;
            if mask == 0 {
                _mm_storeu_si128(dst_ptr.add(w).cast::<__m128i>(), v);
                i += 16;
                w += 16;
                continue;
            }
            let ascii_prefix = mask.trailing_zeros() as usize;
            if ascii_prefix > 0 {
                std::ptr::copy_nonoverlapping(src_ptr.add(i), dst_ptr.add(w), ascii_prefix);
                i += ascii_prefix;
                w += ascii_prefix;
            }
            while i < src_len && w + 2 <= dst_len {
                let b = *src_ptr.add(i);
                if b < 0x80 {
                    continue 'simd;
                }
                *dst_ptr.add(w) = 0xC0 | (b >> 6);
                *dst_ptr.add(w + 1) = 0x80 | (b & 0x3F);
                w += 2;
                i += 1;
            }
            break;
        }
    }

    while i < src_len {
        #[cfg(not(target_arch = "x86_64"))]
        while i + 8 <= src_len && w + 8 <= dst_len {
            let chunk = u64::from_ne_bytes([
                src[i],
                src[i + 1],
                src[i + 2],
                src[i + 3],
                src[i + 4],
                src[i + 5],
                src[i + 6],
                src[i + 7],
            ]);
            if (chunk & 0x8080_8080_8080_8080) == 0 {
                dst[w..w + 8].copy_from_slice(&src[i..i + 8]);
                i += 8;
                w += 8;
            } else {
                break;
            }
        }
        // Drain remaining ASCII prefix before non-ASCII or buffer end.
        while i < src_len && w < dst_len {
            // SAFETY: `i < src_len` and `w < dst_len`.
            let b = unsafe { *src_ptr.add(i) };
            if b < 0x80 {
                unsafe { *dst_ptr.add(w) = b };
                i += 1;
                w += 1;
            } else {
                break;
            }
        }
        // Encode contiguous non-ASCII Latin-1 run without re-entering the SIMD header per unit.
        while i < src_len {
            // SAFETY: `i < src_len`.
            let b = unsafe { *src_ptr.add(i) };
            if b < 0x80 {
                if w >= dst_len {
                    return (i, w);
                }
                break;
            }
            if w + 2 > dst_len {
                return (i, w);
            }
            // SAFETY: `w + 2 <= dst_len`.
            unsafe {
                *dst_ptr.add(w) = 0xC0 | (b >> 6);
                *dst_ptr.add(w + 1) = 0x80 | (b & 0x3F);
            }
            w += 2;
            i += 1;
        }
    }
    (i, w)
}

/// Single-pass SIMD/SWAR UTF-8 encoder for UTF-16 strings writing directly into `dst` (with WHATWG
/// lone-surrogate replacement `U+FFFD`). Returns `(read_utf16_units, written_utf8_bytes)`.
#[inline]
pub(crate) fn encode_utf16_into(src: &[u16], dst: &mut [u8]) -> (usize, usize) {
    let src_len = src.len();
    let dst_len = dst.len();
    let src_ptr = src.as_ptr();
    let dst_ptr = dst.as_mut_ptr();
    let mut i = 0usize;
    let mut w = 0usize;

    #[cfg(target_arch = "x86_64")]
    // SAFETY: x86_64 always supports SSE2; loop bounds guarantee all unaligned loads/stores stay
    // within `src` and `dst`, and `ascii_prefix` (`0..=15`) copies only exact leading ASCII bytes
    // without touching any destination bytes past `w + ascii_prefix`.
    unsafe {
        use std::arch::x86_64::{
            __m128i, _mm_and_si128, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8,
            _mm_or_si128, _mm_packus_epi16, _mm_set1_epi16, _mm_setzero_si128, _mm_storeu_si128,
        };
        let non_ascii_mask = _mm_set1_epi16(0xFF80_u16.cast_signed());
        let zero = _mm_setzero_si128();
        'simd: while i + 16 <= src_len && w + 16 <= dst_len {
            let v0 = _mm_loadu_si128(src_ptr.add(i).cast::<__m128i>());
            let v1 = _mm_loadu_si128(src_ptr.add(i + 8).cast::<__m128i>());
            let masked = _mm_and_si128(_mm_or_si128(v0, v1), non_ascii_mask);
            if _mm_movemask_epi8(_mm_cmpeq_epi8(masked, zero)) == 0xFFFF {
                let packed = _mm_packus_epi16(v0, v1);
                _mm_storeu_si128(dst_ptr.add(w).cast::<__m128i>(), packed);
                i += 16;
                w += 16;
                continue;
            }
            let bad0 = (!(_mm_movemask_epi8(_mm_cmpeq_epi8(_mm_and_si128(v0, non_ascii_mask), zero))
                as u32))
                & 0xFFFF;
            let bad1 = (!(_mm_movemask_epi8(_mm_cmpeq_epi8(_mm_and_si128(v1, non_ascii_mask), zero))
                as u32))
                & 0xFFFF;
            let ascii_prefix = ((bad0 | (bad1 << 16)).trailing_zeros() >> 1) as usize;
            if ascii_prefix > 0 {
                let mut tmp = [0u8; 16];
                _mm_storeu_si128(tmp.as_mut_ptr().cast::<__m128i>(), _mm_packus_epi16(v0, v1));
                std::ptr::copy_nonoverlapping(tmp.as_ptr(), dst_ptr.add(w), ascii_prefix);
                i += ascii_prefix;
                w += ascii_prefix;
            }
            // Fast contiguous non-ASCII loop while at least 4 output bytes remain.
            while i < src_len && w + 4 <= dst_len {
                let u = *src_ptr.add(i);
                if u < 0x80 {
                    continue 'simd;
                }
                if u >= 0x800 && u.wrapping_sub(0xD800) >= 0x0800 {
                    *dst_ptr.add(w) = (0xE0 | (u >> 12)) as u8;
                    *dst_ptr.add(w + 1) = (0x80 | ((u >> 6) & 0x3F)) as u8;
                    *dst_ptr.add(w + 2) = (0x80 | (u & 0x3F)) as u8;
                    w += 3;
                    i += 1;
                } else if u < 0x800 {
                    *dst_ptr.add(w) = (0xC0 | (u >> 6)) as u8;
                    *dst_ptr.add(w + 1) = (0x80 | (u & 0x3F)) as u8;
                    w += 2;
                    i += 1;
                } else if u <= 0xDBFF && i + 1 < src_len {
                    let low = *src_ptr.add(i + 1);
                    if (low & 0xFC00) == 0xDC00 {
                        let cp =
                            0x10000 + ((u32::from(u - 0xD800) << 10) | u32::from(low - 0xDC00));
                        *dst_ptr.add(w) = (0xF0 | (cp >> 18)) as u8;
                        *dst_ptr.add(w + 1) = (0x80 | ((cp >> 12) & 0x3F)) as u8;
                        *dst_ptr.add(w + 2) = (0x80 | ((cp >> 6) & 0x3F)) as u8;
                        *dst_ptr.add(w + 3) = (0x80 | (cp & 0x3F)) as u8;
                        w += 4;
                        i += 2;
                    } else {
                        *dst_ptr.add(w) = 0xEF;
                        *dst_ptr.add(w + 1) = 0xBF;
                        *dst_ptr.add(w + 2) = 0xBD;
                        w += 3;
                        i += 1;
                    }
                } else {
                    *dst_ptr.add(w) = 0xEF;
                    *dst_ptr.add(w + 1) = 0xBF;
                    *dst_ptr.add(w + 2) = 0xBD;
                    w += 3;
                    i += 1;
                }
            }
            break;
        }
    }

    while i < src_len {
        #[cfg(not(target_arch = "x86_64"))]
        {
            while i + 8 <= src_len && w + 8 <= dst_len {
                let s = &src[i..i + 8];
                if (s[0] | s[1] | s[2] | s[3] | s[4] | s[5] | s[6] | s[7]) < 0x80 {
                    let d = &mut dst[w..w + 8];
                    d[0] = s[0] as u8;
                    d[1] = s[1] as u8;
                    d[2] = s[2] as u8;
                    d[3] = s[3] as u8;
                    d[4] = s[4] as u8;
                    d[5] = s[5] as u8;
                    d[6] = s[6] as u8;
                    d[7] = s[7] as u8;
                    i += 8;
                    w += 8;
                } else {
                    break;
                }
            }
        }

        // Drain remaining ASCII units before hitting non-ASCII or destination end.
        while i < src_len && w < dst_len {
            // SAFETY: `i < src_len` and `w < dst_len`.
            let u = unsafe { *src_ptr.add(i) };
            if u < 0x80 {
                unsafe { *dst_ptr.add(w) = u as u8 };
                w += 1;
                i += 1;
            } else {
                break;
            }
        }

        // Encode contiguous non-ASCII run without re-entering the SIMD ASCII loop per code unit.
        while i < src_len {
            // SAFETY: `i < src_len`.
            let u = unsafe { *src_ptr.add(i) };
            if u < 0x80 {
                if w >= dst_len {
                    return (i, w);
                }
                break;
            }
            if u < 0x800 {
                if w + 2 > dst_len {
                    return (i, w);
                }
                // SAFETY: `w + 2 <= dst_len`.
                unsafe {
                    *dst_ptr.add(w) = (0xC0 | (u >> 6)) as u8;
                    *dst_ptr.add(w + 1) = (0x80 | (u & 0x3F)) as u8;
                }
                w += 2;
                i += 1;
            } else if (u & 0xF800) != 0xD800 {
                if w + 3 > dst_len {
                    return (i, w);
                }
                // SAFETY: `w + 3 <= dst_len`.
                unsafe {
                    *dst_ptr.add(w) = (0xE0 | (u >> 12)) as u8;
                    *dst_ptr.add(w + 1) = (0x80 | ((u >> 6) & 0x3F)) as u8;
                    *dst_ptr.add(w + 2) = (0x80 | (u & 0x3F)) as u8;
                }
                w += 3;
                i += 1;
            } else if u <= 0xDBFF && i + 1 < src_len {
                // SAFETY: `i + 1 < src_len`.
                let low = unsafe { *src_ptr.add(i + 1) };
                if (low & 0xFC00) == 0xDC00 {
                    if w + 4 > dst_len {
                        return (i, w);
                    }
                    let cp = 0x10000 + ((u32::from(u - 0xD800) << 10) | u32::from(low - 0xDC00));
                    // SAFETY: `w + 4 <= dst_len`.
                    unsafe {
                        *dst_ptr.add(w) = (0xF0 | (cp >> 18)) as u8;
                        *dst_ptr.add(w + 1) = (0x80 | ((cp >> 12) & 0x3F)) as u8;
                        *dst_ptr.add(w + 2) = (0x80 | ((cp >> 6) & 0x3F)) as u8;
                        *dst_ptr.add(w + 3) = (0x80 | (cp & 0x3F)) as u8;
                    }
                    w += 4;
                    i += 2;
                } else {
                    if w + 3 > dst_len {
                        return (i, w);
                    }
                    // SAFETY: `w + 3 <= dst_len`.
                    unsafe {
                        *dst_ptr.add(w) = 0xEF;
                        *dst_ptr.add(w + 1) = 0xBF;
                        *dst_ptr.add(w + 2) = 0xBD;
                    }
                    w += 3;
                    i += 1;
                }
            } else {
                if w + 3 > dst_len {
                    return (i, w);
                }
                // SAFETY: `w + 3 <= dst_len`.
                unsafe {
                    *dst_ptr.add(w) = 0xEF;
                    *dst_ptr.add(w + 1) = 0xBF;
                    *dst_ptr.add(w + 2) = 0xBD;
                }
                w += 3;
                i += 1;
            }
        }
    }
    (i, w)
}

#[inline]
fn encode_js_str_into(js_str: &JsString, dst: &mut [u8]) -> (usize, usize) {
    match js_str.as_str().variant() {
        JsStrVariant::Latin1(latin1) => encode_latin1_into(latin1, dst),
        JsStrVariant::Utf16(u16s) => encode_utf16_into(u16s, dst),
    }
}

#[inline]
fn alloc_encode_into_result(read: usize, written: usize, cx: &mut Context) -> JsResult<JsValue> {
    let proto = cx.intrinsics().constructors().object().prototype();
    let cached = crate::shared(cx).encode_into_template.borrow().clone();
    if let Some(tpl) = cached
        && let Some(out) = JsObject::alloc_two_usize_from_template(&tpl, &proto, read, written, cx)
    {
        return Ok(out.into());
    }
    // Must use a shared-shape ordinary object (`crate::native::object`), never a unique dictionary
    // shape (`with_object_proto_in`), so `alloc_two_usize_from_template` succeeds and callers hit
    // monomorphic property ICs on `.read` / `.written`.
    let tpl = crate::native::object(cx);
    tpl.set(js_string!("read"), 0, false, cx)?;
    tpl.set(js_string!("written"), 0, false, cx)?;
    if let Some(out) = JsObject::alloc_two_usize_from_template(&tpl, &proto, read, written, cx) {
        *crate::shared(cx).encode_into_template.borrow_mut() = Some(tpl);
        return Ok(out.into());
    }
    let out = crate::native::object(cx);
    out.set(js_string!("read"), read, false, cx)?;
    out.set(js_string!("written"), written, false, cx)?;
    Ok(out.into())
}

fn encoder_methods(context: &mut Context, prototype: &JsObject) -> JsResult<()> {
    let encoder = prototype;
    let encode = function(context, "encode", 1, |_, args, cx| {
        let input = arg(args, 0);
        if input.is_undefined() {
            return uint8(cx, &[]);
        }
        let js_str = match input.as_string() {
            Some(s) => s,
            None => input.to_string(cx)?,
        };
        match js_str.as_str().variant() {
            JsStrVariant::Latin1(latin1) => {
                let mut buf = AlignedVec::<u8>::with_capacity(0, latin1.len() * 2);
                buf.resize(latin1.len() * 2, 0);
                let (_, written) = encode_latin1_into(latin1, &mut buf);
                buf.truncate(written);
                Ok(uint8_array_from_aligned(cx, buf)?.into())
            }
            JsStrVariant::Utf16(u16s) => {
                let mut buf = AlignedVec::<u8>::with_capacity(0, u16s.len() * 3);
                buf.resize(u16s.len() * 3, 0);
                let (_, written) = encode_utf16_into(u16s, &mut buf);
                buf.truncate(written);
                Ok(uint8_array_from_aligned(cx, buf)?.into())
            }
        }
    });
    encoder.set(js_string!("encode"), encode, false, context)?;
    let encode_into = function(context, "encodeInto", 2, |_, args, cx| {
        let input = arg(args, 0);
        let js_str = match input.as_string() {
            Some(s) => s,
            None => input.to_string(cx)?,
        };
        let target_val = arg(args, 1);
        let target_obj = target_val
            .as_object()
            .ok_or_else(|| type_error("encodeInto: the destination is not a Uint8Array"))?;
        match target_obj.with_uint8_array_bytes_mut(|dst| encode_js_str_into(&js_str, dst)) {
            Some(Some((read, written))) => alloc_encode_into_result(read, written, cx),
            None => Err(type_error(
                "encodeInto: the destination is not a Uint8Array",
            )),
            Some(None) => {
                // SharedArrayBuffer-backed Uint8Array fallback.
                let target = JsUint8Array::from_object(target_obj)
                    .map_err(|_| type_error("encodeInto: the destination is not a Uint8Array"))?;
                let room = target.byte_length(cx)?;
                let mut tmp = vec![0u8; room];
                let (read, written) = encode_js_str_into(&js_str, &mut tmp);
                for (idx, &byte) in tmp[..written].iter().enumerate() {
                    target.set(idx, byte, true, cx)?;
                }
                alloc_encode_into_result(read, written, cx)
            }
        }
    });
    encoder.set(js_string!("encodeInto"), encode_into, false, context)?;
    Ok(())
}

/// Gives `constructor` a prototype of its own, with `methods` on it.
fn with_prototype(
    context: &mut Context,
    constructor: &JsObject,
    methods: fn(&mut Context, &JsObject) -> JsResult<()>,
) -> JsResult<()> {
    let prototype = crate::native::prototype_object(context, None);
    methods(context, &prototype)?;
    prototype.define_property_or_throw(
        js_string!("constructor"),
        boa_engine::property::PropertyDescriptor::builder()
            .value(constructor.clone())
            .writable(true)
            .enumerable(false)
            .configurable(true),
        context,
    )?;
    constructor.define_property_or_throw(
        js_string!("prototype"),
        boa_engine::property::PropertyDescriptor::builder()
            .value(prototype)
            .writable(false)
            .enumerable(false)
            .configurable(false),
        context,
    )?;
    Ok(())
}

// ─── Buffer ─────────────────────────────────────────────────────────────────────────────────

/// A `Uint8Array` of `bytes`, made a `Buffer` (see `crate::buffer`).
pub(crate) fn make_buffer(context: &mut Context, bytes: Vec<u8>) -> JsResult<JsValue> {
    crate::buffer::make(context, bytes)
}

pub(crate) fn install(context: &mut Context) -> JsResult<()> {
    for (name, f) in [("atob", atob as NativeFunctionPointer), ("btoa", btoa)] {
        context.register_global_callable(
            JsString::from(name),
            1,
            NativeFunction::from_fn_ptr(f),
        )?;
    }
    let encoder = constructor(context, "TextEncoder", 0, construct_encoder);
    with_prototype(context, &encoder, encoder_methods)?;
    context.register_global_property(
        js_string!("TextEncoder"),
        encoder,
        Attribute::WRITABLE | Attribute::CONFIGURABLE,
    )?;
    let decoder = constructor(context, "TextDecoder", 0, construct_decoder);
    with_prototype(context, &decoder, decoder_methods)?;
    context.register_global_property(
        js_string!("TextDecoder"),
        decoder,
        Attribute::WRITABLE | Attribute::CONFIGURABLE,
    )?;

    #[cfg(feature = "native-http")]
    {
        crate::buffer::install(context)?;
        crate::native::keep_buffer_class(context)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_urls_decode_as_the_standard_says() {
        let parse = |s: &str| data_url(&url::Url::parse(s).unwrap()).unwrap();
        assert_eq!(
            parse("data:,Hello%2C%20World"),
            (
                "text/plain;charset=US-ASCII".into(),
                b"Hello, World".to_vec()
            )
        );
        assert_eq!(
            parse("data:text/plain;base64,SGVsbG8=#frag"),
            ("text/plain".into(), b"Hello".to_vec())
        );
        assert_eq!(
            parse("data:;charset=utf-8,x"),
            ("text/plain;charset=utf-8".into(), b"x".to_vec())
        );
        assert!(data_url(&url::Url::parse("data:;base64,%%%").unwrap()).is_err());
        // Forgiving-base64: white space goes, padding is whole or none, `-_` are not base64.
        assert_eq!(parse("data:;base64,SGV s bG8").1, b"Hello");
        for bad in [
            "data:;base64,SGVsbG8==",
            "data:;base64,SGVsb",
            "data:;base64,-_8=",
        ] {
            assert!(data_url(&url::Url::parse(bad).unwrap()).is_err(), "{bad}");
        }
        assert_eq!(
            data_url_strict(&url::Url::parse("data:;base64,-_8=").unwrap())
                .unwrap()
                .1,
            [0xfb, 0xff]
        );
    }

    #[test]
    fn the_strict_reading_refuses_only_a_stray_percent() {
        let parse = |s: &str| data_url_strict(&url::Url::parse(s).unwrap()).unwrap().1;
        // The fragment is no part of it, the query is, and `base64` is any case.
        assert_eq!(parse("data:text/javascript;BASE64,SGk=#frag"), b"Hi");
        assert_eq!(parse("data:,a?b=1#c"), b"a?b=1");
        // `%+1` is not an escape: the strict reading refuses it, the standard's keeps it.
        assert!(data_url_strict(&url::Url::parse("data:,%+1").unwrap()).is_err());
        assert_eq!(
            data_url(&url::Url::parse("data:,%+1").unwrap()).unwrap().1,
            b"%+1"
        );
    }

    #[test]
    fn only_a_data_url_is_one() {
        for other in ["https://h/a,b.js", "a:", "file:///x,y"] {
            assert!(
                data_url(&url::Url::parse(other).unwrap()).is_err(),
                "{other}"
            );
            assert!(
                data_url_strict(&url::Url::parse(other).unwrap()).is_err(),
                "{other}"
            );
        }
    }

    #[test]
    fn base64_reads_both_alphabets_and_round_trips() {
        assert_eq!(base64(b"hello, world", false), "aGVsbG8sIHdvcmxk");
        assert_eq!(base64(&[0xfb, 0xff], false), "+/8=");
        assert_eq!(base64(&[0xfb, 0xff], true), "-_8");
        assert_eq!(unbase64("-_8").unwrap(), [0xfb, 0xff]);
        assert_eq!(unbase64("aGVs bG8=\n").unwrap(), b"hello");
        assert!(unbase64("not*base64").is_none());
    }

    #[test]
    fn hex_formats_all_byte_values() {
        assert_eq!(hex(&[]), "");
        assert_eq!(
            hex(&[0x00, 0x09, 0x0a, 0x7f, 0x80, 0xfe, 0xff]),
            "00090a7f80feff"
        );
    }
}

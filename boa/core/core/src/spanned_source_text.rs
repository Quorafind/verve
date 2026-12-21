use std::{
    cell::{OnceCell, RefCell},
    rc::Rc,
};

use boa_ast::LinearSpan;
use boa_heap::Trace;

use crate::{JsString, string::JsStr};

const DIGEST_K: u64 = 0x517c_c1b7_2722_0a95;
const DIGEST_SEED: u64 = 0xcbf2_9ce4_8422_2325;
struct SourceDigest {
    hash: u64,
    len: usize,
    pending: [u16; 4],
    pending_len: usize,
}

impl SourceDigest {
    const fn new() -> Self {
        Self {
            hash: DIGEST_SEED,
            len: 0,
            pending: [0; 4],
            pending_len: 0,
        }
    }

    #[inline]
    const fn push_word(&mut self, word: u64) {
        self.hash = (self.hash.rotate_left(5) ^ word).wrapping_mul(DIGEST_K);
    }

    #[inline]
    fn push_u16(&mut self, unit: u16) {
        self.pending[self.pending_len] = unit;
        self.pending_len += 1;
        self.len += 1;
        if self.pending_len == 4 {
            let word = u64::from(self.pending[0])
                | (u64::from(self.pending[1]) << 16)
                | (u64::from(self.pending[2]) << 32)
                | (u64::from(self.pending[3]) << 48);
            self.push_word(word);
            self.pending_len = 0;
        }
    }

    fn finish(mut self) -> (usize, u64) {
        for i in 0..self.pending_len {
            self.hash =
                (self.hash.rotate_left(5) ^ u64::from(self.pending[i])).wrapping_mul(DIGEST_K);
        }
        self.hash = (self.hash.rotate_left(5) ^ (self.len as u64)).wrapping_mul(DIGEST_K);
        (self.len, self.hash)
    }
}

/// Computes `(utf16_len, digest)` over a UTF-16 slice.
pub(crate) fn source_digest_u16(units: &[u16]) -> (usize, u64) {
    let mut hash = DIGEST_SEED;
    let mut chunks = units.chunks_exact(4);
    for chunk in &mut chunks {
        let word = u64::from(chunk[0])
            | (u64::from(chunk[1]) << 16)
            | (u64::from(chunk[2]) << 32)
            | (u64::from(chunk[3]) << 48);
        hash = (hash.rotate_left(5) ^ word).wrapping_mul(DIGEST_K);
    }
    for unit in chunks.remainder() {
        hash = (hash.rotate_left(5) ^ u64::from(*unit)).wrapping_mul(DIGEST_K);
    }
    hash = (hash.rotate_left(5) ^ (units.len() as u64)).wrapping_mul(DIGEST_K);
    (units.len(), hash)
}

/// Computes `(utf16_len, digest)` directly from UTF-8 without allocating a UTF-16 buffer,
/// producing the exact same result as [`source_digest_u16`] on `s.encode_utf16()`.
pub(crate) fn source_digest_utf8(s: &str) -> (usize, u64) {
    let bytes = s.as_bytes();
    if bytes.is_ascii() {
        let mut hash = DIGEST_SEED;
        let mut chunks = bytes.chunks_exact(4);
        for chunk in &mut chunks {
            let word = u64::from(chunk[0])
                | (u64::from(chunk[1]) << 16)
                | (u64::from(chunk[2]) << 32)
                | (u64::from(chunk[3]) << 48);
            hash = (hash.rotate_left(5) ^ word).wrapping_mul(DIGEST_K);
        }
        for &byte in chunks.remainder() {
            hash = (hash.rotate_left(5) ^ u64::from(byte)).wrapping_mul(DIGEST_K);
        }
        hash = (hash.rotate_left(5) ^ (bytes.len() as u64)).wrapping_mul(DIGEST_K);
        return (bytes.len(), hash);
    }
    let mut state = SourceDigest::new();
    let mut i = 0;
    let len = bytes.len();
    while i < len {
        if state.pending_len == 0 && i + 4 <= len {
            let chunk = [bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]];
            if (u32::from_ne_bytes(chunk) & 0x8080_8080) == 0 {
                let word = u64::from(chunk[0])
                    | (u64::from(chunk[1]) << 16)
                    | (u64::from(chunk[2]) << 32)
                    | (u64::from(chunk[3]) << 48);
                state.push_word(word);
                state.len += 4;
                i += 4;
                continue;
            }
        }
        let b = bytes[i];
        if b < 0x80 {
            state.push_u16(u16::from(b));
            i += 1;
        } else {
            let ch = s[i..].chars().next().expect("valid UTF-8");
            let mut buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                state.push_u16(*unit);
            }
            i += ch.len_utf8();
        }
    }
    state.finish()
}
/// How many UTF-16 code units apart [`Utf16Seek`] marks a UTF-8 source.
const SEEK_STRIDE: usize = 2048;

/// Where slicing a UTF-8 source by UTF-16 positions starts scanning, so a slice costs its own
/// length and not the length of the source before it: `Function.prototype.toString` on a
/// function near the end of a 1.7 MB bundle otherwise walked the whole bundle on every call.
struct Utf16Seek {
    /// The source is all ASCII, so a code unit's index is its byte's.
    ascii: bool,
    /// `(code unit, byte)` of the first character that starts at or after each multiple of
    /// [`SEEK_STRIDE`] code units, ascending.
    marks: Vec<(usize, usize)>,
}

impl Utf16Seek {
    fn new(text: &str) -> Self {
        if text.is_ascii() {
            return Self {
                ascii: true,
                marks: Vec::new(),
            };
        }
        let mut marks = Vec::with_capacity(text.len() / SEEK_STRIDE + 1);
        let (mut unit, mut next) = (0, SEEK_STRIDE);
        for (byte, ch) in text.char_indices() {
            if unit >= next {
                marks.push((unit, byte));
                next = unit + SEEK_STRIDE;
            }
            unit += ch.len_utf16();
        }
        Self {
            ascii: false,
            marks,
        }
    }

    /// The `(byte, code unit)` of the last mark at or before code unit `start`.
    fn before(&self, start: usize) -> (usize, usize) {
        match self.marks.partition_point(|&(unit, _)| unit <= start) {
            0 => (0, 0),
            i => (self.marks[i - 1].1, self.marks[i - 1].0),
        }
    }
}

struct Inner {
    /// Original UTF-8 source text when constructed lazily (e.g. from code cache),
    /// converted to UTF-16 only on demand and released once UTF-16 is materialized.
    utf8: RefCell<Option<Box<str>>>,
    utf16: OnceCell<boa_ast::SourceText>,
    /// Built on the first slice of `utf8`.
    seek: OnceCell<Utf16Seek>,
}

impl Inner {
    fn new(source_text: boa_ast::SourceText) -> Self {
        Self {
            utf8: RefCell::new(None),
            utf16: OnceCell::from(source_text),
            seek: OnceCell::new(),
        }
    }

    fn from_utf8(source: &str) -> Self {
        Self {
            utf8: RefCell::new(Some(Box::from(source))),
            utf16: OnceCell::new(),
            seek: OnceCell::new(),
        }
    }

    #[inline]
    fn utf16(&self) -> &boa_ast::SourceText {
        self.utf16.get_or_init(|| {
            // Release the UTF-8 copy as soon as UTF-16 is materialized so both encodings never
            // stay resident simultaneously.
            let units = self
                .utf8
                .borrow_mut()
                .take()
                .map_or_else(Vec::new, |s| s.encode_utf16().collect());
            boa_ast::SourceText::from_code_units(units)
        })
    }
}
#[derive(Default, Trace, Clone)]
pub(crate) struct SourceText {
    #[boa_heap(ignore)]
    source_text: Option<Rc<Inner>>,
}

impl SourceText {
    #[must_use]
    pub(crate) fn new(source_text: boa_ast::SourceText) -> Self {
        Self {
            source_text: Some(Rc::new(Inner::new(source_text))),
        }
    }

    /// Creates a `SourceText` from UTF-8 without eagerly allocating or transcoding to UTF-16.
    #[must_use]
    pub(crate) fn from_utf8(source: &str) -> Self {
        Self {
            source_text: Some(Rc::new(Inner::from_utf8(source))),
        }
    }

    fn new_empty() -> Self {
        Self { source_text: None }
    }

    #[inline]
    fn inner(&self) -> Option<&boa_ast::SourceText> {
        self.source_text.as_ref().map(|x| x.utf16())
    }

    fn is_empty(&self) -> bool {
        self.source_text.is_none()
    }

    /// The source text's code units (materializing UTF-16 on demand if backed by UTF-8).
    #[cfg(test)]
    pub(crate) fn code_points(&self) -> Option<&[u16]> {
        self.inner()
            .map(|text| text.get_code_points_from_pos(boa_ast::LinearPosition::new(0)))
    }

    /// Computes `(utf16_len, digest)` without forcing UTF-16 materialization when backed by UTF-8.
    pub(crate) fn len_and_digest(&self) -> (usize, u64) {
        let Some(inner) = self.source_text.as_deref() else {
            return source_digest_u16(&[]);
        };
        if let Some(utf16) = inner.utf16.get() {
            let units = utf16.get_code_points_from_pos(boa_ast::LinearPosition::new(0));
            return source_digest_u16(units);
        }
        let utf8 = inner.utf8.borrow();
        source_digest_utf8(utf8.as_deref().unwrap_or(""))
    }

    /// Returns the full source text as an owned UTF-8 string without forcing UTF-16
    /// materialization when still backed lazily by UTF-8.
    pub(crate) fn to_utf8_string(&self) -> String {
        let Some(inner) = self.source_text.as_deref() else {
            return String::new();
        };
        if let Some(utf16) = inner.utf16.get() {
            let units = utf16.get_code_points_from_pos(boa_ast::LinearPosition::new(0));
            return String::from_utf16_lossy(units);
        }
        inner
            .utf8
            .borrow()
            .as_deref()
            .map(str::to_owned)
            .unwrap_or_default()
    }
}

/// Contains pointer to source code and span of the object.
#[derive(Default, Clone)]
pub struct SpannedSourceText {
    source_text: SourceText,
    span: Option<LinearSpan>,
}

impl SpannedSourceText {
    pub(crate) fn new(source_text: SourceText, span: Option<LinearSpan>) -> Self {
        Self { source_text, span }
    }

    pub(crate) fn new_source_only(source_text: SourceText) -> Self {
        Self {
            source_text,
            span: None,
        }
    }

    pub(crate) fn new_empty() -> Self {
        Self {
            source_text: SourceText::new_empty(),
            span: None,
        }
    }

    /// Creates new [`SpannedSourceText`] with the same [`SourceText`] but without its span.
    pub(crate) fn clone_only_source(&self) -> Self {
        Self {
            source_text: self.source_text.clone(),
            span: None,
        }
    }

    /// Returns the [`SourceText`].
    #[must_use]
    pub(crate) fn source_text(&self) -> SourceText {
        self.source_text.clone()
    }

    /// The span of the source text this is.
    pub(crate) const fn span(&self) -> Option<LinearSpan> {
        self.span
    }

    /// Test if the span is empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        let span_is_empty = if let Some(x) = self.span {
            x.is_empty()
        } else {
            true
        };
        span_is_empty || self.source_text.is_empty()
    }

    /// Gets inner code points.
    #[must_use]
    pub fn to_code_points(&self) -> Option<&[u16]> {
        if let (Some(source_text), Some(span)) = (self.source_text.inner(), self.span) {
            Some(source_text.get_code_points_from_span(span))
        } else {
            None
        }
    }

    /// Returns the spanned source text as a [`JsString`] without forcing UTF-16 materialization
    /// of the whole source file when backed lazily by UTF-8.
    #[must_use]
    pub fn to_js_string(&self) -> Option<JsString> {
        let span = self.span?;
        let inner = self.source_text.source_text.as_deref()?;
        if let Some(utf16) = inner.utf16.get() {
            return Some(JsString::from(utf16.get_code_points_from_span(span)));
        }
        let utf8_guard = inner.utf8.borrow();
        let utf8 = utf8_guard.as_deref()?;
        let seek = inner.seek.get_or_init(|| Utf16Seek::new(utf8));
        Some(slice_utf8_by_utf16_span(
            utf8,
            seek,
            span.start().pos(),
            span.end().pos(),
        ))
    }

    /// 以零拷贝方式向闭包暴露当前 span 对应的 UTF-8 切片（仅当底层为惰性 UTF-8 源码且边界
    /// 不切分 UTF-16 代理对时返回 `Some`），供懒编译路径直接解析函数体而避免构造临时字符串拷贝。
    pub(crate) fn with_utf8_slice<R>(&self, f: impl FnOnce(&str) -> R) -> Option<R> {
        let span = self.span?;
        let inner = self.source_text.source_text.as_deref()?;
        if inner.utf16.get().is_some() {
            return None;
        }
        let utf8_guard = inner.utf8.borrow();
        let utf8 = utf8_guard.as_deref()?;
        let seek = inner.seek.get_or_init(|| Utf16Seek::new(utf8));
        let (slice, _) =
            utf8_slice_by_utf16_span(utf8, seek, span.start().pos(), span.end().pos())?;
        Some(f(slice))
    }
}

/// 定位 UTF-8 字符串中对应 UTF-16 码元区间 `[start, end)` 的子切片及其是否纯 ASCII；
/// 当 `start` 或 `end` 切分了 UTF-16 代理对时返回 `None`，由调用方回退到按 UTF-16 码元拼接。
fn utf8_slice_by_utf16_span<'a>(
    text: &'a str,
    seek: &Utf16Seek,
    start: usize,
    end: usize,
) -> Option<(&'a str, bool)> {
    if start >= end {
        return Some(("", true));
    }
    let bytes = text.as_bytes();
    if seek.ascii {
        let end = end.min(bytes.len());
        let start = start.min(end);
        return Some((&text[start..end], true));
    }
    let (mut byte_idx, mut u16_pos) = seek.before(start);
    let len = bytes.len();
    // Skip forward to `start` (accelerating ASCII runs 8 bytes at a time).
    while byte_idx < len && u16_pos < start {
        if start - u16_pos >= 8 && byte_idx + 8 <= len {
            let chunk = u64::from_ne_bytes([
                bytes[byte_idx],
                bytes[byte_idx + 1],
                bytes[byte_idx + 2],
                bytes[byte_idx + 3],
                bytes[byte_idx + 4],
                bytes[byte_idx + 5],
                bytes[byte_idx + 6],
                bytes[byte_idx + 7],
            ]);
            if (chunk & 0x8080_8080_8080_8080) == 0 {
                byte_idx += 8;
                u16_pos += 8;
                continue;
            }
        }
        let b = bytes[byte_idx];
        if b < 0x80 {
            byte_idx += 1;
            u16_pos += 1;
        } else {
            let ch = text[byte_idx..].chars().next().expect("valid UTF-8");
            let u16_len = ch.len_utf16();
            if u16_pos + u16_len > start {
                return None;
            }
            byte_idx += ch.len_utf8();
            u16_pos += u16_len;
        }
    }
    if byte_idx >= len {
        return Some(("", true));
    }
    let slice_start = byte_idx;
    let mut ascii_only = true;
    while byte_idx < len && u16_pos < end {
        if end - u16_pos >= 8 && byte_idx + 8 <= len {
            let chunk = u64::from_ne_bytes([
                bytes[byte_idx],
                bytes[byte_idx + 1],
                bytes[byte_idx + 2],
                bytes[byte_idx + 3],
                bytes[byte_idx + 4],
                bytes[byte_idx + 5],
                bytes[byte_idx + 6],
                bytes[byte_idx + 7],
            ]);
            if (chunk & 0x8080_8080_8080_8080) == 0 {
                byte_idx += 8;
                u16_pos += 8;
                continue;
            }
        }
        let b = bytes[byte_idx];
        if b < 0x80 {
            byte_idx += 1;
            u16_pos += 1;
        } else {
            ascii_only = false;
            let ch = text[byte_idx..].chars().next().expect("valid UTF-8");
            let u16_len = ch.len_utf16();
            if u16_pos + u16_len > end {
                return None;
            }
            byte_idx += ch.len_utf8();
            u16_pos += u16_len;
        }
    }
    Some((&text[slice_start..byte_idx], ascii_only))
}

/// Extracts the UTF-16 code-unit range `[start, end)` from a UTF-8 string without allocating
/// a full UTF-16 copy of `text`, scanning from the mark of `seek` (built over `text`) before it.
fn slice_utf8_by_utf16_span(text: &str, seek: &Utf16Seek, start: usize, end: usize) -> JsString {
    if let Some((slice, ascii_only)) = utf8_slice_by_utf16_span(text, seek, start, end) {
        return if slice.is_empty() {
            JsString::default()
        } else if ascii_only {
            JsString::from(JsStr::latin1(slice.as_bytes()))
        } else {
            JsString::from(slice)
        };
    }
    let (byte_idx, u16_pos) = seek.before(start);
    slice_utf8_by_utf16_units(text, byte_idx, u16_pos, start, end)
}

fn slice_utf8_by_utf16_units(
    text: &str,
    mut byte_idx: usize,
    mut u16_pos: usize,
    start: usize,
    end: usize,
) -> JsString {
    let mut units = Vec::with_capacity(end.saturating_sub(start));
    let mut buf = [0u16; 2];
    while byte_idx < text.len() && u16_pos < end {
        let ch = text[byte_idx..].chars().next().expect("valid UTF-8");
        for unit in ch.encode_utf16(&mut buf) {
            if u16_pos >= start && u16_pos < end {
                units.push(*unit);
            }
            u16_pos += 1;
        }
        byte_idx += ch.len_utf8();
    }
    JsString::from(&units[..])
}

impl std::fmt::Debug for SpannedSourceText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceTextSpanned").finish()
    }
}
impl std::fmt::Debug for SourceText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceTextInner").finish()
    }
}
#[cfg(test)]
mod tests {
    use boa_ast::{LinearPosition, LinearSpan};

    use super::{SourceText, SpannedSourceText};

    #[test]
    fn to_js_string_slices_utf8_without_materializing_utf16() {
        let src =
            "const prefix = '你好😀世界'; function demo(a, b) { return '🎉' + a + b; } // tail";
        let expected_u16: Vec<u16> = src.encode_utf16().collect();
        let source_text = SourceText::from_utf8(src);

        // Slice across ASCII, CJK, emoji surrogate pairs, and even mid-surrogate boundaries.
        let ranges = [
            (0, 5),
            (15, 22),
            (24, expected_u16.len() - 8),
            (18, 20), // splits '😀'
            (19, 21), // starts on low surrogate of '😀'
            (0, expected_u16.len()),
            (10, 10),
        ];
        for (start, end) in ranges {
            let span = LinearSpan::new(LinearPosition::new(start), LinearPosition::new(end));
            let spanned = SpannedSourceText::new(source_text.clone(), Some(span));
            let got = spanned.to_js_string().expect("non-empty source");
            let got_units: Vec<u16> = got.iter().collect();
            assert_eq!(got_units, &expected_u16[start..end], "range {start}..{end}");
            // Must NOT have materialized the whole UTF-16 buffer.
            assert!(
                source_text
                    .source_text
                    .as_deref()
                    .expect("inner")
                    .utf16
                    .get()
                    .is_none()
            );
        }
    }

    #[test]
    fn slices_of_a_long_source_start_from_the_nearest_mark() {
        // Many strides of ASCII, CJK and surrogate pairs, so marks land in every kind of run.
        let mut src = String::new();
        for i in 0..3000 {
            src.push_str(&format!("function f{i}() {{ return '值{i}😀'; }}\n"));
        }
        let expected: Vec<u16> = src.encode_utf16().collect();
        let source_text = SourceText::from_utf8(&src);
        let stride = super::SEEK_STRIDE;
        let mut ranges = vec![(0, 7), (expected.len() - 9, expected.len())];
        for k in 1..expected.len() / stride {
            for start in [k * stride - 3, k * stride - 1, k * stride, k * stride + 1] {
                ranges.push((start, (start + 41).min(expected.len())));
            }
        }
        for (start, end) in ranges {
            let span = LinearSpan::new(LinearPosition::new(start), LinearPosition::new(end));
            let got: Vec<u16> = SpannedSourceText::new(source_text.clone(), Some(span))
                .to_js_string()
                .expect("non-empty source")
                .iter()
                .collect();
            assert_eq!(got, &expected[start..end], "range {start}..{end}");
        }
        let inner = source_text.source_text.as_deref().expect("inner");
        assert!(inner.utf16.get().is_none());
        let seek = inner.seek.get().expect("built on the first slice");
        assert!(!seek.ascii && seek.marks.len() >= expected.len() / stride - 1);
    }

    #[test]
    fn materializing_utf16_releases_utf8_copy_and_preserves_queries() {
        let src = "function greet() { return '你好😀'; }";
        let source_text = SourceText::from_utf8(src);
        let digest_before = source_text.len_and_digest();

        // Reading UTF-8 directly must not materialize UTF-16.
        assert_eq!(source_text.to_utf8_string(), src);
        let inner = source_text.source_text.as_deref().expect("inner");
        assert!(inner.utf16.get().is_none());
        assert!(inner.utf8.borrow().is_some());

        // Materializing UTF-16 must immediately release the UTF-8 copy.
        let units = source_text.code_points().expect("utf16 units");
        let expected: Vec<u16> = src.encode_utf16().collect();
        assert_eq!(units, expected.as_slice());
        assert!(
            inner.utf8.borrow().is_none(),
            "UTF-8 buffer must be dropped once UTF-16 is materialized"
        );
        assert_eq!(source_text.len_and_digest(), digest_before);
        assert_eq!(source_text.to_utf8_string(), src);

        let span = LinearSpan::new(LinearPosition::new(0), LinearPosition::new(expected.len()));
        let spanned = SpannedSourceText::new(source_text, Some(span));
        let got: Vec<u16> = spanned.to_js_string().expect("js string").iter().collect();
        assert_eq!(got, expected);
    }

    #[test]
    fn with_utf8_slice_borrows_ascii_cjk_and_falls_back_on_split_surrogate() {
        let src = "const tag = '你好😀世界'; function body(x) { return x + 1; }";
        let expected_u16: Vec<u16> = src.encode_utf16().collect();
        let source_text = SourceText::from_utf8(src);

        // Pure ASCII slice and CJK + whole surrogate pair slice borrow directly from UTF-8.
        let body_start = src.find("function").unwrap();
        let body_start_u16 = src[..body_start].encode_utf16().count();
        let body_span = LinearSpan::new(
            LinearPosition::new(body_start_u16),
            LinearPosition::new(expected_u16.len()),
        );
        let body_got = SpannedSourceText::new(source_text.clone(), Some(body_span))
            .with_utf8_slice(str::to_owned)
            .expect("whole UTF-8 slice");
        assert_eq!(body_got, "function body(x) { return x + 1; }");

        let cjk_span = LinearSpan::new(LinearPosition::new(13), LinearPosition::new(19));
        let cjk_got = SpannedSourceText::new(source_text.clone(), Some(cjk_span))
            .with_utf8_slice(str::to_owned)
            .expect("CJK + emoji slice");
        assert_eq!(cjk_got, "你好😀世界");

        // Splitting a surrogate pair returns `None` so callers fall back to UTF-16 slicing.
        let split_span = LinearSpan::new(LinearPosition::new(15), LinearPosition::new(16));
        assert!(
            SpannedSourceText::new(source_text.clone(), Some(split_span))
                .with_utf8_slice(str::to_owned)
                .is_none()
        );

        // Still backed lazily by UTF-8 (no UTF-16 materialization happened).
        assert!(
            source_text
                .source_text
                .as_deref()
                .expect("inner")
                .utf16
                .get()
                .is_none()
        );
    }
}

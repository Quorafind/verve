use std::{cell::OnceCell, rc::Rc};

use boa_ast::LinearSpan;
use boa_gc::{Finalize, Trace};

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

struct Inner {
    /// Original UTF-8 source text when constructed lazily (e.g. from code cache),
    /// converted to UTF-16 only on demand (e.g. `Function.prototype.toString()`).
    utf8: Option<Box<str>>,
    utf16: OnceCell<boa_ast::SourceText>,
}

impl Inner {
    fn new(source_text: boa_ast::SourceText) -> Self {
        Self {
            utf8: None,
            utf16: OnceCell::from(source_text),
        }
    }

    fn from_utf8(source: &str) -> Self {
        Self {
            utf8: Some(Box::from(source)),
            utf16: OnceCell::new(),
        }
    }

    #[inline]
    fn utf16(&self) -> &boa_ast::SourceText {
        self.utf16.get_or_init(|| {
            let units = self
                .utf8
                .as_deref()
                .map_or_else(Vec::new, |s| s.encode_utf16().collect());
            boa_ast::SourceText::from_code_units(units)
        })
    }
}

#[derive(Default, Trace, Finalize, Clone)]
pub(crate) struct SourceText {
    #[unsafe_ignore_trace]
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
        source_digest_utf8(inner.utf8.as_deref().unwrap_or(""))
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

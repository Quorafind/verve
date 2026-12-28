//! Dual-backend regular expression matcher (`boa_regex` R1 VM + lazy R2 x86-64 JIT, with
//! zero-regression `regress` fallback) and Latin-1 subject widening cache.
//!
//! Patterns are always syntax-validated by `regress` first so every `SyntaxError` and Annex B
//! leniency matches ECMA-262 verbatim. Patterns in the semantics-equivalent non-Unicode subset
//! execute on `boa_regex` directly over Latin-1 or UTF-16 buffers and lazily compile to W^X
//! x86-64 machine code on their second invocation under a per-thread 32-`MiB` budget.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use std::cell::{Cell, OnceCell, RefCell};
use std::ops::Range;
use std::rc::Rc;

use boa_masm::exec::{CodeLimits, LiveCode};
use boa_parser::lexer::regex::RegExpFlags;
use boa_regex::{CompiledRegex, DEFAULT_MAX_STEPS, Flags as BoaFlags, JitRegex};
use thin_vec::ThinVec;

use crate::{
    JsNativeError, JsResult, JsString, JsValue,
    string::{CodePoint, CommonJsStringBuilder, JsStrVariant, Latin1JsStringBuilder},
};

use super::advance_string_index;

/// Per-thread executable memory ceiling for lazily JIT-compiled regular expressions (32 `MiB`).
const REGEX_JIT_BUDGET_BYTES: usize = 32 * 1024 * 1024;
/// Invocation count on a `Fast` matcher that triggers lazy R2 x86-64 JIT compilation.
const REGEX_JIT_HIT_THRESHOLD: u8 = 2;
/// Maximum Latin-1 subject length widened on the stack instead of heap `Rc<[u16]>` + TLS.
const STACK_WIDEN_MAX: usize = 128;

thread_local! {
    /// Per-thread W^X executable code pool shared across all lazily JIT-compiled regexes.
    static REGEX_LIVE_CODE: Rc<LiveCode> = Rc::new(LiveCode::new(CodeLimits {
        max_live_bytes: REGEX_JIT_BUDGET_BYTES,
        max_total_bytes: usize::MAX,
    }));

    /// The last Latin-1 string given to `regress` as UTF-16 code units, with the string it was
    /// widened from. Kept for the matches of one scan; [`ReleaseWidened`] drops it at the end.
    pub(super) static WIDENED: RefCell<Option<(JsString, Rc<[u16]>)>> = const { RefCell::new(None) };
}

/// Drops the widened Latin-1 subject when the `regress` scan that needed it ends.
#[doc(hidden)]
#[allow(missing_docs)]
#[derive(Debug)]
pub struct ReleaseWidened;

/// Returns `true` if a thread-local widened Latin-1 subject is currently cached for `regress`.
#[doc(hidden)]
#[must_use]
pub fn has_widened_subject() -> bool {
    WIDENED.with_borrow(Option::is_some)
}

impl ReleaseWidened {
    /// Releases at the end of the block, or keeps the widening for the next `exec` when `keep`
    /// is set (for example, a sticky probe of `@@split` or an ongoing global `regress` scan).
    #[doc(hidden)]
    #[allow(missing_docs)]
    pub fn unless(keep: bool) -> Option<Self> {
        if keep { None } else { Some(Self) }
    }
}

impl Drop for ReleaseWidened {
    fn drop(&mut self) {
        WIDENED.with_borrow_mut(Option::take);
    }
}

/// Outcome of [`CompiledMatcher::find_range_fast`].
#[cfg(feature = "jit")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FastMatchRange {
    /// R2 JIT matched the half-open code-unit range `(start, end)`.
    Matched(usize, usize),
    /// R2 JIT definitively reported no match.
    NoMatch,
    /// Caller must run the general matcher path (unwarmed VM, `regress`, or step limit).
    Fallback,
}

/// Lightweight unified match result produced by either `boa_regex` (`Fast`) or `regress`.
#[doc(hidden)]
#[allow(missing_docs)]
#[derive(Debug, Clone)]
pub enum RegexMatch {
    Fast(boa_regex::Match),
    Regress(regress::Match),
}

impl RegexMatch {
    /// Start code-unit index of the whole match.
    #[inline]
    pub fn start(&self) -> usize {
        match self {
            Self::Fast(m) => m.range.0,
            Self::Regress(m) => m.start(),
        }
    }

    /// End code-unit index of the whole match.
    #[inline]
    pub fn end(&self) -> usize {
        match self {
            Self::Fast(m) => m.range.1,
            Self::Regress(m) => m.end(),
        }
    }

    /// Half-open code-unit range of the whole match.
    #[inline]
    pub fn range(&self) -> Range<usize> {
        self.start()..self.end()
    }

    /// Number of 1-based capturing groups in the compiled pattern.
    #[inline]
    pub fn captures_len(&self) -> usize {
        match self {
            Self::Fast(m) => m.captures.len(),
            Self::Regress(m) => m.captures.len(),
        }
    }

    /// Range of capturing group `index` (`0` for whole match, `1..=N` for captures).
    #[inline]
    pub fn group(&self, index: usize) -> Option<Range<usize>> {
        match self {
            Self::Fast(m) => m.group(index).map(|(s, e)| s..e),
            Self::Regress(m) => m.group(index),
        }
    }

    /// Returns `true` if the pattern defines at least one named capturing group.
    #[inline]
    pub fn has_named_groups(&self) -> bool {
        match self {
            Self::Fast(_) => false,
            Self::Regress(m) => m.named_groups().len() != 0,
        }
    }

    /// Invokes `f` for each `(name, range)` pair of named capturing groups.
    pub fn try_for_each_named_group<E>(
        &self,
        mut f: impl FnMut(&str, Option<Range<usize>>) -> Result<(), E>,
    ) -> Result<(), E> {
        if let Self::Regress(m) = self {
            for (name, range) in m.named_groups() {
                f(name, range)?;
            }
        }
        Ok(())
    }
}

/// `boa_regex` matcher state (boxed inside [`CompiledMatcher::Fast`] to keep the enum compact).
#[doc(hidden)]
#[allow(missing_docs)]
#[derive(Debug)]
pub struct FastMatcher {
    vm: CompiledRegex,
    jit: OnceCell<Option<Box<JitRegex>>>,
    hits: Cell<u8>,
    fallback: regress::Regex,
}

/// Compiled regular expression backed either by `boa_regex` (R1 VM + lazy R2 x86-64 JIT) or
/// `regress` for features outside the verified `boa_regex` semantics-equivalent subset.
#[doc(hidden)]
#[allow(missing_docs)]
#[derive(Debug)]
pub enum CompiledMatcher {
    Fast(Box<FastMatcher>),
    Regress(regress::Regex),
}

impl CompiledMatcher {
    /// Compiles `(pattern, flags)`, validating full ECMAScript syntax with `regress` first and
    /// routing eligible patterns to `boa_regex`.
    pub(super) fn compile(pattern: &JsString, flags: RegExpFlags) -> JsResult<Self> {
        let full_unicode =
            flags.contains(RegExpFlags::UNICODE) || flags.contains(RegExpFlags::UNICODE_SETS);
        let regress_re = if full_unicode {
            regress::Regex::from_unicode(
                pattern.code_points().map(CodePoint::as_u32),
                regress::Flags::from(flags),
            )
        } else {
            regress::Regex::from_unicode(pattern.iter().map(u32::from), regress::Flags::from(flags))
        }
        .map_err(|error| {
            JsNativeError::syntax()
                .with_message(format!("failed to create matcher: {}", error.text))
        })?;

        if let Some(src) = can_use_fast_backend(pattern, flags)
            && let Ok(vm) = CompiledRegex::compile(&src, to_boa_regex_flags(flags))
        {
            return Ok(Self::Fast(Box::new(FastMatcher {
                vm,
                jit: OnceCell::new(),
                hits: Cell::new(0),
                fallback: regress_re,
            })));
        }

        Ok(Self::Regress(regress_re))
    }

    /// Zero-allocation R2 JIT range search using a caller-owned backtracking stack.
    #[cfg(feature = "jit")]
    #[inline]
    pub(super) fn find_range_fast(
        &self,
        input: &JsString,
        pos: usize,
        bt_buf: &mut Vec<u64>,
    ) -> FastMatchRange {
        self.find_range_fast_str(input.as_str(), pos, bt_buf)
    }

    /// Borrowed-slice variant of [`Self::find_range_fast`] allowing zero-copy scanning of young
    /// `HeapString` cells without allocating an out-of-line [`JsString`].
    #[cfg(feature = "jit")]
    #[inline]
    pub(super) fn find_range_fast_str(
        &self,
        input: boa_string::JsStr<'_>,
        pos: usize,
        bt_buf: &mut Vec<u64>,
    ) -> FastMatchRange {
        let Self::Fast(fast) = self else {
            return FastMatchRange::Fallback;
        };
        if pos > input.len() {
            return FastMatchRange::NoMatch;
        }
        let Some(jit) = get_or_compile_jit(fast) else {
            return FastMatchRange::Fallback;
        };
        let res = match input.variant() {
            JsStrVariant::Latin1(bytes) => {
                jit.find_range_latin1_with_bt(bytes, pos, DEFAULT_MAX_STEPS, bt_buf)
            }
            JsStrVariant::Utf16(units) => {
                jit.find_range_utf16_with_bt(units, pos, DEFAULT_MAX_STEPS, bt_buf)
            }
        };
        match res {
            Ok(Some((start, end))) => FastMatchRange::Matched(start, end),
            Ok(None) => FastMatchRange::NoMatch,
            Err(_) => FastMatchRange::Fallback,
        }
    }

    /// Zero-allocation R2 JIT capture search writing 1-based groups into `caps_out`.
    ///
    /// Returns `Some((found_range, capture_count))` when handled directly by `boa_regex` R2 JIT
    /// with `capture_count <= caps_out.len()`, or `None` to fall back to the general path.
    #[inline]
    pub fn find_into_fast(
        &self,
        input: &JsString,
        pos: usize,
        bt_buf: &mut Vec<u64>,
        caps_out: &mut [Option<(usize, usize)>],
    ) -> Option<(Option<(usize, usize)>, usize)> {
        self.find_into_fast_str(input.as_str(), pos, bt_buf, caps_out)
    }

    /// Borrowed-slice variant of [`Self::find_into_fast`] allowing zero-copy scanning of young
    /// `HeapString` cells without allocating an out-of-line [`JsString`].
    #[inline]
    pub fn find_into_fast_str(
        &self,
        input: boa_string::JsStr<'_>,
        pos: usize,
        bt_buf: &mut Vec<u64>,
        caps_out: &mut [Option<(usize, usize)>],
    ) -> Option<(Option<(usize, usize)>, usize)> {
        let Self::Fast(fast) = self else {
            return None;
        };
        let jit = get_or_compile_jit(fast)?;
        let cap_count = jit.capture_count();
        if cap_count > caps_out.len() {
            return None;
        }
        if pos > input.len() {
            return Some((None, cap_count));
        }
        let res = match input.variant() {
            JsStrVariant::Latin1(bytes) => jit.find_latin1_into(
                bytes,
                pos,
                DEFAULT_MAX_STEPS,
                bt_buf,
                &mut caps_out[..cap_count],
            ),
            JsStrVariant::Utf16(units) => jit.find_utf16_into(
                units,
                pos,
                DEFAULT_MAX_STEPS,
                bt_buf,
                &mut caps_out[..cap_count],
            ),
        };
        res.ok().map(|found| (found, cap_count))
    }

    /// Finds the next match at or after `pos`.
    ///
    /// On the `Fast` backend, Latin-1 inputs are scanned in place without UTF-16 widening.
    /// On the `Regress` backend, `keep_widened` controls whether a heap-widened Latin-1 copy is
    /// retained in TLS for subsequent `exec` calls of the same scan.
    pub fn find_next(
        &self,
        input: &JsString,
        pos: usize,
        sticky: bool,
        full_unicode: bool,
        keep_widened: bool,
    ) -> Option<RegexMatch> {
        match self {
            Self::Fast(fast) => find_fast(fast, input, pos, sticky),
            Self::Regress(re) => find_regress(re, input, pos, sticky, full_unicode, keep_widened),
        }
    }

    /// Collects all Latin-1 matches (up to 15 capture groups, no named groups) into a single flat
    /// `Vec<u32>` of `(start, end)` pairs (`u32::MAX` sentinel for unmatched optional captures),
    /// eliminating per-match `RegexMatch` + inner `Vec` heap allocations.
    ///
    /// Returns `Some((capture_count, flat_spans))` when handled by the R2 JIT `Fast` backend,
    /// or `None` to fall back to [`Self::collect_matches`].
    #[inline]
    pub fn collect_latin1_spans_fast(
        &self,
        bytes: &[u8],
        global: bool,
        sticky: bool,
        start: usize,
        bt_buf: &mut Vec<u64>,
    ) -> Option<(usize, Vec<u32>)> {
        let Self::Fast(fast) = self else {
            return None;
        };
        if bytes.len() >= u32::MAX as usize {
            return None;
        }
        // Eagerly compile R2 JIT on large global scans (e.g. multi-kilobyte `str.replace(re, fn)`).
        if global && bytes.len() >= 1024 && fast.hits.get() < REGEX_JIT_HIT_THRESHOLD {
            fast.hits.set(REGEX_JIT_HIT_THRESHOLD);
        }
        let jit = get_or_compile_jit(fast)?;
        let cap_count = jit.capture_count();
        if cap_count > 15 {
            return None;
        }
        let stride = (cap_count + 1) * 2;
        let mut caps_buf = [None; 16];
        let mut spans = Vec::with_capacity(if global {
            (bytes.len() / 32).clamp(16, 4096) * stride
        } else {
            stride
        });
        let mut pos = start;
        let len = bytes.len();
        while pos <= len {
            let found = jit
                .find_latin1_into(
                    bytes,
                    pos,
                    DEFAULT_MAX_STEPS,
                    bt_buf,
                    &mut caps_buf[..cap_count],
                )
                .ok()?;
            let Some((m_start, m_end)) = found else {
                break;
            };
            if sticky && m_start != pos {
                break;
            }
            #[allow(clippy::cast_possible_truncation)]
            {
                spans.push(m_start as u32);
                spans.push(m_end as u32);
                for &g in &caps_buf[..cap_count] {
                    match g {
                        Some((gs, ge)) => {
                            spans.push(gs as u32);
                            spans.push(ge as u32);
                        }
                        None => {
                            spans.push(u32::MAX);
                            spans.push(u32::MAX);
                        }
                    }
                }
            }
            if !global {
                break;
            }
            pos = if m_start == m_end { m_end + 1 } else { m_end };
        }
        Some((cap_count, spans))
    }

    /// Collects one (non-global) or all (global) matches starting from `start`.
    pub fn collect_matches(
        &self,
        input: &JsString,
        global: bool,
        sticky: bool,
        full_unicode: bool,
        start: usize,
    ) -> Vec<RegexMatch> {
        match self {
            Self::Fast(fast) => {
                let mut out = Vec::new();
                let mut pos = start;
                while let Some(m) = find_fast(fast, input, pos, sticky) {
                    let empty = m.start() == m.end();
                    let end = m.end();
                    out.push(m);
                    if !global {
                        break;
                    }
                    pos = if empty {
                        advance_string_index(input, end as u64, full_unicode) as usize
                    } else {
                        end
                    };
                }
                out
            }
            Self::Regress(re) => with_input_units(input, full_unicode, |units, use_utf16| {
                let mut out = Vec::new();
                let mut pos = start;
                while let Some(m) = find_regress_units(re, units, use_utf16, pos, sticky) {
                    let empty = m.start() == m.end();
                    let end = m.end();
                    out.push(RegexMatch::Regress(m));
                    if !global {
                        break;
                    }
                    pos = if empty {
                        advance_string_index(input, end as u64, full_unicode) as usize
                    } else {
                        end
                    };
                }
                out
            }),
        }
    }

    /// Scans `input` and builds the literal replacement (containing no `$` substitutions) in a
    /// single pass, returning `(result, next_last_index)`.
    #[allow(clippy::too_many_arguments)]
    pub fn replace_literal(
        &self,
        input: &JsString,
        replacement: &JsString,
        global: bool,
        sticky: bool,
        full_unicode: bool,
        start: usize,
        bt_buf: &mut Vec<u64>,
    ) -> (JsString, usize) {
        match self {
            Self::Fast(fast) => {
                if let (JsStrVariant::Latin1(hay), JsStrVariant::Latin1(repl)) =
                    (input.as_str().variant(), replacement.as_str().variant())
                    && let Some(jit) = get_or_compile_jit(fast)
                    && let Some(done) =
                        replace_literal_latin1_jit(input, hay, repl, global, start, jit, bt_buf)
                {
                    return done;
                }
                replace_literal_loop(input, replacement, global, full_unicode, start, |pos| {
                    find_fast(fast, input, pos, sticky)
                })
            }
            Self::Regress(re) => with_input_units(input, full_unicode, |units, use_utf16| {
                replace_literal_loop(input, replacement, global, full_unicode, start, |pos| {
                    find_regress_units(re, units, use_utf16, pos, sticky).map(RegexMatch::Regress)
                })
            }),
        }
    }

    /// Splits `input` up to `limit` elements (with `limit > 0` and non-empty `input`),
    /// returning the elements list ready for `Array::create_array_from_list`.
    pub fn split_non_empty(
        &self,
        input: &JsString,
        sticky: bool,
        unicode: bool,
        full_unicode: bool,
        limit: u32,
    ) -> ThinVec<JsValue> {
        match self {
            Self::Fast(fast) => split_non_empty_loop(input, sticky, unicode, limit, |pos| {
                find_fast(fast, input, pos, sticky)
            }),
            Self::Regress(re) => with_input_units(input, full_unicode, |units, use_utf16| {
                split_non_empty_loop(input, sticky, unicode, limit, |pos| {
                    find_regress_units(re, units, use_utf16, pos, sticky).map(RegexMatch::Regress)
                })
            }),
        }
    }

    /// Returns `true` if this matcher uses the `boa_regex` fast backend.
    #[cfg(test)]
    pub(super) const fn is_fast(&self) -> bool {
        matches!(self, Self::Fast(_))
    }

    /// Returns `true` if this matcher has already compiled a native R2 x86-64 `JitRegex`.
    #[cfg(test)]
    pub(super) fn has_jit(&self) -> bool {
        matches!(self, Self::Fast(fast) if fast.jit.get().is_some_and(Option::is_some))
    }

    /// Returns `true` if this matcher is eligible for R2 x86-64 JIT compilation.
    #[cfg(test)]
    pub(super) fn can_jit(&self) -> bool {
        matches!(self, Self::Fast(fast) if fast.vm.can_jit())
    }
}

/// Checks whether `(pattern, flags)` lies within the verified 100% ECMA-262-equivalent
/// `boa_regex` subset, returning the UTF-8 source if eligible.
pub(super) fn can_use_fast_backend(pattern: &JsString, flags: RegExpFlags) -> Option<String> {
    // Unicode (`u`) and UnicodeSets (`v`) have spec edge cases (SimpleCaseFolding, surrogate-pair
    // lastIndex rewind, `\uHHHH\uLLLL` joining, set operations) and cannot enter the R2 JIT.
    if flags.contains(RegExpFlags::UNICODE) || flags.contains(RegExpFlags::UNICODE_SETS) {
        return None;
    }
    let src = pattern.to_std_string().ok()?;
    let ignore_case = flags.contains(RegExpFlags::IGNORE_CASE);
    is_fast_pattern_subset(&src, ignore_case).then_some(src)
}

/// Scans a non-Unicode pattern to ensure it avoids every construct where `boa_regex` diverges
/// from ECMA-262 + Annex B.
fn is_fast_pattern_subset(src: &str, ignore_case: bool) -> bool {
    if ignore_case {
        // Non-Unicode `i` over pure ASCII patterns is bit-for-bit identical to ECMA-262
        // Canonicalize on both Latin-1 and UTF-16 inputs (including U+017F / U+212A).
        if !src.is_ascii() {
            return false;
        }
    } else if src.chars().any(|c| u32::from(c) > 0xFFFF) {
        // Non-Unicode mode splits non-BMP literals into two UTF-16 code units.
        return false;
    }

    let bytes = src.as_bytes();
    let mut i = 0;
    let mut in_class = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            let Some(next) = scan_fast_escape(bytes, i + 1, ignore_case) else {
                return false;
            };
            i = next;
            continue;
        }
        if in_class {
            if b == b']' {
                in_class = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'[' => in_class = true,
            // Reject named captures (`(?<name>`), lookbehind (`(?<=`/`(?<!`), and ES2025
            // modifier groups (`(?ims-ims:`).
            b'(' if bytes.get(i + 1) == Some(&b'?')
                && !matches!(bytes.get(i + 2), Some(b':' | b'=' | b'!')) =>
            {
                return false;
            }
            _ => {}
        }
        i += 1;
    }
    true
}

/// Validates a backslash escape starting at `esc_pos` (the byte right after `\`), returning
/// the byte index immediately after the escape if safe for `boa_regex`.
fn scan_fast_escape(bytes: &[u8], esc_pos: usize, ignore_case: bool) -> Option<usize> {
    let &esc = bytes.get(esc_pos)?;
    match esc {
        // Digits may be octal escapes, Annex B out-of-range escapes, or backreferences; `\k`,
        // `\p`, `\P` are Annex B identity escapes outside Unicode/named-group contexts.
        b'0'..=b'9' | b'k' | b'p' | b'P' => None,
        b'c' => {
            let &ctrl = bytes.get(esc_pos + 1)?;
            ctrl.is_ascii_alphabetic().then_some(esc_pos + 2)
        }
        b'x' => {
            let val = parse_hex(bytes.get(esc_pos + 1..esc_pos + 3)?)?;
            (!ignore_case || val < 0x80).then_some(esc_pos + 3)
        }
        b'u' => {
            // Non-Unicode `\u{...}` is Annex B identity escape `'u'` + quantifier, not codepoint.
            let val = parse_hex(bytes.get(esc_pos + 1..esc_pos + 5)?)?;
            (!ignore_case || val < 0x80).then_some(esc_pos + 5)
        }
        _ if esc >= 0x80 => {
            let tail = std::str::from_utf8(&bytes[esc_pos..]).ok()?;
            let ch = tail.chars().next()?;
            Some(esc_pos + ch.len_utf8())
        }
        _ => Some(esc_pos + 1),
    }
}

fn parse_hex(digits: &[u8]) -> Option<u32> {
    let mut val = 0u32;
    for &b in digits {
        let d = match b {
            b'0'..=b'9' => u32::from(b - b'0'),
            b'a'..=b'f' => u32::from(b - b'a') + 10,
            b'A'..=b'F' => u32::from(b - b'A') + 10,
            _ => return None,
        };
        val = (val << 4) | d;
    }
    Some(val)
}

fn to_boa_regex_flags(flags: RegExpFlags) -> BoaFlags {
    let mut out = BoaFlags::empty();
    if flags.contains(RegExpFlags::GLOBAL) {
        out |= BoaFlags::GLOBAL;
    }
    if flags.contains(RegExpFlags::IGNORE_CASE) {
        out |= BoaFlags::IGNORE_CASE;
    }
    if flags.contains(RegExpFlags::MULTILINE) {
        out |= BoaFlags::MULTILINE;
    }
    if flags.contains(RegExpFlags::DOT_ALL) {
        out |= BoaFlags::DOT_ALL;
    }
    if flags.contains(RegExpFlags::STICKY) {
        out |= BoaFlags::STICKY;
    }
    if flags.contains(RegExpFlags::HAS_INDICES) {
        out |= BoaFlags::INDICES;
    }
    out
}

#[inline]
fn get_or_compile_jit(fast: &FastMatcher) -> Option<&JitRegex> {
    if let Some(jit) = fast.jit.get() {
        return jit.as_deref();
    }
    let count = fast.hits.get();
    if count < REGEX_JIT_HIT_THRESHOLD {
        let next = count + 1;
        fast.hits.set(next);
        if next < REGEX_JIT_HIT_THRESHOLD {
            return None;
        }
    }
    fast.jit
        .get_or_init(|| {
            if !fast.vm.can_jit() {
                return None;
            }
            REGEX_LIVE_CODE.with(|live| fast.vm.compile_jit(live).map(Box::new))
        })
        .as_deref()
}

fn find_fast(fast: &FastMatcher, input: &JsString, pos: usize, sticky: bool) -> Option<RegexMatch> {
    if pos > input.len() {
        return None;
    }
    debug_assert_eq!(fast.vm.flags().contains(BoaFlags::STICKY), sticky);
    let jit_re = get_or_compile_jit(fast);
    let res = match input.as_str().variant() {
        JsStrVariant::Latin1(bytes) => match jit_re {
            Some(j) => j.find_latin1_with_limit(bytes, pos, DEFAULT_MAX_STEPS),
            None => fast
                .vm
                .find_latin1_with_limit(bytes, pos, DEFAULT_MAX_STEPS),
        },
        JsStrVariant::Utf16(units) => match jit_re {
            Some(j) => j.find_utf16_with_limit(units, pos, DEFAULT_MAX_STEPS),
            None => fast.vm.find_utf16_with_limit(units, pos, DEFAULT_MAX_STEPS),
        },
    };
    match res {
        Ok(found) => found.map(RegexMatch::Fast),
        // StepLimitExceeded: fall back transparently to `regress` to preserve exact ECMA-262 results.
        Err(_) => find_regress(&fast.fallback, input, pos, sticky, false, false),
    }
}

fn find_regress(
    re: &regress::Regex,
    input: &JsString,
    pos: usize,
    sticky: bool,
    full_unicode: bool,
    keep_widened: bool,
) -> Option<RegexMatch> {
    let keep_on_miss = keep_widened && sticky;
    if pos > input.len() {
        let _widened = ReleaseWidened::unless(keep_on_miss);
        return None;
    }
    let found = match (full_unicode, input.as_str().variant()) {
        (true | false, JsStrVariant::Latin1(_)) => {
            utf16_units(input, |units| re.find_from_ucs2(units, pos).next())
        }
        (true, JsStrVariant::Utf16(units)) => re.find_from_utf16(units, pos).next(),
        (false, JsStrVariant::Utf16(units)) => re.find_from_ucs2(units, pos).next(),
    };
    let Some(m) = found else {
        let _widened = ReleaseWidened::unless(keep_on_miss);
        return None;
    };
    if sticky && m.start() != pos {
        let _widened = ReleaseWidened::unless(keep_on_miss);
        return None;
    }
    let _widened = ReleaseWidened::unless(keep_widened);
    Some(RegexMatch::Regress(m))
}

#[inline]
fn find_regress_units(
    re: &regress::Regex,
    units: &[u16],
    use_utf16: bool,
    pos: usize,
    sticky: bool,
) -> Option<regress::Match> {
    if pos > units.len() {
        return None;
    }
    let m = if use_utf16 {
        re.find_from_utf16(units, pos).next()?
    } else {
        re.find_from_ucs2(units, pos).next()?
    };
    if sticky && m.start() != pos {
        return None;
    }
    Some(m)
}

/// Allocation-free R2 JIT scan + single-buffer `Latin1JsStringBuilder` replacement for Latin-1
/// subject and literal Latin-1 replacement without `$` substitutions.
fn replace_literal_latin1_jit(
    input: &JsString,
    hay: &[u8],
    repl: &[u8],
    global: bool,
    start: usize,
    jit: &JitRegex,
    bt_buf: &mut Vec<u64>,
) -> Option<(JsString, usize)> {
    if !global {
        let first = jit
            .find_range_latin1_with_bt(hay, start, DEFAULT_MAX_STEPS, bt_buf)
            .ok()?;
        let Some((f_start, f_end)) = first else {
            return Some((input.clone(), 0));
        };
        let mut out = Latin1JsStringBuilder::with_capacity(hay.len());
        out.extend_from_slice(&hay[..f_start]);
        out.extend_from_slice(repl);
        if f_end < hay.len() {
            out.extend_from_slice(&hay[f_end..]);
        }
        // SAFETY: Both `hay` and `repl` are validated Latin-1 slices.
        return Some((unsafe { out.build_as_latin1() }, f_end));
    }

    let mut batch = [(0usize, 0usize); 64];
    let (first_n, mut done) = jit
        .find_ranges_latin1_batch(hay, start, DEFAULT_MAX_STEPS, bt_buf, &mut batch)
        .ok()?;
    if first_n == 0 {
        return Some((input.clone(), 0));
    }
    let mut out = Latin1JsStringBuilder::with_capacity(hay.len());
    let mut next_source = 0usize;
    let mut n = first_n;
    loop {
        for &(m_start, m_end) in &batch[..n] {
            out.extend_from_slice(&hay[next_source..m_start]);
            out.extend_from_slice(repl);
            next_source = m_end;
        }
        if done {
            break;
        }
        let (last_start, last_end) = batch[n - 1];
        let pos = if last_start == last_end {
            last_end + 1
        } else {
            last_end
        };
        if pos > hay.len() {
            break;
        }
        let (next_n, next_done) = jit
            .find_ranges_latin1_batch(hay, pos, DEFAULT_MAX_STEPS, bt_buf, &mut batch)
            .ok()?;
        if next_n == 0 {
            break;
        }
        n = next_n;
        done = next_done;
    }
    if next_source < hay.len() {
        out.extend_from_slice(&hay[next_source..]);
    }
    // SAFETY: Both `hay` and `repl` are validated Latin-1 slices.
    Some((unsafe { out.build_as_latin1() }, 0))
}

fn replace_literal_loop(
    input: &JsString,
    replacement: &JsString,
    global: bool,
    full_unicode: bool,
    start: usize,
    mut next_match: impl FnMut(usize) -> Option<RegexMatch>,
) -> (JsString, usize) {
    let Some(first) = next_match(start) else {
        return (input.clone(), 0);
    };
    let s_str = input.as_str();
    let repl_str = replacement.as_str();
    let mut out = CommonJsStringBuilder::with_capacity(input.len());
    out.push(s_str.get_expect(0..first.start()));
    out.push(repl_str);
    let mut next_source = first.end();
    if !global {
        if next_source < input.len() {
            out.push(s_str.get_expect(next_source..));
        }
        return (out.build(), next_source);
    }
    let mut pos = if first.start() == next_source {
        advance_string_index(input, next_source as u64, full_unicode) as usize
    } else {
        next_source
    };
    while let Some(m) = next_match(pos) {
        out.push(s_str.get_expect(next_source..m.start()));
        out.push(repl_str);
        next_source = m.end();
        pos = if m.start() == next_source {
            advance_string_index(input, next_source as u64, full_unicode) as usize
        } else {
            next_source
        };
    }
    if next_source < input.len() {
        out.push(s_str.get_expect(next_source..));
    }
    (out.build(), 0)
}

fn split_non_empty_loop(
    input: &JsString,
    sticky: bool,
    unicode: bool,
    limit: u32,
    mut next_match: impl FnMut(usize) -> Option<RegexMatch>,
) -> ThinVec<JsValue> {
    let size = input.len();
    let mut elements = ThinVec::new();
    let mut p = 0usize;
    let mut q = 0usize;
    while q < size {
        let Some(m) = next_match(q) else {
            if sticky {
                q = advance_string_index(input, q as u64, unicode) as usize;
                continue;
            }
            break;
        };
        let match_start = m.start();
        if match_start >= size {
            break;
        }
        let e = m.end().min(size);
        if e == p {
            q = advance_string_index(input, match_start as u64, unicode) as usize;
            continue;
        }
        elements.push(input.get_expect(p..match_start).into());
        if elements.len() as u32 == limit {
            return elements;
        }
        p = e;
        for i in 1..=m.captures_len() {
            let cap = m
                .group(i)
                .map_or_else(JsValue::undefined, |range| input.get_expect(range).into());
            elements.push(cap);
            if elements.len() as u32 == limit {
                return elements;
            }
        }
        q = p;
    }
    elements.push(input.get_expect(p..size).into());
    elements
}

/// Runs `f` on the UTF-16 code units of `input`, widening a Latin-1 string once and keeping the
/// result for the next `regress` call.
fn utf16_units<R>(input: &JsString, f: impl FnOnce(&[u16]) -> R) -> R {
    if let JsStrVariant::Latin1(bytes) = input.as_str().variant()
        && bytes.len() <= STACK_WIDEN_MAX
    {
        let mut buf = [0u16; STACK_WIDEN_MAX];
        for (dst, &src) in buf.iter_mut().zip(bytes) {
            *dst = u16::from(src);
        }
        return f(&buf[..bytes.len()]);
    }
    WIDENED.with_borrow_mut(|cached| {
        let units = match cached {
            Some((widened_from, units)) if widened_from.ptr_eq(input) => Rc::clone(units),
            _ => {
                let units: Rc<[u16]> = input.to_vec().into();
                *cached = Some((input.clone(), Rc::clone(&units)));
                units
            }
        };
        f(&units)
    })
}

/// Runs `f` on UTF-16 code units for a single bounded `regress` scan, releasing any heap widening
/// before returning.
#[inline]
fn with_input_units<R>(
    input: &JsString,
    full_unicode: bool,
    f: impl FnOnce(&[u16], bool) -> R,
) -> R {
    match input.as_str().variant() {
        JsStrVariant::Latin1(bytes) => {
            if bytes.len() <= STACK_WIDEN_MAX {
                let mut buf = [0u16; STACK_WIDEN_MAX];
                for (dst, &src) in buf.iter_mut().zip(bytes) {
                    *dst = u16::from(src);
                }
                f(&buf[..bytes.len()], false)
            } else {
                let _release = ReleaseWidened;
                utf16_units(input, |units| f(units, false))
            }
        }
        JsStrVariant::Utf16(units) => f(units, full_unicode),
    }
}

#[cfg(test)]
mod tests {
    use boa_parser::lexer::regex::RegExpFlags;

    use super::CompiledMatcher;
    use crate::js_string;

    #[test]
    fn dual_backend_routing_and_lazy_r2_jit() {
        let fast_jit_cases: &[(&str, RegExpFlags)] = &[
            (
                r#"//[^\n]*|\s+|[A-Za-z_$][\w$]*|\d+|'(?:[^'\\]|\\.)*'|"(?:[^"\\]|\\.)*"|===|!==|=>|&&|\|\||[+\-*/%<>=!?:;,.(){}\[\]]"#,
                RegExpFlags::STICKY,
            ),
            (r"(\w+)@(\w+)\.com", RegExpFlags::GLOBAL),
            (r"\d{4}-\d\d-\d+", RegExpFlags::GLOBAL),
            (
                r"https?://[\w.-]+(?:/[^\s]*)?",
                RegExpFlags::GLOBAL | RegExpFlags::IGNORE_CASE,
            ),
            (r"[\u4e00-\u9fff]+", RegExpFlags::GLOBAL),
            (r"^foo$", RegExpFlags::MULTILINE),
            (r"a.b", RegExpFlags::DOT_ALL | RegExpFlags::HAS_INDICES),
        ];

        for &(pat, flags) in fast_jit_cases {
            let matcher = CompiledMatcher::compile(&js_string!(pat), flags).unwrap();
            assert!(matcher.is_fast(), "expected Fast backend for /{pat}/");
            assert!(matcher.can_jit(), "expected can_jit() == true for /{pat}/");
            assert!(!matcher.has_jit(), "JIT must stay lazy before 2nd hit");

            let subject = js_string!("foo bar@example.com 2024-01-19 https://a.b/c 你好 a\nb");
            let sticky = flags.contains(RegExpFlags::STICKY);
            drop(matcher.find_next(&subject, 0, sticky, false, false));
            assert!(!matcher.has_jit(), "JIT must not trigger on 1st hit");

            drop(matcher.find_next(&subject, 0, sticky, false, false));
            #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
            assert!(
                matcher.has_jit(),
                "expected lazy R2 JIT on 2nd hit for /{pat}/"
            );
        }

        let regress_cases: &[(&str, RegExpFlags)] = &[
            (r"[a-z]", RegExpFlags::UNICODE),
            (r"[a-z]", RegExpFlags::UNICODE_SETS),
            (r"(?<name>\w+)", RegExpFlags::empty()),
            (r"(?<=foo)bar", RegExpFlags::empty()),
            (r"(\w+)-\1", RegExpFlags::empty()),
            (r"[\1]", RegExpFlags::empty()),
            (r"\u{41}", RegExpFlags::empty()),
            (r"[é]", RegExpFlags::IGNORE_CASE),
            (r"[\u00E0-\u02FF]", RegExpFlags::IGNORE_CASE),
            (r"[\d-a]", RegExpFlags::empty()),
            (r"\p{Letter}", RegExpFlags::UNICODE),
            (r"\k<x>", RegExpFlags::empty()),
        ];

        for &(pat, flags) in regress_cases {
            let matcher = CompiledMatcher::compile(&js_string!(pat), flags).unwrap();
            assert!(
                !matcher.is_fast(),
                "expected Regress fallback for /{pat}/ ({flags:?})"
            );
        }
    }
}

//! Native JIT-compiled regular expression runner (x86-64 and `AArch64`) with prefiltering and VM fallback.

#![forbid(unsafe_code)]

pub(crate) mod abi;
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64", test))]
mod analysis;
pub(crate) mod compile;
#[cfg(any(target_arch = "aarch64", test))]
pub(crate) mod compile_a64;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::rc::Rc;

use boa_masm::exec::{ExecRegion, LiveCode};

use crate::trampoline;
use crate::vm::{Input, find_pf};
use crate::{CompiledRegex, DEFAULT_MAX_STEPS, Flags, Match, RegexError};

use abi::{JitMatchState, JitStatus};
use compile::{ElemWidth, can_jit, compile_program, has_top_dispatch, uses_inline_scan};

const DEFAULT_BT_CAP: usize = 512;
const INLINE_SLOTS: usize = 16;
const MAX_NATIVE_BATCH: usize = 64;

thread_local! {
    /// Reusable per-thread backtracking buffer for [`JitRegex`]; avoids zeroing 4 KiB on the stack
    /// on every match call (JIT code resets `bt_sp = 0` and only reads slots it has pushed).
    static JIT_BT_STACK: RefCell<Vec<u64>> = RefCell::new(vec![0; DEFAULT_BT_CAP]);
}

impl CompiledRegex {
    /// Returns `true` if this regex lies within the x86-64 JIT-compilable bytecode subset.
    #[must_use]
    pub fn can_jit(&self) -> bool {
        can_jit(self.program())
    }

    /// Compiles Latin-1 and UTF-16 x86-64 machine code for this regex under `live`.
    ///
    /// Returns `None` if the pattern is outside the JIT subset, the host architecture is not
    /// x86-64, or `live`'s executable memory budget is exhausted.
    #[must_use]
    pub fn compile_jit(&self, live: &Rc<LiveCode>) -> Option<JitRegex> {
        let prog = self.program();
        let latin1 = compile_program(prog, ElemWidth::Latin1, live)?;
        let utf16 = compile_program(prog, ElemWidth::Utf16, live)?;
        Some(JitRegex {
            fallback: self.clone(),
            latin1,
            utf16,
            has_top_dispatch: has_top_dispatch(prog),
        })
    }
}

/// W^X native x86-64 regular expression matcher with transparent R1 VM fallback.
#[derive(Debug)]
pub struct JitRegex {
    fallback: CompiledRegex,
    latin1: ExecRegion,
    utf16: ExecRegion,
    has_top_dispatch: bool,
}

impl JitRegex {
    /// Returns the emitted x86-64 machine-code size in bytes for Latin-1 matching.
    #[must_use]
    pub const fn code_len_latin1(&self) -> usize {
        self.latin1.code_len()
    }

    /// Returns the emitted x86-64 machine-code size in bytes for UTF-16 matching.
    #[must_use]
    pub const fn code_len_utf16(&self) -> usize {
        self.utf16.code_len()
    }

    /// Returns `true` if platform unwind metadata is registered on both executable regions.
    #[must_use]
    pub const fn has_unwind(&self) -> bool {
        self.latin1.has_unwind() && self.utf16.has_unwind()
    }

    /// Finds the first match in a Latin-1 buffer at or after `start`.
    #[must_use]
    pub fn find_latin1(&self, input: &[u8], start: usize) -> Option<Match> {
        self.find_latin1_with_limit(input, start, DEFAULT_MAX_STEPS)
            .unwrap_or(None)
    }

    /// Finds the first match in a UTF-16 buffer at or after `start`.
    #[must_use]
    pub fn find_utf16(&self, input: &[u16], start: usize) -> Option<Match> {
        self.find_utf16_with_limit(input, start, DEFAULT_MAX_STEPS)
            .unwrap_or(None)
    }

    /// Finds the first match in a `&str` at or after UTF-16 code-unit offset `start_utf16`.
    #[must_use]
    pub fn find_str(&self, input: &str, start_utf16: usize) -> Option<Match> {
        if input.is_ascii() {
            return self.find_latin1(input.as_bytes(), start_utf16);
        }
        let units: Vec<u16> = input.encode_utf16().collect();
        self.find_utf16(&units, start_utf16)
    }

    /// Returns the number of 1-based capturing groups in this pattern.
    #[inline]
    #[must_use]
    pub fn capture_count(&self) -> usize {
        usize::from(self.fallback.program().capture_count)
    }

    /// Allocation-free match returning only `(start, end)` using a caller-owned backtracking stack.
    ///
    /// # Errors
    ///
    /// Returns [`RegexError::StepLimitExceeded`] if execution exceeds `max_steps`.
    #[inline]
    pub fn find_range_latin1_with_bt(
        &self,
        input: &[u8],
        start: usize,
        max_steps: u64,
        bt_buf: &mut Vec<u64>,
    ) -> Result<Option<(usize, usize)>, RegexError> {
        self.search_into_with_bt(input, start, max_steps, bt_buf, None)
    }

    /// Allocation-free UTF-16 match returning only `(start, end)` using a caller-owned stack.
    ///
    /// # Errors
    ///
    /// Returns [`RegexError::StepLimitExceeded`] if execution exceeds `max_steps`.
    #[inline]
    pub fn find_range_utf16_with_bt(
        &self,
        input: &[u16],
        start: usize,
        max_steps: u64,
        bt_buf: &mut Vec<u64>,
    ) -> Result<Option<(usize, usize)>, RegexError> {
        self.search_into_with_bt(input, start, max_steps, bt_buf, None)
    }

    /// Allocation-free Latin-1 match writing 1-based capture ranges directly into `caps_out`.
    ///
    /// # Errors
    ///
    /// Returns [`RegexError::StepLimitExceeded`] if execution exceeds `max_steps`.
    #[inline]
    pub fn find_latin1_into(
        &self,
        input: &[u8],
        start: usize,
        max_steps: u64,
        bt_buf: &mut Vec<u64>,
        caps_out: &mut [Option<(usize, usize)>],
    ) -> Result<Option<(usize, usize)>, RegexError> {
        self.search_into_with_bt(input, start, max_steps, bt_buf, Some(caps_out))
    }

    /// Allocation-free UTF-16 match writing 1-based capture ranges directly into `caps_out`.
    ///
    /// # Errors
    ///
    /// Returns [`RegexError::StepLimitExceeded`] if execution exceeds `max_steps`.
    #[inline]
    pub fn find_utf16_into(
        &self,
        input: &[u16],
        start: usize,
        max_steps: u64,
        bt_buf: &mut Vec<u64>,
        caps_out: &mut [Option<(usize, usize)>],
    ) -> Result<Option<(usize, usize)>, RegexError> {
        self.search_into_with_bt(input, start, max_steps, bt_buf, Some(caps_out))
    }

    /// Allocation-free batched Latin-1 range scan writing up to `out.len()` `(start, end)` match
    /// pairs in a single native invocation (amortizing FFI/prologue overhead up to 64x on global
    /// scans such as `String.prototype.replace`).
    ///
    /// Returns `Ok((written, exhausted))` where `written` matches were stored in `out[..written]`
    /// and `exhausted` is `true` when the end of `input` was reached with no more matches.
    ///
    /// # Errors
    ///
    /// Returns [`RegexError::StepLimitExceeded`] if execution exceeds `max_steps`.
    pub fn find_ranges_latin1_batch(
        &self,
        input: &[u8],
        start: usize,
        max_steps: u64,
        bt_buf: &mut Vec<u64>,
        out: &mut [(usize, usize)],
    ) -> Result<(usize, bool), RegexError> {
        if out.is_empty() || start > input.len() {
            return Ok((0, true));
        }
        let prog = self.fallback.program();
        let mark_count = usize::from(prog.mark_count);
        // Native batched loop requires inline outer scan and no progress marks that need per-match
        // zeroing between successive matches inside the native loop.
        if !uses_inline_scan(prog) || mark_count != 0 {
            return match self.find_range_latin1_with_bt(input, start, max_steps, bt_buf)? {
                Some(range) => {
                    out[0] = range;
                    Ok((1, false))
                }
                None => Ok((0, true)),
            };
        }
        if bt_buf.len() < DEFAULT_BT_CAP {
            bt_buf.resize(DEFAULT_BT_CAP, 0);
        }
        let bt_slice = &mut bt_buf[..DEFAULT_BT_CAP];
        let cap_slots = usize::from(prog.capture_count) * 2;
        let mut captures = Scratch::<i64, INLINE_SLOTS>::new(cap_slots, -1);
        let cap_slice = captures.as_mut_slice();

        let batch_cap = out.len().min(MAX_NATIVE_BATCH);
        let mut raw = [0usize; MAX_NATIVE_BATCH * 2];
        let mut state = Self::make_state(input, start, cap_slice, &mut [], bt_slice, max_steps);
        state.batch_ptr = raw.as_mut_ptr();
        state.batch_cap = batch_cap;
        state.batch_len = 0;

        let status = trampoline::invoke(&self.latin1, &mut state);
        let written = state.batch_len.min(batch_cap);
        for (dst, pair) in out[..written]
            .iter_mut()
            .zip(raw[..written * 2].chunks_exact(2))
        {
            *dst = (pair[0], pair[1]);
        }
        match status {
            JitStatus::Matched => Ok((written, false)),
            JitStatus::NoMatch => Ok((written, true)),
            JitStatus::StepLimit => Err(RegexError::StepLimitExceeded),
            JitStatus::StackOverflow => {
                if written > 0 {
                    Ok((written, false))
                } else {
                    match self
                        .fallback
                        .search(input, state.match_start, state.steps_left)?
                    {
                        Some(m) => {
                            out[0] = m.range;
                            Ok((1, false))
                        }
                        None => Ok((0, true)),
                    }
                }
            }
        }
    }

    #[inline]
    fn make_state<I: JitInput + ?Sized>(
        input: &I,
        pos: usize,
        cap_slice: &mut [i64],
        mark_slice: &mut [i64],
        bt_slice: &mut [u64],
        steps_left: u64,
    ) -> JitMatchState {
        JitMatchState {
            input_ptr: input.raw_ptr(),
            input_len: input.len(),
            start_pos: pos,
            match_start: pos,
            match_end: pos,
            captures_ptr: cap_slice.as_mut_ptr(),
            capture_slots: cap_slice.len(),
            bt_stack_ptr: bt_slice.as_mut_ptr(),
            bt_cap: bt_slice.len(),
            bt_sp: 0,
            marks_ptr: mark_slice.as_mut_ptr(),
            mark_count: mark_slice.len(),
            steps_left,
            status: JitStatus::NoMatch as u32,
            batch_ptr: core::ptr::null_mut(),
            batch_cap: 0,
            batch_len: 0,
        }
    }

    fn fallback_into<I: JitInput + ?Sized>(
        &self,
        input: &I,
        pos: usize,
        steps_left: u64,
        caps_out: Option<&mut [Option<(usize, usize)>]>,
    ) -> Result<Option<(usize, usize)>, RegexError> {
        let m = self.fallback.search(input, pos, steps_left)?;
        Ok(m.map(|mv| {
            if let Some(out) = caps_out {
                for (dst, src) in out.iter_mut().zip(mv.captures.iter().copied()) {
                    *dst = src;
                }
            }
            mv.range
        }))
    }

    fn search_into_with_bt<I: JitInput + ?Sized>(
        &self,
        input: &I,
        start: usize,
        max_steps: u64,
        bt_buf: &mut Vec<u64>,
        mut caps_out: Option<&mut [Option<(usize, usize)>]>,
    ) -> Result<Option<(usize, usize)>, RegexError> {
        if bt_buf.len() < DEFAULT_BT_CAP {
            bt_buf.resize(DEFAULT_BT_CAP, 0);
        }
        let bt_slice = &mut bt_buf[..DEFAULT_BT_CAP];
        let prog = self.fallback.program();
        let region = I::region(self);
        let sticky = prog.flags.contains(Flags::STICKY);
        let uni = prog.flags.contains(Flags::UNICODE);
        let cap_slots = usize::from(prog.capture_count) * 2;
        let mark_count = usize::from(prog.mark_count);

        // Ultra-fast leaf path: sticky + 0 captures + 0 marks + top-level ASCII jump table
        // (e.g. tokenizers): skip `find_pf`, `Scratch` setup, and capture/mark zeroing.
        if sticky && cap_slots == 0 && mark_count == 0 && self.has_top_dispatch {
            if start > input.len() {
                return Ok(None);
            }
            let mut state = Self::make_state(input, start, &mut [], &mut [], bt_slice, max_steps);
            return match trampoline::invoke(region, &mut state) {
                JitStatus::Matched => Ok(Some((state.match_start, state.match_end))),
                JitStatus::NoMatch => Ok(None),
                JitStatus::StepLimit => Err(RegexError::StepLimitExceeded),
                JitStatus::StackOverflow => {
                    self.fallback_into(input, start, state.steps_left, None)
                }
            };
        }

        let mut captures = Scratch::<i64, INLINE_SLOTS>::new(cap_slots, -1);
        let mut marks = Scratch::<i64, INLINE_SLOTS>::new(mark_count, 0);

        if uses_inline_scan(prog) {
            if start > input.len() {
                return Ok(None);
            }
            let cap_slice = captures.as_mut_slice();
            let mut state = Self::make_state(
                input,
                start,
                cap_slice,
                marks.as_mut_slice(),
                bt_slice,
                max_steps,
            );
            return match trampoline::invoke(region, &mut state) {
                JitStatus::Matched => {
                    if let Some(out) = caps_out.as_deref_mut() {
                        write_captures(cap_slice, out);
                    }
                    Ok(Some((state.match_start, state.match_end)))
                }
                JitStatus::NoMatch => Ok(None),
                JitStatus::StepLimit => Err(RegexError::StepLimitExceeded),
                JitStatus::StackOverflow => {
                    self.fallback_into(input, state.match_start, state.steps_left, caps_out)
                }
            };
        }

        let mut steps_left = max_steps;
        let mut pos = start;
        while let Some(cand) = if sticky && self.has_top_dispatch {
            (pos <= input.len()).then_some(pos)
        } else {
            find_pf(input, pos, &prog.prefilter, sticky, uni)
        } {
            let cap_slice = captures.as_mut_slice();
            let mark_slice = marks.as_mut_slice();
            if !cap_slice.is_empty() {
                cap_slice.fill(-1);
            }
            if !mark_slice.is_empty() {
                mark_slice.fill(0);
            }
            let mut state =
                Self::make_state(input, cand, cap_slice, mark_slice, bt_slice, steps_left);
            let status = trampoline::invoke(region, &mut state);
            steps_left = state.steps_left;
            match status {
                JitStatus::Matched => {
                    if let Some(out) = caps_out.as_deref_mut() {
                        write_captures(cap_slice, out);
                    }
                    return Ok(Some((state.match_start, state.match_end)));
                }
                JitStatus::NoMatch => {
                    if sticky {
                        break;
                    }
                    pos = input.advance(cand, uni);
                }
                JitStatus::StepLimit => return Err(RegexError::StepLimitExceeded),
                JitStatus::StackOverflow => {
                    return self.fallback_into(input, cand, steps_left, caps_out);
                }
            }
        }
        Ok(None)
    }

    /// Finds the first Latin-1 match with an explicit backtracking step budget.
    ///
    /// # Errors
    ///
    /// Returns [`RegexError::StepLimitExceeded`] if execution exceeds `max_steps`.
    pub fn find_latin1_with_limit(
        &self,
        input: &[u8],
        start: usize,
        max_steps: u64,
    ) -> Result<Option<Match>, RegexError> {
        self.search_with_bt_cap(input, start, max_steps, DEFAULT_BT_CAP)
            .0
    }

    /// Finds the first UTF-16 match with an explicit backtracking step budget.
    ///
    /// # Errors
    ///
    /// Returns [`RegexError::StepLimitExceeded`] if execution exceeds `max_steps`.
    pub fn find_utf16_with_limit(
        &self,
        input: &[u16],
        start: usize,
        max_steps: u64,
    ) -> Result<Option<Match>, RegexError> {
        self.search_with_bt_cap(input, start, max_steps, DEFAULT_BT_CAP)
            .0
    }

    /// Collects all non-overlapping matches across a Latin-1 buffer.
    #[must_use]
    pub fn find_all_latin1(&self, input: &[u8]) -> Vec<Match> {
        self.find_all(input)
    }

    /// Collects all non-overlapping matches across a UTF-16 buffer.
    #[must_use]
    pub fn find_all_utf16(&self, input: &[u16]) -> Vec<Match> {
        self.find_all(input)
    }

    /// Returns `true` if `input` (Latin-1) matches anywhere from offset `0`.
    #[must_use]
    pub fn is_match_latin1(&self, input: &[u8]) -> bool {
        self.find_latin1(input, 0).is_some()
    }

    /// Returns `true` if `input` (UTF-16) matches anywhere from offset `0`.
    #[must_use]
    pub fn is_match_utf16(&self, input: &[u16]) -> bool {
        self.find_utf16(input, 0).is_some()
    }

    #[cfg(test)]
    pub(crate) fn find_latin1_with_bt_cap(
        &self,
        input: &[u8],
        start: usize,
        max_steps: u64,
        bt_cap: usize,
    ) -> (Result<Option<Match>, RegexError>, bool) {
        self.search_with_bt_cap(input, start, max_steps, bt_cap)
    }

    #[cfg(test)]
    pub(crate) fn find_utf16_with_bt_cap(
        &self,
        input: &[u16],
        start: usize,
        max_steps: u64,
        bt_cap: usize,
    ) -> (Result<Option<Match>, RegexError>, bool) {
        self.search_with_bt_cap(input, start, max_steps, bt_cap)
    }

    fn find_all<I: JitInput + ?Sized>(&self, input: &I) -> Vec<Match> {
        let mut out = Vec::new();
        let mut pos = 0;
        let uni = self.fallback.flags().contains(Flags::UNICODE);
        while let Ok(Some(m)) = self
            .search_with_bt_cap(input, pos, DEFAULT_MAX_STEPS, DEFAULT_BT_CAP)
            .0
        {
            let (s, e) = m.range;
            out.push(m);
            if s < e {
                pos = e;
            } else if e < input.len() {
                pos = input.advance(e, uni);
            } else {
                break;
            }
        }
        out
    }

    fn search_with_bt_cap<I: JitInput + ?Sized>(
        &self,
        input: &I,
        start: usize,
        max_steps: u64,
        bt_cap: usize,
    ) -> (Result<Option<Match>, RegexError>, bool) {
        let mut fallback_bt = Vec::new();
        JIT_BT_STACK.with(|cell| {
            let mut guard = cell.try_borrow_mut().ok();
            let bt_slice: &mut [u64] = if let Some(ref mut buf) = guard {
                if buf.len() < bt_cap {
                    buf.resize(bt_cap, 0);
                }
                &mut buf[..bt_cap]
            } else {
                fallback_bt.resize(bt_cap, 0);
                &mut fallback_bt[..bt_cap]
            };
            self.search_with_bt_buf(input, start, max_steps, bt_slice)
        })
    }

    fn search_with_bt_buf<I: JitInput + ?Sized>(
        &self,
        input: &I,
        start: usize,
        max_steps: u64,
        bt_slice: &mut [u64],
    ) -> (Result<Option<Match>, RegexError>, bool) {
        let prog = self.fallback.program();
        let region = I::region(self);
        let sticky = prog.flags.contains(Flags::STICKY);
        let uni = prog.flags.contains(Flags::UNICODE);
        let cap_slots = usize::from(prog.capture_count) * 2;
        let mark_count = usize::from(prog.mark_count);

        let mut captures = Scratch::<i64, INLINE_SLOTS>::new(cap_slots, -1);
        let mut marks = Scratch::<i64, INLINE_SLOTS>::new(mark_count, 0);

        if uses_inline_scan(prog) {
            if start > input.len() {
                return (Ok(None), false);
            }
            let cap_slice = captures.as_mut_slice();
            let mark_slice = marks.as_mut_slice();
            let mut state = JitMatchState {
                input_ptr: input.raw_ptr(),
                input_len: input.len(),
                start_pos: start,
                match_start: start,
                match_end: start,
                captures_ptr: cap_slice.as_mut_ptr(),
                capture_slots: cap_slice.len(),
                bt_stack_ptr: bt_slice.as_mut_ptr(),
                bt_cap: bt_slice.len(),
                bt_sp: 0,
                marks_ptr: mark_slice.as_mut_ptr(),
                mark_count: mark_slice.len(),
                steps_left: max_steps,
                status: JitStatus::NoMatch as u32,
                batch_ptr: core::ptr::null_mut(),
                batch_cap: 0,
                batch_len: 0,
            };
            return match trampoline::invoke(region, &mut state) {
                JitStatus::Matched => (Ok(Some(build_match(&state, cap_slice))), false),
                JitStatus::NoMatch => (Ok(None), false),
                JitStatus::StepLimit => (Err(RegexError::StepLimitExceeded), false),
                JitStatus::StackOverflow => (
                    self.fallback
                        .search(input, state.match_start, state.steps_left),
                    true,
                ),
            };
        }

        let mut steps_left = max_steps;
        let mut pos = start;
        while let Some(cand) = find_pf(input, pos, &prog.prefilter, sticky, uni) {
            let cap_slice = captures.as_mut_slice();
            let mark_slice = marks.as_mut_slice();
            if !cap_slice.is_empty() {
                cap_slice.fill(-1);
            }
            if !mark_slice.is_empty() {
                mark_slice.fill(0);
            }

            let mut state = JitMatchState {
                input_ptr: input.raw_ptr(),
                input_len: input.len(),
                start_pos: cand,
                match_start: cand,
                match_end: cand,
                captures_ptr: cap_slice.as_mut_ptr(),
                capture_slots: cap_slice.len(),
                bt_stack_ptr: bt_slice.as_mut_ptr(),
                bt_cap: bt_slice.len(),
                bt_sp: 0,
                marks_ptr: mark_slice.as_mut_ptr(),
                mark_count: mark_slice.len(),
                steps_left,
                status: JitStatus::NoMatch as u32,
                batch_ptr: core::ptr::null_mut(),
                batch_cap: 0,
                batch_len: 0,
            };

            let status = trampoline::invoke(region, &mut state);
            steps_left = state.steps_left;
            match status {
                JitStatus::Matched => {
                    return (Ok(Some(build_match(&state, cap_slice))), false);
                }
                JitStatus::NoMatch => {
                    if sticky {
                        break;
                    }
                    pos = input.advance(cand, uni);
                }
                JitStatus::StepLimit => {
                    return (Err(RegexError::StepLimitExceeded), false);
                }
                JitStatus::StackOverflow => {
                    return (self.fallback.search(input, cand, steps_left), true);
                }
            }
        }
        (Ok(None), false)
    }
}

fn write_captures(cap_slice: &[i64], out: &mut [Option<(usize, usize)>]) {
    for (dst, pair) in out.iter_mut().zip(cap_slice.chunks_exact(2)) {
        *dst = usize::try_from(pair[0])
            .ok()
            .zip(usize::try_from(pair[1]).ok());
    }
}

fn build_match(state: &JitMatchState, cap_slice: &[i64]) -> Match {
    let captures = if cap_slice.is_empty() {
        Vec::new()
    } else {
        cap_slice
            .chunks_exact(2)
            .map(|pair| {
                let s = usize::try_from(pair[0]).ok()?;
                let e = usize::try_from(pair[1]).ok()?;
                Some((s, e))
            })
            .collect()
    };
    Match {
        range: (state.match_start, state.match_end),
        captures,
    }
}

trait JitInput: Input {
    fn raw_ptr(&self) -> *const u8;
    fn region(jit: &JitRegex) -> &ExecRegion;
}

impl JitInput for [u8] {
    fn raw_ptr(&self) -> *const u8 {
        self.as_ptr()
    }

    fn region(jit: &JitRegex) -> &ExecRegion {
        &jit.latin1
    }
}

impl JitInput for [u16] {
    fn raw_ptr(&self) -> *const u8 {
        self.as_ptr().cast()
    }

    fn region(jit: &JitRegex) -> &ExecRegion {
        &jit.utf16
    }
}

enum Scratch<T: Copy, const N: usize> {
    Empty,
    Inline([T; N], usize),
    Heap(Vec<T>),
}

impl<T: Copy, const N: usize> Scratch<T, N> {
    fn new(len: usize, init: T) -> Self {
        if len == 0 {
            Self::Empty
        } else if len <= N {
            Self::Inline([init; N], len)
        } else {
            Self::Heap(vec![init; len])
        }
    }

    fn as_mut_slice(&mut self) -> &mut [T] {
        match self {
            Self::Empty => &mut [],
            Self::Inline(buf, len) => &mut buf[..*len],
            Self::Heap(vec) => vec.as_mut_slice(),
        }
    }
}

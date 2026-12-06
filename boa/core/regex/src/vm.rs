//! Monomorphized Latin-1 and UTF-16 explicit-stack backtracking VM.

#![forbid(unsafe_code)]

use crate::char_class::{ascii_bit, canonicalize, is_line_terminator, is_word_char};
use crate::compiler::Res;
use crate::ir::{
    ClassId, GroupId, Inst, LookaroundKind, MarkId, Pc, Prefilter, Program, SubProgramId,
};
use crate::parser::compile_source;
use crate::{Flags, RegexError};

/// Default maximum bytecode steps executed per match attempt before aborting.
pub const DEFAULT_MAX_STEPS: u64 = 10_000_000;

/// Successful regular expression match with full range and 1-based capture ranges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    /// Half-open code-unit range `(start, end)` of the entire match.
    pub range: (usize, usize),
    /// Half-open ranges for 1-based capturing groups (`captures[0]` is group `1`).
    pub captures: Vec<Option<(usize, usize)>>,
}
impl Match {
    /// Returns the range of group `index` (`0` is the whole match, `1..=N` are captures).
    #[must_use]
    pub fn group(&self, index: usize) -> Option<(usize, usize)> {
        index.checked_sub(1).map_or(Some(self.range), |i| {
            self.captures.get(i).copied().flatten()
        })
    }
    /// Returns the range of the named capture group `name`, if defined and matched.
    #[must_use]
    pub fn named_group(&self, regex: &CompiledRegex, name: &str) -> Option<(usize, usize)> {
        let (_, id) = regex.named_groups().iter().find(|(n, _)| n == name)?;
        self.group(usize::from(id.0))
    }
}
/// Compiled ECMAScript regular expression ready for Latin-1 or UTF-16 execution.
#[derive(Debug, Clone)]
pub struct CompiledRegex {
    program: Program,
}
impl CompiledRegex {
    /// Parses and compiles `pattern` with `flags` into optimized linear bytecode.
    /// # Errors
    /// Returns [`RegexError::Syntax`], [`RegexError::Unsupported`], or [`RegexError::TooComplex`].
    pub fn compile(pattern: &str, flags: Flags) -> Result<Self, RegexError> {
        let program = compile_source(pattern, flags)?;
        Ok(Self { program })
    }
    /// Returns the flags with which this regex was compiled.
    #[must_use]
    pub const fn flags(&self) -> Flags {
        self.program.flags
    }
    /// Returns the number of capturing groups (excluding group `0`).
    #[must_use]
    pub const fn capture_count(&self) -> usize {
        self.program.capture_count as usize
    }
    /// Returns `(name, GroupId)` entries for named capturing groups.
    #[must_use]
    pub fn named_groups(&self) -> &[(String, GroupId)] {
        &self.program.named_groups
    }
    /// Returns the compile-time prefilter extracted from the pattern.
    #[must_use]
    pub const fn prefilter(&self) -> &Prefilter {
        &self.program.prefilter
    }
    /// Returns the main compiled instruction stream.
    #[must_use]
    pub fn instructions(&self) -> &[Inst] {
        &self.program.instructions
    }
    pub(crate) const fn program(&self) -> &Program {
        &self.program
    }
    /// Finds the first match in a Latin-1 buffer at or after `start`.
    #[must_use]
    pub fn find_latin1(&self, s: &[u8], start: usize) -> Option<Match> {
        self.search(s, start, DEFAULT_MAX_STEPS).unwrap_or(None)
    }
    /// Finds the first match in a UTF-16 buffer at or after `start`.
    #[must_use]
    pub fn find_utf16(&self, s: &[u16], start: usize) -> Option<Match> {
        self.search(s, start, DEFAULT_MAX_STEPS).unwrap_or(None)
    }
    /// Finds the first match in a `&str` at or after UTF-16 offset `start_utf16`.
    #[must_use]
    pub fn find_str(&self, s: &str, start_utf16: usize) -> Option<Match> {
        if s.is_ascii() {
            return self.find_latin1(s.as_bytes(), start_utf16);
        }
        self.find_utf16(&s.encode_utf16().collect::<Vec<_>>(), start_utf16)
    }
    /// Finds the first Latin-1 match with an explicit step budget.
    /// # Errors
    /// Returns [`RegexError::StepLimitExceeded`] if execution exceeds `limit`.
    pub fn find_latin1_with_limit(
        &self,
        s: &[u8],
        start: usize,
        limit: u64,
    ) -> Result<Option<Match>, RegexError> {
        self.search(s, start, limit)
    }
    /// Finds the first UTF-16 match with an explicit step budget.
    /// # Errors
    /// Returns [`RegexError::StepLimitExceeded`] if execution exceeds `limit`.
    pub fn find_utf16_with_limit(
        &self,
        s: &[u16],
        start: usize,
        limit: u64,
    ) -> Result<Option<Match>, RegexError> {
        self.search(s, start, limit)
    }
    /// Returns `true` if `s` (Latin-1) matches at or after `start`.
    #[must_use]
    pub fn is_match_latin1(&self, s: &[u8], start: usize) -> bool {
        self.find_latin1(s, start).is_some()
    }
    /// Returns `true` if `s` (UTF-16) matches at or after `start`.
    #[must_use]
    pub fn is_match_utf16(&self, s: &[u16], start: usize) -> bool {
        self.find_utf16(s, start).is_some()
    }
    /// Collects all non-overlapping matches across a Latin-1 buffer.
    #[must_use]
    pub fn find_all_latin1(&self, s: &[u8]) -> Vec<Match> {
        self.find_all(s)
    }
    /// Collects all non-overlapping matches across a UTF-16 buffer.
    #[must_use]
    pub fn find_all_utf16(&self, s: &[u16]) -> Vec<Match> {
        self.find_all(s)
    }
    fn find_all<I: Input + ?Sized>(&self, inp: &I) -> Vec<Match> {
        let (mut out, mut pos, uni) = (Vec::new(), 0, self.program.flags.contains(Flags::UNICODE));
        while let Ok(Some(m)) = self.search(inp, pos, DEFAULT_MAX_STEPS) {
            let (s, e) = m.range;
            out.push(m);
            if s < e {
                pos = e;
            } else if e < inp.len() {
                pos = inp.advance(e, uni);
            } else {
                break;
            }
        }
        out
    }
    pub(crate) fn search<I: Input + ?Sized>(
        &self,
        inp: &I,
        start: usize,
        limit: u64,
    ) -> Res<Option<Match>> {
        let prog = &self.program;
        let mut vm = Vm {
            prog,
            inp,
            slots: vec![None; usize::from(prog.capture_count) * 2],
            marks: vec![0; usize::from(prog.mark_count)],
            undo: Vec::new(),
            stack: Vec::new(),
            steps: 0,
            limit,
            rev: false,
        };
        let (sticky, uni, mut pos) = (
            prog.flags.contains(Flags::STICKY),
            prog.flags.contains(Flags::UNICODE),
            start,
        );
        while let Some(cand) = find_pf(inp, pos, &prog.prefilter, sticky, uni) {
            vm.slots.fill(None);
            vm.marks.fill(0);
            vm.undo.clear();
            vm.stack.clear();
            if let Some(end) = vm.exec(&prog.instructions, cand)? {
                let captures = vm.slots.chunks_exact(2).map(|x| x[0].zip(x[1])).collect();
                let range = (cand, end);
                return Ok(Some(Match { range, captures }));
            }
            if sticky {
                break;
            }
            pos = inp.advance(cand, uni);
        }
        Ok(None)
    }
}
pub(crate) trait Input {
    fn len(&self) -> usize;
    fn unit(&self, i: usize) -> u16;
    fn step(&self, pos: usize, rev: bool, uni: bool) -> Option<(u32, usize)>;
    fn advance(&self, pos: usize, uni: bool) -> usize;
    fn is_trailing_surrogate_at(&self, pos: usize) -> bool;
    fn find_ascii_byte(&self, start: usize, needle: u8) -> Option<usize>;
}
impl Input for [u8] {
    fn len(&self) -> usize {
        self.len()
    }
    fn unit(&self, i: usize) -> u16 {
        u16::from(self[i])
    }
    fn step(&self, pos: usize, rev: bool, _: bool) -> Option<(u32, usize)> {
        let i = if rev { pos.checked_sub(1)? } else { pos };
        Some((u32::from(*self.get(i)?), if rev { i } else { i + 1 }))
    }
    fn advance(&self, pos: usize, _uni: bool) -> usize {
        pos.saturating_add(1)
    }
    fn is_trailing_surrogate_at(&self, _pos: usize) -> bool {
        false
    }
    fn find_ascii_byte(&self, start: usize, needle: u8) -> Option<usize> {
        let hay = self.get(start..)?;
        find_byte_swar(hay, needle).map(|rel| start + rel)
    }
}
impl Input for [u16] {
    fn len(&self) -> usize {
        self.len()
    }
    fn unit(&self, i: usize) -> u16 {
        self[i]
    }
    fn step(&self, pos: usize, rev: bool, uni: bool) -> Option<(u32, usize)> {
        let i = if rev { pos.checked_sub(1)? } else { pos };
        let u = *self.get(i)?;
        let (hi, lo, nxt) = match (rev, uni) {
            (true, true) if i > 0 => (self[i - 1], u, i - 1),
            (false, true) if i + 1 < self.len() => (u, self[i + 1], i + 2),
            _ => return Some((u32::from(u), if rev { i } else { i + 1 })),
        };
        if (0xD800..=0xDBFF).contains(&hi) && (0xDC00..=0xDFFF).contains(&lo) {
            let cp = 0x1_0000 + ((u32::from(hi) - 0xD800) << 10) + (u32::from(lo) - 0xDC00);
            return Some((cp, nxt));
        }
        Some((u32::from(u), if rev { i } else { i + 1 }))
    }
    fn advance(&self, pos: usize, uni: bool) -> usize {
        if uni
            && pos + 1 < self.len()
            && (0xD800..=0xDBFF).contains(&self[pos])
            && (0xDC00..=0xDFFF).contains(&self[pos + 1])
        {
            return pos + 2;
        }
        pos.saturating_add(1)
    }
    fn is_trailing_surrogate_at(&self, pos: usize) -> bool {
        pos > 0
            && pos < self.len()
            && (0xD800..=0xDBFF).contains(&self[pos - 1])
            && (0xDC00..=0xDFFF).contains(&self[pos])
    }
    fn find_ascii_byte(&self, start: usize, needle: u8) -> Option<usize> {
        let target = u16::from(needle);
        (start..self.len()).find(|&i| self[i] == target)
    }
}

#[inline]
fn find_byte_swar(hay: &[u8], needle: u8) -> Option<usize> {
    let mut i = 0;
    let splat = u64::from_ne_bytes([needle; 8]);
    while i + 8 <= hay.len() {
        let chunk = u64::from_le_bytes([
            hay[i],
            hay[i + 1],
            hay[i + 2],
            hay[i + 3],
            hay[i + 4],
            hay[i + 5],
            hay[i + 6],
            hay[i + 7],
        ]);
        let x = chunk ^ splat;
        let has_zero = x.wrapping_sub(0x0101_0101_0101_0101) & !x & 0x8080_8080_8080_8080;
        if has_zero != 0 {
            return Some(i + ((has_zero.trailing_zeros() as usize) >> 3));
        }
        i += 8;
    }
    while i < hay.len() {
        if hay[i] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}
pub(crate) fn find_pf<I: Input + ?Sized>(
    inp: &I,
    pos: usize,
    pf: &Prefilter,
    sticky: bool,
    uni: bool,
) -> Option<usize> {
    let n = inp.len();
    let pre = |p: &[u16], i: usize| p.iter().enumerate().all(|(k, &u)| inp.unit(i + k) == u);
    match pf {
        Prefilter::None => (pos <= n).then_some(pos),
        Prefilter::StartAnchor => (pos == 0).then_some(0),
        Prefilter::LiteralPrefix(p) => {
            let max = n.checked_sub(p.len())?;
            (!p.is_empty() && pos <= max).then_some(())?;
            if sticky {
                return ((!uni || !inp.is_trailing_surrogate_at(pos)) && pre(p, pos))
                    .then_some(pos);
            }
            if let Ok(first) = u8::try_from(p[0])
                && first < 128
            {
                let mut cur = pos;
                while let Some(hit) = inp.find_ascii_byte(cur, first) {
                    if hit > max {
                        return None;
                    }
                    if (!uni || !inp.is_trailing_surrogate_at(hit)) && pre(p, hit) {
                        return Some(hit);
                    }
                    cur = hit + 1;
                }
                return None;
            }
            (pos..=max).find(|&i| (!uni || !inp.is_trailing_surrogate_at(i)) && pre(p, i))
        }
        Prefilter::AsciiStartBitmap(b) => {
            let end = if sticky {
                pos.saturating_add(1).min(n)
            } else {
                n
            };
            (pos..end).find(|&i| ascii_bit(*b, u32::from(inp.unit(i))))
        }
        &Prefilter::InnerByteAfterClass {
            byte,
            class_bits,
            min_len,
            max_len,
        } => {
            if sticky {
                return (pos <= n).then_some(pos);
            }
            let min_l = min_len as usize;
            let mut search_from = pos.checked_add(min_l)?;
            while let Some(hit) = inp.find_ascii_byte(search_from, byte) {
                let floor = max_len.map_or(pos, |mx| pos.max(hit.saturating_sub(mx as usize)));
                let mut left = hit;
                while left > floor && ascii_bit(class_bits, u32::from(inp.unit(left - 1))) {
                    left -= 1;
                }
                if hit - left >= min_l {
                    return Some(left);
                }
                search_from = hit + 1;
            }
            None
        }
    }
}
enum Undo {
    Cap(usize, Option<usize>),
    Mark(MarkId, usize),
}
enum Frame {
    Choice(Pc, usize, usize),
    Range(Pc, usize, usize, usize),
}
#[derive(Clone, Copy)]
enum Atom {
    Char(u32, bool),
    Class(ClassId),
    Any(bool),
}
struct Vm<'a, I: Input + ?Sized> {
    prog: &'a Program,
    inp: &'a I,
    slots: Vec<Option<usize>>,
    marks: Vec<usize>,
    undo: Vec<Undo>,
    stack: Vec<Frame>,
    steps: u64,
    limit: u64,
    rev: bool,
}
impl<I: Input + ?Sized> Vm<'_, I> {
    fn exec(&mut self, insts: &[Inst], start: usize) -> Res<Option<usize>> {
        let (base, mut pc, mut pos) = (self.stack.len(), Pc(0), start);
        loop {
            self.steps += 1;
            if self.steps > self.limit {
                return Err(RegexError::StepLimitExceeded);
            }
            let next = Pc(pc.0 + 1);
            match insts[pc.0 as usize] {
                Inst::Match => {
                    self.stack.truncate(base);
                    return Ok(Some(pos));
                }
                Inst::Jump(t) => pc = t,
                Inst::Split { first, second } => {
                    self.stack.push(Frame::Choice(second, pos, self.undo.len()));
                    pc = first;
                }
                inst => {
                    if self.step_inst(inst, next, &mut pos)? {
                        pc = next;
                    } else if let Some((np, npos)) = self.backtrack(base) {
                        (pc, pos) = (np, npos);
                    } else {
                        return Ok(None);
                    }
                }
            }
        }
    }
    fn step_inst(&mut self, inst: Inst, next: Pc, pos: &mut usize) -> Res<bool> {
        let p = *pos;
        let ok = match inst {
            Inst::Match | Inst::Jump(_) | Inst::Split { .. } => unreachable!(),
            Inst::SaveStart(g) => self.save(usize::from(g.0 - 1) * 2, Some(p)),
            Inst::SaveEnd(g) => self.save(usize::from(g.0 - 1) * 2 + 1, Some(p)),
            Inst::ClearCaptures { start: s, end: e } => {
                for k in (s.0 - 1) * 2..e.0 * 2 {
                    self.save(usize::from(k), None);
                }
                true
            }
            Inst::SetMark(m) => {
                let cur = &mut self.marks[usize::from(m.0)];
                if *cur != p {
                    self.undo.push(Undo::Mark(m, *cur));
                    *cur = p;
                }
                true
            }
            Inst::CheckProgress(m) => p != self.marks[usize::from(m.0)],
            Inst::Lookaround { kind, subprogram } => return self.look(kind, subprogram, p),
            Inst::Backref { group, ignore_case } => self.backref(pos, group, ignore_case),
            Inst::MatchChar(ch) => self.step_atom(pos, Atom::Char(ch, false)),
            Inst::MatchCharNoCase(f) => self.step_atom(pos, Atom::Char(f, true)),
            Inst::MatchAny { dot_all } => self.step_atom(pos, Atom::Any(dot_all)),
            Inst::MatchClass(id) => self.step_atom(pos, Atom::Class(id)),
            Inst::MatchLiteral {
                offset: o,
                len: l,
                ignore_case: ic,
            } => {
                let (mut cur, lits) = (p, &self.prog.literals[o as usize..(o + l) as usize]);
                let hit = lits
                    .iter()
                    .all(|&c| self.step_atom(&mut cur, Atom::Char(c, ic)));
                hit.then(|| *pos = cur).is_some()
            }
            Inst::RepeatCharGreedy {
                ch,
                min,
                max,
                ignore_case: ic,
            } => self.rep(Atom::Char(ch, ic), (min, max), next, pos),
            Inst::RepeatClassGreedy { class, min, max } => {
                self.rep(Atom::Class(class), (min, max), next, pos)
            }
            Inst::RepeatAnyGreedy { dot_all, min, max } => {
                self.rep(Atom::Any(dot_all), (min, max), next, pos)
            }
            Inst::AnchorStart { multiline: ml } => {
                p == 0 || (ml && is_line_terminator(u32::from(self.inp.unit(p - 1))))
            }
            Inst::AnchorEnd { multiline: ml } => {
                p == self.inp.len() || (ml && is_line_terminator(u32::from(self.inp.unit(p))))
            }
            Inst::WordBoundary { negated } => {
                let w = |i| is_word_char(u32::from(self.inp.unit(i)), self.prog.flags);
                ((p > 0 && w(p - 1)) != (p < self.inp.len() && w(p))) != negated
            }
        };
        Ok(ok)
    }
    fn step_atom(&self, pos: &mut usize, atom: Atom) -> bool {
        let uni = self.prog.flags.contains(Flags::UNICODE);
        let Some((cp, n)) = self.inp.step(*pos, self.rev, uni) else {
            return false;
        };
        let ok = match atom {
            Atom::Char(t, ic) => (if ic { canonicalize(cp, uni) } else { cp }) == t,
            Atom::Class(id) => self.prog.classes[id.0 as usize].matches_u32(cp),
            Atom::Any(all) => all || !is_line_terminator(cp),
        };
        if ok {
            *pos = n;
        }
        ok
    }
    fn rep(&mut self, a: Atom, (lo, hi): (u32, Option<u32>), pc: Pc, pos: &mut usize) -> bool {
        let (mut cur, mut cnt, mut min_p, lim) = (*pos, 0u32, *pos, hi.unwrap_or(u32::MAX));
        while cnt < lim && self.step_atom(&mut cur, a) {
            cnt += 1;
            min_p = if cnt == lo { cur } else { min_p };
        }
        if cnt < lo {
            return false;
        }
        if cnt > lo {
            self.stack
                .push(Frame::Range(pc, min_p, cur, self.undo.len()));
        }
        *pos = cur;
        true
    }
    fn backref(&self, pos: &mut usize, g: GroupId, ic: bool) -> bool {
        let b = usize::from(g.0.saturating_sub(1)) * 2;
        let (cs, ce) = match self.slots.get(b..b + 2) {
            Some(&[Some(s), Some(e)]) if s <= e => (s, e),
            _ => return true,
        };
        let len = ce - cs;
        if (!self.rev && *pos + len > self.inp.len()) || (self.rev && *pos < len) {
            return false;
        }
        let dst = if self.rev { *pos - len } else { *pos };
        let (uni, end, mut pa, mut pb) =
            (self.prog.flags.contains(Flags::UNICODE), dst + len, cs, dst);
        let st = |i| self.inp.step(i, false, uni);
        let f = |c| if ic { canonicalize(c, uni) } else { c };
        while pa < ce && pb < end {
            match st(pa).zip(st(pb)) {
                Some(((ca, na), (cb, nb))) if na <= ce && nb <= end && f(ca) == f(cb) => {
                    (pa, pb) = (na, nb);
                }
                _ => return false,
            }
        }
        let ok = pa == ce && pb == end;
        if ok {
            *pos = if self.rev { dst } else { end };
        }
        ok
    }
    fn look(&mut self, kind: LookaroundKind, id: SubProgramId, pos: usize) -> Res<bool> {
        let (saved, prev, pos_ok) = (self.undo.len(), self.rev, kind.is_positive());
        self.rev = kind.is_behind();
        let res = self.exec(&self.prog.subprograms[id.0 as usize], pos);
        self.rev = prev;
        let hit = res?.is_some();
        if !pos_ok || !hit {
            self.rollback(saved);
        }
        Ok(hit == pos_ok)
    }
    fn backtrack(&mut self, base: usize) -> Option<(Pc, usize)> {
        let top = (self.stack.len() > base)
            .then(|| self.stack.pop())
            .flatten()?;
        let uni = self.prog.flags.contains(Flags::UNICODE);
        match top {
            Frame::Choice(pc, pos, undo) => {
                self.rollback(undo);
                Some((pc, pos))
            }
            Frame::Range(pc, min, cur, undo) => {
                let s = self.inp.step(cur, !self.rev, uni).map_or(min, |(_, p)| p);
                self.rollback(undo);
                if s != min {
                    self.stack.push(Frame::Range(pc, min, s, undo));
                }
                Some((pc, s))
            }
        }
    }
    fn save(&mut self, slot: usize, val: Option<usize>) -> bool {
        if self.slots[slot] != val {
            self.undo.push(Undo::Cap(slot, self.slots[slot]));
            self.slots[slot] = val;
        }
        true
    }
    fn rollback(&mut self, target: usize) {
        for u in self.undo.drain(target..).rev() {
            match u {
                Undo::Cap(s, p) => self.slots[s] = p,
                Undo::Mark(m, p) => self.marks[usize::from(m.0)] = p,
            }
        }
    }
}

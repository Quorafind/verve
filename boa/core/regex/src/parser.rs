//! Single-pass recursive-descent ECMAScript regex parser emitting linear bytecode.

#![forbid(unsafe_code)]

use crate::char_class::{MAX_CP, canonicalize};
use crate::compiler::{
    AtomKind, Res, apply_quant, emit, emit_shifted, extract_prefilter, merge_lit, to_u32,
};
use crate::ir::{ClassId, GroupId, Inst, LookaroundKind as Lk, Pc, Program, SubProgramId};
use crate::{CharClass, Flags, RegexError};

const MAX_DEPTH: usize = 128;
const fn err(pos: usize, msg: &'static str) -> RegexError {
    RegexError::syntax(pos, msg)
}

pub(crate) fn compile_source(src: &str, flags: Flags) -> Res<Program> {
    let mut p = Parser {
        src,
        ..Parser::default()
    };
    p.prog.flags = flags;
    p.disj()?;
    if p.pos < p.src.len() {
        return Err(err(p.pos, "unmatched closing parenthesis"));
    }
    p.emit(Inst::Match)?;
    p.prog.prefilter = extract_prefilter(&p.prog);
    Ok(p.prog)
}

#[derive(Default)]
struct Parser<'a> {
    src: &'a str,
    pos: usize,
    depth: usize,
    rev: bool,
    prog: Program,
}

impl Parser<'_> {
    fn pc(&self) -> Res<Pc> {
        to_u32(self.prog.instructions.len()).map(Pc)
    }
    fn emit(&mut self, inst: Inst) -> Res<()> {
        emit(&mut self.prog.instructions, inst)
    }
    fn emit_ch(&mut self, cp: u32) -> Res<u32> {
        if self.has(Flags::IGNORE_CASE) {
            let f = canonicalize(cp, self.has(Flags::UNICODE));
            self.emit(Inst::MatchCharNoCase(f))?;
            return Ok(f);
        }
        self.emit(Inst::MatchChar(cp))?;
        Ok(cp)
    }
    fn disj(&mut self) -> Res<()> {
        let (mut start, mut jumps) = (self.pc()?, Vec::new());
        self.alt()?;
        while self.eat(b"|") {
            let body = self.prog.instructions.split_off(start.0 as usize);
            self.emit(Inst::Jump(Pc(0)))?;
            emit_shifted(&mut self.prog.instructions, &body, start.0)?;
            jumps.push(self.pc()?);
            self.emit(Inst::Jump(Pc(0)))?;
            let (first, second) = (Pc(start.0 + 1), self.pc()?);
            self.prog.instructions[start.0 as usize] = Inst::Split { first, second };
            start = second;
            self.alt()?;
        }
        let after = self.pc()?;
        for j in jumps {
            self.prog.instructions[j.0 as usize] = Inst::Jump(after);
        }
        Ok(())
    }
    fn alt(&mut self) -> Res<()> {
        let (alt_start, mut spans, mut lit_pc) = (self.prog.instructions.len(), Vec::new(), None);
        while self.rest().first().is_some_and(|&b| b != b'|' && b != b')') {
            let (pos, start) = (self.pos, self.prog.instructions.len());
            let lo = self.prog.capture_count;
            let (ok, kind) = self.atom()?;
            if let Some(q) = self.quant()? {
                if !ok {
                    return Err(err(pos, "target is not quantifiable"));
                }
                apply_quant(&mut self.prog, start, q, kind, lo)?;
                lit_pc = None;
            } else if let (false, AtomKind::Char(_)) = (self.rev, kind) {
                if let Some(prev) = lit_pc {
                    merge_lit(&mut self.prog, prev)?;
                } else {
                    lit_pc = Some(start);
                }
            } else {
                lit_pc = None;
            }
            if self.rev {
                spans.push((start, self.prog.instructions.len()));
            }
        }
        if self.rev && spans.len() > 1 {
            let buf = self.prog.instructions.split_off(alt_start);
            for (s, e) in spans.into_iter().rev() {
                let seg = &buf[s - alt_start..e - alt_start];
                emit_shifted(&mut self.prog.instructions, seg, to_u32(s)?)?;
            }
        }
        Ok(())
    }
    fn atom(&mut self) -> Res<(bool, AtomKind)> {
        let pos = self.pos;
        let b = *self.rest().first().ok_or(err(pos, "unexpected end"))?;
        match b {
            b'^' | b'$' | b'.' => {
                self.pos += 1;
                let (ml, dot_all) = (self.has(Flags::MULTILINE), self.has(Flags::DOT_ALL));
                let (ok, kind, inst) = match b {
                    b'^' => (false, AtomKind::Other, Inst::AnchorStart { multiline: ml }),
                    b'$' => (false, AtomKind::Other, Inst::AnchorEnd { multiline: ml }),
                    _ => (true, AtomKind::Dot, Inst::MatchAny { dot_all }),
                };
                self.emit(inst)?;
                Ok((ok, kind))
            }
            b'(' => self.group(),
            b'[' => Ok((true, AtomKind::Class(self.char_class()?))),
            b'\\' => self.escape_atom(),
            b'*' | b'+' | b'?' => Err(err(pos, "nothing to repeat")),
            b'{' if self.brace_quant()?.is_some() => Err(err(pos, "nothing to repeat")),
            b'{' | b'}' | b']' if self.has(Flags::UNICODE) => {
                Err(err(pos, "lone syntax character"))
            }
            _ => {
                let ch = self.next_ch()?;
                let cp = u32::from(ch);
                if cp > 0xFFFF && !self.has(Flags::UNICODE) {
                    let mut u = [0u16; 2];
                    ch.encode_utf16(&mut u);
                    for x in if self.rev { [u[1], u[0]] } else { u } {
                        self.emit_ch(u32::from(x))?;
                    }
                    return Ok((true, AtomKind::Other));
                }
                Ok((true, AtomKind::Char(self.emit_ch(cp)?)))
            }
        }
    }
    fn group(&mut self) -> Res<(bool, AtomKind)> {
        let open = self.pos;
        if self.depth >= MAX_DEPTH {
            return Err(RegexError::TooComplex);
        }
        self.pos += 1;
        let uni = self.has(Flags::UNICODE);
        let (adv, is_cap, look, ok) = match self.rest() {
            [b'?', b':', ..] => (2, false, None, true),
            [b'?', b'=', ..] => (2, false, Some(Lk::PositiveLookahead), !uni),
            [b'?', b'!', ..] => (2, false, Some(Lk::NegativeLookahead), !uni),
            [b'?', b'<', b'=', ..] => (3, false, Some(Lk::PositiveLookbehind), false),
            [b'?', b'<', b'!', ..] => (3, false, Some(Lk::NegativeLookbehind), false),
            [b'?', b'<', ..] => (2, true, None, true),
            [b'?', ..] => return Err(err(self.pos + 1, "invalid group specifier")),
            _ => (0, true, None, true),
        };
        self.pos += adv;
        self.depth += 1;
        if let Some(kind) = look {
            let (saved, prev) = (std::mem::take(&mut self.prog.instructions), self.rev);
            self.rev = kind.is_behind();
            let res = self.disj();
            self.rev = prev;
            res?;
            self.emit(Inst::Match)?;
            let sub = std::mem::replace(&mut self.prog.instructions, saved);
            let subprogram = SubProgramId(to_u32(self.prog.subprograms.len())?);
            self.prog.subprograms.push(sub);
            self.emit(Inst::Lookaround { kind, subprogram })?;
        } else if is_cap {
            let n = self.prog.capture_count.checked_add(1);
            let id = GroupId(n.ok_or(RegexError::TooComplex)?);
            if adv == 2 {
                let (np, name) = (self.pos, self.group_name()?);
                if self.prog.named_groups.iter().any(|(x, _)| x == &name) {
                    return Err(err(np, "duplicate group name"));
                }
                self.prog.named_groups.push((name, id));
            }
            self.prog.capture_count = id.0;
            let (s, e) = (Inst::SaveStart, Inst::SaveEnd);
            self.emit(if self.rev { e(id) } else { s(id) })?;
            self.disj()?;
            self.emit(if self.rev { s(id) } else { e(id) })?;
        } else {
            self.disj()?;
        }
        self.depth -= 1;
        if !self.eat(b")") {
            return Err(err(open, "unterminated group"));
        }
        Ok((ok, AtomKind::Other))
    }
    fn group_name(&mut self) -> Res<String> {
        let tail = &self.src[self.pos..];
        let end = tail
            .find('>')
            .ok_or(err(self.pos, "unterminated group name"))?;
        let name = &tail[..end];
        let ok = name.bytes().enumerate().all(|(i, b)| {
            matches!(b, b'_' | b'$' | b'A'..=b'Z' | b'a'..=b'z' | 128..=255)
                || (i > 0 && b.is_ascii_digit())
        });
        if name.is_empty() || !ok {
            return Err(err(self.pos, "invalid group name"));
        }
        self.pos += end + 1;
        Ok(name.to_owned())
    }
    fn push_class(&mut self, cc: CharClass) -> Res<ClassId> {
        let cid = ClassId(to_u32(self.prog.classes.len())?);
        self.prog.classes.push(cc);
        self.emit(Inst::MatchClass(cid))?;
        Ok(cid)
    }
    fn char_class(&mut self) -> Res<ClassId> {
        let open = self.pos;
        self.pos += 1;
        let neg = self.eat(b"^");
        let mut cc = CharClass::new(neg, self.has(Flags::IGNORE_CASE), self.has(Flags::UNICODE));
        while !self.eat(b"]") {
            if self.pos >= self.src.len() {
                return Err(err(open, "unterminated character class"));
            }
            let pos = self.pos;
            let fst = self.class_item(&mut cc)?;
            if self.rest().first() == Some(&b'-') && self.rest().get(1) != Some(&b']') {
                self.pos += 1;
                match (fst, self.class_item(&mut cc)?) {
                    (Some(lo), Some(hi)) if lo <= hi => cc.add_range(lo, hi),
                    _ => return Err(err(pos, "character class range out of order")),
                }
            } else if let Some(cp) = fst {
                cc.add_range(cp, cp);
            }
        }
        self.push_class(cc)
    }
    fn class_item(&mut self, cc: &mut CharClass) -> Res<Option<u32>> {
        if !self.eat(b"\\") {
            return Ok(Some(u32::from(self.next_ch()?)));
        }
        let esc = self.pos - 1;
        let ch = self.next_ch().map_err(|_| err(esc, "trailing backslash"))?;
        if cc.add_shorthand(ch) {
            return Ok(None);
        }
        if ch == 'b' {
            return Ok(Some(0x08));
        }
        self.char_esc(ch, esc).map(Some)
    }
    fn escape_atom(&mut self) -> Res<(bool, AtomKind)> {
        let esc = self.pos;
        self.pos += 1;
        let ch = self.next_ch().map_err(|_| err(esc, "trailing backslash"))?;
        let ignore_case = self.has(Flags::IGNORE_CASE);
        let mut cc = CharClass::new(false, ignore_case, self.has(Flags::UNICODE));
        if cc.add_shorthand(ch) {
            return Ok((true, AtomKind::Class(self.push_class(cc)?)));
        }
        let group = match ch {
            'b' | 'B' => {
                self.emit(Inst::WordBoundary { negated: ch == 'B' })?;
                return Ok((false, AtomKind::Other));
            }
            'k' if self.eat(b"<") => {
                let name = self.group_name()?;
                let Some(&(_, id)) = self.prog.named_groups.iter().find(|(n, _)| n == &name) else {
                    return Err(err(esc, "unknown group name"));
                };
                id
            }
            '1'..='9' => {
                let d1 = u16::from(ch as u8 - b'0');
                let d2 = self.rest().first().copied().filter(u8::is_ascii_digit);
                self.pos += usize::from(d2.is_some());
                GroupId(d2.map_or(d1, |b| d1 * 10 + u16::from(b - b'0')))
            }
            _ => {
                let cp = self.char_esc(ch, esc)?;
                return Ok((true, AtomKind::Char(self.emit_ch(cp)?)));
            }
        };
        self.emit(Inst::Backref { group, ignore_case })?;
        Ok((true, AtomKind::Other))
    }
    fn char_esc(&mut self, ch: char, esc: usize) -> Res<u32> {
        Ok(match ch {
            'p' | 'P' => return Err(RegexError::Unsupported("unicode property escapes")),
            'n' => 0x0A,
            'r' => 0x0D,
            't' => 0x09,
            'f' => 0x0C,
            'v' => 0x0B,
            '0' => 0,
            'x' | 'u' => {
                let tail = &self.src[self.pos..];
                let (s, adv) = if ch == 'u' && tail.starts_with('{') {
                    let end = tail[1..]
                        .find('}')
                        .ok_or(err(esc, "unterminated unicode"))?;
                    (&tail[1..=end], end + 2)
                } else {
                    let n = if ch == 'x' { 2 } else { 4 };
                    (tail.get(..n).ok_or(err(esc, "invalid hex"))?, n)
                };
                let val = u32::from_str_radix(s, 16)
                    .ok()
                    .filter(|&v| !s.starts_with('+') && v <= MAX_CP)
                    .ok_or(err(esc, "invalid unicode escape"))?;
                self.pos += adv;
                val
            }
            'c' => {
                let Some(&b) = self.rest().first().filter(|b| b.is_ascii_alphabetic()) else {
                    return Err(err(esc, "invalid ctrl"));
                };
                self.pos += 1;
                u32::from(b % 32)
            }
            _ => u32::from(ch),
        })
    }
    fn quant(&mut self) -> Res<Option<(u32, Option<u32>, bool)>> {
        let b = match self.rest().first().copied() {
            Some(b'*') => (0, None),
            Some(b'+') => (1, None),
            Some(b'?') => (0, Some(1)),
            Some(b'{') => return Ok(self.brace_quant()?.map(|(a, b)| (a, b, !self.eat(b"?")))),
            _ => return Ok(None),
        };
        self.pos += 1;
        Ok(Some((b.0, b.1, !self.eat(b"?"))))
    }
    fn brace_quant(&mut self) -> Res<Option<(u32, Option<u32>)>> {
        let num = |t: &str| {
            (!t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
                .then(|| t.parse().unwrap_or(u32::MAX))
        };
        let Some(end) = self.src[self.pos + 1..].find('}') else {
            return Ok(None);
        };
        let s = &self.src[self.pos + 1..self.pos + 1 + end];
        let (a, b) = s.split_once(',').unwrap_or((s, s));
        let mx = (!b.is_empty())
            .then(|| num(b))
            .map_or(Some(None), |o| o.map(Some));
        let Some((min, max)) = num(a).zip(mx) else {
            return Ok(None);
        };
        if max.is_some_and(|m| min > m) {
            return Err(err(self.pos, "quantifier range out of order"));
        }
        self.pos += end + 2;
        Ok(Some((min, max)))
    }
    const fn has(&self, f: Flags) -> bool {
        self.prog.flags.contains(f)
    }
    fn rest(&self) -> &[u8] {
        &self.src.as_bytes()[self.pos..]
    }
    fn eat(&mut self, pat: &[u8]) -> bool {
        let ok = self.rest().starts_with(pat);
        self.pos += usize::from(ok) * pat.len();
        ok
    }
    fn next_ch(&mut self) -> Res<char> {
        let Some(ch) = self.src[self.pos..].chars().next() else {
            return Err(err(self.pos, "unexpected end"));
        };
        self.pos += ch.len_utf8();
        Ok(ch)
    }
}

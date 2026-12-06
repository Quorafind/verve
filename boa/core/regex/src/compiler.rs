//! Optimizing linear bytecode builder and prefilter extractor for ECMAScript regexes.

#![forbid(unsafe_code)]

use crate::char_class::{ascii_bit, ascii_char_bits};
use crate::ir::{ClassId, GroupId, Inst, MarkId, Pc, Prefilter, Program};
use crate::{Flags, RegexError};

pub(crate) type Res<T> = Result<T, RegexError>;
const MAX_INSTS: usize = 65_536;

#[derive(Clone, Copy)]
pub(crate) enum AtomKind {
    Char(u32),
    Dot,
    Class(ClassId),
    Other,
}

pub(crate) fn to_u32(n: usize) -> Res<u32> {
    u32::try_from(n).map_err(|_| RegexError::TooComplex)
}
pub(crate) fn emit(out: &mut Vec<Inst>, inst: Inst) -> Res<()> {
    (out.len() < MAX_INSTS)
        .then(|| out.push(inst))
        .ok_or(RegexError::TooComplex)
}
pub(crate) fn emit_shifted(out: &mut Vec<Inst>, body: &[Inst], old: u32) -> Res<()> {
    let base = to_u32(out.len())?;
    let sh = |pc: Pc| Pc(pc.0 - old + base);
    for &inst in body {
        let mapped = match inst {
            Inst::Jump(t) => Inst::Jump(sh(t)),
            Inst::Split { first, second } => {
                let (first, second) = (sh(first), sh(second));
                Inst::Split { first, second }
            }
            Inst::MatchChar(_)
            | Inst::MatchCharNoCase(_)
            | Inst::MatchLiteral { .. }
            | Inst::MatchAny { .. }
            | Inst::MatchClass(_)
            | Inst::RepeatCharGreedy { .. }
            | Inst::RepeatClassGreedy { .. }
            | Inst::RepeatAnyGreedy { .. }
            | Inst::AnchorStart { .. }
            | Inst::AnchorEnd { .. }
            | Inst::WordBoundary { .. }
            | Inst::SaveStart(_)
            | Inst::SaveEnd(_)
            | Inst::ClearCaptures { .. }
            | Inst::Backref { .. }
            | Inst::Lookaround { .. }
            | Inst::SetMark(_)
            | Inst::CheckProgress(_)
            | Inst::Match => inst,
        };
        emit(out, mapped)?;
    }
    Ok(())
}
pub(crate) fn merge_lit(p: &mut Program, prev: usize) -> Res<()> {
    let Some(Inst::MatchChar(val) | Inst::MatchCharNoCase(val)) = p.instructions.pop() else {
        return Ok(());
    };
    if let Inst::MatchLiteral { len, .. } = &mut p.instructions[prev] {
        *len += 1;
        p.literals.push(val);
    } else if let Inst::MatchChar(a) | Inst::MatchCharNoCase(a) = p.instructions[prev] {
        let offset = to_u32(p.literals.len())?;
        let ignore_case = p.flags.contains(Flags::IGNORE_CASE);
        p.literals.extend([a, val]);
        p.instructions[prev] = Inst::MatchLiteral {
            offset,
            len: 2,
            ignore_case,
        };
    }
    Ok(())
}
pub(crate) fn apply_quant(
    p: &mut Program,
    start: usize,
    (min, max, greedy): (u32, Option<u32>, bool),
    kind: AtomKind,
    lo: u16,
) -> Res<()> {
    let out = &mut p.instructions;
    if max == Some(0) || (min == 1 && max == Some(1)) {
        out.truncate(if max == Some(0) { start } else { out.len() });
        return Ok(());
    }
    let body = out.split_off(start);
    if greedy {
        let ignore_case = p.flags.contains(Flags::IGNORE_CASE);
        let dot_all = p.flags.contains(Flags::DOT_ALL);
        let fast = match kind {
            AtomKind::Char(ch) => Some(Inst::RepeatCharGreedy {
                ch,
                min,
                max,
                ignore_case,
            }),
            AtomKind::Class(class) => Some(Inst::RepeatClassGreedy { class, min, max }),
            AtomKind::Dot => Some(Inst::RepeatAnyGreedy { dot_all, min, max }),
            AtomKind::Other => None,
        };
        if let Some(inst) = fast {
            return emit(out, inst);
        }
    }
    let (base, hi) = (to_u32(start)?, p.capture_count);
    let (cs, ce) = (GroupId(lo + 1), GroupId(hi));
    let clear = (hi > lo).then_some(Inst::ClearCaptures { start: cs, end: ce });
    let emit_b = |out: &mut Vec<Inst>| {
        if let Some(c) = clear {
            emit(out, c)?;
        }
        emit_shifted(out, &body, base)
    };
    for _ in 0..min {
        emit_b(out)?;
    }
    let extra = max.map(|m| m.saturating_sub(min));
    if extra == Some(0) {
        return Ok(());
    }
    let needs_mark = body_can_match_empty(&body, base);
    let mark = if needs_mark {
        let m = MarkId(p.mark_count);
        p.mark_count = p.mark_count.checked_add(1).ok_or(RegexError::TooComplex)?;
        Some(m)
    } else {
        None
    };
    let mut splits = Vec::new();
    for _ in 0..extra.unwrap_or(1) {
        let sp = Pc(to_u32(out.len())?);
        emit(out, Inst::Jump(Pc(0)))?;
        splits.push(sp);
        if let Some(m) = mark {
            emit(out, Inst::SetMark(m))?;
        }
        emit_b(out)?;
        if let Some(m) = mark {
            emit(out, Inst::CheckProgress(m))?;
        }
        if extra.is_none() {
            emit(out, Inst::Jump(sp))?;
        }
    }
    let after = Pc(to_u32(out.len())?);
    for sp in splits {
        let bp = Pc(sp.0 + 1);
        let (first, second) = if greedy { (bp, after) } else { (after, bp) };
        out[sp.0 as usize] = Inst::Split { first, second };
    }
    Ok(())
}
fn body_can_match_empty(body: &[Inst], base: u32) -> bool {
    let end = body.len();
    let mut visited = vec![false; end];
    let mut stack = vec![0usize];
    while let Some(idx) = stack.pop() {
        if idx >= end {
            return true;
        }
        if visited[idx] {
            continue;
        }
        visited[idx] = true;
        match body[idx] {
            Inst::MatchChar(_)
            | Inst::MatchCharNoCase(_)
            | Inst::MatchAny { .. }
            | Inst::MatchClass(_) => {}
            Inst::MatchLiteral { len, .. } if len > 0 => {}
            Inst::RepeatCharGreedy { min, .. }
            | Inst::RepeatClassGreedy { min, .. }
            | Inst::RepeatAnyGreedy { min, .. }
                if min > 0 => {}
            Inst::Jump(t) => {
                if let Some(rel) = t.0.checked_sub(base) {
                    stack.push(rel as usize);
                } else {
                    return true;
                }
            }
            Inst::Split { first, second } => {
                for t in [first, second] {
                    if let Some(rel) = t.0.checked_sub(base) {
                        stack.push(rel as usize);
                    } else {
                        return true;
                    }
                }
            }
            _ => stack.push(idx + 1),
        }
    }
    false
}

fn lit_pf(cps: &[u32], ic: bool, uni: bool) -> Prefilter {
    if ic {
        return match cps.first() {
            Some(&c) if c < 128 && !uni => Prefilter::AsciiStartBitmap(ascii_char_bits(c, true)),
            _ => Prefilter::None,
        };
    }
    let mut out = Vec::with_capacity(cps.len());
    for &cp in cps {
        if let Some(ch) = char::from_u32(cp) {
            out.extend_from_slice(ch.encode_utf16(&mut [0; 2]));
        } else if let Ok(u) = u16::try_from(cp) {
            out.push(u);
        }
    }
    if !out.is_empty() {
        return Prefilter::LiteralPrefix(out);
    }
    Prefilter::None
}
fn merge_pf(lhs: Prefilter, rhs: Prefilter) -> Prefilter {
    let bits = |pf: Prefilter| match pf {
        Prefilter::AsciiStartBitmap(b) => Some(b),
        Prefilter::LiteralPrefix(v) => v
            .first()
            .filter(|&&u| u < 128)
            .map(|&u| ascii_char_bits(u32::from(u), false)),
        Prefilter::None | Prefilter::StartAnchor | Prefilter::InnerByteAfterClass { .. } => None,
    };
    match (lhs, rhs) {
        (Prefilter::StartAnchor, Prefilter::StartAnchor) => Prefilter::StartAnchor,
        (a, b) => bits(a).zip(bits(b)).map_or(Prefilter::None, |(x, y)| {
            Prefilter::AsciiStartBitmap([x[0] | y[0], x[1] | y[1]])
        }),
    }
}
pub(crate) fn prefilter_at(p: &Program, pc: Pc, depth: u8) -> Prefilter {
    let Some(&inst) = p.instructions.get(pc.0 as usize).filter(|_| depth < 16) else {
        return Prefilter::None;
    };
    let (next, d, uni) = (Pc(pc.0 + 1), depth + 1, p.flags.contains(Flags::UNICODE));
    match inst {
        Inst::AnchorStart { multiline: false } => Prefilter::StartAnchor,
        Inst::SaveStart(_)
        | Inst::SaveEnd(_)
        | Inst::ClearCaptures { .. }
        | Inst::SetMark(_)
        | Inst::CheckProgress(_)
        | Inst::Lookaround { .. }
        | Inst::AnchorStart { multiline: true }
        | Inst::AnchorEnd { .. }
        | Inst::WordBoundary { .. } => prefilter_at(p, next, d),
        Inst::Jump(t) => prefilter_at(p, t, d),
        Inst::Split { first, second } => {
            merge_pf(prefilter_at(p, first, d), prefilter_at(p, second, d))
        }
        Inst::MatchLiteral {
            offset: o,
            len: l,
            ignore_case: ic,
        } if l > 0 => lit_pf(&p.literals[o as usize..(o + l) as usize], ic, uni),
        Inst::MatchChar(cp) => lit_pf(&[cp], false, uni),
        Inst::MatchCharNoCase(cp) => lit_pf(&[cp], true, uni),
        Inst::RepeatCharGreedy {
            ch,
            min: 1..,
            ignore_case: ic,
            ..
        } => lit_pf(&[ch], ic, uni),
        Inst::MatchClass(id)
        | Inst::RepeatClassGreedy {
            class: id,
            min: 1..,
            ..
        } => p.classes[id.0 as usize]
            .ascii_only_bitmap()
            .map_or(Prefilter::None, Prefilter::AsciiStartBitmap),
        Inst::Match
        | Inst::MatchLiteral { .. }
        | Inst::MatchAny { .. }
        | Inst::RepeatCharGreedy { .. }
        | Inst::RepeatClassGreedy { .. }
        | Inst::RepeatAnyGreedy { .. }
        | Inst::Backref { .. } => Prefilter::None,
    }
}

/// Computes the strongest compile-time prefilter for `p`, upgrading broad start-class
/// bitmaps to an interior exact-byte prefilter (e.g. `(\w+)@` or `\d{4}-`) when provably exact.
pub(crate) fn extract_prefilter(p: &Program) -> Prefilter {
    let base = prefilter_at(p, Pc(0), 0);
    if matches!(base, Prefilter::StartAnchor | Prefilter::LiteralPrefix(_)) {
        return base;
    }
    extract_inner_byte_pf(p).unwrap_or(base)
}

fn skip_zero_width(p: &Program, mut pc: usize) -> Option<usize> {
    for _ in 0..16 {
        let &inst = p.instructions.get(pc)?;
        match inst {
            Inst::SaveStart(_)
            | Inst::SaveEnd(_)
            | Inst::ClearCaptures { .. }
            | Inst::SetMark(_)
            | Inst::CheckProgress(_)
            | Inst::AnchorStart { multiline: true }
            | Inst::WordBoundary { .. } => pc += 1,
            Inst::Jump(t) => pc = t.0 as usize,
            _ => return Some(pc),
        }
    }
    None
}

fn extract_inner_byte_pf(p: &Program) -> Option<Prefilter> {
    let pc0 = skip_zero_width(p, 0)?;
    let Inst::RepeatClassGreedy { class, min, max } = *p.instructions.get(pc0)? else {
        return None;
    };
    if min == 0 {
        return None;
    }
    let class_bits = p.classes.get(class.0 as usize)?.ascii_only_bitmap()?;
    let pc1 = skip_zero_width(p, pc0 + 1)?;
    let (cp, ignore_case) = match *p.instructions.get(pc1)? {
        Inst::MatchChar(ch) => (ch, false),
        Inst::MatchCharNoCase(ch) => (ch, true),
        Inst::MatchLiteral {
            offset,
            len,
            ignore_case,
        } if len > 0 => (*p.literals.get(offset as usize)?, ignore_case),
        Inst::RepeatCharGreedy {
            ch,
            min: 1..,
            ignore_case,
            ..
        } => (ch, ignore_case),
        _ => return None,
    };
    let byte = u8::try_from(cp).ok().filter(|&b| b < 128)?;
    if ignore_case && byte.is_ascii_alphabetic() {
        return None;
    }
    if ascii_bit(class_bits, u32::from(byte)) && max.is_none() {
        return None;
    }
    Some(Prefilter::InnerByteAfterClass {
        byte,
        class_bits,
        min_len: min,
        max_len: max,
    })
}

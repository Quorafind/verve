//! Architecture-independent regex bytecode analysis shared by the x86-64 and `AArch64` R2 JIT
//! backends (top-level ASCII alternation dispatch, tail-match detection, and range merging).

#![forbid(unsafe_code)]

use crate::CharClass;
use crate::char_class::{ascii_bit, ascii_char_bits};
use crate::ir::{Inst, Pc, Program};

use super::compile::ElemWidth;

/// 128-entry ASCII dispatch table metadata for top-level alternations (`a|b|c|...`).
pub(super) struct TopDispatch {
    /// For each ASCII byte `0..128`, either `None` (no branch can match -> `lbl_no_match`),
    /// `Some(DispatchTarget::Single(pc))`, or `Some(DispatchTarget::Stub(stub_idx))`.
    pub(super) entries: [Option<DispatchTarget>; 128],
    /// Deduplicated multi-branch candidate lists (each has len >= 2, leftmost-first order).
    pub(super) stubs: Vec<Vec<Pc>>,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum DispatchTarget {
    Single(Pc),
    Stub(usize),
}

pub(super) fn is_tail_match(prog: &Program, mut pc: Pc) -> bool {
    for _ in 0..8 {
        match prog.instructions.get(pc.0 as usize) {
            Some(Inst::Match) => return true,
            Some(&Inst::Jump(t)) => pc = t,
            Some(Inst::SaveStart(_) | Inst::SaveEnd(_)) => pc = Pc(pc.0 + 1),
            _ => return false,
        }
    }
    false
}

pub(super) fn single_ascii_range(bits: [u64; 2]) -> Option<(u32, u32)> {
    let count = bits[0].count_ones() + bits[1].count_ones();
    if count == 0 {
        return None;
    }
    let lo = if bits[0] != 0 {
        bits[0].trailing_zeros()
    } else {
        64 + bits[1].trailing_zeros()
    };
    let hi = if bits[1] != 0 {
        64 + bits[1].ilog2()
    } else {
        bits[0].ilog2()
    };
    (hi - lo + 1 == count).then_some((lo, hi))
}

pub(super) fn effective_ranges(cc: &CharClass, width: ElemWidth) -> Vec<(u32, u32)> {
    let max_u = width.max_unit();
    let mut out: Vec<(u32, u32)> = cc
        .ranges()
        .iter()
        .filter_map(|&(lo, hi)| {
            let (a, b) = (lo.max(128), hi.min(max_u));
            (a <= b).then_some((a, b))
        })
        .collect();
    if out.len() <= 1 {
        return out;
    }
    out.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::with_capacity(out.len());
    for (lo, hi) in out {
        if let Some(last) = merged.last_mut()
            && lo <= last.1.saturating_add(1)
        {
            last.1 = last.1.max(hi);
        } else {
            merged.push((lo, hi));
        }
    }
    merged
}

const MAX_DISPATCH_BRANCHES: usize = 64;
const ALL_ASCII_BITS: [u64; 2] = [u64::MAX, u64::MAX];
const NON_LINE_TERM_ASCII_BITS: [u64; 2] = [!((1u64 << 0x0A) | (1u64 << 0x0D)), u64::MAX];

pub(super) fn analyze_top_dispatch(prog: &Program) -> Option<TopDispatch> {
    if !matches!(prog.instructions.first(), Some(Inst::Split { .. })) {
        return None;
    }
    let mut branches = Vec::new();
    let mut visited = Vec::new();
    collect_top_branches(prog, Pc(0), &mut visited, &mut branches)?;
    if branches.len() < 3 {
        return None;
    }
    let mut branch_bits = Vec::with_capacity(branches.len());
    let mut any_selective = false;
    for &pc in &branches {
        let mut seen = Vec::new();
        let bits = first_ascii_bits(prog, pc, &mut seen, 0);
        if bits != ALL_ASCII_BITS {
            any_selective = true;
        }
        branch_bits.push(bits);
    }
    if !any_selective {
        return None;
    }

    let mut entries = [None; 128];
    let mut stubs: Vec<Vec<Pc>> = Vec::new();
    for ch in 0u32..128 {
        let mut cands: Vec<Pc> = Vec::new();
        for (&pc, &bits) in branches.iter().zip(&branch_bits) {
            if ascii_bit(bits, ch) {
                cands.push(pc);
            }
        }
        entries[ch as usize] = match cands.as_slice() {
            [] => None,
            &[only] => Some(DispatchTarget::Single(only)),
            _ => {
                let stub_idx = if let Some(pos) = stubs.iter().position(|s| *s == cands) {
                    pos
                } else {
                    let idx = stubs.len();
                    stubs.push(cands);
                    idx
                };
                Some(DispatchTarget::Stub(stub_idx))
            }
        };
    }
    Some(TopDispatch { entries, stubs })
}

fn collect_top_branches(
    prog: &Program,
    pc: Pc,
    visited: &mut Vec<Pc>,
    out: &mut Vec<Pc>,
) -> Option<()> {
    if out.len() >= MAX_DISPATCH_BRANCHES || visited.contains(&pc) {
        return None;
    }
    match *prog.instructions.get(pc.0 as usize)? {
        Inst::Split { first, second } => {
            visited.push(pc);
            collect_top_branches(prog, first, visited, out)?;
            collect_top_branches(prog, second, visited, out)?;
            visited.pop();
        }
        _ => out.push(pc),
    }
    Some(())
}

fn cp_ascii_bits(cp: u32, ignore_case: bool) -> [u64; 2] {
    if cp < 128 {
        ascii_char_bits(cp, ignore_case)
    } else {
        [0, 0]
    }
}

const fn or_bits(a: [u64; 2], b: [u64; 2]) -> [u64; 2] {
    [a[0] | b[0], a[1] | b[1]]
}

fn first_ascii_bits(prog: &Program, pc: Pc, seen: &mut Vec<Pc>, depth: u8) -> [u64; 2] {
    if depth >= 24 || seen.contains(&pc) {
        return ALL_ASCII_BITS;
    }
    let Some(&inst) = prog.instructions.get(pc.0 as usize) else {
        return ALL_ASCII_BITS;
    };
    let next = Pc(pc.0 + 1);
    let recurse = |target: Pc, seen: &mut Vec<Pc>| {
        seen.push(pc);
        let res = first_ascii_bits(prog, target, seen, depth + 1);
        seen.pop();
        res
    };
    match inst {
        Inst::MatchChar(cp) => cp_ascii_bits(cp, false),
        Inst::MatchCharNoCase(cp) => cp_ascii_bits(cp, true),
        Inst::MatchLiteral { len: 0, .. }
        | Inst::SaveStart(_)
        | Inst::SaveEnd(_)
        | Inst::ClearCaptures { .. }
        | Inst::SetMark(_)
        | Inst::CheckProgress(_)
        | Inst::AnchorStart { .. }
        | Inst::AnchorEnd { .. }
        | Inst::WordBoundary { .. } => recurse(next, seen),
        Inst::MatchLiteral {
            offset,
            ignore_case,
            ..
        } => cp_ascii_bits(prog.literals[offset as usize], ignore_case),
        Inst::MatchAny { dot_all } => {
            if dot_all {
                ALL_ASCII_BITS
            } else {
                NON_LINE_TERM_ASCII_BITS
            }
        }
        Inst::MatchClass(id) => class_ascii_bits(&prog.classes[id.0 as usize]),
        Inst::RepeatCharGreedy {
            ch,
            min,
            ignore_case,
            ..
        } => {
            let cur = cp_ascii_bits(ch, ignore_case);
            if min > 0 {
                cur
            } else {
                or_bits(cur, recurse(next, seen))
            }
        }
        Inst::RepeatClassGreedy { class, min, .. } => {
            let cur = class_ascii_bits(&prog.classes[class.0 as usize]);
            if min > 0 {
                cur
            } else {
                or_bits(cur, recurse(next, seen))
            }
        }
        Inst::RepeatAnyGreedy { dot_all, min, .. } => {
            let cur = if dot_all {
                ALL_ASCII_BITS
            } else {
                NON_LINE_TERM_ASCII_BITS
            };
            if min > 0 {
                cur
            } else {
                or_bits(cur, recurse(next, seen))
            }
        }
        Inst::Jump(t) => recurse(t, seen),
        Inst::Split { first, second } => or_bits(recurse(first, seen), recurse(second, seen)),
        Inst::Match | Inst::Backref { .. } | Inst::Lookaround { .. } => ALL_ASCII_BITS,
    }
}

fn class_ascii_bits(cc: &CharClass) -> [u64; 2] {
    let bits = cc.ascii_bits();
    if cc.is_negated() {
        [!bits[0], !bits[1]]
    } else {
        bits
    }
}

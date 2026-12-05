//! Integer interval range analysis, overflow check elimination, and bounds check elimination.
//!
//! Propagates inclusive `i64` intervals for `Repr::Int32` SSA values in dominator-tree preorder,
//! refines intervals and symbolic inequalities along single-predecessor `CmpI32` branch edges,
//! downgrades provably non-overflowing `AddI32`/`SubI32`/`MulI32` ops to `OnOverflow::Wrap`,
//! and eliminates provably in-bounds `GuardBounds` checks.

use crate::index::{BlockId, ValueId};
use crate::ir::{
    BitOp, ConstVal, Def, Func, IntCmp, IntrinsicOp, OnOverflow, Op, Repr, Terminator,
    TypedArrayKind,
};
use crate::pass::PassStats;
use crate::pass::rewrite::compact_func;
use crate::verify::DomTree;

/// Inclusive integer interval `[min, max]` in 64-bit space for exact `i32` overflow reasoning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IntRange {
    /// Inclusive lower bound.
    pub min: i64,
    /// Inclusive upper bound.
    pub max: i64,
}
impl IntRange {
    /// Minimum value representable by `i32`.
    pub const I32_MIN: i64 = i32::MIN as i64;
    /// Maximum value representable by `i32`.
    pub const I32_MAX: i64 = i32::MAX as i64;
    /// Full signed 32-bit integer range `[i32::MIN, i32::MAX]`.
    pub const FULL_I32: Self = Self::new(Self::I32_MIN, Self::I32_MAX);
    /// Non-negative signed 32-bit integer range `[0, i32::MAX]`.
    pub const NON_NEG_I32: Self = Self::new(0, Self::I32_MAX);
    /// Creates an inclusive interval `[min, max]`.
    #[must_use]
    pub const fn new(min: i64, max: i64) -> Self {
        Self { min, max }
    }
    /// Creates a singleton interval `[v, v]` for an `i32` constant.
    #[must_use]
    pub const fn const_val(v: i32) -> Self {
        Self::new(v as i64, v as i64)
    }
    /// Returns `true` if the interval contains no integers (`min > max`).
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.min > self.max
    }
    /// Returns `true` if the interval is non-empty and fits completely within `i32`.
    #[must_use]
    pub const fn fits_i32(self) -> bool {
        !self.is_empty() && self.min >= Self::I32_MIN && self.max <= Self::I32_MAX
    }
    /// Returns the smallest interval containing both `self` and `other`.
    #[must_use]
    pub const fn join(self, other: Self) -> Self {
        if self.is_empty() {
            other
        } else if other.is_empty() {
            self
        } else {
            Self::new(min_i64(self.min, other.min), max_i64(self.max, other.max))
        }
    }
    /// Returns the intersection of `self` and `other` (empty when disjoint).
    #[must_use]
    pub const fn intersect(self, other: Self) -> Self {
        Self::new(max_i64(self.min, other.min), min_i64(self.max, other.max))
    }
    /// Computes the conservative interval for `self + other` in exact integer arithmetic.
    #[must_use]
    pub const fn add(self, other: Self) -> Self {
        Self::new(
            self.min.saturating_add(other.min),
            self.max.saturating_add(other.max),
        )
    }
    /// Computes the conservative interval for `self - other` in exact integer arithmetic.
    #[must_use]
    pub const fn sub(self, other: Self) -> Self {
        Self::new(
            self.min.saturating_sub(other.max),
            self.max.saturating_sub(other.min),
        )
    }
    /// Computes the conservative interval for `self * other` in exact integer arithmetic.
    #[must_use]
    pub const fn mul(self, other: Self) -> Self {
        let (x0, x1) = (self.min as i128, self.max as i128);
        let (y0, y1) = (other.min as i128, other.max as i128);
        let (p0, p1, p2, p3) = (x0 * y0, x0 * y1, x1 * y0, x1 * y1);
        let lo = min_i128(min_i128(p0, p1), min_i128(p2, p3));
        let hi = max_i128(max_i128(p0, p1), max_i128(p2, p3));
        Self::new(clamp_i128(lo), clamp_i128(hi))
    }
    const fn as_const_i32(self) -> Option<i32> {
        #[allow(clippy::cast_possible_truncation)]
        if self.min == self.max && self.fits_i32() {
            Some(self.min as i32)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Rel {
    Lt(ValueId, ValueId),
    Le(ValueId, ValueId),
}

enum DfsEvent {
    Enter(BlockId),
    Leave,
}

struct RangeAnalyzer {
    dom: DomTree,
    children: Vec<Vec<BlockId>>,
    in_edges: Vec<Vec<(BlockId, Vec<ValueId>)>>,
    ranges: Vec<IntRange>,
    range_log: Vec<(ValueId, IntRange)>,
    rels: Vec<Rel>,
    edge_ranges: Vec<Vec<(BlockId, Vec<IntRange>)>>,
    stats: PassStats,
}

/// Runs dominator-scoped `Int32` range analysis to remove redundant overflow and bounds checks.
pub fn range_analysis(func: &mut Func) -> PassStats {
    if func.blocks.get(func.entry).is_none() {
        return PassStats::default();
    }
    let mut a = RangeAnalyzer::new(func);
    let (mut stack, mut marks) = (vec![DfsEvent::Enter(func.entry)], Vec::new());
    while let Some(event) = stack.pop() {
        match event {
            DfsEvent::Enter(bid) => {
                marks.push((a.range_log.len(), a.rels.len()));
                a.init_block_params(func, bid);
                a.apply_branch_narrowing(func, bid);
                a.process_block(func, bid);
                func.blocks[bid].term.visit_edges(|dst, args| {
                    if !args.is_empty() {
                        let vals = args.iter().map(|&v| a.get(v)).collect();
                        a.edge_ranges[dst.index()].push((bid, vals));
                    }
                });
                stack.push(DfsEvent::Leave);
                for &child in a.children[bid.index()].iter().rev() {
                    stack.push(DfsEvent::Enter(child));
                }
            }
            DfsEvent::Leave => {
                if let Some((rm, rel_m)) = marks.pop() {
                    while a.range_log.len() > rm {
                        if let Some((v, old)) = a.range_log.pop() {
                            a.ranges[v.index()] = old;
                        }
                    }
                    a.rels.truncate(rel_m);
                }
            }
        }
    }
    let out = a.stats;
    if out.eliminated > 0 {
        compact_func(func, None);
    }
    out
}

impl RangeAnalyzer {
    fn new(func: &Func) -> Self {
        let (dom, n) = (DomTree::compute(func), func.blocks.len());
        let mut rpo_pos = vec![usize::MAX; n];
        for (idx, &bid) in dom.rpo().iter().enumerate() {
            rpo_pos[bid.index()] = idx;
        }
        let (mut children, mut in_edges) = (vec![Vec::new(); n], vec![Vec::new(); n]);
        for &bid in dom.rpo() {
            if let Some(p) = dom.idom(bid) {
                children[p.index()].push(bid);
            }
            func.blocks[bid]
                .term
                .visit_edges(|dst, args| in_edges[dst.index()].push((bid, args.to_vec())));
        }
        for list in &mut children {
            list.sort_by_key(|b| rpo_pos[b.index()]);
        }
        Self {
            dom,
            children,
            in_edges,
            ranges: vec![IntRange::FULL_I32; func.values.len()],
            range_log: Vec::new(),
            rels: Vec::new(),
            edge_ranges: vec![Vec::new(); n],
            stats: PassStats::default(),
        }
    }
    fn get(&self, v: ValueId) -> IntRange {
        self.ranges[v.index()]
    }
    fn set(&mut self, v: ValueId, next: IntRange) {
        let old = self.ranges[v.index()];
        if old != next {
            self.range_log.push((v, old));
            self.ranges[v.index()] = next;
        }
    }
    fn narrow(&mut self, v: ValueId, bound: IntRange) {
        let narrowed = self.get(v).intersect(bound);
        if !narrowed.is_empty() {
            self.set(v, narrowed);
        }
    }
    fn const_or_range(&self, func: &Func, val: ValueId) -> IntRange {
        if let Def::Inst(id) = func.values[val].def
            && let Op::Const(ConstVal::Int32(k)) = func.insts[id].op
        {
            return IntRange::const_val(k);
        }
        self.get(val)
    }
    fn init_block_params(&mut self, func: &Func, bid: BlockId) {
        let edges = &self.in_edges[bid.index()];
        if func.blocks[bid].params.is_empty() || edges.is_empty() {
            return;
        }
        let has_back = edges.iter().any(|(src, _)| self.dom.dominates(bid, *src));
        for (idx, &param) in func.blocks[bid].params.iter().enumerate() {
            if func.values[param].repr != Repr::Int32 {
                continue;
            }
            let init = self.edge_ranges[bid.index()]
                .iter()
                .filter(|(src, _)| !self.dom.dominates(bid, *src))
                .filter_map(|(_, vals)| vals.get(idx).copied())
                .reduce(IntRange::join);
            let next = if has_back {
                self.infer_iv(func, bid, param, idx, init)
            } else {
                init
            };
            if let Some(r) = next {
                self.set(param, r);
            }
        }
    }
    fn infer_iv(
        &self,
        func: &Func,
        header: BlockId,
        param: ValueId,
        idx: usize,
        init_range: Option<IntRange>,
    ) -> Option<IntRange> {
        let init = init_range.filter(|r| !r.is_empty() && r.min >= 0)?;
        let (mut upper, mut saw_back) = (Some(init.max), false);
        for (src, args) in &self.in_edges[header.index()] {
            if !self.dom.dominates(header, *src) {
                continue;
            }
            saw_back = true;
            let Def::Inst(iid) = func.values[*args.get(idx)?].def else {
                return None;
            };
            let Op::AddI32(a, b, ovf) = func.insts[iid].op else {
                return None;
            };
            let step_val = if a == param {
                b
            } else if b == param {
                a
            } else {
                return None;
            };
            let step = self.const_or_range(func, step_val);
            if step.is_empty() || step.min < 0 {
                return None;
            }
            let bound = self.header_upper_guard(func, header, *src, param);
            match (ovf, bound) {
                (OnOverflow::Deopt, Some(hi)) => {
                    let next = min_i64(hi.saturating_add(step.max), IntRange::I32_MAX);
                    upper = upper.map(|u| max_i64(u, next));
                }
                (OnOverflow::Deopt, None) => upper = None,
                (OnOverflow::Wrap, Some(hi))
                    if hi.saturating_add(step.max) <= IntRange::I32_MAX =>
                {
                    upper = upper.map(|u| max_i64(u, hi.saturating_add(step.max)));
                }
                (OnOverflow::Wrap, Some(_) | None) => return None,
            }
        }
        saw_back.then(|| IntRange::new(init.min, upper.unwrap_or(IntRange::I32_MAX)))
    }
    fn header_upper_guard(
        &self,
        func: &Func,
        hdr: BlockId,
        tail: BlockId,
        p: ValueId,
    ) -> Option<i64> {
        let (eff, a, b) = edge_cmp(func, &self.dom, hdr, tail, true)?;
        let hi = |v| self.const_or_range(func, v).max;
        let (lhs, rhs, strict, unsigned) = match eff {
            IntCmp::Lt => (a, b, true, false),
            IntCmp::Le => (a, b, false, false),
            IntCmp::Gt => (b, a, true, false),
            IntCmp::Ge => (b, a, false, false),
            IntCmp::Ult => (a, b, true, true),
            IntCmp::Ugt => (b, a, true, true),
            IntCmp::Eq | IntCmp::Ne | IntCmp::Ule | IntCmp::Uge => return None,
        };
        (lhs == p && (!unsigned || self.get(rhs).min >= 0))
            .then(|| hi(rhs).saturating_sub(i64::from(strict)))
    }
    fn apply_branch_narrowing(&mut self, func: &Func, bid: BlockId) {
        let edges = &self.in_edges[bid.index()];
        if edges.len() == 1
            && let Some((eff, a, b)) = edge_cmp(func, &self.dom, edges[0].0, bid, false)
        {
            self.narrow_from_cmp(eff, a, b);
        }
    }
    fn narrow_order(&mut self, a: ValueId, b: ValueId, strict: bool, non_neg: bool) {
        let (ra, rb, d) = (self.get(a), self.get(b), i64::from(strict));
        let lo_a = if non_neg { 0 } else { IntRange::I32_MIN };
        let lo_b = (if non_neg { max_i64(ra.min, 0) } else { ra.min }).saturating_add(d);
        self.narrow(a, IntRange::new(lo_a, rb.max.saturating_sub(d)));
        self.narrow(b, IntRange::new(lo_b, IntRange::I32_MAX));
        self.rels
            .push(if strict { Rel::Lt(a, b) } else { Rel::Le(a, b) });
    }
    fn narrow_from_cmp(&mut self, cmp: IntCmp, a: ValueId, b: ValueId) {
        let (ra, rb) = (self.get(a), self.get(b));
        match cmp {
            IntCmp::Lt => self.narrow_order(a, b, true, false),
            IntCmp::Le => self.narrow_order(a, b, false, false),
            IntCmp::Gt => self.narrow_order(b, a, true, false),
            IntCmp::Ge => self.narrow_order(b, a, false, false),
            IntCmp::Ult if rb.min >= 0 => self.narrow_order(a, b, true, true),
            IntCmp::Ule if rb.min >= 0 => self.narrow_order(a, b, false, true),
            IntCmp::Ugt if ra.min >= 0 => self.narrow_order(b, a, true, true),
            IntCmp::Uge if ra.min >= 0 => self.narrow_order(b, a, false, true),
            IntCmp::Ult | IntCmp::Ule | IntCmp::Ugt | IntCmp::Uge => {}
            IntCmp::Eq => {
                let inter = ra.intersect(rb);
                if !inter.is_empty() {
                    self.set(a, inter);
                    self.set(b, inter);
                }
                self.rels.extend([Rel::Le(a, b), Rel::Le(b, a)]);
            }
            IntCmp::Ne => {
                self.narrow_ne_const(a, rb);
                self.narrow_ne_const(b, ra);
            }
        }
    }
    fn narrow_ne_const(&mut self, val: ValueId, other: IntRange) {
        if let Some(k) = other.as_const_i32().map(i64::from) {
            let cur = self.get(val);
            if cur.min == k && cur.min < cur.max {
                self.set(val, IntRange::new(k.saturating_add(1), cur.max));
            } else if cur.max == k && cur.min < cur.max {
                self.set(val, IntRange::new(cur.min, k.saturating_sub(1)));
            }
        }
    }
    fn process_block(&mut self, func: &mut Func, bid: BlockId) {
        let old = func.blocks[bid].insts.clone();
        let mut kept = Vec::with_capacity(old.len());
        for iid in old {
            let op = func.insts[iid].op.clone();
            if let Op::GuardBounds(idx, len) = op {
                let (ri, rl) = (self.get(idx), self.get(len));
                if !ri.is_empty()
                    && !rl.is_empty()
                    && ri.min >= 0
                    && (ri.max < rl.min || proves_lt(&self.rels, idx, len))
                {
                    self.stats.eliminated += 1;
                    continue;
                }
                self.narrow_order(idx, len, true, true);
                kept.push(iid);
                continue;
            }
            let (rewritten, range) = self.eval_i32(&op);
            if let Some(new_op) = rewritten {
                func.insts[iid].op = new_op;
                func.insts[iid].fs = None;
                self.stats.simplified += 1;
            }
            if let Some(v) = func.insts[iid].result
                && func.values[v].repr == Repr::Int32
            {
                self.set(v, range);
            }
            kept.push(iid);
        }
        func.blocks[bid].insts = kept;
    }
    fn eval_i32(&self, op: &Op) -> (Option<Op>, IntRange) {
        let done = |exact: IntRange, ovf: OnOverflow, wrapped: Op| {
            if exact.fits_i32() {
                ((ovf == OnOverflow::Deopt).then_some(wrapped), exact)
            } else if ovf == OnOverflow::Deopt {
                let c = exact.intersect(IntRange::FULL_I32);
                (None, if c.is_empty() { IntRange::FULL_I32 } else { c })
            } else {
                (None, IntRange::FULL_I32)
            }
        };
        if let Op::AddI32(a, b, o) = *op {
            return done(
                self.get(a).add(self.get(b)),
                o,
                Op::AddI32(a, b, OnOverflow::Wrap),
            );
        }
        if let Op::SubI32(a, b, o) = *op {
            return done(
                self.get(a).sub(self.get(b)),
                o,
                Op::SubI32(a, b, OnOverflow::Wrap),
            );
        }
        if let Op::MulI32(a, b, o) = *op {
            return done(
                self.get(a).mul(self.get(b)),
                o,
                Op::MulI32(a, b, OnOverflow::Wrap),
            );
        }
        if let Op::Const(ConstVal::Int32(k)) = *op {
            return (None, IntRange::const_val(k));
        }
        if let Op::Intrinsic(IntrinsicOp::ArrayLength(_) | IntrinsicOp::StringLength(_))
        | Op::LoadTypedLength(_) = *op
        {
            return (None, IntRange::NON_NEG_I32);
        }
        if let Op::BitOpI32(bo, a, b) = *op {
            return (None, eval_bit_range(bo, self.get(a), self.get(b)));
        }
        if let Op::LoadTypedElement(_, _, kind) | Op::LoadTypedRaw(_, _, kind) = *op {
            use TypedArrayKind as K;
            let r = match kind {
                K::Int8 => IntRange::new(-128, 127),
                K::Uint8 | K::Uint8Clamped => IntRange::new(0, 255),
                K::Int16 => IntRange::new(-32_768, 32_767),
                K::Uint16 => IntRange::new(0, 65_535),
                K::Int32 | K::Uint32 | K::Float32 | K::Float64 | K::BigInt64 | K::BigUint64 => {
                    IntRange::FULL_I32
                }
            };
            return (None, r);
        }
        (None, IntRange::FULL_I32)
    }
}

fn edge_cmp(
    func: &Func,
    dom: &DomTree,
    pred: BlockId,
    target: BlockId,
    use_dom: bool,
) -> Option<(IntCmp, ValueId, ValueId)> {
    if let Terminator::Branch {
        cond,
        then_target,
        else_target,
        ..
    } = func.blocks[pred].term
        && then_target != else_target
        && let Def::Inst(cid) = func.values[cond].def
        && let Op::CmpI32(cmp, a, b) = func.insts[cid].op
    {
        let hit = |e| {
            if use_dom {
                dom.dominates(e, target)
            } else {
                e == target
            }
        };
        return if hit(then_target) {
            Some((cmp, a, b))
        } else if hit(else_target) {
            Some((invert_int_cmp(cmp), a, b))
        } else {
            None
        };
    }
    None
}

fn proves_lt(rels: &[Rel], start: ValueId, target: ValueId) -> bool {
    let (mut stack, mut vis) = (vec![(start, false)], Vec::new());
    while let Some((cur, strict)) = stack.pop() {
        if cur == target && strict {
            return true;
        }
        if !vis.contains(&(cur, strict)) {
            vis.push((cur, strict));
            for &rel in rels {
                match rel {
                    Rel::Lt(u, v) if u == cur => stack.push((v, true)),
                    Rel::Le(u, v) if u == cur => stack.push((v, strict)),
                    Rel::Lt(_, _) | Rel::Le(_, _) => {}
                }
            }
        }
    }
    false
}

fn eval_bit_range(bit_op: BitOp, ra: IntRange, rb: IntRange) -> IntRange {
    match bit_op {
        BitOp::And => match (ra.min >= 0, rb.min >= 0) {
            (true, true) => IntRange::new(0, min_i64(ra.max, rb.max)),
            (true, false) => IntRange::new(0, ra.max),
            (false, true) => IntRange::new(0, rb.max),
            (false, false) => IntRange::FULL_I32,
        },
        BitOp::Ushr => {
            if let Some(s) = rb.as_const_i32()
                && (s.cast_unsigned() & 31) > 0
            {
                return IntRange::new(0, i64::from(u32::MAX >> (s.cast_unsigned() & 31)));
            }
            if rb.min >= 1 && rb.max <= 31 {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                return IntRange::new(0, i64::from(u32::MAX >> (rb.min as u32)));
            }
            IntRange::FULL_I32
        }
        BitOp::Shr if ra.min >= 0 => IntRange::new(0, ra.max),
        BitOp::Or if ra.min >= 0 && rb.min >= 0 => IntRange::NON_NEG_I32,
        BitOp::Or | BitOp::Xor | BitOp::Shl | BitOp::Shr => IntRange::FULL_I32,
    }
}

const fn invert_int_cmp(cmp: IntCmp) -> IntCmp {
    use IntCmp as C;
    match cmp {
        C::Eq => C::Ne,
        C::Ne => C::Eq,
        C::Lt => C::Ge,
        C::Le => C::Gt,
        C::Gt => C::Le,
        C::Ge => C::Lt,
        C::Ult => C::Uge,
        C::Ule => C::Ugt,
        C::Ugt => C::Ule,
        C::Uge => C::Ult,
    }
}

const fn min_i64(a: i64, b: i64) -> i64 {
    if a < b { a } else { b }
}
const fn max_i64(a: i64, b: i64) -> i64 {
    if a > b { a } else { b }
}
const fn min_i128(a: i128, b: i128) -> i128 {
    if a < b { a } else { b }
}
const fn max_i128(a: i128, b: i128) -> i128 {
    if a > b { a } else { b }
}
#[allow(clippy::cast_possible_truncation)]
const fn clamp_i128(v: i128) -> i64 {
    min_i128(max_i128(v, i64::MIN as i128), i64::MAX as i128) as i64
}

//! Compile-time constant folding and constant control-flow simplification pass.

use std::collections::HashMap;

use boa_jit_abi::{CANONICAL_NAN, RawValue, ValueTag};

use crate::index::ValueId;
use crate::ir::{BitOp, ConstVal, FloatCmp, Func, IntCmp, IntrinsicOp, OnOverflow, Op, Terminator};
use crate::pass::PassStats;
use crate::pass::rewrite::compact_func;
use crate::verify::DomTree;

enum FoldOutcome {
    Unchanged,
    FoldTo(ConstVal),
    EliminateGuard,
}

enum I32Op {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
}

/// Folds constant arithmetic, comparisons, conversions, provably true constant guards,
/// and constant `Branch`/`Switch` terminators into simpler IR.
pub fn const_fold(func: &mut Func) -> PassStats {
    let mut stats = PassStats::default();
    if func.blocks.get(func.entry).is_none() {
        return stats;
    }
    let dom = DomTree::compute(func);
    let mut consts: HashMap<ValueId, ConstVal> = HashMap::new();
    for &bid in dom.rpo() {
        let old_insts = func.blocks[bid].insts.clone();
        let mut kept = Vec::with_capacity(old_insts.len());
        for iid in old_insts {
            if let Op::Const(c) = func.insts[iid].op {
                if let Some(res) = func.insts[iid].result {
                    consts.insert(res, c);
                }
                kept.push(iid);
                continue;
            }
            match eval_const_op(&func.insts[iid].op, &consts) {
                FoldOutcome::Unchanged => kept.push(iid),
                FoldOutcome::EliminateGuard => stats.eliminated += 1,
                FoldOutcome::FoldTo(folded) => {
                    func.insts[iid].op = Op::Const(folded);
                    func.insts[iid].fs = None;
                    if let Some(res) = func.insts[iid].result {
                        func.values[res].ty = folded.repr_and_type().1;
                        consts.insert(res, folded);
                    }
                    stats.simplified += 1;
                    kept.push(iid);
                }
            }
        }
        func.blocks[bid].insts = kept;
        if fold_terminator(&mut func.blocks[bid].term, &consts) {
            stats.simplified += 1;
        }
    }
    if stats.eliminated > 0 {
        compact_func(func, None);
    }
    stats
}

const fn canonical_f64(value: f64) -> u64 {
    if value.is_nan() {
        CANONICAL_NAN
    } else {
        value.to_bits()
    }
}

fn c_i32(consts: &HashMap<ValueId, ConstVal>, v: ValueId) -> Option<i32> {
    if let Some(&ConstVal::Int32(n)) = consts.get(&v) {
        Some(n)
    } else {
        None
    }
}
fn c_f64(consts: &HashMap<ValueId, ConstVal>, v: ValueId) -> Option<f64> {
    if let Some(&ConstVal::Float64(b)) = consts.get(&v) {
        Some(f64::from_bits(b))
    } else {
        None
    }
}
fn c_raw(consts: &HashMap<ValueId, ConstVal>, v: ValueId) -> Option<RawValue> {
    if let Some(&ConstVal::Raw(r)) = consts.get(&v) {
        Some(r)
    } else {
        None
    }
}

fn eval_const_op(op: &Op, consts: &HashMap<ValueId, ConstVal>) -> FoldOutcome {
    let opt = |v: Option<ConstVal>| v.map_or(FoldOutcome::Unchanged, FoldOutcome::FoldTo);
    let guard = |ok: bool| {
        if ok {
            FoldOutcome::EliminateGuard
        } else {
            FoldOutcome::Unchanged
        }
    };
    let ip = |a, b| Some((c_i32(consts, a)?, c_i32(consts, b)?));
    let fp = |a, b| Some((c_f64(consts, a)?, c_f64(consts, b)?));
    let fbin = |a, b, f: fn(f64, f64) -> f64| {
        opt(fp(a, b).map(|(x, y)| ConstVal::Float64(canonical_f64(f(x, y)))))
    };
    let tag_is =
        |v, pred: fn(ValueTag) -> bool| guard(c_raw(consts, v).is_some_and(|r| pred(r.tag())));
    match *op {
        Op::AddI32(a, b, o) => opt(fold_i32(ip(a, b), o, I32Op::Add)),
        Op::SubI32(a, b, o) => opt(fold_i32(ip(a, b), o, I32Op::Sub)),
        Op::MulI32(a, b, o) => opt(fold_i32(ip(a, b), o, I32Op::Mul)),
        Op::DivI32(a, b, o) => opt(fold_i32(ip(a, b), o, I32Op::Div)),
        Op::ModI32(a, b, o) => opt(fold_i32(ip(a, b), o, I32Op::Mod)),
        Op::BitOpI32(bit_op, a, b) => opt(fold_bit_i32(ip(a, b), bit_op)),
        Op::AddF64(a, b) => fbin(a, b, |x, y| x + y),
        Op::SubF64(a, b) => fbin(a, b, |x, y| x - y),
        Op::MulF64(a, b) => fbin(a, b, |x, y| x * y),
        Op::DivF64(a, b) => fbin(a, b, |x, y| x / y),
        Op::CmpI32(cmp, a, b) => opt(fold_cmp_i32(ip(a, b), cmp)),
        Op::CmpF64(cmp, a, b) => opt(fold_cmp_f64(fp(a, b), cmp)),
        Op::CmpTaggedIdentity(a, b) => opt(fold_cmp_tagged(consts, a, b)),
        Op::BoxInt32(v) => opt(c_i32(consts, v).map(|n| ConstVal::Raw(RawValue::from_i32(n)))),
        Op::UnboxInt32(v) => opt(c_raw(consts, v)
            .and_then(RawValue::as_i32)
            .map(ConstVal::Int32)),
        Op::BoxFloat64(v) => opt(c_f64(consts, v).map(|f| ConstVal::Raw(RawValue::from_f64(f)))),
        Op::UnboxFloat64(v) => opt(c_raw(consts, v).and_then(|r| {
            r.as_f64()
                .map(|f| ConstVal::Float64(canonical_f64(f)))
                .or_else(|| {
                    r.as_i32()
                        .map(|n| ConstVal::Float64(f64::from(n).to_bits()))
                })
        })),
        Op::Int32ToFloat64(v) => {
            opt(c_i32(consts, v).map(|n| ConstVal::Float64(f64::from(n).to_bits())))
        }
        Op::Uint32ToFloat64(v) => {
            opt(c_i32(consts, v).map(|n| ConstVal::Float64(f64::from(n.cast_unsigned()).to_bits())))
        }
        Op::TruncateToInt32(v) => opt(c_f64(consts, v).map(|f| ConstVal::Int32(js_to_int32(f)))),
        Op::Intrinsic(iop) => opt(fold_intrinsic(iop, consts)),
        Op::ToBool(v) => opt(consts.get(&v).and_then(|&c| fold_to_bool(c))),
        Op::GuardInt32(v) => tag_is(v, |t| t == ValueTag::Int32),
        Op::GuardNumber(v) => tag_is(v, |t| matches!(t, ValueTag::Int32 | ValueTag::Float64)),
        Op::GuardString(v) => tag_is(v, |t| t == ValueTag::String),
        Op::GuardObject(v) => guard(
            matches!(consts.get(&v), Some(ConstVal::Heap(_)))
                || c_raw(consts, v).is_some_and(|r| r.tag() == ValueTag::Object),
        ),
        Op::GuardNotHole(v) => guard(is_const_not_hole(consts.get(&v))),
        Op::GuardNotRc(v) => guard(is_const_not_rc(consts.get(&v)).unwrap_or(false)),
        Op::TestNotRc(v) => opt(is_const_not_rc(consts.get(&v)).map(ConstVal::Bool)),
        Op::GuardFunction(v, expected) => {
            guard(matches!(consts.get(&v), Some(ConstVal::Heap(h)) if *h == expected))
        }
        Op::GuardBounds(i, l) => guard(ip(i, l).is_some_and(|(x, len)| x >= 0 && x < len)),
        _ => FoldOutcome::Unchanged,
    }
}

const fn is_const_not_rc(val: Option<&ConstVal>) -> Option<bool> {
    match val {
        None => None,
        Some(ConstVal::Raw(raw)) => Some(!matches!(
            raw.tag(),
            ValueTag::String | ValueTag::Symbol | ValueTag::BigInt
        )),
        Some(_) => Some(true),
    }
}

fn fold_to_bool(c: ConstVal) -> Option<ConstVal> {
    let b = match c {
        ConstVal::Undefined | ConstVal::Null => false,
        ConstVal::Bool(b) => b,
        ConstVal::Int32(n) => n != 0,
        ConstVal::Float64(bits) => {
            let f = f64::from_bits(bits);
            f != 0.0 && !f.is_nan()
        }
        ConstVal::Raw(r) => match r.tag() {
            ValueTag::Undefined | ValueTag::Null => false,
            ValueTag::Bool => r.as_bool().unwrap_or(false),
            ValueTag::Int32 => r.as_i32().unwrap_or(0) != 0,
            ValueTag::Float64 => r.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
            _ => return None,
        },
        ConstVal::Hole | ConstVal::Word(_) | ConstVal::Heap(_) => return None,
    };
    Some(ConstVal::Bool(b))
}

const fn is_const_not_hole(val: Option<&ConstVal>) -> bool {
    match val {
        Some(ConstVal::Undefined | ConstVal::Null | ConstVal::Heap(_)) => true,
        Some(ConstVal::Raw(r)) => !r.is_hole(),
        Some(
            ConstVal::Hole
            | ConstVal::Bool(_)
            | ConstVal::Int32(_)
            | ConstVal::Float64(_)
            | ConstVal::Word(_),
        )
        | None => false,
    }
}

fn fold_i32(pair: Option<(i32, i32)>, ovf: OnOverflow, kind: I32Op) -> Option<ConstVal> {
    let (x, y) = pair?;
    let out = match (kind, ovf) {
        (I32Op::Add, OnOverflow::Wrap | OnOverflow::NoOverflow) => Some(x.wrapping_add(y)),
        (I32Op::Add, OnOverflow::Deopt) => x.checked_add(y),
        (I32Op::Sub, OnOverflow::Wrap | OnOverflow::NoOverflow) => Some(x.wrapping_sub(y)),
        (I32Op::Sub, OnOverflow::Deopt) => x.checked_sub(y),
        (I32Op::Mul, OnOverflow::Wrap | OnOverflow::NoOverflow) => Some(x.wrapping_mul(y)),
        (I32Op::Mul, OnOverflow::Deopt) => x.checked_mul(y),
        (I32Op::Div, OnOverflow::Wrap | OnOverflow::NoOverflow) => {
            (y != 0).then(|| x.wrapping_div(y))
        }
        (I32Op::Div, OnOverflow::Deopt) => x.checked_div(y),
        (I32Op::Mod, OnOverflow::Wrap | OnOverflow::NoOverflow) => {
            (y != 0).then(|| x.wrapping_rem(y))
        }
        (I32Op::Mod, OnOverflow::Deopt) => x.checked_rem(y),
    };
    out.map(ConstVal::Int32)
}
fn fold_bit_i32(pair: Option<(i32, i32)>, bit_op: BitOp) -> Option<ConstVal> {
    let (x, y) = pair?;
    let shift = y.cast_unsigned() & 31;
    Some(ConstVal::Int32(match bit_op {
        BitOp::And => x & y,
        BitOp::Or => x | y,
        BitOp::Xor => x ^ y,
        BitOp::Shl => x.wrapping_shl(shift),
        BitOp::Shr => x.wrapping_shr(shift),
        BitOp::Ushr => x.cast_unsigned().wrapping_shr(shift).cast_signed(),
    }))
}
fn fold_cmp_i32(pair: Option<(i32, i32)>, cmp: IntCmp) -> Option<ConstVal> {
    let (x, y) = pair?;
    let (ux, uy) = (x.cast_unsigned(), y.cast_unsigned());
    Some(ConstVal::Bool(match cmp {
        IntCmp::Eq => x == y,
        IntCmp::Ne => x != y,
        IntCmp::Lt => x < y,
        IntCmp::Le => x <= y,
        IntCmp::Gt => x > y,
        IntCmp::Ge => x >= y,
        IntCmp::Ult => ux < uy,
        IntCmp::Ule => ux <= uy,
        IntCmp::Ugt => ux > uy,
        IntCmp::Uge => ux >= uy,
    }))
}
#[allow(clippy::float_cmp)]
fn fold_cmp_f64(pair: Option<(f64, f64)>, cmp: FloatCmp) -> Option<ConstVal> {
    let (x, y) = pair?;
    Some(ConstVal::Bool(match cmp {
        FloatCmp::Eq => x == y,
        FloatCmp::Ne => x != y,
        FloatCmp::Lt => x < y,
        FloatCmp::Le => x <= y,
        FloatCmp::Gt => x > y,
        FloatCmp::Ge => x >= y,
    }))
}

fn fold_cmp_tagged(
    consts: &HashMap<ValueId, ConstVal>,
    lhs_id: ValueId,
    rhs_id: ValueId,
) -> Option<ConstVal> {
    let (lhs, rhs) = (*consts.get(&lhs_id)?, *consts.get(&rhs_id)?);
    let to_raw = |c| match c {
        ConstVal::Undefined => Some(RawValue::UNDEFINED),
        ConstVal::Null => Some(RawValue::NULL),
        ConstVal::Hole => Some(RawValue::HOLE),
        ConstVal::Raw(raw) => Some(raw),
        ConstVal::Bool(_)
        | ConstVal::Int32(_)
        | ConstVal::Float64(_)
        | ConstVal::Word(_)
        | ConstVal::Heap(_) => None,
    };
    if let (Some(ra), Some(rb)) = (to_raw(lhs), to_raw(rhs)) {
        return Some(ConstVal::Bool(ra.to_bits() == rb.to_bits()));
    }
    match (lhs, rhs) {
        (ConstVal::Heap(h1), ConstVal::Heap(h2)) if h1 == h2 => Some(ConstVal::Bool(true)),
        (ConstVal::Heap(_), other) | (other, ConstVal::Heap(_)) => {
            (!to_raw(other)?.is_pointer()).then_some(ConstVal::Bool(false))
        }
        _ => None,
    }
}

fn fold_intrinsic(iop: IntrinsicOp, consts: &HashMap<ValueId, ConstVal>) -> Option<ConstVal> {
    match iop {
        IntrinsicOp::MathImulI32(a, b) => {
            return Some(ConstVal::Int32(
                c_i32(consts, a)?.wrapping_mul(c_i32(consts, b)?),
            ));
        }
        IntrinsicOp::MathClz32I32(v) => {
            #[allow(clippy::cast_possible_wrap)]
            return Some(ConstVal::Int32(c_i32(consts, v)?.leading_zeros() as i32));
        }
        _ => {}
    }
    let (v, f): (ValueId, fn(f64) -> f64) = match iop {
        IntrinsicOp::MathAbsF64(v) => (v, f64::abs),
        IntrinsicOp::MathSqrtF64(v) => (v, f64::sqrt),
        IntrinsicOp::MathFloorF64(v) => (v, f64::floor),
        IntrinsicOp::MathCeilF64(v) => (v, f64::ceil),
        IntrinsicOp::MathTruncF64(v) => (v, f64::trunc),
        IntrinsicOp::MathImulI32(_, _)
        | IntrinsicOp::MathClz32I32(_)
        | IntrinsicOp::ArrayLength(_)
        | IntrinsicOp::SetArrayLength(_, _)
        | IntrinsicOp::InitArrayHeader(_, _)
        | IntrinsicOp::StringLength(_)
        | IntrinsicOp::StringConcat(_, _)
        | IntrinsicOp::StringChar(_, _)
        | IntrinsicOp::Latin1CharByte(_)
        | IntrinsicOp::StringEqShortLatin1(_, _, _)
        | IntrinsicOp::Latin1StartsWithConst(_, _, _)
        | IntrinsicOp::TestTypeTag(_, _)
        | IntrinsicOp::TestObjKind(_, _)
        | IntrinsicOp::LoadIterSecondVal => {
            return None;
        }
    };
    Some(ConstVal::Float64(canonical_f64(f(c_f64(consts, v)?))))
}

fn js_to_int32(value: f64) -> i32 {
    if !value.is_finite() || value == 0.0 {
        return 0;
    }
    // ECMA-262 §7.1.6 `ToInt32`: truncate toward zero and reduce modulo 2^32.
    let rem = value.trunc().rem_euclid(4_294_967_296.0);
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let unsigned = rem as u32;
    unsigned.cast_signed()
}

fn fold_terminator(term: &mut Terminator, consts: &HashMap<ValueId, ConstVal>) -> bool {
    let next = match term {
        Terminator::Branch {
            cond,
            then_target,
            then_args,
            else_target,
            else_args,
        } => {
            let Some(&ConstVal::Bool(take_then)) = consts.get(cond) else {
                return false;
            };
            if take_then {
                (*then_target, core::mem::take(then_args))
            } else {
                (*else_target, core::mem::take(else_args))
            }
        }
        Terminator::Switch {
            discr,
            cases,
            default_target,
            default_args,
        } => {
            let Some(&ConstVal::Int32(k)) = consts.get(discr) else {
                return false;
            };
            cases.iter_mut().find(|(v, _, _)| *v == k).map_or_else(
                || (*default_target, core::mem::take(default_args)),
                |(_, t, a)| (*t, core::mem::take(a)),
            )
        }
        Terminator::Jump { .. } | Terminator::Return(_) | Terminator::Deopt { .. } => return false,
    };
    *term = Terminator::Jump {
        target: next.0,
        args: next.1,
    };
    true
}

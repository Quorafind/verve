//! Human-readable SSA text printer for [`Func`].

use crate::index::{BlockId, ValueId};
use crate::ir::{Block, ConstVal, FsValue, Func, Terminator};
use core::fmt::{self, Write};
type W<'a, 'b> = &'a mut fmt::Formatter<'b>;
/// Formats `func` into a readable multi-line SSA text representation.
#[must_use]
pub fn format_func(func: &Func) -> String {
    func.to_string()
}
impl fmt::Display for ConstVal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Undefined => f.write_str("const.undef"),
            Self::Null => f.write_str("const.null"),
            Self::Hole => f.write_str("const.hole"),
            Self::Bool(v) => write!(f, "const.bool {v}"),
            Self::Int32(n) => write!(f, "const.i32 {n}"),
            Self::Float64(b) => write!(f, "const.f64 {}", f64::from_bits(b)),
            Self::Word(w) => write!(f, "const.word 0x{w:x}"),
            Self::Heap(h) => write!(f, "const.heap {h}"),
            Self::Raw(r) => write!(f, "const.raw 0x{:016x}", r.to_bits()),
        }
    }
}
impl fmt::Display for FsValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Value(v) => write!(f, "{v}"),
            Self::Const(c) => write!(f, "{c}"),
            Self::Materialize(a) => write!(f, "materialize({a})"),
            Self::Undefined => f.write_str("undef"),
            Self::OptimizedOut => f.write_str("opt_out"),
        }
    }
}
impl fmt::Display for Func {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "func entry={}", self.entry)?;
        if let Some((osr, off)) = self.osr_entry {
            write!(f, " osr={osr}@{off}")?;
        }
        writeln!(f, " {{")?;
        for (bid, blk) in self.blocks.iter_enumerated() {
            fmt_block(f, self, bid, blk)?;
        }
        if !self.frame_states.is_empty() {
            writeln!(f, "frame_states:")?;
            for (id, fs) in self.frame_states.iter_enumerated() {
                write!(
                    f,
                    "  {id}: {}@{} this={}",
                    fs.function, fs.bytecode_offset, fs.this
                )?;
                write!(f, " ctx={} args=[", fs.context)?;
                join(f, &fs.args)?;
                f.write_str("] regs=[")?;
                join(f, &fs.registers)?;
                f.write_char(']')?;
                if let Some(o) = fs.outer {
                    write!(f, " outer={o}")?;
                }
                if let Some(r) = fs.after_call {
                    write!(f, " after_call={r}")?;
                }
                writeln!(f)?;
            }
        }
        if !self.allocations.is_empty() {
            writeln!(f, "allocations:")?;
            for (id, o) in self.allocations.iter_enumerated() {
                write!(f, "  {id}: shape={} words={}", o.shape, o.words)?;
                if let Some(ex) = o.existing {
                    write!(f, " existing={ex}")?;
                }
                write!(f, " fields=[")?;
                join(f, &o.fields)?;
                writeln!(f, "]")?;
            }
        }
        f.write_char('}')
    }
}
fn join<T: fmt::Display>(f: W<'_, '_>, xs: &[T]) -> fmt::Result {
    for (i, item) in xs.iter().enumerate() {
        write!(f, "{}{item}", if i > 0 { ", " } else { "" })?;
    }
    Ok(())
}
fn fmt_dst(f: W<'_, '_>, target: BlockId, args: &[ValueId]) -> fmt::Result {
    write!(f, "{target}")?;
    if !args.is_empty() {
        f.write_char('(')?;
        join(f, args)?;
        f.write_char(')')?;
    }
    Ok(())
}
fn fmt_block(f: W<'_, '_>, func: &Func, id: BlockId, blk: &Block) -> fmt::Result {
    let tv = |f: W<'_, '_>, v| match func.values.get(v) {
        Some(d) => write!(f, "{v}: {}", d.repr),
        None => write!(f, "{v}: <invalid>"),
    };
    write!(f, "{id}")?;
    if !blk.params.is_empty() {
        f.write_char('(')?;
        for (i, &p) in blk.params.iter().enumerate() {
            f.write_str(if i > 0 { ", " } else { "" })?;
            tv(f, p)?;
        }
        f.write_char(')')?;
    }
    writeln!(f, ":")?;
    for &iid in &blk.insts {
        f.write_str("  ")?;
        if let Some(inst) = func.insts.get(iid) {
            if let Some(res) = inst.result {
                tv(f, res)?;
                f.write_str(" = ")?;
            }
            if inst.op.fmt_head(f)? {
                let mut ops = Vec::new();
                inst.op.visit_operands(|v| ops.push(v));
                if !ops.is_empty() {
                    f.write_char(' ')?;
                    join(f, &ops)?;
                }
            }
            if let Some(fs) = inst.fs {
                write!(f, " @{fs}")?;
            }
            writeln!(f)?;
        } else {
            writeln!(f, "<invalid {iid}>")?;
        }
    }
    f.write_str("  ")?;
    fmt_term(f, &blk.term)?;
    writeln!(f)
}
fn fmt_term(f: W<'_, '_>, term: &Terminator) -> fmt::Result {
    use Terminator as T;
    match term {
        T::Jump { target, args } => f
            .write_str("jump ")
            .and_then(|()| fmt_dst(f, *target, args)),
        T::Branch { cond, .. } => {
            write!(f, "branch {cond}")?;
            let mut err = Ok(());
            term.visit_edges(|t, a| {
                err = err.and_then(|()| f.write_str(", ").and_then(|()| fmt_dst(f, t, a)));
            });
            err
        }
        T::Switch { discr, cases, .. } => {
            write!(f, "switch {discr} [")?;
            for (i, (v, t, a)) in cases.iter().enumerate() {
                write!(f, "{}{v} => ", if i > 0 { ", " } else { "" })?;
                fmt_dst(f, *t, a)?;
            }
            let mut def = None;
            term.visit_edges(|t, a| def = Some((t, a)));
            f.write_str("], default ")?;
            def.map_or(Ok(()), |(t, a)| fmt_dst(f, t, a))
        }
        T::Return(val) => write!(f, "return {val}"),
        T::Deopt { fs, reason } => write!(f, "deopt {reason:?} @{fs}"),
    }
}

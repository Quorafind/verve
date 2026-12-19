//! `AArch64` (ARMv8-A A64) machine-code compiler for `boa_regex` R2 JIT.
//!
//! # AAPCS64 Register Roles (Leaf Function — Zero External Calls)
//! - `X19` (`STATE`): `*mut JitMatchState`
//! - `X20` (`INPUT`): `input_ptr` (`*const u8` or `*const u16`)
//! - `X21` (`LEN`): `input_len`
//! - `X22` (`POS`): current code-unit offset
//! - `X23` (`BT`): `bt_stack_ptr`
//! - `X24` (`BT_SP`): current backtrack stack depth in `u64` words
//! - `X25` (`STEPS`): remaining backtracking step budget
//! - `X26`: paired callee-saved register for 16-byte stack alignment
//! - `X0..X15`: volatile scratch (`X0` = loaded code unit / return status)
//! - `X16`, `X17`: intra-instruction address/immediate scratch

#![forbid(unsafe_code)]

#[cfg(target_arch = "aarch64")]
use std::rc::Rc;

#[cfg(target_arch = "aarch64")]
use boa_masm::exec::{ExecRegion, LiveCode, UnwindSpec};
use boa_masm::{
    AsmError, Assembler, Label,
    aarch64::{AArch64, Cond, Gpr, Mem, PairMode, Shift, try_encode_add_sub_imm},
    macro_asm::aarch64_fixed_prologue_size,
};

use crate::CharClass;
use crate::char_class::WORD_BITS;
use crate::ir::{Inst, Pc, Prefilter, Program};
use crate::jit::abi::{JitStatus, offsets as off};

use super::analysis::{
    DispatchTarget, TopDispatch, analyze_top_dispatch, effective_ranges, is_tail_match,
    single_ascii_range,
};
use super::compile::{ElemWidth, uses_inline_scan};

const TAG_CHOICE: u32 = 0;
const TAG_RANGE: u32 = 1;
const TAG_UNDO_CAP: u32 = 2;
const TAG_UNDO_MARK: u32 = 3;

const STATE: Gpr = Gpr::X19;
const INPUT: Gpr = Gpr::X20;
const LEN: Gpr = Gpr::X21;
const POS: Gpr = Gpr::X22;
const BT: Gpr = Gpr::X23;
const BT_SP: Gpr = Gpr::X24;
const STEPS: Gpr = Gpr::X25;

/// Fixed local stack frame holding 4 callee-saved pairs (`X19..X26` = 64B, 16-byte aligned).
pub(crate) const A64_REGEX_FRAME_BYTES: u32 = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct BtId(u32);

/// Emits raw `AArch64` machine code bytes for `program` at element width `width` (shared by
/// runtime compilation and offline disassembly tests).
pub(crate) fn emit_bytes(program: &Program, width: ElemWidth) -> Result<Vec<u8>, AsmError> {
    Emitter::new(program, width).emit()
}

/// Compiles `program` for `width` into a W^X `AArch64` [`ExecRegion`] tracked by `live`.
#[cfg(target_arch = "aarch64")]
pub(crate) fn compile(
    program: &Program,
    width: ElemWidth,
    live: &Rc<LiveCode>,
) -> Option<ExecRegion> {
    let code = emit_bytes(program, width).ok()?;
    let unwind = UnwindSpec::for_fixed_prologue(A64_REGEX_FRAME_BYTES);
    ExecRegion::new(&code, live, Some(unwind)).ok()
}

struct Emitter<'a> {
    prog: &'a Program,
    width: ElemWidth,
    inline_scan: bool,
    top_dispatch: Option<TopDispatch>,
    asm: Assembler<AArch64>,
    inst_labels: Vec<Label>,
    stub_labels: Vec<Label>,
    tbl_label: Option<Label>,
    bt_targets: Vec<(BtId, Pc)>,
    bt_id_by_pc: Vec<Option<BtId>>,
    lbl_scan_entry: Label,
    lbl_bt: Label,
    lbl_no_match: Label,
    lbl_real_no_match: Label,
    lbl_step_limit: Label,
    lbl_overflow: Label,
    lbl_exit: Label,
}

impl<'a> Emitter<'a> {
    fn new(prog: &'a Program, width: ElemWidth) -> Self {
        let inline_scan = uses_inline_scan(prog);
        let top_dispatch = analyze_top_dispatch(prog);
        let extra_cap = if top_dispatch.is_some() { 1024 } else { 256 };
        let mut asm =
            Assembler::with_capacity(prog.instructions.len().saturating_mul(32) + extra_cap);
        let inst_labels = (0..prog.instructions.len())
            .map(|_| asm.new_label())
            .collect();
        let stub_labels = top_dispatch.as_ref().map_or_else(Vec::new, |td| {
            (0..td.stubs.len()).map(|_| asm.new_label()).collect()
        });
        let tbl_label = top_dispatch.as_ref().map(|_| asm.new_label());
        let (
            lbl_scan_entry,
            lbl_bt,
            lbl_no_match,
            lbl_real_no_match,
            lbl_step_limit,
            lbl_overflow,
            lbl_exit,
        ) = (
            asm.new_label(),
            asm.new_label(),
            asm.new_label(),
            asm.new_label(),
            asm.new_label(),
            asm.new_label(),
            asm.new_label(),
        );
        let mut em = Self {
            prog,
            width,
            inline_scan,
            top_dispatch,
            asm,
            inst_labels,
            stub_labels,
            tbl_label,
            bt_targets: Vec::new(),
            bt_id_by_pc: vec![None; prog.instructions.len()],
            lbl_scan_entry,
            lbl_bt,
            lbl_no_match,
            lbl_real_no_match,
            lbl_step_limit,
            lbl_overflow,
            lbl_exit,
        };
        em.collect_bt_targets();
        em
    }

    fn collect_bt_targets(&mut self) {
        if let Some(ref td) = self.top_dispatch {
            let extra: Vec<Pc> = td
                .stubs
                .iter()
                .flat_map(|pcs| pcs[1..].iter().copied())
                .collect();
            for pc in extra {
                self.register_bt(pc);
            }
        }
        for (idx, &inst) in self.prog.instructions.iter().enumerate() {
            match inst {
                Inst::Split { second, .. } => self.register_bt(second),
                Inst::RepeatCharGreedy { .. }
                | Inst::RepeatClassGreedy { .. }
                | Inst::RepeatAnyGreedy { .. } => {
                    if let Ok(next) = u32::try_from(idx + 1) {
                        self.register_bt(Pc(next));
                    }
                }
                Inst::MatchChar(_)
                | Inst::MatchCharNoCase(_)
                | Inst::MatchLiteral { .. }
                | Inst::MatchAny { .. }
                | Inst::MatchClass(_)
                | Inst::AnchorStart { .. }
                | Inst::AnchorEnd { .. }
                | Inst::WordBoundary { .. }
                | Inst::Jump(_)
                | Inst::SaveStart(_)
                | Inst::SaveEnd(_)
                | Inst::ClearCaptures { .. }
                | Inst::Backref { .. }
                | Inst::Lookaround { .. }
                | Inst::SetMark(_)
                | Inst::CheckProgress(_)
                | Inst::Match => {}
            }
        }
    }

    fn register_bt(&mut self, pc: Pc) {
        let idx = pc.0 as usize;
        if self.bt_id_by_pc[idx].is_some() {
            return;
        }
        if let Ok(raw) = u32::try_from(self.bt_targets.len()) {
            let id = BtId(raw);
            self.bt_id_by_pc[idx] = Some(id);
            self.bt_targets.push((id, pc));
        }
    }

    fn emit(mut self) -> Result<Vec<u8>, AsmError> {
        self.emit_prologue()?;
        self.emit_top_dispatch_entry();
        for (idx, &inst) in self.prog.instructions.iter().enumerate() {
            self.asm.bind(self.inst_labels[idx])?;
            self.emit_inst(idx, inst)?;
        }
        self.emit_top_dispatch_stubs()?;
        self.emit_backtrack()?;
        self.emit_epilogues()?;
        self.emit_top_dispatch_table()?;
        self.asm.finish()
    }

    fn emit_prologue(&mut self) -> Result<(), AsmError> {
        self.asm
            .stp(Gpr::X29, Gpr::X30, Gpr::Sp, -16, PairMode::PreIndex);
        self.asm.mov_rr(Gpr::X29, Gpr::Sp);
        self.asm.sub_imm(Gpr::Sp, Gpr::Sp, A64_REGEX_FRAME_BYTES);
        debug_assert_eq!(
            self.asm.offset(),
            usize::from(aarch64_fixed_prologue_size(A64_REGEX_FRAME_BYTES))
        );
        self.asm
            .stp(Gpr::X19, Gpr::X20, Gpr::Sp, 0, PairMode::Offset);
        self.asm
            .stp(Gpr::X21, Gpr::X22, Gpr::Sp, 16, PairMode::Offset);
        self.asm
            .stp(Gpr::X23, Gpr::X24, Gpr::Sp, 32, PairMode::Offset);
        self.asm
            .stp(Gpr::X25, Gpr::X26, Gpr::Sp, 48, PairMode::Offset);

        self.asm.mov_rr(STATE, Gpr::X0);
        self.asm.ldr(INPUT, Mem::disp(STATE, off::INPUT_PTR));
        self.asm.ldr(LEN, Mem::disp(STATE, off::INPUT_LEN));
        self.asm.ldr(POS, Mem::disp(STATE, off::START_POS));
        self.asm.ldr(BT, Mem::disp(STATE, off::BT_STACK_PTR));
        self.asm.movz(BT_SP, 0, 0);
        self.asm.ldr(STEPS, Mem::disp(STATE, off::STEPS_LEFT));

        self.asm.bind(self.lbl_scan_entry)?;
        if self.inline_scan {
            match self.prog.prefilter {
                Prefilter::AsciiStartBitmap(bits) => {
                    let (scan_skip, scan_hit) = (self.asm.new_label(), self.asm.new_label());
                    self.asm.cmp_reg(POS, LEN);
                    self.asm.b_cond(Cond::HS, self.lbl_real_no_match);
                    self.load_unit(Gpr::X0, 0);
                    self.asm.cmp32_imm(Gpr::X0, 128);
                    self.asm.b_cond(Cond::HS, scan_skip);
                    self.test_ascii_bitmap(Gpr::X0, bits, scan_hit, scan_skip);
                    self.asm.bind(scan_skip)?;
                    self.asm.add_imm(POS, POS, 1);
                    self.asm.b(self.lbl_scan_entry);
                    self.asm.bind(scan_hit)?;
                }
                Prefilter::InnerByteAfterClass {
                    byte,
                    class_bits,
                    min_len,
                    max_len,
                } => {
                    self.emit_inline_inner_byte_scan(byte, class_bits, min_len, max_len)?;
                }
                _ => {}
            }
        }
        self.asm.str(POS, Mem::disp(STATE, off::MATCH_START));
        self.consume_step();
        Ok(())
    }

    fn emit_inline_inner_byte_scan(
        &mut self,
        byte: u8,
        class_bits: [u64; 2],
        min_len: u32,
        max_len: Option<u32>,
    ) -> Result<(), AsmError> {
        let (find_start, byte_loop, found_byte, back_loop, back_done, advance, hit) = (
            self.asm.new_label(),
            self.asm.new_label(),
            self.asm.new_label(),
            self.asm.new_label(),
            self.asm.new_label(),
            self.asm.new_label(),
            self.asm.new_label(),
        );
        // `X9 = POS + min_len`; abort if `X9 >= LEN`.
        self.asm.mov_rr(Gpr::X9, POS);
        if min_len != 0 {
            self.emit_add64_imm(Gpr::X9, Gpr::X9, min_len);
        }
        self.asm.bind(find_start)?;
        self.asm.bind(byte_loop)?;
        self.asm.cmp_reg(Gpr::X9, LEN);
        self.asm.b_cond(Cond::HS, self.lbl_real_no_match);
        match self.width {
            ElemWidth::Latin1 => self.asm.ldrb(Gpr::X0, Mem::indexed(INPUT, Gpr::X9, false)),
            ElemWidth::Utf16 => self.asm.ldrh(Gpr::X0, Mem::indexed(INPUT, Gpr::X9, true)),
        }
        self.asm.cmp32_imm(Gpr::X0, u32::from(byte));
        self.asm.b_cond(Cond::Eq, found_byte);
        self.asm.add_imm(Gpr::X9, Gpr::X9, 1);
        self.asm.b(byte_loop);

        // Rewind `X13 = hit` down to `X12 = floor` while preceding unit belongs to `class_bits`.
        self.asm.bind(found_byte)?;
        self.asm.mov_rr(Gpr::X12, POS);
        if let Some(mx) = max_len {
            self.asm.mov_imm32(Gpr::X11, mx);
            self.asm.subs_reg(Gpr::X10, Gpr::X9, Gpr::X11);
            self.asm.csel(Gpr::X10, Gpr::Xzr, Gpr::X10, Cond::LO);
            self.asm.cmp_reg(Gpr::X10, Gpr::X12);
            self.asm.csel(Gpr::X12, Gpr::X10, Gpr::X12, Cond::Hi);
        }
        self.asm.mov_rr(Gpr::X13, Gpr::X9);
        self.asm.bind(back_loop)?;
        self.asm.cmp_reg(Gpr::X13, Gpr::X12);
        self.asm.b_cond(Cond::Ls, back_done);
        self.asm.sub_imm(Gpr::X16, Gpr::X13, 1);
        match self.width {
            ElemWidth::Latin1 => self.asm.ldrb(Gpr::X0, Mem::indexed(INPUT, Gpr::X16, false)),
            ElemWidth::Utf16 => self.asm.ldrh(Gpr::X0, Mem::indexed(INPUT, Gpr::X16, true)),
        }
        if let Some((lo, hi)) = single_ascii_range(class_bits) {
            self.emit_sub32_imm(Gpr::X0, Gpr::X0, lo);
            self.emit_cmp32_imm(Gpr::X0, hi - lo);
            self.asm.b_cond(Cond::Hi, back_done);
            self.asm.sub_imm(Gpr::X13, Gpr::X13, 1);
            self.asm.b(back_loop);
        } else {
            let back_step = self.asm.new_label();
            self.asm.cmp32_imm(Gpr::X0, 128);
            self.asm.b_cond(Cond::HS, back_done);
            self.test_ascii_bitmap(Gpr::X0, class_bits, back_step, back_done);
            self.asm.bind(back_step)?;
            self.asm.sub_imm(Gpr::X13, Gpr::X13, 1);
            self.asm.b(back_loop);
        }

        self.asm.bind(back_done)?;
        self.asm.sub_reg(Gpr::X0, Gpr::X9, Gpr::X13);
        self.emit_cmp64_imm(Gpr::X0, min_len);
        self.asm.b_cond(Cond::LO, advance);
        self.asm.mov_rr(POS, Gpr::X13);
        self.asm.b(hit);

        self.asm.bind(advance)?;
        self.asm.add_imm(Gpr::X9, Gpr::X9, 1);
        self.asm.b(find_start);
        self.asm.bind(hit)
    }

    fn emit_top_dispatch_entry(&mut self) {
        let Some(tbl_label) = self.tbl_label else {
            return;
        };
        self.asm.cmp_reg(POS, LEN);
        self.asm.b_cond(Cond::HS, self.inst_labels[0]);
        self.load_unit(Gpr::X0, 0);
        self.asm.cmp32_imm(Gpr::X0, 128);
        self.asm.b_cond(Cond::HS, self.inst_labels[0]);
        self.asm.adr(Gpr::X9, tbl_label);
        self.asm
            .ldrsw(Gpr::X10, Mem::indexed(Gpr::X9, Gpr::X0, true));
        self.asm.add_reg(Gpr::X9, Gpr::X9, Gpr::X10);
        self.asm.br(Gpr::X9);
    }

    fn emit_top_dispatch_stubs(&mut self) -> Result<(), AsmError> {
        let Some(stubs) = self.top_dispatch.as_ref().map(|td| td.stubs.clone()) else {
            return Ok(());
        };
        for (idx, pcs) in stubs.iter().enumerate() {
            self.asm.bind(self.stub_labels[idx])?;
            for &fallback_pc in pcs[1..].iter().rev() {
                self.consume_step();
                let target_id = self.bt_id_by_pc[fallback_pc.0 as usize].map_or(0, |id| id.0);
                self.asm.mov_imm32(Gpr::X9, target_id);
                self.bt_push3(Gpr::X9, POS, TAG_CHOICE);
            }
            self.asm.b(self.inst_labels[pcs[0].0 as usize]);
        }
        Ok(())
    }

    fn emit_top_dispatch_table(&mut self) -> Result<(), AsmError> {
        let (Some(tbl_label), Some(td)) = (self.tbl_label, &self.top_dispatch) else {
            return Ok(());
        };
        self.asm.bind(tbl_label)?;
        let tbl_off = self.asm.offset();
        debug_assert_eq!(tbl_off % 4, 0);
        for entry in td.entries {
            let target_lbl = match entry {
                None => self.lbl_no_match,
                Some(DispatchTarget::Single(pc)) => self.inst_labels[pc.0 as usize],
                Some(DispatchTarget::Stub(idx)) => self.stub_labels[idx],
            };
            let target_off = self
                .asm
                .label_offset(target_lbl)
                .ok_or(AsmError::UnboundLabel(target_lbl))?;
            let delta = i64::try_from(target_off)
                .ok()
                .zip(i64::try_from(tbl_off).ok())
                .and_then(|(t, b)| t.checked_sub(b))
                .ok_or(AsmError::DispOutOfRange)?;
            let rel = i32::try_from(delta).map_err(|_| AsmError::DispOutOfRange)?;
            self.asm.emit_raw_i32(rel);
        }
        Ok(())
    }

    fn emit_epilogues(&mut self) -> Result<(), AsmError> {
        self.asm.bind(self.lbl_no_match)?;
        if self.inline_scan {
            self.asm.ldr(POS, Mem::disp(STATE, off::MATCH_START));
            self.asm.add_imm(POS, POS, 1);
            self.asm.cmp_reg(POS, LEN);
            let stop_cond = match self.prog.prefilter {
                Prefilter::AsciiStartBitmap(_) | Prefilter::InnerByteAfterClass { .. } => Cond::HS,
                _ => Cond::Hi,
            };
            self.asm.b_cond(stop_cond, self.lbl_real_no_match);
            self.asm.b(self.lbl_scan_entry);
        }

        self.asm.bind(self.lbl_real_no_match)?;
        self.asm.mov_imm32(Gpr::X0, JitStatus::NoMatch as u32);
        self.asm.b(self.lbl_exit);

        self.asm.bind(self.lbl_step_limit)?;
        self.asm.movz(STEPS, 0, 0);
        self.asm.mov_imm32(Gpr::X0, JitStatus::StepLimit as u32);
        self.asm.b(self.lbl_exit);

        self.asm.bind(self.lbl_overflow)?;
        self.asm.mov_imm32(Gpr::X0, JitStatus::StackOverflow as u32);

        self.asm.bind(self.lbl_exit)?;
        self.asm.str(BT_SP, Mem::disp(STATE, off::BT_SP));
        self.asm.str(STEPS, Mem::disp(STATE, off::STEPS_LEFT));
        self.asm.str32(Gpr::X0, Mem::disp(STATE, off::STATUS));
        self.asm
            .ldp(Gpr::X25, Gpr::X26, Gpr::Sp, 48, PairMode::Offset);
        self.asm
            .ldp(Gpr::X23, Gpr::X24, Gpr::Sp, 32, PairMode::Offset);
        self.asm
            .ldp(Gpr::X21, Gpr::X22, Gpr::Sp, 16, PairMode::Offset);
        self.asm
            .ldp(Gpr::X19, Gpr::X20, Gpr::Sp, 0, PairMode::Offset);
        self.asm.add_imm(Gpr::Sp, Gpr::Sp, A64_REGEX_FRAME_BYTES);
        self.asm
            .ldp(Gpr::X29, Gpr::X30, Gpr::Sp, 16, PairMode::PostIndex);
        self.asm.ret();
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn emit_inst(&mut self, idx: usize, inst: Inst) -> Result<(), AsmError> {
        match inst {
            Inst::MatchChar(cp) => self.emit_match_char(cp, false),
            Inst::MatchCharNoCase(cp) => self.emit_match_char(cp, true),
            Inst::MatchLiteral {
                offset,
                len,
                ignore_case,
            } => self.emit_match_literal(offset, len, ignore_case),
            Inst::MatchAny { dot_all } => self.emit_match_any(dot_all),
            Inst::MatchClass(id) => self.emit_match_class(id.0 as usize)?,
            Inst::RepeatCharGreedy {
                ch,
                min,
                max,
                ignore_case,
            } => self.emit_repeat_char(idx, ch, min, max, ignore_case)?,
            Inst::RepeatClassGreedy { class, min, max } => {
                self.emit_repeat_loop(idx, min, max, |this, step, done| {
                    this.test_class(&this.prog.classes[class.0 as usize], Gpr::X0, step, done)
                })?;
            }
            Inst::RepeatAnyGreedy { dot_all, min, max } if dot_all => {
                self.emit_repeat_bounds(min, max);
                self.asm.mov_rr(POS, Gpr::X13);
                self.emit_repeat_tail(idx)?;
            }
            Inst::RepeatAnyGreedy { min, max, .. } => {
                self.emit_repeat_loop(idx, min, max, |this, _step, done| {
                    this.branch_if_line_term(Gpr::X0, done);
                    Ok(())
                })?;
            }
            Inst::AnchorStart { multiline } => self.emit_anchor(true, multiline)?,
            Inst::AnchorEnd { multiline } => self.emit_anchor(false, multiline)?,
            Inst::WordBoundary { negated } => self.emit_word_boundary(negated)?,
            Inst::Split { first, second } => self.emit_split(idx, first, second),
            Inst::Jump(target) => {
                self.consume_step();
                if target.0 as usize != idx + 1 {
                    self.asm.b(self.inst_labels[target.0 as usize]);
                }
            }
            Inst::SaveStart(g) => {
                self.emit_save_slot(off::CAPTURES_PTR, usize::from(g.0 - 1) * 2, TAG_UNDO_CAP)?;
            }
            Inst::SaveEnd(g) => {
                let slot = usize::from(g.0 - 1) * 2 + 1;
                self.emit_save_slot(off::CAPTURES_PTR, slot, TAG_UNDO_CAP)?;
            }
            Inst::ClearCaptures { start, end } => {
                self.emit_clear_captures(usize::from(start.0 - 1) * 2, usize::from(end.0) * 2)?;
            }
            Inst::SetMark(m) => {
                self.emit_save_slot(off::MARKS_PTR, usize::from(m.0), TAG_UNDO_MARK)?;
            }
            Inst::CheckProgress(m) => {
                let disp = i32::try_from(usize::from(m.0) * 8).unwrap_or(0);
                self.asm.ldr(Gpr::X11, Mem::disp(STATE, off::MARKS_PTR));
                self.emit_ldr64_disp(Gpr::X10, Gpr::X11, disp);
                self.asm.cmp_reg(POS, Gpr::X10);
                self.asm.b_cond(Cond::Eq, self.lbl_bt);
            }
            Inst::Match => self.emit_match_exit()?,
            Inst::Backref { .. } | Inst::Lookaround { .. } => self.asm.b(self.lbl_overflow),
        }
        Ok(())
    }

    fn emit_match_exit(&mut self) -> Result<(), AsmError> {
        if self.inline_scan {
            let single_exit = self.asm.new_label();
            let non_empty = self.asm.new_label();
            self.asm.ldr(Gpr::X9, Mem::disp(STATE, off::BATCH_CAP));
            self.asm.cbz(Gpr::X9, single_exit);

            // Batched mode: append `(match_start, POS)` to `batch_ptr[batch_len * 2..]`
            // and keep scanning inside native code until `batch_cap` matches or EOF.
            self.asm.ldr(Gpr::X10, Mem::disp(STATE, off::BATCH_LEN));
            self.asm.ldr(Gpr::X11, Mem::disp(STATE, off::BATCH_PTR));
            self.asm.ldr(Gpr::X12, Mem::disp(STATE, off::MATCH_START));
            self.asm
                .add_reg_shifted(Gpr::X11, Gpr::X11, Gpr::X10, Shift::lsl(4));
            self.asm.str(Gpr::X12, Mem::disp(Gpr::X11, 0));
            self.asm.str(POS, Mem::disp(Gpr::X11, 8));
            self.asm.add_imm(Gpr::X10, Gpr::X10, 1);
            self.asm.str(Gpr::X10, Mem::disp(STATE, off::BATCH_LEN));
            self.asm.cmp_reg(Gpr::X10, Gpr::X9);
            self.asm.b_cond(Cond::HS, single_exit);

            self.asm.cmp_reg(POS, Gpr::X12);
            self.asm.b_cond(Cond::Ne, non_empty);
            self.asm.add_imm(POS, POS, 1);
            self.asm.bind(non_empty)?;
            self.asm.cmp_reg(POS, LEN);
            let stop_cond = match self.prog.prefilter {
                Prefilter::AsciiStartBitmap(_) | Prefilter::InnerByteAfterClass { .. } => Cond::HS,
                _ => Cond::Hi,
            };
            self.asm.b_cond(stop_cond, self.lbl_real_no_match);
            self.asm.movz(BT_SP, 0, 0);
            self.asm.b(self.lbl_scan_entry);

            self.asm.bind(single_exit)?;
        }
        self.asm.str(POS, Mem::disp(STATE, off::MATCH_END));
        self.asm.mov_imm32(Gpr::X0, JitStatus::Matched as u32);
        self.asm.b(self.lbl_exit);
        Ok(())
    }

    fn consume_step(&mut self) {
        self.asm.cbz(STEPS, self.lbl_step_limit);
        self.asm.sub_imm(STEPS, STEPS, 1);
    }

    fn bt_reserve(&mut self, slots: u32) {
        self.asm.add_imm(Gpr::X0, BT_SP, slots);
        self.asm.ldr(Gpr::X16, Mem::disp(STATE, off::BT_CAP));
        self.asm.cmp_reg(Gpr::X0, Gpr::X16);
        self.asm.b_cond(Cond::Hi, self.lbl_overflow);
    }

    fn bt_push3(&mut self, w0: Gpr, w1: Gpr, tag: u32) {
        debug_assert!(w0 != Gpr::X0 && w1 != Gpr::X0 && w0 != Gpr::X16 && w1 != Gpr::X16);
        self.bt_reserve(3);
        self.asm.add_reg_shifted(Gpr::X16, BT, BT_SP, Shift::lsl(3));
        self.asm.str(w0, Mem::disp(Gpr::X16, 0));
        self.asm.str(w1, Mem::disp(Gpr::X16, 8));
        self.asm.mov_imm32(Gpr::X0, tag);
        self.asm.str(Gpr::X0, Mem::disp(Gpr::X16, 16));
        self.asm.add_imm(BT_SP, BT_SP, 3);
    }

    fn load_unit(&mut self, dst: Gpr, disp_bytes: i32) {
        if disp_bytes == 0 {
            match self.width {
                ElemWidth::Latin1 => self.asm.ldrb(dst, Mem::indexed(INPUT, POS, false)),
                ElemWidth::Utf16 => self.asm.ldrh(dst, Mem::indexed(INPUT, POS, true)),
            }
            return;
        }
        match self.width {
            ElemWidth::Latin1 => {
                self.asm.add_reg(Gpr::X16, INPUT, POS);
                if (0..=4095).contains(&disp_bytes) || (-256..=255).contains(&disp_bytes) {
                    self.asm.ldrb(dst, Mem::disp(Gpr::X16, disp_bytes));
                } else {
                    self.asm
                        .mov_imm64(Gpr::X17, i64::from(disp_bytes).cast_unsigned());
                    self.asm.add_reg(Gpr::X16, Gpr::X16, Gpr::X17);
                    self.asm.ldrb(dst, Mem::base(Gpr::X16));
                }
            }
            ElemWidth::Utf16 => {
                self.asm
                    .add_reg_shifted(Gpr::X16, INPUT, POS, Shift::lsl(1));
                if (disp_bytes >= 0 && disp_bytes % 2 == 0 && disp_bytes <= 4095 * 2)
                    || (-256..=255).contains(&disp_bytes)
                {
                    self.asm.ldrh(dst, Mem::disp(Gpr::X16, disp_bytes));
                } else {
                    self.asm
                        .mov_imm64(Gpr::X17, i64::from(disp_bytes).cast_unsigned());
                    self.asm.add_reg(Gpr::X16, Gpr::X16, Gpr::X17);
                    self.asm.ldrh(dst, Mem::base(Gpr::X16));
                }
            }
        }
    }

    fn emit_cmp32_imm(&mut self, reg: Gpr, imm: u32) {
        if try_encode_add_sub_imm(imm).is_some() {
            self.asm.cmp32_imm(reg, imm);
        } else {
            self.asm.mov_imm32(Gpr::X16, imm);
            self.asm.cmp32_reg(reg, Gpr::X16);
        }
    }

    fn emit_cmp64_imm(&mut self, reg: Gpr, imm: u32) {
        if try_encode_add_sub_imm(imm).is_some() {
            self.asm.cmp_imm(reg, imm);
        } else {
            self.asm.mov_imm32(Gpr::X16, imm);
            self.asm.cmp_reg(reg, Gpr::X16);
        }
    }

    fn emit_add64_imm(&mut self, dst: Gpr, src: Gpr, imm: u32) {
        if try_encode_add_sub_imm(imm).is_some() {
            self.asm.add_imm(dst, src, imm);
        } else {
            self.asm.mov_imm32(Gpr::X16, imm);
            self.asm.add_reg(dst, src, Gpr::X16);
        }
    }

    fn emit_sub32_imm(&mut self, dst: Gpr, src: Gpr, imm: u32) {
        if try_encode_add_sub_imm(imm).is_some() {
            self.asm.sub32_imm(dst, src, imm);
        } else {
            self.asm.mov_imm32(Gpr::X16, imm);
            self.asm.sub32_reg(dst, src, Gpr::X16);
        }
    }

    fn emit_ldr64_disp(&mut self, dst: Gpr, base: Gpr, disp: i32) {
        if (disp >= 0 && disp % 8 == 0 && disp <= 4095 * 8) || (-256..=255).contains(&disp) {
            self.asm.ldr(dst, Mem::disp(base, disp));
        } else {
            self.asm
                .mov_imm64(Gpr::X16, i64::from(disp).cast_unsigned());
            self.asm.add_reg(Gpr::X16, base, Gpr::X16);
            self.asm.ldr(dst, Mem::base(Gpr::X16));
        }
    }

    fn emit_str64_disp(&mut self, src: Gpr, base: Gpr, disp: i32) {
        if (disp >= 0 && disp % 8 == 0 && disp <= 4095 * 8) || (-256..=255).contains(&disp) {
            self.asm.str(src, Mem::disp(base, disp));
        } else {
            self.asm
                .mov_imm64(Gpr::X16, i64::from(disp).cast_unsigned());
            self.asm.add_reg(Gpr::X16, base, Gpr::X16);
            self.asm.str(src, Mem::base(Gpr::X16));
        }
    }

    fn test_char(&mut self, ch: Gpr, target: u32, ignore_case: bool, on_fail: Label) {
        if ignore_case && matches!(target, 0x41..=0x5A | 0x61..=0x7A) {
            self.asm.orr32_imm(ch, ch, 0x20);
            self.emit_cmp32_imm(ch, target | 0x20);
        } else {
            self.emit_cmp32_imm(ch, target);
        }
        self.asm.b_cond(Cond::Ne, on_fail);
    }

    fn emit_match_char(&mut self, target: u32, ignore_case: bool) {
        if target > self.width.max_unit() {
            self.asm.b(self.lbl_bt);
            return;
        }
        self.asm.cmp_reg(POS, LEN);
        self.asm.b_cond(Cond::HS, self.lbl_bt);
        self.load_unit(Gpr::X0, 0);
        self.test_char(Gpr::X0, target, ignore_case, self.lbl_bt);
        self.asm.add_imm(POS, POS, 1);
    }

    fn emit_match_literal(&mut self, offset: u32, len: u32, ignore_case: bool) {
        if len == 0 {
            return;
        }
        let slice = &self.prog.literals[offset as usize..(offset + len) as usize];
        if slice.iter().any(|&cp| cp > self.width.max_unit()) {
            self.asm.b(self.lbl_bt);
            return;
        }
        self.asm.sub_reg(Gpr::X0, LEN, POS);
        self.emit_cmp64_imm(Gpr::X0, len);
        self.asm.b_cond(Cond::LO, self.lbl_bt);
        let stride = self.width.bytes();
        for (i, &cp) in slice.iter().enumerate() {
            self.load_unit(Gpr::X0, i32::try_from(i).unwrap_or(0) * stride);
            self.test_char(Gpr::X0, cp, ignore_case, self.lbl_bt);
        }
        self.emit_add64_imm(POS, POS, len);
    }

    fn branch_if_line_term(&mut self, ch: Gpr, on_lt: Label) {
        self.asm.cmp32_imm(ch, 0x0A);
        self.asm.b_cond(Cond::Eq, on_lt);
        self.asm.cmp32_imm(ch, 0x0D);
        self.asm.b_cond(Cond::Eq, on_lt);
        match self.width {
            ElemWidth::Latin1 => {}
            ElemWidth::Utf16 => {
                self.asm.and32_imm(Gpr::X10, ch, !1_u32);
                self.emit_cmp32_imm(Gpr::X10, 0x2028);
                self.asm.b_cond(Cond::Eq, on_lt);
            }
        }
    }

    fn emit_match_any(&mut self, dot_all: bool) {
        self.asm.cmp_reg(POS, LEN);
        self.asm.b_cond(Cond::HS, self.lbl_bt);
        if !dot_all {
            self.load_unit(Gpr::X0, 0);
            self.branch_if_line_term(Gpr::X0, self.lbl_bt);
        }
        self.asm.add_imm(POS, POS, 1);
    }

    fn emit_match_class(&mut self, class_idx: usize) -> Result<(), AsmError> {
        self.asm.cmp_reg(POS, LEN);
        self.asm.b_cond(Cond::HS, self.lbl_bt);
        self.load_unit(Gpr::X0, 0);
        let ok = self.asm.new_label();
        self.test_class(&self.prog.classes[class_idx], Gpr::X0, ok, self.lbl_bt)?;
        self.asm.bind(ok)?;
        self.asm.add_imm(POS, POS, 1);
        Ok(())
    }

    fn test_ascii_bitmap(&mut self, ch: Gpr, bits: [u64; 2], on_hit: Label, on_miss: Label) {
        if bits == [0, 0] {
            self.asm.b(on_miss);
            return;
        }
        if bits == [u64::MAX, u64::MAX] {
            self.asm.b(on_hit);
            return;
        }
        if bits[1] == 0 {
            self.asm.cmp32_imm(ch, 64);
            self.asm.b_cond(Cond::HS, on_miss);
            self.asm.mov_imm64(Gpr::X10, bits[0]);
        } else if bits[0] == 0 {
            self.asm.cmp32_imm(ch, 64);
            self.asm.b_cond(Cond::LO, on_miss);
            self.asm.mov_imm64(Gpr::X10, bits[1]);
        } else {
            self.asm.mov_imm64(Gpr::X10, bits[0]);
            self.asm.mov_imm64(Gpr::X11, bits[1]);
            self.asm.cmp32_imm(ch, 64);
            self.asm.csel(Gpr::X10, Gpr::X11, Gpr::X10, Cond::HS);
        }
        self.asm.lsr_reg(Gpr::X10, Gpr::X10, ch);
        self.asm.tst_imm(Gpr::X10, 1);
        self.asm.b_cond(Cond::Eq, on_miss);
        self.asm.b(on_hit);
    }

    fn test_class(
        &mut self,
        cc: &CharClass,
        ch: Gpr,
        on_match: Label,
        on_fail: Label,
    ) -> Result<(), AsmError> {
        let (hit, miss) = if cc.is_negated() {
            (on_fail, on_match)
        } else {
            (on_match, on_fail)
        };
        let ranges = effective_ranges(cc, self.width);
        if ranges.is_empty()
            && let Some((lo, hi)) = single_ascii_range(cc.ascii_bits())
        {
            if lo == hi {
                self.emit_cmp32_imm(ch, lo);
                self.asm.b_cond(Cond::Eq, hit);
            } else {
                self.emit_sub32_imm(Gpr::X10, ch, lo);
                self.emit_cmp32_imm(Gpr::X10, hi - lo);
                self.asm.b_cond(Cond::Ls, hit);
            }
            self.asm.b(miss);
            return Ok(());
        }
        let non_ascii = if ranges.is_empty() {
            miss
        } else {
            self.asm.new_label()
        };
        self.asm.cmp32_imm(ch, 128);
        self.asm.b_cond(Cond::HS, non_ascii);
        self.test_ascii_bitmap(ch, cc.ascii_bits(), hit, miss);
        if ranges.is_empty() {
            return Ok(());
        }
        self.asm.bind(non_ascii)?;
        if ranges == [(128, self.width.max_unit())] {
            self.asm.b(hit);
            return Ok(());
        }
        for (lo, hi) in ranges {
            if lo == hi {
                self.emit_cmp32_imm(ch, lo);
                self.asm.b_cond(Cond::Eq, hit);
            } else {
                self.emit_sub32_imm(Gpr::X10, ch, lo);
                self.emit_cmp32_imm(Gpr::X10, hi - lo);
                self.asm.b_cond(Cond::Ls, hit);
            }
        }
        self.asm.b(miss);
        Ok(())
    }

    /// Computes `X12 = min_end` and `X13 = max_end` for greedy repetition loops.
    fn emit_repeat_bounds(&mut self, min: u32, max: Option<u32>) {
        if min > 0 {
            self.asm.sub_reg(Gpr::X0, LEN, POS);
            self.asm.mov_imm32(Gpr::X10, min);
            self.asm.cmp_reg(Gpr::X0, Gpr::X10);
            self.asm.b_cond(Cond::LO, self.lbl_bt);
            self.asm.add_reg(Gpr::X12, POS, Gpr::X10);
        } else {
            self.asm.mov_rr(Gpr::X12, POS);
        }
        if let Some(hi) = max {
            self.asm.sub_reg(Gpr::X0, LEN, POS);
            self.asm.mov_imm32(Gpr::X10, hi);
            self.asm.cmp_reg(Gpr::X0, Gpr::X10);
            self.asm.csel(Gpr::X0, Gpr::X10, Gpr::X0, Cond::Hi);
            self.asm.add_reg(Gpr::X13, POS, Gpr::X0);
        } else {
            self.asm.mov_rr(Gpr::X13, LEN);
        }
    }

    fn emit_repeat_tail(&mut self, idx: usize) -> Result<(), AsmError> {
        self.asm.cmp_reg(POS, Gpr::X12);
        self.asm.b_cond(Cond::LO, self.lbl_bt);
        if let Ok(next_pc) = u32::try_from(idx + 1)
            && is_tail_match(self.prog, Pc(next_pc))
        {
            return Ok(());
        }
        let after = self.asm.new_label();
        self.asm.b_cond(Cond::Eq, after);
        let target_id = self.bt_id_by_pc[idx + 1].map_or(0, |id| id.0);
        self.bt_reserve(4);
        self.asm.add_reg_shifted(Gpr::X16, BT, BT_SP, Shift::lsl(3));
        self.asm.mov_imm32(Gpr::X0, target_id);
        self.asm.str(Gpr::X0, Mem::disp(Gpr::X16, 0));
        self.asm.str(Gpr::X12, Mem::disp(Gpr::X16, 8));
        self.asm.str(POS, Mem::disp(Gpr::X16, 16));
        self.asm.mov_imm32(Gpr::X0, TAG_RANGE);
        self.asm.str(Gpr::X0, Mem::disp(Gpr::X16, 24));
        self.asm.add_imm(BT_SP, BT_SP, 4);
        self.asm.bind(after)
    }

    fn emit_repeat_loop(
        &mut self,
        idx: usize,
        min: u32,
        max: Option<u32>,
        body: impl FnOnce(&mut Self, Label, Label) -> Result<(), AsmError>,
    ) -> Result<(), AsmError> {
        self.emit_repeat_bounds(min, max);
        let (head, step, done) = (
            self.asm.new_label(),
            self.asm.new_label(),
            self.asm.new_label(),
        );
        self.asm.bind(head)?;
        self.asm.cmp_reg(POS, Gpr::X13);
        self.asm.b_cond(Cond::HS, done);
        self.load_unit(Gpr::X0, 0);
        body(self, step, done)?;
        self.asm.bind(step)?;
        self.asm.add_imm(POS, POS, 1);
        self.asm.b(head);
        self.asm.bind(done)?;
        self.emit_repeat_tail(idx)
    }

    fn emit_repeat_char(
        &mut self,
        idx: usize,
        target: u32,
        min: u32,
        max: Option<u32>,
        ignore_case: bool,
    ) -> Result<(), AsmError> {
        if target > self.width.max_unit() {
            if min > 0 {
                self.asm.b(self.lbl_bt);
            }
            return Ok(());
        }
        self.emit_repeat_loop(idx, min, max, |this, _step, done| {
            this.test_char(Gpr::X0, target, ignore_case, done);
            Ok(())
        })
    }

    fn emit_anchor(&mut self, is_start: bool, multiline: bool) -> Result<(), AsmError> {
        let ok = self.asm.new_label();
        let boundary_target = if multiline { ok } else { self.lbl_bt };
        let cond = if multiline { Cond::Eq } else { Cond::Ne };
        if is_start {
            self.asm.cmp_imm(POS, 0);
        } else {
            self.asm.cmp_reg(POS, LEN);
        }
        self.asm.b_cond(cond, boundary_target);
        if !multiline {
            return self.asm.bind(ok);
        }
        let disp = if is_start { -self.width.bytes() } else { 0 };
        self.load_unit(Gpr::X0, disp);
        self.branch_if_line_term(Gpr::X0, ok);
        self.asm.b(self.lbl_bt);
        self.asm.bind(ok)
    }

    fn emit_word_boundary(&mut self, negated: bool) -> Result<(), AsmError> {
        let (check_right, compare) = (self.asm.new_label(), self.asm.new_label());
        self.asm.movz(Gpr::X12, 0, 0);
        self.asm.cbz(POS, check_right);
        self.load_unit(Gpr::X0, -self.width.bytes());
        self.set_if_word(Gpr::X0, Gpr::X12, check_right)?;

        self.asm.bind(check_right)?;
        self.asm.movz(Gpr::X13, 0, 0);
        self.asm.cmp_reg(POS, LEN);
        self.asm.b_cond(Cond::HS, compare);
        self.load_unit(Gpr::X0, 0);
        self.set_if_word(Gpr::X0, Gpr::X13, compare)?;

        self.asm.bind(compare)?;
        self.asm.cmp32_reg(Gpr::X12, Gpr::X13);
        self.asm
            .b_cond(if negated { Cond::Ne } else { Cond::Eq }, self.lbl_bt);
        Ok(())
    }

    fn set_if_word(&mut self, ch: Gpr, dst: Gpr, done: Label) -> Result<(), AsmError> {
        let hit = self.asm.new_label();
        self.asm.cmp32_imm(ch, 128);
        self.asm.b_cond(Cond::HS, done);
        self.test_ascii_bitmap(ch, WORD_BITS, hit, done);
        self.asm.bind(hit)?;
        self.asm.movz32(dst, 1, 0);
        Ok(())
    }

    fn emit_split(&mut self, idx: usize, first: Pc, second: Pc) {
        self.consume_step();
        let target_id = self.bt_id_by_pc[second.0 as usize].map_or(0, |id| id.0);
        self.asm.mov_imm32(Gpr::X9, target_id);
        self.bt_push3(Gpr::X9, POS, TAG_CHOICE);
        if first.0 as usize != idx + 1 {
            self.asm.b(self.inst_labels[first.0 as usize]);
        }
    }

    fn emit_save_slot(&mut self, ptr_off: i32, slot: usize, tag: u32) -> Result<(), AsmError> {
        let done = self.asm.new_label();
        let disp = i32::try_from(slot * 8).unwrap_or(0);
        self.asm.ldr(Gpr::X11, Mem::disp(STATE, ptr_off));
        self.emit_ldr64_disp(Gpr::X10, Gpr::X11, disp);
        self.asm.cmp_reg(Gpr::X10, POS);
        self.asm.b_cond(Cond::Eq, done);
        self.asm
            .mov_imm32(Gpr::X9, u32::try_from(slot).unwrap_or(0));
        self.bt_push3(Gpr::X9, Gpr::X10, tag);
        self.emit_str64_disp(POS, Gpr::X11, disp);
        self.asm.bind(done)
    }

    fn emit_clear_captures(&mut self, start_slot: usize, end_slot: usize) -> Result<(), AsmError> {
        let (head, next, done) = (
            self.asm.new_label(),
            self.asm.new_label(),
            self.asm.new_label(),
        );
        self.asm
            .mov_imm32(Gpr::X12, u32::try_from(start_slot).unwrap_or(0));
        self.asm
            .mov_imm32(Gpr::X13, u32::try_from(end_slot).unwrap_or(0));
        self.asm.ldr(Gpr::X11, Mem::disp(STATE, off::CAPTURES_PTR));
        self.asm.bind(head)?;
        self.asm.cmp_reg(Gpr::X12, Gpr::X13);
        self.asm.b_cond(Cond::HS, done);
        self.asm
            .ldr(Gpr::X10, Mem::indexed(Gpr::X11, Gpr::X12, true));
        self.asm.cmn_imm(Gpr::X10, 1);
        self.asm.b_cond(Cond::Eq, next);
        self.bt_push3(Gpr::X12, Gpr::X10, TAG_UNDO_CAP);
        self.asm.movn(Gpr::X0, 0, 0); // -1_i64
        self.asm
            .str(Gpr::X0, Mem::indexed(Gpr::X11, Gpr::X12, true));
        self.asm.bind(next)?;
        self.asm.add_imm(Gpr::X12, Gpr::X12, 1);
        self.asm.b(head);
        self.asm.bind(done)
    }

    fn emit_pop_undo(&mut self, ptr_off: i32) {
        self.asm.sub_imm(BT_SP, BT_SP, 3);
        self.asm.add_reg_shifted(Gpr::X16, BT, BT_SP, Shift::lsl(3));
        self.asm.ldr(Gpr::X9, Mem::disp(Gpr::X16, 0));
        self.asm.ldr(Gpr::X10, Mem::disp(Gpr::X16, 8));
        self.asm.ldr(Gpr::X11, Mem::disp(STATE, ptr_off));
        self.asm
            .str(Gpr::X10, Mem::indexed(Gpr::X11, Gpr::X9, true));
        self.asm.b(self.lbl_bt);
    }

    fn emit_backtrack(&mut self) -> Result<(), AsmError> {
        let (bt_choice, bt_range, bt_undo_cap, bt_keep, bt_dispatch) = (
            self.asm.new_label(),
            self.asm.new_label(),
            self.asm.new_label(),
            self.asm.new_label(),
            self.asm.new_label(),
        );
        self.asm.bind(self.lbl_bt)?;
        self.asm.cbz(BT_SP, self.lbl_no_match);
        self.asm.add_reg_shifted(Gpr::X16, BT, BT_SP, Shift::lsl(3));
        self.asm.ldur(Gpr::X0, Gpr::X16, -8);
        self.asm.cmp32_imm(Gpr::X0, TAG_CHOICE);
        self.asm.b_cond(Cond::Eq, bt_choice);
        self.asm.cmp32_imm(Gpr::X0, TAG_RANGE);
        self.asm.b_cond(Cond::Eq, bt_range);
        self.asm.cmp32_imm(Gpr::X0, TAG_UNDO_CAP);
        self.asm.b_cond(Cond::Eq, bt_undo_cap);
        self.emit_pop_undo(off::MARKS_PTR);

        self.asm.bind(bt_undo_cap)?;
        self.emit_pop_undo(off::CAPTURES_PTR);

        self.asm.bind(bt_choice)?;
        self.consume_step();
        self.asm.sub_imm(BT_SP, BT_SP, 3);
        self.asm.add_reg_shifted(Gpr::X16, BT, BT_SP, Shift::lsl(3));
        self.asm.ldr(Gpr::X0, Mem::disp(Gpr::X16, 0));
        self.asm.ldr(POS, Mem::disp(Gpr::X16, 8));
        self.asm.b(bt_dispatch);

        self.asm.bind(bt_range)?;
        self.consume_step();
        self.asm.add_reg_shifted(Gpr::X16, BT, BT_SP, Shift::lsl(3));
        self.asm.ldur(Gpr::X0, Gpr::X16, -32);
        self.asm.ldur(Gpr::X9, Gpr::X16, -24);
        self.asm.ldur(POS, Gpr::X16, -16);
        self.asm.sub_imm(POS, POS, 1);
        self.asm.cmp_reg(POS, Gpr::X9);
        self.asm.b_cond(Cond::Hi, bt_keep);
        self.asm.sub_imm(BT_SP, BT_SP, 4);
        self.asm.b(bt_dispatch);

        self.asm.bind(bt_keep)?;
        self.asm.stur(POS, Gpr::X16, -16);
        self.asm.bind(bt_dispatch)?;
        let targets = self.bt_targets.clone();
        self.emit_dispatch(&targets)
    }

    fn emit_dispatch(&mut self, targets: &[(BtId, Pc)]) -> Result<(), AsmError> {
        match targets {
            [] => self.asm.b(self.lbl_no_match),
            [(_, pc)] => self.asm.b(self.inst_labels[pc.0 as usize]),
            [(id0, pc0), (_, pc1)] => {
                self.emit_cmp32_imm(Gpr::X0, id0.0);
                self.asm.b_cond(Cond::Eq, self.inst_labels[pc0.0 as usize]);
                self.asm.b(self.inst_labels[pc1.0 as usize]);
            }
            _ => {
                let mid = targets.len() / 2;
                let (mid_id, mid_pc) = targets[mid];
                let right = self.asm.new_label();
                self.emit_cmp32_imm(Gpr::X0, mid_id.0);
                self.asm
                    .b_cond(Cond::Eq, self.inst_labels[mid_pc.0 as usize]);
                self.asm.b_cond(Cond::Hi, right);
                self.emit_dispatch(&targets[..mid])?;
                self.asm.bind(right)?;
                self.emit_dispatch(&targets[mid + 1..])?;
            }
        }
        Ok(())
    }
}

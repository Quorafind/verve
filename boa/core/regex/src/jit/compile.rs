//! Native machine-code compiler and JIT eligibility checker for `boa_regex` bytecode.

#![forbid(unsafe_code)]

use std::rc::Rc;

use boa_masm::exec::{ExecRegion, LiveCode};

use crate::ir::{Inst, Prefilter, Program};
use crate::{CharClass, Flags};

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
use super::analysis::analyze_top_dispatch;

/// Returns `true` when the R2 JIT embeds the non-sticky outer candidate scan loop inside native
/// machine code instead of bouncing back to Rust on each failed offset.
#[must_use]
pub(crate) const fn uses_inline_scan(program: &Program) -> bool {
    if program.flags.contains(Flags::STICKY) {
        return false;
    }
    match program.prefilter {
        Prefilter::None | Prefilter::AsciiStartBitmap(_) => true,
        Prefilter::InnerByteAfterClass {
            min_len, max_len, ..
        } => {
            min_len <= i32::MAX as u32
                && match max_len {
                    Some(m) => m <= i32::MAX as u32,
                    None => true,
                }
        }
        Prefilter::StartAnchor | Prefilter::LiteralPrefix(_) => false,
    }
}

/// Returns `true` when `program` compiles with a 128-entry ASCII top-level alternation jump table.
#[must_use]
pub(crate) fn has_top_dispatch(program: &Program) -> bool {
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    {
        analyze_top_dispatch(program).is_some()
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = program;
        false
    }
}

/// Code-unit element width used to monomorphize emitted machine code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ElemWidth {
    /// 8-bit Latin-1 code units (`&[u8]`).
    Latin1,
    /// 16-bit UTF-16 code units (`&[u16]`).
    Utf16,
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64", test))]
impl ElemWidth {
    pub(super) const fn bytes(self) -> i32 {
        match self {
            Self::Latin1 => 1,
            Self::Utf16 => 2,
        }
    }

    pub(super) const fn max_unit(self) -> u32 {
        match self {
            Self::Latin1 => 0xFF,
            Self::Utf16 => 0xFFFF,
        }
    }
}

/// Returns `true` if `program` lies within the x86-64 JIT-compilable bytecode subset.
#[must_use]
pub(crate) fn can_jit(program: &Program) -> bool {
    if program.flags.contains(Flags::UNICODE) || program.instructions.is_empty() {
        return false;
    }
    let len = program.instructions.len();
    u32::try_from(len).is_ok()
        && program
            .instructions
            .iter()
            .enumerate()
            .all(|(idx, &inst)| inst_can_jit(program, idx, len, inst))
}

fn inst_can_jit(program: &Program, idx: usize, len: usize, inst: Inst) -> bool {
    let has_next = idx + 1 < len;
    match inst {
        Inst::Match => true,
        Inst::Jump(target) => (target.0 as usize) < len,
        Inst::Split { first, second } => (first.0 as usize) < len && (second.0 as usize) < len,
        Inst::MatchChar(_)
        | Inst::MatchAny { .. }
        | Inst::RepeatAnyGreedy { .. }
        | Inst::AnchorStart { .. }
        | Inst::AnchorEnd { .. }
        | Inst::WordBoundary { .. } => has_next,
        Inst::MatchCharNoCase(cp) => has_next && cp < 128,
        Inst::MatchLiteral {
            offset,
            len: lit_len,
            ignore_case,
        } => {
            let start = offset as usize;
            let Some(slice) = start
                .checked_add(lit_len as usize)
                .and_then(|end| program.literals.get(start..end))
            else {
                return false;
            };
            let disp_ok = (lit_len as usize)
                .checked_mul(2)
                .is_some_and(|b| i32::try_from(b).is_ok());
            has_next && disp_ok && (!ignore_case || slice.iter().all(|&c| c < 128))
        }
        Inst::MatchClass(id) | Inst::RepeatClassGreedy { class: id, .. } => {
            has_next
                && program
                    .classes
                    .get(id.0 as usize)
                    .is_some_and(CharClass::is_jit_compatible)
        }
        Inst::RepeatCharGreedy {
            ch, ignore_case, ..
        } => has_next && (!ignore_case || ch < 128),
        Inst::SaveStart(g) | Inst::SaveEnd(g) => {
            has_next && g.0 >= 1 && g.0 <= program.capture_count
        }
        Inst::ClearCaptures { start, end } => {
            has_next && start.0 >= 1 && start.0 <= end.0 && end.0 <= program.capture_count
        }
        Inst::SetMark(m) | Inst::CheckProgress(m) => has_next && m.0 < program.mark_count,
        Inst::Backref { .. } | Inst::Lookaround { .. } => false,
    }
}

/// Compiles `program` for `width` into a W^X [`ExecRegion`] tracked by `live`.
pub(crate) fn compile_program(
    program: &Program,
    width: ElemWidth,
    live: &Rc<LiveCode>,
) -> Option<ExecRegion> {
    #[cfg(target_arch = "x86_64")]
    {
        if !can_jit(program) {
            return None;
        }
        x64_backend::compile(program, width, live)
    }
    #[cfg(target_arch = "aarch64")]
    {
        if !can_jit(program) {
            return None;
        }
        super::compile_a64::compile(program, width, live)
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = (program, width, live);
        None
    }
}

#[cfg(target_arch = "x86_64")]
mod x64_backend {
    use std::rc::Rc;

    use boa_masm::{
        AsmError, Assembler, Label,
        exec::{ExecRegion, LiveCode, UnwindSpec, fixed_prologue_size},
        x64::{Cond, Gpr, Mem, Scale, X64, Xmm},
    };

    use crate::CharClass;
    use crate::char_class::WORD_BITS;
    use crate::ir::{Inst, Pc, Prefilter, Program};
    use crate::jit::abi::{JitStatus, offsets as off};

    use super::super::analysis::{
        DispatchTarget, TopDispatch, analyze_top_dispatch, effective_ranges, is_tail_match,
        single_ascii_range,
    };
    use super::{ElemWidth, uses_inline_scan};

    /// Extracts up to 3 ASCII bytes from a sparse `AsciiStartBitmap` for 16-byte SSE2 vector
    /// scanning (`Xmm0..Xmm2` hold splatted targets; `Xmm3..Xmm5` are scratch — all 6 are
    /// volatile on both Win64 and SysV ABIs).
    fn small_ascii_bitmap_bytes(bits: [u64; 2]) -> Option<([u8; 3], usize)> {
        let total = bits[0].count_ones() + bits[1].count_ones();
        if total == 0 || total > 3 {
            return None;
        }
        let mut out = [0u8; 3];
        let mut n = 0usize;
        let mut lo = bits[0];
        while lo != 0 {
            let tz = lo.trailing_zeros() as u8;
            out[n] = tz;
            n += 1;
            lo &= lo - 1;
        }
        let mut hi = bits[1];
        while hi != 0 {
            let tz = hi.trailing_zeros() as u8;
            out[n] = 64 + tz;
            n += 1;
            hi &= hi - 1;
        }
        Some((out, n))
    }

    const TAG_CHOICE: u32 = 0;
    const TAG_RANGE: u32 = 1;
    const TAG_UNDO_CAP: u32 = 2;
    const TAG_UNDO_MARK: u32 = 3;

    const STATE: Gpr = Gpr::Rbx;
    const INPUT: Gpr = Gpr::R12;
    const LEN: Gpr = Gpr::R13;
    const POS: Gpr = Gpr::R14;
    const BT: Gpr = Gpr::R15;
    const BT_SP: Gpr = Gpr::Rdi;
    const STEPS: Gpr = Gpr::Rsi;

    #[cfg(windows)]
    const ARG0: Gpr = Gpr::Rcx;
    #[cfg(not(windows))]
    const ARG0: Gpr = Gpr::Rdi;

    #[cfg(windows)]
    const FRAME_BYTES: u32 = 64;
    #[cfg(not(windows))]
    const FRAME_BYTES: u32 = 48;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    struct BtId(u32);

    pub(super) fn compile(
        program: &Program,
        width: ElemWidth,
        live: &Rc<LiveCode>,
    ) -> Option<ExecRegion> {
        let code = Emitter::new(program, width).emit().ok()?;
        let unwind = UnwindSpec::for_fixed_prologue(FRAME_BYTES);
        ExecRegion::new(&code, live, Some(unwind)).ok()
    }

    impl ElemWidth {
        const fn scale(self) -> Scale {
            match self {
                Self::Latin1 => Scale::X1,
                Self::Utf16 => Scale::X2,
            }
        }
    }

    const fn bt_mem(disp: i32) -> Mem {
        Mem::indexed(BT, BT_SP, Scale::X8, disp)
    }

    struct Emitter<'a> {
        prog: &'a Program,
        width: ElemWidth,
        inline_scan: bool,
        top_dispatch: Option<TopDispatch>,
        asm: Assembler<X64>,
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
                Assembler::with_capacity(prog.instructions.len().saturating_mul(24) + extra_cap);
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
            self.asm.push_r(Gpr::Rbp);
            self.asm.mov_rr(Gpr::Rbp, Gpr::Rsp);
            self.asm.sub_ri(Gpr::Rsp, FRAME_BYTES.cast_signed());
            debug_assert_eq!(
                self.asm.offset(),
                usize::from(fixed_prologue_size(FRAME_BYTES))
            );
            for (slot, reg) in [
                (-8, Gpr::Rbx),
                (-16, Gpr::R12),
                (-24, Gpr::R13),
                (-32, Gpr::R14),
                (-40, Gpr::R15),
            ] {
                self.asm.mov_mr(Mem::disp(Gpr::Rbp, slot), reg);
            }
            #[cfg(windows)]
            {
                self.asm.mov_mr(Mem::disp(Gpr::Rbp, -48), Gpr::Rdi);
                self.asm.mov_mr(Mem::disp(Gpr::Rbp, -56), Gpr::Rsi);
            }
            self.asm.mov_rr(STATE, ARG0);
            self.asm.mov_rm(INPUT, Mem::disp(STATE, off::INPUT_PTR));
            self.asm.mov_rm(LEN, Mem::disp(STATE, off::INPUT_LEN));
            self.asm.mov_rm(POS, Mem::disp(STATE, off::START_POS));
            self.asm.mov_rm(BT, Mem::disp(STATE, off::BT_STACK_PTR));
            self.asm.xor32_rr(BT_SP, BT_SP);
            self.asm.mov_rm(STEPS, Mem::disp(STATE, off::STEPS_LEFT));

            // Pre-splat SSE2 search bytes once per invocation (`Xmm0..Xmm5` are volatile on both
            // Win64 and SysV ABIs and untouched everywhere else in compiled regex code).
            if self.inline_scan && matches!(self.width, ElemWidth::Latin1) {
                match self.prog.prefilter {
                    Prefilter::InnerByteAfterClass { byte, .. } => {
                        self.asm.mov_ri64(Gpr::R10, u64::from_ne_bytes([byte; 8]));
                        self.asm.movq_xg(Xmm::Xmm0, Gpr::R10);
                        self.asm.punpcklqdq(Xmm::Xmm0, Xmm::Xmm0);
                    }
                    Prefilter::AsciiStartBitmap(bits) => {
                        if let Some((bytes, count)) = small_ascii_bitmap_bytes(bits) {
                            const TARGET_XMMS: [Xmm; 3] = [Xmm::Xmm0, Xmm::Xmm1, Xmm::Xmm2];
                            for (&byte, &reg) in bytes[..count].iter().zip(&TARGET_XMMS) {
                                self.asm.mov_ri64(Gpr::R10, u64::from_ne_bytes([byte; 8]));
                                self.asm.movq_xg(reg, Gpr::R10);
                                self.asm.punpcklqdq(reg, reg);
                            }
                        }
                    }
                    _ => {}
                }
            }

            self.asm.bind(self.lbl_scan_entry)?;
            if self.inline_scan {
                match self.prog.prefilter {
                    Prefilter::AsciiStartBitmap(bits) => {
                        if matches!(self.width, ElemWidth::Latin1)
                            && let Some((_, count)) = small_ascii_bitmap_bytes(bits)
                        {
                            self.emit_sse2_ascii_set_scan(bits, count)?;
                        } else {
                            let (scan_skip, scan_hit) =
                                (self.asm.new_label(), self.asm.new_label());
                            self.asm.cmp_rr(POS, LEN);
                            self.asm.jcc(Cond::Ae, self.lbl_real_no_match);
                            self.load_unit(Gpr::Rax, 0);
                            self.asm.cmp32_ri(Gpr::Rax, 128);
                            self.asm.jcc(Cond::Ae, scan_skip);
                            self.test_ascii_bitmap(Gpr::Rax, bits, scan_hit, scan_skip);
                            self.asm.bind(scan_skip)?;
                            self.asm.add_ri(POS, 1);
                            self.asm.jmp(self.lbl_scan_entry);
                            self.asm.bind(scan_hit)?;
                        }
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
            self.asm.mov_mr(Mem::disp(STATE, off::MATCH_START), POS);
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
            // `R8 = POS + min_len`; abort if `R8 >= LEN`.
            self.asm.mov_rr(Gpr::R8, POS);
            if min_len != 0 {
                self.asm.add_ri(Gpr::R8, min_len.cast_signed());
            }
            self.asm.bind(find_start)?;
            self.asm.cmp_rr(Gpr::R8, LEN);
            self.asm.jcc(Cond::Ae, self.lbl_real_no_match);

            // Latin-1 16-byte SSE2 fast scan (`pcmpeqb + pmovmskb + bsf`); jumps directly to
            // `found_byte` on hit, or falls into `byte_loop` for the < 16 byte tail.
            if matches!(self.width, ElemWidth::Latin1) {
                self.emit_sse2_byte_scan(byte_loop, found_byte)?;
            }

            self.asm.bind(byte_loop)?;
            self.asm.cmp_rr(Gpr::R8, LEN);
            self.asm.jcc(Cond::Ae, self.lbl_real_no_match);
            match self.width {
                ElemWidth::Latin1 => self
                    .asm
                    .movzx_rm8(Gpr::Rax, Mem::indexed(INPUT, Gpr::R8, Scale::X1, 0)),
                ElemWidth::Utf16 => self
                    .asm
                    .movzx_rm16(Gpr::Rax, Mem::indexed(INPUT, Gpr::R8, Scale::X2, 0)),
            }
            self.asm.cmp32_ri(Gpr::Rax, i32::from(byte));
            self.asm.jcc(Cond::E, found_byte);
            self.asm.add_ri(Gpr::R8, 1);
            self.asm.jmp(byte_loop);

            // Rewind `R11 = hit` down to `floor` while preceding unit belongs to `class_bits`.
            self.asm.bind(found_byte)?;
            self.asm.mov_rr(Gpr::R9, POS);
            if let Some(mx) = max_len {
                let no_sat = self.asm.new_label();
                self.asm.mov_rr(Gpr::Rax, Gpr::R8);
                self.asm.sub_ri(Gpr::Rax, mx.cast_signed());
                self.asm.jcc(Cond::Ae, no_sat);
                self.asm.xor32_rr(Gpr::Rax, Gpr::Rax);
                self.asm.bind(no_sat)?;
                self.asm.cmp_rr(Gpr::Rax, Gpr::R9);
                self.asm.cmovcc_rr(Cond::A, Gpr::R9, Gpr::Rax);
            }
            self.asm.mov_rr(Gpr::R11, Gpr::R8);
            self.asm.bind(back_loop)?;
            self.asm.cmp_rr(Gpr::R11, Gpr::R9);
            self.asm.jcc(Cond::Be, back_done);
            match self.width {
                ElemWidth::Latin1 => self
                    .asm
                    .movzx_rm8(Gpr::Rax, Mem::indexed(INPUT, Gpr::R11, Scale::X1, -1)),
                ElemWidth::Utf16 => self
                    .asm
                    .movzx_rm16(Gpr::Rax, Mem::indexed(INPUT, Gpr::R11, Scale::X2, -2)),
            }
            if let Some((lo, hi)) = single_ascii_range(class_bits) {
                self.asm.sub32_ri(Gpr::Rax, lo.cast_signed());
                self.asm.cmp32_ri(Gpr::Rax, (hi - lo).cast_signed());
                self.asm.jcc(Cond::A, back_done);
                self.asm.sub_ri(Gpr::R11, 1);
                self.asm.jmp(back_loop);
            } else {
                let back_step = self.asm.new_label();
                self.asm.cmp32_ri(Gpr::Rax, 128);
                self.asm.jcc(Cond::Ae, back_done);
                self.test_ascii_bitmap(Gpr::Rax, class_bits, back_step, back_done);
                self.asm.bind(back_step)?;
                self.asm.sub_ri(Gpr::R11, 1);
                self.asm.jmp(back_loop);
            }

            self.asm.bind(back_done)?;
            self.asm.mov_rr(Gpr::Rax, Gpr::R8);
            self.asm.sub_rr(Gpr::Rax, Gpr::R11);
            self.asm.cmp_ri(Gpr::Rax, min_len.cast_signed());
            self.asm.jcc(Cond::B, advance);
            self.asm.mov_rr(POS, Gpr::R11);
            self.asm.jmp(hit);

            self.asm.bind(advance)?;
            self.asm.add_ri(Gpr::R8, 1);
            self.asm.jmp(find_start);
            self.asm.bind(hit)
        }

        fn emit_sse2_ascii_set_scan(
            &mut self,
            bits: [u64; 2],
            count: usize,
        ) -> Result<(), AsmError> {
            let (sse2_loop, sse2_hit, scalar_loop, scalar_skip, scan_hit) = (
                self.asm.new_label(),
                self.asm.new_label(),
                self.asm.new_label(),
                self.asm.new_label(),
                self.asm.new_label(),
            );
            self.asm.cmp_rr(POS, LEN);
            self.asm.jcc(Cond::Ae, self.lbl_real_no_match);
            self.asm.cmp_ri(LEN, 16);
            self.asm.jcc(Cond::B, scalar_loop);
            self.asm.lea(Gpr::R9, Mem::disp(LEN, -16));
            self.asm.cmp_rr(POS, Gpr::R9);
            self.asm.jcc(Cond::A, scalar_loop);

            self.asm.bind(sse2_loop)?;
            self.asm
                .movdqu_rm(Xmm::Xmm3, Mem::indexed(INPUT, POS, Scale::X1, 0));
            match count {
                1 => {
                    self.asm.pcmpeqb(Xmm::Xmm3, Xmm::Xmm0);
                    self.asm.pmovmskb(Gpr::Rax, Xmm::Xmm3);
                }
                2 => {
                    self.asm.movdqa_rr(Xmm::Xmm4, Xmm::Xmm3);
                    self.asm.pcmpeqb(Xmm::Xmm4, Xmm::Xmm0);
                    self.asm.pcmpeqb(Xmm::Xmm3, Xmm::Xmm1);
                    self.asm.por(Xmm::Xmm4, Xmm::Xmm3);
                    self.asm.pmovmskb(Gpr::Rax, Xmm::Xmm4);
                }
                _ => {
                    self.asm.movdqa_rr(Xmm::Xmm4, Xmm::Xmm3);
                    self.asm.pcmpeqb(Xmm::Xmm4, Xmm::Xmm0);
                    self.asm.movdqa_rr(Xmm::Xmm5, Xmm::Xmm3);
                    self.asm.pcmpeqb(Xmm::Xmm5, Xmm::Xmm1);
                    self.asm.por(Xmm::Xmm4, Xmm::Xmm5);
                    self.asm.pcmpeqb(Xmm::Xmm3, Xmm::Xmm2);
                    self.asm.por(Xmm::Xmm4, Xmm::Xmm3);
                    self.asm.pmovmskb(Gpr::Rax, Xmm::Xmm4);
                }
            }
            self.asm.test32_rr(Gpr::Rax, Gpr::Rax);
            self.asm.jcc(Cond::Ne, sse2_hit);
            self.asm.add_ri(POS, 16);
            self.asm.cmp_rr(POS, Gpr::R9);
            self.asm.jcc(Cond::Be, sse2_loop);
            self.asm.jmp(scalar_loop);

            self.asm.bind(sse2_hit)?;
            self.asm.bsf32_rr(Gpr::Rax, Gpr::Rax);
            self.asm.add_rr(POS, Gpr::Rax);
            self.asm.jmp(scan_hit);

            self.asm.bind(scalar_loop)?;
            self.asm.cmp_rr(POS, LEN);
            self.asm.jcc(Cond::Ae, self.lbl_real_no_match);
            self.load_unit(Gpr::Rax, 0);
            self.asm.cmp32_ri(Gpr::Rax, 128);
            self.asm.jcc(Cond::Ae, scalar_skip);
            self.test_ascii_bitmap(Gpr::Rax, bits, scan_hit, scalar_skip);
            self.asm.bind(scalar_skip)?;
            self.asm.add_ri(POS, 1);
            self.asm.jmp(scalar_loop);

            self.asm.bind(scan_hit)
        }

        fn emit_sse2_byte_scan(
            &mut self,
            byte_loop: Label,
            found_byte: Label,
        ) -> Result<(), AsmError> {
            let (sse2_loop, sse2_hit) = (self.asm.new_label(), self.asm.new_label());
            self.asm.cmp_ri(LEN, 16);
            self.asm.jcc(Cond::B, byte_loop);
            self.asm.lea(Gpr::R9, Mem::disp(LEN, -16));
            self.asm.cmp_rr(Gpr::R8, Gpr::R9);
            self.asm.jcc(Cond::A, byte_loop);

            self.asm.bind(sse2_loop)?;
            self.asm
                .movdqu_rm(Xmm::Xmm1, Mem::indexed(INPUT, Gpr::R8, Scale::X1, 0));
            self.asm.pcmpeqb(Xmm::Xmm1, Xmm::Xmm0);
            self.asm.pmovmskb(Gpr::Rax, Xmm::Xmm1);
            self.asm.test32_rr(Gpr::Rax, Gpr::Rax);
            self.asm.jcc(Cond::Ne, sse2_hit);
            self.asm.add_ri(Gpr::R8, 16);
            self.asm.cmp_rr(Gpr::R8, Gpr::R9);
            self.asm.jcc(Cond::Be, sse2_loop);
            self.asm.jmp(byte_loop);

            self.asm.bind(sse2_hit)?;
            self.asm.bsf32_rr(Gpr::Rax, Gpr::Rax);
            self.asm.add_rr(Gpr::R8, Gpr::Rax);
            self.asm.jmp(found_byte);
            Ok(())
        }

        fn emit_top_dispatch_entry(&mut self) {
            let Some(tbl_label) = self.tbl_label else {
                return;
            };
            self.asm.cmp_rr(POS, LEN);
            self.asm.jcc(Cond::Ae, self.inst_labels[0]);
            self.load_unit(Gpr::Rax, 0);
            self.asm.cmp32_ri(Gpr::Rax, 128);
            self.asm.jcc(Cond::Ae, self.inst_labels[0]);
            self.asm.lea_rip(Gpr::Rcx, tbl_label);
            self.asm
                .movsxd_rm(Gpr::Rdx, Mem::indexed(Gpr::Rcx, Gpr::Rax, Scale::X4, 0));
            self.asm.add_rr(Gpr::Rcx, Gpr::Rdx);
            self.asm.jmp_r(Gpr::Rcx);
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
                    self.asm.mov32_ri(Gpr::Rcx, target_id);
                    self.bt_push3(Gpr::Rcx, POS, TAG_CHOICE);
                }
                self.asm.jmp(self.inst_labels[pcs[0].0 as usize]);
            }
            Ok(())
        }

        fn emit_top_dispatch_table(&mut self) -> Result<(), AsmError> {
            let (Some(tbl_label), Some(td)) = (self.tbl_label, &self.top_dispatch) else {
                return Ok(());
            };
            self.asm.bind(tbl_label)?;
            let tbl_off = self.asm.offset();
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
                self.asm.mov_rm(POS, Mem::disp(STATE, off::MATCH_START));
                self.asm.add_ri(POS, 1);
                self.asm.cmp_rr(POS, LEN);
                let stop_cond = match self.prog.prefilter {
                    Prefilter::AsciiStartBitmap(_) | Prefilter::InnerByteAfterClass { .. } => {
                        Cond::Ae
                    }
                    _ => Cond::A,
                };
                self.asm.jcc(stop_cond, self.lbl_real_no_match);
                self.asm.jmp(self.lbl_scan_entry);
            }

            self.asm.bind(self.lbl_real_no_match)?;
            self.asm.mov32_ri(Gpr::Rax, JitStatus::NoMatch as u32);
            self.asm.jmp(self.lbl_exit);

            self.asm.bind(self.lbl_step_limit)?;
            self.asm.xor32_rr(STEPS, STEPS);
            self.asm.mov32_ri(Gpr::Rax, JitStatus::StepLimit as u32);
            self.asm.jmp(self.lbl_exit);

            self.asm.bind(self.lbl_overflow)?;
            self.asm.mov32_ri(Gpr::Rax, JitStatus::StackOverflow as u32);

            self.asm.bind(self.lbl_exit)?;
            self.asm.mov_mr(Mem::disp(STATE, off::BT_SP), BT_SP);
            self.asm.mov_mr(Mem::disp(STATE, off::STEPS_LEFT), STEPS);
            self.asm.mov32_mr(Mem::disp(STATE, off::STATUS), Gpr::Rax);
            #[cfg(windows)]
            {
                self.asm.mov_rm(Gpr::Rsi, Mem::disp(Gpr::Rbp, -56));
                self.asm.mov_rm(Gpr::Rdi, Mem::disp(Gpr::Rbp, -48));
            }
            for (slot, reg) in [
                (-40, Gpr::R15),
                (-32, Gpr::R14),
                (-24, Gpr::R13),
                (-16, Gpr::R12),
                (-8, Gpr::Rbx),
            ] {
                self.asm.mov_rm(reg, Mem::disp(Gpr::Rbp, slot));
            }
            self.asm.add_ri(Gpr::Rsp, FRAME_BYTES.cast_signed());
            self.asm.pop_r(Gpr::Rbp);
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
                        this.test_class(&this.prog.classes[class.0 as usize], Gpr::Rax, step, done)
                    })?;
                }
                Inst::RepeatAnyGreedy { dot_all, min, max } if dot_all => {
                    self.emit_repeat_bounds(min, max);
                    self.asm.mov_rr(POS, Gpr::R9);
                    self.emit_repeat_tail(idx)?;
                }
                Inst::RepeatAnyGreedy { min, max, .. } => {
                    self.emit_repeat_loop(idx, min, max, |this, _step, done| {
                        this.branch_if_line_term(Gpr::Rax, done);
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
                        self.asm.jmp(self.inst_labels[target.0 as usize]);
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
                    self.asm.mov_rm(Gpr::R11, Mem::disp(STATE, off::MARKS_PTR));
                    self.asm.cmp_rm(POS, Mem::disp(Gpr::R11, disp));
                    self.asm.jcc(Cond::E, self.lbl_bt);
                }
                Inst::Match => {
                    if self.inline_scan {
                        let single_exit = self.asm.new_label();
                        let non_empty = self.asm.new_label();
                        self.asm.mov_rm(Gpr::Rcx, Mem::disp(STATE, off::BATCH_CAP));
                        self.asm.test_rr(Gpr::Rcx, Gpr::Rcx);
                        self.asm.jcc(Cond::E, single_exit);

                        // Batched mode: append `(match_start, POS)` to `batch_ptr[batch_len * 2..]`
                        // and keep scanning inside native code until `batch_cap` matches or EOF.
                        self.asm.mov_rm(Gpr::Rdx, Mem::disp(STATE, off::BATCH_LEN));
                        self.asm.mov_rm(Gpr::R9, Mem::disp(STATE, off::BATCH_PTR));
                        self.asm.mov_rm(Gpr::R8, Mem::disp(STATE, off::MATCH_START));
                        self.asm.mov_rr(Gpr::Rax, Gpr::Rdx);
                        self.asm.shl_imm(Gpr::Rax, 4);
                        self.asm.add_rr(Gpr::R9, Gpr::Rax);
                        self.asm.mov_mr(Mem::disp(Gpr::R9, 0), Gpr::R8);
                        self.asm.mov_mr(Mem::disp(Gpr::R9, 8), POS);
                        self.asm.add_ri(Gpr::Rdx, 1);
                        self.asm.mov_mr(Mem::disp(STATE, off::BATCH_LEN), Gpr::Rdx);
                        self.asm.cmp_rr(Gpr::Rdx, Gpr::Rcx);
                        self.asm.jcc(Cond::Ae, single_exit);

                        self.asm.cmp_rr(POS, Gpr::R8);
                        self.asm.jcc(Cond::Ne, non_empty);
                        self.asm.add_ri(POS, 1);
                        self.asm.bind(non_empty)?;
                        self.asm.cmp_rr(POS, LEN);
                        let stop_cond = match self.prog.prefilter {
                            Prefilter::AsciiStartBitmap(_)
                            | Prefilter::InnerByteAfterClass { .. } => Cond::Ae,
                            _ => Cond::A,
                        };
                        self.asm.jcc(stop_cond, self.lbl_real_no_match);
                        self.asm.xor32_rr(BT_SP, BT_SP);
                        self.asm.jmp(self.lbl_scan_entry);

                        self.asm.bind(single_exit)?;
                    }
                    self.asm.mov_mr(Mem::disp(STATE, off::MATCH_END), POS);
                    self.asm.mov32_ri(Gpr::Rax, JitStatus::Matched as u32);
                    self.asm.jmp(self.lbl_exit);
                }
                Inst::Backref { .. } | Inst::Lookaround { .. } => self.asm.jmp(self.lbl_overflow),
            }
            Ok(())
        }

        fn consume_step(&mut self) {
            self.asm.sub_ri(STEPS, 1);
            self.asm.jcc(Cond::B, self.lbl_step_limit);
        }

        fn bt_reserve(&mut self, slots: i32) {
            self.asm.lea(Gpr::Rax, Mem::disp(BT_SP, slots));
            self.asm.cmp_rm(Gpr::Rax, Mem::disp(STATE, off::BT_CAP));
            self.asm.jcc(Cond::A, self.lbl_overflow);
        }

        fn bt_push3(&mut self, w0: Gpr, w1: Gpr, tag: u32) {
            debug_assert!(w0 != Gpr::Rax && w1 != Gpr::Rax);
            self.bt_reserve(3);
            self.asm.mov_mr(bt_mem(0), w0);
            self.asm.mov_mr(bt_mem(8), w1);
            self.asm.mov32_ri(Gpr::Rax, tag);
            self.asm.mov_mr(bt_mem(16), Gpr::Rax);
            self.asm.add_ri(BT_SP, 3);
        }

        fn load_unit(&mut self, dst: Gpr, disp: i32) {
            let mem = Mem::indexed(INPUT, POS, self.width.scale(), disp);
            match self.width {
                ElemWidth::Latin1 => self.asm.movzx_rm8(dst, mem),
                ElemWidth::Utf16 => self.asm.movzx_rm16(dst, mem),
            }
        }

        fn test_char(&mut self, ch: Gpr, target: u32, ignore_case: bool, on_fail: Label) {
            if ignore_case && matches!(target, 0x41..=0x5A | 0x61..=0x7A) {
                self.asm.or32_ri(ch, 0x20);
                self.asm.cmp32_ri(ch, (target | 0x20).cast_signed());
            } else {
                self.asm.cmp32_ri(ch, target.cast_signed());
            }
            self.asm.jcc(Cond::Ne, on_fail);
        }

        fn emit_match_char(&mut self, target: u32, ignore_case: bool) {
            if target > self.width.max_unit() {
                self.asm.jmp(self.lbl_bt);
                return;
            }
            self.asm.cmp_rr(POS, LEN);
            self.asm.jcc(Cond::Ae, self.lbl_bt);
            self.load_unit(Gpr::Rax, 0);
            self.test_char(Gpr::Rax, target, ignore_case, self.lbl_bt);
            self.asm.add_ri(POS, 1);
        }

        fn emit_match_literal(&mut self, offset: u32, len: u32, ignore_case: bool) {
            if len == 0 {
                return;
            }
            let slice = &self.prog.literals[offset as usize..(offset + len) as usize];
            if slice.iter().any(|&cp| cp > self.width.max_unit()) {
                self.asm.jmp(self.lbl_bt);
                return;
            }
            self.asm.mov_rr(Gpr::Rax, LEN);
            self.asm.sub_rr(Gpr::Rax, POS);
            self.asm.cmp_ri(Gpr::Rax, len.cast_signed());
            self.asm.jcc(Cond::B, self.lbl_bt);
            let stride = self.width.bytes();
            for (i, &cp) in slice.iter().enumerate() {
                self.load_unit(Gpr::Rax, i32::try_from(i).unwrap_or(0) * stride);
                self.test_char(Gpr::Rax, cp, ignore_case, self.lbl_bt);
            }
            self.asm.add_ri(POS, len.cast_signed());
        }

        fn branch_if_line_term(&mut self, ch: Gpr, on_lt: Label) {
            self.asm.cmp32_ri(ch, 0x0A);
            self.asm.jcc(Cond::E, on_lt);
            self.asm.cmp32_ri(ch, 0x0D);
            self.asm.jcc(Cond::E, on_lt);
            match self.width {
                ElemWidth::Latin1 => {}
                ElemWidth::Utf16 => {
                    self.asm.mov32_rr(Gpr::Rdx, ch);
                    self.asm.and32_ri(Gpr::Rdx, !1);
                    self.asm.cmp32_ri(Gpr::Rdx, 0x2028);
                    self.asm.jcc(Cond::E, on_lt);
                }
            }
        }

        fn emit_match_any(&mut self, dot_all: bool) {
            self.asm.cmp_rr(POS, LEN);
            self.asm.jcc(Cond::Ae, self.lbl_bt);
            if !dot_all {
                self.load_unit(Gpr::Rax, 0);
                self.branch_if_line_term(Gpr::Rax, self.lbl_bt);
            }
            self.asm.add_ri(POS, 1);
        }

        fn emit_match_class(&mut self, class_idx: usize) -> Result<(), AsmError> {
            self.asm.cmp_rr(POS, LEN);
            self.asm.jcc(Cond::Ae, self.lbl_bt);
            self.load_unit(Gpr::Rax, 0);
            let ok = self.asm.new_label();
            self.test_class(&self.prog.classes[class_idx], Gpr::Rax, ok, self.lbl_bt)?;
            self.asm.bind(ok)?;
            self.asm.add_ri(POS, 1);
            Ok(())
        }

        fn test_ascii_bitmap(&mut self, ch: Gpr, bits: [u64; 2], on_hit: Label, on_miss: Label) {
            if bits == [0, 0] {
                self.asm.jmp(on_miss);
                return;
            }
            if bits == [u64::MAX, u64::MAX] {
                self.asm.jmp(on_hit);
                return;
            }
            if bits[1] == 0 {
                self.asm.cmp32_ri(ch, 64);
                self.asm.jcc(Cond::Ae, on_miss);
                self.asm.mov_ri64(Gpr::Rdx, bits[0]);
            } else if bits[0] == 0 {
                self.asm.cmp32_ri(ch, 64);
                self.asm.jcc(Cond::B, on_miss);
                self.asm.mov_ri64(Gpr::Rdx, bits[1]);
            } else {
                self.asm.mov_ri64(Gpr::Rdx, bits[0]);
                self.asm.mov_ri64(Gpr::R10, bits[1]);
                self.asm.cmp32_ri(ch, 64);
                self.asm.cmovcc_rr(Cond::Ae, Gpr::Rdx, Gpr::R10);
            }
            self.asm.mov32_rr(Gpr::Rcx, ch);
            self.asm.shr_cl(Gpr::Rdx);
            self.asm.test32_ri(Gpr::Rdx, 1);
            self.asm.jcc(Cond::E, on_miss);
            self.asm.jmp(on_hit);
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
                    self.asm.cmp32_ri(ch, lo.cast_signed());
                    self.asm.jcc(Cond::E, hit);
                } else {
                    self.asm.mov32_rr(Gpr::Rdx, ch);
                    self.asm.sub32_ri(Gpr::Rdx, lo.cast_signed());
                    self.asm.cmp32_ri(Gpr::Rdx, (hi - lo).cast_signed());
                    self.asm.jcc(Cond::Be, hit);
                }
                self.asm.jmp(miss);
                return Ok(());
            }
            let non_ascii = if ranges.is_empty() {
                miss
            } else {
                self.asm.new_label()
            };
            self.asm.cmp32_ri(ch, 128);
            self.asm.jcc(Cond::Ae, non_ascii);
            self.test_ascii_bitmap(ch, cc.ascii_bits(), hit, miss);
            if ranges.is_empty() {
                return Ok(());
            }
            self.asm.bind(non_ascii)?;
            if ranges == [(128, self.width.max_unit())] {
                self.asm.jmp(hit);
                return Ok(());
            }
            for (lo, hi) in ranges {
                if lo == hi {
                    self.asm.cmp32_ri(ch, lo.cast_signed());
                    self.asm.jcc(Cond::E, hit);
                } else {
                    self.asm.mov32_rr(Gpr::Rdx, ch);
                    self.asm.sub32_ri(Gpr::Rdx, lo.cast_signed());
                    self.asm.cmp32_ri(Gpr::Rdx, (hi - lo).cast_signed());
                    self.asm.jcc(Cond::Be, hit);
                }
            }
            self.asm.jmp(miss);
            Ok(())
        }

        fn emit_repeat_bounds(&mut self, min: u32, max: Option<u32>) {
            if min > 0 {
                self.asm.mov_rr(Gpr::Rax, LEN);
                self.asm.sub_rr(Gpr::Rax, POS);
                self.asm.mov32_ri(Gpr::Rdx, min);
                self.asm.cmp_rr(Gpr::Rax, Gpr::Rdx);
                self.asm.jcc(Cond::B, self.lbl_bt);
                self.asm
                    .lea(Gpr::R8, Mem::indexed(POS, Gpr::Rdx, Scale::X1, 0));
            } else {
                self.asm.mov_rr(Gpr::R8, POS);
            }
            if let Some(hi) = max {
                self.asm.mov_rr(Gpr::Rax, LEN);
                self.asm.sub_rr(Gpr::Rax, POS);
                self.asm.mov32_ri(Gpr::Rdx, hi);
                self.asm.cmp_rr(Gpr::Rax, Gpr::Rdx);
                self.asm.cmovcc_rr(Cond::A, Gpr::Rax, Gpr::Rdx);
                self.asm
                    .lea(Gpr::R9, Mem::indexed(POS, Gpr::Rax, Scale::X1, 0));
            } else {
                self.asm.mov_rr(Gpr::R9, LEN);
            }
        }

        fn emit_repeat_tail(&mut self, idx: usize) -> Result<(), AsmError> {
            self.asm.cmp_rr(POS, Gpr::R8);
            self.asm.jcc(Cond::B, self.lbl_bt);
            if let Ok(next_pc) = u32::try_from(idx + 1)
                && is_tail_match(self.prog, Pc(next_pc))
            {
                return Ok(());
            }
            let after = self.asm.new_label();
            self.asm.jcc(Cond::E, after);
            let target_id = self.bt_id_by_pc[idx + 1].map_or(0, |id| id.0);
            self.bt_reserve(4);
            self.asm.mov32_ri(Gpr::Rax, target_id);
            self.asm.mov_mr(bt_mem(0), Gpr::Rax);
            self.asm.mov_mr(bt_mem(8), Gpr::R8);
            self.asm.mov_mr(bt_mem(16), POS);
            self.asm.mov32_ri(Gpr::Rax, TAG_RANGE);
            self.asm.mov_mr(bt_mem(24), Gpr::Rax);
            self.asm.add_ri(BT_SP, 4);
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
            self.asm.cmp_rr(POS, Gpr::R9);
            self.asm.jcc(Cond::Ae, done);
            self.load_unit(Gpr::Rax, 0);
            body(self, step, done)?;
            self.asm.bind(step)?;
            self.asm.add_ri(POS, 1);
            self.asm.jmp(head);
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
                    self.asm.jmp(self.lbl_bt);
                }
                return Ok(());
            }
            self.emit_repeat_loop(idx, min, max, |this, _step, done| {
                this.test_char(Gpr::Rax, target, ignore_case, done);
                Ok(())
            })
        }

        fn emit_anchor(&mut self, is_start: bool, multiline: bool) -> Result<(), AsmError> {
            let ok = self.asm.new_label();
            let boundary_target = if multiline { ok } else { self.lbl_bt };
            let cond = if multiline { Cond::E } else { Cond::Ne };
            if is_start {
                self.asm.test_rr(POS, POS);
            } else {
                self.asm.cmp_rr(POS, LEN);
            }
            self.asm.jcc(cond, boundary_target);
            if !multiline {
                return self.asm.bind(ok);
            }
            let disp = if is_start { -self.width.bytes() } else { 0 };
            self.load_unit(Gpr::Rax, disp);
            self.branch_if_line_term(Gpr::Rax, ok);
            self.asm.jmp(self.lbl_bt);
            self.asm.bind(ok)
        }

        fn emit_word_boundary(&mut self, negated: bool) -> Result<(), AsmError> {
            let (check_right, compare) = (self.asm.new_label(), self.asm.new_label());
            self.asm.xor32_rr(Gpr::R8, Gpr::R8);
            self.asm.test_rr(POS, POS);
            self.asm.jcc(Cond::E, check_right);
            self.load_unit(Gpr::Rax, -self.width.bytes());
            self.set_if_word(Gpr::Rax, Gpr::R8, check_right)?;

            self.asm.bind(check_right)?;
            self.asm.xor32_rr(Gpr::R9, Gpr::R9);
            self.asm.cmp_rr(POS, LEN);
            self.asm.jcc(Cond::Ae, compare);
            self.load_unit(Gpr::Rax, 0);
            self.set_if_word(Gpr::Rax, Gpr::R9, compare)?;

            self.asm.bind(compare)?;
            self.asm.cmp32_rr(Gpr::R8, Gpr::R9);
            self.asm
                .jcc(if negated { Cond::Ne } else { Cond::E }, self.lbl_bt);
            Ok(())
        }

        fn set_if_word(&mut self, ch: Gpr, dst: Gpr, done: Label) -> Result<(), AsmError> {
            let hit = self.asm.new_label();
            self.asm.cmp32_ri(ch, 128);
            self.asm.jcc(Cond::Ae, done);
            self.test_ascii_bitmap(ch, WORD_BITS, hit, done);
            self.asm.bind(hit)?;
            self.asm.mov32_ri(dst, 1);
            Ok(())
        }

        fn emit_split(&mut self, idx: usize, first: Pc, second: Pc) {
            self.consume_step();
            let target_id = self.bt_id_by_pc[second.0 as usize].map_or(0, |id| id.0);
            self.asm.mov32_ri(Gpr::Rcx, target_id);
            self.bt_push3(Gpr::Rcx, POS, TAG_CHOICE);
            if first.0 as usize != idx + 1 {
                self.asm.jmp(self.inst_labels[first.0 as usize]);
            }
        }

        fn emit_save_slot(&mut self, ptr_off: i32, slot: usize, tag: u32) -> Result<(), AsmError> {
            let done = self.asm.new_label();
            let disp = i32::try_from(slot * 8).unwrap_or(0);
            self.asm.mov_rm(Gpr::R11, Mem::disp(STATE, ptr_off));
            self.asm.mov_rm(Gpr::Rdx, Mem::disp(Gpr::R11, disp));
            self.asm.cmp_rr(Gpr::Rdx, POS);
            self.asm.jcc(Cond::E, done);
            self.asm
                .mov32_ri(Gpr::Rcx, u32::try_from(slot).unwrap_or(0));
            self.bt_push3(Gpr::Rcx, Gpr::Rdx, tag);
            self.asm.mov_mr(Mem::disp(Gpr::R11, disp), POS);
            self.asm.bind(done)
        }

        fn emit_clear_captures(
            &mut self,
            start_slot: usize,
            end_slot: usize,
        ) -> Result<(), AsmError> {
            let (head, next, done) = (
                self.asm.new_label(),
                self.asm.new_label(),
                self.asm.new_label(),
            );
            self.asm
                .mov32_ri(Gpr::R8, u32::try_from(start_slot).unwrap_or(0));
            self.asm
                .mov32_ri(Gpr::R9, u32::try_from(end_slot).unwrap_or(0));
            self.asm
                .mov_rm(Gpr::R11, Mem::disp(STATE, off::CAPTURES_PTR));
            self.asm.bind(head)?;
            self.asm.cmp_rr(Gpr::R8, Gpr::R9);
            self.asm.jcc(Cond::Ae, done);
            self.asm
                .mov_rm(Gpr::Rdx, Mem::indexed(Gpr::R11, Gpr::R8, Scale::X8, 0));
            self.asm.cmp_ri(Gpr::Rdx, -1);
            self.asm.jcc(Cond::E, next);
            self.bt_push3(Gpr::R8, Gpr::Rdx, TAG_UNDO_CAP);
            self.asm.mov_ri32(Gpr::Rax, -1);
            self.asm
                .mov_mr(Mem::indexed(Gpr::R11, Gpr::R8, Scale::X8, 0), Gpr::Rax);
            self.asm.bind(next)?;
            self.asm.add_ri(Gpr::R8, 1);
            self.asm.jmp(head);
            self.asm.bind(done)
        }

        fn emit_pop_undo(&mut self, ptr_off: i32) {
            self.asm.sub_ri(BT_SP, 3);
            self.asm.mov_rm(Gpr::Rax, bt_mem(0));
            self.asm.mov_rm(Gpr::Rdx, bt_mem(8));
            self.asm.mov_rm(Gpr::Rcx, Mem::disp(STATE, ptr_off));
            self.asm
                .mov_mr(Mem::indexed(Gpr::Rcx, Gpr::Rax, Scale::X8, 0), Gpr::Rdx);
            self.asm.jmp(self.lbl_bt);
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
            self.asm.test_rr(BT_SP, BT_SP);
            self.asm.jcc(Cond::E, self.lbl_no_match);
            self.asm.mov_rm(Gpr::Rax, bt_mem(-8));
            self.asm.cmp32_ri(Gpr::Rax, TAG_CHOICE.cast_signed());
            self.asm.jcc(Cond::E, bt_choice);
            self.asm.cmp32_ri(Gpr::Rax, TAG_RANGE.cast_signed());
            self.asm.jcc(Cond::E, bt_range);
            self.asm.cmp32_ri(Gpr::Rax, TAG_UNDO_CAP.cast_signed());
            self.asm.jcc(Cond::E, bt_undo_cap);
            self.emit_pop_undo(off::MARKS_PTR);

            self.asm.bind(bt_undo_cap)?;
            self.emit_pop_undo(off::CAPTURES_PTR);

            self.asm.bind(bt_choice)?;
            self.consume_step();
            self.asm.sub_ri(BT_SP, 3);
            self.asm.mov_rm(Gpr::Rax, bt_mem(0));
            self.asm.mov_rm(POS, bt_mem(8));
            self.asm.jmp(bt_dispatch);

            self.asm.bind(bt_range)?;
            self.consume_step();
            self.asm.mov_rm(Gpr::Rax, bt_mem(-32));
            self.asm.mov_rm(Gpr::Rcx, bt_mem(-24));
            self.asm.mov_rm(POS, bt_mem(-16));
            self.asm.sub_ri(POS, 1);
            self.asm.cmp_rr(POS, Gpr::Rcx);
            self.asm.jcc(Cond::A, bt_keep);
            self.asm.sub_ri(BT_SP, 4);
            self.asm.jmp(bt_dispatch);

            self.asm.bind(bt_keep)?;
            self.asm.mov_mr(bt_mem(-16), POS);
            self.asm.bind(bt_dispatch)?;
            let targets = self.bt_targets.clone();
            self.emit_dispatch(&targets)
        }

        fn emit_dispatch(&mut self, targets: &[(BtId, Pc)]) -> Result<(), AsmError> {
            match targets {
                [] => self.asm.jmp(self.lbl_no_match),
                [(_, pc)] => self.asm.jmp(self.inst_labels[pc.0 as usize]),
                [(id0, pc0), (_, pc1)] => {
                    self.asm.cmp32_ri(Gpr::Rax, id0.0.cast_signed());
                    self.asm.jcc(Cond::E, self.inst_labels[pc0.0 as usize]);
                    self.asm.jmp(self.inst_labels[pc1.0 as usize]);
                }
                _ => {
                    let mid = targets.len() / 2;
                    let (mid_id, mid_pc) = targets[mid];
                    let right = self.asm.new_label();
                    self.asm.cmp32_ri(Gpr::Rax, mid_id.0.cast_signed());
                    self.asm.jcc(Cond::E, self.inst_labels[mid_pc.0 as usize]);
                    self.asm.jcc(Cond::A, right);
                    self.emit_dispatch(&targets[..mid])?;
                    self.asm.bind(right)?;
                    self.emit_dispatch(&targets[mid + 1..])?;
                }
            }
            Ok(())
        }
    }
}

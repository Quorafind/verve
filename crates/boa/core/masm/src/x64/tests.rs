use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::{AsmError, Assembler};

use super::{Cond, Gpr, Mem, Scale, X64, Xmm};

fn encode(build: impl FnOnce(&mut Assembler<X64>)) -> Vec<u8> {
    let mut asm = Assembler::<X64>::new();
    build(&mut asm);
    asm.finish().unwrap()
}

// ============================================================================
// 1. Exact byte-vector tests
// ============================================================================

#[test]
fn bytes_mov_and_ext() {
    assert_eq!(encode(|a| a.mov_rr(Gpr::Rax, Gpr::Rcx)), [0x48, 0x89, 0xC8]);
    assert_eq!(encode(|a| a.mov_rr(Gpr::R8, Gpr::R15)), [0x4D, 0x89, 0xF8]);
    assert_eq!(
        encode(|a| a.mov_rm(Gpr::Rax, Mem::base(Gpr::Rcx))),
        [0x48, 0x8B, 0x01]
    );
    assert_eq!(
        encode(|a| a.mov_mr(Mem::base(Gpr::Rcx), Gpr::Rax)),
        [0x48, 0x89, 0x01]
    );
    assert_eq!(
        encode(|a| a.mov_ri64(Gpr::Rax, 0x0123_4567_89AB_CDEF)),
        [0x48, 0xB8, 0xEF, 0xCD, 0xAB, 0x89, 0x67, 0x45, 0x23, 0x01]
    );
    assert_eq!(
        encode(|a| a.mov_ri64(Gpr::R15, u64::MAX)),
        [0x49, 0xBF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]
    );
    assert_eq!(
        encode(|a| a.mov_ri32(Gpr::Rax, -1)),
        [0x48, 0xC7, 0xC0, 0xFF, 0xFF, 0xFF, 0xFF]
    );
    assert_eq!(
        encode(|a| a.mov_ri32(Gpr::R12, i32::MIN)),
        [0x49, 0xC7, 0xC4, 0x00, 0x00, 0x00, 0x80]
    );
    assert_eq!(encode(|a| a.mov32_rr(Gpr::Rax, Gpr::Rcx)), [0x89, 0xC8]);
    assert_eq!(encode(|a| a.mov32_rr(Gpr::R8, Gpr::R9)), [0x45, 0x89, 0xC8]);
    assert_eq!(
        encode(|a| a.mov32_rm(Gpr::Rax, Mem::disp(Gpr::Rbp, 8))),
        [0x8B, 0x45, 0x08]
    );
    assert_eq!(
        encode(|a| a.mov32_mr(Mem::disp(Gpr::Rbp, 8), Gpr::Rax)),
        [0x89, 0x45, 0x08]
    );
    assert_eq!(
        encode(|a| a.mov32_ri(Gpr::Rax, 0)),
        [0xB8, 0x00, 0x00, 0x00, 0x00]
    );
    assert_eq!(
        encode(|a| a.mov32_ri(Gpr::R12, 0xDEAD_BEEF)),
        [0x41, 0xBC, 0xEF, 0xBE, 0xAD, 0xDE]
    );
    // Low-byte stores: Rcx needs no REX; Rsp/Rbp/Rsi/Rdi require bare REX 0x40.
    assert_eq!(
        encode(|a| a.mov8_mr(Mem::base(Gpr::Rax), Gpr::Rcx)),
        [0x88, 0x08]
    );
    assert_eq!(
        encode(|a| a.mov8_mr(Mem::base(Gpr::Rax), Gpr::Rsi)),
        [0x40, 0x88, 0x30]
    );
    assert_eq!(
        encode(|a| a.mov8_mr(Mem::base(Gpr::R8), Gpr::Rsp)),
        [0x41, 0x88, 0x20]
    );
}

#[test]
fn bytes_ext_lea_stack() {
    assert_eq!(
        encode(|a| a.movzx_rm8(Gpr::Rax, Mem::base(Gpr::Rcx))),
        [0x0F, 0xB6, 0x01]
    );
    assert_eq!(
        encode(|a| a.movzx_rm8(Gpr::R8, Mem::base(Gpr::Rcx))),
        [0x44, 0x0F, 0xB6, 0x01]
    );
    assert_eq!(
        encode(|a| a.movzx_rm16(Gpr::Rax, Mem::base(Gpr::Rcx))),
        [0x0F, 0xB7, 0x01]
    );
    assert_eq!(
        encode(|a| a.movsxd_rm(Gpr::Rax, Mem::base(Gpr::Rcx))),
        [0x48, 0x63, 0x01]
    );
    assert_eq!(
        encode(|a| a.lea(Gpr::Rax, Mem::indexed(Gpr::Rbx, Gpr::Rcx, Scale::X8, 16))),
        [0x48, 0x8D, 0x44, 0xCB, 0x10]
    );
    assert_eq!(encode(|a| a.push_r(Gpr::Rbp)), [0x55]);
    assert_eq!(encode(|a| a.push_r(Gpr::R12)), [0x41, 0x54]);
    assert_eq!(encode(|a| a.pop_r(Gpr::Rbp)), [0x5D]);
    assert_eq!(encode(|a| a.pop_r(Gpr::R15)), [0x41, 0x5F]);
}

#[test]
fn bytes_addressing_modes() {
    // Rsp / R12 base requires SIB 0x24.
    assert_eq!(
        encode(|a| a.mov_rm(Gpr::Rax, Mem::base(Gpr::Rsp))),
        [0x48, 0x8B, 0x04, 0x24]
    );
    assert_eq!(
        encode(|a| a.mov_rm(Gpr::Rax, Mem::base(Gpr::R12))),
        [0x49, 0x8B, 0x04, 0x24]
    );
    // Rbp / R13 with disp == 0 requires mod=01 + disp8=0.
    assert_eq!(
        encode(|a| a.mov_rm(Gpr::Rax, Mem::base(Gpr::Rbp))),
        [0x48, 0x8B, 0x45, 0x00]
    );
    assert_eq!(
        encode(|a| a.mov_rm(Gpr::Rax, Mem::base(Gpr::R13))),
        [0x49, 0x8B, 0x45, 0x00]
    );
    // disp8 boundary: -128 and 127 use mod=01; -129 and 128 use mod=10.
    assert_eq!(
        encode(|a| a.mov_rm(Gpr::Rax, Mem::disp(Gpr::Rcx, 127))),
        [0x48, 0x8B, 0x41, 0x7F]
    );
    assert_eq!(
        encode(|a| a.mov_rm(Gpr::Rax, Mem::disp(Gpr::Rcx, -128))),
        [0x48, 0x8B, 0x41, 0x80]
    );
    assert_eq!(
        encode(|a| a.mov_rm(Gpr::Rax, Mem::disp(Gpr::Rcx, 128))),
        [0x48, 0x8B, 0x81, 0x80, 0x00, 0x00, 0x00]
    );
    assert_eq!(
        encode(|a| a.mov_rm(Gpr::Rax, Mem::disp(Gpr::Rcx, -129))),
        [0x48, 0x8B, 0x81, 0x7F, 0xFF, 0xFF, 0xFF]
    );
    assert_eq!(
        encode(|a| a.mov_rm(Gpr::Rax, Mem::disp(Gpr::Rsp, i32::MAX))),
        [0x48, 0x8B, 0x84, 0x24, 0xFF, 0xFF, 0xFF, 0x7F]
    );
    // Indexed with R12 as index + Rbp base disp=0 (mod=01 + disp8=0 + REX.X).
    assert_eq!(
        encode(|a| a.mov_rm(Gpr::Rax, Mem::indexed(Gpr::Rbp, Gpr::R12, Scale::X8, 0))),
        [0x4A, 0x8B, 0x44, 0xE5, 0x00]
    );
    // Indexed with R13 base + R8 index * 2 - 16.
    assert_eq!(
        encode(|a| a.mov_rm(Gpr::Rax, Mem::indexed(Gpr::R13, Gpr::R8, Scale::X2, -16))),
        [0x4B, 0x8B, 0x44, 0x45, 0xF0]
    );
    // Scale X1 and X4 checks.
    assert_eq!(
        encode(|a| a.mov_rm(Gpr::Rax, Mem::indexed(Gpr::Rsp, Gpr::Rdx, Scale::X1, 0))),
        [0x48, 0x8B, 0x04, 0x14]
    );
    assert_eq!(
        encode(|a| a.mov_rm(Gpr::Rax, Mem::indexed(Gpr::Rax, Gpr::Rcx, Scale::X4, 0))),
        [0x48, 0x8B, 0x04, 0x88]
    );
}

#[test]
#[should_panic(expected = "RSP cannot be encoded")]
fn mem_indexed_rejects_rsp() {
    let _ = Mem::indexed(Gpr::Rax, Gpr::Rsp, Scale::X1, 0);
}

#[test]
fn bytes_alu_64_and_32() {
    assert_eq!(encode(|a| a.add_rr(Gpr::Rax, Gpr::Rcx)), [0x48, 0x01, 0xC8]);
    assert_eq!(encode(|a| a.add_ri(Gpr::Rax, -1)), [0x48, 0x83, 0xC0, 0xFF]);
    assert_eq!(
        encode(|a| a.add_ri(Gpr::Rax, -128)),
        [0x48, 0x83, 0xC0, 0x80]
    );
    assert_eq!(
        encode(|a| a.add_ri(Gpr::Rax, -129)),
        [0x48, 0x81, 0xC0, 0x7F, 0xFF, 0xFF, 0xFF]
    );
    assert_eq!(
        encode(|a| a.add_ri(Gpr::Rax, i32::MIN)),
        [0x48, 0x81, 0xC0, 0x00, 0x00, 0x00, 0x80]
    );
    assert_eq!(encode(|a| a.sub_rr(Gpr::R8, Gpr::R9)), [0x4D, 0x29, 0xC8]);
    assert_eq!(
        encode(|a| a.and_ri(Gpr::Rsi, 127)),
        [0x48, 0x83, 0xE6, 0x7F]
    );
    assert_eq!(encode(|a| a.cmp_ri(Gpr::Rdi, 0)), [0x48, 0x83, 0xFF, 0x00]);
    assert_eq!(encode(|a| a.add32_rr(Gpr::Rax, Gpr::Rcx)), [0x01, 0xC8]);
    assert_eq!(encode(|a| a.sub32_ri(Gpr::Rax, 127)), [0x83, 0xE8, 0x7F]);
    assert_eq!(
        encode(|a| a.or32_ri(Gpr::R8, 128)),
        [0x41, 0x81, 0xC8, 0x80, 0x00, 0x00, 0x00]
    );
    assert_eq!(
        encode(|a| a.cmp32_rr(Gpr::R14, Gpr::R15)),
        [0x45, 0x39, 0xFE]
    );
}

#[test]
fn bytes_mul_shift_unary_div_cond() {
    assert_eq!(
        encode(|a| a.test_rr(Gpr::Rax, Gpr::Rcx)),
        [0x48, 0x85, 0xC8]
    );
    assert_eq!(
        encode(|a| a.test32_rr(Gpr::R8, Gpr::R9)),
        [0x45, 0x85, 0xC8]
    );
    assert_eq!(
        encode(|a| a.test32_ri(Gpr::Rcx, 0x8000_00FF)),
        [0xF7, 0xC1, 0xFF, 0x00, 0x00, 0x80]
    );
    assert_eq!(
        encode(|a| a.imul32_rr(Gpr::Rax, Gpr::Rcx)),
        [0x0F, 0xAF, 0xC1]
    );
    assert_eq!(encode(|a| a.neg32(Gpr::Rax)), [0xF7, 0xD8]);
    assert_eq!(encode(|a| a.not32(Gpr::Rax)), [0xF7, 0xD0]);
    assert_eq!(encode(|a| a.shr_imm(Gpr::Rax, 1)), [0x48, 0xD1, 0xE8]);
    assert_eq!(
        encode(|a| a.shl_imm(Gpr::Rax, 16)),
        [0x48, 0xC1, 0xE0, 0x10]
    );
    assert_eq!(encode(|a| a.shr_cl(Gpr::Rax)), [0x48, 0xD3, 0xE8]);
    assert_eq!(encode(|a| a.shl32_cl(Gpr::Rcx)), [0xD3, 0xE1]);
    assert_eq!(encode(|a| a.shr32_cl(Gpr::R15)), [0x41, 0xD3, 0xEF]);
    assert_eq!(encode(|a| a.sar32_cl(Gpr::Rdx)), [0xD3, 0xFA]);
    assert_eq!(encode(Assembler::cdq), [0x99]);
    assert_eq!(encode(|a| a.idiv32_r(Gpr::Rcx)), [0xF7, 0xF9]);
    assert_eq!(
        encode(|a| a.cmovcc_rr(Cond::E, Gpr::Rax, Gpr::Rcx)),
        [0x48, 0x0F, 0x44, 0xC1]
    );
    assert_eq!(
        encode(|a| a.cmovcc_rr(Cond::L, Gpr::R8, Gpr::R15)),
        [0x4D, 0x0F, 0x4C, 0xC7]
    );
}

#[test]
fn bytes_setcc_rex_and_cond_invert() {
    // Low 4 regs need no REX; Rsp/Rbp/Rsi/Rdi MUST emit bare REX 0x40; R8..R15 emit 0x41.
    assert_eq!(encode(|a| a.setcc_r(Cond::E, Gpr::Rax)), [0x0F, 0x94, 0xC0]);
    assert_eq!(
        encode(|a| a.setcc_r(Cond::E, Gpr::Rsp)),
        [0x40, 0x0F, 0x94, 0xC4]
    );
    assert_eq!(
        encode(|a| a.setcc_r(Cond::Ne, Gpr::Rbp)),
        [0x40, 0x0F, 0x95, 0xC5]
    );
    assert_eq!(
        encode(|a| a.setcc_r(Cond::L, Gpr::Rsi)),
        [0x40, 0x0F, 0x9C, 0xC6]
    );
    assert_eq!(
        encode(|a| a.setcc_r(Cond::G, Gpr::Rdi)),
        [0x40, 0x0F, 0x9F, 0xC7]
    );
    assert_eq!(
        encode(|a| a.setcc_r(Cond::Ge, Gpr::R8)),
        [0x41, 0x0F, 0x9D, 0xC0]
    );
    assert_eq!(
        encode(|a| a.setcc_r(Cond::Le, Gpr::R15)),
        [0x41, 0x0F, 0x9E, 0xC7]
    );

    let all_conds = [
        Cond::O,
        Cond::No,
        Cond::B,
        Cond::Ae,
        Cond::E,
        Cond::Ne,
        Cond::Be,
        Cond::A,
        Cond::S,
        Cond::Ns,
        Cond::P,
        Cond::Np,
        Cond::L,
        Cond::Ge,
        Cond::Le,
        Cond::G,
    ];
    for cond in all_conds {
        assert_eq!(cond.invert().code(), cond.code() ^ 1);
        assert_eq!(cond.invert().invert(), cond);
    }
}

#[test]
fn bytes_control_flow() {
    assert_eq!(encode(|a| a.jmp_r(Gpr::Rax)), [0xFF, 0xE0]);
    assert_eq!(encode(|a| a.jmp_r(Gpr::R11)), [0x41, 0xFF, 0xE3]);
    assert_eq!(encode(|a| a.call_r(Gpr::Rax)), [0xFF, 0xD0]);
    assert_eq!(encode(|a| a.call_r(Gpr::R10)), [0x41, 0xFF, 0xD2]);
    assert_eq!(encode(Assembler::<X64>::ret), [0xC3]);
}

#[test]
fn bytes_sse2() {
    assert_eq!(
        encode(|a| a.movq_gx(Gpr::R12, Xmm::Xmm9)),
        [0x66, 0x4D, 0x0F, 0x7E, 0xCC]
    );
    assert_eq!(
        encode(|a| a.movq_xg(Xmm::Xmm15, Gpr::R8)),
        [0x66, 0x4D, 0x0F, 0x6E, 0xF8]
    );
    assert_eq!(
        encode(|a| a.addsd(Xmm::Xmm0, Xmm::Xmm1)),
        [0xF2, 0x0F, 0x58, 0xC1]
    );
    assert_eq!(
        encode(|a| a.subsd(Xmm::Xmm0, Xmm::Xmm1)),
        [0xF2, 0x0F, 0x5C, 0xC1]
    );
    assert_eq!(
        encode(|a| a.mulsd(Xmm::Xmm0, Xmm::Xmm1)),
        [0xF2, 0x0F, 0x59, 0xC1]
    );
    assert_eq!(
        encode(|a| a.divsd(Xmm::Xmm0, Xmm::Xmm1)),
        [0xF2, 0x0F, 0x5E, 0xC1]
    );
    assert_eq!(
        encode(|a| a.ucomisd(Xmm::Xmm0, Xmm::Xmm1)),
        [0x66, 0x0F, 0x2E, 0xC1]
    );
    assert_eq!(
        encode(|a| a.cvtsi2sd_32(Xmm::Xmm0, Gpr::Rax)),
        [0xF2, 0x0F, 0x2A, 0xC0]
    );
}

// ============================================================================
// 2. Label allocation, backpatching, and error handling
// ============================================================================

#[test]
fn labels_forward_backward_multi_and_nested() {
    let mut asm = Assembler::<X64>::with_capacity(64);
    let outer = asm.new_label();
    let inner = asm.new_label();
    let exit = asm.new_label();

    // outer at offset 0
    asm.bind(outer).unwrap();
    // Forward jcc (0..6) -> exit at offset 23 => rel32 = 23 - 6 = 17
    asm.jcc(Cond::E, exit);
    // inner at offset 6
    asm.bind(inner).unwrap();
    // Forward jmp (6..11) -> exit at offset 23 => rel32 = 23 - 11 = 12
    asm.jmp(exit);
    // Backward jcc (11..17) -> inner at offset 6 => rel32 = 6 - 17 = -11
    asm.jcc(Cond::Ne, inner);
    // Backward jcc (17..23) -> outer at offset 0 => rel32 = 0 - 23 = -23
    asm.jcc(Cond::G, outer);
    // exit at offset 23
    asm.bind(exit).unwrap();
    asm.ret(); // 23..24

    assert_eq!(asm.offset(), 24);
    let code = asm.finish().unwrap();
    assert_eq!(code.len(), 24);
    assert_eq!(&code[0..6], &[0x0F, 0x84, 17, 0, 0, 0]);
    assert_eq!(&code[6..11], &[0xE9, 12, 0, 0, 0]);
    assert_eq!(&code[11..17], &[0x0F, 0x85, 0xF5, 0xFF, 0xFF, 0xFF]);
    assert_eq!(&code[17..23], &[0x0F, 0x8F, 0xE9, 0xFF, 0xFF, 0xFF]);
    assert_eq!(code[23], 0xC3);
}

#[test]
fn labels_errors_and_display() {
    let mut asm = Assembler::<X64>::new();
    let missing = asm.new_label();
    asm.jmp(missing);
    assert_eq!(asm.finish(), Err(AsmError::UnboundLabel(missing)));

    let mut asm = Assembler::<X64>::new();
    let unused = asm.new_label();
    asm.ret();
    assert_eq!(asm.finish(), Err(AsmError::UnboundLabel(unused)));

    let mut asm = Assembler::<X64>::new();
    let dup = asm.new_label();
    asm.bind(dup).unwrap();
    assert_eq!(asm.bind(dup), Err(AsmError::DuplicateBind(dup)));

    let mut other = Assembler::<X64>::new();
    let _ = other.new_label();
    let foreign = other.new_label();
    let mut fresh = Assembler::<X64>::new();
    assert_eq!(fresh.bind(foreign), Err(AsmError::UnboundLabel(foreign)));
    fresh.jmp(foreign);
    assert_eq!(fresh.finish(), Err(AsmError::UnboundLabel(foreign)));

    let e1 = AsmError::UnboundLabel(missing);
    let e2 = AsmError::DuplicateBind(dup);
    let e3 = AsmError::DispOutOfRange;
    assert!(!e1.to_string().is_empty());
    assert!(!e2.to_string().is_empty());
    assert!(!e3.to_string().is_empty());
    let _: &dyn std::error::Error = &e1;
}

// ============================================================================
// 3. Offline llvm-objdump cross-check
// ============================================================================

fn wrap_elf64_x86_64(code: &[u8]) -> Vec<u8> {
    let shstrtab = b"\0.text\0.shstrtab\0";
    let code_off: u64 = 64;
    let code_len = u64::try_from(code.len()).unwrap();
    let shstr_off = code_off + code_len;
    let shstr_len = u64::try_from(shstrtab.len()).unwrap();
    let sh_off = (shstr_off + shstr_len + 7) & !7;
    let pad = usize::try_from(sh_off - (shstr_off + shstr_len)).unwrap();

    let mut out = Vec::with_capacity(usize::try_from(sh_off).unwrap() + 192);
    out.extend_from_slice(&[0x7F, b'E', b'L', b'F', 2, 1, 1, 0]);
    out.extend_from_slice(&[0; 8]);
    out.extend_from_slice(&1_u16.to_le_bytes()); // ET_REL
    out.extend_from_slice(&62_u16.to_le_bytes()); // EM_X86_64
    out.extend_from_slice(&1_u32.to_le_bytes());
    out.extend_from_slice(&0_u64.to_le_bytes());
    out.extend_from_slice(&0_u64.to_le_bytes());
    out.extend_from_slice(&sh_off.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(&64_u16.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes());
    out.extend_from_slice(&64_u16.to_le_bytes());
    out.extend_from_slice(&3_u16.to_le_bytes());
    out.extend_from_slice(&2_u16.to_le_bytes());
    out.extend_from_slice(code);
    out.extend_from_slice(shstrtab);
    out.resize(out.len() + pad, 0);
    out.resize(out.len() + 64, 0);
    push_shdr(&mut out, 1, 1, 0x6, code_off, code_len, 16);
    push_shdr(&mut out, 7, 3, 0, shstr_off, shstr_len, 1);
    out
}

fn push_shdr(out: &mut Vec<u8>, name: u32, kind: u32, flags: u64, off: u64, size: u64, align: u64) {
    out.extend_from_slice(&name.to_le_bytes());
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&0_u64.to_le_bytes());
    out.extend_from_slice(&off.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes());
    out.extend_from_slice(&align.to_le_bytes());
    out.extend_from_slice(&0_u64.to_le_bytes());
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        drop(std::fs::remove_file(&self.0));
    }
}

fn disassemble_with_llvm_objdump(code: &[u8]) -> Option<Vec<String>> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("boa_masm_x64_{}_{id}.o", std::process::id()));
    let _guard = TempFileGuard(path.clone());

    std::fs::write(&path, wrap_elf64_x86_64(code)).unwrap();

    let output = match Command::new("llvm-objdump")
        .args(["-d", "--x86-asm-syntax=intel", "--no-show-raw-insn"])
        .arg(&path)
        .output()
    {
        Ok(out) => out,
        Err(err) if err.kind() == ErrorKind::NotFound => return None,
        Err(err) => panic!("failed to invoke llvm-objdump: {err}"),
    };

    assert!(
        output.status.success(),
        "llvm-objdump failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8(output.stdout).unwrap();
    Some(parse_objdump_lines(&stdout))
}

fn parse_objdump_lines(stdout: &str) -> Vec<String> {
    let mut in_text = false;
    let mut insns = Vec::new();
    for line in stdout.lines() {
        if line.contains("<.text>:") {
            in_text = true;
            continue;
        }
        if !in_text {
            continue;
        }
        let Some((addr, rest)) = line.split_once(':') else {
            continue;
        };
        if addr.trim().is_empty() || !addr.trim().bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        assert!(
            !rest.contains("<unknown>") && !rest.contains(".byte"),
            "invalid instruction in disassembly: {line}"
        );
        let text = rest.split('#').next().unwrap_or(rest);
        let text = text.split('<').next().unwrap_or(text);
        let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if !normalized.is_empty() {
            insns.push(normalized);
        }
    }
    insns
}

fn assert_objdump(code: &[u8], expected: &[&str]) {
    let Some(actual) = disassemble_with_llvm_objdump(code) else {
        return;
    };
    let expected_vec: Vec<String> = expected.iter().map(|s| (*s).to_owned()).collect();
    assert_eq!(actual, expected_vec);
}

#[test]
fn objdump_cross_check_mov_ext_alu_mul_shift_cond_and_sse2() {
    let code = encode(|a| {
        let target = a.new_label();
        a.mov_rr(Gpr::Rax, Gpr::Rcx);
        a.mov_rm(Gpr::R8, Mem::base(Gpr::Rsp));
        a.mov_mr(Mem::indexed(Gpr::R13, Gpr::R12, Scale::X8, 0), Gpr::R15);
        a.mov_ri64(Gpr::Rax, 0x0123_4567_89AB_CDEF);
        a.mov_ri32(Gpr::R11, -1);
        a.mov32_rr(Gpr::Rax, Gpr::R9);
        a.mov32_rm(Gpr::Rdx, Mem::disp(Gpr::Rbp, -16));
        a.mov32_mr(Mem::base(Gpr::R12), Gpr::Rsi);
        a.mov32_ri(Gpr::R14, 0xDEAD_BEEF);
        a.mov8_mr(Mem::base(Gpr::Rax), Gpr::Rsi);
        a.movzx_rm8(Gpr::Rax, Mem::base(Gpr::Rcx));
        a.movzx_rm16(Gpr::R8, Mem::base(Gpr::Rdx));
        a.movsxd_rm(Gpr::Rax, Mem::base(Gpr::Rcx));
        a.lea(Gpr::Rdi, Mem::indexed(Gpr::Rbx, Gpr::Rcx, Scale::X4, 16));
        a.push_r(Gpr::R12);
        a.pop_r(Gpr::R15);
        a.add_rr(Gpr::Rax, Gpr::Rbx);
        a.add_ri(Gpr::Rax, -1);
        a.sub_ri(Gpr::R8, 0x100);
        a.and_rr(Gpr::R10, Gpr::R11);
        a.or_rr(Gpr::Rax, Gpr::R10);
        a.xor_ri(Gpr::Rax, 1);
        a.cmp_rm(Gpr::Rax, Mem::base(Gpr::R13));
        a.add32_ri(Gpr::Rax, 127);
        a.sub32_rr(Gpr::R8, Gpr::R9);
        a.or32_ri(Gpr::Rcx, 3);
        a.xor32_rr(Gpr::Rax, Gpr::Rdx);
        a.cmp32_ri(Gpr::Rax, -128);
        a.test_rr(Gpr::Rax, Gpr::Rcx);
        a.test32_rr(Gpr::R8, Gpr::R9);
        a.test32_ri(Gpr::Rcx, 0x8000_00FF);
        a.imul32_rr(Gpr::Rdx, Gpr::Rsi);
        a.neg32(Gpr::R12);
        a.not32(Gpr::R13);
        a.shl_imm(Gpr::Rax, 16);
        a.shr_imm(Gpr::Rax, 1);
        a.shl32_cl(Gpr::Rcx);
        a.shr32_cl(Gpr::Rdx);
        a.sar32_cl(Gpr::R15);
        a.cdq();
        a.idiv32_r(Gpr::R10);
        a.cmovcc_rr(Cond::E, Gpr::Rax, Gpr::Rcx);
        a.setcc_r(Cond::E, Gpr::Rsp);
        a.jcc(Cond::E, target);
        a.jmp(target);
        a.bind(target).unwrap();
        a.jmp_r(Gpr::R11);
        a.call_r(Gpr::R10);
        a.movq_gx(Gpr::R12, Xmm::Xmm9);
        a.movq_xg(Xmm::Xmm15, Gpr::R8);
        a.addsd(Xmm::Xmm0, Xmm::Xmm1);
        a.subsd(Xmm::Xmm2, Xmm::Xmm10);
        a.mulsd(Xmm::Xmm9, Xmm::Xmm3);
        a.divsd(Xmm::Xmm14, Xmm::Xmm15);
        a.ucomisd(Xmm::Xmm0, Xmm::Xmm1);
        a.cvtsi2sd_32(Xmm::Xmm0, Gpr::Rax);
        a.ret();
    });
    let Some(actual) = disassemble_with_llvm_objdump(&code) else {
        return;
    };
    assert_eq!(actual.first().map(String::as_str), Some("mov rax, rcx"));
    assert_eq!(actual.last().map(String::as_str), Some("ret"));
    assert_eq!(actual.len(), 56);
}

#[test]
fn objdump_cross_check_all_conds() {
    let conds = [
        (Cond::O, "o"),
        (Cond::No, "no"),
        (Cond::B, "b"),
        (Cond::Ae, "ae"),
        (Cond::E, "e"),
        (Cond::Ne, "ne"),
        (Cond::Be, "be"),
        (Cond::A, "a"),
        (Cond::S, "s"),
        (Cond::Ns, "ns"),
        (Cond::P, "p"),
        (Cond::Np, "np"),
        (Cond::L, "l"),
        (Cond::Ge, "ge"),
        (Cond::Le, "le"),
        (Cond::G, "g"),
    ];
    let mut expected = Vec::new();
    let code = encode(|a| {
        let end = a.new_label();
        for (cond, name) in conds {
            a.setcc_r(cond, Gpr::Rax);
            expected.push(format!("set{name} al"));
            a.cmovcc_rr(cond, Gpr::Rax, Gpr::Rcx);
            expected.push(format!("cmov{name} rax, rcx"));
            a.jcc(cond, end);
            expected.push(format!("j{name} 0xd0"));
        }
        a.bind(end).unwrap();
        assert_eq!(a.offset(), 0xD0);
        a.ret();
        expected.push("ret".to_owned());
    });
    let expected_refs: Vec<&str> = expected.iter().map(String::as_str).collect();
    assert_objdump(&code, &expected_refs);
}

// ============================================================================
// 4. Native x86-64 execution tests (via ExecRegion)
// ============================================================================

#[cfg(target_arch = "x86_64")]
mod exec_tests {
    use std::rc::Rc;

    use crate::exec::{ExecRegion, LiveCode};

    use super::{Cond, Gpr, Mem, Scale, Xmm, encode};

    #[cfg(windows)]
    const ARG0: Gpr = Gpr::Rcx;
    #[cfg(windows)]
    const ARG1: Gpr = Gpr::Rdx;

    #[cfg(not(windows))]
    const ARG0: Gpr = Gpr::Rdi;
    #[cfg(not(windows))]
    const ARG1: Gpr = Gpr::Rsi;

    #[test]
    fn exec_iterative_fib() {
        let live = Rc::new(LiveCode::unlimited());
        let code = encode(|a| {
            let base_case = a.new_label();
            let loop_head = a.new_label();
            a.cmp_ri(ARG0, 1);
            a.jcc(Cond::Le, base_case);
            a.mov_ri32(Gpr::Rax, 0);
            a.mov_ri32(Gpr::R10, 1);
            a.sub_ri(ARG0, 1);
            a.bind(loop_head).unwrap();
            a.mov_rr(Gpr::R11, Gpr::Rax);
            a.add_rr(Gpr::R11, Gpr::R10);
            a.mov_rr(Gpr::Rax, Gpr::R10);
            a.mov_rr(Gpr::R10, Gpr::R11);
            a.sub_ri(ARG0, 1);
            a.jcc(Cond::G, loop_head);
            a.mov_rr(Gpr::Rax, Gpr::R10);
            a.ret();
            a.bind(base_case).unwrap();
            a.mov_rr(Gpr::Rax, ARG0);
            a.ret();
        });
        let exec = ExecRegion::new(&code, &live, None).unwrap();
        // SAFETY: `exec` contains valid RX x86-64 code matching `extern "C" fn(i64) -> i64`.
        let fib: extern "C" fn(i64) -> i64 = unsafe { core::mem::transmute(exec.as_ptr()) };

        assert_eq!(fib(0), 0);
        assert_eq!(fib(1), 1);
        assert_eq!(fib(10), 55);
        assert_eq!(fib(30), 832_040);
    }

    extern "C" fn rust_mul_add(a: i64, b: i64) -> i64 {
        a * 7 + b
    }

    #[test]
    fn exec_indirect_call_and_sse2_prefilter() {
        let live = Rc::new(LiveCode::unlimited());
        let cb: extern "C" fn(i64, i64) -> i64 = rust_mul_add;
        let cb_addr = u64::try_from(cb as usize).unwrap();

        let code = encode(|a| {
            a.sub_ri(Gpr::Rsp, 40);
            a.add_ri(ARG0, 1);
            a.add_ri(ARG1, 2);
            a.mov_ri64(Gpr::R10, cb_addr);
            a.call_r(Gpr::R10);
            a.add_ri(Gpr::Rax, 100);
            a.add_ri(Gpr::Rsp, 40);
            a.ret();
        });
        let exec = ExecRegion::new(&code, &live, None).unwrap();
        // SAFETY: `exec` contains valid RX x86-64 code matching `extern "C" fn(i64, i64) -> i64`.
        let func: extern "C" fn(i64, i64) -> i64 = unsafe { core::mem::transmute(exec.as_ptr()) };
        assert_eq!(func(3, 5), 135);
        assert_eq!(func(-10, 4), 43);

        // Execute a 16-byte SSE2 find-byte routine: `fn(ptr: *const u8) -> i64`.
        let code = encode(|a| {
            let not_found = a.new_label();
            a.mov_ri64(Gpr::R10, u64::from_ne_bytes([b'@'; 8]));
            a.movq_xg(Xmm::Xmm0, Gpr::R10);
            a.punpcklqdq(Xmm::Xmm0, Xmm::Xmm0);
            a.movdqu_rm(Xmm::Xmm1, Mem::base(ARG0));
            a.pcmpeqb(Xmm::Xmm1, Xmm::Xmm0);
            a.pmovmskb(Gpr::Rax, Xmm::Xmm1);
            a.test32_rr(Gpr::Rax, Gpr::Rax);
            a.jcc(Cond::E, not_found);
            a.bsf32_rr(Gpr::Rax, Gpr::Rax);
            a.ret();
            a.bind(not_found).unwrap();
            a.mov_ri64(Gpr::Rax, u64::MAX);
            a.ret();
        });
        let exec = ExecRegion::new(&code, &live, None).unwrap();
        // SAFETY: `exec` contains valid RX x86-64 code reading 16 bytes from `ptr`.
        let find_at: extern "C" fn(*const u8) -> i64 =
            unsafe { core::mem::transmute(exec.as_ptr()) };
        assert_eq!(find_at(b"0123456789abcdef".as_ptr()), -1);
        assert_eq!(find_at(b"@123456789abcdef".as_ptr()), 0);
        assert_eq!(find_at(b"0123456789a@cdef".as_ptr()), 11);
        assert_eq!(find_at(b"0123456789abcde@".as_ptr()), 15);
        assert_eq!(
            encode(|a| a.movdqu_rm(Xmm::Xmm1, Mem::indexed(Gpr::R12, Gpr::R8, Scale::X1, 0))),
            [0xF3, 0x43, 0x0F, 0x6F, 0x0C, 0x04]
        );
    }
}

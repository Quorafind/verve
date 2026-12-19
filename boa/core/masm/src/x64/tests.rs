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
fn bytes_ext_lea_stack_xchg() {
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
        encode(|a| a.movsx_rm8(Gpr::Rax, Mem::base(Gpr::Rcx))),
        [0x48, 0x0F, 0xBE, 0x01]
    );
    assert_eq!(
        encode(|a| a.movsx_rm16(Gpr::R15, Mem::base(Gpr::R13))),
        [0x4D, 0x0F, 0xBF, 0x7D, 0x00]
    );
    assert_eq!(
        encode(|a| a.movsxd_rr(Gpr::Rax, Gpr::Rcx)),
        [0x48, 0x63, 0xC1]
    );
    assert_eq!(
        encode(|a| a.movsxd_rr(Gpr::R14, Gpr::R9)),
        [0x4D, 0x63, 0xF1]
    );
    assert_eq!(
        encode(|a| a.lea(Gpr::Rax, Mem::indexed(Gpr::Rbx, Gpr::Rcx, Scale::X8, 16))),
        [0x48, 0x8D, 0x44, 0xCB, 0x10]
    );
    assert_eq!(encode(|a| a.push_r(Gpr::Rbp)), [0x55]);
    assert_eq!(encode(|a| a.push_r(Gpr::R12)), [0x41, 0x54]);
    assert_eq!(encode(|a| a.pop_r(Gpr::Rbp)), [0x5D]);
    assert_eq!(encode(|a| a.pop_r(Gpr::R15)), [0x41, 0x5F]);
    assert_eq!(
        encode(|a| a.xchg_rr(Gpr::Rax, Gpr::Rcx)),
        [0x48, 0x87, 0xC8]
    );
    assert_eq!(
        encode(|a| a.xchg_rr(Gpr::R10, Gpr::R11)),
        [0x4D, 0x87, 0xDA]
    );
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
    assert!(Mem::try_indexed(Gpr::Rax, Gpr::Rsp, Scale::X1, 0).is_none());
    assert!(Mem::try_indexed(Gpr::Rax, Gpr::R12, Scale::X1, 0).is_some());
}

#[test]
#[should_panic(expected = "RSP cannot be encoded")]
fn mem_indexed_rejects_rsp() {
    let _ = Mem::indexed(Gpr::Rax, Gpr::Rsp, Scale::X1, 0);
}

#[test]
fn bytes_alu_64_and_32() {
    // 64-bit rr / rm / mr / ri (short imm8 vs long imm32)
    assert_eq!(encode(|a| a.add_rr(Gpr::Rax, Gpr::Rcx)), [0x48, 0x01, 0xC8]);
    assert_eq!(
        encode(|a| a.add_rm(Gpr::Rax, Mem::base(Gpr::Rcx))),
        [0x48, 0x03, 0x01]
    );
    assert_eq!(
        encode(|a| a.add_mr(Mem::base(Gpr::Rcx), Gpr::Rax)),
        [0x48, 0x01, 0x01]
    );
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
    assert_eq!(
        encode(|a| a.or_ri(Gpr::R15, 128)),
        [0x49, 0x81, 0xCF, 0x80, 0x00, 0x00, 0x00]
    );
    assert_eq!(encode(|a| a.xor_rr(Gpr::Rax, Gpr::Rax)), [0x48, 0x31, 0xC0]);
    assert_eq!(encode(|a| a.cmp_ri(Gpr::Rdi, 0)), [0x48, 0x83, 0xFF, 0x00]);
    // 32-bit rr / rm / mr / ri
    assert_eq!(encode(|a| a.add32_rr(Gpr::Rax, Gpr::Rcx)), [0x01, 0xC8]);
    assert_eq!(encode(|a| a.sub32_ri(Gpr::Rax, 127)), [0x83, 0xE8, 0x7F]);
    assert_eq!(
        encode(|a| a.or32_ri(Gpr::R8, 128)),
        [0x41, 0x81, 0xC8, 0x80, 0x00, 0x00, 0x00]
    );
    assert_eq!(
        encode(|a| a.and32_rm(Gpr::Rdx, Mem::base(Gpr::Rsp))),
        [0x23, 0x14, 0x24]
    );
    assert_eq!(
        encode(|a| a.xor32_mr(Mem::base(Gpr::R12), Gpr::R13)),
        [0x45, 0x31, 0x2C, 0x24]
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
        encode(|a| a.test_ri(Gpr::Rax, 0x1234_5678)),
        [0x48, 0xF7, 0xC0, 0x78, 0x56, 0x34, 0x12]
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
        encode(|a| a.imul_rr(Gpr::Rax, Gpr::Rcx)),
        [0x48, 0x0F, 0xAF, 0xC1]
    );
    assert_eq!(
        encode(|a| a.imul_rri(Gpr::Rax, Gpr::Rcx, 127)),
        [0x48, 0x6B, 0xC1, 0x7F]
    );
    assert_eq!(
        encode(|a| a.imul_rri(Gpr::Rax, Gpr::Rcx, 128)),
        [0x48, 0x69, 0xC1, 0x80, 0x00, 0x00, 0x00]
    );
    assert_eq!(
        encode(|a| a.imul32_rr(Gpr::Rax, Gpr::Rcx)),
        [0x0F, 0xAF, 0xC1]
    );
    assert_eq!(encode(|a| a.neg(Gpr::Rax)), [0x48, 0xF7, 0xD8]);
    assert_eq!(encode(|a| a.neg32(Gpr::Rax)), [0xF7, 0xD8]);
    assert_eq!(encode(|a| a.not(Gpr::Rax)), [0x48, 0xF7, 0xD0]);
    assert_eq!(encode(|a| a.not32(Gpr::Rax)), [0xF7, 0xD0]);
    assert_eq!(encode(|a| a.shl_cl(Gpr::Rax)), [0x48, 0xD3, 0xE0]);
    assert_eq!(encode(|a| a.shr_imm(Gpr::Rax, 1)), [0x48, 0xD1, 0xE8]);
    assert_eq!(encode(|a| a.sar_imm(Gpr::R8, 5)), [0x49, 0xC1, 0xF8, 0x05]);
    assert_eq!(encode(|a| a.shl32_imm(Gpr::Rcx, 1)), [0xD1, 0xE1]);
    assert_eq!(encode(|a| a.shr32_cl(Gpr::R15)), [0x41, 0xD3, 0xEF]);
    assert_eq!(encode(|a| a.sar32_imm(Gpr::Rdx, 3)), [0xC1, 0xFA, 0x03]);
    assert_eq!(encode(Assembler::cdq), [0x99]);
    assert_eq!(encode(Assembler::cqo), [0x48, 0x99]);
    assert_eq!(encode(|a| a.idiv_r(Gpr::Rcx)), [0x48, 0xF7, 0xF9]);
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
    assert_eq!(encode(Assembler::<X64>::nop), [0x90]);
    assert_eq!(encode(Assembler::int3), [0xCC]);
    assert_eq!(encode(Assembler::ud2), [0x0F, 0x0B]);
}

#[test]
fn bytes_sse2() {
    assert_eq!(
        encode(|a| a.movsd_rr(Xmm::Xmm0, Xmm::Xmm1)),
        [0xF2, 0x0F, 0x10, 0xC1]
    );
    assert_eq!(
        encode(|a| a.movsd_rr(Xmm::Xmm8, Xmm::Xmm15)),
        [0xF2, 0x45, 0x0F, 0x10, 0xC7]
    );
    assert_eq!(
        encode(|a| a.movsd_rm(Xmm::Xmm0, Mem::base(Gpr::Rsp))),
        [0xF2, 0x0F, 0x10, 0x04, 0x24]
    );
    assert_eq!(
        encode(|a| a.movsd_mr(Mem::base(Gpr::R13), Xmm::Xmm15)),
        [0xF2, 0x45, 0x0F, 0x11, 0x7D, 0x00]
    );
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
        encode(|a| a.sqrtsd(Xmm::Xmm7, Xmm::Xmm8)),
        [0xF2, 0x41, 0x0F, 0x51, 0xF8]
    );
    assert_eq!(
        encode(|a| a.ucomisd(Xmm::Xmm0, Xmm::Xmm1)),
        [0x66, 0x0F, 0x2E, 0xC1]
    );
    assert_eq!(
        encode(|a| a.cvtsi2sd_32(Xmm::Xmm0, Gpr::Rax)),
        [0xF2, 0x0F, 0x2A, 0xC0]
    );
    assert_eq!(
        encode(|a| a.cvtsi2sd_64(Xmm::Xmm15, Gpr::R12)),
        [0xF2, 0x4D, 0x0F, 0x2A, 0xFC]
    );
    assert_eq!(
        encode(|a| a.cvttsd2si_32(Gpr::Rax, Xmm::Xmm0)),
        [0xF2, 0x0F, 0x2C, 0xC0]
    );
    assert_eq!(
        encode(|a| a.cvttsd2si_64(Gpr::R13, Xmm::Xmm8)),
        [0xF2, 0x4D, 0x0F, 0x2C, 0xE8]
    );
    assert_eq!(
        encode(|a| a.xorpd(Xmm::Xmm0, Xmm::Xmm0)),
        [0x66, 0x0F, 0x57, 0xC0]
    );
    assert_eq!(
        encode(|a| a.andpd(Xmm::Xmm8, Xmm::Xmm15)),
        [0x66, 0x45, 0x0F, 0x54, 0xC7]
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
    let helper = asm.new_label();

    // Forward call (0..5) -> helper at offset 29 => rel32 = 29 - 5 = 24
    asm.call_rel(helper);
    // outer at offset 5
    asm.bind(outer).unwrap();
    // Forward jcc (5..11) -> exit at offset 28 => rel32 = 28 - 11 = 17
    asm.jcc(Cond::E, exit);
    // inner at offset 11
    asm.bind(inner).unwrap();
    // Forward jmp (11..16) -> exit at offset 28 => rel32 = 28 - 16 = 12
    asm.jmp(exit);
    // Backward jcc (16..22) -> inner at offset 11 => rel32 = 11 - 22 = -11
    asm.jcc(Cond::Ne, inner);
    // Backward jcc (22..28) -> outer at offset 5 => rel32 = 5 - 28 = -23
    asm.jcc(Cond::G, outer);
    // exit at offset 28
    asm.bind(exit).unwrap();
    asm.ret(); // 28..29
    // helper at offset 29
    asm.bind(helper).unwrap();
    asm.nop();
    asm.ret();

    assert_eq!(asm.offset(), 31);
    let code = asm.finish().unwrap();
    assert_eq!(code.len(), 31);
    assert_eq!(&code[0..5], &[0xE8, 24, 0, 0, 0]);
    assert_eq!(&code[5..11], &[0x0F, 0x84, 17, 0, 0, 0]);
    assert_eq!(&code[11..16], &[0xE9, 12, 0, 0, 0]);
    assert_eq!(
        &code[16..22],
        &[0x0F, 0x85, 0xF5, 0xFF, 0xFF, 0xFF] // -11
    );
    assert_eq!(
        &code[22..28],
        &[0x0F, 0x8F, 0xE9, 0xFF, 0xFF, 0xFF] // -23
    );
    assert_eq!(&code[28..31], &[0xC3, 0x90, 0xC3]);
}

#[test]
fn labels_errors_and_display() {
    // Unbound referenced label.
    let mut asm = Assembler::<X64>::new();
    let missing = asm.new_label();
    asm.jmp(missing);
    assert_eq!(asm.finish(), Err(AsmError::UnboundLabel(missing)));

    // Unbound unreferenced label.
    let mut asm = Assembler::<X64>::new();
    let unused = asm.new_label();
    asm.nop();
    assert_eq!(asm.finish(), Err(AsmError::UnboundLabel(unused)));

    // Duplicate bind.
    let mut asm = Assembler::<X64>::new();
    let dup = asm.new_label();
    asm.bind(dup).unwrap();
    assert_eq!(asm.bind(dup), Err(AsmError::DuplicateBind(dup)));

    // Foreign label rejected.
    let mut other = Assembler::<X64>::new();
    let _ = other.new_label();
    let foreign = other.new_label();
    let mut fresh = Assembler::<X64>::new();
    assert_eq!(fresh.bind(foreign), Err(AsmError::UnboundLabel(foreign)));
    fresh.jmp(foreign);
    assert_eq!(fresh.finish(), Err(AsmError::UnboundLabel(foreign)));

    // Display & std::error::Error coverage.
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

/// Wraps raw x86-64 machine code into a minimal valid ELF64 relocatable object (`ET_REL`,
/// `EM_X86_64`) with a single `.text` section so `llvm-objdump` can disassemble it portably.
fn wrap_elf64_x86_64(code: &[u8]) -> Vec<u8> {
    let shstrtab = b"\0.text\0.shstrtab\0";
    let code_off: u64 = 64;
    let code_len = u64::try_from(code.len()).unwrap();
    let shstr_off = code_off + code_len;
    let shstr_len = u64::try_from(shstrtab.len()).unwrap();
    let sh_off = (shstr_off + shstr_len + 7) & !7;
    let pad = usize::try_from(sh_off - (shstr_off + shstr_len)).unwrap();

    let mut out = Vec::with_capacity(usize::try_from(sh_off).unwrap() + 192);
    // ELF64 header (64 bytes)
    out.extend_from_slice(&[0x7F, b'E', b'L', b'F', 2, 1, 1, 0]);
    out.extend_from_slice(&[0; 8]);
    out.extend_from_slice(&1_u16.to_le_bytes()); // ET_REL
    out.extend_from_slice(&62_u16.to_le_bytes()); // EM_X86_64
    out.extend_from_slice(&1_u32.to_le_bytes()); // EV_CURRENT
    out.extend_from_slice(&0_u64.to_le_bytes()); // e_entry
    out.extend_from_slice(&0_u64.to_le_bytes()); // e_phoff
    out.extend_from_slice(&sh_off.to_le_bytes()); // e_shoff
    out.extend_from_slice(&0_u32.to_le_bytes()); // e_flags
    out.extend_from_slice(&64_u16.to_le_bytes()); // e_ehsize
    out.extend_from_slice(&0_u16.to_le_bytes()); // e_phentsize
    out.extend_from_slice(&0_u16.to_le_bytes()); // e_phnum
    out.extend_from_slice(&64_u16.to_le_bytes()); // e_shentsize
    out.extend_from_slice(&3_u16.to_le_bytes()); // e_shnum
    out.extend_from_slice(&2_u16.to_le_bytes()); // e_shstrndx
    // Section contents
    out.extend_from_slice(code);
    out.extend_from_slice(shstrtab);
    out.resize(out.len() + pad, 0);
    // Section 0: SHT_NULL
    out.resize(out.len() + 64, 0);
    // Section 1: .text (SHT_PROGBITS, SHF_ALLOC | SHF_EXECINSTR)
    push_shdr(&mut out, 1, 1, 0x6, code_off, code_len, 16);
    // Section 2: .shstrtab (SHT_STRTAB)
    push_shdr(&mut out, 7, 3, 0, shstr_off, shstr_len, 1);
    out
}

fn push_shdr(out: &mut Vec<u8>, name: u32, kind: u32, flags: u64, off: u64, size: u64, align: u64) {
    out.extend_from_slice(&name.to_le_bytes());
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(&0_u64.to_le_bytes()); // sh_addr
    out.extend_from_slice(&off.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&0_u32.to_le_bytes()); // sh_link
    out.extend_from_slice(&0_u32.to_le_bytes()); // sh_info
    out.extend_from_slice(&align.to_le_bytes());
    out.extend_from_slice(&0_u64.to_le_bytes()); // sh_entsize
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
        Err(err) if err.kind() == ErrorKind::NotFound => {
            eprintln!("skipping llvm-objdump cross-check: llvm-objdump not found in PATH");
            return None;
        }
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
fn objdump_cross_check_mov_ext_and_alu() {
    let code = encode(|a| {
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
        a.movsx_rm8(Gpr::Rax, Mem::base(Gpr::Rcx));
        a.movsx_rm16(Gpr::R10, Mem::base(Gpr::Rbp));
        a.movsxd_rr(Gpr::Rax, Gpr::Rcx);
        a.lea(Gpr::Rdi, Mem::indexed(Gpr::Rbx, Gpr::Rcx, Scale::X4, 16));
        a.push_r(Gpr::R12);
        a.pop_r(Gpr::R15);
        a.xchg_rr(Gpr::Rax, Gpr::Rcx);
        a.add_rr(Gpr::Rax, Gpr::Rbx);
        a.add_rm(Gpr::Rax, Mem::base(Gpr::Rcx));
        a.add_mr(Mem::base(Gpr::Rcx), Gpr::Rax);
        a.add_ri(Gpr::Rax, -1);
        a.sub_ri(Gpr::R8, 0x100);
        a.and_rr(Gpr::R10, Gpr::R11);
        a.or_ri(Gpr::Rdx, 0x7F);
        a.xor_rr(Gpr::Rsi, Gpr::Rdi);
        a.cmp_rm(Gpr::Rax, Mem::base(Gpr::R13));
        a.add32_ri(Gpr::Rax, 127);
        a.sub32_rr(Gpr::R8, Gpr::R9);
        a.and32_mr(Mem::base(Gpr::Rsp), Gpr::Rax);
        a.or32_rm(Gpr::Rcx, Mem::base(Gpr::Rdx));
        a.xor32_ri(Gpr::R15, 0x100);
        a.cmp32_ri(Gpr::Rax, -128);
    });
    assert_objdump(
        &code,
        &[
            "mov rax, rcx",
            "mov r8, qword ptr [rsp]",
            "mov qword ptr [r13 + 8*r12], r15",
            "movabs rax, 0x123456789abcdef",
            "mov r11, -0x1",
            "mov eax, r9d",
            "mov edx, dword ptr [rbp - 0x10]",
            "mov dword ptr [r12], esi",
            "mov r14d, 0xdeadbeef",
            "mov byte ptr [rax], sil",
            "movzx eax, byte ptr [rcx]",
            "movzx r8d, word ptr [rdx]",
            "movsx rax, byte ptr [rcx]",
            "movsx r10, word ptr [rbp]",
            "movsxd rax, ecx",
            "lea rdi, [rbx + 4*rcx + 0x10]",
            "push r12",
            "pop r15",
            "xchg rcx, rax",
            "add rax, rbx",
            "add rax, qword ptr [rcx]",
            "add qword ptr [rcx], rax",
            "add rax, -0x1",
            "sub r8, 0x100",
            "and r10, r11",
            "or rdx, 0x7f",
            "xor rsi, rdi",
            "cmp rax, qword ptr [r13]",
            "add eax, 0x7f",
            "sub r8d, r9d",
            "and dword ptr [rsp], eax",
            "or ecx, dword ptr [rdx]",
            "xor r15d, 0x100",
            "cmp eax, -0x80",
        ],
    );
}

#[test]
fn objdump_cross_check_mul_shift_and_cond() {
    let code = encode(|a| {
        a.test_rr(Gpr::Rax, Gpr::Rcx);
        a.test_ri(Gpr::Rax, 0x1234_5678);
        a.test32_rr(Gpr::R8, Gpr::R9);
        a.test32_ri(Gpr::Rcx, 0x8000_00FF);
        a.imul_rr(Gpr::Rax, Gpr::Rcx);
        a.imul_rri(Gpr::Rax, Gpr::Rcx, 127);
        a.imul_rri(Gpr::R8, Gpr::R9, 0x200);
        a.imul32_rr(Gpr::Rdx, Gpr::Rsi);
        a.neg(Gpr::Rax);
        a.neg32(Gpr::R12);
        a.not(Gpr::Rbx);
        a.not32(Gpr::R13);
        a.shl_cl(Gpr::Rax);
        a.shr_imm(Gpr::Rax, 1);
        a.sar_imm(Gpr::R8, 4);
        a.shl32_cl(Gpr::Rcx);
        a.shr32_imm(Gpr::Rdx, 1);
        a.sar32_imm(Gpr::R15, 3);
        a.cdq();
        a.cqo();
        a.idiv_r(Gpr::Rcx);
        a.idiv32_r(Gpr::R10);
        a.cmovcc_rr(Cond::E, Gpr::Rax, Gpr::Rcx);
        a.cmovcc_rr(Cond::G, Gpr::R8, Gpr::R15);
        a.setcc_r(Cond::E, Gpr::Rsp);
        a.setcc_r(Cond::Ne, Gpr::Rbp);
        a.setcc_r(Cond::L, Gpr::Rsi);
        a.setcc_r(Cond::Ge, Gpr::Rdi);
        a.setcc_r(Cond::B, Gpr::R12);
    });
    assert_objdump(
        &code,
        &[
            "test rax, rcx",
            "test rax, 0x12345678",
            "test r8d, r9d",
            "test ecx, 0x800000ff",
            "imul rax, rcx",
            "imul rax, rcx, 0x7f",
            "imul r8, r9, 0x200",
            "imul edx, esi",
            "neg rax",
            "neg r12d",
            "not rbx",
            "not r13d",
            "shl rax, cl",
            "shr rax",
            "sar r8, 0x4",
            "shl ecx, cl",
            "shr edx",
            "sar r15d, 0x3",
            "cdq",
            "cqo",
            "idiv rcx",
            "idiv r10d",
            "cmove rax, rcx",
            "cmovg r8, r15",
            "sete spl",
            "setne bpl",
            "setl sil",
            "setge dil",
            "setb r12b",
        ],
    );
}

#[test]
fn objdump_cross_check_control_flow() {
    let code = encode(|a| {
        let target = a.new_label();
        a.jcc(Cond::E, target);
        a.jmp(target);
        a.call_rel(target);
        a.bind(target).unwrap();
        assert_eq!(a.offset(), 0x10);
        a.jmp_r(Gpr::R11);
        a.call_r(Gpr::R10);
        a.ret();
        a.nop();
        a.int3();
        a.ud2();
    });
    assert_objdump(
        &code,
        &[
            "je 0x10",
            "jmp 0x10",
            "call 0x10",
            "jmp r11",
            "call r10",
            "ret",
            "nop",
            "int3",
            "ud2",
        ],
    );
}

#[test]
fn objdump_cross_check_sse2() {
    let code = encode(|a| {
        a.movsd_rr(Xmm::Xmm0, Xmm::Xmm1);
        a.movsd_rr(Xmm::Xmm8, Xmm::Xmm15);
        a.movsd_rm(Xmm::Xmm0, Mem::base(Gpr::Rsp));
        a.movsd_mr(Mem::base(Gpr::R13), Xmm::Xmm15);
        a.movq_gx(Gpr::R12, Xmm::Xmm9);
        a.movq_xg(Xmm::Xmm15, Gpr::R8);
        a.addsd(Xmm::Xmm0, Xmm::Xmm1);
        a.subsd(Xmm::Xmm2, Xmm::Xmm10);
        a.mulsd(Xmm::Xmm9, Xmm::Xmm3);
        a.divsd(Xmm::Xmm14, Xmm::Xmm15);
        a.sqrtsd(Xmm::Xmm7, Xmm::Xmm8);
        a.ucomisd(Xmm::Xmm0, Xmm::Xmm1);
        a.cvtsi2sd_32(Xmm::Xmm0, Gpr::Rax);
        a.cvtsi2sd_64(Xmm::Xmm15, Gpr::R12);
        a.cvttsd2si_32(Gpr::Rax, Xmm::Xmm0);
        a.cvttsd2si_64(Gpr::R13, Xmm::Xmm8);
        a.xorpd(Xmm::Xmm0, Xmm::Xmm0);
        a.andpd(Xmm::Xmm8, Xmm::Xmm15);
    });
    assert_objdump(
        &code,
        &[
            "movsd xmm0, xmm1",
            "movsd xmm8, xmm15",
            "movsd xmm0, qword ptr [rsp]",
            "movsd qword ptr [r13], xmm15",
            "movq r12, xmm9",
            "movq xmm15, r8",
            "addsd xmm0, xmm1",
            "subsd xmm2, xmm10",
            "mulsd xmm9, xmm3",
            "divsd xmm14, xmm15",
            "sqrtsd xmm7, xmm8",
            "ucomisd xmm0, xmm1",
            "cvtsi2sd xmm0, eax",
            "cvtsi2sd xmm15, r12",
            "cvttsd2si eax, xmm0",
            "cvttsd2si r13, xmm8",
            "xorpd xmm0, xmm0",
            "andpd xmm8, xmm15",
        ],
    );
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
            // Total size before `end`: 16 * (3 + 4 + 6) = 208 = 0xd0.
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
// 4. Native x86-64 execution tests (W^X executable mapping, test-only unsafe)
// ============================================================================

#[cfg(target_arch = "x86_64")]
mod exec_tests {
    use core::ffi::c_void;
    use core::ptr;

    use super::{Cond, Gpr, Mem, Xmm, encode};

    #[cfg(windows)]
    const ARG0: Gpr = Gpr::Rcx;
    #[cfg(windows)]
    const ARG1: Gpr = Gpr::Rdx;
    #[cfg(windows)]
    const ARG2: Gpr = Gpr::R8;

    #[cfg(not(windows))]
    const ARG0: Gpr = Gpr::Rdi;
    #[cfg(not(windows))]
    const ARG1: Gpr = Gpr::Rsi;
    #[cfg(not(windows))]
    const ARG2: Gpr = Gpr::Rdx;

    struct ExecBuf {
        ptr: *mut c_void,
        len: usize,
    }

    #[cfg(windows)]
    impl ExecBuf {
        fn new(code: &[u8]) -> Self {
            const MEM_COMMIT_RESERVE: u32 = 0x3000;
            const PAGE_READWRITE: u32 = 0x04;
            const PAGE_EXECUTE_READ: u32 = 0x20;

            unsafe extern "system" {
                fn VirtualAlloc(
                    addr: *mut c_void,
                    size: usize,
                    alloc_type: u32,
                    protect: u32,
                ) -> *mut c_void;
                fn VirtualProtect(
                    addr: *mut c_void,
                    size: usize,
                    new_protect: u32,
                    old_protect: *mut u32,
                ) -> i32;
            }

            let len = code.len().max(1);
            // SAFETY: Allocates private RW memory via Win32 VirtualAlloc; result is null-checked below.
            let ptr =
                unsafe { VirtualAlloc(ptr::null_mut(), len, MEM_COMMIT_RESERVE, PAGE_READWRITE) };
            assert!(!ptr.is_null(), "VirtualAlloc failed");

            // SAFETY: `ptr` points to `len >= code.len()` writable bytes disjoint from `code`.
            unsafe {
                ptr::copy_nonoverlapping(code.as_ptr(), ptr.cast::<u8>(), code.len());
            }

            let mut old_protect: u32 = 0;
            // SAFETY: Transitions our freshly allocated region from RW to RX (W^X).
            let ok = unsafe { VirtualProtect(ptr, len, PAGE_EXECUTE_READ, &raw mut old_protect) };
            assert_ne!(ok, 0, "VirtualProtect failed");

            Self { ptr, len }
        }
    }

    #[cfg(windows)]
    impl Drop for ExecBuf {
        fn drop(&mut self) {
            const MEM_RELEASE: u32 = 0x8000;
            unsafe extern "system" {
                fn VirtualFree(addr: *mut c_void, size: usize, free_type: u32) -> i32;
            }
            // SAFETY: `self.ptr` was allocated with `VirtualAlloc` and is released once on drop.
            let _ = unsafe { VirtualFree(self.ptr, 0, MEM_RELEASE) };
        }
    }

    #[cfg(unix)]
    impl ExecBuf {
        fn new(code: &[u8]) -> Self {
            const PROT_READ: i32 = 1;
            const PROT_WRITE: i32 = 2;
            const PROT_EXEC: i32 = 4;
            #[cfg(target_os = "macos")]
            const MAP_PRIVATE_ANON: i32 = 0x1002;
            #[cfg(not(target_os = "macos"))]
            const MAP_PRIVATE_ANON: i32 = 0x22;

            unsafe extern "C" {
                fn mmap(
                    addr: *mut c_void,
                    len: usize,
                    prot: i32,
                    flags: i32,
                    fd: i32,
                    off: isize,
                ) -> *mut c_void;
                fn mprotect(addr: *mut c_void, len: usize, prot: i32) -> i32;
            }

            let len = code.len().max(1);
            // SAFETY: Maps anonymous private RW pages; `MAP_FAILED` (`!0usize`) is checked below.
            let ptr = unsafe {
                mmap(
                    ptr::null_mut(),
                    len,
                    PROT_READ | PROT_WRITE,
                    MAP_PRIVATE_ANON,
                    -1,
                    0,
                )
            };
            assert_ne!(ptr as usize, usize::MAX, "mmap failed");

            // SAFETY: `ptr` points to `len >= code.len()` writable bytes disjoint from `code`.
            unsafe {
                ptr::copy_nonoverlapping(code.as_ptr(), ptr.cast::<u8>(), code.len());
            }

            // SAFETY: Transitions our mapped region from RW to RX (W^X).
            let rc = unsafe { mprotect(ptr, len, PROT_READ | PROT_EXEC) };
            assert_eq!(rc, 0, "mprotect failed");

            Self { ptr, len }
        }
    }

    #[cfg(unix)]
    impl Drop for ExecBuf {
        fn drop(&mut self) {
            unsafe extern "C" {
                fn munmap(addr: *mut c_void, len: usize) -> i32;
            }
            // SAFETY: `self.ptr` and `self.len` came from `mmap` and are unmapped once on drop.
            let _ = unsafe { munmap(self.ptr, self.len) };
        }
    }

    impl ExecBuf {
        fn entry(&self) -> *const c_void {
            let _ = self.len;
            self.ptr.cast_const()
        }
    }

    #[test]
    fn exec_integer_arith_and_memory() {
        let code = encode(|a| {
            a.mov_rm(Gpr::Rax, Mem::base(ARG0));
            a.add_rr(Gpr::Rax, ARG1);
            a.imul_rr(Gpr::Rax, ARG2);
            a.mov_rr(Gpr::R10, ARG1);
            a.sar_imm(Gpr::R10, 1);
            a.sub_rr(Gpr::Rax, Gpr::R10);
            a.mov_mr(Mem::disp(ARG0, 8), Gpr::Rax);
            a.ret();
        });
        let exec = ExecBuf::new(&code);
        // SAFETY: `exec` contains valid RX x86-64 code matching `extern "C" fn(*mut i64, i64, i64) -> i64`.
        let func: extern "C" fn(*mut i64, i64, i64) -> i64 =
            unsafe { core::mem::transmute(exec.entry()) };

        let mut words = [10_i64, 0_i64];
        let result = func(words.as_mut_ptr(), 5, 3);
        assert_eq!(result, 43);
        assert_eq!(words[1], 43);

        // Verify byte store (incl. SIL on SysV), movzx/movsx, cqo, and idiv.
        let byte_code = encode(|a| {
            a.mov8_mr(Mem::base(ARG0), ARG1);
            a.mov_rr(Gpr::R11, ARG2);
            a.movzx_rm8(Gpr::Rax, Mem::base(ARG0));
            a.movsx_rm8(Gpr::R10, Mem::base(ARG0));
            a.cqo();
            a.idiv_r(Gpr::R11);
            a.add_rr(Gpr::Rax, Gpr::R10);
            a.add_rr(Gpr::Rax, Gpr::Rdx);
            a.ret();
        });
        let exec2 = ExecBuf::new(&byte_code);
        // SAFETY: `exec2` contains valid RX x86-64 code matching `extern "C" fn(*mut u8, i64, i64) -> i64`.
        let func2: extern "C" fn(*mut u8, i64, i64) -> i64 =
            unsafe { core::mem::transmute(exec2.entry()) };
        let mut slot = 0_u8;
        assert_eq!(func2(&raw mut slot, -5, 10), 21);
        assert_eq!(slot, 0xFB);
    }

    #[test]
    fn exec_iterative_fib() {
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
        let exec = ExecBuf::new(&code);
        // SAFETY: `exec` contains valid RX x86-64 code matching `extern "C" fn(i64) -> i64`.
        let fib: extern "C" fn(i64) -> i64 = unsafe { core::mem::transmute(exec.entry()) };

        assert_eq!(fib(0), 0);
        assert_eq!(fib(1), 1);
        assert_eq!(fib(2), 1);
        assert_eq!(fib(10), 55);
        assert_eq!(fib(20), 6765);
        assert_eq!(fib(30), 832_040);
    }

    #[test]
    fn exec_sse2_f64_and_bit_transfer() {
        let hypot_code = encode(|a| {
            a.mulsd(Xmm::Xmm0, Xmm::Xmm0);
            a.mulsd(Xmm::Xmm1, Xmm::Xmm1);
            a.addsd(Xmm::Xmm0, Xmm::Xmm1);
            a.sqrtsd(Xmm::Xmm0, Xmm::Xmm0);
            a.ret();
        });
        let exec_hypot = ExecBuf::new(&hypot_code);
        // SAFETY: `exec_hypot` contains valid RX x86-64 code matching `extern "C" fn(f64, f64) -> f64`.
        let hypot: extern "C" fn(f64, f64) -> f64 =
            unsafe { core::mem::transmute(exec_hypot.entry()) };
        assert!((hypot(3.0, 4.0) - 5.0).abs() < 1e-12);
        assert!((hypot(5.0, 12.0) - 13.0).abs() < 1e-12);

        let gx_code = encode(|a| {
            a.movq_gx(Gpr::Rax, Xmm::Xmm0);
            a.ret();
        });
        let exec_gx = ExecBuf::new(&gx_code);
        // SAFETY: `exec_gx` contains valid RX x86-64 code matching `extern "C" fn(f64) -> u64`.
        let f64_to_bits: extern "C" fn(f64) -> u64 =
            unsafe { core::mem::transmute(exec_gx.entry()) };
        assert_eq!(f64_to_bits(-0.0), (-0.0_f64).to_bits());
        assert_eq!(
            f64_to_bits(core::f64::consts::PI),
            core::f64::consts::PI.to_bits()
        );

        let xg_code = encode(|a| {
            a.movq_xg(Xmm::Xmm0, ARG0);
            a.ret();
        });
        let exec_xg = ExecBuf::new(&xg_code);
        // SAFETY: `exec_xg` contains valid RX x86-64 code matching `extern "C" fn(u64) -> f64`.
        let bits_to_f64: extern "C" fn(u64) -> f64 =
            unsafe { core::mem::transmute(exec_xg.entry()) };
        assert_eq!(
            bits_to_f64(0x4009_21FB_5444_2D18).to_bits(),
            0x4009_21FB_5444_2D18
        );

        let cvt_code = encode(|a| {
            a.cvtsi2sd_64(Xmm::Xmm0, ARG0);
            a.mov_ri64(Gpr::R10, 0.75_f64.to_bits());
            a.movq_xg(Xmm::Xmm1, Gpr::R10);
            a.addsd(Xmm::Xmm0, Xmm::Xmm1);
            a.cvttsd2si_64(Gpr::Rax, Xmm::Xmm0);
            a.ret();
        });
        let exec_cvt = ExecBuf::new(&cvt_code);
        // SAFETY: `exec_cvt` contains valid RX x86-64 code matching `extern "C" fn(i64) -> i64`.
        let roundtrip: extern "C" fn(i64) -> i64 =
            unsafe { core::mem::transmute(exec_cvt.entry()) };
        assert_eq!(roundtrip(41), 41);
        assert_eq!(roundtrip(-41), -40);
    }

    extern "C" fn rust_mul_add(a: i64, b: i64) -> i64 {
        a * 7 + b
    }

    #[test]
    fn exec_indirect_call_rust_callback() {
        let cb: extern "C" fn(i64, i64) -> i64 = rust_mul_add;
        let cb_addr = u64::try_from(cb as usize).unwrap();

        // Maintain 16-byte stack alignment (8-byte return addr + 40 = 48) and
        // reserve 32 bytes of Windows x64 shadow space before `call`.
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
        let exec = ExecBuf::new(&code);
        // SAFETY: `exec` contains valid RX x86-64 code matching `extern "C" fn(i64, i64) -> i64`.
        let func: extern "C" fn(i64, i64) -> i64 = unsafe { core::mem::transmute(exec.entry()) };

        assert_eq!(func(3, 5), 135);
        assert_eq!(func(-10, 4), 43);
    }

    #[test]
    fn bytes_and_exec_sse2_byte_prefilter() {
        assert_eq!(
            encode(|a| a.punpcklqdq(Xmm::Xmm0, Xmm::Xmm0)),
            [0x66, 0x0F, 0x6C, 0xC0]
        );
        assert_eq!(
            encode(|a| a.movdqu_rm(
                Xmm::Xmm1,
                Mem::indexed(Gpr::R12, Gpr::R8, crate::x64::Scale::X1, 0)
            )),
            [0xF3, 0x43, 0x0F, 0x6F, 0x0C, 0x04]
        );
        assert_eq!(
            encode(|a| a.pcmpeqb(Xmm::Xmm1, Xmm::Xmm0)),
            [0x66, 0x0F, 0x74, 0xC8]
        );
        assert_eq!(
            encode(|a| a.pmovmskb(Gpr::Rax, Xmm::Xmm1)),
            [0x66, 0x0F, 0xD7, 0xC1]
        );
        assert_eq!(
            encode(|a| a.bsf32_rr(Gpr::Rax, Gpr::Rax)),
            [0x0F, 0xBC, 0xC0]
        );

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
        let exec = ExecBuf::new(&code);
        // SAFETY: `exec` contains valid RX x86-64 code reading 16 bytes from `ptr`.
        let find_at: extern "C" fn(*const u8) -> i64 =
            unsafe { core::mem::transmute(exec.entry()) };
        assert_eq!(find_at(b"0123456789abcdef".as_ptr()), -1);
        assert_eq!(find_at(b"@123456789abcdef".as_ptr()), 0);
        assert_eq!(find_at(b"0123456789a@cdef".as_ptr()), 11);
        assert_eq!(find_at(b"0123456789abcde@".as_ptr()), 15);
    }
}

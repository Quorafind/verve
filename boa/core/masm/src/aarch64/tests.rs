use std::collections::HashSet;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::{AsmError, Assembler};

use super::{
    AArch64, Cond, Extend, Fpr, Gpr, IndexExtend, Mem, PairMode, Shift, encode_logical_imm,
    mov_imm64_insn_count, try_encode_add_sub_imm,
};

fn encode_words(build: impl FnOnce(&mut Assembler<AArch64>)) -> Vec<u32> {
    let mut asm = Assembler::<AArch64>::new();
    build(&mut asm);
    let bytes = asm.finish().unwrap();
    assert_eq!(bytes.len() % 4, 0, "AArch64 code must be 4-byte aligned");
    bytes
        .chunks_exact(4)
        .map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

fn encode_bytes(build: impl FnOnce(&mut Assembler<AArch64>)) -> Vec<u8> {
    let mut asm = Assembler::<AArch64>::new();
    build(&mut asm);
    asm.finish().unwrap()
}

/// Independent reference implementation of ARMv8-A `DecodeBitMasks` for exhaustive verification.
fn decode_logical_imm_ref(is_64: bool, n: u32, rot: u32, size_field: u32) -> Option<u64> {
    if !is_64 && n != 0 {
        return None;
    }
    let pattern = (n << 6) | ((!size_field) & 0x3F);
    if pattern == 0 {
        return None;
    }
    let len = pattern.ilog2();
    if len < 1 {
        return None;
    }
    let levels = (1_u32 << len) - 1;
    let s = size_field & levels;
    let r = rot & levels;
    if s == levels {
        // All-ones encoding is reserved.
        return None;
    }
    let esize = 1_u32 << len;
    if !is_64 && esize > 32 {
        return None;
    }
    let ones = s + 1;
    let base = (1_u64 << ones) - 1;
    let elem = if r == 0 {
        base
    } else {
        let mask = if esize == 64 {
            u64::MAX
        } else {
            (1_u64 << esize) - 1
        };
        ((base >> r) | (base << (esize - r))) & mask
    };
    let total_bits = if is_64 { 64 } else { 32 };
    let mut replicated = 0_u64;
    let mut shift = 0;
    while shift < total_bits {
        replicated |= elem << shift;
        shift += esize;
    }
    Some(replicated)
}

// ============================================================================
// 1. Logical bitmask immediate exhaustive & boundary tests
// ============================================================================

#[test]
fn logical_imm_exhaustive_roundtrip_64_and_32() {
    for is_64 in [false, true] {
        let mut distinct = HashSet::new();
        let max_n = if is_64 { 2 } else { 1 };
        for n in 0..max_n {
            for immr in 0..64 {
                for imms in 0..64 {
                    if let Some(decoded) = decode_logical_imm_ref(is_64, n, immr, imms) {
                        distinct.insert(decoded);
                        let encoded = encode_logical_imm(is_64, decoded).unwrap_or_else(|| {
                            panic!(
                                "failed to encode valid bitmask is_64={is_64} val={decoded:#x} \
                                 (n={n}, immr={immr}, imms={imms})"
                            )
                        });
                        let en_n = (encoded >> 12) & 1;
                        let en_r = (encoded >> 6) & 0x3F;
                        let en_s = encoded & 0x3F;
                        assert_eq!(
                            decode_logical_imm_ref(is_64, en_n, en_r, en_s),
                            Some(decoded),
                            "roundtrip mismatch for {decoded:#x}"
                        );
                    }
                }
            }
        }
        // Known architectural cardinalities: sum_{k=1..=5} 2^k*(2^k-1) = 1302 (32-bit),
        // plus 64*63 = 4032 => 5334 (64-bit).
        if is_64 {
            assert_eq!(distinct.len(), 5334);
        } else {
            assert_eq!(distinct.len(), 1302);
        }
    }
}

#[test]
fn logical_imm_invalid_boundaries() {
    assert_eq!(encode_logical_imm(true, 0), None);
    assert_eq!(encode_logical_imm(true, u64::MAX), None);
    assert_eq!(encode_logical_imm(false, 0), None);
    assert_eq!(encode_logical_imm(false, u64::from(u32::MAX)), None);
    assert_eq!(encode_logical_imm(false, 1_u64 << 32), None);
    // Disjoint runs of 1-bits that do not form a single repeating rotation.
    assert_eq!(encode_logical_imm(true, 0b10101), None);
    assert_eq!(encode_logical_imm(true, 0x1234_5678_9ABC_DEF0), None);
    assert_eq!(encode_logical_imm(false, 0x0001_0005), None);
    // Key Boa NaN-boxing masks must be single-instruction encodable.
    assert!(encode_logical_imm(true, boa_jit_abi::POINTER_MASK).is_some());
    assert!(encode_logical_imm(true, boa_jit_abi::OBJECT_TAG).is_some());
}

// ============================================================================
// 2. Exact instruction-word tests & SP/XZR safety checks
// ============================================================================

#[test]
fn words_mov_imm_and_optimality() {
    // 0 -> 1 insn MOVZ X0, #0
    assert_eq!(encode_words(|a| a.mov_imm64(Gpr::X0, 0)), [0xD280_0000]);
    // u64::MAX -> 1 insn MOVN X0, #0
    assert_eq!(
        encode_words(|a| a.mov_imm64(Gpr::X0, u64::MAX)),
        [0x9280_0000]
    );
    // Single non-zero chunk -> 1 insn MOVZ X1, #0x7FF9, lsl #48
    assert_eq!(
        encode_words(|a| a.mov_imm64(Gpr::X1, 0x7FF9_0000_0000_0000)),
        [0xD2EF_FF21]
    );
    // Single non-0xFFFF chunk -> 1 insn MOVN X2, #0x1234, lsl #16
    assert_eq!(
        encode_words(|a| a.mov_imm64(Gpr::X2, !0x0000_0000_1234_0000)),
        [0x92A2_4682]
    );
    // Bitmask immediate with two non-zero chunks -> 1 insn ORR X3, XZR, #POINTER_MASK
    assert_eq!(
        encode_words(|a| a.mov_imm64(Gpr::X3, 0x0000_FFFF_FFFF_FFFF)).len(),
        1
    );
    assert_eq!(mov_imm64_insn_count(0x0000_FFFF_FFFF_FFFF), 1);

    // 2 chunks equal to 0xFFFF, 2 arbitrary -> 2 insns (MOVN + MOVK).
    let two_ff = 0xFFFF_1234_FFFF_5678_u64;
    assert_eq!(encode_words(|a| a.mov_imm64(Gpr::X4, two_ff)).len(), 2);
    assert_eq!(mov_imm64_insn_count(two_ff), 2);

    // 4 arbitrary chunks -> 4 insns (MOVZ + 3 MOVK).
    let full = 0x0123_4567_89AB_CDEF_u64;
    assert_eq!(encode_words(|a| a.mov_imm64(Gpr::X5, full)).len(), 4);
    assert_eq!(mov_imm64_insn_count(full), 4);

    // mov_imm32 boundaries: 1 insn for 0, u32::MAX, bitmask; 2 insns for general u32.
    assert_eq!(encode_words(|a| a.mov_imm32(Gpr::X0, 0)), [0x5280_0000]);
    assert_eq!(
        encode_words(|a| a.mov_imm32(Gpr::X0, u32::MAX)),
        [0x1280_0000]
    );
    assert_eq!(encode_words(|a| a.mov_imm32(Gpr::X0, 0x5555_5555)).len(), 1);
    assert_eq!(encode_words(|a| a.mov_imm32(Gpr::X0, 0xDEAD_BEEF)).len(), 2);
}

#[test]
fn words_prologue_epilogue_and_memory_boundaries() {
    // Classic AAPCS64 prologue / epilogue instruction words.
    assert_eq!(
        encode_words(|a| {
            a.stp(Gpr::X29, Gpr::X30, Gpr::Sp, -16, PairMode::PreIndex);
            a.mov_rr(Gpr::X29, Gpr::Sp);
            a.sub_imm(Gpr::Sp, Gpr::Sp, 32);
            a.add_imm(Gpr::Sp, Gpr::Sp, 32);
            a.ldp(Gpr::X29, Gpr::X30, Gpr::Sp, 16, PairMode::PostIndex);
            a.ret();
        }),
        [
            0xA9BF_7BFD,
            0x9100_03FD,
            0xD100_83FF,
            0x9100_83FF,
            0xA8C1_7BFD,
            0xD65F_03C0,
        ]
    );

    // Scaled unsigned offset max (4095 * 8 = 32760) vs unscaled simm9 boundaries (-256, 255).
    assert_eq!(
        encode_words(|a| a.ldr(Gpr::X0, Mem::disp(Gpr::X1, 32760))),
        [0xF97F_FC20]
    );
    assert_eq!(
        encode_words(|a| a.ldr(Gpr::X0, Mem::disp(Gpr::X29, -8))),
        [0xF85F_83A0]
    );
    assert_eq!(
        encode_words(|a| a.str(Gpr::X0, Mem::disp(Gpr::X29, -256))),
        [0xF810_03A0]
    );
    assert_eq!(
        encode_words(|a| a.ldr(Gpr::X0, Mem::disp(Gpr::X1, 255))),
        [0xF84F_F020]
    );
    // Register-indexed `[x1, x2, lsl #3]`.
    assert_eq!(
        encode_words(|a| a.ldr(Gpr::X0, Mem::indexed(Gpr::X1, Gpr::X2, true))),
        [0xF862_7820]
    );
    // add/sub immediate helper boundaries.
    assert_eq!(try_encode_add_sub_imm(0), Some((0, false)));
    assert_eq!(try_encode_add_sub_imm(4095), Some((4095, false)));
    assert_eq!(try_encode_add_sub_imm(4096), Some((1, true)));
    assert_eq!(try_encode_add_sub_imm(4095 * 4096), Some((4095, true)));
    assert_eq!(try_encode_add_sub_imm(4097), None);
    assert_eq!(try_encode_add_sub_imm(4096 * 4096), None);
}

#[test]
#[should_panic(expected = "SP cannot be encoded in an XZR/WZR operand position")]
fn sp_rejected_in_zr_position() {
    let mut asm = Assembler::<AArch64>::new();
    asm.add_reg(Gpr::Sp, Gpr::X0, Gpr::X1);
}

#[test]
#[should_panic(expected = "XZR cannot be encoded in an SP operand position")]
fn xzr_rejected_in_sp_base_position() {
    let mut asm = Assembler::<AArch64>::new();
    asm.ldr(Gpr::X0, Mem::base(Gpr::Xzr));
}

#[test]
fn cond_invert_involution() {
    let all = [
        Cond::Eq,
        Cond::Ne,
        Cond::Cs,
        Cond::Cc,
        Cond::Mi,
        Cond::Pl,
        Cond::Vs,
        Cond::Vc,
        Cond::Hi,
        Cond::Ls,
        Cond::Ge,
        Cond::Lt,
        Cond::Gt,
        Cond::Le,
        Cond::Al,
        Cond::Nv,
    ];
    for c in all {
        assert_eq!(c.invert().code(), c.code() ^ 1);
        assert_eq!(c.invert().invert(), c);
    }
    assert_eq!(Cond::HS, Cond::Cs);
    assert_eq!(Cond::LO, Cond::Cc);
}

// ============================================================================
// 3. Branch fixup patching, alignment, and range-overflow error tests
// ============================================================================

#[test]
fn fixups_forward_and_backward_all_kinds() {
    let mut asm = Assembler::<AArch64>::new();
    let head = asm.new_label();
    let tail = asm.new_label();
    let data = asm.new_label();

    asm.bind(head).unwrap(); // offset 0x00
    asm.b(tail); // 0x00 -> +0x24 (+9 insns)
    asm.bl(tail); // 0x04 -> +0x20 (+8 insns)
    asm.b_cond(Cond::Eq, tail); // 0x08 -> +0x1C (+7 insns)
    asm.cbz(Gpr::X0, tail); // 0x0C -> +0x18 (+6 insns)
    asm.cbnz32(Gpr::X1, tail); // 0x10 -> +0x14 (+5 insns)
    asm.tbz(Gpr::X2, 63, tail); // 0x14 -> +0x10 (+4 insns)
    asm.tbnz(Gpr::X3, 5, tail); // 0x18 -> +0x0C (+3 insns)
    asm.adr(Gpr::X4, data); // 0x1C -> +0x25 (+37 bytes, intentionally non-4B aligned!)
    asm.nop(); // 0x20
    asm.bind(tail).unwrap(); // offset 0x24
    asm.b(head); // 0x24 -> -9 insns
    asm.b_cond(Cond::Ne, head); // 0x28 -> -10 insns
    asm.cbz(Gpr::X0, head); // 0x2C -> -11 insns
    asm.tbz(Gpr::X2, 0, head); // 0x30 -> -12 insns
    asm.adr(Gpr::X5, head); // 0x34 -> -52 bytes
    asm.ret(); // 0x38
    asm.emit_u8(0xAA); // 0x3C -> make `data` at 0x3D (unaligned byte offset for ADR!)
    asm.bind(data).unwrap(); // offset 0x3D (37 bytes after 0x1C? Wait: 0x3D - 0x1C = 0x21 = 33)

    let bytes = asm.finish().unwrap();
    let word = |off: usize| u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());

    assert_eq!(word(0x00), 0x1400_0009);
    assert_eq!(word(0x04), 0x9400_0008);
    assert_eq!(word(0x08), 0x5400_00E0);
    assert_eq!(word(0x0C), 0xB400_00C0);
    assert_eq!(word(0x10), 0x3500_00A1);
    assert_eq!(word(0x14), 0xB6F8_0082);
    assert_eq!(word(0x18), 0x3728_0063);
    // ADR X4, +33 (0x21 = 0b1000_01 -> immlo=0b01 << 29, immhi=0b1000 << 5)
    assert_eq!(word(0x1C), 0x1000_0004 | (0b01 << 29) | (0b1000 << 5));
    // Backward branches
    assert_eq!(
        word(0x24),
        0x1400_0000 | ((-9_i32).cast_unsigned() & 0x03FF_FFFF)
    );
    assert_eq!(
        word(0x28),
        0x5400_0001 | (((-10_i32).cast_unsigned() & 0x7_FFFF) << 5)
    );
    assert_eq!(
        word(0x2C),
        0xB400_0000 | (((-11_i32).cast_unsigned() & 0x7_FFFF) << 5)
    );
    assert_eq!(
        word(0x30),
        0x3600_0002 | (((-12_i32).cast_unsigned() & 0x3FFF) << 5)
    );
    // ADR X5, -52 (0x34 -> 0x00)
    let neg52 = (-52_i32).cast_unsigned() & 0x1F_FFFF;
    assert_eq!(
        word(0x34),
        0x1000_0005 | ((neg52 & 0b11) << 29) | (((neg52 >> 2) & 0x7_FFFF) << 5)
    );
}

#[test]
fn fixups_reject_misaligned_and_out_of_range() {
    // 1. Misaligned target rejected for B / B.cond / TBZ (forward and backward).
    for kind in 0..3 {
        let mut asm = Assembler::<AArch64>::new();
        let unaligned = asm.new_label();
        match kind {
            0 => asm.b(unaligned),
            1 => asm.b_cond(Cond::Eq, unaligned),
            _ => asm.tbz(Gpr::X0, 0, unaligned),
        }
        asm.emit_u8(0); // offset = 5 (not 4-byte aligned)
        assert_eq!(asm.bind(unaligned), Err(AsmError::DispOutOfRange));
    }

    // 2. TBZ ±32 KiB overflow: max forward is +32764 bytes (+8191 insns); +32768 fails.
    {
        let mut asm = Assembler::<AArch64>::new();
        let far = asm.new_label();
        asm.tbz(Gpr::X0, 0, far); // at 0
        for _ in 0..8191 {
            asm.nop();
        }
        // Current offset = 8192 * 4 = 32768 = +8192 insns -> out of signed 14-bit range!
        assert_eq!(asm.bind(far), Err(AsmError::DispOutOfRange));
    }

    // 3. B.cond ±1 MiB overflow: max forward is +1_048_572 bytes (+262_143 insns); +1_048_576 fails.
    {
        let mut asm = Assembler::<AArch64>::with_capacity(1_048_600);
        let far = asm.new_label();
        asm.b_cond(Cond::Ne, far);
        asm.emit_slice(&vec![0_u8; 1_048_572]);
        // Current offset = 4 + 1_048_572 = 1_048_576 (+262_144 insns) -> out of signed 19-bit range!
        assert_eq!(asm.bind(far), Err(AsmError::DispOutOfRange));
    }

    // 4. ADR ±1 MiB backward overflow: min is -1_048_576; -1_048_577 fails on finish().
    {
        let mut asm = Assembler::<AArch64>::with_capacity(1_048_600);
        let start = asm.new_label();
        asm.bind(start).unwrap();
        asm.emit_slice(&vec![0_u8; 1_048_577]);
        asm.adr(Gpr::X0, start);
        assert_eq!(asm.finish(), Err(AsmError::DispOutOfRange));
    }
}

// ============================================================================
// 4. Offline llvm-objdump AArch64 ELF64 (e_machine = 183) cross-check
// ============================================================================

/// Wraps raw `AArch64` machine code into a minimal valid ELF64 relocatable object (`ET_REL`,
/// `EM_AARCH64 = 183`) with a single `.text` section for `llvm-objdump -d` verification.
fn wrap_elf64_aarch64(code: &[u8]) -> Vec<u8> {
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
    out.extend_from_slice(&183_u16.to_le_bytes()); // EM_AARCH64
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
    out.extend_from_slice(code);
    out.extend_from_slice(shstrtab);
    out.resize(out.len() + pad, 0);
    // Section 0: SHT_NULL
    out.resize(out.len() + 64, 0);
    // Section 1: .text (SHT_PROGBITS, SHF_ALLOC | SHF_EXECINSTR)
    push_shdr(&mut out, 1, 1, 0x6, code_off, code_len, 4);
    // Section 2: .shstrtab (SHT_STRTAB)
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
    let path = std::env::temp_dir().join(format!("boa_masm_a64_{}_{id}.o", std::process::id()));
    let _guard = TempFileGuard(path.clone());

    std::fs::write(&path, wrap_elf64_aarch64(code)).unwrap();

    let output = match Command::new("llvm-objdump")
        .args(["-d", "--no-show-raw-insn"])
        .arg(&path)
        .output()
    {
        Ok(out) => out,
        Err(err) if err.kind() == ErrorKind::NotFound => {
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
            !rest.contains("<unknown>") && !rest.contains(".word") && !rest.contains("udf"),
            "invalid instruction in disassembly: {line}"
        );
        let text = rest.split("//").next().unwrap_or(rest);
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
fn objdump_cross_check_mov_arith_and_logic() {
    let code = encode_bytes(|a| {
        let target = a.new_label();
        a.mov_rr(Gpr::X0, Gpr::X1);
        a.mov_rr(Gpr::X29, Gpr::Sp);
        a.mov32_rr(Gpr::X2, Gpr::X3);
        a.movz(Gpr::X4, 0x1234, 1);
        a.movn(Gpr::X5, 0xABCD, 2);
        a.movk(Gpr::X4, 0x5678, 3);
        a.adr(Gpr::X6, target);
        a.add_imm(Gpr::Sp, Gpr::Sp, 48);
        a.sub_imm(Gpr::X0, Gpr::X1, 0x2000);
        a.adds_imm(Gpr::X2, Gpr::X3, 7);
        a.subs_imm(Gpr::X4, Gpr::X5, 16);
        a.add_reg(Gpr::X0, Gpr::X1, Gpr::X2);
        a.sub_reg_shifted(Gpr::X3, Gpr::X4, Gpr::X5, Shift::lsl(3));
        a.adds32_reg(Gpr::X6, Gpr::X7, Gpr::X8);
        a.subs32_reg(Gpr::X9, Gpr::X10, Gpr::X11);
        a.add_ext(Gpr::Sp, Gpr::Sp, Gpr::X16, Extend::Uxtx, 0);
        a.sub_ext(Gpr::Sp, Gpr::Sp, Gpr::X16, Extend::Uxtx, 0);
        a.neg(Gpr::X0, Gpr::X1);
        a.negs32(Gpr::X2, Gpr::X3);
        a.mvn(Gpr::X4, Gpr::X5);
        a.and_reg(Gpr::X0, Gpr::X1, Gpr::X2);
        a.orr_reg_shifted(Gpr::X3, Gpr::X4, Gpr::X5, Shift::ror(4));
        a.eor_reg(Gpr::X6, Gpr::X7, Gpr::X8);
        a.ands_reg(Gpr::X9, Gpr::X10, Gpr::X11);
        a.and_imm(Gpr::X0, Gpr::X1, 0x0000_FFFF_FFFF_FFFF);
        a.orr_imm(Gpr::X2, Gpr::X3, 0x7FFC_0000_0000_0000);
        a.eor32_imm(Gpr::X4, Gpr::X5, 0x5555_5555);
        a.ands_imm(Gpr::X6, Gpr::X7, 0xFF);
        a.bind(target).unwrap();
        a.nop();
    });
    assert_objdump(
        &code,
        &[
            "mov x0, x1",
            "mov x29, sp",
            "mov w2, w3",
            "mov x4, #0x12340000",
            "mov x5, #-0xabcd00000001",
            "movk x4, #0x5678, lsl #48",
            "adr x6, 0x70",
            "add sp, sp, #0x30",
            "sub x0, x1, #0x2, lsl #12",
            "adds x2, x3, #0x7",
            "subs x4, x5, #0x10",
            "add x0, x1, x2",
            "sub x3, x4, x5, lsl #3",
            "adds w6, w7, w8",
            "subs w9, w10, w11",
            "add sp, sp, x16",
            "sub sp, sp, x16",
            "neg x0, x1",
            "negs w2, w3",
            "mvn x4, x5",
            "and x0, x1, x2",
            "orr x3, x4, x5, ror #4",
            "eor x6, x7, x8",
            "ands x9, x10, x11",
            "and x0, x1, #0xffffffffffff",
            "orr x2, x3, #0x7ffc000000000000",
            "eor w4, w5, #0x55555555",
            "ands x6, x7, #0xff",
            "nop",
        ],
    );
}

#[test]
fn objdump_cross_check_mul_div_shift_bitfield_cmp_csel() {
    let code = encode_bytes(|a| {
        a.mul(Gpr::X0, Gpr::X1, Gpr::X2);
        a.mul32(Gpr::X3, Gpr::X4, Gpr::X5);
        a.smull(Gpr::X6, Gpr::X7, Gpr::X8);
        a.sdiv(Gpr::X0, Gpr::X1, Gpr::X2);
        a.udiv32(Gpr::X3, Gpr::X4, Gpr::X5);
        a.msub(Gpr::X0, Gpr::X1, Gpr::X2, Gpr::X3);
        a.lsl_imm(Gpr::X0, Gpr::X1, 5);
        a.lsr_imm(Gpr::X2, Gpr::X3, 48);
        a.asr_imm(Gpr::X4, Gpr::X5, 7);
        a.ror_imm(Gpr::X6, Gpr::X7, 32);
        a.lsl32_imm(Gpr::X8, Gpr::X9, 3);
        a.lsl_reg(Gpr::X0, Gpr::X1, Gpr::X2);
        a.lsr_reg(Gpr::X3, Gpr::X4, Gpr::X5);
        a.asr32_reg(Gpr::X6, Gpr::X7, Gpr::X8);
        a.uxtb(Gpr::X0, Gpr::X1);
        a.uxth(Gpr::X2, Gpr::X3);
        a.sxtw(Gpr::X4, Gpr::X5);
        a.ubfx(Gpr::X6, Gpr::X7, 8, 12);
        a.sbfx32(Gpr::X8, Gpr::X9, 4, 8);
        a.cmp_reg(Gpr::X0, Gpr::X1);
        a.cmp32_imm(Gpr::X2, 10);
        a.cmn_reg(Gpr::X3, Gpr::X4);
        a.cmn_imm(Gpr::X5, 1);
        a.tst_reg(Gpr::X6, Gpr::X7);
        a.tst_imm(Gpr::X8, 0xFF);
        a.csel(Gpr::X0, Gpr::X1, Gpr::X2, Cond::Ge);
        a.csinc(Gpr::X3, Gpr::X4, Gpr::X5, Cond::Ne);
        a.cset(Gpr::X6, Cond::Lt);
        a.cset32(Gpr::X7, Cond::Eq);
    });
    assert_objdump(
        &code,
        &[
            "mul x0, x1, x2",
            "mul w3, w4, w5",
            "smull x6, w7, w8",
            "sdiv x0, x1, x2",
            "udiv w3, w4, w5",
            "msub x0, x1, x2, x3",
            "lsl x0, x1, #5",
            "lsr x2, x3, #48",
            "asr x4, x5, #7",
            "ror x6, x7, #0x20",
            "lsl w8, w9, #3",
            "lsl x0, x1, x2",
            "lsr x3, x4, x5",
            "asr w6, w7, w8",
            "uxtb w0, w1",
            "uxth w2, w3",
            "sxtw x4, w5",
            "ubfx x6, x7, #8, #12",
            "sbfx w8, w9, #4, #8",
            "cmp x0, x1",
            "cmp w2, #0xa",
            "cmn x3, x4",
            "cmn x5, #0x1",
            "tst x6, x7",
            "tst x8, #0xff",
            "csel x0, x1, x2, ge",
            "csinc x3, x4, x5, ne",
            "cset x6, lt",
            "cset w7, eq",
        ],
    );
}

#[test]
fn objdump_cross_check_memory_and_pair() {
    let code = encode_bytes(|a| {
        a.ldr(Gpr::X0, Mem::disp(Gpr::X1, 16));
        a.str(Gpr::X2, Mem::disp(Gpr::Sp, 24));
        a.ldr32(Gpr::X3, Mem::disp(Gpr::X4, 12));
        a.str32(Gpr::X5, Mem::base(Gpr::X6));
        a.ldrh(Gpr::X7, Mem::disp(Gpr::X8, 6));
        a.strh(Gpr::X9, Mem::disp(Gpr::X10, 4));
        a.ldrb(Gpr::X11, Mem::disp(Gpr::X12, 3));
        a.strb(Gpr::X13, Mem::disp(Gpr::X14, 1));
        a.ldrsw(Gpr::X0, Mem::disp(Gpr::X1, 8));
        a.ldrsb(Gpr::X2, Mem::disp(Gpr::X3, 5));
        a.ldrsh(Gpr::X4, Mem::disp(Gpr::X5, 2));
        a.ldur(Gpr::X0, Gpr::X29, -8);
        a.stur(Gpr::X1, Gpr::X29, -16);
        a.ldur32(Gpr::X2, Gpr::X29, -4);
        a.stur32(Gpr::X3, Gpr::X29, -12);
        a.ldr(Gpr::X0, Mem::indexed(Gpr::X1, Gpr::X2, true));
        a.str32(
            Gpr::X3,
            Mem::indexed_ext(Gpr::X4, Gpr::X5, IndexExtend::Sxtw, true),
        );
        a.ldrh(
            Gpr::X6,
            Mem::indexed_ext(Gpr::X7, Gpr::X8, IndexExtend::Uxtw, true),
        );
        a.ldrb(Gpr::X9, Mem::indexed(Gpr::X10, Gpr::X11, false));
        a.ldr_f64(Fpr::D0, Mem::disp(Gpr::X1, 8));
        a.str_f64(Fpr::D1, Mem::disp(Gpr::X29, -24));
        a.stp(Gpr::X29, Gpr::X30, Gpr::Sp, -16, PairMode::PreIndex);
        a.stp(Gpr::X19, Gpr::X20, Gpr::Sp, 16, PairMode::Offset);
        a.ldp(Gpr::X29, Gpr::X30, Gpr::Sp, 16, PairMode::PostIndex);
        a.stp_f64(Fpr::D8, Fpr::D9, Gpr::Sp, -16, PairMode::PreIndex);
        a.ldp_f64(Fpr::D8, Fpr::D9, Gpr::Sp, 16, PairMode::PostIndex);
    });
    assert_objdump(
        &code,
        &[
            "ldr x0, [x1, #0x10]",
            "str x2, [sp, #0x18]",
            "ldr w3, [x4, #0xc]",
            "str w5, [x6]",
            "ldrh w7, [x8, #0x6]",
            "strh w9, [x10, #0x4]",
            "ldrb w11, [x12, #0x3]",
            "strb w13, [x14, #0x1]",
            "ldrsw x0, [x1, #0x8]",
            "ldrsb x2, [x3, #0x5]",
            "ldrsh x4, [x5, #0x2]",
            "ldur x0, [x29, #-0x8]",
            "stur x1, [x29, #-0x10]",
            "ldur w2, [x29, #-0x4]",
            "stur w3, [x29, #-0xc]",
            "ldr x0, [x1, x2, lsl #3]",
            "str w3, [x4, w5, sxtw #2]",
            "ldrh w6, [x7, w8, uxtw #1]",
            "ldrb w9, [x10, x11]",
            "ldr d0, [x1, #0x8]",
            "stur d1, [x29, #-0x18]",
            "stp x29, x30, [sp, #-0x10]!",
            "stp x19, x20, [sp, #0x10]",
            "ldp x29, x30, [sp], #0x10",
            "stp d8, d9, [sp, #-0x10]!",
            "ldp d8, d9, [sp], #0x10",
        ],
    );
}

#[test]
fn objdump_cross_check_control_flow_and_fp() {
    let code = encode_bytes(|a| {
        let target = a.new_label();
        a.b(target);
        a.bl(target);
        a.b_cond(Cond::Eq, target);
        a.b_cond(Cond::Vs, target);
        a.cbz(Gpr::X0, target);
        a.cbnz(Gpr::X1, target);
        a.tbz(Gpr::X2, 63, target);
        a.tbnz(Gpr::X3, 0, target);
        a.bind(target).unwrap();
        assert_eq!(a.offset(), 0x20);
        a.br(Gpr::X16);
        a.blr(Gpr::X17);
        a.ret();
        a.brk(1);
        a.nop();
        // Scalar f64 operations
        a.fmov_dd(Fpr::D0, Fpr::D1);
        a.fmov_dg(Fpr::D2, Gpr::X3);
        a.fmov_gd(Gpr::X4, Fpr::D5);
        a.fadd(Fpr::D0, Fpr::D1, Fpr::D2);
        a.fsub(Fpr::D3, Fpr::D4, Fpr::D5);
        a.fmul(Fpr::D6, Fpr::D7, Fpr::D8);
        a.fdiv(Fpr::D9, Fpr::D10, Fpr::D11);
        a.fneg(Fpr::D12, Fpr::D13);
        a.fabs(Fpr::D14, Fpr::D15);
        a.fsqrt(Fpr::D16, Fpr::D17);
        a.fcmp(Fpr::D0, Fpr::D1);
        a.fcmp_zero(Fpr::D2);
        a.scvtf_64(Fpr::D0, Gpr::X1);
        a.scvtf_32(Fpr::D2, Gpr::X3);
        a.ucvtf_64(Fpr::D4, Gpr::X5);
        a.ucvtf_32(Fpr::D6, Gpr::X7);
        a.fcvtzs_64(Gpr::X8, Fpr::D9);
        a.fcvtzs_32(Gpr::X10, Fpr::D11);
        a.fcvtzu_64(Gpr::X12, Fpr::D13);
        a.fcvtzu_32(Gpr::X14, Fpr::D15);
        a.frintm(Fpr::D0, Fpr::D1);
        a.frintp(Fpr::D2, Fpr::D3);
        a.frintz(Fpr::D4, Fpr::D5);
    });
    assert_objdump(
        &code,
        &[
            "b 0x20",
            "bl 0x20",
            "b.eq 0x20",
            "b.vs 0x20",
            "cbz x0, 0x20",
            "cbnz x1, 0x20",
            "tbz x2, #0x3f, 0x20",
            "tbnz w3, #0x0, 0x20",
            "br x16",
            "blr x17",
            "ret",
            "brk #0x1",
            "nop",
            "fmov d0, d1",
            "fmov d2, x3",
            "fmov x4, d5",
            "fadd d0, d1, d2",
            "fsub d3, d4, d5",
            "fmul d6, d7, d8",
            "fdiv d9, d10, d11",
            "fneg d12, d13",
            "fabs d14, d15",
            "fsqrt d16, d17",
            "fcmp d0, d1",
            "fcmp d2, #0.0",
            "scvtf d0, x1",
            "scvtf d2, w3",
            "ucvtf d4, x5",
            "ucvtf d6, w7",
            "fcvtzs x8, d9",
            "fcvtzs w10, d11",
            "fcvtzu x12, d13",
            "fcvtzu w14, d15",
            "frintm d0, d1",
            "frintp d2, d3",
            "frintz d4, d5",
        ],
    );
}

#[test]
fn objdump_cross_check_all_conds_and_macro_asm() {
    let conds = [
        (Cond::Eq, "eq"),
        (Cond::Ne, "ne"),
        (Cond::Cs, "hs"),
        (Cond::Cc, "lo"),
        (Cond::Mi, "mi"),
        (Cond::Pl, "pl"),
        (Cond::Vs, "vs"),
        (Cond::Vc, "vc"),
        (Cond::Hi, "hi"),
        (Cond::Ls, "ls"),
        (Cond::Ge, "ge"),
        (Cond::Lt, "lt"),
        (Cond::Gt, "gt"),
        (Cond::Le, "le"),
    ];
    let mut expected = Vec::new();
    let code = encode_bytes(|a| {
        let end = a.new_label();
        for (cond, name) in conds {
            a.cset(Gpr::X0, cond);
            expected.push(format!("cset x0, {name}"));
            a.csel(Gpr::X1, Gpr::X2, Gpr::X3, cond);
            expected.push(format!("csel x1, x2, x3, {name}"));
            a.b_cond(cond, end);
            // 14 * 3 * 4 = 168 = 0xa8.
            expected.push(format!("b.{name} 0xa8"));
        }
        a.bind(end).unwrap();
        assert_eq!(a.offset(), 0xA8);
        a.ret();
        expected.push("ret".to_owned());
    });
    let expected_refs: Vec<&str> = expected.iter().map(String::as_str).collect();
    assert_objdump(&code, &expected_refs);

    // Cross-check the complete AArch64MacroAssembler `emit_add_boxed` sequence via llvm-objdump.
    let mut masm = crate::macro_asm::AArch64MacroAssembler::new();
    crate::macro_asm::tests::emit_add_boxed(&mut masm).unwrap();
    let boxed_code = masm.finish().unwrap();
    if let Some(insns) = disassemble_with_llvm_objdump(&boxed_code) {
        assert_eq!(insns.len(), boxed_code.len() / 4);
        assert_eq!(
            insns.first().map(String::as_str),
            Some("stp x29, x30, [sp, #-0x10]!")
        );
        assert_eq!(insns.last().map(String::as_str), Some("ret"));
    }
}

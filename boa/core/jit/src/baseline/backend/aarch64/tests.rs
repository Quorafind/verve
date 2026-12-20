//! Offline `AArch64` T1 codegen and `llvm-objdump` disassembly verification tests (J6-6).
//!
//! These tests execute on any host (including x86-64 Windows/Linux) so every `AArch64` T1
//! trampoline, baseline compiler template, and `CacheIR` IC stub is verified against LLVM's
//! authoritative A64 disassembler without requiring `AArch64` hardware.

use std::io::ErrorKind;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use boa_heap::CellPtr;
use boa_jit_abi::{ElementsKind, InstanceType};
use boa_masm::Assembler;
use boa_masm::aarch64::{AArch64, Gpr};
use boa_masm::exec::UnwindSpec;
use boa_parser::Source;

use boa_core::Context;
use boa_core::builtins::function::OrdinaryFunction;
use boa_core::vm::cache_ir::{CacheIrStub, CacheIrWriter, FastStub, IcKind, ValueId};

use super::super::super::compiler::compile_baseline_bytes;
use super::super::super::ic_stubs::compile_stub_bytes;
use super::{
    AARCH64_T1_FRAME_BYTES, AArch64Backend, AArch64StubBackend, REG_JS_FP, emit_cmp32_imm_any,
    emit_ldr32_disp, emit_ldr64_disp, emit_ldrb_disp, emit_orr32_mask, emit_str64_disp,
    emit_trampoline_bytes, emit_tst32_mask,
};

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

fn wrap_elf64_aarch64(code: &[u8]) -> Vec<u8> {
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
    out.extend_from_slice(&183_u16.to_le_bytes()); // EM_AARCH64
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
    push_shdr(&mut out, 1, 1, 0x6, code_off, code_len, 4);
    push_shdr(&mut out, 7, 3, 0, shstr_off, shstr_len, 1);
    out
}

struct TempFileGuard(PathBuf);

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        drop(std::fs::remove_file(&self.0));
    }
}

fn disassemble_a64(code: &[u8]) -> Option<Vec<String>> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    assert!(!code.is_empty(), "empty AArch64 code buffer");
    assert_eq!(code.len() % 4, 0, "AArch64 code must be 4-byte aligned");
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("boa_t1_a64_{}_{id}.o", std::process::id()));
    let _guard = TempFileGuard(path.clone());
    std::fs::write(&path, wrap_elf64_aarch64(code)).unwrap();

    let output = match Command::new("llvm-objdump")
        .args(["-d", "--no-show-raw-insn"])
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
            "invalid AArch64 instruction in disassembly: {line}"
        );
        let text = rest.split("//").next().unwrap_or(rest);
        let text = text.split('<').next().unwrap_or(text);
        let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if !normalized.is_empty() {
            insns.push(normalized);
        }
    }
    assert_eq!(insns.len(), code.len() / 4);
    Some(insns)
}

#[test]
fn a64_trampoline_disassembly_and_stack_balance() {
    let bytes = emit_trampoline_bytes().expect("trampoline encodes cleanly");
    assert_eq!(bytes.len(), 14 * 4);
    if let Some(insns) = disassemble_a64(&bytes) {
        assert_eq!(
            insns,
            vec![
                "stp x29, x30, [sp, #-0x10]!",
                "mov x29, sp",
                "stp x19, x20, [sp, #-0x10]!",
                "stp x21, x22, [sp, #-0x10]!",
                "mov x9, x0",
                "mov x0, x1",
                "mov x19, x2",
                "mov x20, x3",
                "ldr x21, [x19, #0x8]",
                "blr x9",
                "ldp x21, x22, [sp], #0x10",
                "ldp x19, x20, [sp], #0x10",
                "ldp x29, x30, [sp], #0x10",
                "ret",
            ]
        );
    }
}

#[test]
fn a64_baseline_compiler_all_inline_templates_disassemble_cleanly() {
    let mut ctx = Context::default();
    let fn_val = ctx
        .eval(Source::from_bytes(
            r#"
            function kitchenSink(a, b, o, arr) {
                let s = (a + b) - (a * b) + (a / 2.5) + (a % 7);
                let bits = ((a & b) | (a ^ 3)) + ((a << 2) >> 1) + (b >>> 1);
                let un = (-a) + (~b) + (!o ? 1 : 0);
                let cmp = (a < b) && (a <= b) || (a > b) || (a >= b) || (a === b) || (a !== b);
                let nullish = (o ?? a) || (o ? o.x : 0);
                for (let i = 0; i < 10; i++) {
                    s += arr[i];
                    arr[i] = i;
                    o.x = i;
                    switch (i) {
                        case 1: s += 1; break;
                        case 2: s += 2; break;
                        default: s += 3; break;
                    }
                }
                return s + bits + un + (cmp ? 1 : 0) + nullish + o.x + arr.length;
            }
            kitchenSink
            "#,
        ))
        .expect("function parses and evaluates");

    let obj = fn_val.as_object().expect("function object");
    let of = obj
        .downcast_ref::<OrdinaryFunction>()
        .expect("OrdinaryFunction");
    let cb = of.codeblock();
    let string_consts: Vec<Option<boa_jit_abi::RawValue>> = cb
        .constants
        .iter()
        .map(|c| match c {
            boa_core::vm::Constant::String(s) => ctx.intern_perm_latin1_string(s),
            _ => None,
        })
        .collect();

    let (bytes, pc_map) = compile_baseline_bytes::<AArch64Backend>(cb, &string_consts, usize::MAX)
        .expect("AArch64 T1 compile");
    assert_eq!(bytes.len() % 4, 0);
    assert!(!pc_map.is_empty());
    for pair in pc_map.windows(2) {
        assert!(pair[0].0 < pair[1].0, "bytecode PCs must strictly increase");
        assert!(
            pair[0].1 <= pair[1].1 && pair[0].1 % 4 == 0 && pair[1].1 % 4 == 0,
            "native offsets must be monotonic and 4-byte aligned"
        );
    }
    UnwindSpec::for_aarch64_fixed_prologue(AARCH64_T1_FRAME_BYTES)
        .validate()
        .expect("AArch64 T1 prologue matches UnwindSpec");

    if let Some(insns) = disassemble_a64(&bytes) {
        assert_eq!(insns[0], "stp x29, x30, [sp, #-0x10]!");
        assert_eq!(insns[1], "mov x29, sp");
        assert!(insns[2].starts_with("cbz x0, "), "got {}", insns[2]);
        assert_eq!(insns[3], "br x0");
        assert_eq!(insns[insns.len() - 2], "ldp x29, x30, [sp], #0x10");
        assert_eq!(insns[insns.len() - 1], "ret");

        let joined = insns.join("\n");
        for needle in [
            "smull ", "sdiv ", "msub ", "fadd ", "fdiv ", "fcmp ", "scvtf ", "subs ", "blr ",
            "and ", "orr ", "eor ", "lsl ", "asr ", "lsr ",
        ] {
            assert!(
                joined.contains(needle),
                "expected `{needle}` in AArch64 T1 output"
            );
        }
    }
}

#[test]
fn a64_ic_stubs_leaf_and_generic_disassemble_cleanly() {
    let ctx = Context::default();
    let dummy_cell = ctx.global_object().cell_ptr();
    let dummy_table = 0x1_0000_0000_usize;

    let mut leaf_stubs: Vec<(&str, CacheIrStub)> = Vec::new();
    // 1. OwnFixedLoad
    {
        let mut w = CacheIrWriter::new(1);
        let obj = w.guard_to_object(ValueId(0));
        w.guard_shape(obj, dummy_cell);
        let v = w.load_fixed_slot(obj, 2);
        w.return_value(v);
        let (ops, fields) = w.finish();
        let stub = CacheIrStub::new(IcKind::GetNamed, ops, fields).unwrap();
        assert!(matches!(stub.fast, FastStub::OwnFixedLoad { .. }));
        leaf_stubs.push(("OwnFixedLoad", stub));
    }
    // 2. OwnDynamicLoad
    {
        let mut w = CacheIrWriter::new(1);
        let obj = w.guard_to_object(ValueId(0));
        w.guard_shape(obj, dummy_cell);
        let v = w.load_dynamic_slot(obj, 1);
        w.return_value(v);
        let (ops, fields) = w.finish();
        let stub = CacheIrStub::new(IcKind::GetNamed, ops, fields).unwrap();
        assert!(matches!(stub.fast, FastStub::OwnDynamicLoad { .. }));
        leaf_stubs.push(("OwnDynamicLoad", stub));
    }
    // 3. ProtoLoad (in-object and dynamic)
    for in_obj in [true, false] {
        let mut w = CacheIrWriter::new(1);
        let obj = w.guard_to_object(ValueId(0));
        w.guard_shape(obj, dummy_cell);
        w.guard_validity(dummy_cell);
        let v = if in_obj {
            w.load_proto_fixed_slot(dummy_cell, 0)
        } else {
            w.load_proto_dynamic_slot(dummy_cell, 3)
        };
        w.return_value(v);
        let (ops, fields) = w.finish();
        let stub = CacheIrStub::new(IcKind::GetNamed, ops, fields).unwrap();
        assert!(matches!(stub.fast, FastStub::ProtoLoad { .. }));
        leaf_stubs.push((if in_obj { "ProtoFixed" } else { "ProtoDyn" }, stub));
    }
    // 4. ArrayLength
    {
        let mut w = CacheIrWriter::new(1);
        let obj = w.guard_to_object(ValueId(0));
        w.guard_is_array(obj);
        let v = w.load_array_length(obj);
        w.return_value(v);
        let (ops, fields) = w.finish();
        let stub = CacheIrStub::new(IcKind::GetNamed, ops, fields).unwrap();
        assert!(matches!(stub.fast, FastStub::ArrayLength));
        leaf_stubs.push(("ArrayLength", stub));
    }
    // 5. StringLength
    {
        let mut w = CacheIrWriter::new(1);
        let s = w.guard_is_string(ValueId(0));
        let v = w.load_string_length(s);
        w.return_value(v);
        let (ops, fields) = w.finish();
        let stub = CacheIrStub::new(IcKind::GetNamed, ops, fields).unwrap();
        assert!(matches!(stub.fast, FastStub::StringLength));
        leaf_stubs.push(("StringLength", stub));
    }
    // 6. StringChar
    {
        let mut w = CacheIrWriter::new(2);
        let s = w.guard_is_string(ValueId(0));
        let idx = w.guard_is_int32(ValueId(1));
        let v = w.load_string_char(s, idx);
        w.return_value(v);
        let (ops, fields) = w.finish();
        let stub = CacheIrStub::new(IcKind::GetKeyed, ops, fields).unwrap();
        assert!(matches!(stub.fast, FastStub::StringChar));
        leaf_stubs.push(("StringChar", stub));
    }
    // 7. DenseElementLoad
    {
        let mut w = CacheIrWriter::new(2);
        let obj = w.guard_to_object(ValueId(0));
        w.guard_is_array(obj);
        let idx = w.guard_is_int32(ValueId(1));
        let v = w.load_dense_element(obj, idx);
        w.return_value(v);
        let (ops, fields) = w.finish();
        let stub = CacheIrStub::new(IcKind::GetKeyed, ops, fields).unwrap();
        assert!(matches!(stub.fast, FastStub::DenseElementLoad));
        leaf_stubs.push(("DenseElementLoad", stub));
    }

    for (name, stub) in &leaf_stubs {
        let bytes = compile_stub_bytes::<AArch64StubBackend>(stub, dummy_table)
            .unwrap_or_else(|| panic!("leaf stub {name} must compile"));
        if let Some(insns) = disassemble_a64(&bytes) {
            assert!(
                !insns.iter().any(|i| i.contains("sp")),
                "leaf stub {name} must not allocate a stack frame: {insns:?}"
            );
            assert_eq!(insns.last().map(String::as_str), Some("ret"));
        }
    }

    // Generic stubs covering StoreFixedSlot, StoreDynamicSlot, StoreDenseElement, and extra guards.
    let generic_stubs = [
        build_store_fixed_stub(dummy_cell),
        build_store_dynamic_stub(dummy_cell),
        build_store_dense_stub(),
        build_misc_guards_stub(dummy_cell),
    ];
    for (idx, stub) in generic_stubs.iter().enumerate() {
        let bytes = compile_stub_bytes::<AArch64StubBackend>(stub, dummy_table)
            .unwrap_or_else(|| panic!("generic stub #{idx} must compile"));
        if let Some(insns) = disassemble_a64(&bytes) {
            assert_eq!(insns[0], "stp x29, x30, [sp, #-0x10]!");
            assert_eq!(insns[1], "mov x29, sp");
            assert_eq!(insns[2], "sub sp, sp, #0x90");
            assert!(
                insns.iter().any(|i| i == "add sp, sp, #0x90"),
                "generic stub #{idx} missing sp restore"
            );
            assert!(
                insns.iter().any(|i| i == "ldp x29, x30, [sp], #0x10"),
                "generic stub #{idx} missing frame pop"
            );
            assert_eq!(insns.last().map(String::as_str), Some("ret"));
            if idx < 3 {
                assert!(
                    insns.iter().any(|i| i == "blr x16"),
                    "store stub #{idx} missing write-barrier call"
                );
            }
        }
    }
}

fn build_store_fixed_stub(shape: CellPtr) -> CacheIrStub {
    let mut w = CacheIrWriter::new(2);
    let obj = w.guard_to_object(ValueId(0));
    w.guard_shape(obj, shape);
    w.guard_not_prototype_or_watched(obj);
    w.store_fixed_slot(obj, 1, ValueId(1));
    w.return_unit();
    let (ops, fields) = w.finish();
    CacheIrStub::new(IcKind::SetNamed, ops, fields).unwrap()
}

fn build_store_dynamic_stub(shape: CellPtr) -> CacheIrStub {
    let mut w = CacheIrWriter::new(2);
    let obj = w.guard_to_object(ValueId(0));
    w.guard_shape(obj, shape);
    w.store_dynamic_slot(obj, 4, ValueId(1));
    w.return_unit();
    let (ops, fields) = w.finish();
    CacheIrStub::new(IcKind::SetNamed, ops, fields).unwrap()
}

fn build_store_dense_stub() -> CacheIrStub {
    let mut w = CacheIrWriter::new(3);
    let obj = w.guard_to_object(ValueId(0));
    w.guard_is_array(obj);
    let idx = w.guard_is_int32(ValueId(1));
    w.store_dense_element(obj, idx, ValueId(2));
    w.return_unit();
    let (ops, fields) = w.finish();
    CacheIrStub::new(IcKind::SetKeyed, ops, fields).unwrap()
}

fn build_misc_guards_stub(cell: CellPtr) -> CacheIrStub {
    let mut w = CacheIrWriter::new(1);
    let obj = w.guard_to_object(ValueId(0));
    w.guard_instance_type(obj, InstanceType::Array);
    w.guard_elements_kind(obj, ElementsKind::PackedAny);
    w.guard_validity(cell);
    let u = w.load_undefined();
    w.guard_is_null_or_undefined(u);
    w.return_value(u);
    let (ops, fields) = w.finish();
    CacheIrStub::new(IcKind::GetNamed, ops, fields).unwrap()
}

#[test]
fn a64_large_displacement_and_mask_helpers_disassemble_cleanly() {
    let mut asm = Assembler::<AArch64>::new();
    // Beyond 12-bit scaled offset limits for 64-bit (> 32760), 32-bit (> 16380), 8-bit (> 4095),
    // and negative displacements (< -256).
    emit_ldr64_disp(&mut asm, Gpr::X0, REG_JS_FP, 4096 * 8);
    emit_str64_disp(&mut asm, Gpr::X0, REG_JS_FP, 65_536 * 8);
    emit_ldr64_disp(&mut asm, Gpr::X1, REG_JS_FP, -1024);
    emit_ldr32_disp(&mut asm, Gpr::X2, REG_JS_FP, 20_000);
    emit_ldrb_disp(&mut asm, Gpr::X3, REG_JS_FP, 8_192);
    // Non-encodable add/sub immediate and non-bitmask logical immediate fallbacks.
    emit_cmp32_imm_any(&mut asm, Gpr::X4, 0x1_2345);
    emit_tst32_mask(&mut asm, Gpr::X5, 0x0005_000A);
    emit_orr32_mask(&mut asm, Gpr::X6, Gpr::X6, 0x0005_000A);
    asm.ret();

    let bytes = asm.finish().expect("helper sequences encode");
    if let Some(insns) = disassemble_a64(&bytes) {
        assert_eq!(insns.last().map(String::as_str), Some("ret"));
        assert!(insns.iter().any(|i| i == "add x16, x20, x16"));
    }
}

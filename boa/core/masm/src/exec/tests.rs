use std::rc::Rc;

use super::unwind::{build_unwind_image, encode_unwind_info};
use super::{CodeLimits, ExecError, ExecRegion, LiveCode, UnwindSpec, fail_next_map_for_test};

#[test]
fn unwind_info_bytes_match_microsoft_x64_spec() {
    // frame_bytes = 0 -> push rbp (off 1) + mov rbp, rsp (off 4), count = 2 (already even).
    let info0 = encode_unwind_info(UnwindSpec::for_x64_fixed_prologue(0)).unwrap();
    assert_eq!(
        info0,
        [
            0x01, 0x04, 0x02, 0x05, // ver=1, prolog=4, count=2, frame=RBP(5)
            0x04, 0x03, // off=4, UWOP_SET_FPREG(3), info=0
            0x01, 0x50, // off=1, UWOP_PUSH_NONVOL(0), info=5(RBP)
        ]
    );

    // frame_bytes = 32 -> UWOP_ALLOC_SMALL (info = 32/8 - 1 = 3), count = 3 + 1 pad slot.
    let info32 = encode_unwind_info(UnwindSpec::for_x64_fixed_prologue(32)).unwrap();
    assert_eq!(
        info32,
        [
            0x01, 0x08, 0x03, 0x05, // ver=1, prolog=8, count=3, frame=RBP(5)
            0x08, 0x32, // off=8, UWOP_ALLOC_SMALL(2), info=3
            0x04, 0x03, // off=4, UWOP_SET_FPREG(3)
            0x01, 0x50, // off=1, UWOP_PUSH_NONVOL(0), info=5
            0x00, 0x00, // even-count alignment padding
        ]
    );

    // frame_bytes = 128 -> sub rsp, imm32 (prolog=11), max UWOP_ALLOC_SMALL (info = 15).
    let info128 = encode_unwind_info(UnwindSpec::for_x64_fixed_prologue(128)).unwrap();
    assert_eq!(info128[1], 11);
    assert_eq!(info128[2], 3);
    assert_eq!(&info128[4..6], &[11, 0xF2]);

    // frame_bytes = 256 -> UWOP_ALLOC_LARGE (info = 0, scaled by 8 -> 32 = 0x0020), count = 4.
    let info256 = encode_unwind_info(UnwindSpec::for_x64_fixed_prologue(256)).unwrap();
    assert_eq!(info256.len(), 12);
    assert_eq!(info256[1], 11);
    assert_eq!(info256[2], 4);
    assert_eq!(&info256[4..8], &[11, 0x01, 0x20, 0x00]);

    // frame_bytes = 600_000 -> UWOP_ALLOC_LARGE (info = 1, unscaled u32), count = 5 + 1 pad.
    let info_huge = encode_unwind_info(UnwindSpec::for_x64_fixed_prologue(600_000)).unwrap();
    assert_eq!(info_huge[2], 5);
    assert_eq!(info_huge.len(), 4 + 6 * 2);
    assert_eq!(&info_huge[4..6], &[11, 0x11]);
    assert_eq!(&info_huge[6..10], &600_000_u32.to_le_bytes());

    // Invalid x64 specs fail validation.
    let unaligned = UnwindSpec {
        prologue_size: 8,
        stack_alloc: 12,
        saved_rbp: true,
    };
    assert_eq!(
        unaligned.validate_x64(),
        Err(ExecError::UnwindRegisterFailed)
    );

    let too_short = UnwindSpec {
        prologue_size: 2,
        stack_alloc: 0,
        saved_rbp: true,
    };
    assert_eq!(
        too_short.validate_x64(),
        Err(ExecError::UnwindRegisterFailed)
    );

    // Image layout aligns UNWIND_INFO and RUNTIME_FUNCTION to 4 bytes.
    let (image, rt_off) =
        build_unwind_image(&[0xC3], UnwindSpec::for_x64_fixed_prologue(0)).unwrap();
    assert_eq!(rt_off % 4, 0);
    assert_eq!(image.len(), rt_off + 12);
    assert_eq!(&image[rt_off..rt_off + 4], &0_u32.to_le_bytes());
    assert_eq!(&image[rt_off + 4..rt_off + 8], &1_u32.to_le_bytes());
    assert_eq!(&image[rt_off + 8..rt_off + 12], &4_u32.to_le_bytes());
}

#[test]
fn unwind_spec_aarch64_validation() {
    let spec0 = UnwindSpec::for_aarch64_fixed_prologue(0);
    assert_eq!(spec0.prologue_size, 8);
    assert_eq!(spec0.stack_alloc, 0);
    assert!(spec0.validate_aarch64().is_ok());

    let spec32 = UnwindSpec::for_aarch64_fixed_prologue(32);
    assert_eq!(spec32.prologue_size, 12);
    assert_eq!(spec32.stack_alloc, 32);
    assert!(spec32.validate_aarch64().is_ok());

    let unaligned_stack = UnwindSpec {
        prologue_size: 12,
        stack_alloc: 8,
        saved_rbp: true,
    };
    assert_eq!(
        unaligned_stack.validate_aarch64(),
        Err(ExecError::UnwindRegisterFailed)
    );

    let unaligned_insn = UnwindSpec {
        prologue_size: 10,
        stack_alloc: 16,
        saved_rbp: true,
    };
    assert_eq!(
        unaligned_insn.validate_aarch64(),
        Err(ExecError::UnwindRegisterFailed)
    );

    let too_short = UnwindSpec {
        prologue_size: 8,
        stack_alloc: 16,
        saved_rbp: true,
    };
    assert_eq!(
        too_short.validate_aarch64(),
        Err(ExecError::UnwindRegisterFailed)
    );
}

#[test]
fn exec_region_limits_and_errors() {
    let page = region::page::size();
    let live = Rc::new(LiveCode::new(CodeLimits {
        max_live_bytes: page,
        max_total_bytes: page * 2,
    }));

    assert_eq!(
        ExecRegion::new(&[], &live, None).unwrap_err(),
        ExecError::EmptyCode
    );

    fail_next_map_for_test(true);
    assert!(matches!(
        ExecRegion::new(&[0xC3], &live, None),
        Err(ExecError::MapFailed(_))
    ));
    assert_eq!(live.live_bytes(), 0);
    assert_eq!(live.total_bytes(), 0);
    assert_eq!(live.regions(), 0);

    // First mapping succeeds and consumes 1 page.
    let r1 = ExecRegion::new(&[0xC3], &live, None).unwrap();
    assert_eq!(r1.code_len(), 1);
    assert_eq!(r1.mapped_len(), page);
    assert_eq!(live.live_bytes(), page);
    assert_eq!(live.total_bytes(), page);
    assert_eq!(live.regions(), 1);

    // Second concurrent mapping exceeds `max_live_bytes`.
    assert_eq!(
        ExecRegion::new(&[0xC3], &live, None).unwrap_err(),
        ExecError::LimitExceeded
    );

    // Dropping `r1` restores live budget, allowing a second mapping within `max_total_bytes`.
    drop(r1);
    assert_eq!(live.live_bytes(), 0);
    assert_eq!(live.total_bytes(), page);
    assert_eq!(live.regions(), 0);

    let r2 = ExecRegion::new(&[0xC3], &live, None).unwrap();
    assert_eq!(live.live_bytes(), page);
    assert_eq!(live.total_bytes(), page * 2);
    drop(r2);
    assert_eq!(live.live_bytes(), 0);
    assert_eq!(live.regions(), 0);

    // Third mapping exceeds cumulative `max_total_bytes`.
    assert_eq!(
        ExecRegion::new(&[0xC3], &live, None).unwrap_err(),
        ExecError::LimitExceeded
    );
}

#[cfg(target_arch = "x86_64")]
mod native_x64 {
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use boa_jit_abi::{JitContext, RawValue, RuntimeFn, ValueTag};

    use crate::exec::{ExecRegion, LiveCode, UnwindSpec};
    use crate::macro_asm::tests::emit_add_boxed;
    use crate::macro_asm::{
        BaseMem, BlindingMode, IntCond, MacroAssembler, TagCond, X64MacroAssembler, X64Regs,
    };

    fn map_code(code: &[u8], live: &Rc<LiveCode>, unwind: Option<UnwindSpec>) -> ExecRegion {
        ExecRegion::new(code, live, unwind).unwrap()
    }

    #[test]
    fn unwind_registration_and_prologue_execution() {
        let live = Rc::new(LiveCode::unlimited());
        for frame_bytes in [0_u32, 32, 128, 256] {
            let mut m = X64MacroAssembler::new();
            m.emit_fixed_prologue(frame_bytes);
            m.load_imm64(X64Regs::ACC, u64::from(frame_bytes) + 7);
            m.emit_fixed_epilogue(frame_bytes);
            let code = m.finish().unwrap();

            let spec = UnwindSpec::for_fixed_prologue(frame_bytes);
            let region = map_code(&code, &live, Some(spec));
            #[cfg(windows)]
            assert!(region.has_unwind());
            assert_eq!(live.regions(), 1);

            // SAFETY: `region` contains a valid C-ABI function `() -> u64`.
            let func: extern "C" fn() -> u64 = unsafe { core::mem::transmute(region.as_ptr()) };
            assert_eq!(func(), u64::from(frame_bytes) + 7);
            drop(region);
            assert_eq!(live.live_bytes(), 0);
            assert_eq!(live.regions(), 0);
        }
    }

    fn all_nan_boxed_samples() -> [RawValue; 19] {
        let ptr_addr = 0x0000_1234_5678_9AB0_usize;
        [
            RawValue::from_f64(0.0),
            RawValue::from_f64(-0.0),
            RawValue::from_f64(1.5),
            RawValue::from_f64(-42.25),
            RawValue::from_f64(f64::INFINITY),
            RawValue::from_f64(f64::NEG_INFINITY),
            RawValue::NAN,
            RawValue::from_i32(0),
            RawValue::from_i32(i32::MIN),
            RawValue::from_i32(i32::MAX),
            RawValue::FALSE,
            RawValue::TRUE,
            RawValue::NULL,
            RawValue::UNDEFINED,
            RawValue::HOLE,
            RawValue::from_object_addr(ptr_addr).unwrap(),
            RawValue::from_string_addr(ptr_addr).unwrap(),
            RawValue::from_symbol_addr(ptr_addr).unwrap(),
            RawValue::from_bigint_addr(ptr_addr).unwrap(),
        ]
    }

    #[test]
    fn nan_boxing_branch_tag_covers_all_tags() {
        let live = Rc::new(LiveCode::unlimited());
        let samples = all_nan_boxed_samples();
        let all_tags = [
            ValueTag::Float64,
            ValueTag::Int32,
            ValueTag::Bool,
            ValueTag::Null,
            ValueTag::Undefined,
            ValueTag::Hole,
            ValueTag::Object,
            ValueTag::String,
            ValueTag::Symbol,
            ValueTag::BigInt,
        ];

        for tag in all_tags {
            for cond in [TagCond::Equal, TagCond::NotEqual] {
                let mut m = X64MacroAssembler::new();
                let taken = m.new_label();
                m.emit_fixed_prologue(0);
                m.branch_tag(X64Regs::ARG0, tag, cond, X64Regs::S0, taken);
                m.load_imm32(X64Regs::ACC, 0);
                m.emit_fixed_epilogue(0);
                m.bind(taken).unwrap();
                m.load_imm32(X64Regs::ACC, 1);
                m.emit_fixed_epilogue(0);

                let region = map_code(
                    &m.finish().unwrap(),
                    &live,
                    Some(UnwindSpec::for_fixed_prologue(0)),
                );
                // SAFETY: `region` contains a valid C-ABI function `(u64) -> u32`.
                let func: extern "C" fn(u64) -> u32 =
                    unsafe { core::mem::transmute(region.as_ptr()) };

                for sample in samples {
                    let expected = match cond {
                        TagCond::Equal => u32::from(sample.tag() == tag),
                        TagCond::NotEqual => u32::from(sample.tag() != tag),
                    };
                    assert_eq!(
                        func(sample.to_bits()),
                        expected,
                        "branch_tag failed for sample={sample:?}, tag={tag:?}, cond={cond:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn nan_boxing_branch_is_double_covers_all_samples() {
        let live = Rc::new(LiveCode::unlimited());
        let samples = all_nan_boxed_samples();
        for cond in [TagCond::Equal, TagCond::NotEqual] {
            let mut m = X64MacroAssembler::new();
            let taken = m.new_label();
            m.emit_fixed_prologue(0);
            m.branch_is_double(X64Regs::ARG0, cond, X64Regs::S0, taken);
            m.load_imm32(X64Regs::ACC, 0);
            m.emit_fixed_epilogue(0);
            m.bind(taken).unwrap();
            m.load_imm32(X64Regs::ACC, 1);
            m.emit_fixed_epilogue(0);

            let region = map_code(&m.finish().unwrap(), &live, None);
            // SAFETY: `region` contains a valid C-ABI function `(u64) -> u32`.
            let func: extern "C" fn(u64) -> u32 = unsafe { core::mem::transmute(region.as_ptr()) };
            for sample in samples {
                let is_double = sample.tag() == ValueTag::Float64;
                let expected = match cond {
                    TagCond::Equal => u32::from(is_double),
                    TagCond::NotEqual => u32::from(!is_double),
                };
                assert_eq!(func(sample.to_bits()), expected);
            }
        }
    }

    #[test]
    fn nan_boxing_box_and_unbox_int32_and_pointer() {
        let live = Rc::new(LiveCode::unlimited());

        // box_int32 (dst != src and dst == src) + unbox_int32.
        let mut m_box = X64MacroAssembler::new();
        m_box.box_int32(X64Regs::ACC, X64Regs::ARG0);
        m_box.ret();
        let r_box = map_code(&m_box.finish().unwrap(), &live, None);
        // SAFETY: `r_box` contains a valid leaf function `(u64) -> u64`.
        let f_box: extern "C" fn(u64) -> u64 = unsafe { core::mem::transmute(r_box.as_ptr()) };

        let mut m_unbox = X64MacroAssembler::new();
        m_unbox.unbox_int32(X64Regs::ACC, X64Regs::ARG0);
        m_unbox.ret();
        let r_unbox = map_code(&m_unbox.finish().unwrap(), &live, None);
        // SAFETY: `r_unbox` contains a valid leaf function `(u64) -> i32`.
        let f_unbox: extern "C" fn(u64) -> i32 = unsafe { core::mem::transmute(r_unbox.as_ptr()) };

        for v in [i32::MIN, -1, 0, 1, 42, i32::MAX] {
            // Pass dirty upper 32 bits to verify zero-extension of low 32 bits.
            let dirty = 0xDEAD_BEEF_0000_0000_u64 | u64::from(v.cast_unsigned());
            let boxed = f_box(dirty);
            assert_eq!(boxed, RawValue::from_i32(v).to_bits());
            assert_eq!(f_unbox(boxed), v);
        }

        // box_object and unbox_pointer (testing in-place `dst == src` path as well).
        let mut m_obj = X64MacroAssembler::new();
        m_obj.move_reg(X64Regs::ACC, X64Regs::ARG0);
        m_obj.box_object(X64Regs::ACC, X64Regs::ACC, X64Regs::S0);
        m_obj.ret();
        let r_obj = map_code(&m_obj.finish().unwrap(), &live, None);
        // SAFETY: `r_obj` contains a valid leaf function `(usize) -> u64`.
        let f_obj: extern "C" fn(usize) -> u64 = unsafe { core::mem::transmute(r_obj.as_ptr()) };

        let mut m_ptr = X64MacroAssembler::new();
        m_ptr.move_reg(X64Regs::ACC, X64Regs::ARG0);
        m_ptr.unbox_pointer(X64Regs::ACC, X64Regs::ACC, X64Regs::S0);
        m_ptr.ret();
        let r_ptr = map_code(&m_ptr.finish().unwrap(), &live, None);
        // SAFETY: `r_ptr` contains a valid leaf function `(u64) -> usize`.
        let f_ptr: extern "C" fn(u64) -> usize = unsafe { core::mem::transmute(r_ptr.as_ptr()) };

        let addr = 0x0000_5678_9ABC_DEF0_usize;
        let boxed_obj = f_obj(addr);
        assert_eq!(
            boxed_obj,
            RawValue::from_object_addr(addr).unwrap().to_bits()
        );
        assert_eq!(f_ptr(boxed_obj), addr);
    }

    #[test]
    fn int32_arithmetic_overflow_and_branch_conditions() {
        let live = Rc::new(LiveCode::unlimited());

        // Returns `Some(sum)` encoded as `(0 << 32) | sum` or `u64::MAX` on overflow.
        let build_ovf = |is_add: bool| {
            let mut m = X64MacroAssembler::new();
            let ovf = m.new_label();
            m.emit_fixed_prologue(0);
            if is_add {
                m.add32_overflow(X64Regs::ACC, X64Regs::ARG0, X64Regs::ARG1, ovf);
            } else {
                m.sub32_overflow(X64Regs::ACC, X64Regs::ARG0, X64Regs::ARG1, ovf);
            }
            m.emit_fixed_epilogue(0);
            m.bind(ovf).unwrap();
            m.load_imm64(X64Regs::ACC, u64::MAX);
            m.emit_fixed_epilogue(0);
            map_code(&m.finish().unwrap(), &live, None)
        };

        let r_add = build_ovf(true);
        // SAFETY: `r_add` contains a valid C-ABI function `(i32, i32) -> u64`.
        let f_add: extern "C" fn(i32, i32) -> u64 = unsafe { core::mem::transmute(r_add.as_ptr()) };
        assert_eq!(f_add(10, 20), 30);
        assert_eq!(f_add(-1, 1), 0);
        assert_eq!(f_add(i32::MAX, 1), u64::MAX);
        assert_eq!(f_add(i32::MIN, -1), u64::MAX);

        let r_sub = build_ovf(false);
        // SAFETY: `r_sub` contains a valid C-ABI function `(i32, i32) -> u64`.
        let f_sub: extern "C" fn(i32, i32) -> u64 = unsafe { core::mem::transmute(r_sub.as_ptr()) };
        assert_eq!(f_sub(30, 10), 20);
        assert_eq!(f_sub(-1, i32::MAX), u64::from(i32::MIN.cast_unsigned()));
        assert_eq!(f_sub(i32::MIN, 1), u64::MAX);
        assert_eq!(f_sub(i32::MAX, -1), u64::MAX);

        let vals = [i32::MIN, -1, 0, 1, i32::MAX];
        for cond in [
            IntCond::Eq,
            IntCond::Ne,
            IntCond::Lt,
            IntCond::Le,
            IntCond::Gt,
            IntCond::Ge,
        ] {
            let mut m = X64MacroAssembler::new();
            let taken = m.new_label();
            m.branch_int32(X64Regs::ARG0, X64Regs::ARG1, cond, taken);
            m.load_imm32(X64Regs::ACC, 0);
            m.ret();
            m.bind(taken).unwrap();
            m.load_imm32(X64Regs::ACC, 1);
            m.ret();
            let r_cmp = map_code(&m.finish().unwrap(), &live, None);
            // SAFETY: `r_cmp` contains a valid leaf function `(i32, i32) -> u32`.
            let f_cmp: extern "C" fn(i32, i32) -> u32 =
                unsafe { core::mem::transmute(r_cmp.as_ptr()) };
            for &a in &vals {
                for &b in &vals {
                    let expected = match cond {
                        IntCond::Eq => a == b,
                        IntCond::Ne => a != b,
                        IntCond::Lt => a < b,
                        IntCond::Le => a <= b,
                        IntCond::Gt => a > b,
                        IntCond::Ge => a >= b,
                    };
                    assert_eq!(f_cmp(a, b), u32::from(expected));
                }
            }
        }
    }

    #[test]
    fn bump_alloc_fast_path_and_slow_overflow() {
        let live = Rc::new(LiveCode::unlimited());

        // Allocate 13 bytes (rounds up to 16). Returns allocated ptr or 0 on overflow.
        let mut m = X64MacroAssembler::new();
        let slow = m.new_label();
        m.emit_fixed_prologue(0);
        m.bump_alloc(X64Regs::ARG0, 13, X64Regs::ACC, X64Regs::S0, slow);
        m.emit_fixed_epilogue(0);
        m.bind(slow).unwrap();
        m.load_imm64(X64Regs::ACC, 0);
        m.emit_fixed_epilogue(0);

        let region = map_code(
            &m.finish().unwrap(),
            &live,
            Some(UnwindSpec::for_fixed_prologue(0)),
        );
        // SAFETY: `region` contains a valid C-ABI function `(*mut JitContext) -> usize`.
        let alloc_fn: extern "C" fn(*mut JitContext) -> usize =
            unsafe { core::mem::transmute(region.as_ptr()) };

        let mut jcx = JitContext::default();
        jcx.bump.cursor = 0x1000;
        jcx.bump.limit = 0x1020;

        // First allocation: 0x1000..0x1010 succeeds.
        assert_eq!(alloc_fn(&raw mut jcx), 0x1000);
        assert_eq!(jcx.bump.cursor, 0x1010);

        // Second allocation: 0x1010..0x1020 hits exact limit and succeeds.
        assert_eq!(alloc_fn(&raw mut jcx), 0x1010);
        assert_eq!(jcx.bump.cursor, 0x1020);

        // Third allocation: overflows -> branches to `slow` without advancing cursor.
        assert_eq!(alloc_fn(&raw mut jcx), 0);
        assert_eq!(jcx.bump.cursor, 0x1020);
    }

    static WB_CALLS: AtomicUsize = AtomicUsize::new(0);
    static WB_LAST_OWNER: AtomicUsize = AtomicUsize::new(0);
    static WB_LAST_VALUE: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn test_add_generic(jcx: *mut JitContext, lhs: u64, rhs: u64) -> u64 {
        assert!(!jcx.is_null());
        lhs.wrapping_add(rhs) ^ 0x55AA
    }

    extern "C" fn test_write_barrier(jcx: *mut JitContext, owner: usize, value: usize) {
        assert!(!jcx.is_null());
        WB_CALLS.fetch_add(1, Ordering::SeqCst);
        WB_LAST_OWNER.store(owner, Ordering::SeqCst);
        WB_LAST_VALUE.store(value, Ordering::SeqCst);
    }

    #[test]
    fn call_runtime_and_write_barrier_dispatch() {
        let live = Rc::new(LiveCode::unlimited());
        let mut table = [0_usize; RuntimeFn::COUNT];
        table[RuntimeFn::AddGeneric.index()] = test_add_generic as *const () as usize;
        table[RuntimeFn::WriteBarrier.index()] = test_write_barrier as *const () as usize;

        let mut jcx = JitContext {
            runtime_table: table.as_ptr() as usize,
            ..JitContext::default()
        };

        // 1. Direct `call_runtime` invoking `AddGeneric`.
        let mut m_call = X64MacroAssembler::new();
        m_call.emit_fixed_prologue(32);
        m_call.store64(BaseMem::disp(X64Regs::FP, -8), X64Regs::JCX);
        m_call.move_reg(X64Regs::JCX, X64Regs::ARG0);
        m_call.call_runtime(X64Regs::JCX, RuntimeFn::AddGeneric, X64Regs::S0);
        m_call.load64(X64Regs::JCX, BaseMem::disp(X64Regs::FP, -8));
        m_call.emit_fixed_epilogue(32);

        let r_call = map_code(
            &m_call.finish().unwrap(),
            &live,
            Some(UnwindSpec::for_fixed_prologue(32)),
        );
        // SAFETY: `r_call` contains a valid C-ABI function `(*mut JitContext, u64, u64) -> u64`.
        let f_call: extern "C" fn(*mut JitContext, u64, u64) -> u64 =
            unsafe { core::mem::transmute(r_call.as_ptr()) };
        assert_eq!(f_call(&raw mut jcx, 0x64, 0x17), 0x7B ^ 0x55AA);

        // 2. `write_barrier` skips when `side_table_base == 0` and dispatches when non-zero.
        let mut m_wb = X64MacroAssembler::new();
        m_wb.emit_fixed_prologue(32);
        m_wb.store64(BaseMem::disp(X64Regs::FP, -8), X64Regs::JCX);
        m_wb.move_reg(X64Regs::JCX, X64Regs::ARG0);
        m_wb.write_barrier(X64Regs::JCX, X64Regs::ARG1, X64Regs::ARG2, X64Regs::S0);
        m_wb.load64(X64Regs::JCX, BaseMem::disp(X64Regs::FP, -8));
        m_wb.emit_fixed_epilogue(32);

        let r_wb = map_code(
            &m_wb.finish().unwrap(),
            &live,
            Some(UnwindSpec::for_fixed_prologue(32)),
        );
        // SAFETY: `r_wb` contains a valid C-ABI function `(*mut JitContext, usize, usize)`.
        let f_wb: extern "C" fn(*mut JitContext, usize, usize) =
            unsafe { core::mem::transmute(r_wb.as_ptr()) };

        WB_CALLS.store(0, Ordering::SeqCst);
        jcx.side_table_base = 0;
        f_wb(&raw mut jcx, 0xAAAA, 0xBBBB);
        assert_eq!(WB_CALLS.load(Ordering::SeqCst), 0);

        jcx.side_table_base = 0x1000_0000;
        f_wb(&raw mut jcx, 0xCAFE_0008, 0xBEEF_0010);
        assert_eq!(WB_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(WB_LAST_OWNER.load(Ordering::SeqCst), 0xCAFE_0008);
        assert_eq!(WB_LAST_VALUE.load(Ordering::SeqCst), 0xBEEF_0010);
    }

    #[test]
    fn blinded_constants_restore_exact_values_at_runtime() {
        let live = Rc::new(LiveCode::unlimited());
        let key: u64 = 0x1357_9BDF_2468_ACE0;
        let test_values64 = [
            0xDEAD_BEEF_CAFE_BABE_u64,
            0_u64,
            u64::MAX,
            i64::MIN.cast_unsigned(),
            0x0000_0000_8000_0000_u64,
            0x7FFF_FFFF_FFFF_FFFF_u64,
        ];

        for expected in test_values64 {
            let mut m = X64MacroAssembler::with_blinding(BlindingMode::Enabled { key });
            m.load_imm64(X64Regs::ACC, expected);
            m.ret();
            let code = m.finish().unwrap();
            assert!(
                !code.windows(8).any(|w| w == expected.to_le_bytes()),
                "blinded machine code leaked raw 64-bit constant {expected:#x}"
            );
            let region = map_code(&code, &live, None);
            // SAFETY: `region` contains a valid leaf function `() -> u64`.
            let f: extern "C" fn() -> u64 = unsafe { core::mem::transmute(region.as_ptr()) };
            assert_eq!(f(), expected);
        }

        let secret32 = 0xCAFE_BABE_u32;
        let mut m32 = X64MacroAssembler::with_blinding(BlindingMode::Enabled { key });
        m32.load_imm32(X64Regs::ACC, secret32);
        m32.ret();
        let code32 = m32.finish().unwrap();
        assert!(!code32.windows(4).any(|w| w == secret32.to_le_bytes()));
        let r32 = map_code(&code32, &live, None);
        // SAFETY: `r32` contains a valid leaf function `() -> u64`.
        let f32: extern "C" fn() -> u64 = unsafe { core::mem::transmute(r32.as_ptr()) };
        assert_eq!(f32(), u64::from(secret32));
    }

    #[test]
    fn generic_add_boxed_executes_fast_and_slow_paths() {
        let live = Rc::new(LiveCode::unlimited());
        let mut table = [0_usize; RuntimeFn::COUNT];
        table[RuntimeFn::AddGeneric.index()] = test_add_generic as *const () as usize;
        let mut jcx = JitContext {
            runtime_table: table.as_ptr() as usize,
            ..JitContext::default()
        };

        let mut masm = X64MacroAssembler::new();
        emit_add_boxed(&mut masm).unwrap();
        let code = masm.finish().unwrap();
        let region = map_code(&code, &live, Some(UnwindSpec::for_fixed_prologue(32)));
        // SAFETY: `region` contains a valid C-ABI function `(*mut JitContext, u64, u64) -> u64`.
        let add_boxed: extern "C" fn(*mut JitContext, u64, u64) -> u64 =
            unsafe { core::mem::transmute(region.as_ptr()) };

        // Fast path: two boxed Int32 values without overflow.
        let fast = add_boxed(
            &raw mut jcx,
            RawValue::from_i32(19).to_bits(),
            RawValue::from_i32(23).to_bits(),
        );
        assert_eq!(fast, RawValue::from_i32(42).to_bits());

        // Slow path 1: signed 32-bit overflow calls `RuntimeFn::AddGeneric`.
        let max_bits = RawValue::from_i32(i32::MAX).to_bits();
        let one_bits = RawValue::from_i32(1).to_bits();
        assert_eq!(
            add_boxed(&raw mut jcx, max_bits, one_bits),
            max_bits.wrapping_add(one_bits) ^ 0x55AA
        );

        // Slow path 2: non-Int32 operand (`Float64`) calls `RuntimeFn::AddGeneric`.
        let dbl_bits = RawValue::from_f64(1.5).to_bits();
        assert_eq!(
            add_boxed(&raw mut jcx, dbl_bits, one_bits),
            dbl_bits.wrapping_add(one_bits) ^ 0x55AA
        );
    }
}

#[cfg(target_arch = "aarch64")]
mod native_a64 {
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use boa_jit_abi::{JitContext, RawValue, RuntimeFn, ValueTag};

    use crate::exec::{ExecRegion, LiveCode, UnwindSpec};
    use crate::macro_asm::tests::emit_add_boxed;
    use crate::macro_asm::{
        AArch64MacroAssembler, AArch64Regs, BaseMem, BlindingMode, IntCond, MacroAssembler, TagCond,
    };

    fn map_code(code: &[u8], live: &Rc<LiveCode>, unwind: Option<UnwindSpec>) -> ExecRegion {
        ExecRegion::new(code, live, unwind).unwrap()
    }

    fn all_nan_boxed_samples() -> [RawValue; 19] {
        let ptr_addr = 0x0000_1234_5678_9AB0_usize;
        [
            RawValue::from_f64(0.0),
            RawValue::from_f64(-0.0),
            RawValue::from_f64(1.5),
            RawValue::from_f64(-42.25),
            RawValue::from_f64(f64::INFINITY),
            RawValue::from_f64(f64::NEG_INFINITY),
            RawValue::NAN,
            RawValue::from_i32(0),
            RawValue::from_i32(i32::MIN),
            RawValue::from_i32(i32::MAX),
            RawValue::FALSE,
            RawValue::TRUE,
            RawValue::NULL,
            RawValue::UNDEFINED,
            RawValue::HOLE,
            RawValue::from_object_addr(ptr_addr).unwrap(),
            RawValue::from_string_addr(ptr_addr).unwrap(),
            RawValue::from_symbol_addr(ptr_addr).unwrap(),
            RawValue::from_bigint_addr(ptr_addr).unwrap(),
        ]
    }

    #[test]
    fn map_jit_icache_and_prologue_execution() {
        let live = Rc::new(LiveCode::unlimited());
        for frame_bytes in [0_u32, 32, 128, 256, 8192] {
            let mut m = AArch64MacroAssembler::new();
            m.emit_fixed_prologue(frame_bytes);
            if frame_bytes >= 512 {
                // Exercise large negative BaseMem displacement beyond LDUR/STUR [-256, 255].
                m.load_imm64(AArch64Regs::S0, u64::from(frame_bytes) + 7);
                m.store64(BaseMem::disp(AArch64Regs::FP, -304), AArch64Regs::S0);
                m.load64(AArch64Regs::ACC, BaseMem::disp(AArch64Regs::FP, -304));
            } else {
                m.load_imm64(AArch64Regs::ACC, u64::from(frame_bytes) + 7);
            }
            m.emit_fixed_epilogue(frame_bytes);
            let code = m.finish().unwrap();

            let spec = UnwindSpec::for_fixed_prologue(frame_bytes);
            let region = map_code(&code, &live, Some(spec));
            assert_eq!(live.regions(), 1);

            // SAFETY: `region` contains valid AArch64 AAPCS64 code matching `() -> u64`.
            let func: extern "C" fn() -> u64 = unsafe { core::mem::transmute(region.as_ptr()) };
            assert_eq!(func(), u64::from(frame_bytes) + 7);
            drop(region);
            assert_eq!(live.live_bytes(), 0);
            assert_eq!(live.regions(), 0);
        }
    }

    #[test]
    fn nan_boxing_branch_tag_and_double_covers_all_samples() {
        let live = Rc::new(LiveCode::unlimited());
        let samples = all_nan_boxed_samples();
        let all_tags = [
            ValueTag::Float64,
            ValueTag::Int32,
            ValueTag::Bool,
            ValueTag::Null,
            ValueTag::Undefined,
            ValueTag::Hole,
            ValueTag::Object,
            ValueTag::String,
            ValueTag::Symbol,
            ValueTag::BigInt,
        ];

        for tag in all_tags {
            for cond in [TagCond::Equal, TagCond::NotEqual] {
                let mut m = AArch64MacroAssembler::new();
                let taken = m.new_label();
                m.emit_fixed_prologue(0);
                m.branch_tag(AArch64Regs::ARG0, tag, cond, AArch64Regs::S0, taken);
                m.load_imm32(AArch64Regs::ACC, 0);
                m.emit_fixed_epilogue(0);
                m.bind(taken).unwrap();
                m.load_imm32(AArch64Regs::ACC, 1);
                m.emit_fixed_epilogue(0);

                let region = map_code(
                    &m.finish().unwrap(),
                    &live,
                    Some(UnwindSpec::for_fixed_prologue(0)),
                );
                // SAFETY: `region` contains valid AArch64 AAPCS64 code matching `(u64) -> u32`.
                let func: extern "C" fn(u64) -> u32 =
                    unsafe { core::mem::transmute(region.as_ptr()) };

                for sample in samples {
                    let expected = match cond {
                        TagCond::Equal => u32::from(sample.tag() == tag),
                        TagCond::NotEqual => u32::from(sample.tag() != tag),
                    };
                    assert_eq!(
                        func(sample.to_bits()),
                        expected,
                        "branch_tag failed for sample={sample:?}, tag={tag:?}, cond={cond:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn nan_boxing_box_unbox_arith_and_blinding() {
        let live = Rc::new(LiveCode::unlimited());

        let mut m_box = AArch64MacroAssembler::new();
        m_box.box_int32(AArch64Regs::ACC, AArch64Regs::ARG0);
        m_box.ret();
        let r_box = map_code(&m_box.finish().unwrap(), &live, None);
        // SAFETY: `r_box` contains valid leaf AArch64 code `(u64) -> u64`.
        let f_box: extern "C" fn(u64) -> u64 = unsafe { core::mem::transmute(r_box.as_ptr()) };

        let mut m_unbox = AArch64MacroAssembler::new();
        m_unbox.unbox_int32(AArch64Regs::ACC, AArch64Regs::ARG0);
        m_unbox.ret();
        let r_unbox = map_code(&m_unbox.finish().unwrap(), &live, None);
        // SAFETY: `r_unbox` contains valid leaf AArch64 code `(u64) -> i32`.
        let f_unbox: extern "C" fn(u64) -> i32 = unsafe { core::mem::transmute(r_unbox.as_ptr()) };

        for v in [i32::MIN, -1, 0, 1, 42, i32::MAX] {
            let dirty = 0xDEAD_BEEF_0000_0000_u64 | u64::from(v.cast_unsigned());
            let boxed = f_box(dirty);
            assert_eq!(boxed, RawValue::from_i32(v).to_bits());
            assert_eq!(f_unbox(boxed), v);
        }

        let mut m_obj = AArch64MacroAssembler::new();
        m_obj.box_object(AArch64Regs::ACC, AArch64Regs::ARG0, AArch64Regs::S0);
        m_obj.unbox_pointer(AArch64Regs::ACC, AArch64Regs::ACC, AArch64Regs::S0);
        m_obj.ret();
        let r_obj = map_code(&m_obj.finish().unwrap(), &live, None);
        // SAFETY: `r_obj` contains valid leaf AArch64 code `(usize) -> usize`.
        let f_obj: extern "C" fn(usize) -> usize = unsafe { core::mem::transmute(r_obj.as_ptr()) };
        let addr = 0x0000_5678_9ABC_DEF0_usize;
        assert_eq!(f_obj(addr), addr);

        // Overflow + IntCond branches
        let mut m_ovf = AArch64MacroAssembler::new();
        let ovf = m_ovf.new_label();
        m_ovf.sub32_overflow(AArch64Regs::ACC, AArch64Regs::ARG0, AArch64Regs::ARG1, ovf);
        m_ovf.ret();
        m_ovf.bind(ovf).unwrap();
        m_ovf.load_imm64(AArch64Regs::ACC, u64::MAX);
        m_ovf.ret();
        let r_sub = map_code(&m_ovf.finish().unwrap(), &live, None);
        // SAFETY: `r_sub` contains valid leaf AArch64 code `(i32, i32) -> u64`.
        let f_sub: extern "C" fn(i32, i32) -> u64 = unsafe { core::mem::transmute(r_sub.as_ptr()) };
        assert_eq!(f_sub(30, 10), 20);
        assert_eq!(f_sub(i32::MIN, 1), u64::MAX);
        assert_eq!(f_sub(i32::MAX, -1), u64::MAX);

        for cond in [
            IntCond::Eq,
            IntCond::Ne,
            IntCond::Lt,
            IntCond::Le,
            IntCond::Gt,
            IntCond::Ge,
        ] {
            let mut m = AArch64MacroAssembler::new();
            let taken = m.new_label();
            m.branch_int32(AArch64Regs::ARG0, AArch64Regs::ARG1, cond, taken);
            m.load_imm32(AArch64Regs::ACC, 0);
            m.ret();
            m.bind(taken).unwrap();
            m.load_imm32(AArch64Regs::ACC, 1);
            m.ret();
            let r_cmp = map_code(&m.finish().unwrap(), &live, None);
            // SAFETY: `r_cmp` contains valid leaf AArch64 code `(i32, i32) -> u32`.
            let f_cmp: extern "C" fn(i32, i32) -> u32 =
                unsafe { core::mem::transmute(r_cmp.as_ptr()) };
            for a in [i32::MIN, -1, 0, 1, i32::MAX] {
                for b in [i32::MIN, -1, 0, 1, i32::MAX] {
                    let expected = match cond {
                        IntCond::Eq => a == b,
                        IntCond::Ne => a != b,
                        IntCond::Lt => a < b,
                        IntCond::Le => a <= b,
                        IntCond::Gt => a > b,
                        IntCond::Ge => a >= b,
                    };
                    assert_eq!(f_cmp(a, b), u32::from(expected));
                }
            }
        }

        // Blinded 64-bit and 32-bit constants restore exact values at runtime.
        let key = 0x1357_9BDF_2468_ACE0_u64;
        for expected in [0_u64, u64::MAX, 0xDEAD_BEEF_CAFE_BABE] {
            let mut m = AArch64MacroAssembler::with_blinding(BlindingMode::Enabled { key });
            m.load_imm64(AArch64Regs::ACC, expected);
            m.ret();
            let r = map_code(&m.finish().unwrap(), &live, None);
            // SAFETY: `r` contains valid leaf AArch64 code `() -> u64`.
            let f: extern "C" fn() -> u64 = unsafe { core::mem::transmute(r.as_ptr()) };
            assert_eq!(f(), expected);
        }
        let mut m32 = AArch64MacroAssembler::with_blinding(BlindingMode::Enabled { key });
        m32.load_imm32(AArch64Regs::ACC, 0xCAFE_BABE);
        m32.ret();
        let r32 = map_code(&m32.finish().unwrap(), &live, None);
        // SAFETY: `r32` contains valid leaf AArch64 code `() -> u64`.
        let f32: extern "C" fn() -> u64 = unsafe { core::mem::transmute(r32.as_ptr()) };
        assert_eq!(f32(), 0xCAFE_BABE);
    }

    static WB_CALLS: AtomicUsize = AtomicUsize::new(0);
    static WB_LAST_OWNER: AtomicUsize = AtomicUsize::new(0);
    static WB_LAST_VALUE: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn test_add_generic(jcx: *mut JitContext, lhs: u64, rhs: u64) -> u64 {
        assert!(!jcx.is_null());
        lhs.wrapping_add(rhs) ^ 0x55AA
    }

    extern "C" fn test_write_barrier(jcx: *mut JitContext, owner: usize, value: usize) {
        assert!(!jcx.is_null());
        WB_CALLS.fetch_add(1, Ordering::SeqCst);
        WB_LAST_OWNER.store(owner, Ordering::SeqCst);
        WB_LAST_VALUE.store(value, Ordering::SeqCst);
    }

    #[test]
    fn bump_alloc_write_barrier_and_generic_add_boxed() {
        let live = Rc::new(LiveCode::unlimited());
        let mut table = [0_usize; RuntimeFn::COUNT];
        table[RuntimeFn::AddGeneric.index()] = test_add_generic as *const () as usize;
        table[RuntimeFn::WriteBarrier.index()] = test_write_barrier as *const () as usize;
        let mut jcx = JitContext {
            runtime_table: table.as_ptr() as usize,
            ..JitContext::default()
        };
        jcx.bump.cursor = 0x1000;
        jcx.bump.limit = 0x1020;

        // 1. Bump allocation fast + slow overflow.
        let mut m_alloc = AArch64MacroAssembler::new();
        let slow = m_alloc.new_label();
        m_alloc.emit_fixed_prologue(0);
        m_alloc.bump_alloc(
            AArch64Regs::ARG0,
            13,
            AArch64Regs::ACC,
            AArch64Regs::S0,
            slow,
        );
        m_alloc.emit_fixed_epilogue(0);
        m_alloc.bind(slow).unwrap();
        m_alloc.load_imm64(AArch64Regs::ACC, 0);
        m_alloc.emit_fixed_epilogue(0);
        let r_alloc = map_code(
            &m_alloc.finish().unwrap(),
            &live,
            Some(UnwindSpec::for_fixed_prologue(0)),
        );
        // SAFETY: `r_alloc` contains valid AArch64 code `(*mut JitContext) -> usize`.
        let alloc_fn: extern "C" fn(*mut JitContext) -> usize =
            unsafe { core::mem::transmute(r_alloc.as_ptr()) };
        assert_eq!(alloc_fn(&raw mut jcx), 0x1000);
        assert_eq!(alloc_fn(&raw mut jcx), 0x1010);
        assert_eq!(alloc_fn(&raw mut jcx), 0);
        assert_eq!(jcx.bump.cursor, 0x1020);

        // 2. Write barrier skip & dispatch.
        let mut m_wb = AArch64MacroAssembler::new();
        m_wb.emit_fixed_prologue(32);
        m_wb.store64(BaseMem::disp(AArch64Regs::FP, -8), AArch64Regs::JCX);
        m_wb.move_reg(AArch64Regs::JCX, AArch64Regs::ARG0);
        m_wb.write_barrier(
            AArch64Regs::JCX,
            AArch64Regs::ARG1,
            AArch64Regs::ARG2,
            AArch64Regs::S0,
        );
        m_wb.load64(AArch64Regs::JCX, BaseMem::disp(AArch64Regs::FP, -8));
        m_wb.emit_fixed_epilogue(32);
        let r_wb = map_code(
            &m_wb.finish().unwrap(),
            &live,
            Some(UnwindSpec::for_fixed_prologue(32)),
        );
        // SAFETY: `r_wb` contains valid AArch64 code `(*mut JitContext, usize, usize)`.
        let f_wb: extern "C" fn(*mut JitContext, usize, usize) =
            unsafe { core::mem::transmute(r_wb.as_ptr()) };

        WB_CALLS.store(0, Ordering::SeqCst);
        jcx.side_table_base = 0;
        f_wb(&raw mut jcx, 0xAAAA, 0xBBBB);
        assert_eq!(WB_CALLS.load(Ordering::SeqCst), 0);

        jcx.side_table_base = 0x1000_0000;
        f_wb(&raw mut jcx, 0xCAFE_0008, 0xBEEF_0010);
        assert_eq!(WB_CALLS.load(Ordering::SeqCst), 1);
        assert_eq!(WB_LAST_OWNER.load(Ordering::SeqCst), 0xCAFE_0008);
        assert_eq!(WB_LAST_VALUE.load(Ordering::SeqCst), 0xBEEF_0010);

        // 3. Generic `emit_add_boxed` fast + overflow + float slow paths.
        let mut masm = AArch64MacroAssembler::new();
        emit_add_boxed(&mut masm).unwrap();
        let r_add = map_code(
            &masm.finish().unwrap(),
            &live,
            Some(UnwindSpec::for_fixed_prologue(32)),
        );
        // SAFETY: `r_add` contains valid AArch64 code `(*mut JitContext, u64, u64) -> u64`.
        let add_boxed: extern "C" fn(*mut JitContext, u64, u64) -> u64 =
            unsafe { core::mem::transmute(r_add.as_ptr()) };

        assert_eq!(
            add_boxed(
                &raw mut jcx,
                RawValue::from_i32(19).to_bits(),
                RawValue::from_i32(23).to_bits(),
            ),
            RawValue::from_i32(42).to_bits()
        );
        let max_bits = RawValue::from_i32(i32::MAX).to_bits();
        let one_bits = RawValue::from_i32(1).to_bits();
        assert_eq!(
            add_boxed(&raw mut jcx, max_bits, one_bits),
            max_bits.wrapping_add(one_bits) ^ 0x55AA
        );
        let dbl_bits = RawValue::from_f64(1.5).to_bits();
        assert_eq!(
            add_boxed(&raw mut jcx, dbl_bits, one_bits),
            dbl_bits.wrapping_add(one_bits) ^ 0x55AA
        );
    }
}

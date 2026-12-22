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

    // First mapping succeeds and consumes 1 page (clamped from slab default to `max_live_bytes`).
    let half_page = vec![0x90u8; page / 2 + 16];
    let r1 = ExecRegion::new(&half_page, &live, None).unwrap();
    assert_eq!(r1.code_len(), half_page.len());
    assert_eq!(live.live_bytes(), page);
    assert_eq!(live.total_bytes(), page);
    assert_eq!(live.regions(), 1);

    // Second concurrent mapping that does not fit in the remaining half-page exceeds `max_live_bytes`.
    assert_eq!(
        ExecRegion::new(&half_page, &live, None).unwrap_err(),
        ExecError::LimitExceeded
    );

    // Dropping `r1` frees the empty slab and restores live budget, allowing another mapping within
    // `max_total_bytes`.
    drop(r1);
    assert_eq!(live.live_bytes(), 0);
    assert_eq!(live.total_bytes(), page);
    assert_eq!(live.regions(), 0);

    let r2 = ExecRegion::new(&half_page, &live, None).unwrap();
    assert_eq!(live.live_bytes(), page);
    assert_eq!(live.total_bytes(), page * 2);
    drop(r2);
    assert_eq!(live.live_bytes(), 0);
    assert_eq!(live.regions(), 0);

    // Third mapping exceeds cumulative `max_total_bytes`.
    assert_eq!(
        ExecRegion::new(&half_page, &live, None).unwrap_err(),
        ExecError::LimitExceeded
    );
}

#[cfg(target_arch = "x86_64")]
#[test]
fn slab_packing_shares_pages_and_reclaims_cleanly_x64() {
    use crate::Assembler;
    use crate::x64::{Gpr, X64};

    let live = Rc::new(LiveCode::unlimited());
    let mut regions = Vec::new();
    for i in 0_u64..64 {
        let mut asm = Assembler::<X64>::new();
        asm.push_r(Gpr::Rbp);
        asm.mov_rr(Gpr::Rbp, Gpr::Rsp);
        asm.mov_ri64(Gpr::Rax, 1000 + i);
        asm.pop_r(Gpr::Rbp);
        asm.ret();
        let code = asm.finish().unwrap();
        let spec = UnwindSpec::for_fixed_prologue(0);
        regions.push(ExecRegion::new(&code, &live, Some(spec)).unwrap());
    }
    // 64 tiny functions must pack into a single 64 KiB slab instead of 64 separate OS pages.
    assert_eq!(live.regions(), 64);
    assert_eq!(live.live_bytes(), 64 * 1024);

    for (i, region) in regions.iter().enumerate() {
        #[cfg(windows)]
        assert!(region.has_unwind());
        // SAFETY: `region` contains a valid C-ABI function `() -> u64`.
        let func: extern "C" fn() -> u64 = unsafe { core::mem::transmute(region.as_ptr()) };
        assert_eq!(func(), 1000 + i as u64);
    }

    drop(regions);
    assert_eq!(live.regions(), 0);
    assert_eq!(live.live_bytes(), 0);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn unwind_registration_and_prologue_execution_x64() {
    use crate::Assembler;
    use crate::x64::{Gpr, X64};

    let live = Rc::new(LiveCode::unlimited());
    for frame_bytes in [0_u32, 32, 128, 256] {
        let mut asm = Assembler::<X64>::new();
        asm.push_r(Gpr::Rbp);
        asm.mov_rr(Gpr::Rbp, Gpr::Rsp);
        if frame_bytes > 0 {
            asm.sub_ri(Gpr::Rsp, frame_bytes.cast_signed());
        }
        asm.mov_ri64(Gpr::Rax, u64::from(frame_bytes) + 7);
        if frame_bytes > 0 {
            asm.add_ri(Gpr::Rsp, frame_bytes.cast_signed());
        }
        asm.pop_r(Gpr::Rbp);
        asm.ret();
        let code = asm.finish().unwrap();

        let spec = UnwindSpec::for_fixed_prologue(frame_bytes);
        let region = ExecRegion::new(&code, &live, Some(spec)).unwrap();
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

#[cfg(target_arch = "aarch64")]
#[test]
fn map_jit_icache_and_prologue_execution_a64() {
    use crate::Assembler;
    use crate::aarch64::{AArch64, Gpr, PairMode};

    let live = Rc::new(LiveCode::unlimited());
    for frame_bytes in [0_u32, 32, 128, 256] {
        let mut asm = Assembler::<AArch64>::new();
        asm.stp(Gpr::X29, Gpr::X30, Gpr::Sp, -16, PairMode::PreIndex);
        asm.mov_rr(Gpr::X29, Gpr::Sp);
        if frame_bytes > 0 {
            asm.sub_imm(Gpr::Sp, Gpr::Sp, frame_bytes);
        }
        asm.mov_imm64(Gpr::X0, u64::from(frame_bytes) + 7);
        if frame_bytes > 0 {
            asm.add_imm(Gpr::Sp, Gpr::Sp, frame_bytes);
        }
        asm.ldp(Gpr::X29, Gpr::X30, Gpr::Sp, 16, PairMode::PostIndex);
        asm.ret();
        let code = asm.finish().unwrap();

        let spec = UnwindSpec::for_fixed_prologue(frame_bytes);
        let region = ExecRegion::new(&code, &live, Some(spec)).unwrap();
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
fn set_limits_tightens_budget_after_construction() {
    let live = Rc::new(LiveCode::unlimited());
    let first = ExecRegion::new(&[0xC3], &live, None).unwrap();
    let slab = live.live_bytes();
    assert!(slab > 0);
    // Tightening `max_live_bytes` below the already-mapped slab rejects further allocations
    // until existing regions drop and release the slab.
    let tighter = region::page::size();
    assert!(tighter < slab);
    live.set_limits(CodeLimits {
        max_live_bytes: tighter,
        max_total_bytes: slab + tighter * 2,
    });
    assert_eq!(
        ExecRegion::new(&[0xC3], &live, None).unwrap_err(),
        ExecError::LimitExceeded
    );
    drop(first);
    assert_eq!(live.live_bytes(), 0);
    let second = ExecRegion::new(&[0xC3], &live, None).unwrap();
    assert_eq!(live.live_bytes(), tighter);
    drop(second);
}

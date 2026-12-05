//! Sole `unsafe` trampoline invoking W^X x86-64 compiled regex machine code.

use boa_masm::exec::ExecRegion;

use crate::jit::abi::{JitMatchState, JitStatus};

/// Invokes the x86-64 regex matcher stored in `region` with `state`.
#[cfg(target_arch = "x86_64")]
pub(crate) fn invoke(region: &ExecRegion, state: &mut JitMatchState) -> JitStatus {
    // SAFETY:
    // 1. `region` owns a finalized W^X read-execute mapping produced by `jit::compile::compile_program`,
    //    whose entry point implements the host C ABI signature `extern "C" fn(*mut JitMatchState) -> u32`.
    // 2. `state` is a valid, uniquely borrowed `#[repr(C)]` struct whose field offsets match the
    //    compile-time `core::mem::offset_of!` constants embedded in the machine code. All raw buffers
    //    referenced by `state` (`input_ptr`, `captures_ptr`, `bt_stack_ptr`, `marks_ptr`) are valid
    //    for their respective lengths (`input_len`, `capture_slots`, `bt_cap`, `mark_count`) for the
    //    entire duration of this synchronous leaf call.
    // 3. The emitted leaf function preserves all host callee-saved GPRs, touches no XMM registers,
    //    maintains 16-byte stack alignment with a matching `UnwindSpec`, makes no external calls,
    //    and bounds-checks every input, capture, mark, and backtrack-stack memory access.
    let raw = unsafe {
        let entry: extern "C" fn(*mut JitMatchState) -> u32 = core::mem::transmute(region.as_ptr());
        entry(state)
    };
    JitStatus::from_u32(raw)
}

/// Non-x86-64 fallback stub (unreachable because `compile_jit` returns `None`).
#[cfg(not(target_arch = "x86_64"))]
pub(crate) const fn invoke(_region: &ExecRegion, _state: &mut JitMatchState) -> JitStatus {
    JitStatus::StackOverflow
}

//! MIR optimization passes: representation selection, constant folding, GVN, LICM,
//! range analysis, escape analysis/SRA, load forwarding/DSE, and DCE.

pub mod const_fold;
pub mod dce;
pub mod escape;
pub mod gvn;
pub mod licm;
pub mod loop_pred;
mod loop_sra;
pub mod loop_unroll;
mod merge_sra;
pub mod range;
pub mod repr;
pub mod rewrite;

#[cfg(test)]
mod opt_tests;
#[cfg(test)]
mod tests;

pub use const_fold::const_fold;
pub use dce::dce;
pub use escape::escape_and_forward;
pub use gvn::gvn;
pub use licm::licm;
pub use loop_pred::loop_predication;
pub use loop_unroll::loop_unroll;
pub use range::{IntRange, range_analysis};
pub use repr::propagate_types_and_simplify_boxes;
pub use rewrite::replace_uses;

use crate::ir::Func;
use crate::verify::{VerifyError, verify};

/// Counters reporting transformations performed by a single MIR optimization pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PassStats {
    /// Number of SSA types, instructions, or terminators simplified in place.
    pub simplified: usize,
    /// Number of instructions, unreachable blocks, or unused parameters eliminated.
    pub eliminated: usize,
}
impl PassStats {
    /// Returns `true` if the pass simplified or eliminated at least one item.
    #[must_use]
    pub const fn is_changed(self) -> bool {
        self.simplified > 0 || self.eliminated > 0
    }
}

/// Aggregated statistics across the default MIR optimization pipeline.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PipelineStats {
    /// Statistics from type propagation and redundant box/unbox elimination.
    pub repr: PassStats,
    /// Statistics from the first constant-folding and branch-simplification pass.
    pub const_fold_1: PassStats,
    /// Statistics from dominator-scoped global value numbering.
    pub gvn: PassStats,
    /// Statistics from natural-loop invariant code motion.
    pub licm: PassStats,
    /// Statistics from integer range analysis and bounds/overflow elimination.
    pub range: PassStats,
    /// Statistics from escape analysis, scalar replacement, write-barrier elimination,
    /// and intra-block load forwarding / dead-store elimination.
    pub escape: PassStats,
    /// Statistics from the second constant-folding pass after loop and scalar optimizations.
    pub const_fold_2: PassStats,
    /// Statistics from dead-code, unreachable-block, and unused-parameter elimination.
    pub dce: PassStats,
}
impl PipelineStats {
    /// Returns the total number of in-place simplifications across all pipeline stages.
    #[must_use]
    pub const fn total_simplified(self) -> usize {
        self.repr.simplified
            + self.const_fold_1.simplified
            + self.gvn.simplified
            + self.licm.simplified
            + self.range.simplified
            + self.escape.simplified
            + self.const_fold_2.simplified
            + self.dce.simplified
    }
    /// Returns the total number of eliminations across all pipeline stages.
    #[must_use]
    pub const fn total_eliminated(self) -> usize {
        self.repr.eliminated
            + self.const_fold_1.eliminated
            + self.gvn.eliminated
            + self.licm.eliminated
            + self.range.eliminated
            + self.escape.eliminated
            + self.const_fold_2.eliminated
            + self.dce.eliminated
    }
}

/// Runs the default MIR optimization pipeline
/// (`repr -> const_fold -> gvn -> licm -> range -> escape -> const_fold -> dce`).
///
/// In debug builds, [`verify`] runs after every pass to assert SSA and `FrameState` invariants.
///
/// # Errors
/// Returns all [`VerifyError`]s detected by [`verify`] if any pass leaves `func` invalid.
pub fn run_default_pipeline(func: &mut Func) -> Result<PipelineStats, Vec<VerifyError>> {
    run_pipeline_impl(func, cfg!(debug_assertions))
}

/// Runs the default MIR optimization pipeline while unconditionally running [`verify`] after
/// every pass, even in release builds.
///
/// # Errors
/// Returns all [`VerifyError`]s detected by [`verify`] if any pass leaves `func` invalid.
pub fn run_default_pipeline_checked(func: &mut Func) -> Result<PipelineStats, Vec<VerifyError>> {
    run_pipeline_impl(func, true)
}

fn run_pipeline_impl(func: &mut Func, check_each: bool) -> Result<PipelineStats, Vec<VerifyError>> {
    let check = |f: &Func| if check_each { verify(f) } else { Ok(()) };
    // Eliminate unreachable blocks and trivial loop-invariant block parameters upfront so repr
    // unboxing, GVN, LICM, and range analysis see outer SSA definitions directly.
    let mut dce_init = dce(func);
    check(func)?;
    let mut repr = propagate_types_and_simplify_boxes(func);
    check(func)?;
    let mut const_fold_1 = const_fold(func);
    check(func)?;
    let gvn_stats = gvn(func);
    check(func)?;
    if gvn_stats.simplified > 0 {
        let cf_gvn = const_fold(func);
        const_fold_1.simplified += cf_gvn.simplified;
        const_fold_1.eliminated += cf_gvn.eliminated;
        check(func)?;
        let dce_gvn = dce(func);
        dce_init.simplified += dce_gvn.simplified;
        dce_init.eliminated += dce_gvn.eliminated;
        check(func)?;
    }
    let mut licm_stats = licm(func);
    check(func)?;
    let pred_stats = loop_predication(func);
    check(func)?;
    let mut range_stats = range_analysis(func);
    range_stats.simplified += pred_stats.simplified;
    range_stats.eliminated += pred_stats.eliminated;
    check(func)?;
    // Prune dead block parameters (e.g. loop-carried registers dead at loop headers) before
    // escape analysis so non-escaping loop-local allocations qualify for scalar replacement (SRA).
    let dce_pre = dce(func);
    check(func)?;
    let mut escape_stats = escape_and_forward(func);
    check(func)?;
    if escape_stats.is_changed() {
        let repr2 = propagate_types_and_simplify_boxes(func);
        repr.simplified += repr2.simplified;
        repr.eliminated += repr2.eliminated;
        check(func)?;
        let licm2 = licm(func);
        licm_stats.simplified += licm2.simplified;
        licm_stats.eliminated += licm2.eliminated;
        check(func)?;
    }
    let unroll_stats = loop_unroll(func);
    range_stats.simplified += unroll_stats.simplified;
    check(func)?;
    if unroll_stats.is_changed() {
        // Forward store->load stencil chains across unrolled iterations (e.g. Gauss-Seidel `x[idx]`
        // -> `x[(idx+1)-1]` in `FluidSolver::linSolve`) and CSE shared index offsets.
        let fwd2 = escape_and_forward(func);
        escape_stats.simplified += fwd2.simplified;
        escape_stats.eliminated += fwd2.eliminated;
        check(func)?;
    }
    let const_fold_2 = const_fold(func);
    check(func)?;
    let mut dce_stats = dce(func);
    dce_stats.simplified += dce_init.simplified + dce_pre.simplified;
    dce_stats.eliminated += dce_init.eliminated + dce_pre.eliminated;
    check(func)?;
    Ok(PipelineStats {
        repr,
        const_fold_1,
        gvn: gvn_stats,
        licm: licm_stats,
        range: range_stats,
        escape: escape_stats,
        const_fold_2,
        dce: dce_stats,
    })
}

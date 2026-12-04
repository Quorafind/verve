//! MIR optimization passes: representation selection, constant folding, GVN, and DCE.

pub mod const_fold;
pub mod dce;
pub mod gvn;
pub mod repr;
pub mod rewrite;

#[cfg(test)]
mod tests;

pub use const_fold::const_fold;
pub use dce::dce;
pub use gvn::gvn;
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
    /// Statistics from the second constant-folding pass after GVN.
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
            + self.const_fold_2.simplified
            + self.dce.simplified
    }
    /// Returns the total number of eliminations across all pipeline stages.
    #[must_use]
    pub const fn total_eliminated(self) -> usize {
        self.repr.eliminated
            + self.const_fold_1.eliminated
            + self.gvn.eliminated
            + self.const_fold_2.eliminated
            + self.dce.eliminated
    }
}

/// Runs the default MIR optimization pipeline (`repr -> const_fold -> gvn -> const_fold -> dce`).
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
    let repr = propagate_types_and_simplify_boxes(func);
    check(func)?;
    let const_fold_1 = const_fold(func);
    check(func)?;
    let gvn_stats = gvn(func);
    check(func)?;
    let const_fold_2 = const_fold(func);
    check(func)?;
    let dce_stats = dce(func);
    check(func)?;
    Ok(PipelineStats {
        repr,
        const_fold_1,
        gvn: gvn_stats,
        const_fold_2,
        dce: dce_stats,
    })
}

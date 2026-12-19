//! Targeted unit tests for JIT v2 Phase J7 (T2 SSA optimizing compiler + deoptimization).

#![cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]

use crate::{Context, vm::TierMode};

mod arith;
mod collections;
mod deopt;
mod diff;
mod gc;
mod ic;
mod inline;
mod osr;
mod strings;

fn t2_eager_context() -> Context {
    let mut ctx = Context::default();
    ctx.jit_options_mut().apply_tier(TierMode::T2Eager);
    ctx
}

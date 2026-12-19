//! Compatibility surface for the `jit` feature during the J4-J5 transition.
//!
//! The legacy Cranelift baseline JIT (`vm/jit/`) was retired in J4-1 ahead of the
//! unified call-frame refactor (J4-2..4) and the new `CacheIR` / T1 / T2 pipeline
//! (J5-J7). This module preserves the public `JitOptions`, `JitStats`,
//! `JitUnavailable`, `jit_unavailable`, `object_layout_checked`, and `Context`
//! accessors so embedders remain source-compatible while all functions execute in
//! the interpreter.

use std::time::Duration;

use crate::{
    Context,
    vm::options::{self, DeoptStress, TierMode},
};

/// Number of diagnostic [`boa_mir::DeoptReason`] buckets tracked in [`JitStats::deopts_by_reason`].
pub const DEOPT_REASON_COUNT: usize = 10;

/// Human-readable names for each bucket in [`JitStats::deopts_by_reason`].
pub const DEOPT_REASON_NAMES: [&str; DEOPT_REASON_COUNT] = [
    "GuardFail",
    "ShapeMismatch",
    "TypeMismatch",
    "BoundsCheck",
    "HoleCheck",
    "Overflow",
    "DivisionByZero",
    "Invalidated",
    "OsrMismatch",
    "Unreached",
];

/// Maps a [`boa_mir::DeoptReason`] to its fixed index in [`JitStats::deopts_by_reason`].
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[inline]
#[must_use]
pub(crate) const fn deopt_reason_index(reason: boa_mir::DeoptReason) -> usize {
    match reason {
        boa_mir::DeoptReason::GuardFail => 0,
        boa_mir::DeoptReason::ShapeMismatch => 1,
        boa_mir::DeoptReason::TypeMismatch => 2,
        boa_mir::DeoptReason::BoundsCheck => 3,
        boa_mir::DeoptReason::HoleCheck => 4,
        boa_mir::DeoptReason::Overflow => 5,
        boa_mir::DeoptReason::DivisionByZero => 6,
        boa_mir::DeoptReason::Invalidated => 7,
        boa_mir::DeoptReason::OsrMismatch => 8,
        boa_mir::DeoptReason::Unreached => 9,
    }
}

/// How the JIT behaves. Set it with [`Context::jit_options_mut`].
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent runtime configuration flags"
)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct JitOptions {
    /// Whether hot functions are compiled, and compiled code runs.
    pub enabled: bool,
    /// How hot a function gets before it is compiled: one for each call, return to it and loop
    /// iteration in it. `0` compiles a function the first time it runs.
    pub threshold: u32,
    /// Functions with more bytecode than this, in bytes, are never compiled.
    pub max_bytecode_len: usize,
    /// How much machine code, in bytes rounded up to pages, may be mapped at once. Code is
    /// unmapped when its function is collected, which gives the bytes back.
    pub max_live_code_bytes: usize,
    /// How much machine code, in bytes rounded up to pages, a context may compile in its
    /// lifetime, given back or not: a bound on the time and memory compiling can take.
    pub max_total_code_bytes: usize,
    /// How many functions a context may compile in its lifetime.
    pub max_compiled_functions: u64,
    /// Whether every element access is compiled with the inline typed-array path.
    pub typed_elements_everywhere: bool,
    /// Whether hot functions are compiled on a background thread so compilation does not stall
    /// JavaScript execution. Ignored when `threshold == 0`, which compiles inline before the
    /// function first runs.
    pub background: bool,
    /// Execution tiering policy override, read from `BOA_TIER`.
    pub tier: TierMode,
    /// Whether T2 optimization compiles synchronously on the JS thread, read from `BOA_T2_SYNC`.
    pub t2_sync: bool,
    /// Guard failure stress mode for deoptimization testing, read from `BOA_DEOPT_STRESS`.
    pub deopt_stress: DeoptStress,
    /// Whether returning from a T2 function invalidates its code to stress lazy deoptimization,
    /// read from `BOA_INVALIDATE_STRESS`.
    pub invalidate_stress: bool,
}

impl Default for JitOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold: 1000,
            max_bytecode_len: 32 * 1024,
            max_live_code_bytes: 64 * 1024 * 1024,
            max_total_code_bytes: 256 * 1024 * 1024,
            max_compiled_functions: 10_000,
            typed_elements_everywhere: false,
            background: true,
            tier: TierMode::Default,
            t2_sync: false,
            deopt_stress: DeoptStress::Off,
            invalidate_stress: false,
        }
    }
}

impl JitOptions {
    /// The defaults, with environment overrides applied.
    ///
    /// Legacy variables apply first: `BOA_JIT=0` (or `off`, `false`, `no`) disables the JIT,
    /// `BOA_JIT_THRESHOLD=<n>` sets [`JitOptions::threshold`], `BOA_JIT_TYPED_ALL=1` sets
    /// [`JitOptions::typed_elements_everywhere`], and `BOA_JIT_BACKGROUND=0` compiles inline.
    ///
    /// Unified runtime mode variables apply next: `BOA_TIER` (`default`, `t0`, `t1-eager`,
    /// `t2-eager`), `BOA_T2_SYNC=1`, `BOA_DEOPT_STRESS`, and `BOA_INVALIDATE_STRESS=1`.
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Applies a [`TierMode`] override to [`Self::tier`], [`Self::enabled`], [`Self::threshold`],
    /// and [`Self::background`].
    pub const fn apply_tier(&mut self, tier: TierMode) {
        self.tier = tier;
        match tier {
            TierMode::Default => {
                self.enabled = true;
                self.threshold = 1000;
                self.background = true;
            }
            TierMode::T0 => {
                self.enabled = false;
            }
            TierMode::T1Eager | TierMode::T2Eager => {
                self.enabled = true;
                self.threshold = 0;
                self.background = false;
            }
        }
    }

    pub(crate) fn from_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let mut options = Self::default();
        if let Some(value) = lookup("BOA_JIT") {
            options.enabled = !matches!(value.trim(), "0" | "off" | "false" | "no");
        }
        if let Some(threshold) =
            lookup("BOA_JIT_THRESHOLD").and_then(|value| value.trim().parse().ok())
        {
            options.threshold = threshold;
        }
        if let Some(value) = lookup("BOA_JIT_TYPED_ALL") {
            options.typed_elements_everywhere =
                !matches!(value.trim(), "" | "0" | "off" | "false" | "no");
        }
        if let Some(value) = lookup("BOA_JIT_BACKGROUND") {
            options.background = !matches!(value.trim(), "0" | "off" | "false" | "no");
        }

        if let Some(tier) = lookup("BOA_TIER").and_then(|value| TierMode::parse(&value)) {
            options.apply_tier(tier);
        }
        if lookup("BOA_T2_SYNC")
            .as_deref()
            .and_then(options::parse_env_bool)
            .unwrap_or(false)
        {
            options.t2_sync = true;
            options.background = false;
        }
        if let Some(stress) =
            lookup("BOA_DEOPT_STRESS").and_then(|value| DeoptStress::parse(&value))
        {
            options.deopt_stress = stress;
        }
        if lookup("BOA_INVALIDATE_STRESS")
            .as_deref()
            .and_then(options::parse_env_bool)
            .unwrap_or(false)
        {
            options.invalidate_stress = true;
        }
        options
    }
}

/// What the JIT has done in a context, from [`Context::jit_stats`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct JitStats {
    /// Total functions compiled across T1 and T2 (including OSR).
    pub compiled: u64,
    /// Functions found hot that could not be compiled; they stay interpreted.
    pub rejected: u64,
    /// Total times compiled code (T1 + T2 + OSR) was entered.
    pub entries: u64,
    /// Functions compiled by the T1 baseline JIT.
    pub t1_compiled: u64,
    /// Times T1 baseline machine code was entered.
    pub t1_entries: u64,
    /// Whole functions compiled by the T2 optimizing JIT.
    pub t2_compiled: u64,
    /// Loops compiled by the T2 OSR optimizing JIT.
    pub t2_osr_compiled: u64,
    /// Times whole-function T2 machine code was entered.
    pub t2_entries: u64,
    /// Times T2 OSR machine code was entered.
    pub t2_osr_entries: u64,
    /// Functions/loops rejected or failed during T2 compilation.
    pub t2_rejected: u64,
    /// Total T2 deoptimizations recorded in this context.
    pub deopts: u64,
    /// T2 deoptimizations bucketed by [`DEOPT_REASON_NAMES`].
    pub deopts_by_reason: [u64; DEOPT_REASON_COUNT],
    /// Bytes of machine code compiled in the context's lifetime, rounded up to pages.
    pub code_bytes: usize,
    /// Bytes of machine code mapped now, rounded up to pages.
    pub live_code_bytes: usize,
    /// Functions whose machine code is mapped now.
    pub live_functions: usize,
    /// Time spent compiling.
    pub compile_time: Duration,
}

impl JitStats {
    /// Formats a single-line structured summary suitable for `BOA_T2_STATS=1` diagnostics.
    #[must_use]
    pub fn format_summary(&self) -> String {
        use std::fmt::Write as _;
        let mut out = format!(
            "[jit-stats] compiled={} (t1={} t2={} osr={}) rejected={} (t2={}) entries={} (t1={} t2={} osr={}) deopts={} code_bytes={} live_bytes={} live_fns={} compile_ms={:.2}",
            self.compiled,
            self.t1_compiled,
            self.t2_compiled,
            self.t2_osr_compiled,
            self.rejected,
            self.t2_rejected,
            self.entries,
            self.t1_entries,
            self.t2_entries,
            self.t2_osr_entries,
            self.deopts,
            self.code_bytes,
            self.live_code_bytes,
            self.live_functions,
            self.compile_time.as_secs_f64() * 1_000.0,
        );
        if self.deopts > 0 {
            out.push_str(" reasons={");
            let mut first = true;
            for (name, &count) in DEOPT_REASON_NAMES.iter().zip(&self.deopts_by_reason) {
                if count > 0 {
                    if !first {
                        out.push(',');
                    }
                    first = false;
                    let _ = write!(out, "{name}:{count}");
                }
            }
            out.push('}');
        }
        out
    }
}

/// Why the JIT is off for the whole process, whatever the options say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JitUnavailable {
    /// The code generator panicked once; it is not trusted again.
    CompilerPanicked,
    /// The host refused executable memory, or the target has no JIT backend.
    NoExecutableMemory,
}

/// Why the JIT is off for the whole process, if it is.
///
/// Always returns `None` during the J4-J5 transition while no JIT backend is active.
#[must_use]
pub fn jit_unavailable() -> Option<JitUnavailable> {
    None
}

/// Whether compiled inline property and element object layouts are statically verified on this
/// target (enabled by JIT v2 T1 native `CacheIR` stubs on x86-64 and `AArch64`).
#[must_use]
pub fn object_layout_checked() -> bool {
    cfg!(all(
        feature = "jit",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))
}

impl Context {
    /// The JIT's options for this context.
    #[must_use]
    pub fn jit_options(&self) -> &JitOptions {
        &self.vm.jit_options
    }

    /// The JIT's options for this context, to change.
    pub fn jit_options_mut(&mut self) -> &mut JitOptions {
        &mut self.vm.jit_options
    }

    /// What the JIT has done in this context.
    #[must_use]
    pub fn jit_stats(&self) -> JitStats {
        self.vm.baseline.stats()
    }
}

#[cfg(test)]
mod option_tests {
    use boa_parser::Source;

    use super::{
        DeoptStress, JitOptions, JitStats, TierMode, jit_unavailable, object_layout_checked,
    };
    use crate::Context;

    #[test]
    fn legacy_env_vars_keep_original_semantics() {
        let options = JitOptions::from_lookup(|key| match key {
            "BOA_JIT" | "BOA_JIT_BACKGROUND" => Some("0".to_string()),
            "BOA_JIT_THRESHOLD" => Some("42".to_string()),
            "BOA_JIT_TYPED_ALL" => Some("1".to_string()),
            _ => None,
        });
        assert!(!options.enabled);
        assert_eq!(options.threshold, 42);
        assert!(options.typed_elements_everywhere);
        assert!(!options.background);
        assert_eq!(options.tier, TierMode::Default);
        assert!(!options.t2_sync);
        assert_eq!(options.deopt_stress, DeoptStress::Off);
        assert!(!options.invalidate_stress);
    }

    #[test]
    fn tier_t0_disables_jit_even_when_boa_jit_is_on() {
        let options = JitOptions::from_lookup(|key| match key {
            "BOA_JIT" => Some("1".to_string()),
            "BOA_TIER" => Some("t0".to_string()),
            _ => None,
        });
        assert_eq!(options.tier, TierMode::T0);
        assert!(!options.enabled);
    }

    #[test]
    fn tier_eager_modes_enable_sync_zero_threshold_compile() {
        for (raw, expected) in [
            ("t1-eager", TierMode::T1Eager),
            ("t2-eager", TierMode::T2Eager),
        ] {
            let options = JitOptions::from_lookup(|key| match key {
                "BOA_JIT" => Some("0".to_string()),
                "BOA_JIT_THRESHOLD" => Some("500".to_string()),
                "BOA_JIT_BACKGROUND" => Some("1".to_string()),
                "BOA_TIER" => Some(raw.to_string()),
                _ => None,
            });
            assert_eq!(options.tier, expected);
            assert!(options.enabled);
            assert_eq!(options.threshold, 0);
            assert!(!options.background);
        }
    }

    #[test]
    fn t2_sync_deopt_and_invalidate_stress_env_parsing() {
        let options = JitOptions::from_lookup(|key| match key {
            "BOA_T2_SYNC" => Some("1".to_string()),
            "BOA_DEOPT_STRESS" => Some("random:99:0.5".to_string()),
            "BOA_INVALIDATE_STRESS" => Some("true".to_string()),
            _ => None,
        });
        assert!(options.t2_sync);
        assert!(!options.background);
        assert_eq!(
            options.deopt_stress,
            DeoptStress::Random {
                seed: 99,
                probability: 0.5,
            }
        );
        assert!(options.invalidate_stress);

        let invalid = JitOptions::from_lookup(|key| match key {
            "BOA_TIER" => Some("unknown".to_string()),
            "BOA_T2_SYNC" => Some("bogus".to_string()),
            "BOA_DEOPT_STRESS" => Some("random:1:5.0".to_string()),
            "BOA_INVALIDATE_STRESS" => Some("maybe".to_string()),
            _ => None,
        });
        assert_eq!(invalid, JitOptions::default());
    }

    #[test]
    fn compat_shell_evaluates_and_reports_stats_by_tier() {
        let source = "function add(a, b) { return a + b; } add(20, 22)";

        for tier in ["t0", "t1-eager"] {
            let mut context = Context::default();
            *context.jit_options_mut() =
                JitOptions::from_lookup(|key| (key == "BOA_TIER").then(|| tier.to_string()));
            let value = context.eval(Source::from_bytes(source)).expect("evaluates");
            assert_eq!(value.as_number(), Some(42.0));
            if tier == "t0" || !cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
                assert_eq!(context.jit_stats(), JitStats::default());
            } else {
                let stats = context.jit_stats();
                assert!(stats.compiled > 0, "t1-eager should compile: {stats:?}");
                assert!(stats.entries > 0, "t1-eager should enter T1: {stats:?}");
            }
            assert_eq!(context.jit_options().enabled, tier != "t0");
        }
        assert_eq!(jit_unavailable(), None);
        assert_eq!(
            object_layout_checked(),
            cfg!(all(
                feature = "jit",
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))
        );
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    #[test]
    fn t2_stats_track_tiers_and_deopt_reasons() {
        let mut context = Context::default();
        *context.jit_options_mut() = JitOptions::from_lookup(|key| match key {
            "BOA_TIER" => Some("t2-eager".to_string()),
            "BOA_T2_SYNC" => Some("1".to_string()),
            _ => None,
        });
        let value = context
            .eval(Source::from_bytes(
                "function readX(o) { return o.x; }
                 let sum = 0;
                 for (let i = 0; i < 64; i++) sum += readX({ x: i });
                 sum += readX({ y: 1, x: 10 });
                 sum",
            ))
            .expect("evaluates");
        assert_eq!(value.as_number(), Some(2026.0));
        let stats = context.jit_stats();
        assert!(stats.t1_compiled > 0, "expected T1 compiles: {stats:?}");
        assert!(stats.t2_compiled > 0, "expected T2 compiles: {stats:?}");
        assert!(stats.t2_entries > 0, "expected T2 entries: {stats:?}");
        assert!(stats.deopts > 0, "expected shape deopt: {stats:?}");
        assert_eq!(
            stats.deopts_by_reason.iter().sum::<u64>(),
            stats.deopts,
            "reason buckets must sum to total deopts: {stats:?}"
        );
        let summary = stats.format_summary();
        assert!(summary.contains("[jit-stats]"), "{summary}");
        assert!(summary.contains("reasons={"), "{summary}");
    }
}

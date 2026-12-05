//! Unified runtime mode options shared across interpreter, JIT, and garbage collector.
//!
//! These types are always available regardless of whether the `jit` Cargo feature is enabled so
//! callers and tests can inspect or configure execution modes uniformly.

use std::ops::{Deref, DerefMut};

/// Stress mode controlling how frequently the garbage collector triggers collections.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum GcZeal {
    /// Normal threshold-based collection policy.
    #[default]
    Off,
    /// Trigger a collection on every allocation.
    Alloc,
    /// Trigger a collection at every safepoint (reserved for the moving heap).
    Safepoint,
    /// Trigger a full collection every `n` allocations (`n >= 1`).
    FullEvery(u32),
}

impl GcZeal {
    /// Parses a `BOA_GC_ZEAL` value (`off`, `alloc`, `safepoint`, or `full:<n>` with `n >= 1`).
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        let trimmed = value.trim();
        if trimmed.eq_ignore_ascii_case("off") {
            return Some(Self::Off);
        }
        if trimmed.eq_ignore_ascii_case("alloc") {
            return Some(Self::Alloc);
        }
        if trimmed.eq_ignore_ascii_case("safepoint") {
            return Some(Self::Safepoint);
        }
        if let Some((prefix, count)) = trimmed.split_once(':')
            && prefix.eq_ignore_ascii_case("full")
            && let Ok(every) = count.parse::<u32>()
            && every >= 1
        {
            return Some(Self::FullEvery(every));
        }
        None
    }

    /// Reads the zeal mode from `BOA_GC_ZEAL`, falling back to [`GcZeal::Off`].
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    fn from_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        lookup("BOA_GC_ZEAL")
            .and_then(|value| Self::parse(&value))
            .unwrap_or_default()
    }
}

/// Execution tier selection mode, configured via `BOA_TIER` or `JitOptions`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum TierMode {
    /// Normal tier-up policy.
    #[default]
    Default,
    /// Interpreter only (disables JIT compilation).
    T0,
    /// Compile every function to T1 synchronously on its first execution.
    T1Eager,
    /// Compile functions to T2 eagerly and synchronously.
    T2Eager,
}

impl TierMode {
    /// Parses a `BOA_TIER` value (`default`, `t0`, `t1-eager`, or `t2-eager`).
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        let trimmed = value.trim();
        if trimmed.eq_ignore_ascii_case("default") {
            return Some(Self::Default);
        }
        if trimmed.eq_ignore_ascii_case("t0") {
            return Some(Self::T0);
        }
        if trimmed.eq_ignore_ascii_case("t1-eager") {
            return Some(Self::T1Eager);
        }
        if trimmed.eq_ignore_ascii_case("t2-eager") {
            return Some(Self::T2Eager);
        }
        None
    }

    /// Reads the tier mode from `BOA_TIER`, falling back to [`TierMode::Default`].
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    pub(crate) fn from_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        lookup("BOA_TIER")
            .and_then(|value| Self::parse(&value))
            .unwrap_or_default()
    }
}

/// Stress mode for forcing guard failures and deoptimization, configured via `BOA_DEOPT_STRESS`.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub enum DeoptStress {
    /// Normal guard behavior with no synthetic deoptimizations.
    #[default]
    Off,
    /// Treat the first execution of each guard as a failure.
    First,
    /// Fail guards randomly using `seed` with failure probability in `0.0..=1.0`.
    Random {
        /// Deterministic PRNG seed for replay.
        seed: u64,
        /// Failure probability clamped to `0.0..=1.0`.
        probability: f64,
    },
}

impl DeoptStress {
    /// Parses a `BOA_DEOPT_STRESS` value (`off`, `first`, or `random:<seed>:<p>` with `0.0 <= p <= 1.0`).
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        let trimmed = value.trim();
        if trimmed.eq_ignore_ascii_case("off") {
            return Some(Self::Off);
        }
        if trimmed.eq_ignore_ascii_case("first") {
            return Some(Self::First);
        }
        let mut parts = trimmed.split(':');
        let kind = parts.next()?;
        let seed_str = parts.next()?;
        let prob_str = parts.next()?;
        if parts.next().is_some() || !kind.eq_ignore_ascii_case("random") {
            return None;
        }
        let seed = seed_str.parse::<u64>().ok()?;
        let probability = prob_str.parse::<f64>().ok()?;
        if !probability.is_finite() || !(0.0..=1.0).contains(&probability) {
            return None;
        }
        let probability = if probability == 0.0 { 0.0 } else { probability };
        Some(Self::Random { seed, probability })
    }

    /// Reads the deopt stress mode from `BOA_DEOPT_STRESS`, falling back to [`DeoptStress::Off`].
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    pub(crate) fn from_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        lookup("BOA_DEOPT_STRESS")
            .and_then(|value| Self::parse(&value))
            .unwrap_or_default()
    }
}

/// Heap and garbage collector runtime options, configured via `BOA_GC_ZEAL`, `BOA_GC_MOVE_ALL`,
/// and `BOA_HEAP_VERIFY`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct HeapOptions {
    /// Stress mode controlling how often collections trigger.
    pub zeal: GcZeal,
    /// Move every movable cell during each GC cycle (effective on the moving heap).
    pub move_all: bool,
    /// Verify heap invariants before and after each GC cycle (effective on the moving heap).
    pub verify: bool,
}

impl HeapOptions {
    /// Reads heap options from `BOA_GC_ZEAL`, `BOA_GC_MOVE_ALL`, and `BOA_HEAP_VERIFY`.
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    pub(crate) fn from_lookup<F>(lookup: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let zeal = lookup("BOA_GC_ZEAL")
            .and_then(|value| GcZeal::parse(&value))
            .unwrap_or_default();
        let move_all = lookup("BOA_GC_MOVE_ALL")
            .as_deref()
            .and_then(parse_env_bool)
            .unwrap_or(false);
        let verify = lookup("BOA_HEAP_VERIFY")
            .as_deref()
            .and_then(parse_env_bool)
            .unwrap_or(false);
        Self {
            zeal,
            move_all,
            verify,
        }
    }
}

/// Mutable guard returned by [`Context::heap_options_mut`](crate::Context::heap_options_mut).
///
/// When dropped, changes to [`HeapOptions::zeal`], [`HeapOptions::move_all`], and
/// [`HeapOptions::verify`] are synchronized with `Context::heap`.
#[derive(Debug)]
pub struct HeapOptionsGuard<'a> {
    options: &'a mut HeapOptions,
    heap: &'a mut boa_heap::Heap,
}

impl<'a> HeapOptionsGuard<'a> {
    pub(crate) const fn new(options: &'a mut HeapOptions, heap: &'a mut boa_heap::Heap) -> Self {
        Self { options, heap }
    }
}

impl Deref for HeapOptionsGuard<'_> {
    type Target = HeapOptions;

    fn deref(&self) -> &Self::Target {
        self.options
    }
}

impl DerefMut for HeapOptionsGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.options
    }
}

impl Drop for HeapOptionsGuard<'_> {
    fn drop(&mut self) {
        crate::heap_bridge::sync_heap_options(self.options, self.heap);
    }
}

/// Parses a boolean environment flag (`1`/`true`/`on`/`yes` vs `0`/`false`/`off`/`no`).
pub(crate) fn parse_env_bool(value: &str) -> Option<bool> {
    let trimmed = value.trim();
    if trimmed.eq_ignore_ascii_case("1")
        || trimmed.eq_ignore_ascii_case("true")
        || trimmed.eq_ignore_ascii_case("on")
        || trimmed.eq_ignore_ascii_case("yes")
    {
        return Some(true);
    }
    if trimmed.eq_ignore_ascii_case("0")
        || trimmed.eq_ignore_ascii_case("false")
        || trimmed.eq_ignore_ascii_case("off")
        || trimmed.eq_ignore_ascii_case("no")
    {
        return Some(false);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{DeoptStress, GcZeal, HeapOptions, TierMode, parse_env_bool};
    use crate::Context;

    #[test]
    fn tier_mode_parses_valid_and_rejects_invalid() {
        assert_eq!(TierMode::parse("default"), Some(TierMode::Default));
        assert_eq!(TierMode::parse(" DEFAULT "), Some(TierMode::Default));
        assert_eq!(TierMode::parse("t0"), Some(TierMode::T0));
        assert_eq!(TierMode::parse("T0"), Some(TierMode::T0));
        assert_eq!(TierMode::parse("t1-eager"), Some(TierMode::T1Eager));
        assert_eq!(TierMode::parse(" T1-EAGER "), Some(TierMode::T1Eager));
        assert_eq!(TierMode::parse("t2-eager"), Some(TierMode::T2Eager));
        assert_eq!(TierMode::parse("T2-Eager"), Some(TierMode::T2Eager));

        for invalid in ["", " ", "t1", "t2", "eager", "0", "1", "t1_eager"] {
            assert_eq!(
                TierMode::parse(invalid),
                None,
                "expected `{invalid}` to be rejected"
            );
        }

        assert_eq!(TierMode::from_lookup(|_| None), TierMode::Default);
        assert_eq!(
            TierMode::from_lookup(|k| (k == "BOA_TIER").then(|| "t1-eager".to_string())),
            TierMode::T1Eager
        );
        assert_eq!(
            TierMode::from_lookup(|k| (k == "BOA_TIER").then(|| "invalid".to_string())),
            TierMode::Default
        );
    }

    #[test]
    fn deopt_stress_parses_valid_and_rejects_invalid() {
        assert_eq!(DeoptStress::parse("off"), Some(DeoptStress::Off));
        assert_eq!(DeoptStress::parse(" OFF "), Some(DeoptStress::Off));
        assert_eq!(DeoptStress::parse("first"), Some(DeoptStress::First));
        assert_eq!(DeoptStress::parse("First"), Some(DeoptStress::First));
        assert_eq!(
            DeoptStress::parse("random:42:0.25"),
            Some(DeoptStress::Random {
                seed: 42,
                probability: 0.25,
            })
        );
        assert_eq!(
            DeoptStress::parse(" RANDOM:0:0 "),
            Some(DeoptStress::Random {
                seed: 0,
                probability: 0.0,
            })
        );
        assert_eq!(
            DeoptStress::parse("random:7:-0.0"),
            Some(DeoptStress::Random {
                seed: 7,
                probability: 0.0,
            })
        );
        assert_eq!(
            DeoptStress::parse("random:9:1.0"),
            Some(DeoptStress::Random {
                seed: 9,
                probability: 1.0,
            })
        );

        for invalid in [
            "",
            "bogus",
            "random",
            "random:1",
            "random:1:0.5:extra",
            "random::0.5",
            "random:-1:0.5",
            "random:1:-0.01",
            "random:1:1.01",
            "random:1:NaN",
            "random:1:inf",
            "random:1:-inf",
            "random:1:abc",
        ] {
            assert_eq!(
                DeoptStress::parse(invalid),
                None,
                "expected `{invalid}` to be rejected"
            );
        }

        assert_eq!(DeoptStress::from_lookup(|_| None), DeoptStress::Off);
        assert_eq!(
            DeoptStress::from_lookup(|k| (k == "BOA_DEOPT_STRESS").then(|| "first".to_string())),
            DeoptStress::First
        );
        assert_eq!(
            DeoptStress::from_lookup(
                |k| (k == "BOA_DEOPT_STRESS").then(|| "random:1:2".to_string())
            ),
            DeoptStress::Off
        );
    }

    #[test]
    fn parse_env_bool_handles_valid_and_invalid() {
        for truthy in ["1", "true", "TRUE", " on ", "yes"] {
            assert_eq!(parse_env_bool(truthy), Some(true));
        }
        for falsy in ["0", "false", "FALSE", " off ", "no"] {
            assert_eq!(parse_env_bool(falsy), Some(false));
        }
        for invalid in ["", " ", "2", "maybe", "yep"] {
            assert_eq!(parse_env_bool(invalid), None);
        }
    }

    #[test]
    fn heap_options_from_lookup_parses_all_fields() {
        assert_eq!(HeapOptions::from_lookup(|_| None), HeapOptions::default());

        let parsed = HeapOptions::from_lookup(|key| match key {
            "BOA_GC_ZEAL" => Some("full:8".to_string()),
            "BOA_GC_MOVE_ALL" => Some("1".to_string()),
            "BOA_HEAP_VERIFY" => Some("true".to_string()),
            _ => None,
        });
        assert_eq!(
            parsed,
            HeapOptions {
                zeal: GcZeal::FullEvery(8),
                move_all: true,
                verify: true,
            }
        );

        let fallback = HeapOptions::from_lookup(|key| match key {
            "BOA_GC_ZEAL" => Some("full:0".to_string()),
            "BOA_GC_MOVE_ALL" => Some("bogus".to_string()),
            "BOA_HEAP_VERIFY" => Some("0".to_string()),
            _ => None,
        });
        assert_eq!(fallback, HeapOptions::default());
    }

    #[test]
    fn context_heap_options_syncs_zeal_to_heap() {
        let handle = std::thread::spawn(|| {
            let mut context = Context::default();
            assert_eq!(context.heap_options().zeal, GcZeal::Off);
            assert_eq!(context.heap().zeal(), None);

            context.heap_options_mut().zeal = GcZeal::Alloc;
            assert_eq!(context.heap_options().zeal, GcZeal::Alloc);
            assert_eq!(context.heap().zeal(), Some(1));

            context.heap_options_mut().verify = true;
            assert!(context.heap_options().verify);
            assert_eq!(context.heap().zeal(), Some(1));

            context.set_heap_options(HeapOptions {
                zeal: GcZeal::FullEvery(4),
                move_all: true,
                verify: false,
            });
            assert_eq!(
                *context.heap_options(),
                HeapOptions {
                    zeal: GcZeal::FullEvery(4),
                    move_all: true,
                    verify: false,
                }
            );
            assert_eq!(context.heap().zeal(), Some(4));

            context.heap_options_mut().zeal = GcZeal::Off;
            assert_eq!(context.heap().zeal(), None);
        });
        handle.join().unwrap();
    }
}

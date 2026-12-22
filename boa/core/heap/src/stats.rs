//! Heap configuration and garbage collection telemetry.

#![forbid(unsafe_code)]

use std::time::Duration;

/// Default allocation budget before [`crate::Heap::should_collect`] signals a GC cycle (16 `MiB`).
pub const DEFAULT_GC_THRESHOLD_BYTES: usize = 16 * 1024 * 1024;
/// Default external (off-heap, e.g. `ArrayBuffer`) byte growth before triggering a full GC (32 `MiB`).
pub const DEFAULT_EXTERNAL_GC_THRESHOLD_BYTES: usize = 32 * 1024 * 1024;
/// Default cap on empty `ImmixSpace` blocks retained in the free pool (128 blocks = 4 `MiB`).
/// Because `ImmixBlockPool` manages 1 `MiB` reserved OS chunks with cheap per-slot decommit/commit,
/// keeping a modest 4 `MiB` hot pool avoids minor-GC churn without pinning 16 `MiB` of idle RAM.
pub const DEFAULT_MAX_POOLED_BLOCKS: usize = 128;

/// Tuning parameters for [`crate::Heap`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeapConfig {
    /// Initial allocation budget in bytes before [`crate::Heap::should_collect`] returns `true`.
    pub gc_threshold_bytes: usize,
    /// Maximum completely empty `ImmixSpace` blocks kept pooled instead of returned to the OS.
    pub max_pooled_blocks: usize,
    /// Post-GC adaptive threshold growth percentage (e.g. `200` = 2.0x live bytes).
    pub growth_factor_percent: usize,
}

impl Default for HeapConfig {
    fn default() -> Self {
        Self {
            gc_threshold_bytes: DEFAULT_GC_THRESHOLD_BYTES,
            max_pooled_blocks: DEFAULT_MAX_POOLED_BLOCKS,
            growth_factor_percent: 200,
        }
    }
}

impl HeapConfig {
    /// Returns the initial young-generation allocation budget in bytes before a minor GC triggers.
    #[must_use]
    pub const fn young_budget_bytes(&self) -> usize {
        self.gc_threshold_bytes
    }

    pub(crate) fn next_threshold(&self, live_bytes: usize) -> usize {
        (live_bytes.saturating_mul(self.growth_factor_percent.max(100)) / 100)
            .max(self.gc_threshold_bytes)
    }

    pub(crate) fn adapt_young_budget(
        &self,
        current: usize,
        young_allocated: usize,
        promoted: usize,
    ) -> usize {
        let min_budget = self.gc_threshold_bytes.max(1);
        let max_budget = self.gc_threshold_bytes.saturating_mul(4).max(min_budget);
        if young_allocated == 0 {
            return current.clamp(min_budget, max_budget);
        }
        let next = if promoted.saturating_mul(4) <= young_allocated {
            current.saturating_mul(3) / 2
        } else if promoted.saturating_mul(2) >= young_allocated {
            current.saturating_mul(3) / 4
        } else {
            current
        };
        next.clamp(min_budget, max_budget)
    }
}

/// Runtime statistics tracked by [`crate::Heap`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HeapStats {
    /// Completed garbage collection cycles (`minor_collections + full_collections`).
    pub collections: u64,
    /// Completed generational minor GC cycles.
    pub minor_collections: u64,
    /// Completed full-heap GC cycles.
    pub full_collections: u64,
    /// Cumulative bytes allocated across all spaces.
    pub allocated_bytes: usize,
    /// Currently live bytes (last GC survivors plus subsequent allocations).
    pub live_bytes: usize,
    /// Bytes allocated into the young generation since the last GC cycle.
    pub young_allocated_bytes: usize,
    /// Live bytes promoted to the old generation across `ImmixSpace` and `LargeSpace`.
    pub old_live_bytes: usize,
    /// Cumulative bytes reclaimed across completed GC cycles.
    pub reclaimed_bytes: usize,
    /// Cumulative number of live cells relocated by moving GC.
    pub moved_objects: u64,
    /// Cumulative bytes copied across live cells relocated by moving GC.
    pub moved_bytes: usize,
    /// Wall-clock duration of the latest GC cycle.
    pub last_pause: Duration,
    /// Cumulative wall-clock duration spent in GC cycles.
    pub total_pause: Duration,
    /// Number of 32 `KiB` `ImmixSpace` blocks owned by the heap (active + pooled).
    pub immix_blocks: usize,
    /// Number of live allocations in `LargeSpace`.
    pub large_objects: usize,
    /// Number of permanent cells in `PermSpace`.
    pub perm_objects: usize,
    /// Total bytes occupied by `PermSpace` cells.
    pub perm_bytes: usize,
}

//! Heap configuration and garbage collection telemetry.

#![forbid(unsafe_code)]

use std::time::Duration;

/// Default allocation budget before [`crate::Heap::should_collect`] signals a GC cycle (8 `MiB`).
pub const DEFAULT_GC_THRESHOLD_BYTES: usize = 8 * 1024 * 1024;
/// Default cap on empty `ImmixSpace` blocks retained in the free pool (16 blocks = 512 `KiB`).
pub const DEFAULT_MAX_POOLED_BLOCKS: usize = 16;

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
    pub(crate) fn next_threshold(&self, live_bytes: usize) -> usize {
        (live_bytes.saturating_mul(self.growth_factor_percent.max(100)) / 100)
            .max(self.gc_threshold_bytes)
    }
}

/// Runtime statistics tracked by [`crate::Heap`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HeapStats {
    /// Completed garbage collection cycles.
    pub collections: u64,
    /// Cumulative bytes allocated across all spaces.
    pub allocated_bytes: usize,
    /// Currently live bytes (last GC survivors plus subsequent allocations).
    pub live_bytes: usize,
    /// Cumulative bytes reclaimed across completed GC cycles.
    pub reclaimed_bytes: usize,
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

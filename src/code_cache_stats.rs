//! What a runtime's code cache has done, as the host reads it.

use boa_engine::Context;

/// What a runtime's code cache has done since it was set: see
/// [`crate::Runtime::code_cache_stats`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CodeCacheStats {
    /// Modules read back from the cache instead of parsed.
    pub hits: u64,
    /// Modules with no entry, parsed and compiled.
    pub misses: u64,
    /// Modules whose entry was there but not read: not authentic, or refused by Boa as not
    /// well formed for this source, build and realm. They were parsed and compiled.
    pub refused: u64,
    /// Modules compiled and kept for later runs.
    pub stored: u64,
    /// CommonJS modules read back from the cache instead of parsed.
    pub cjs_hits: u64,
    /// CommonJS modules with no entry, parsed and compiled.
    pub cjs_misses: u64,
    /// CommonJS modules whose entry was there but not read, as [`CodeCacheStats::refused`].
    pub cjs_refused: u64,
    /// CommonJS modules compiled and kept for later runs.
    pub cjs_stored: u64,
    /// CommonJS modules never kept: their wrapper compiles to code that cannot be written down
    /// — it declares something in the global scope, which parsing makes and code read back
    /// cannot, or it holds a function not compiled yet, code shared between two places, or a
    /// scope outside the realm's.
    pub cjs_skipped: u64,
    /// A page's classic scripts read back from the cache instead of parsed.
    pub script_hits: u64,
    /// Classic scripts with no entry, parsed and compiled.
    pub script_misses: u64,
    /// Classic scripts whose entry was there but not read, as [`CodeCacheStats::refused`].
    pub script_refused: u64,
    /// Classic scripts compiled and kept for later runs.
    pub script_stored: u64,
    /// Classic scripts never kept: they declare something in the global scope (a top-level
    /// `var`, `let`, `const`, function or class), which parsing makes and code read back cannot.
    pub script_skipped: u64,
    /// Runs on the default folder that found a loaded file in the mark, and so enabled the cache,
    /// compiled and wrote the pack.
    pub mark_hits: u64,
}

/// What the runtime's cache has done, if it keeps one.
pub(crate) fn stats(context: &Context) -> Option<CodeCacheStats> {
    crate::shared(context)
        .code_cache
        .borrow()
        .as_ref()
        .map(|cache| cache.stats())
}

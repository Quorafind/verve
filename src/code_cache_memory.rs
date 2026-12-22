//! What a runtime's code cache keeps in memory, for a host that reports its own (see
//! [`crate::Runtime::code_cache_memory`]).

use boa_engine::Context;

/// What a runtime's code cache keeps in memory.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CodeCacheMemory {
    /// The entries of the pack as it was opened, each a key and a place in the file.
    pub index_entries: u64,
    /// The entries this run read.
    pub used_entries: u64,
    /// The entries compiled and not written yet.
    pub pending_entries: u64,
    /// The bytes of code of those.
    pub pending_bytes: u64,
}

/// The pack's index and the entries not written yet; the code of an entry read back is not kept
/// here (it becomes the module's own). `None` without a cache.
pub(crate) fn memory(context: &Context) -> Option<CodeCacheMemory> {
    let shared = crate::shared(context);
    let cache = shared.code_cache.borrow();
    let state = cache.as_ref()?.state.borrow();
    Some(CodeCacheMemory {
        index_entries: state.index.len() as u64,
        used_entries: state.used.len() as u64,
        pending_entries: (state.pending.len() + state.deferred.len()) as u64,
        pending_bytes: state
            .pending
            .iter()
            .map(|(_, code, _)| code.len() as u64)
            .sum::<u64>()
            + state.deferred.bytes() as u64,
    })
}

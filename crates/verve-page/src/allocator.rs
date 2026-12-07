//! Global allocator purge hook.
//!
//! Binary targets that install a purging global allocator (such as `mimalloc`) register their
//! collection callback once at startup via [`register_purge`]. Isolates call [`purge`] after an
//! idle garbage collection sweep so freed heap pages are returned promptly to the operating system
//! rather than lingering in private committed memory.

use std::sync::OnceLock;

static PURGE: OnceLock<fn()> = OnceLock::new();

/// Registers the process-wide allocator purge function. Subsequent calls are ignored.
pub fn register_purge(purge: fn()) {
    let _ = PURGE.set(purge);
}

/// Returns unused allocator pages to the operating system if a purge hook was registered.
pub fn purge() {
    if let Some(purge) = PURGE.get() {
        purge();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    static CALLS: AtomicUsize = AtomicUsize::new(0);

    fn count_purge() {
        CALLS.fetch_add(1, Ordering::Relaxed);
    }

    #[test]
    fn registered_purge_hook_is_invoked() {
        register_purge(count_purge);
        let before = CALLS.load(Ordering::Relaxed);
        purge();
        assert!(CALLS.load(Ordering::Relaxed) > before);
    }
}

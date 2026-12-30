//! Global allocator purge hook.
//!
//! Binary targets that install a purging global allocator (such as `mimalloc`) register their
//! collection callback once at startup via [`register_purge`]. Isolates call [`purge`] after an
//! idle garbage collection sweep so freed heap pages are returned promptly to the operating system
//! rather than lingering in private committed memory.

use std::sync::OnceLock;

static PURGE: OnceLock<fn()> = OnceLock::new();
static THREAD_PURGE: OnceLock<fn()> = OnceLock::new();

/// 进程级分配器可单独合并工作线程空闲时的回收请求。
pub fn register_thread_purge(purge: fn()) {
    let _ = THREAD_PURGE.set(purge);
}

/// 仅在当前线程结束一批工作时调用。默认仍在本线程归还分配器缓存。
pub fn purge_thread() {
    if let Some(purge) = THREAD_PURGE.get().or_else(|| PURGE.get()) {
        purge();
    }
}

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

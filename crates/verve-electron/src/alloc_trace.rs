//! `alloc-trace` (a cargo feature of the `electron` binary, off by default): a global allocator
//! that counts the live bytes each thread allocated, for the memory trace, which prints them as
//! `alloc_<thread name>`.
//!
//! Each allocation carries a header with the index of the thread that made it, so a free on
//! another thread still takes the bytes from the thread that allocated them. The header costs 16
//! bytes (more for a large alignment) and every call a few atomic operations: a trace build is for
//! measuring memory, not time.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicI64, AtomicU32, AtomicUsize, Ordering};

/// How many threads are told apart; the rest share the last.
const THREADS: usize = 512;

static NEXT: AtomicUsize = AtomicUsize::new(0);
/// Per tag ([`verve::alloc_tag`]) and thread, by `tag * THREADS + thread`.
const TAGS: usize = verve::alloc_tag::NAMES.len();
static LIVE: [AtomicI64; THREADS * TAGS] = [const { AtomicI64::new(0) }; THREADS * TAGS];
static PEAK: [AtomicI64; THREADS * TAGS] = [const { AtomicI64::new(0) }; THREADS * TAGS];
static IDS: [AtomicU32; THREADS] = [const { AtomicU32::new(0) }; THREADS];

thread_local! {
    // A `const` thread-local without a destructor allocates nothing, so the allocator may read it.
    static SLOT: Cell<usize> = const { Cell::new(usize::MAX) };
}

fn slot() -> usize {
    SLOT.try_with(|slot| {
        if slot.get() == usize::MAX {
            let at = NEXT.fetch_add(1, Ordering::Relaxed).min(THREADS - 1);
            IDS[at].store(os_thread_id(), Ordering::Relaxed);
            slot.set(at);
        }
        slot.get()
    })
    .unwrap_or(THREADS - 1)
}

#[cfg(windows)]
fn os_thread_id() -> u32 {
    // SAFETY: takes no arguments and only reads the calling thread's id.
    unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }
}

#[cfg(not(windows))]
fn os_thread_id() -> u32 {
    0
}

/// The counting allocator: `System`, with a header.
pub struct Counting;

fn header(layout: Layout) -> usize {
    layout.align().max(16)
}

// SAFETY: every method forwards to `System` with a layout that is the caller's plus a header of
// `header(layout)` bytes (a multiple of the alignment, at least 16), and gives back or takes back
// the pointer that many bytes past the start, where the thread's slot is written.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let head = header(layout);
        let Some(total) = layout.size().checked_add(head) else {
            return std::ptr::null_mut();
        };
        let Ok(whole) = Layout::from_size_align(total, layout.align()) else {
            return std::ptr::null_mut();
        };
        // SAFETY: `whole` was validated by `Layout::from_size_align` with caller's alignment.
        let base = unsafe { System.alloc(whole) };
        if base.is_null() {
            return base;
        }
        let at = slot() + (verve::alloc_tag::current() as usize).min(TAGS - 1) * THREADS;
        let now =
            LIVE[at].fetch_add(layout.size() as i64, Ordering::Relaxed) + layout.size() as i64;
        PEAK[at].fetch_max(now, Ordering::Relaxed);
        // SAFETY: the header is `head >= 16` bytes, and the slot goes in its last 8.
        unsafe {
            let user = base.add(head);
            user.sub(8).cast::<usize>().write_unaligned(at);
            user
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let head = header(layout);
        // SAFETY: `ptr` came from `alloc` above with this layout, so the header is before it.
        unsafe {
            let at = ptr.sub(8).cast::<usize>().read_unaligned();
            LIVE[at.min(THREADS * TAGS - 1)].fetch_sub(layout.size() as i64, Ordering::Relaxed);
            let whole = Layout::from_size_align_unchecked(layout.size() + head, layout.align());
            System.dealloc(ptr.sub(head), whole);
        }
    }
}

/// `(operating system thread id, tag, live bytes, peak bytes)` of every thread and tag that
/// allocated.
pub(crate) fn by_thread() -> Vec<(u32, usize, i64, i64)> {
    let used = NEXT.load(Ordering::Relaxed).min(THREADS);
    let mut out = Vec::new();
    for tag in 0..TAGS {
        for at in 0..used {
            let (live, peak) = (
                LIVE[tag * THREADS + at].load(Ordering::Relaxed),
                PEAK[tag * THREADS + at].load(Ordering::Relaxed),
            );
            if live != 0 || peak != 0 {
                out.push((IDS[at].load(Ordering::Relaxed), tag, live, peak));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[global_allocator]
    static COUNTED: Counting = Counting;

    /// Live bytes of the calling thread under `tag`.
    fn live_under(tag: u8) -> i64 {
        let me = os_thread_id();
        by_thread()
            .into_iter()
            .filter(|(id, at, ..)| *id == me && *at == usize::from(tag))
            .map(|(_, _, live, _)| live)
            .sum()
    }

    #[test]
    fn what_a_scope_allocates_is_counted_under_its_tag() {
        let before = live_under(verve::alloc_tag::CASCADE);
        let held = {
            let _scope = verve::alloc_tag::scope(verve::alloc_tag::CASCADE);
            vec![0u8; 1 << 20]
        };
        assert!(live_under(verve::alloc_tag::CASCADE) >= before + (1 << 20));
        drop(held);
        assert!(live_under(verve::alloc_tag::CASCADE) < before + (1 << 20));
    }
}

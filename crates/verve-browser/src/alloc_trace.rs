//! Opt-in per-thread and per-`alloc_tag` live allocation tracer (`--features alloc-trace`)
//! wrapping `MiMalloc` to attribute every megabyte of heap memory with zero effect on default builds.

use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

const MAX_THREADS: usize = 128;
const TAGS: usize = verve::alloc_tag::NAMES.len();

static NEXT_SLOT: AtomicUsize = AtomicUsize::new(0);
static LIVE: [AtomicI64; MAX_THREADS * TAGS] = [const { AtomicI64::new(0) }; MAX_THREADS * TAGS];
static PEAK: [AtomicI64; MAX_THREADS * TAGS] = [const { AtomicI64::new(0) }; MAX_THREADS * TAGS];
static THREAD_NAMES: Mutex<Option<HashMap<usize, String>>> = Mutex::new(None);
// Size buckets: <=64, <=256, <=1K, <=4K, <=16K, <=64K, <=256K, <=1M, >1M
const BUCKET_LIMITS: [usize; 8] = [64, 256, 1024, 4096, 16384, 65536, 262_144, 1_048_576];
static BUCKET_LIVE: [AtomicI64; 9] = [const { AtomicI64::new(0) }; 9];
static BUCKET_COUNT: [AtomicI64; 9] = [const { AtomicI64::new(0) }; 9];

thread_local! {
    static SLOT: Cell<usize> = const { Cell::new(usize::MAX) };
    static IN_REGISTER: Cell<bool> = const { Cell::new(false) };
}

fn bucket_for(size: usize) -> usize {
    for (i, &lim) in BUCKET_LIMITS.iter().enumerate() {
        if size <= lim {
            return i;
        }
    }
    BUCKET_LIMITS.len()
}

fn current_slot() -> usize {
    SLOT.try_with(|cell| {
        let cur = cell.get();
        if cur != usize::MAX {
            return cur;
        }
        let assigned = NEXT_SLOT
            .fetch_add(1, Ordering::Relaxed)
            .min(MAX_THREADS - 1);
        cell.set(assigned);
        let _ = IN_REGISTER.try_with(|flag| {
            if !flag.replace(true) {
                let name = std::thread::current()
                    .name()
                    .unwrap_or("unnamed")
                    .to_owned();
                if let Ok(mut guard) = THREAD_NAMES.lock() {
                    guard
                        .get_or_insert_with(HashMap::new)
                        .insert(assigned, name);
                }
                flag.set(false);
            }
        });
        assigned
    })
    .unwrap_or(MAX_THREADS - 1)
}

/// Counting wrapper over `mimalloc_safe::MiMalloc`.
pub struct TracingMiMalloc;

const INNER: mimalloc_safe::MiMalloc = mimalloc_safe::MiMalloc;

#[inline]
fn header_bytes(layout: Layout) -> usize {
    layout.align().max(16)
}

// SAFETY: Every allocation prepends a `header_bytes(layout)` aligned prefix storing the
// `slot_tag` index and returns the properly aligned user pointer; `dealloc` recovers
// the exact original pointer and layout.
unsafe impl GlobalAlloc for TracingMiMalloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let head = header_bytes(layout);
        let Some(total) = layout.size().checked_add(head) else {
            return std::ptr::null_mut();
        };
        let Ok(whole) = Layout::from_size_align(total, layout.align()) else {
            return std::ptr::null_mut();
        };
        // SAFETY: `whole` is a valid layout with the caller's alignment.
        let base = unsafe { INNER.alloc(whole) };
        if base.is_null() {
            return base;
        }
        let slot = current_slot();
        let tag = (verve::alloc_tag::current() as usize).min(TAGS - 1);
        let idx = tag * MAX_THREADS + slot;
        let sz = layout.size() as i64;
        let now = LIVE[idx].fetch_add(sz, Ordering::Relaxed) + sz;
        PEAK[idx].fetch_max(now, Ordering::Relaxed);
        let b = bucket_for(layout.size());
        BUCKET_LIVE[b].fetch_add(sz, Ordering::Relaxed);
        BUCKET_COUNT[b].fetch_add(1, Ordering::Relaxed);
        // SAFETY: `head >= 16` guarantees room for a `usize` at `user - 8`.
        unsafe {
            let user = base.add(head);
            user.sub(8).cast::<usize>().write_unaligned(idx);
            user
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let head = header_bytes(layout);
        // SAFETY: `ptr` was returned by `alloc` with the same `layout`.
        unsafe {
            let idx = ptr.sub(8).cast::<usize>().read_unaligned();
            let sz = layout.size() as i64;
            if idx < MAX_THREADS * TAGS {
                LIVE[idx].fetch_sub(sz, Ordering::Relaxed);
            }
            let b = bucket_for(layout.size());
            BUCKET_LIVE[b].fetch_sub(sz, Ordering::Relaxed);
            BUCKET_COUNT[b].fetch_sub(1, Ordering::Relaxed);
            let whole = Layout::from_size_align_unchecked(layout.size() + head, layout.align());
            INNER.dealloc(ptr.sub(head), whole);
        }
    }
}

/// Prints live and peak allocations grouped by thread name, `alloc_tag`, and allocation size bucket.
pub fn dump_summary() {
    let used = NEXT_SLOT.load(Ordering::Relaxed).min(MAX_THREADS);
    let names = THREAD_NAMES
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_default();
    let mut by_thread: HashMap<String, (i64, i64, [i64; TAGS])> = HashMap::new();
    let mut by_tag = [0i64; TAGS];
    let mut grand_live = 0i64;
    for slot in 0..used {
        let tname = names
            .get(&slot)
            .cloned()
            .unwrap_or_else(|| format!("thread-{slot}"));
        let entry = by_thread.entry(tname).or_insert((0, 0, [0; TAGS]));
        for tag in 0..TAGS {
            let idx = tag * MAX_THREADS + slot;
            let live = LIVE[idx].load(Ordering::Relaxed);
            let peak = PEAK[idx].load(Ordering::Relaxed);
            entry.0 += live;
            entry.1 += peak;
            entry.2[tag] += live;
            by_tag[tag] += live;
            grand_live += live;
        }
    }
    let mut rows: Vec<_> = by_thread.into_iter().collect();
    rows.sort_by_key(|(_, (live, _, _))| std::cmp::Reverse(*live));
    eprintln!(
        "[alloc] TOTAL_LIVE={:.1}MB",
        grand_live as f64 / 1_048_576.0
    );
    let tag_parts: Vec<String> = verve::alloc_tag::NAMES
        .iter()
        .enumerate()
        .filter(|(i, _)| by_tag[*i].abs() >= 512 * 1024)
        .map(|(i, name)| format!("{name}={:.1}MB", by_tag[i] as f64 / 1_048_576.0))
        .collect();
    eprintln!("[alloc] BY_TAG: {}", tag_parts.join(" "));
    for (name, (live, peak, tags)) in rows.into_iter().take(12) {
        if live.abs() < 256 * 1024 && peak < 2 * 1024 * 1024 {
            continue;
        }
        let sub: Vec<String> = verve::alloc_tag::NAMES
            .iter()
            .enumerate()
            .filter(|(i, _)| tags[*i].abs() >= 512 * 1024)
            .map(|(i, n)| format!("{n}:{:.1}M", tags[i] as f64 / 1_048_576.0))
            .collect();
        eprintln!(
            "[alloc]   {:<24} live={:6.1}MB peak={:6.1}MB [{}]",
            name,
            live as f64 / 1_048_576.0,
            peak as f64 / 1_048_576.0,
            sub.join(" ")
        );
    }
    let bnames = [
        "<=64B", "<=256B", "<=1K", "<=4K", "<=16K", "<=64K", "<=256K", "<=1M", ">1M",
    ];
    let bparts: Vec<String> = bnames
        .iter()
        .enumerate()
        .map(|(i, n)| {
            format!(
                "{n}:{:.1}MB({})",
                BUCKET_LIVE[i].load(Ordering::Relaxed) as f64 / 1_048_576.0,
                BUCKET_COUNT[i].load(Ordering::Relaxed)
            )
        })
        .collect();
    eprintln!("[alloc] BUCKETS: {}", bparts.join(" "));
}

//! Off-thread background T2 MIR optimization and Cranelift compilation (Moving-GC safe).
//!
//! Main-thread bytecode-to-MIR construction (`build_mir_from_bytecode` / `build_osr_mir_from_bytecode`)
//! captures a pure-data [`boa_mir::Func`] (zero GC pointers) while keeping all live heap roots
//! (`FeedbackVector`, `SharedFunctionInfo`, `CodeBlock`, constant pool cells, etc.) rooted inside
//! [`Vm::bg_opt`] and traced by [`Vm::trace_heap_roots`].
//!
//! A lazily-started process-wide pool of worker threads runs `run_default_pipeline`,
//! `fuse_string_add_chains`, and `lower_and_compile` completely off the page/script thread so T1
//! keeps executing without Cranelift compilation stalls.

#![cfg_attr(not(test), forbid(clippy::unwrap_used))]

use std::cell::Cell;
use std::collections::VecDeque;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use boa_heap::{CellPtr, RawValue, Trace, Visitor, cell_ptr_from_raw_value, raw_value_slot_ref};
use boa_mir::lower::LowerOptions;

use boa_core::Context;
use boa_core::heap::HeapBox;
use boa_core::vm::CodeBlock;

use super::{CompiledMirData, OptCompileMeta, optimize_and_lower_mir};

/// Default worker thread cap for shared background T2 compilation (up to 4 workers on
/// multi-core hosts so compilation bursts like DeltaBlue/RayTrace drain in parallel).
const MIN_BG_WORKER_THREADS: usize = 1;
const MAX_BG_WORKER_THREADS: usize = 4;
static WORKER_LIMIT: OnceLock<usize> = OnceLock::new();

/// Caps the process-wide pool of background T2 compilers without starting any threads.
///
/// Call before creating the first JIT context. Returns false if a limit was already set
/// or the pool has started. The request cannot raise the default cap or disable JIT.
#[must_use]
pub fn set_background_jit_worker_limit(limit: std::num::NonZeroUsize) -> bool {
    WORKER_LIMIT.set(limit.get()).is_ok()
}

fn worker_count(limit: &OnceLock<usize>, available: usize) -> usize {
    let requested = *limit.get_or_init(|| MAX_BG_WORKER_THREADS);
    requested
        .min(available)
        .clamp(MIN_BG_WORKER_THREADS, MAX_BG_WORKER_THREADS)
}

/// Maximum concurrent in-flight background T2 jobs per VM to bound memory under bursty loads.
const MAX_IN_FLIGHT_PER_VM: usize = 32;

/// Returns whether background T2 compilation is enabled (`BOA_BG_JIT=0|off|false|no` disables it).
#[inline]
pub(crate) fn bg_jit_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| match std::env::var("BOA_BG_JIT") {
        Ok(v) => !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no"
        ),
        Err(_) => true,
    })
}

/// Pure-`Send` work item sent to the shared background T2 compiler pool (contains zero GC pointers).
struct BgCompileRequest {
    job_id: u64,
    priority: u32,
    func: boa_mir::Func,
    lower_opts: LowerOptions,
    result_tx: mpsc::Sender<BgCompileResult>,
    ready_count: Arc<AtomicUsize>,
}

/// Pure-`Send` compilation outcome sent back to the owning VM thread.
pub(super) struct BgCompileResult {
    pub(super) job_id: u64,
    pub(super) compiled: Option<CompiledMirData>,
    pub(super) bg_us: u128,
}

/// Main-thread metadata and GC-traced roots retained while a T2 job compiles off-thread.
pub(super) struct PendingBgJob {
    pub(super) job_id: u64,
    pub(super) osr_pc: Option<u32>,
    pub(super) fb_cell: Cell<RawValue>,
    pub(super) sfi_cell: Cell<RawValue>,
    pub(super) base_code_cell: Cell<RawValue>,
    pub(super) global_cell: Cell<RawValue>,
    pub(super) expected_fn: Cell<RawValue>,
    pub(super) cb: HeapBox<CodeBlock>,
    pub(super) const_cells: Box<[Cell<RawValue>]>,
    pub(super) meta: OptCompileMeta,
    pub(super) bc_len: usize,
    pub(super) mir_insts: usize,
    pub(super) build_us: u128,
    pub(super) invocs: u32,
    pub(super) ticks: u16,
    pub(super) deopts: u16,
}

impl PendingBgJob {
    #[inline]
    pub(super) fn raw_or_null(cell: Option<CellPtr>) -> Cell<RawValue> {
        let raw = cell
            .and_then(CellPtr::to_raw_value)
            .unwrap_or(RawValue::NULL);
        Cell::new(raw)
    }

    #[inline]
    pub(super) fn cell_of(slot: &Cell<RawValue>) -> Option<CellPtr> {
        cell_ptr_from_raw_value(slot.get())
    }
}

struct BgWorkerPool {
    queue: Arc<(Mutex<VecDeque<BgCompileRequest>>, Condvar)>,
}

impl BgWorkerPool {
    fn global() -> &'static Self {
        static POOL: OnceLock<BgWorkerPool> = OnceLock::new();
        POOL.get_or_init(|| {
            let queue = Arc::new((
                Mutex::new(VecDeque::<BgCompileRequest>::new()),
                Condvar::new(),
            ));
            let available = std::thread::available_parallelism()
                .map_or(MIN_BG_WORKER_THREADS, std::num::NonZeroUsize::get);
            let worker_count = worker_count(&WORKER_LIMIT, available);
            for idx in 0..worker_count {
                let q = Arc::clone(&queue);
                drop(
                    std::thread::Builder::new()
                        .name(format!("boa-t2-worker-{idx}"))
                        .spawn(move || worker_loop(&q)),
                );
            }
            BgWorkerPool { queue }
        })
    }

    fn push(&self, req: BgCompileRequest) {
        let (lock, cv) = &*self.queue;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        // Shortest-job-first ordering (with OSR boosted) prevents multi-tens-of-ms large CFGs
        // from head-of-line blocking tiny hot leaf functions.
        let pos = guard
            .iter()
            .position(|existing| req.priority < existing.priority)
            .unwrap_or(guard.len());
        guard.insert(pos, req);
        cv.notify_one();
    }
}

/// Idle timeout after which a background T2 worker drops its peak-sized Cranelift/regalloc2
/// scratch arenas (`CLIF_CTX_CACHE` / `BUILDER_CTX_CACHE`) so compilation bursts never pin
/// tens of megabytes permanently on global worker threads.
const BG_CACHE_IDLE_RELEASE: Duration = Duration::from_millis(200);

/// MIR instruction count above which a single T2 compile immediately releases thread-local
/// Cranelift/regalloc2 scratch buffers once the queue is idle so outlier large functions do not
/// retain peak arenas without causing mid-burst allocator thrashing.
const LARGE_MIR_CACHE_RESET_INSTS: usize = 4096;

fn worker_loop(queue: &(Mutex<VecDeque<BgCompileRequest>>, Condvar)) {
    let (lock, cv) = queue;
    let mut caches_dirty = false;
    loop {
        let req = {
            let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(item) = guard.pop_front() {
                    break item;
                }
                if caches_dirty {
                    let (next_guard, wait_res) = cv
                        .wait_timeout(guard, BG_CACHE_IDLE_RELEASE)
                        .unwrap_or_else(|e| e.into_inner());
                    guard = next_guard;
                    if wait_res.timed_out() && guard.is_empty() {
                        drop(guard);
                        boa_mir::lower::clear_thread_caches();
                        boa_heap::purge_thread_allocator();
                        caches_dirty = false;
                        guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    }
                } else {
                    guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
            }
        };
        let mir_insts = req.func.insts.len();
        let start = Instant::now();
        let compiled = catch_unwind(AssertUnwindSafe(|| {
            optimize_and_lower_mir(req.func, req.lower_opts)
        }))
        .ok()
        .flatten();
        let bg_us = start.elapsed().as_micros();
        if mir_insts >= LARGE_MIR_CACHE_RESET_INSTS && lock.lock().is_ok_and(|g| g.is_empty()) {
            boa_mir::lower::clear_thread_caches();
            boa_heap::purge_thread_allocator();
            caches_dirty = false;
        } else {
            caches_dirty = true;
        }
        let res = BgCompileResult {
            job_id: req.job_id,
            compiled,
            bg_us,
        };
        if req.result_tx.send(res).is_ok() {
            req.ready_count.fetch_add(1, Ordering::Release);
        }
    }
}

/// Per-VM state tracking in-flight background T2 compilations and their moving-GC roots.
pub(crate) struct BgOptState {
    next_job_id: u64,
    in_flight: Vec<PendingBgJob>,
    result_tx: mpsc::Sender<BgCompileResult>,
    result_rx: mpsc::Receiver<BgCompileResult>,
    ready_count: Arc<AtomicUsize>,
}

impl fmt::Debug for BgOptState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BgOptState")
            .field("in_flight", &self.in_flight.len())
            .field("ready_count", &self.ready_count.load(Ordering::Relaxed))
            .finish()
    }
}

impl BgOptState {
    #[must_use]
    pub(crate) fn new() -> Self {
        let (result_tx, result_rx) = mpsc::channel();
        Self {
            next_job_id: 1,
            in_flight: Vec::new(),
            result_tx,
            result_rx,
            ready_count: Arc::new(AtomicUsize::new(0)),
        }
    }

    #[inline]
    pub(crate) fn has_ready(&self) -> bool {
        self.ready_count.load(Ordering::Acquire) != 0
    }

    #[inline]
    pub(crate) fn can_enqueue(&self) -> bool {
        self.in_flight.len() < MAX_IN_FLIGHT_PER_VM
    }

    #[inline]
    pub(crate) fn next_id(&mut self) -> u64 {
        let id = self.next_job_id;
        self.next_job_id = self.next_job_id.wrapping_add(1);
        id
    }

    pub(super) fn enqueue(
        &mut self,
        job: PendingBgJob,
        func: boa_mir::Func,
        lower_opts: LowerOptions,
    ) {
        let mir_cost = u32::try_from(job.mir_insts).unwrap_or(u32::MAX);
        let priority = if job.osr_pc.is_some() {
            mir_cost / 2
        } else {
            mir_cost
        };
        let req = BgCompileRequest {
            job_id: job.job_id,
            priority,
            func,
            lower_opts,
            result_tx: self.result_tx.clone(),
            ready_count: Arc::clone(&self.ready_count),
        };
        self.in_flight.push(job);
        BgWorkerPool::global().push(req);
    }

    /// Traces all exact heap roots owned by in-flight background compilation jobs so moving GC
    /// updates every `Cell<RawValue>` and `HeapBox<CodeBlock>` in place.
    pub(crate) fn trace_roots(&self, visitor: &mut Visitor) {
        for job in &self.in_flight {
            visitor.visit_raw_value_slot(raw_value_slot_ref(&job.fb_cell));
            visitor.visit_raw_value_slot(raw_value_slot_ref(&job.sfi_cell));
            visitor.visit_raw_value_slot(raw_value_slot_ref(&job.base_code_cell));
            visitor.visit_raw_value_slot(raw_value_slot_ref(&job.global_cell));
            visitor.visit_raw_value_slot(raw_value_slot_ref(&job.expected_fn));
            for slot in &job.const_cells {
                visitor.visit_raw_value_slot(raw_value_slot_ref(slot));
            }
            Trace::trace(&job.cb, visitor);
        }
    }

    fn drain_ready(&mut self) -> Vec<(PendingBgJob, BgCompileResult)> {
        let mut ready = Vec::new();
        while let Ok(res) = self.result_rx.try_recv() {
            let _ = self
                .ready_count
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                    Some(n.saturating_sub(1))
                });
            if let Some(pos) = self.in_flight.iter().position(|j| j.job_id == res.job_id) {
                let job = self.in_flight.swap_remove(pos);
                ready.push((job, res));
            }
        }
        ready
    }

    /// Drops all pending background compilation roots and drains any unconsumed results so an
    /// idle/hibernated context can reclaim JIT and feedback heap memory without installing stale
    /// code later.
    pub(crate) fn clear_in_flight(&mut self) {
        for job in self.in_flight.drain(..) {
            if let Some(fb) = PendingBgJob::cell_of(&job.fb_cell) {
                boa_core::vm::feedback::FeedbackVector::clear_flags(
                    fb,
                    boa_jit_abi::feedback_flags::T2_QUEUED,
                );
            }
        }
        self.in_flight.shrink_to_fit();
        while self.result_rx.try_recv().is_ok() {}
        self.ready_count.store(0, Ordering::Release);
    }
}

use crate::baseline::state::{jit_state, jit_state_mut};

/// Drains and installs all completed background T2 compilations onto the active VM.
///
/// Fast path when nothing is ready is a single relaxed/acquire atomic load (< 1 ns).
#[inline]
pub(crate) fn poll_bg_compiles(context: &mut Context) {
    if !jit_state(context).bg_opt.has_ready() {
        return;
    }
    poll_bg_compiles_slow(context);
}

#[cold]
#[inline(never)]
fn poll_bg_compiles_slow(context: &mut Context) {
    let completed = jit_state_mut(context).bg_opt.drain_ready();
    for (job, res) in completed {
        super::install_bg_compiled(context, job, res);
    }
}

/// Blocks up to `max_wait` waiting for at least one in-flight background T2 compilation for
/// `context` to finish (e.g. an OSR-rejected hot function that was pre-enqueued on the previous
/// call and is almost done) and installs any completed results immediately.
pub(crate) fn wait_and_poll_bg_compiles(context: &mut Context, max_wait: Duration) {
    if jit_state(context).bg_opt.has_ready() {
        poll_bg_compiles_slow(context);
        return;
    }
    if jit_state(context).bg_opt.in_flight.is_empty() {
        return;
    }
    let received = {
        let state = &mut jit_state_mut(context).bg_opt;
        match state.result_rx.recv_timeout(max_wait) {
            Ok(res) => {
                let _ = state
                    .ready_count
                    .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                        Some(n.saturating_sub(1))
                    });
                state
                    .in_flight
                    .iter()
                    .position(|j| j.job_id == res.job_id)
                    .map(|pos| (state.in_flight.swap_remove(pos), res))
            }
            Err(_) => None,
        }
    };
    if let Some((job, res)) = received {
        super::install_bg_compiled(context, job, res);
    }
    poll_bg_compiles(context);
}

#[test]
fn worker_limit_respects_process_and_host_budgets() {
    let defaults = OnceLock::new();
    assert_eq!(worker_count(&defaults, 64), 4);
    assert!(defaults.set(2).is_err());
    let limited = OnceLock::from(2);
    assert_eq!(worker_count(&limited, 1), 1);
    assert_eq!(worker_count(&limited, 16), 2);
    assert_eq!(worker_count(&OnceLock::from(1), 32), 1);
    assert_eq!(worker_count(&OnceLock::from(100), 64), 4);
    assert_eq!(worker_count(&OnceLock::new(), 0), 1);
}

/// Blocks until all in-flight background T2 jobs for `context` complete and installs them.
#[cfg(test)]
pub(crate) fn wait_bg_compiles_for_test(context: &mut Context) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !jit_state(context).bg_opt.in_flight.is_empty() && Instant::now() < deadline {
        if jit_state(context).bg_opt.has_ready() {
            poll_bg_compiles_slow(context);
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    poll_bg_compiles(context);
}

//! Background JIT compilation thread.
//!
//! When [`JitOptions::background`](super::JitOptions::background) is enabled and `threshold > 0`,
//! hot functions are snapshotted into a `Send` [`CompileInput`] and compiled off the JavaScript
//! thread so Cranelift never stalls start-up or event-loop turns.
//!
//! A single lazily spawned process-wide worker owns the Cranelift `ISA` and picks the shortest
//! bytecode in its bounded queue first, so small hot loops compile in a few milliseconds even if
//! a very large function is queued beside them. Each [`JitVm`](super::JitVm) carries a
//! cancellation flag that is set on drop so jobs from dead contexts are skipped without blocking
//! teardown.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
};

use super::compiler::{self, CompileError, CompileInput, CompiledBytes};

/// Maximum number of queued jobs waiting for the worker thread across the process.
const MAX_QUEUED: usize = 64;

/// Maximum number of concurrent background compilations a single context may have in flight.
pub(super) const MAX_IN_FLIGHT: usize = 16;

/// What the background worker produced for one [`CompileInput`].
pub(super) enum Outcome {
    Ready(CompiledBytes),
    Rejected(CompileError),
    Panicked,
}

/// Shared hand-off slot between the worker thread and a single [`JitSlot`](super::JitSlot).
pub(super) struct Pending {
    ready: AtomicBool,
    outcome: Mutex<Option<Outcome>>,
}

impl Pending {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            ready: AtomicBool::new(false),
            outcome: Mutex::new(None),
        })
    }

    /// Lock-free check used on the interpreter's hot loop back-edge and call entry.
    pub(super) fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    /// Takes the finished outcome once [`Self::is_ready`] returned `true`.
    pub(super) fn take(&self) -> Option<Outcome> {
        self.outcome
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    fn complete(&self, outcome: Outcome) {
        let mut guard = self
            .outcome
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(outcome);
        drop(guard);
        self.ready.store(true, Ordering::Release);
    }
}

struct Job {
    input: CompileInput,
    pending: Arc<Pending>,
    cancelled: Arc<AtomicBool>,
    in_flight: Arc<AtomicUsize>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.in_flight.fetch_sub(1, Ordering::Relaxed);
    }
}

struct Queue {
    jobs: Mutex<Vec<Job>>,
    wake: Condvar,
}

static WORKER: OnceLock<Option<Arc<Queue>>> = OnceLock::new();

fn worker_queue() -> Option<&'static Arc<Queue>> {
    WORKER
        .get_or_init(|| {
            let queue = Arc::new(Queue {
                jobs: Mutex::new(Vec::new()),
                wake: Condvar::new(),
            });
            let worker = Arc::clone(&queue);
            thread::Builder::new()
                .name("boa-jit".into())
                .spawn(move || run_worker(&worker))
                .ok()?;
            Some(queue)
        })
        .as_ref()
}

/// Queues `input` for compilation on the background worker, returning a handle the context polls
/// without locking. Returns `None` if the queue is full or the worker thread could not start.
pub(super) fn enqueue(
    input: CompileInput,
    cancelled: Arc<AtomicBool>,
    in_flight: Arc<AtomicUsize>,
) -> Option<Arc<Pending>> {
    let queue = worker_queue()?;
    let mut jobs = queue
        .jobs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    jobs.retain(|job| !job.cancelled.load(Ordering::Relaxed));
    if jobs.len() >= MAX_QUEUED {
        return None;
    }
    in_flight.fetch_add(1, Ordering::Relaxed);
    let pending = Pending::new();
    jobs.push(Job {
        input,
        pending: Arc::clone(&pending),
        cancelled,
        in_flight,
    });
    drop(jobs);
    queue.wake.notify_one();
    Some(pending)
}

fn run_worker(queue: &Queue) {
    loop {
        let job = {
            let mut jobs = queue
                .jobs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                jobs.retain(|job| !job.cancelled.load(Ordering::Relaxed));
                if !jobs.is_empty() {
                    break;
                }
                jobs = queue
                    .wake
                    .wait(jobs)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            // Compile the smallest queued bytecode first so hot loops are not blocked behind a
            // huge start-up function.
            let shortest = jobs
                .iter()
                .enumerate()
                .min_by_key(|(_, job)| job.input.bytecode.bytes.len())
                .map_or(0, |(index, _)| index);
            jobs.swap_remove(shortest)
        };

        if job.cancelled.load(Ordering::Relaxed) {
            continue;
        }
        let compiled = catch_unwind(AssertUnwindSafe(|| compiler::compile_bytes(&job.input)));
        if job.cancelled.load(Ordering::Relaxed) {
            continue;
        }
        let outcome = match compiled {
            Ok(Ok(bytes)) => Outcome::Ready(bytes),
            Ok(Err(error)) => Outcome::Rejected(error),
            Err(_) => Outcome::Panicked,
        };
        job.pending.complete(outcome);
    }
}

//! Minimal libuv 1.x ABI-compatible event-loop, handle, mutex, thread, and clock shim.
//!
//! Exports the subset of `uv_*` symbols used by Node-API addons (such as `sqlite3` and Node's
//! official N-API conformance suite) without linking C libuv. Handle state is tracked externally
//! by pointer address in [`UvLoop`] rather than writing private libuv struct fields, preserving
//! ABI safety across libuv 1.x layouts while leaving `handle->data` untouched.

use std::cmp::{Ordering as CmpOrdering, Reverse};
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::ffi::{c_int, c_uint, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use boa_engine::Context;

use crate::env::{EnvAsyncBridge, NapiEnv};
use crate::uv_sync::{UV_EBUSY, UV_ECANCELED, UV_EINVAL};
pub use crate::uv_sync::{
    uv_cond_broadcast, uv_cond_destroy, uv_cond_init, uv_cond_signal, uv_cond_timedwait,
    uv_cond_wait, uv_key_create, uv_key_delete, uv_key_get, uv_key_set, uv_once, uv_rwlock_destroy,
    uv_rwlock_init, uv_rwlock_rdlock, uv_rwlock_rdunlock, uv_rwlock_tryrdlock, uv_rwlock_trywrlock,
    uv_rwlock_wrlock, uv_rwlock_wrunlock, uv_sem_destroy, uv_sem_init, uv_sem_post, uv_sem_trywait,
    uv_sem_wait, uv_thread_self,
};

/// `uv_async_cb` / `uv_check_cb` / `uv_idle_cb` / `uv_timer_cb` / `uv_close_cb` / `uv_work_cb` / `uv_thread_cb`.
pub type UvCallback = unsafe extern "C" fn(*mut c_void);
/// `uv_after_work_cb`.
pub type UvAfterWorkCallback = unsafe extern "C" fn(*mut c_void, c_int);

const WORK_QUEUED: u8 = 0;
const WORK_RUNNING: u8 = 1;
const WORK_DONE: u8 = 2;
const WORK_CANCELLED: u8 = 3;

/// Leading public/read-only fields shared by every libuv 1.x `uv_handle_t`.
#[repr(C)]
struct UvHandleHeader {
    data: *mut c_void,
    loop_: *mut c_void,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HandleKind {
    Async,
    Check,
    Idle,
    Timer,
}

struct HandleEntry {
    kind: HandleKind,
    cb: Option<UvCallback>,
    active: bool,
    refed: bool,
    closing: bool,
    pending_async: bool,
    ref_counted: bool,
    timer_deadline: Option<Instant>,
    timer_repeat: u64,
    timer_started: bool,
}

#[derive(Default)]
struct UvLoopState {
    handles: HashMap<usize, HandleEntry>,
    handle_order: Vec<usize>,
    closing: VecDeque<(usize, Option<UvCallback>)>,
    completed_work: VecDeque<(usize, Option<UvAfterWorkCallback>, c_int)>,
    pending_work_refs: usize,
    shutting_down: bool,
}

/// Per-`NapiEnv` libuv-compatible event loop handle returned by `napi_get_uv_event_loop`.
pub(crate) struct UvLoop {
    self_weak: OnceLock<Weak<Self>>,
    bridge: Arc<EnvAsyncBridge>,
    active_refs: Arc<AtomicUsize>,
    state: Mutex<UvLoopState>,
    notify_lock: Mutex<u64>,
    notify_cv: Condvar,
}

struct WorkReqEntry {
    loop_: Weak<UvLoop>,
    req: usize,
    after_work_cb: Option<UvAfterWorkCallback>,
    state: AtomicU8,
}

/// Background work item submitted via `uv_queue_work` onto the shared N-API thread pool.
pub(crate) struct UvWorkTask {
    entry: Arc<WorkReqEntry>,
    work_cb: Option<UvCallback>,
}

impl UvWorkTask {
    pub(crate) fn run(self) {
        if self
            .entry
            .state
            .compare_exchange(
                WORK_QUEUED,
                WORK_RUNNING,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            // Cancelled before worker picked it up; `uv_cancel` already queued completion.
            return;
        }
        if let Some(work_cb) = self.work_cb {
            let req = self.entry.req as *mut c_void;
            let _ = catch_unwind(AssertUnwindSafe(|| {
                // SAFETY: `work_cb` runs on a pool thread per libuv's `uv_queue_work` contract.
                unsafe { work_cb(req) }
            }));
        }
        self.entry.state.store(WORK_DONE, Ordering::Release);
        unregister_work_req(self.entry.req, &self.entry);
        if let Some(uv_loop) = self.entry.loop_.upgrade() {
            uv_loop.push_completed_work(self.entry.req, self.entry.after_work_cb, 0);
        }
    }
}

struct Registry {
    loops: HashMap<usize, Arc<UvLoop>>,
    handles: HashMap<usize, Weak<UvLoop>>,
    work_reqs: HashMap<usize, Arc<WorkReqEntry>>,
}

fn registry() -> &'static Mutex<Registry> {
    static REG: OnceLock<Mutex<Registry>> = OnceLock::new();
    REG.get_or_init(|| {
        Mutex::new(Registry {
            loops: HashMap::new(),
            handles: HashMap::new(),
            work_reqs: HashMap::new(),
        })
    })
}

fn unregister_work_req(req: usize, entry: &Arc<WorkReqEntry>) {
    if let Ok(mut reg) = registry().lock()
        && reg
            .work_reqs
            .get(&req)
            .is_some_and(|cur| Arc::ptr_eq(cur, entry))
    {
        reg.work_reqs.remove(&req);
    }
}

// ─── Global lazy timer wake thread ──────────────────────────────────────────────────────────

struct TimerWakeItem {
    deadline: Instant,
    seq: u64,
    loop_: Weak<UvLoop>,
}

impl PartialEq for TimerWakeItem {
    fn eq(&self, other: &Self) -> bool {
        self.deadline == other.deadline && self.seq == other.seq
    }
}

impl Eq for TimerWakeItem {}

impl PartialOrd for TimerWakeItem {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for TimerWakeItem {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        self.deadline
            .cmp(&other.deadline)
            .then_with(|| self.seq.cmp(&other.seq))
    }
}

struct TimerWaker {
    heap: Mutex<BinaryHeap<Reverse<TimerWakeItem>>>,
    cv: Condvar,
    next_seq: AtomicU64,
}

fn timer_waker() -> &'static TimerWaker {
    static WAKER: OnceLock<TimerWaker> = OnceLock::new();
    WAKER.get_or_init(|| {
        let waker = TimerWaker {
            heap: Mutex::new(BinaryHeap::new()),
            cv: Condvar::new(),
            next_seq: AtomicU64::new(1),
        };
        let _ = std::thread::Builder::new()
            .name("verve-uv-timer".to_owned())
            .spawn(timer_waker_loop);
        waker
    })
}

fn timer_waker_loop() {
    let waker = timer_waker();
    let Ok(mut guard) = waker.heap.lock() else {
        return;
    };
    loop {
        let Some(Reverse(top)) = guard.peek() else {
            match waker.cv.wait(guard) {
                Ok(next) => guard = next,
                Err(_) => return,
            }
            continue;
        };
        let now = Instant::now();
        if top.deadline <= now {
            let Some(Reverse(item)) = guard.pop() else {
                continue;
            };
            drop(guard);
            if let Some(uv_loop) = item.loop_.upgrade() {
                uv_loop.bump_notify();
            }
            match waker.heap.lock() {
                Ok(next) => guard = next,
                Err(_) => return,
            }
        } else {
            let wait = top.deadline.saturating_duration_since(now);
            match waker.cv.wait_timeout(guard, wait) {
                Ok((next, _)) => guard = next,
                Err(_) => return,
            }
        }
    }
}

fn schedule_timer_wake(deadline: Instant, uv_loop: &UvLoop) {
    if deadline <= Instant::now() {
        uv_loop.bump_notify();
        return;
    }
    let Some(weak) = uv_loop.self_weak.get().cloned() else {
        uv_loop.bump_notify();
        return;
    };
    let waker = timer_waker();
    let seq = waker.next_seq.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut heap) = waker.heap.lock() {
        heap.push(Reverse(TimerWakeItem {
            deadline,
            seq,
            loop_: weak,
        }));
        waker.cv.notify_one();
    }
}

fn epoch() -> Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    *START.get_or_init(Instant::now)
}

impl UvLoop {
    /// Creates and registers a new `UvLoop` bound to `bridge` and `active_refs`.
    pub(crate) fn create(bridge: Arc<EnvAsyncBridge>, active_refs: Arc<AtomicUsize>) -> Arc<Self> {
        let uv_loop = Arc::new(Self {
            self_weak: OnceLock::new(),
            bridge,
            active_refs,
            state: Mutex::new(UvLoopState::default()),
            notify_lock: Mutex::new(0),
            notify_cv: Condvar::new(),
        });
        let _ = uv_loop.self_weak.set(Arc::downgrade(&uv_loop));
        let ptr = Arc::as_ptr(&uv_loop) as usize;
        if let Ok(mut reg) = registry().lock() {
            reg.loops.insert(ptr, Arc::clone(&uv_loop));
        }
        uv_loop
    }

    /// Returns the opaque `uv_loop_t*` pointer identifying this loop.
    pub(crate) fn as_raw_ptr(self: &Arc<Self>) -> *mut c_void {
        Arc::as_ptr(self).cast_mut().cast::<c_void>()
    }

    /// Wakes both the host event loop and any shutdown async-cleanup wait loop.
    pub(crate) fn bump_notify(&self) {
        if let Ok(mut generation) = self.notify_lock.lock() {
            *generation = generation.wrapping_add(1);
            self.notify_cv.notify_all();
        }
        self.bridge.wake();
    }

    /// Snapshot of the notification generation counter for shutdown waiting.
    pub(crate) fn notify_gen(&self) -> u64 {
        self.notify_lock.lock().map_or(0, |g| *g)
    }

    /// Waits until [`Self::bump_notify`] advances the generation past `seen`, or `timeout` elapses.
    pub(crate) fn wait_notify(&self, seen: u64, timeout: Duration) {
        let Ok(guard) = self.notify_lock.lock() else {
            return;
        };
        if *guard != seen {
            return;
        }
        let _ = self.notify_cv.wait_timeout(guard, timeout);
    }

    fn sync_ref(&self, entry: &mut HandleEntry) {
        let want = entry.refed && (entry.active || entry.closing);
        if want && !entry.ref_counted {
            entry.ref_counted = true;
            self.active_refs.fetch_add(1, Ordering::AcqRel);
        } else if !want && entry.ref_counted {
            entry.ref_counted = false;
            self.active_refs.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn push_completed_work(
        &self,
        req: usize,
        after_work_cb: Option<UvAfterWorkCallback>,
        status: c_int,
    ) {
        let accepted = if let Ok(mut st) = self.state.lock() {
            if st.shutting_down {
                false
            } else {
                st.completed_work.push_back((req, after_work_cb, status));
                true
            }
        } else {
            false
        };
        if accepted {
            self.bump_notify();
        }
    }

    /// Dispatches completed `uv_queue_work` callbacks, pending `uv_async_t` callbacks, due
    /// `uv_timer_t` callbacks, active `uv_idle_t` / `uv_check_t` callbacks, and `uv_close`
    /// callbacks on the isolate thread.
    pub(crate) fn poll(&self, env: &NapiEnv, context: &mut Context) -> bool {
        let mut did_work = false;
        did_work |= self.drain_completed_work(env, context);
        did_work |= self.drain_async_handles(env, context);
        did_work |= self.drain_timers(env, context);
        did_work |= self.run_kind_handles(HandleKind::Idle, env, context);
        did_work |= self.run_kind_handles(HandleKind::Check, env, context);
        did_work |= self.drain_closing(env, context);

        let now = Instant::now();
        let needs_next_turn = self.state.lock().is_ok_and(|st| {
            !st.completed_work.is_empty()
                || !st.closing.is_empty()
                || st.handles.values().any(|h| {
                    h.pending_async
                        || (h.active
                            && !h.closing
                            && (matches!(h.kind, HandleKind::Idle | HandleKind::Check)
                                || (h.kind == HandleKind::Timer
                                    && h.timer_deadline.is_some_and(|d| d <= now))))
                })
        });
        if needs_next_turn {
            self.bridge.wake();
        }
        did_work
    }

    fn invoke_uv_cb(env: &NapiEnv, context: &mut Context, f: impl FnOnce()) {
        env.enter_context(context, |env_ref| {
            let (_, exc) = env_ref.call_into_module(f);
            if let Some(exc) = exc {
                // SAFETY: inside active `enter_context` on the isolate owner thread.
                if let Some(cx) = unsafe { env_ref.context() } {
                    (env_ref.host.report_exception)(cx, exc);
                }
            }
        });
    }

    fn drain_completed_work(&self, env: &NapiEnv, context: &mut Context) -> bool {
        let items: Vec<_> = match self.state.lock() {
            Ok(mut st) => {
                let drained: Vec<_> = st.completed_work.drain(..).collect();
                let count = drained.len();
                if count > 0 {
                    st.pending_work_refs = st.pending_work_refs.saturating_sub(count);
                }
                drained
            }
            Err(_) => return false,
        };
        if items.is_empty() {
            return false;
        }
        for (req, after_cb, status) in items {
            if let Some(cb) = after_cb {
                Self::invoke_uv_cb(env, context, || {
                    // SAFETY: `after_work_cb` registered by addon via `uv_queue_work`.
                    unsafe { cb(req as *mut c_void, status) };
                });
                let _ = context.run_jobs();
            }
            self.active_refs.fetch_sub(1, Ordering::AcqRel);
        }
        true
    }

    fn drain_async_handles(&self, env: &NapiEnv, context: &mut Context) -> bool {
        let ready: Vec<(usize, Option<UvCallback>)> = match self.state.lock() {
            Ok(mut st) => {
                let order = st.handle_order.clone();
                let mut out = Vec::new();
                for addr in order {
                    if let Some(entry) = st.handles.get_mut(&addr)
                        && entry.kind == HandleKind::Async
                        && entry.pending_async
                        && !entry.closing
                    {
                        entry.pending_async = false;
                        out.push((addr, entry.cb));
                    }
                }
                out
            }
            Err(_) => return false,
        };
        if ready.is_empty() {
            return false;
        }
        for (addr, cb) in ready {
            if let Some(cb) = cb {
                Self::invoke_uv_cb(env, context, || {
                    // SAFETY: `async_cb` registered by addon via `uv_async_init`.
                    unsafe { cb(addr as *mut c_void) };
                });
                let _ = context.run_jobs();
            }
        }
        true
    }

    fn drain_timers(&self, env: &NapiEnv, context: &mut Context) -> bool {
        let now = Instant::now();
        let due_addrs: Vec<usize> = match self.state.lock() {
            Ok(st) => st
                .handle_order
                .iter()
                .copied()
                .filter(|addr| {
                    st.handles.get(addr).is_some_and(|e| {
                        e.kind == HandleKind::Timer
                            && e.active
                            && !e.closing
                            && e.timer_deadline.is_some_and(|d| d <= now)
                    })
                })
                .collect(),
            Err(_) => return false,
        };
        if due_addrs.is_empty() {
            return false;
        }
        let mut ran = false;
        for addr in due_addrs {
            let (cb, next_wake) = match self.state.lock() {
                Ok(mut st) => {
                    let Some(entry) = st.handles.get_mut(&addr) else {
                        continue;
                    };
                    let fire_now = Instant::now();
                    if entry.kind != HandleKind::Timer
                        || !entry.active
                        || entry.closing
                        || entry.timer_deadline.is_none_or(|d| d > fire_now)
                    {
                        continue;
                    }
                    let cb = entry.cb;
                    let next_wake = if entry.timer_repeat > 0 {
                        let next = fire_now + Duration::from_millis(entry.timer_repeat);
                        entry.timer_deadline = Some(next);
                        Some(next)
                    } else {
                        entry.active = false;
                        entry.timer_deadline = None;
                        self.sync_ref(entry);
                        None
                    };
                    (cb, next_wake)
                }
                Err(_) => break,
            };
            if let Some(next) = next_wake {
                schedule_timer_wake(next, self);
            }
            if let Some(cb) = cb {
                ran = true;
                Self::invoke_uv_cb(env, context, || {
                    // SAFETY: `timer_cb` registered by addon via `uv_timer_start`.
                    unsafe { cb(addr as *mut c_void) };
                });
                let _ = context.run_jobs();
            }
        }
        ran
    }

    fn run_kind_handles(&self, kind: HandleKind, env: &NapiEnv, context: &mut Context) -> bool {
        let candidates: Vec<usize> = match self.state.lock() {
            Ok(st) => st
                .handle_order
                .iter()
                .copied()
                .filter(|addr| {
                    st.handles
                        .get(addr)
                        .is_some_and(|e| e.kind == kind && e.active && !e.closing)
                })
                .collect(),
            Err(_) => return false,
        };
        if candidates.is_empty() {
            return false;
        }
        let mut ran = false;
        for addr in candidates {
            let cb = self.state.lock().ok().and_then(|st| {
                st.handles
                    .get(&addr)
                    .filter(|e| e.kind == kind && e.active && !e.closing)
                    .and_then(|e| e.cb)
            });
            if let Some(cb) = cb {
                ran = true;
                Self::invoke_uv_cb(env, context, || {
                    // SAFETY: `check`/`idle` callback registered by addon on this loop.
                    unsafe { cb(addr as *mut c_void) };
                });
                let _ = context.run_jobs();
            }
        }
        ran
    }

    fn drain_closing(&self, env: &NapiEnv, context: &mut Context) -> bool {
        let mut ran = false;
        loop {
            let batch: Vec<(usize, Option<UvCallback>)> = match self.state.lock() {
                Ok(mut st) => st.closing.drain(..).collect(),
                Err(_) => break,
            };
            if batch.is_empty() {
                break;
            }
            ran = true;
            for (addr, close_cb) in batch {
                if let Ok(mut st) = self.state.lock() {
                    if let Some(mut entry) = st.handles.remove(&addr) {
                        entry.active = false;
                        entry.closing = false;
                        self.sync_ref(&mut entry);
                    }
                    st.handle_order.retain(|&a| a != addr);
                }
                if let Ok(mut reg) = registry().lock() {
                    reg.handles.remove(&addr);
                }
                if let Some(cb) = close_cb {
                    Self::invoke_uv_cb(env, context, || {
                        // SAFETY: `close_cb` registered by addon via `uv_close`.
                        unsafe { cb(addr as *mut c_void) };
                    });
                    let _ = context.run_jobs();
                }
            }
        }
        ran
    }

    /// Unregisters this loop and releases all remaining active handle/work ref counts during
    /// final `NapiEnv` teardown (after async cleanup hooks have completed).
    pub(crate) fn shutdown(self: &Arc<Self>) {
        let self_ptr = Arc::as_ptr(self) as usize;
        let removed_handles: Vec<usize> = if let Ok(mut st) = self.state.lock() {
            st.shutting_down = true;
            let addrs: Vec<usize> = st.handles.keys().copied().collect();
            for (_, mut entry) in st.handles.drain() {
                entry.active = false;
                entry.closing = false;
                self.sync_ref(&mut entry);
            }
            st.handle_order.clear();
            st.closing.clear();
            st.completed_work.clear();
            if st.pending_work_refs > 0 {
                let n = std::mem::take(&mut st.pending_work_refs);
                self.active_refs.fetch_sub(n, Ordering::AcqRel);
            }
            addrs
        } else {
            Vec::new()
        };
        if let Ok(mut reg) = registry().lock() {
            reg.loops.remove(&self_ptr);
            for addr in removed_handles {
                reg.handles.remove(&addr);
            }
            reg.work_reqs
                .retain(|_, entry| entry.loop_.as_ptr() as usize != self_ptr);
        }
    }
}

fn lookup_loop(loop_ptr: *mut c_void) -> Option<Arc<UvLoop>> {
    if loop_ptr.is_null() {
        return None;
    }
    registry()
        .lock()
        .ok()
        .and_then(|reg| reg.loops.get(&(loop_ptr as usize)).cloned())
}

fn lookup_handle_loop(handle: *const c_void) -> Option<Arc<UvLoop>> {
    if handle.is_null() {
        return None;
    }
    registry()
        .lock()
        .ok()
        .and_then(|reg| reg.handles.get(&(handle as usize)).and_then(Weak::upgrade))
}

fn register_handle(
    loop_ptr: *mut c_void,
    handle: *mut c_void,
    kind: HandleKind,
    cb: Option<UvCallback>,
    initially_active: bool,
) -> c_int {
    if handle.is_null() {
        return UV_EINVAL;
    }
    let Some(uv_loop) = lookup_loop(loop_ptr) else {
        return UV_EINVAL;
    };
    // SAFETY: per libuv 1.x ABI, `uv_handle_t` starts with `{ void* data; uv_loop_t* loop; }`.
    // We only initialize `loop_` and never overwrite caller-populated `data`.
    unsafe {
        (*handle.cast::<UvHandleHeader>()).loop_ = loop_ptr;
    }
    let addr = handle as usize;
    if let Ok(mut st) = uv_loop.state.lock() {
        if let Some(mut old) = st.handles.remove(&addr) {
            old.active = false;
            old.closing = false;
            uv_loop.sync_ref(&mut old);
        }
        let mut entry = HandleEntry {
            kind,
            cb,
            active: initially_active,
            refed: true,
            closing: false,
            pending_async: false,
            ref_counted: false,
            timer_deadline: None,
            timer_repeat: 0,
            timer_started: false,
        };
        uv_loop.sync_ref(&mut entry);
        st.handles.insert(addr, entry);
        if !st.handle_order.contains(&addr) {
            st.handle_order.push(addr);
        }
    }
    if let Ok(mut reg) = registry().lock() {
        reg.handles.insert(addr, Arc::downgrade(&uv_loop));
    }
    0
}

// ─── Event loop handles, timers & work queue C ABI ──────────────────────────────────────────

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_default_loop() -> *mut c_void {
    static DEFAULT_LOOP: OnceLock<Arc<UvLoop>> = OnceLock::new();
    let uv_loop = DEFAULT_LOOP.get_or_init(|| {
        let bridge = Arc::new(EnvAsyncBridge {
            wake: Arc::new(|| {}),
            alive: AtomicBool::new(true),
            completed_work: Mutex::new(VecDeque::new()),
            tsfn_ready: Mutex::new(VecDeque::new()),
            external_finalizers: Mutex::new(Vec::new()),
        });
        UvLoop::create(bridge, Arc::new(AtomicUsize::new(0)))
    });
    uv_loop.as_raw_ptr()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_async_init(
    loop_: *mut c_void,
    async_handle: *mut c_void,
    async_cb: Option<UvCallback>,
) -> c_int {
    register_handle(loop_, async_handle, HandleKind::Async, async_cb, true)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_async_send(async_handle: *mut c_void) -> c_int {
    let Some(uv_loop) = lookup_handle_loop(async_handle) else {
        return UV_EINVAL;
    };
    let addr = async_handle as usize;
    let should_wake = if let Ok(mut st) = uv_loop.state.lock() {
        if let Some(entry) = st.handles.get_mut(&addr)
            && entry.kind == HandleKind::Async
            && !entry.closing
        {
            entry.pending_async = true;
            true
        } else {
            false
        }
    } else {
        false
    };
    if should_wake {
        uv_loop.bump_notify();
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_check_init(loop_: *mut c_void, check: *mut c_void) -> c_int {
    register_handle(loop_, check, HandleKind::Check, None, false)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_check_start(check: *mut c_void, cb: Option<UvCallback>) -> c_int {
    start_handle(check, HandleKind::Check, cb)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_check_stop(check: *mut c_void) -> c_int {
    stop_handle(check, HandleKind::Check)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_idle_init(loop_: *mut c_void, idle: *mut c_void) -> c_int {
    register_handle(loop_, idle, HandleKind::Idle, None, false)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_idle_start(idle: *mut c_void, cb: Option<UvCallback>) -> c_int {
    start_handle(idle, HandleKind::Idle, cb)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_idle_stop(idle: *mut c_void) -> c_int {
    stop_handle(idle, HandleKind::Idle)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_timer_init(loop_: *mut c_void, handle: *mut c_void) -> c_int {
    register_handle(loop_, handle, HandleKind::Timer, None, false)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_timer_start(
    handle: *mut c_void,
    cb: Option<UvCallback>,
    timeout: u64,
    repeat: u64,
) -> c_int {
    if cb.is_none() {
        return UV_EINVAL;
    }
    let Some(uv_loop) = lookup_handle_loop(handle) else {
        return UV_EINVAL;
    };
    let addr = handle as usize;
    let deadline = Instant::now() + Duration::from_millis(timeout);
    let started = if let Ok(mut st) = uv_loop.state.lock() {
        if let Some(entry) = st.handles.get_mut(&addr)
            && entry.kind == HandleKind::Timer
            && !entry.closing
        {
            entry.cb = cb;
            entry.active = true;
            entry.timer_deadline = Some(deadline);
            entry.timer_repeat = repeat;
            entry.timer_started = true;
            uv_loop.sync_ref(entry);
            true
        } else {
            false
        }
    } else {
        false
    };
    if started {
        schedule_timer_wake(deadline, &uv_loop);
        0
    } else {
        UV_EINVAL
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_timer_stop(handle: *mut c_void) -> c_int {
    let Some(uv_loop) = lookup_handle_loop(handle) else {
        return UV_EINVAL;
    };
    let addr = handle as usize;
    if let Ok(mut st) = uv_loop.state.lock()
        && let Some(entry) = st.handles.get_mut(&addr)
        && entry.kind == HandleKind::Timer
    {
        entry.active = false;
        entry.timer_deadline = None;
        uv_loop.sync_ref(entry);
        return 0;
    }
    UV_EINVAL
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_timer_again(handle: *mut c_void) -> c_int {
    let Some(uv_loop) = lookup_handle_loop(handle) else {
        return UV_EINVAL;
    };
    let addr = handle as usize;
    let outcome: Result<Option<Instant>, c_int> = if let Ok(mut st) = uv_loop.state.lock() {
        if let Some(entry) = st.handles.get_mut(&addr)
            && entry.kind == HandleKind::Timer
            && !entry.closing
            && entry.timer_started
            && entry.cb.is_some()
        {
            if entry.timer_repeat > 0 {
                let deadline = Instant::now() + Duration::from_millis(entry.timer_repeat);
                entry.active = true;
                entry.timer_deadline = Some(deadline);
                uv_loop.sync_ref(entry);
                Ok(Some(deadline))
            } else {
                entry.active = false;
                entry.timer_deadline = None;
                uv_loop.sync_ref(entry);
                Ok(None)
            }
        } else {
            Err(UV_EINVAL)
        }
    } else {
        Err(UV_EINVAL)
    };
    match outcome {
        Ok(Some(deadline)) => {
            schedule_timer_wake(deadline, &uv_loop);
            0
        }
        Ok(None) => 0,
        Err(code) => code,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_timer_set_repeat(handle: *mut c_void, repeat: u64) {
    let Some(uv_loop) = lookup_handle_loop(handle) else {
        return;
    };
    if let Ok(mut st) = uv_loop.state.lock()
        && let Some(entry) = st.handles.get_mut(&(handle as usize))
        && entry.kind == HandleKind::Timer
    {
        entry.timer_repeat = repeat;
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_timer_get_repeat(handle: *const c_void) -> u64 {
    let Some(uv_loop) = lookup_handle_loop(handle) else {
        return 0;
    };
    uv_loop
        .state
        .lock()
        .ok()
        .and_then(|st| {
            st.handles
                .get(&(handle as usize))
                .filter(|e| e.kind == HandleKind::Timer)
                .map(|e| e.timer_repeat)
        })
        .unwrap_or(0)
}

fn start_handle(handle: *mut c_void, kind: HandleKind, cb: Option<UvCallback>) -> c_int {
    if cb.is_none() {
        return UV_EINVAL;
    }
    let Some(uv_loop) = lookup_handle_loop(handle) else {
        return UV_EINVAL;
    };
    let addr = handle as usize;
    let started = if let Ok(mut st) = uv_loop.state.lock() {
        if let Some(entry) = st.handles.get_mut(&addr)
            && entry.kind == kind
            && !entry.closing
        {
            entry.cb = cb;
            entry.active = true;
            uv_loop.sync_ref(entry);
            true
        } else {
            false
        }
    } else {
        false
    };
    if started {
        uv_loop.bump_notify();
        0
    } else {
        UV_EINVAL
    }
}

fn stop_handle(handle: *mut c_void, kind: HandleKind) -> c_int {
    let Some(uv_loop) = lookup_handle_loop(handle) else {
        return UV_EINVAL;
    };
    let addr = handle as usize;
    if let Ok(mut st) = uv_loop.state.lock()
        && let Some(entry) = st.handles.get_mut(&addr)
        && entry.kind == kind
    {
        entry.active = false;
        uv_loop.sync_ref(entry);
        return 0;
    }
    UV_EINVAL
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_close(handle: *mut c_void, close_cb: Option<UvCallback>) {
    let Some(uv_loop) = lookup_handle_loop(handle) else {
        return;
    };
    let addr = handle as usize;
    let queued = if let Ok(mut st) = uv_loop.state.lock() {
        if let Some(entry) = st.handles.get_mut(&addr) {
            if entry.closing {
                false
            } else {
                entry.closing = true;
                entry.active = false;
                entry.pending_async = false;
                entry.timer_deadline = None;
                uv_loop.sync_ref(entry);
                st.closing.push_back((addr, close_cb));
                true
            }
        } else {
            false
        }
    } else {
        false
    };
    if queued {
        uv_loop.bump_notify();
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_ref(handle: *mut c_void) {
    let Some(uv_loop) = lookup_handle_loop(handle) else {
        return;
    };
    if let Ok(mut st) = uv_loop.state.lock()
        && let Some(entry) = st.handles.get_mut(&(handle as usize))
    {
        entry.refed = true;
        uv_loop.sync_ref(entry);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_unref(handle: *mut c_void) {
    let Some(uv_loop) = lookup_handle_loop(handle) else {
        return;
    };
    if let Ok(mut st) = uv_loop.state.lock()
        && let Some(entry) = st.handles.get_mut(&(handle as usize))
    {
        entry.refed = false;
        uv_loop.sync_ref(entry);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_is_closing(handle: *const c_void) -> c_int {
    let Some(uv_loop) = lookup_handle_loop(handle) else {
        return 0;
    };
    uv_loop
        .state
        .lock()
        .ok()
        .and_then(|st| {
            st.handles
                .get(&(handle as usize))
                .map(|e| c_int::from(e.closing))
        })
        .unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_is_active(handle: *const c_void) -> c_int {
    let Some(uv_loop) = lookup_handle_loop(handle) else {
        return 0;
    };
    uv_loop
        .state
        .lock()
        .ok()
        .and_then(|st| {
            st.handles
                .get(&(handle as usize))
                .map(|e| c_int::from(e.active && !e.closing))
        })
        .unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_queue_work(
    loop_: *mut c_void,
    req: *mut c_void,
    work_cb: Option<UvCallback>,
    after_work_cb: Option<UvAfterWorkCallback>,
) -> c_int {
    if req.is_null() || work_cb.is_none() {
        return UV_EINVAL;
    }
    let Some(uv_loop) = lookup_loop(loop_) else {
        return UV_EINVAL;
    };
    if let Ok(mut st) = uv_loop.state.lock() {
        if st.shutting_down {
            return UV_EINVAL;
        }
        st.pending_work_refs += 1;
        uv_loop.active_refs.fetch_add(1, Ordering::AcqRel);
    } else {
        return UV_EINVAL;
    }
    let entry = Arc::new(WorkReqEntry {
        loop_: Arc::downgrade(&uv_loop),
        req: req as usize,
        after_work_cb,
        state: AtomicU8::new(WORK_QUEUED),
    });
    if let Ok(mut reg) = registry().lock() {
        reg.work_reqs.insert(req as usize, Arc::clone(&entry));
    }
    let task = UvWorkTask {
        entry: Arc::clone(&entry),
        work_cb,
    };
    if crate::async_work::submit_uv_work(task) {
        0
    } else {
        unregister_work_req(req as usize, &entry);
        if let Ok(mut st) = uv_loop.state.lock()
            && st.pending_work_refs > 0
        {
            st.pending_work_refs -= 1;
            uv_loop.active_refs.fetch_sub(1, Ordering::AcqRel);
        }
        UV_EINVAL
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_cancel(req: *mut c_void) -> c_int {
    if req.is_null() {
        return UV_EINVAL;
    }
    let addr = req as usize;
    let Some(entry) = registry()
        .lock()
        .ok()
        .and_then(|reg| reg.work_reqs.get(&addr).cloned())
    else {
        return UV_EINVAL;
    };
    if entry
        .state
        .compare_exchange(
            WORK_QUEUED,
            WORK_CANCELLED,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        return UV_EBUSY;
    }
    unregister_work_req(addr, &entry);
    if let Some(uv_loop) = entry.loop_.upgrade() {
        uv_loop.push_completed_work(entry.req, entry.after_work_cb, UV_ECANCELED);
    }
    0
}

// ─── Mutexes, Threads & Clocks C ABI ────────────────────────────────────────────────────────

#[cfg(windows)]
mod platform {
    use super::*;

    const UV_ENOMEM: c_int = -12;

    unsafe extern "system" {
        fn InitializeCriticalSection(cs: *mut c_void);
        fn EnterCriticalSection(cs: *mut c_void);
        fn TryEnterCriticalSection(cs: *mut c_void) -> i32;
        fn LeaveCriticalSection(cs: *mut c_void);
        fn DeleteCriticalSection(cs: *mut c_void);
        fn CreateThread(
            attrs: *mut c_void,
            stack_size: usize,
            start: unsafe extern "system" fn(*mut c_void) -> u32,
            param: *mut c_void,
            flags: u32,
            thread_id: *mut u32,
        ) -> *mut c_void;
        fn WaitForSingleObject(handle: *mut c_void, millis: u32) -> u32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    struct ThreadStart {
        entry: UvCallback,
        arg: usize,
    }

    unsafe extern "system" fn thread_trampoline(param: *mut c_void) -> u32 {
        // SAFETY: `param` was created by `Box::into_raw` in `thread_create`.
        let start = unsafe { Box::from_raw(param.cast::<ThreadStart>()) };
        let _ = catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: thread entry callback provided by caller of `uv_thread_create`.
            unsafe { (start.entry)(start.arg as *mut c_void) };
        }));
        0
    }

    pub(super) unsafe fn mutex_init(mutex: *mut c_void) -> c_int {
        if mutex.is_null() {
            return UV_EINVAL;
        }
        // SAFETY: on Windows `uv_mutex_t` is `CRITICAL_SECTION`.
        unsafe { InitializeCriticalSection(mutex) };
        0
    }

    pub(super) unsafe fn mutex_lock(mutex: *mut c_void) {
        if !mutex.is_null() {
            // SAFETY: caller owns an initialized `CRITICAL_SECTION`.
            unsafe { EnterCriticalSection(mutex) };
        }
    }

    pub(super) unsafe fn mutex_trylock(mutex: *mut c_void) -> c_int {
        if mutex.is_null() {
            return UV_EINVAL;
        }
        // SAFETY: caller owns an initialized `CRITICAL_SECTION`.
        if unsafe { TryEnterCriticalSection(mutex) } != 0 {
            0
        } else {
            UV_EBUSY
        }
    }

    pub(super) unsafe fn mutex_unlock(mutex: *mut c_void) {
        if !mutex.is_null() {
            // SAFETY: caller holds the `CRITICAL_SECTION`.
            unsafe { LeaveCriticalSection(mutex) };
        }
    }

    pub(super) unsafe fn mutex_destroy(mutex: *mut c_void) {
        if !mutex.is_null() {
            // SAFETY: caller owns an unlocked `CRITICAL_SECTION`.
            unsafe { DeleteCriticalSection(mutex) };
        }
    }

    pub(super) unsafe fn thread_create(
        tid: *mut c_void,
        entry: Option<UvCallback>,
        arg: *mut c_void,
    ) -> c_int {
        let Some(entry) = entry else {
            return UV_EINVAL;
        };
        if tid.is_null() {
            return UV_EINVAL;
        }
        let payload = Box::into_raw(Box::new(ThreadStart {
            entry,
            arg: arg as usize,
        }));
        // SAFETY: `CreateThread` starts `thread_trampoline` which takes ownership of `payload`.
        let handle = unsafe {
            CreateThread(
                std::ptr::null_mut(),
                0,
                thread_trampoline,
                payload.cast(),
                0,
                std::ptr::null_mut(),
            )
        };
        if handle.is_null() {
            // SAFETY: thread failed to spawn so `payload` was never consumed.
            let _ = unsafe { Box::from_raw(payload) };
            return UV_ENOMEM;
        }
        // SAFETY: on Windows `uv_thread_t` is `HANDLE` (`*mut c_void`).
        unsafe { *tid.cast::<*mut c_void>() = handle };
        0
    }

    pub(super) unsafe fn thread_join(tid: *mut c_void) -> c_int {
        if tid.is_null() {
            return UV_EINVAL;
        }
        // SAFETY: `tid` points to a valid `HANDLE` written by `uv_thread_create`.
        let handle = unsafe { *tid.cast::<*mut c_void>() };
        if handle.is_null() {
            return UV_EINVAL;
        }
        // SAFETY: waits for thread completion and closes the handle once.
        unsafe {
            WaitForSingleObject(handle, 0xFFFF_FFFF);
            CloseHandle(handle);
        }
        0
    }
}

#[cfg(unix)]
mod platform {
    use super::*;

    struct ThreadStart {
        entry: UvCallback,
        arg: usize,
    }

    extern "C" fn thread_trampoline(param: *mut c_void) -> *mut c_void {
        // SAFETY: `param` was created by `Box::into_raw` in `thread_create`.
        let start = unsafe { Box::from_raw(param.cast::<ThreadStart>()) };
        let _ = catch_unwind(AssertUnwindSafe(|| {
            // SAFETY: thread entry callback provided by caller of `uv_thread_create`.
            unsafe { (start.entry)(start.arg as *mut c_void) };
        }));
        std::ptr::null_mut()
    }

    pub(super) unsafe fn mutex_init(mutex: *mut c_void) -> c_int {
        if mutex.is_null() {
            return UV_EINVAL;
        }
        // SAFETY: on Unix `uv_mutex_t` is `pthread_mutex_t`.
        let err = unsafe { libc::pthread_mutex_init(mutex.cast(), std::ptr::null()) };
        if err == 0 { 0 } else { -err }
    }

    pub(super) unsafe fn mutex_lock(mutex: *mut c_void) {
        if !mutex.is_null() {
            // SAFETY: caller owns an initialized `pthread_mutex_t`.
            let _ = unsafe { libc::pthread_mutex_lock(mutex.cast()) };
        }
    }

    pub(super) unsafe fn mutex_trylock(mutex: *mut c_void) -> c_int {
        if mutex.is_null() {
            return UV_EINVAL;
        }
        // SAFETY: caller owns an initialized `pthread_mutex_t`.
        let err = unsafe { libc::pthread_mutex_trylock(mutex.cast()) };
        if err == 0 { 0 } else { -err }
    }

    pub(super) unsafe fn mutex_unlock(mutex: *mut c_void) {
        if !mutex.is_null() {
            // SAFETY: caller holds the `pthread_mutex_t`.
            let _ = unsafe { libc::pthread_mutex_unlock(mutex.cast()) };
        }
    }

    pub(super) unsafe fn mutex_destroy(mutex: *mut c_void) {
        if !mutex.is_null() {
            // SAFETY: caller owns an unlocked `pthread_mutex_t`.
            let _ = unsafe { libc::pthread_mutex_destroy(mutex.cast()) };
        }
    }

    pub(super) unsafe fn thread_create(
        tid: *mut c_void,
        entry: Option<UvCallback>,
        arg: *mut c_void,
    ) -> c_int {
        let Some(entry) = entry else {
            return UV_EINVAL;
        };
        if tid.is_null() {
            return UV_EINVAL;
        }
        let payload = Box::into_raw(Box::new(ThreadStart {
            entry,
            arg: arg as usize,
        }));
        // SAFETY: on Unix `uv_thread_t` is `pthread_t`.
        let err = unsafe {
            libc::pthread_create(
                tid.cast(),
                std::ptr::null(),
                thread_trampoline,
                payload.cast(),
            )
        };
        if err != 0 {
            // SAFETY: thread failed to spawn so `payload` was never consumed.
            let _ = unsafe { Box::from_raw(payload) };
            return -err;
        }
        0
    }

    pub(super) unsafe fn thread_join(tid: *mut c_void) -> c_int {
        if tid.is_null() {
            return UV_EINVAL;
        }
        // SAFETY: `tid` points to a valid `pthread_t` written by `uv_thread_create`.
        let thread = unsafe { *tid.cast::<libc::pthread_t>() };
        // SAFETY: joins the thread once per libuv contract.
        let err = unsafe { libc::pthread_join(thread, std::ptr::null_mut()) };
        if err == 0 { 0 } else { -err }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_mutex_init(mutex: *mut c_void) -> c_int {
    // SAFETY: delegates to platform `uv_mutex_t` initialization.
    unsafe { platform::mutex_init(mutex) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_mutex_lock(mutex: *mut c_void) {
    // SAFETY: delegates to platform `uv_mutex_t` lock.
    unsafe { platform::mutex_lock(mutex) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_mutex_trylock(mutex: *mut c_void) -> c_int {
    // SAFETY: delegates to platform `uv_mutex_t` trylock.
    unsafe { platform::mutex_trylock(mutex) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_mutex_unlock(mutex: *mut c_void) {
    // SAFETY: delegates to platform `uv_mutex_t` unlock.
    unsafe { platform::mutex_unlock(mutex) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_mutex_destroy(mutex: *mut c_void) {
    // SAFETY: delegates to platform `uv_mutex_t` destroy.
    unsafe { platform::mutex_destroy(mutex) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_thread_create(
    tid: *mut c_void,
    entry: Option<UvCallback>,
    arg: *mut c_void,
) -> c_int {
    // SAFETY: delegates to platform `uv_thread_t` creation.
    unsafe { platform::thread_create(tid, entry, arg) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_thread_join(tid: *mut c_void) -> c_int {
    // SAFETY: delegates to platform `uv_thread_t` join.
    unsafe { platform::thread_join(tid) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_sleep(msec: c_uint) {
    std::thread::sleep(Duration::from_millis(u64::from(msec)));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_hrtime() -> u64 {
    epoch().elapsed().as_nanos() as u64
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_now(_loop: *const c_void) -> u64 {
    epoch().elapsed().as_millis() as u64
}

#[cfg(test)]
#[path = "uv_shim_tests.rs"]
mod tests;

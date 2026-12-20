use super::*;
use std::ptr::null_mut;
use std::sync::atomic::AtomicUsize;

use crate::HostCallbacks;

#[repr(C)]
struct TestHandle {
    data: *mut c_void,
    loop_: *mut c_void,
}

#[repr(C, align(8))]
struct RawMutex([u8; 64]);

#[repr(C, align(8))]
struct RawThread([u8; 16]);

fn make_test_env() -> (Box<NapiEnv>, Arc<AtomicUsize>, Arc<AtomicUsize>, Context) {
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_clone = Arc::clone(&wakes);
    let active_refs = Arc::new(AtomicUsize::new(0));
    let host = Arc::new(HostCallbacks {
        wake: Arc::new(move || {
            wakes_clone.fetch_add(1, Ordering::SeqCst);
        }),
        report_exception: |_cx, _val| {},
        make_buffer: |_cx, _bytes| Ok(boa_engine::JsValue::undefined()),
        make_buffer_from_ab: |_cx, _ab| Ok(boa_engine::JsValue::undefined()),
        is_buffer: |_val, _cx| false,
    });
    let env = Box::new(NapiEnv::new(
        "uv-shim-test".to_owned(),
        crate::sys::NAPI_VERSION as i32,
        host,
        None,
        Arc::clone(&active_refs),
    ));
    (env, wakes, active_refs, Context::default())
}

unsafe extern "C" fn bump_handle_data(handle: *mut c_void) {
    // SAFETY: tests store a pointer to an `AtomicUsize` in `TestHandle::data`.
    let h = unsafe { &*handle.cast::<TestHandle>() };
    // SAFETY: `h.data` was initialized to a live `AtomicUsize` for the test's duration.
    let counter = unsafe { &*h.data.cast::<AtomicUsize>() };
    counter.fetch_add(1, Ordering::SeqCst);
}

#[test]
fn uv_async_send_coalesces_wakes_and_preserves_handle_data() {
    let (env, wakes, refs, mut cx) = make_test_env();
    let loop_ptr = env.uv_loop.as_raw_ptr();
    let fired = AtomicUsize::new(0);
    let closed = AtomicUsize::new(0);
    let mut handle = TestHandle {
        data: (&raw const fired).cast_mut().cast(),
        loop_: null_mut(),
    };
    let raw = (&raw mut handle).cast::<c_void>();

    // SAFETY: `raw` points to a valid `TestHandle` starting with `{ data, loop_ }`.
    unsafe {
        assert_eq!(
            uv_async_init(null_mut(), raw, Some(bump_handle_data)),
            UV_EINVAL
        );
        assert_eq!(
            uv_async_init(loop_ptr, null_mut(), Some(bump_handle_data)),
            UV_EINVAL
        );
        assert_eq!(uv_async_init(loop_ptr, raw, Some(bump_handle_data)), 0);
        assert_eq!(handle.loop_, loop_ptr);
        assert_eq!(handle.data, (&raw const fired).cast_mut().cast());
        assert_eq!(uv_is_active(raw), 1);
        assert_eq!(refs.load(Ordering::SeqCst), 1);

        // Coalesce two sends across threads into a single poll callback.
        let addr = raw as usize;
        std::thread::spawn(move || {
            assert_eq!(uv_async_send(addr as *mut c_void), 0);
            assert_eq!(uv_async_send(addr as *mut c_void), 0);
        })
        .join()
        .expect("join sender thread");
    }
    assert!(wakes.load(Ordering::SeqCst) >= 1);
    assert!(env.uv_loop.poll(&env, &mut cx));
    assert_eq!(fired.load(Ordering::SeqCst), 1);
    assert!(!env.uv_loop.poll(&env, &mut cx));

    // Ref / unref / close lifecycle.
    // SAFETY: `raw` is registered on `env.uv_loop` and points to our `TestHandle`.
    unsafe {
        (*raw.cast::<TestHandle>()).data = (&raw const closed).cast_mut().cast();
        uv_unref(raw);
        assert_eq!(refs.load(Ordering::SeqCst), 0);
        uv_ref(raw);
        assert_eq!(refs.load(Ordering::SeqCst), 1);
        uv_close(raw, Some(bump_handle_data));
        uv_close(raw, Some(bump_handle_data));
        assert_eq!(uv_is_closing(raw), 1);
        assert_eq!(uv_is_active(raw), 0);
    }
    assert!(env.uv_loop.poll(&env, &mut cx));
    assert_eq!(closed.load(Ordering::SeqCst), 1);
    assert_eq!(refs.load(Ordering::SeqCst), 0);
    // SAFETY: handle was unregistered after close callback drained.
    unsafe {
        assert_eq!(uv_is_closing(raw), 0);
        assert_eq!(uv_async_send(raw), UV_EINVAL);
    }
    env.uv_loop.shutdown();
}

#[test]
fn uv_check_and_idle_start_stop_ref_and_reject_mismatched_kind() {
    let (env, _wakes, refs, mut cx) = make_test_env();
    let loop_ptr = env.uv_loop.as_raw_ptr();
    let idle_hits = AtomicUsize::new(0);
    let check_hits = AtomicUsize::new(0);
    let mut idle = TestHandle {
        data: (&raw const idle_hits).cast_mut().cast(),
        loop_: null_mut(),
    };
    let mut check = TestHandle {
        data: (&raw const check_hits).cast_mut().cast(),
        loop_: null_mut(),
    };
    let raw_idle = (&raw mut idle).cast::<c_void>();
    let raw_check = (&raw mut check).cast::<c_void>();

    // SAFETY: valid `TestHandle` headers bound to `loop_ptr`.
    unsafe {
        assert_eq!(uv_idle_init(loop_ptr, raw_idle), 0);
        assert_eq!(uv_check_init(loop_ptr, raw_check), 0);
        assert_eq!(uv_is_active(raw_idle), 0);
        assert_eq!(uv_is_active(raw_check), 0);
        assert_eq!(refs.load(Ordering::SeqCst), 0);

        // Kind mismatch and null callback fail with UV_EINVAL.
        assert_eq!(uv_check_start(raw_idle, Some(bump_handle_data)), UV_EINVAL);
        assert_eq!(uv_idle_start(raw_check, Some(bump_handle_data)), UV_EINVAL);
        assert_eq!(uv_idle_start(raw_idle, None), UV_EINVAL);

        assert_eq!(uv_idle_start(raw_idle, Some(bump_handle_data)), 0);
        assert_eq!(uv_check_start(raw_check, Some(bump_handle_data)), 0);
        assert_eq!(uv_is_active(raw_idle), 1);
        assert_eq!(uv_is_active(raw_check), 1);
        assert_eq!(refs.load(Ordering::SeqCst), 2);
    }
    assert!(env.uv_loop.poll(&env, &mut cx));
    assert_eq!(idle_hits.load(Ordering::SeqCst), 1);
    assert_eq!(check_hits.load(Ordering::SeqCst), 1);

    // SAFETY: stopping active handles transitions them back to inactive.
    unsafe {
        assert_eq!(uv_idle_stop(raw_idle), 0);
        assert_eq!(uv_check_stop(raw_check), 0);
        assert_eq!(uv_is_active(raw_idle), 0);
        assert_eq!(uv_is_active(raw_check), 0);
        assert_eq!(refs.load(Ordering::SeqCst), 0);
        uv_close(raw_idle, None);
        uv_close(raw_check, None);
    }
    assert!(env.uv_loop.poll(&env, &mut cx));
    assert_eq!(idle_hits.load(Ordering::SeqCst), 1);
    assert_eq!(check_hits.load(Ordering::SeqCst), 1);
    env.uv_loop.shutdown();
}

#[test]
fn uv_queue_work_runs_off_thread_and_delivers_after_work_on_poll() {
    struct WorkReq {
        worker_tid: Mutex<Option<std::thread::ThreadId>>,
        after_status: AtomicUsize,
        after_ran: AtomicUsize,
    }

    unsafe extern "C" fn work_fn(req: *mut c_void) {
        // SAFETY: `req` points to a stack-pinned `WorkReq` alive until after `poll`.
        let r = unsafe { &*req.cast::<WorkReq>() };
        if let Ok(mut slot) = r.worker_tid.lock() {
            *slot = Some(std::thread::current().id());
        }
    }

    unsafe extern "C" fn after_fn(req: *mut c_void, status: c_int) {
        // SAFETY: `req` points to `WorkReq`.
        let r = unsafe { &*req.cast::<WorkReq>() };
        r.after_status.store(status as usize, Ordering::SeqCst);
        r.after_ran.fetch_add(1, Ordering::SeqCst);
    }

    let (env, _wakes, refs, mut cx) = make_test_env();
    let loop_ptr = env.uv_loop.as_raw_ptr();
    let mut req = WorkReq {
        worker_tid: Mutex::new(None),
        after_status: AtomicUsize::new(999),
        after_ran: AtomicUsize::new(0),
    };
    let raw_req = (&raw mut req).cast::<c_void>();

    // SAFETY: `raw_req` outlives the queued work and poll below.
    unsafe {
        assert_eq!(
            uv_queue_work(loop_ptr, null_mut(), Some(work_fn), Some(after_fn)),
            UV_EINVAL
        );
        assert_eq!(
            uv_queue_work(loop_ptr, raw_req, None, Some(after_fn)),
            UV_EINVAL
        );
        assert_eq!(
            uv_queue_work(null_mut(), raw_req, Some(work_fn), Some(after_fn)),
            UV_EINVAL
        );
        assert_eq!(
            uv_queue_work(loop_ptr, raw_req, Some(work_fn), Some(after_fn)),
            0
        );
    }
    assert_eq!(refs.load(Ordering::SeqCst), 1);

    let deadline = Instant::now() + Duration::from_secs(5);
    while req.after_ran.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        let seen = env.uv_loop.notify_gen();
        if !env.uv_loop.poll(&env, &mut cx) {
            env.uv_loop.wait_notify(seen, Duration::from_millis(50));
        }
    }
    assert_eq!(req.after_ran.load(Ordering::SeqCst), 1);
    assert_eq!(req.after_status.load(Ordering::SeqCst), 0);
    assert_eq!(refs.load(Ordering::SeqCst), 0);
    let worker_tid = req
        .worker_tid
        .lock()
        .expect("lock tid")
        .expect("worker ran");
    assert_ne!(worker_tid, std::thread::current().id());

    env.uv_loop.shutdown();
    // SAFETY: loop has been shut down, so new work is rejected.
    unsafe {
        assert_eq!(
            uv_queue_work(loop_ptr, raw_req, Some(work_fn), Some(after_fn)),
            UV_EINVAL
        );
    }
}

#[test]
fn uv_mutex_and_uv_thread_synchronize_across_threads() {
    struct Shared {
        mutex: RawMutex,
        counter: usize,
        trylock_busy: c_int,
        worker_ran: AtomicUsize,
    }

    unsafe extern "C" fn try_while_locked(arg: *mut c_void) {
        // SAFETY: `arg` points to `Shared` alive until `uv_thread_join`.
        let s = unsafe { &mut *arg.cast::<Shared>() };
        let m = (&raw mut s.mutex).cast::<c_void>();
        // SAFETY: `m` is an initialized mutex owned by `Shared`.
        s.trylock_busy = unsafe { uv_mutex_trylock(m) };
        // SAFETY: `m` is valid and balanced lock/unlock.
        unsafe {
            uv_mutex_lock(m);
            s.counter += 41;
            uv_mutex_unlock(m);
        }
        s.worker_ran.fetch_add(1, Ordering::SeqCst);
    }

    let mut shared = Shared {
        mutex: RawMutex([0; 64]),
        counter: 1,
        trylock_busy: 0,
        worker_ran: AtomicUsize::new(0),
    };
    let m = (&raw mut shared.mutex).cast::<c_void>();
    let mut tid = RawThread([0; 16]);
    let raw_tid = (&raw mut tid).cast::<c_void>();

    // SAFETY: null guards, then valid mutex and thread lifecycle.
    unsafe {
        assert_eq!(uv_mutex_init(null_mut()), UV_EINVAL);
        assert_eq!(uv_mutex_trylock(null_mut()), UV_EINVAL);
        assert_eq!(
            uv_thread_create(null_mut(), Some(try_while_locked), null_mut()),
            UV_EINVAL
        );
        assert_eq!(uv_thread_create(raw_tid, None, null_mut()), UV_EINVAL);
        assert_eq!(uv_thread_join(null_mut()), UV_EINVAL);

        assert_eq!(uv_mutex_init(m), 0);
        assert_eq!(uv_mutex_trylock(m), 0);
        assert_eq!(
            uv_thread_create(raw_tid, Some(try_while_locked), (&raw mut shared).cast()),
            0
        );
        // Hold lock briefly so the worker observes contention on `uv_mutex_trylock`.
        uv_sleep(30);
        uv_mutex_unlock(m);
        assert_eq!(uv_thread_join(raw_tid), 0);
        uv_mutex_destroy(m);
    }
    assert_eq!(shared.worker_ran.load(Ordering::SeqCst), 1);
    assert_ne!(
        shared.trylock_busy, 0,
        "trylock from another thread must report busy"
    );
    assert_eq!(shared.counter, 42);
}

#[test]
fn uv_hrtime_and_uv_now_advance_monotonically_across_sleep() {
    // SAFETY: clock and sleep helpers have no pointer preconditions.
    let (t0_ns, t0_ms, t1_ns, t1_ms) = unsafe {
        let ns0 = uv_hrtime();
        let ms0 = uv_now(std::ptr::null());
        uv_sleep(25);
        let ns1 = uv_hrtime();
        let ms1 = uv_now(std::ptr::null());
        (ns0, ms0, ns1, ms1)
    };
    assert!(
        t1_ns >= t0_ns + 10_000_000,
        "hrtime delta too small: {t0_ns} -> {t1_ns}"
    );
    assert!(
        t1_ms >= t0_ms + 10,
        "uv_now delta too small: {t0_ms} -> {t1_ms}"
    );
}

#[test]
fn uv_default_loop_and_thread_self_behave_consistently() {
    // SAFETY: `uv_default_loop` and `uv_thread_self` take no pointer arguments.
    unsafe {
        let l1 = uv_default_loop();
        let l2 = uv_default_loop();
        assert!(!l1.is_null());
        assert_eq!(l1, l2);

        let mut handle = TestHandle {
            data: null_mut(),
            loop_: null_mut(),
        };
        let raw = (&raw mut handle).cast::<c_void>();
        assert_eq!(uv_timer_init(l1, raw), 0);
        assert_eq!(handle.loop_, l1);
        uv_close(raw, None);

        let main_tid = uv_thread_self() as usize;
        assert_eq!(main_tid, uv_thread_self() as usize);
        let child_tid = std::thread::spawn(|| uv_thread_self() as usize)
            .join()
            .expect("join thread_self worker");
        assert_ne!(main_tid, child_tid);
    }
}

#[test]
fn uv_once_runs_exactly_once_and_synchronizes_waiters() {
    static ONCE_HITS: AtomicUsize = AtomicUsize::new(0);
    static ONCE_FINISHED: AtomicBool = AtomicBool::new(false);

    unsafe extern "C" fn init_fn() {
        std::thread::sleep(Duration::from_millis(20));
        ONCE_HITS.fetch_add(1, Ordering::SeqCst);
        ONCE_FINISHED.store(true, Ordering::Release);
    }

    #[repr(C, align(8))]
    struct RawOnce([u8; 32]);

    ONCE_HITS.store(0, Ordering::SeqCst);
    ONCE_FINISHED.store(false, Ordering::SeqCst);
    let guard = Arc::new(RawOnce([0; 32]));
    let mut threads = Vec::new();
    for _ in 0..4 {
        let g = Arc::clone(&guard);
        threads.push(std::thread::spawn(move || {
            let ptr = std::ptr::from_ref(&*g).cast_mut().cast::<c_void>();
            // SAFETY: `ptr` points to a zero-initialized `uv_once_t` buffer alive across joins.
            unsafe { uv_once(ptr, Some(init_fn)) };
            assert!(
                ONCE_FINISHED.load(Ordering::Acquire),
                "waiter must not return before uv_once callback completes"
            );
        }));
    }
    for th in threads {
        th.join().expect("join uv_once worker");
    }
    assert_eq!(ONCE_HITS.load(Ordering::SeqCst), 1);
}

#[test]
fn uv_cond_wait_signal_broadcast_and_timedwait() {
    use crate::uv_sync::UV_ETIMEDOUT;

    #[repr(C, align(8))]
    struct RawCond([u8; 96]);

    struct Shared {
        mutex: RawMutex,
        cond: RawCond,
        ready: bool,
        woken: AtomicUsize,
    }

    let shared = Arc::new(Shared {
        mutex: RawMutex([0; 64]),
        cond: RawCond([0; 96]),
        ready: false,
        woken: AtomicUsize::new(0),
    });
    let s_ptr = Arc::as_ptr(&shared) as usize;
    let m_ptr = (&raw const shared.mutex).cast_mut().cast::<c_void>();
    let c_ptr = (&raw const shared.cond).cast_mut().cast::<c_void>();

    // SAFETY: `m_ptr` and `c_ptr` point to properly aligned buffers inside `shared`.
    unsafe {
        assert_eq!(uv_cond_init(null_mut()), UV_EINVAL);
        assert_eq!(uv_cond_timedwait(null_mut(), m_ptr, 1_000_000), UV_EINVAL);
        assert_eq!(uv_mutex_init(m_ptr), 0);
        assert_eq!(uv_cond_init(c_ptr), 0);

        // Timed wait must time out cleanly when nobody signals.
        uv_mutex_lock(m_ptr);
        let timed = uv_cond_timedwait(c_ptr, m_ptr, 15_000_000);
        uv_mutex_unlock(m_ptr);
        assert_eq!(timed, UV_ETIMEDOUT);

        // Spawn two waiters and wake both with `uv_cond_broadcast`.
        let mut waiters = Vec::new();
        for _ in 0..2 {
            waiters.push(std::thread::spawn(move || {
                let s = &*(s_ptr as *const Shared);
                let m = (&raw const s.mutex).cast_mut().cast::<c_void>();
                let c = (&raw const s.cond).cast_mut().cast::<c_void>();
                uv_mutex_lock(m);
                while !std::ptr::read_volatile(&raw const s.ready) {
                    uv_cond_wait(c, m);
                }
                s.woken.fetch_add(1, Ordering::SeqCst);
                uv_mutex_unlock(m);
            }));
        }
        uv_sleep(20);
        uv_mutex_lock(m_ptr);
        std::ptr::write_volatile(&raw const shared.ready as *mut bool, true);
        uv_cond_broadcast(c_ptr);
        uv_mutex_unlock(m_ptr);
        for w in waiters {
            w.join().expect("join cond waiter");
        }
        assert_eq!(shared.woken.load(Ordering::SeqCst), 2);

        uv_cond_destroy(c_ptr);
        uv_mutex_destroy(m_ptr);
    }
}

#[test]
fn uv_rwlock_sem_and_key_primitives_work_across_threads() {
    use crate::uv_sync::UV_EAGAIN;

    let mut rw_buf = [0u8; 8];
    let mut sem_buf = [0u8; 8];
    let mut key_buf = [0u8; 8];
    let rw = (&raw mut rw_buf).cast::<c_void>();
    let sem = (&raw mut sem_buf).cast::<c_void>();
    let key = (&raw mut key_buf).cast::<c_void>();

    // SAFETY: non-null stack buffers tracked by pointer address in `uv_sync`.
    unsafe {
        assert_eq!(uv_rwlock_init(null_mut()), UV_EINVAL);
        assert_eq!(uv_rwlock_init(rw), 0);
        assert_eq!(uv_rwlock_tryrdlock(rw), 0);
        assert_eq!(uv_rwlock_tryrdlock(rw), 0);
        assert_eq!(uv_rwlock_trywrlock(rw), UV_EBUSY);
        uv_rwlock_rdunlock(rw);
        uv_rwlock_rdunlock(rw);
        assert_eq!(uv_rwlock_trywrlock(rw), 0);
        assert_eq!(uv_rwlock_tryrdlock(rw), UV_EBUSY);
        assert_eq!(uv_rwlock_trywrlock(rw), UV_EBUSY);
        uv_rwlock_wrunlock(rw);
        uv_rwlock_destroy(rw);

        assert_eq!(uv_sem_init(null_mut(), 0), UV_EINVAL);
        assert_eq!(uv_sem_init(sem, 1), 0);
        assert_eq!(uv_sem_trywait(sem), 0);
        assert_eq!(uv_sem_trywait(sem), UV_EAGAIN);
        let sem_addr = sem as usize;
        let poster = std::thread::spawn(move || {
            uv_sleep(15);
            uv_sem_post(sem_addr as *mut c_void);
        });
        uv_sem_wait(sem);
        poster.join().expect("join sem poster");
        uv_sem_destroy(sem);

        assert_eq!(uv_key_create(null_mut()), UV_EINVAL);
        assert_eq!(uv_key_create(key), 0);
        assert!(uv_key_get(key).is_null());
        let main_val = 0x1234usize as *mut c_void;
        uv_key_set(key, main_val);
        assert_eq!(uv_key_get(key), main_val);
        let key_addr = key as usize;
        let other_saw = std::thread::spawn(move || {
            let k = key_addr as *mut c_void;
            assert!(uv_key_get(k).is_null());
            uv_key_set(k, 0x5678usize as *mut c_void);
            uv_key_get(k) as usize
        })
        .join()
        .expect("join key worker");
        assert_eq!(other_saw, 0x5678);
        assert_eq!(uv_key_get(key), main_val);

        // Deleting and recreating at the same address must start clean with NULL.
        uv_key_delete(key);
        assert_eq!(uv_key_create(key), 0);
        assert!(uv_key_get(key).is_null());
        uv_key_delete(key);
    }
}

#[test]
fn uv_timer_oneshot_repeat_again_and_stop() {
    let (env, _wakes, refs, mut cx) = make_test_env();
    let loop_ptr = env.uv_loop.as_raw_ptr();
    let hits = AtomicUsize::new(0);
    let mut timer = TestHandle {
        data: (&raw const hits).cast_mut().cast(),
        loop_: null_mut(),
    };
    let raw = (&raw mut timer).cast::<c_void>();

    // SAFETY: `raw` is a valid `TestHandle` header bound to `loop_ptr`.
    unsafe {
        assert_eq!(uv_timer_init(loop_ptr, raw), 0);
        assert_eq!(uv_timer_again(raw), UV_EINVAL);
        assert_eq!(uv_timer_start(raw, None, 10, 0), UV_EINVAL);
        assert_eq!(uv_timer_get_repeat(raw), 0);

        // Repeating timer: initial 10ms, repeat 15ms.
        assert_eq!(uv_timer_start(raw, Some(bump_handle_data), 10, 15), 0);
        assert_eq!(uv_is_active(raw), 1);
        assert_eq!(uv_timer_get_repeat(raw), 15);
        assert_eq!(refs.load(Ordering::SeqCst), 1);
    }

    let deadline = Instant::now() + Duration::from_secs(3);
    while hits.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
        let seen = env.uv_loop.notify_gen();
        if !env.uv_loop.poll(&env, &mut cx) {
            env.uv_loop.wait_notify(seen, Duration::from_millis(50));
        }
    }
    assert!(hits.load(Ordering::SeqCst) >= 2);

    // SAFETY: stop, adjust repeat, restart via `uv_timer_again`, then stop and close.
    unsafe {
        assert_eq!(uv_timer_stop(raw), 0);
        assert_eq!(uv_is_active(raw), 0);
        assert_eq!(refs.load(Ordering::SeqCst), 0);

        let before = hits.load(Ordering::SeqCst);
        uv_timer_set_repeat(raw, 10);
        assert_eq!(uv_timer_get_repeat(raw), 10);
        assert_eq!(uv_timer_again(raw), 0);
        assert_eq!(uv_is_active(raw), 1);
        assert_eq!(refs.load(Ordering::SeqCst), 1);

        let deadline = Instant::now() + Duration::from_secs(3);
        while hits.load(Ordering::SeqCst) == before && Instant::now() < deadline {
            let seen = env.uv_loop.notify_gen();
            if !env.uv_loop.poll(&env, &mut cx) {
                env.uv_loop.wait_notify(seen, Duration::from_millis(50));
            }
        }
        assert!(hits.load(Ordering::SeqCst) > before);

        uv_timer_set_repeat(raw, 0);
        assert_eq!(uv_timer_again(raw), 0);
        assert_eq!(uv_is_active(raw), 0);
        assert_eq!(refs.load(Ordering::SeqCst), 0);
        uv_close(raw, None);
    }
    assert!(env.uv_loop.poll(&env, &mut cx));
    env.uv_loop.shutdown();
}

struct CancelBlocker {
    gate: Mutex<bool>,
    cv: Condvar,
    started: AtomicUsize,
    ran: AtomicUsize,
    after_status: Mutex<Vec<c_int>>,
}

unsafe extern "C" fn cancel_block_work(req: *mut c_void) {
    // SAFETY: `req` stores a `*const CancelBlocker` pointer in its first field.
    let b = unsafe { &*(*req.cast::<*const CancelBlocker>()) };
    b.started.fetch_add(1, Ordering::SeqCst);
    if let Ok(mut g) = b.gate.lock() {
        while !*g {
            match b.cv.wait(g) {
                Ok(next) => g = next,
                Err(_) => return,
            }
        }
    }
}

unsafe extern "C" fn cancel_skipped_work(req: *mut c_void) {
    // SAFETY: `req` stores a `*const CancelBlocker` pointer in its first field.
    let b = unsafe { &*(*req.cast::<*const CancelBlocker>()) };
    b.ran.fetch_add(1, Ordering::SeqCst);
}

unsafe extern "C" fn cancel_record_after(req: *mut c_void, status: c_int) {
    // SAFETY: `req` stores a `*const CancelBlocker` pointer in its first field.
    let b = unsafe { &*(*req.cast::<*const CancelBlocker>()) };
    if let Ok(mut list) = b.after_status.lock() {
        list.push(status);
    }
}

#[test]
fn uv_cancel_cancels_queued_work_and_reports_busy_or_invalid() {
    let (env, _wakes, refs, mut cx) = make_test_env();
    let loop_ptr = env.uv_loop.as_raw_ptr();
    let blocker = CancelBlocker {
        gate: Mutex::new(false),
        cv: Condvar::new(),
        started: AtomicUsize::new(0),
        ran: AtomicUsize::new(0),
        after_status: Mutex::new(Vec::new()),
    };

    let pool_size = std::env::var("UV_THREADPOOL_SIZE")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .map_or(4, |n| n.clamp(1, 64));
    let mut blockers: Vec<*const CancelBlocker> = vec![&raw const blocker; pool_size + 4];
    let mut cancellable: *const CancelBlocker = &raw const blocker;

    // SAFETY: invalid/null cancel checks, then queue & cancel real work requests.
    unsafe {
        assert_eq!(uv_cancel(null_mut()), UV_EINVAL);
        assert_eq!(uv_cancel((&raw mut cancellable).cast()), UV_EINVAL);

        for slot in &mut blockers {
            assert_eq!(
                uv_queue_work(
                    loop_ptr,
                    std::ptr::from_mut(slot).cast(),
                    Some(cancel_block_work),
                    Some(cancel_record_after),
                ),
                0
            );
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while blocker.started.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(blocker.started.load(Ordering::SeqCst) >= 1);

        let raw_cancel = (&raw mut cancellable).cast::<c_void>();
        assert_eq!(
            uv_queue_work(
                loop_ptr,
                raw_cancel,
                Some(cancel_skipped_work),
                Some(cancel_record_after),
            ),
            0
        );
        assert_eq!(uv_cancel(raw_cancel), 0, "queued work must be cancellable");
        assert!(
            blockers
                .iter_mut()
                .any(|slot| uv_cancel(std::ptr::from_mut(slot).cast()) == UV_EBUSY),
            "running work request must report UV_EBUSY"
        );
    }

    if let Ok(mut g) = blocker.gate.lock() {
        *g = true;
        blocker.cv.notify_all();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while refs.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
        let seen = env.uv_loop.notify_gen();
        if !env.uv_loop.poll(&env, &mut cx) {
            env.uv_loop.wait_notify(seen, Duration::from_millis(50));
        }
    }
    assert_eq!(refs.load(Ordering::SeqCst), 0);
    assert_eq!(blocker.ran.load(Ordering::SeqCst), 0);
    let statuses = blocker.after_status.lock().expect("statuses").clone();
    assert!(statuses.contains(&UV_ECANCELED), "statuses: {statuses:?}");
    env.uv_loop.shutdown();
}

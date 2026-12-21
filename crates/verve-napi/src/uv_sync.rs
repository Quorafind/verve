//! Cross-platform libuv 1.x thread, once, condition-variable, rwlock, semaphore, and TLS shims.
//!
//! `uv_cond_*` pairs natively with `uv_mutex_*` (`CONDITION_VARIABLE` + `CRITICAL_SECTION` on
//! Windows; `pthread_cond_t` + `pthread_mutex_t` on Unix). `uv_rwlock_*`, `uv_sem_*`, and
//! `uv_key_*` track state in pointer-keyed maps without writing private bytes into caller structs,
//! avoiding cross-platform libuv struct-size mismatches (e.g., 4-byte `semaphore_t` on macOS).

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{c_int, c_uint, c_void};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

pub(crate) const UV_EINVAL: c_int = -22;

#[cfg(windows)]
pub(crate) const UV_EBUSY: c_int = -4082;
#[cfg(unix)]
pub(crate) const UV_EBUSY: c_int = -libc::EBUSY;

#[cfg(windows)]
pub(crate) const UV_EAGAIN: c_int = -4088;
#[cfg(unix)]
pub(crate) const UV_EAGAIN: c_int = -libc::EAGAIN;

#[cfg(windows)]
pub(crate) const UV_ETIMEDOUT: c_int = -4039;
#[cfg(unix)]
pub(crate) const UV_ETIMEDOUT: c_int = -libc::ETIMEDOUT;

#[cfg(windows)]
pub(crate) const UV_ECANCELED: c_int = -4081;
#[cfg(unix)]
pub(crate) const UV_ECANCELED: c_int = -libc::ECANCELED;

/// `uv_once` callback signature (`void (*callback)(void)`).
pub type UvOnceCallback = unsafe extern "C" fn();

// ─── Platform-native uv_thread_self, uv_once, and uv_cond_* ─────────────────────────────────

#[cfg(windows)]
mod platform_sync {
    use super::*;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::atomic::AtomicU8;

    const ERROR_TIMEOUT: u32 = 1460;
    const INFINITE: u32 = 0xFFFF_FFFF;

    const ONCE_UNRUN: u8 = 0;
    const ONCE_RUNNING: u8 = 1;
    const ONCE_DONE: u8 = 2;

    unsafe extern "system" {
        fn GetCurrentThreadId() -> u32;
        fn GetLastError() -> u32;
        fn InitializeConditionVariable(cond: *mut c_void);
        fn WakeConditionVariable(cond: *mut c_void);
        fn WakeAllConditionVariable(cond: *mut c_void);
        fn SleepConditionVariableCS(cond: *mut c_void, cs: *mut c_void, millis: u32) -> i32;
    }

    fn once_waiter() -> &'static (Mutex<()>, Condvar) {
        static WAITER: OnceLock<(Mutex<()>, Condvar)> = OnceLock::new();
        WAITER.get_or_init(|| (Mutex::new(()), Condvar::new()))
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn uv_thread_self() -> *mut c_void {
        // SAFETY: `GetCurrentThreadId` has no preconditions and returns the caller's thread ID.
        (unsafe { GetCurrentThreadId() } as usize) as *mut c_void
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn uv_once(guard: *mut c_void, callback: Option<UvOnceCallback>) {
        let Some(cb) = callback else {
            return;
        };
        if guard.is_null() {
            return;
        }
        // SAFETY: Windows libuv 1.x defines `uv_once_t` as `{ unsigned char ran; HANDLE event; }`
        // initialized to `{ 0, NULL }`. Accessing only the leading 1-byte `ran` field as
        // `AtomicU8` stays strictly within `uv_once_t` and preserves `UV_ONCE_INIT` compatibility.
        let state = unsafe { &*guard.cast::<AtomicU8>() };
        if state.load(Ordering::Acquire) == ONCE_DONE {
            return;
        }
        let (lock, cv) = once_waiter();
        let Ok(mut g) = lock.lock() else {
            return;
        };
        loop {
            match state.load(Ordering::Acquire) {
                ONCE_DONE => return,
                ONCE_UNRUN => {
                    if state
                        .compare_exchange(
                            ONCE_UNRUN,
                            ONCE_RUNNING,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        // Release the global lock before invoking `cb` so nested `uv_once` calls
                        // on distinct guards cannot deadlock.
                        drop(g);
                        let _ = catch_unwind(AssertUnwindSafe(|| {
                            // SAFETY: caller supplied a valid `uv_once` initialization function.
                            unsafe { cb() }
                        }));
                        let _done_guard = lock.lock();
                        state.store(ONCE_DONE, Ordering::Release);
                        cv.notify_all();
                        return;
                    }
                }
                _ => match cv.wait(g) {
                    Ok(next) => g = next,
                    Err(_) => return,
                },
            }
        }
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn uv_cond_init(cond: *mut c_void) -> c_int {
        if cond.is_null() {
            return UV_EINVAL;
        }
        // SAFETY: on Windows `uv_cond_t` begins with a `CONDITION_VARIABLE` union member.
        unsafe { InitializeConditionVariable(cond) };
        0
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn uv_cond_destroy(_cond: *mut c_void) {}

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn uv_cond_signal(cond: *mut c_void) {
        if !cond.is_null() {
            // SAFETY: caller owns an initialized `CONDITION_VARIABLE`.
            unsafe { WakeConditionVariable(cond) };
        }
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn uv_cond_broadcast(cond: *mut c_void) {
        if !cond.is_null() {
            // SAFETY: caller owns an initialized `CONDITION_VARIABLE`.
            unsafe { WakeAllConditionVariable(cond) };
        }
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn uv_cond_wait(cond: *mut c_void, mutex: *mut c_void) {
        if !cond.is_null() && !mutex.is_null() {
            // SAFETY: `cond` is a `CONDITION_VARIABLE` and `mutex` is a locked `CRITICAL_SECTION`.
            let _ = unsafe { SleepConditionVariableCS(cond, mutex, INFINITE) };
        }
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn uv_cond_timedwait(
        cond: *mut c_void,
        mutex: *mut c_void,
        timeout: u64,
    ) -> c_int {
        if cond.is_null() || mutex.is_null() {
            return UV_EINVAL;
        }
        let millis = if timeout == 0 {
            0
        } else {
            timeout
                .saturating_add(999_999)
                .checked_div(1_000_000)
                .unwrap_or(0)
                .min(u64::from(INFINITE - 1)) as u32
        };
        // SAFETY: `cond` is a `CONDITION_VARIABLE` and `mutex` is a locked `CRITICAL_SECTION`.
        if unsafe { SleepConditionVariableCS(cond, mutex, millis) } != 0 {
            return 0;
        }
        // SAFETY: reads thread-local Win32 error code immediately after `SleepConditionVariableCS`.
        if unsafe { GetLastError() } == ERROR_TIMEOUT {
            UV_ETIMEDOUT
        } else {
            UV_EINVAL
        }
    }
}

#[cfg(unix)]
mod platform_sync {
    use super::*;

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn uv_thread_self() -> libc::pthread_t {
        // SAFETY: `pthread_self` has no preconditions and returns the calling thread's ID.
        unsafe { libc::pthread_self() }
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn uv_once(guard: *mut c_void, callback: Option<UvOnceCallback>) {
        let Some(cb) = callback else {
            return;
        };
        if guard.is_null() {
            return;
        }
        // SAFETY: on Unix `uv_once_t` is `pthread_once_t` initialized with `PTHREAD_ONCE_INIT`.
        #[cfg(target_vendor = "apple")]
        let _ = unsafe { libc::pthread_once(guard.cast(), Some(cb)) };
        #[cfg(not(target_vendor = "apple"))]
        let _ = unsafe {
            // SAFETY: non-Apple Unix `libc::pthread_once` takes `extern "C" fn()`, which shares
            // the same C ABI as `unsafe extern "C" fn()` (`UvOnceCallback`).
            let init: extern "C" fn() = std::mem::transmute(cb);
            libc::pthread_once(guard.cast(), init)
        };
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn uv_cond_init(cond: *mut c_void) -> c_int {
        if cond.is_null() {
            return UV_EINVAL;
        }
        // SAFETY: on Unix `uv_cond_t` is `pthread_cond_t`.
        let err = unsafe { libc::pthread_cond_init(cond.cast(), std::ptr::null()) };
        if err == 0 { 0 } else { -err }
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn uv_cond_destroy(cond: *mut c_void) {
        if !cond.is_null() {
            // SAFETY: caller owns an initialized `pthread_cond_t`.
            let _ = unsafe { libc::pthread_cond_destroy(cond.cast()) };
        }
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn uv_cond_signal(cond: *mut c_void) {
        if !cond.is_null() {
            // SAFETY: caller owns an initialized `pthread_cond_t`.
            let _ = unsafe { libc::pthread_cond_signal(cond.cast()) };
        }
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn uv_cond_broadcast(cond: *mut c_void) {
        if !cond.is_null() {
            // SAFETY: caller owns an initialized `pthread_cond_t`.
            let _ = unsafe { libc::pthread_cond_broadcast(cond.cast()) };
        }
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn uv_cond_wait(cond: *mut c_void, mutex: *mut c_void) {
        if !cond.is_null() && !mutex.is_null() {
            // SAFETY: `cond` is a `pthread_cond_t` and `mutex` is a locked `pthread_mutex_t`.
            let _ = unsafe { libc::pthread_cond_wait(cond.cast(), mutex.cast()) };
        }
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn uv_cond_timedwait(
        cond: *mut c_void,
        mutex: *mut c_void,
        timeout: u64,
    ) -> c_int {
        if cond.is_null() || mutex.is_null() {
            return UV_EINVAL;
        }
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid stack-allocated `timespec`.
        if unsafe { libc::clock_gettime(libc::CLOCK_REALTIME, &mut ts) } != 0 {
            return UV_EINVAL;
        }
        let add_sec = timeout / 1_000_000_000;
        let add_nsec = (timeout % 1_000_000_000) as i64;
        #[allow(clippy::unnecessary_cast)]
        let mut total_nsec = (ts.tv_nsec as i64) + add_nsec;
        let carry = (total_nsec / 1_000_000_000) as u64;
        total_nsec %= 1_000_000_000;
        let delta_sec =
            libc::time_t::try_from(add_sec.saturating_add(carry)).unwrap_or(libc::time_t::MAX);
        ts.tv_sec = ts.tv_sec.saturating_add(delta_sec);
        ts.tv_nsec = total_nsec as _;
        // SAFETY: `cond` is a `pthread_cond_t`, `mutex` is a locked `pthread_mutex_t`, `ts` is valid.
        let err = unsafe { libc::pthread_cond_timedwait(cond.cast(), mutex.cast(), &ts) };
        if err == 0 {
            0
        } else if err == libc::ETIMEDOUT {
            UV_ETIMEDOUT
        } else {
            -err
        }
    }
}

pub use platform_sync::{
    uv_cond_broadcast, uv_cond_destroy, uv_cond_init, uv_cond_signal, uv_cond_timedwait,
    uv_cond_wait, uv_once, uv_thread_self,
};

// ─── Read-Write Locks (pointer-keyed, zero writes into caller struct) ───────────────────────

#[derive(Default)]
struct RwState {
    readers: usize,
    writer: bool,
    waiting_writers: usize,
}

#[derive(Default)]
struct RwLockInner {
    state: Mutex<RwState>,
    cv: Condvar,
}

fn rwlock_table() -> &'static Mutex<HashMap<usize, Arc<RwLockInner>>> {
    static TABLE: OnceLock<Mutex<HashMap<usize, Arc<RwLockInner>>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lookup_rwlock(rwlock: *mut c_void) -> Option<Arc<RwLockInner>> {
    if rwlock.is_null() {
        return None;
    }
    rwlock_table()
        .lock()
        .ok()
        .and_then(|t| t.get(&(rwlock as usize)).cloned())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_rwlock_init(rwlock: *mut c_void) -> c_int {
    if rwlock.is_null() {
        return UV_EINVAL;
    }
    let Ok(mut table) = rwlock_table().lock() else {
        return UV_EINVAL;
    };
    table.insert(rwlock as usize, Arc::new(RwLockInner::default()));
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_rwlock_destroy(rwlock: *mut c_void) {
    if !rwlock.is_null()
        && let Ok(mut table) = rwlock_table().lock()
    {
        table.remove(&(rwlock as usize));
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_rwlock_rdlock(rwlock: *mut c_void) {
    let Some(inner) = lookup_rwlock(rwlock) else {
        return;
    };
    let Ok(mut st) = inner.state.lock() else {
        return;
    };
    while st.writer || st.waiting_writers > 0 {
        match inner.cv.wait(st) {
            Ok(next) => st = next,
            Err(_) => return,
        }
    }
    st.readers += 1;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_rwlock_tryrdlock(rwlock: *mut c_void) -> c_int {
    let Some(inner) = lookup_rwlock(rwlock) else {
        return UV_EINVAL;
    };
    let Ok(mut st) = inner.state.lock() else {
        return UV_EINVAL;
    };
    if st.writer || st.waiting_writers > 0 {
        return UV_EBUSY;
    }
    st.readers += 1;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_rwlock_rdunlock(rwlock: *mut c_void) {
    let Some(inner) = lookup_rwlock(rwlock) else {
        return;
    };
    if let Ok(mut st) = inner.state.lock() {
        st.readers = st.readers.saturating_sub(1);
        if st.readers == 0 {
            inner.cv.notify_all();
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_rwlock_wrlock(rwlock: *mut c_void) {
    let Some(inner) = lookup_rwlock(rwlock) else {
        return;
    };
    let Ok(mut st) = inner.state.lock() else {
        return;
    };
    st.waiting_writers += 1;
    while st.writer || st.readers > 0 {
        match inner.cv.wait(st) {
            Ok(next) => st = next,
            Err(_) => return,
        }
    }
    st.waiting_writers -= 1;
    st.writer = true;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_rwlock_trywrlock(rwlock: *mut c_void) -> c_int {
    let Some(inner) = lookup_rwlock(rwlock) else {
        return UV_EINVAL;
    };
    let Ok(mut st) = inner.state.lock() else {
        return UV_EINVAL;
    };
    if st.writer || st.readers > 0 {
        return UV_EBUSY;
    }
    st.writer = true;
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_rwlock_wrunlock(rwlock: *mut c_void) {
    let Some(inner) = lookup_rwlock(rwlock) else {
        return;
    };
    if let Ok(mut st) = inner.state.lock() {
        st.writer = false;
        inner.cv.notify_all();
    }
}

// ─── Counting Semaphores (pointer-keyed, zero writes into caller struct) ────────────────────

struct SemInner {
    count: Mutex<u32>,
    cv: Condvar,
}

fn sem_table() -> &'static Mutex<HashMap<usize, Arc<SemInner>>> {
    static TABLE: OnceLock<Mutex<HashMap<usize, Arc<SemInner>>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lookup_sem(sem: *mut c_void) -> Option<Arc<SemInner>> {
    if sem.is_null() {
        return None;
    }
    sem_table()
        .lock()
        .ok()
        .and_then(|t| t.get(&(sem as usize)).cloned())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_sem_init(sem: *mut c_void, value: c_uint) -> c_int {
    if sem.is_null() {
        return UV_EINVAL;
    }
    let Ok(mut table) = sem_table().lock() else {
        return UV_EINVAL;
    };
    table.insert(
        sem as usize,
        Arc::new(SemInner {
            count: Mutex::new(value),
            cv: Condvar::new(),
        }),
    );
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_sem_destroy(sem: *mut c_void) {
    if !sem.is_null()
        && let Ok(mut table) = sem_table().lock()
    {
        table.remove(&(sem as usize));
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_sem_post(sem: *mut c_void) {
    let Some(inner) = lookup_sem(sem) else {
        return;
    };
    if let Ok(mut count) = inner.count.lock() {
        *count = count.saturating_add(1);
        inner.cv.notify_one();
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_sem_wait(sem: *mut c_void) {
    let Some(inner) = lookup_sem(sem) else {
        return;
    };
    let Ok(mut count) = inner.count.lock() else {
        return;
    };
    while *count == 0 {
        match inner.cv.wait(count) {
            Ok(next) => count = next,
            Err(_) => return,
        }
    }
    *count -= 1;
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_sem_trywait(sem: *mut c_void) -> c_int {
    let Some(inner) = lookup_sem(sem) else {
        return UV_EINVAL;
    };
    let Ok(mut count) = inner.count.lock() else {
        return UV_EINVAL;
    };
    if *count == 0 {
        return UV_EAGAIN;
    }
    *count -= 1;
    0
}

// ─── Thread-Local Keys (generational ID + Rust thread_local!, zero writes into caller struct) ─

fn key_table() -> &'static Mutex<HashMap<usize, u64>> {
    static TABLE: OnceLock<Mutex<HashMap<usize, u64>>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn next_key_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

thread_local! {
    static TLS_VALUES: RefCell<HashMap<u64, usize>> = RefCell::new(HashMap::new());
}

fn lookup_key_id(key: *mut c_void) -> Option<u64> {
    if key.is_null() {
        return None;
    }
    key_table()
        .lock()
        .ok()
        .and_then(|t| t.get(&(key as usize)).copied())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_key_create(key: *mut c_void) -> c_int {
    if key.is_null() {
        return UV_EINVAL;
    }
    let Ok(mut table) = key_table().lock() else {
        return UV_EINVAL;
    };
    table.insert(key as usize, next_key_id());
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_key_delete(key: *mut c_void) {
    if key.is_null() {
        return;
    }
    let removed = key_table()
        .lock()
        .ok()
        .and_then(|mut table| table.remove(&(key as usize)));
    if let Some(id) = removed {
        TLS_VALUES.with(|slots| {
            slots.borrow_mut().remove(&id);
        });
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_key_get(key: *mut c_void) -> *mut c_void {
    let Some(id) = lookup_key_id(key) else {
        return null_mut();
    };
    TLS_VALUES.with(|slots| {
        slots
            .borrow()
            .get(&id)
            .copied()
            .map_or(null_mut(), |addr| addr as *mut c_void)
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn uv_key_set(key: *mut c_void, value: *mut c_void) {
    let Some(id) = lookup_key_id(key) else {
        return;
    };
    TLS_VALUES.with(|slots| {
        let mut map = slots.borrow_mut();
        if value.is_null() {
            map.remove(&id);
        } else {
            map.insert(id, value as usize);
        }
    });
}

//! A sleep that is accurate to a millisecond or two, for the frames sent to a window GPUI does
//! not draw. Windows wakes an ordinary timer on its 15.6 ms tick by default, so a 16 ms sleep
//! takes about 31 ms and a 60 Hz clock runs at 30 Hz. Chromium uses a high-resolution waitable
//! timer for this; one thread for the whole process waits on one here, with a queue of
//! deadlines, so the resolution of the whole process is not raised.

use std::time::Duration;
#[cfg(windows)]
use std::time::Instant;

use gpui::AsyncApp;

/// Waits `wait` (not at all for zero).
#[cfg(windows)]
pub(crate) async fn sleep(wait: Duration, _cx: &AsyncApp) {
    if wait.is_zero() {
        return;
    }
    let (done, woken) = async_channel::bounded(1);
    queue::register(Instant::now() + wait, done);
    let _ = woken.recv().await;
}

#[cfg(not(windows))]
pub(crate) async fn sleep(wait: Duration, cx: &AsyncApp) {
    cx.background_executor().timer(wait).await;
}

/// The one thread, started by the first sleep and gone with the process, and the deadlines it
/// serves. Deadlines are absolute (`Instant`s), so a late wake-up never moves the ones after it;
/// the callers skip periods they missed themselves.
#[cfg(windows)]
mod queue {
    use std::cmp::Reverse;
    use std::collections::BinaryHeap;
    use std::ffi::c_void;
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use async_channel::Sender;
    use windows_sys::Win32::Foundation::{HANDLE, WAIT_FAILED};
    use windows_sys::Win32::System::Threading::{
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CancelWaitableTimer, CreateEventW,
        CreateWaitableTimerExW, INFINITE, SetEvent, SetWaitableTimer, TIMER_ALL_ACCESS,
        WaitForMultipleObjects,
    };

    /// A kernel handle, which any thread may use.
    #[derive(Clone, Copy)]
    struct Handle(*mut c_void);
    // SAFETY: a waitable timer or event handle is a process-wide kernel object; the calls made on
    // it here are thread-safe.
    unsafe impl Send for Handle {}
    // SAFETY: as for `Send`.
    unsafe impl Sync for Handle {}

    struct Entry {
        at: Instant,
        seq: u64,
        done: Sender<()>,
    }
    impl PartialEq for Entry {
        fn eq(&self, other: &Self) -> bool {
            (self.at, self.seq) == (other.at, other.seq)
        }
    }
    impl Eq for Entry {}
    impl PartialOrd for Entry {
        fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
            Some(self.cmp(other))
        }
    }
    impl Ord for Entry {
        fn cmp(&self, other: &Self) -> std::cmp::Ordering {
            (self.at, self.seq).cmp(&(other.at, other.seq))
        }
    }

    #[derive(Default)]
    struct Pending {
        heap: BinaryHeap<Reverse<Entry>>,
        seq: u64,
    }

    struct Shared {
        pending: Mutex<Pending>,
        /// Set when an entry is added, so the thread looks at the queue again.
        wake: Handle,
    }

    fn shared() -> &'static Shared {
        static SHARED: OnceLock<Shared> = OnceLock::new();
        SHARED.get_or_init(|| {
            // SAFETY: an unnamed auto-reset event with default security.
            let wake = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
            assert!(!wake.is_null(), "the frame timer needs an event");
            let shared = Shared {
                pending: Mutex::new(Pending::default()),
                wake: Handle(wake),
            };
            std::thread::Builder::new()
                .name("verve-frame-timer".into())
                .spawn(run)
                .expect("the frame timer thread");
            shared
        })
    }

    /// Sends on `done` at `at`.
    pub(super) fn register(at: Instant, done: Sender<()>) {
        let shared = shared();
        {
            let mut pending = shared.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.seq += 1;
            let seq = pending.seq;
            pending.heap.push(Reverse(Entry { at, seq, done }));
        }
        // SAFETY: the event lives as long as the process.
        unsafe { SetEvent(shared.wake.0) };
    }

    fn run() {
        // `shared()` blocks here until the initialiser that spawned this thread is done.
        let shared = shared();
        // SAFETY: an unnamed timer, which is only used by this thread; null when the system has
        // no high-resolution one (before Windows 10 1803), and then the event's timeout serves.
        let timer = unsafe {
            CreateWaitableTimerExW(
                std::ptr::null(),
                std::ptr::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            )
        };
        loop {
            let next = send_due(shared);
            wait_until(shared, timer, next);
        }
    }

    /// Sends to the sleepers whose time has come; answers when the next one is due.
    fn send_due(shared: &Shared) -> Option<Instant> {
        let mut pending = shared.pending.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        while let Some(Reverse(first)) = pending.heap.peek() {
            if first.at > now {
                break;
            }
            if let Some(Reverse(due)) = pending.heap.pop() {
                // A sleeper that is gone (its receiver dropped) has nobody to tell.
                let _ = due.done.try_send(());
            }
        }
        pending.heap.peek().map(|Reverse(first)| first.at)
    }

    /// Waits for `next` (for ever when there is none) or for a new entry. Without a usable timer
    /// the wait on the event has the time out; a wait that fails sleeps instead, so the thread
    /// neither spins nor misses a deadline for long.
    fn wait_until(shared: &Shared, timer: HANDLE, next: Option<Instant>) {
        let wait = next.map(|at| at.saturating_duration_since(Instant::now()));
        let handles = [shared.wake.0 as HANDLE, timer];
        // SAFETY: the handles are valid for the process's life; the due time is a negative count
        // of 100 ns units, which is how a relative time is given.
        let armed = !timer.is_null()
            && unsafe {
                match wait {
                    Some(wait) => {
                        let due = -((wait.as_nanos() / 100).clamp(1, i64::MAX as u128) as i64);
                        SetWaitableTimer(timer, &due, 0, None, std::ptr::null(), 0) != 0
                    }
                    None => CancelWaitableTimer(timer) != 0,
                }
            };
        let (count, ms) = if armed {
            (2, INFINITE)
        } else {
            let ms = wait.map_or(INFINITE, |w| {
                w.as_micros().div_ceil(1000).min(1 << 30) as u32
            });
            (1, ms)
        };
        // SAFETY: as above.
        let result = unsafe { WaitForMultipleObjects(count, handles.as_ptr(), 0, ms) };
        if result == WAIT_FAILED {
            std::thread::sleep(wait.map_or(Duration::from_millis(10), |w| {
                w.clamp(Duration::from_millis(1), Duration::from_millis(100))
            }));
        }
    }
}

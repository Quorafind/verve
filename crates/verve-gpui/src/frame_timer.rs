//! A sleep that is accurate to a millisecond or two, for the frames sent to a window GPUI does
//! not draw. Windows wakes an ordinary timer on its 15.6 ms tick by default, so a 16 ms sleep
//! takes about 31 ms and a 60 Hz clock runs at 30 Hz. Chromium uses a high-resolution waitable
//! timer for this; a thread of its own waits on one here, so the resolution of the whole process
//! is not raised.

use std::time::Duration;

use gpui::AsyncApp;

/// Waits `wait` (not at all for zero).
#[cfg(windows)]
pub(crate) async fn sleep(wait: Duration, _cx: &AsyncApp) {
    if wait.is_zero() {
        return;
    }
    let (done, woken) = async_channel::bounded(1);
    std::thread::spawn(move || {
        block(wait);
        let _ = done.send_blocking(());
    });
    let _ = woken.recv().await;
}

#[cfg(not(windows))]
pub(crate) async fn sleep(wait: Duration, cx: &AsyncApp) {
    cx.background_executor().timer(wait).await;
}

/// Blocks this thread for `wait` on a high-resolution waitable timer, or on an ordinary sleep
/// where the system has none (before Windows 10 1803).
#[cfg(windows)]
fn block(wait: Duration) {
    use windows_sys::Win32::System::Threading::{
        CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE, SetWaitableTimer,
        TIMER_ALL_ACCESS, WaitForSingleObject,
    };
    // SAFETY: the handle is made, waited on and closed here, and nothing else holds it; the due
    // time is a negative count of 100 ns units, which is how a relative time is given.
    unsafe {
        let timer = CreateWaitableTimerExW(
            std::ptr::null(),
            std::ptr::null(),
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            TIMER_ALL_ACCESS,
        );
        if timer.is_null() {
            std::thread::sleep(wait);
            return;
        }
        let due = -((wait.as_nanos() / 100).min(i64::MAX as u128) as i64);
        if SetWaitableTimer(timer, &due, 0, None, std::ptr::null(), 0) == 0 {
            std::thread::sleep(wait);
        } else {
            WaitForSingleObject(timer, INFINITE);
        }
        windows_sys::Win32::Foundation::CloseHandle(timer);
    }
}

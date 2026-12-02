//! Warms the GPU driver on a thread of its own while the shell starts (P42).
//!
//! GPUI makes its Direct3D device on the OS thread, before it calls the shell's start closure, and
//! the first device in a process loads the driver and starts the adapter: about 160 ms of the
//! 250 ms before the app's script could run, measured with `VERVE_TRACE_STARTUP` (`shell_platform`
//! to `shell_running`). A device made here, on another thread, while `gpui_platform::application()`
//! builds DirectWrite, pays that once; the one GPUI makes after it finds the driver loaded. The
//! device is released when the shell starts (`finish`), so it holds no memory afterwards.
//!
//! `VERVE_GPU_PREWARM=0` turns it off. Only Windows does anything here.

/// Starts the warm-up unless the environment turns it off or the shell must not touch the desktop.
pub fn start() {
    #[cfg(windows)]
    windows::start();
}

/// The shell is up: lets go of the warm-up's device.
pub fn finish() {
    #[cfg(windows)]
    windows::finish();
}

#[cfg(windows)]
mod windows {
    use std::ffi::c_void;
    use std::sync::Mutex;
    use std::sync::mpsc::{Sender, channel};

    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryA};

    static DONE: Mutex<Option<Sender<()>>> = Mutex::new(None);

    type CreateDevice = unsafe extern "system" fn(
        adapter: *mut c_void,
        driver_type: u32,
        software: isize,
        flags: u32,
        levels: *const u32,
        level_count: u32,
        sdk_version: u32,
        device: *mut *mut c_void,
        level: *mut u32,
        context: *mut *mut c_void,
    ) -> i32;

    pub(super) fn start() {
        let off = std::env::var_os("VERVE_GPU_PREWARM").is_some_and(|value| value == "0");
        if off || std::env::var_os("VERVE_NO_SYSTEM_DIALOGS").is_some() {
            return;
        }
        let (done, wait) = channel();
        let spawned = std::thread::Builder::new()
            .name("gpu-prewarm".into())
            .spawn(move || {
                let held = make_device();
                // Held until the shell is up, or until the sender is dropped.
                let _ = wait.recv();
                for object in held.into_iter().flatten() {
                    release(object);
                }
            });
        if spawned.is_ok() {
            *DONE.lock().unwrap_or_else(|p| p.into_inner()) = Some(done);
        }
    }

    pub(super) fn finish() {
        if let Some(done) = DONE.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = done.send(());
        }
    }

    /// A hardware device and its context, as `D3D11CreateDevice` gives them; none when it cannot.
    fn make_device() -> Option<[*mut c_void; 2]> {
        // SAFETY: `D3D11CreateDevice` is called with its documented signature; the out-pointers
        // are locals, and what it returns is released once, by `release`.
        unsafe {
            let library = LoadLibraryA(c"d3d11.dll".as_ptr().cast());
            if library.is_null() {
                return None;
            }
            let create = GetProcAddress(library, c"D3D11CreateDevice".as_ptr().cast())?;
            let create: CreateDevice = std::mem::transmute(create);
            let (mut device, mut context, mut level) =
                (std::ptr::null_mut(), std::ptr::null_mut(), 0);
            // Hardware, BGRA support (as GPUI), SDK version 7.
            let result = create(
                std::ptr::null_mut(),
                1,
                0,
                0x20,
                std::ptr::null(),
                0,
                7,
                &mut device,
                &mut level,
                &mut context,
            );
            (result >= 0).then_some([context, device])
        }
    }

    fn release(object: *mut c_void) {
        if object.is_null() {
            return;
        }
        // SAFETY: a COM object's first word is its vtable, whose third entry is `Release`.
        unsafe {
            let vtable = *(object as *const *const usize);
            let release: unsafe extern "system" fn(*mut c_void) -> u32 =
                std::mem::transmute(*vtable.add(2));
            release(object);
        }
    }
}

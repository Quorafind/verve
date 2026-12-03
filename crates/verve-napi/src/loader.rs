//! Dynamic library loader for `.node` native addons with process-wide library caching and
//! support for both `napi_register_module_v1` and static-constructor `napi_module_register`.

use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::c_int;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::{Mutex, OnceLock};

use crate::sys::{NODE_API_DEFAULT_MODULE_API_VERSION, napi_addon_register_func, napi_module};

thread_local! {
    /// Captures a `napi_module*` passed to `napi_module_register` during `dlopen`/`LoadLibraryW`.
    static PENDING_MODULE: Cell<*const napi_module> = const { Cell::new(std::ptr::null()) };
}

/// Called by legacy N-API addons from a static C/C++ constructor during dynamic library load.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_module_register(module: *mut napi_module) {
    if !module.is_null() {
        PENDING_MODULE.with(|slot| slot.set(module.cast_const()));
    }
}

/// Process-wide loaded addon descriptor: each `.node` file is opened once per process and
/// initialized per isolate with its own `NapiEnv`.
#[derive(Clone, Copy)]
pub(crate) struct LoadedAddon {
    /// The module's init function; `None` for a module that registered without one (Node:
    /// "Module has no declared entry point.").
    pub(crate) register: napi_addon_register_func,
    /// What `node_api_module_get_api_version_v1` answers, as the module says it: 8 for a module
    /// without it or registered through `napi_module_register`.
    pub(crate) api_version: i32,
}

// SAFETY: function pointers live in an unloaded-never dynamic library image valid for process life.
unsafe impl Send for LoadedAddon {}
// SAFETY: same as `Send`; `LoadedAddon` holds only immutable code pointers and an `i32`.
unsafe impl Sync for LoadedAddon {}

fn cache() -> &'static Mutex<HashMap<PathBuf, LoadedAddon>> {
    static LOADED: OnceLock<Mutex<HashMap<PathBuf, LoadedAddon>>> = OnceLock::new();
    LOADED.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Loads (or retrieves from the process cache) a `.node` dynamic library and resolves its N-API
/// registration entry point, in Node's order: a module that called `napi_module_register` while
/// it loaded, else `napi_register_module_v1`, else Node's "did not self-register" error.
pub(crate) fn load_library(path: &Path, flags: c_int) -> Result<LoadedAddon, String> {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    if let Ok(guard) = cache().lock()
        && let Some(existing) = guard.get(&canonical)
    {
        return Ok(*existing);
    }

    PENDING_MODULE.with(|slot| slot.set(std::ptr::null()));
    let lib = platform::open(&canonical, flags)?;
    let static_mod = PENDING_MODULE.with(|slot| slot.replace(std::ptr::null()));

    let addon = if static_mod.is_null() {
        let Some(ptr) = platform::symbol(lib, b"napi_register_module_v1\0") else {
            return Err(format!(
                "Module did not self-register: '{}'.",
                path.display()
            ));
        };
        // SAFETY: `napi_register_module_v1` has C signature `napi_value (*)(napi_env, napi_value)`.
        let register: unsafe extern "C" fn(
            crate::sys::napi_env,
            crate::sys::napi_value,
        ) -> crate::sys::napi_value = unsafe { std::mem::transmute(ptr) };
        let version_sym = platform::symbol(lib, b"node_api_module_get_api_version_v1\0");
        let api_version = version_sym.map_or(NODE_API_DEFAULT_MODULE_API_VERSION, |ptr| {
            // SAFETY: `node_api_module_get_api_version_v1` has C signature `int32_t (*)(void)`.
            let f: unsafe extern "C" fn() -> i32 = unsafe { std::mem::transmute(ptr) };
            // SAFETY: symbol resolved from the opened addon library with the standard N-API ABI.
            unsafe { f() }
        });
        LoadedAddon {
            register: Some(register),
            api_version,
        }
    } else {
        LoadedAddon {
            // SAFETY: `static_mod` points to static storage registered by `napi_module_register`.
            register: unsafe { (*static_mod).nm_register_func },
            api_version: NODE_API_DEFAULT_MODULE_API_VERSION,
        }
    };
    if let Ok(mut guard) = cache().lock() {
        guard.insert(canonical, addon);
    }
    Ok(addon)
}

#[cfg(windows)]
mod platform {
    use std::ffi::{OsStr, c_int, c_void};
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_WITH_ALTERED_SEARCH_PATH, LoadLibraryExW,
    };

    pub(super) type Handle = *mut c_void;

    pub(super) fn open(path: &Path, _flags: c_int) -> Result<Handle, String> {
        let wide: Vec<u16> = OsStr::new(path)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` is a NUL-terminated UTF-16 path; `LOAD_WITH_ALTERED_SEARCH_PATH` matches
        // Node's `uv_dlopen` so sibling DLLs next to the `.node` addon are resolved.
        let handle = unsafe {
            LoadLibraryExW(
                wide.as_ptr(),
                std::ptr::null_mut(),
                LOAD_WITH_ALTERED_SEARCH_PATH,
            )
        };
        if handle.is_null() {
            // SAFETY: `GetLastError` has no preconditions.
            let code = unsafe { GetLastError() };
            return Err(format!(
                "LoadLibraryExW('{}') failed with Win32 error {code}",
                path.display()
            ));
        }
        Ok(handle)
    }

    pub(super) fn symbol(handle: Handle, name_nul: &[u8]) -> Option<*const c_void> {
        // SAFETY: `handle` is a valid HMODULE and `name_nul` is NUL-terminated ASCII.
        let proc = unsafe { GetProcAddress(handle, name_nul.as_ptr()) }?;
        Some(proc as *const c_void)
    }
}

#[cfg(unix)]
mod platform {
    use std::ffi::{CStr, CString, c_int, c_void};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    pub(super) type Handle = *mut c_void;

    pub(super) fn open(path: &Path, flags: c_int) -> Result<Handle, String> {
        let c_path = CString::new(path.as_os_str().as_bytes())
            .map_err(|_| "addon path contains NUL byte".to_owned())?;
        let dl_flags = if flags == 0 { libc::RTLD_LAZY } else { flags };
        // SAFETY: `c_path` is a valid NUL-terminated path.
        let handle = unsafe { libc::dlopen(c_path.as_ptr(), dl_flags) };
        if handle.is_null() {
            // SAFETY: `dlerror` returns a NUL-terminated static or TLS string.
            let err = unsafe {
                let ptr = libc::dlerror();
                if ptr.is_null() {
                    "dlopen failed".to_owned()
                } else {
                    CStr::from_ptr(ptr).to_string_lossy().into_owned()
                }
            };
            return Err(format!("dlopen('{}') failed: {err}", path.display()));
        }
        Ok(handle)
    }

    pub(super) fn symbol(handle: Handle, name_nul: &[u8]) -> Option<*const c_void> {
        // SAFETY: `handle` is a valid dlopen handle and `name_nul` is NUL-terminated.
        let ptr = unsafe { libc::dlsym(handle, name_nul.as_ptr().cast()) };
        if ptr.is_null() {
            None
        } else {
            Some(ptr.cast_const())
        }
    }
}

/// Ensures unused imports do not fire across cfg branches.
#[allow(dead_code)]
fn _null() -> *mut std::ffi::c_void {
    null_mut()
}

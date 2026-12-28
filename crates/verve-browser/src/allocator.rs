//! GPUI 入口在启动页面线程之前注册清理钩子。分配器及其原生符号只属于这个可执行文件。

#[cfg(all(
    not(feature = "alloc-trace"),
    any(target_os = "windows", target_os = "macos")
))]
#[global_allocator]
static ALLOCATOR: mimalloc_safe::MiMalloc = mimalloc_safe::MiMalloc;

#[cfg(all(
    feature = "alloc-trace",
    any(target_os = "windows", target_os = "macos")
))]
#[global_allocator]
static ALLOCATOR: verve_browser::alloc_trace::TracingMiMalloc =
    verve_browser::alloc_trace::TracingMiMalloc;

#[cfg(any(target_os = "windows", target_os = "macos"))]
pub fn init() {
    // Values from `mimalloc.h`'s `enum mi_option_e`.
    const MI_OPTION_EAGER_COMMIT: std::ffi::c_int = 3;
    const MI_OPTION_ABANDONED_PAGE_PURGE: std::ffi::c_int = 12;
    const MI_OPTION_PURGE_DELAY: std::ffi::c_int = 15;
    const MI_OPTION_ARENA_PURGE_MULT: std::ffi::c_int = 24;
    const MI_OPTION_PURGE_EXTEND_DELAY: std::ffi::c_int = 25;

    unsafe extern "C" {
        fn mi_option_set_default(option: std::ffi::c_int, value: std::ffi::c_long);
        fn mi_collect(force: bool);
    }

    fn purge() {
        // SAFETY: `MiMalloc` is the active global allocator and `mi_collect` is thread-safe.
        unsafe {
            mi_collect(true);
        }
    }

    // SAFETY: Configures mimalloc defaults before worker threads start while keeping explicit
    // `MIMALLOC_*` environment overrides working.
    unsafe {
        mi_option_set_default(MI_OPTION_EAGER_COMMIT, 0);
        mi_option_set_default(MI_OPTION_ABANDONED_PAGE_PURGE, 1);
        // Keep purge delay short (10 ms) and disable extending the delay on new frees so active
        // 60 fps video/canvas pages do not starve purging and retain hundreds of megabytes of
        // already-freed segments.
        mi_option_set_default(MI_OPTION_PURGE_DELAY, 10);
        mi_option_set_default(MI_OPTION_ARENA_PURGE_MULT, 1);
        mi_option_set_default(MI_OPTION_PURGE_EXTEND_DELAY, 0);
    }
    verve_page::allocator::register_purge(purge);
    verve::boa_engine::heap::register_thread_purge(purge);
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
pub fn dump_stats() {
    unsafe extern "C" {
        fn mi_stats_print(out: *mut std::ffi::c_void);
    }
    // SAFETY: `mi_stats_print(NULL)` is mimalloc's thread-safe stderr stats dump.
    unsafe {
        mi_stats_print(std::ptr::null_mut());
    }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn init() {
    fn purge() {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        // SAFETY: `malloc_trim(0)` is a thread-safe glibc call returning free pages to the OS.
        unsafe {
            let _ = malloc_trim(0);
        }
    }
    verve_page::allocator::register_purge(purge);
    verve::boa_engine::heap::register_thread_purge(purge);
}

#[cfg(not(any(
    target_os = "windows",
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
)))]
pub fn init() {}

//! Windows 进程隔离构建使用系统堆。只在页面已有的清理点回收空闲块，
//! 不调整工作集限额，也不启动定时线程。
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows_sys::Win32::System::{
    Memory::{HeapOptimizeResources, HeapSetInformation},
    SystemServices::{
        HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION, HEAP_OPTIMIZE_RESOURCES_INFORMATION,
    },
};

/// 仅供采用系统分配器的独立浏览器在创建线程前调用。
pub fn init() {
    verve_page::allocator::register_purge(purge);
    verve::boa_engine::heap::register_thread_purge(purge);
}

fn purge() {
    // 图像、脚本与布局可能在同一轮释放内存，按进程合并回收请求。
    static LAST: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    let Ok(mut last) = LAST.get_or_init(Mutex::default).try_lock() else {
        return;
    };
    if last.is_some_and(|at| at.elapsed() < Duration::from_millis(40)) {
        return;
    }
    *last = Some(Instant::now());
    let info = HEAP_OPTIMIZE_RESOURCES_INFORMATION {
        Version: HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION,
        Flags: 0,
    };
    // SAFETY: HeapOptimizeResources 接受空句柄，对当前进程所有支持的堆
    // 回收空闲缓存。结构体和长度使用同一 SDK 类型。
    // 系统若不能回收，保留已有堆缓存，后续分配及释放策略不变。
    unsafe {
        let _ = HeapSetInformation(
            std::ptr::null_mut(),
            HeapOptimizeResources,
            std::ptr::from_ref(&info).cast(),
            size_of_val(&info),
        );
    }
}

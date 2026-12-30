//! Windows 独立进程使用系统分配器。只在页面已有的显式清理点归还空闲块。
use std::io::Write;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use windows_sys::Win32::System::{
    Memory::{GetProcessHeap, HeapOptimizeResources, HeapSetInformation},
    SystemServices::{
        HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION, HEAP_OPTIMIZE_RESOURCES_INFORMATION,
    },
};

/// Browser 和 Electron 的独立进程版在创建线程前调用。要求使用系统分配器。
pub fn init() {
    verve_page::allocator::register_purge(purge);
    // 系统堆没有本线程可单独清理的缓存。覆盖页面层的默认回退，避免每批
    // 图片完成、JIT 等待工作和线程退出时都发起一次进程堆整理。
    verve_page::allocator::register_thread_purge(|| {});
}

fn request(last: &mut Option<Instant>, now: Instant) -> bool {
    if last.is_some_and(|at| now.duration_since(at) < Duration::from_millis(40)) {
        return false;
    }
    *last = Some(now);
    true
}

fn optimize() -> bool {
    // SAFETY: 只借用系统分配器使用的默认堆句柄。获取失败时不得将空句柄
    // 传给 HeapOptimizeResources，否则会扩大到同进程的其他原生堆。
    let heap = unsafe { GetProcessHeap() };
    if heap.is_null() {
        return false;
    }
    let info = HEAP_OPTIMIZE_RESOURCES_INFORMATION {
        Version: HEAP_OPTIMIZE_RESOURCES_CURRENT_VERSION,
        Flags: 0,
    };
    // SAFETY: 结构体和长度使用同一 SDK 类型，调用返回前保持存活。
    unsafe {
        HeapSetInformation(
            heap,
            HeapOptimizeResources,
            std::ptr::from_ref(&info).cast(),
            size_of_val(&info),
        ) != 0
    }
}

fn purge() {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    static TRACE: LazyLock<bool> =
        LazyLock::new(|| std::env::var_os("VERVE_TRACE_RECLAIM").is_some());
    let Ok(mut last) = LAST.try_lock() else {
        return;
    };
    let start = Instant::now();
    if !request(&mut last, start) {
        return;
    }
    let ok = optimize();
    drop(last);
    if *TRACE {
        let line = format!(
            "[heap-purge] pid={} idle=false elapsed_us={} ok={ok}\n",
            std::process::id(),
            start.elapsed().as_micros()
        );
        let _ = std::io::stderr().write_all(line.as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bursts_do_not_delay_next_explicit_purge() {
        let mut last = None;
        let now = Instant::now();
        assert!(request(&mut last, now));
        assert!(!request(&mut last, now + Duration::from_millis(39)));
        assert!(request(&mut last, now + Duration::from_millis(40)));
    }

    #[test]
    fn default_heap_accepts_optimization_and_keeps_live_bytes() {
        let live = vec![42u8; 65536];
        assert!(optimize());
        assert!(live.iter().all(|b| *b == 42));
    }
}

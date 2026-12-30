//! 计时程序完全不挂分配计数器。内存版记录 Rust 请求的净存活字节峰值，
//! 不含分配器碎片、线程栈、单独映射的 JIT 可执行页等。
use serde_json::Value;

#[cfg(not(feature = "memory"))]
pub struct Baseline;

#[cfg(not(feature = "memory"))]
pub fn start() -> Baseline {
    Baseline
}

#[cfg(not(feature = "memory"))]
impl Baseline {
    pub fn finish(self) -> Value {
        Value::Null
    }
}

#[cfg(feature = "memory")]
pub use measured::start;

#[cfg(feature = "memory")]
mod measured {
    use super::Value;
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    #[global_allocator]
    static ALLOCATOR: Counting = Counting;
    static LIVE: AtomicUsize = AtomicUsize::new(0);
    static PEAK: AtomicUsize = AtomicUsize::new(0);

    struct Counting;
    pub struct Baseline(usize);

    fn add(bytes: usize) {
        let current = LIVE.fetch_add(bytes, Relaxed) + bytes;
        PEAK.fetch_max(current, Relaxed);
    }

    // SAFETY: 原样转交给 System。计数使用无分配原子操作，不解引用调用者的指针。
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            // SAFETY: layout 由 GlobalAlloc 调用者保证有效。
            let ptr = unsafe { System.alloc(layout) };
            if !ptr.is_null() {
                add(layout.size());
            }
            ptr
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            LIVE.fetch_sub(layout.size(), Relaxed);
            // SAFETY: 指针与布局来自同一 System 分配。
            unsafe { System.dealloc(ptr, layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            // SAFETY: 调用者保证原分配与新尺寸有效，失败时原块仍然存活。
            let next = unsafe { System.realloc(ptr, layout, size) };
            if !next.is_null() {
                if size > layout.size() {
                    add(size - layout.size());
                } else {
                    LIVE.fetch_sub(layout.size() - size, Relaxed);
                }
            }
            next
        }
    }

    pub fn start() -> Baseline {
        let base = LIVE.load(Relaxed);
        PEAK.store(base, Relaxed);
        Baseline(base)
    }

    impl Baseline {
        pub fn finish(self) -> Value {
            let live = LIVE.load(Relaxed) as i64 - self.0 as i64;
            let peak = PEAK.load(Relaxed).saturating_sub(self.0);
            serde_json::json!({"peak":peak, "live":live, "base":self.0})
        }
    }
}

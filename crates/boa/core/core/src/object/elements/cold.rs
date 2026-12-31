//! 只在隔离线程的原生等待内冷藏普通数组中整页相同的标量。

use core::{ffi::c_void, ptr};
use std::{sync::mpsc::Receiver, time::Instant};

use boa_heap::{Heap, RawValue, ValueTag};

use super::{ELEMENTS_CELL_KIND, ELEMENTS_DATA_OFFSET, Elements, elements_slice};

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn DiscardVirtualMemory(address: *mut c_void, size: usize) -> u32;
}

const MIN_BYTES: usize = 256 * 1024;
const MAX_SCAN: usize = 32 * 1024 * 1024;
// 每页都填不同常数时也限制系统调用次数，避免唤醒排在数千次归还之后。
const MAX_RUNS: usize = 256;
const WORD: usize = size_of::<RawValue>();

struct Run {
    start: *mut RawValue,
    words: usize,
    value: RawValue,
}

struct Guard(Vec<Run>);

impl Drop for Guard {
    fn drop(&mut self) {
        for run in &self.0 {
            for i in 0..run.words {
                // SAFETY: 只写回原先的标量位模式，不读已丢弃的旧值，不执行析构。
                // 每段都位于原有独占的完整元素内，直到守卫析构结束前不能执行 GC。
                unsafe { run.start.add(i).write(run.value) };
            }
        }
    }
}

fn scalar(value: RawValue) -> bool {
    matches!(
        value.tag(),
        ValueTag::Int32
            | ValueTag::Float64
            | ValueTag::Bool
            | ValueTag::Null
            | ValueTag::Undefined
            | ValueTag::Hole
    )
}

fn candidates(heap: &Heap, page: usize) -> Vec<Run> {
    let mut runs: Vec<Run> = Vec::new();
    if !page.is_power_of_two() || !(4096..=65536).contains(&page) {
        return runs;
    }
    let began = Instant::now();
    let mut left = MAX_SCAN;
    heap.visit_large_cells(MIN_BYTES, |cell, kind| {
        if !ptr::eq(kind, &ELEMENTS_CELL_KIND) || !Elements::from_cell(cell).flags().is_empty() {
            return true;
        }
        // SAFETY: 已核对分配种类。只读当前已初始化的元素，此阶段不运行 GC 或归还物理页。
        let slots = unsafe { elements_slice(cell) };
        let offset = slots.as_ptr().align_offset(page);
        let Some(aligned) = slots.get(offset..) else {
            return true;
        };
        let per_page = page / WORD;
        let first_run = runs.len();
        for (i, chunk) in aligned.chunks_exact(per_page).enumerate() {
            if left < page || began.elapsed().as_millis() >= 8 {
                return false;
            }
            left -= page;
            let value = chunk[0].raw();
            if !scalar(value)
                || chunk[per_page / 2].raw() != value
                || chunk[per_page - 1].raw() != value
                || chunk.iter().any(|v| v.raw() != value)
            {
                continue;
            }
            // SAFETY: 索引来自本次分配内的 chunks_exact。使用原 cell 的指针来源，
            // 不将共享引用强转为可变引用。TracedValue 是透明的 Cell<RawValue>。
            #[allow(clippy::cast_ptr_alignment)]
            let start = unsafe {
                cell.as_ptr()
                    .add(ELEMENTS_DATA_OFFSET + offset * WORD + i * page)
                    .cast::<RawValue>()
            };
            // 不能跨两个独立分配合并，即便地址恰好相邻。
            if runs.len() > first_run
                && let Some(last) = runs.last_mut()
                && last.value == value
                && last.start.wrapping_add(last.words) == start
            {
                last.words += per_page;
                continue;
            }
            if runs.len() >= MAX_RUNS || runs.try_reserve(1).is_err() {
                return false;
            }
            runs.push(Run {
                start,
                words: per_page,
                value,
            });
        }
        true
    });
    runs
}

/// Waits for exactly one native message, temporarily discarding uniform scalar pages
/// of large dense arrays using `discard`. All contents are restored before returning, even on
/// disconnect.
///
/// # Safety
/// The calling thread must have stopped all JS, JIT and GC work and hold exclusive
/// access to dense backing stores with no outstanding raw slot borrows. No code may
/// inspect these stores, trigger GC, or re-enter the VM until the call returns.
/// `page_size` must be the native system page size.
pub unsafe fn recv_with_cold_elements_using<R>(
    heap: &Heap,
    jobs: &Receiver<R>,
    page_size: usize,
    discard: unsafe fn(*mut c_void, usize) -> bool,
) -> Option<R> {
    // 先完成扫描与分配，所有读取槽位的临时引用已经失效。守卫不对外暴露。
    let mut guard = Guard(candidates(heap, page_size));
    for run in &mut guard.0 {
        // SAFETY: 按系统页对齐，区间不含头部、共享存储或指针。归还页仍保留
        // 提交额度与原地址，期间仅执行原生接收，返回消息前无分配地还原。
        if !unsafe { discard(run.start.cast(), run.words * WORD) } {
            run.words = 0;
        }
    }
    jobs.recv().ok()
}

/// Waits for exactly one native message, temporarily discarding uniform scalar pages
/// of large dense arrays. All contents are restored before returning, even on disconnect.
///
/// # Safety
/// Same invariants as [`recv_with_cold_elements_using`].
#[cfg(windows)]
pub unsafe fn recv_with_cold_elements<R>(
    heap: &Heap,
    jobs: &Receiver<R>,
    page_size: usize,
) -> Option<R> {
    unsafe fn win_discard(addr: *mut c_void, len: usize) -> bool {
        // SAFETY: Caller guarantees exclusive page-aligned writable memory.
        unsafe { DiscardVirtualMemory(addr, len) == 0 }
    }
    // SAFETY: Forwards caller's safety invariants directly.
    unsafe { recv_with_cold_elements_using(heap, jobs, page_size, win_discard) }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::heap::TracedValue;
    use std::sync::mpsc;

    const SLOTS: u32 = 65536;

    fn page_size() -> usize {
        unsafe extern "system" {
            fn GetSystemInfo(info: *mut c_void);
        }
        let mut info = [0u64; 8];
        // SAFETY: SYSTEM_INFO 在 Windows 最多为 48 字节，dwPageSize 位于偏移 4。
        unsafe { GetSystemInfo(info.as_mut_ptr().cast()) };
        usize::try_from(info[0] >> 32).expect("DWORD")
    }

    #[test]
    fn cold_elements_restore_exact_scalars_on_message_and_disconnect() {
        let mut heap = Heap::new();
        let array = Elements::alloc_in(SLOTS, &mut heap);
        for index in 0..SLOTS {
            array.set_raw(index, TracedValue::from_f64(-0.0));
        }
        let page = page_size();
        let runs = candidates(&heap, page);
        assert!(!runs.is_empty());
        assert!(runs.iter().all(|r| r.start.addr().is_multiple_of(page)));
        let (sender, receiver) = mpsc::channel();
        sender.send(7).expect("receiver live");
        drop(sender);
        for expected in [Some(7), None] {
            // SAFETY: 独占测试堆，纯原生等待期间无 JS、GC 或活的元素切片。
            assert_eq!(
                unsafe { recv_with_cold_elements(&heap, &receiver, page) },
                expected
            );
            assert!((0..SLOTS).all(|i| array.get_raw(i) == RawValue::from_f64(-0.0)));
            heap.collect_full(&[array.cell_ptr()]);
            assert!(heap.verify(&[array.cell_ptr()]).is_ok());
        }
    }

    #[test]
    fn cold_elements_skip_shared_and_mixed_reference_pages() {
        let mut heap = Heap::new();
        let array = Elements::alloc_in(SLOTS, &mut heap);
        let page = page_size();
        assert!(!candidates(&heap, page).is_empty());
        array.set_cow(true);
        assert!(candidates(&heap, page).is_empty());
        array.set_cow(false);
        // 每一页至少有一个 GC 引用，即使整页剩余元素都是相同的 HOLE 也不能归还。
        for index in (11..SLOTS).step_by(page / WORD) {
            array.set_raw(index, TracedValue::from_cell_ptr(array.cell_ptr()));
        }
        assert!(candidates(&heap, page).is_empty());
        assert!(!scalar(array.to_raw_value()));
        heap.collect_full(&[array.cell_ptr()]);
        assert_eq!(array.get_raw(11), array.to_raw_value());
    }
}

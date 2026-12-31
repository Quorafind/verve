//! 冷藏只覆盖一次无截止时间的原生等待。保持 JS 堆、原地址和提交额度，
//! 唤醒时不再向可能已满的总 Job 或受限内存池申请一份同样大的缓冲区。

use std::sync::mpsc::Receiver;
use verve::Runtime;

/// 在已经通过文档保活检查的隔离线程上等待。这里不能运行回调、JS 或 GC。
/// 无论收到任务、关闭还是断开，先还原所有字节，再把控制权交回事件循环。
///
/// # Safety
/// 只能在 JS、JIT 和 GC 均已退出的隔离线程安全点调用，不能持有元素裸指针借用。
pub unsafe fn park<R>(runtime: &mut Runtime, jobs: &Receiver<R>) -> Option<R> {
    match jobs.try_recv() {
        Ok(job) => return Some(job),
        Err(std::sync::mpsc::TryRecvError::Disconnected) => return None,
        Err(std::sync::mpsc::TryRecvError::Empty) => {}
    }
    #[cfg(any(windows, unix))]
    {
        let heap = runtime.context().heap();
        let _cold = native::compress(heap);
        // SAFETY: 独占 Runtime，只等原生通道。普通数组与 ArrayBuffer 存储不重叠。
        unsafe {
            verve::boa_engine::object::elements::recv_with_cold_elements_using(
                heap,
                jobs,
                native::page_size(),
                native::discard_pages,
            )
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = runtime;
        jobs.recv().ok()
    }
}

/// 仅回收 GC 已证明空闲的完整物理页。保留 Immix 块和已有的分配元数据。
pub(crate) fn trim_unused(runtime: &mut Runtime) {
    #[cfg(any(windows, unix))]
    native::trim_unused(runtime);
    #[cfg(not(any(windows, unix)))]
    let _ = runtime;
}

#[cfg(any(windows, unix))]
mod native {
    use super::Runtime;
    use core::ffi::c_void;
    use lz4_flex::block::{
        CompressTable, compress_into_with_table, decompress_into, get_maximum_output_size,
    };
    use std::{cell::RefMut, ptr, time::Instant};
    use verve::boa_engine::object::cell::{ARRAY_BUFFER_OBJECT_CELL_KIND, cell_array_buffer_ref};

    const CHUNK: usize = 256 * 1024;
    const MIN_BUFFER: usize = 1024 * 1024;
    // 给恰好在处理大数组时到达的交互留出响应时间。
    const MAX_SCAN: usize = 64 * 1024 * 1024;

    struct Buffer<'a> {
        bytes: RefMut<'a, [u8]>,
        // 原块起点、块长、其前缀中存放的压缩长度。
        blocks: Vec<(usize, usize, usize)>,
    }

    pub(super) struct Cold<'a> {
        buffers: Vec<Buffer<'a>>,
        scratch: Vec<u8>,
    }

    impl Drop for Cold<'_> {
        fn drop(&mut self) {
            // 编码前已备好还原空间。压缩前缀始终在独占借用内，不能被 JS 或 GC 改写。
            for buffer in &mut self.buffers {
                for &(start, len, stored) in &buffer.blocks {
                    let block = &mut buffer.bytes[start..start + len];
                    // 复制较短的前缀，解压直接写原位，避免多复制整个还原块。
                    let encoded = &mut self.scratch[..stored];
                    encoded.copy_from_slice(&block[..stored]);
                    let written = decompress_into(encoded, block).expect("private LZ4 block");
                    assert_eq!(written, len);
                }
            }
        }
    }

    pub(super) fn page_size() -> usize {
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};
            static PAGE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
            *PAGE.get_or_init(|| {
                let mut info = SYSTEM_INFO::default();
                // SAFETY: 传入完整的可写 SDK 结构。
                unsafe { GetSystemInfo(&mut info) };
                info.dwPageSize as usize
            })
        }
        #[cfg(unix)]
        {
            verve_sandbox::memory::page_size()
        }
    }

    /// 归还独占、页对齐区域的物理页（Windows `DiscardVirtualMemory`，macOS `MADV_FREE`，Linux `MADV_DONTNEED`）。
    ///
    /// # Safety
    /// 调用方保证 `[addr, addr + len)` 归本线程独占、页对齐且之后重新初始化再读。
    pub(super) unsafe fn discard_pages(addr: *mut c_void, len: usize) -> bool {
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::Memory::DiscardVirtualMemory;
            // SAFETY: 调用方保证独占且页对齐。
            unsafe { DiscardVirtualMemory(addr, len) == 0 }
        }
        #[cfg(unix)]
        {
            // SAFETY: 调用方保证独占且页对齐。
            unsafe { verve_sandbox::memory::discard_pages(addr, len) }
        }
    }

    pub(super) fn trim_unused(runtime: &mut Runtime) {
        let mut budget = 256;
        runtime
            .context()
            .heap_mut()
            .for_each_unused_page(page_size(), |bytes| {
                if budget > 0 {
                    // SAFETY: 堆只交出独占的、按系统页对齐的未使用区域，后续分配会重新初始化。
                    let _ = unsafe { discard_pages(bytes.as_mut_ptr().cast(), bytes.len()) };
                    budget -= 1;
                }
            });
    }

    // 首块难压缩时采样后半块，图像、已压缩文件等不必每次扫描完整缓冲。
    fn worth_trying(bytes: &[u8], scratch: &mut [u8], table: &mut CompressTable) -> bool {
        const SAMPLE: usize = 2048;
        bytes.len() < 4 * SAMPLE
            || [0, bytes.len() / 2].into_iter().any(|i| {
                let sample = &bytes[i..i + SAMPLE];
                sample[0] == sample[SAMPLE / 2] && sample[0] == sample[SAMPLE - 1]
                    || compress_into_with_table(sample, scratch, table)
                        .is_ok_and(|n| n * 4 <= SAMPLE * 3)
            })
    }

    fn compress_buffer(
        buffer: &mut Buffer<'_>,
        start: usize,
        page: usize,
        remaining: &mut usize,
        began: Instant,
        scratch: &mut [u8],
        table: &mut CompressTable,
    ) {
        let mut last_compressed = false;
        for offset in (start..buffer.bytes.len()).step_by(CHUNK) {
            let len = (buffer.bytes.len() - offset).min(CHUNK) / page * page;
            if len < 2 * page {
                break;
            }
            if len > *remaining || began.elapsed().as_millis() >= 40 {
                *remaining = 0;
                break;
            }
            *remaining -= len;
            let block = &mut buffer.bytes[offset..offset + len];
            if !last_compressed && !worth_trying(block, scratch, table) {
                continue;
            }
            last_compressed = false;
            let Ok(stored) = compress_into_with_table(block, scratch, table) else {
                continue;
            };
            let keep = stored.next_multiple_of(page);
            if keep > len / 2 || buffer.blocks.try_reserve(1).is_err() {
                continue;
            }
            let tail = &mut block[keep..];
            // SAFETY: 仅归还独占数组内部的完整页，首尾与分配器元数据均不动。
            // 失败时系统保留原内容。成功时后续只读前缀，恢复会覆盖全部尾页。
            if unsafe { discard_pages(tail.as_mut_ptr().cast(), tail.len()) } {
                last_compressed = true;
                block[..stored].copy_from_slice(&scratch[..stored]);
                buffer.blocks.push((offset, len, stored));
            }
        }
    }

    pub(super) fn compress(heap: &verve::boa_heap::Heap) -> Option<Cold<'_>> {
        if verve::boa_heap::thread_external_bytes() < MIN_BUFFER {
            return None;
        }
        let page = page_size();
        if !page.is_power_of_two() || page > CHUNK {
            return None;
        }
        let mut cold = Cold {
            buffers: Vec::new(),
            scratch: Vec::new(),
        };
        let mut table = None;
        let mut remaining = MAX_SCAN;
        let began = Instant::now();
        heap.for_each_live_cell(|cell, kind| {
            if remaining == 0 || !ptr::eq(kind, &ARRAY_BUFFER_OBJECT_CELL_KIND) {
                return;
            }
            // 只碰固定、未分离且由引擎独占的存储。SharedArrayBuffer 属于另一种 cell。
            let object = cell_array_buffer_ref(cell);
            if object.ab_flags.get() != 0
                || object.byte_length.get() < MIN_BUFFER
                || !object.detach_key.is_undefined()
            {
                return;
            }
            let Ok(backing) = object.backing.try_borrow_mut() else {
                return;
            };
            let Ok(bytes) = RefMut::filter_map(backing, |b| b.bytes_mut()) else {
                return;
            };
            let start = bytes.as_ptr().align_offset(page);
            if start >= bytes.len() || cold.buffers.try_reserve(1).is_err() {
                return;
            }
            if cold.scratch.is_empty() {
                let size = get_maximum_output_size(CHUNK);
                if cold.scratch.try_reserve_exact(size).is_err() {
                    return;
                }
                cold.scratch.resize(size, 0);
            }
            let table = table.get_or_insert_with(CompressTable::large);
            cold.buffers.push(Buffer {
                bytes,
                blocks: Vec::new(),
            });
            let Some(buffer) = cold.buffers.last_mut() else {
                return;
            };
            compress_buffer(
                buffer,
                start,
                page,
                &mut remaining,
                began,
                &mut cold.scratch,
                table,
            );
            if buffer.blocks.is_empty() {
                cold.buffers.pop();
            }
        });
        (!cold.buffers.is_empty()).then_some(cold)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::mpsc;

        #[test]
        fn restores_in_place_before_delivery_and_disconnect() {
            let mut runtime = Runtime::new_web();
            runtime
                .eval(
                    r#"
                globalThis.draft = new Uint8Array(2 * 1024 * 1024 + 17);
                draft.fill(73);
                globalThis.view = new DataView(draft.buffer, 262140, 10);
                view.setUint32(3, 0x10203040);
                draft[0] = 1;
                draft[draft.length - 1] = 2;
            "#,
                )
                .unwrap();
            let external = verve::boa_heap::thread_external_bytes();
            let original = {
                let cold = compress(runtime.context().heap()).expect("compressible private array");
                assert_eq!(cold.buffers.len(), 1);
                assert!(!cold.buffers[0].blocks.is_empty());
                assert_eq!(verve::boa_heap::thread_external_bytes(), external);
                cold.buffers[0].bytes.as_ptr()
            };
            let (tx, rx) = mpsc::channel();
            tx.send(7).unwrap();
            drop(tx);
            for job in [Some(7), None] {
                // SAFETY: 当前测试独占运行时，无在途 JS 或原始借用。
                assert_eq!(unsafe { super::super::park(&mut runtime, &rx) }, job);
                assert_eq!(
                    runtime
                        .eval(
                            r#"
                    draft[0] === 1 && draft[draft.length-1] === 2 &&
                    view.buffer === draft.buffer && view.getUint32(3) === 0x10203040 &&
                    draft[1048576] === 73
                "#
                        )
                        .unwrap()
                        .as_boolean(),
                    Some(true)
                );
                let cold = compress(runtime.context().heap()).unwrap();
                assert_eq!(cold.buffers[0].bytes.as_ptr(), original);
            }
        }

        #[test]
        fn skips_small_and_resizable_buffers() {
            let mut runtime = Runtime::new_web();
            runtime
                .eval(
                    r#"
                globalThis.small = new Uint8Array(1024);
                globalThis.variable = new ArrayBuffer(2097152, { maxByteLength: 4194304 });
            "#,
                )
                .unwrap();
            assert!(compress(runtime.context().heap()).is_none());
            runtime.eval("variable.resize(1024)").unwrap();
        }

        #[test]
        fn avoids_full_trial_on_noise_but_detects_repeated_bytes() {
            let mut bytes = vec![0_u8; CHUNK];
            let mut seed = 7_u64;
            for byte in &mut bytes {
                seed = seed * 16807 % 2147483647;
                *byte = seed as u8;
            }
            let mut work = vec![0; get_maximum_output_size(CHUNK)];
            let mut table = CompressTable::large();
            assert!(!worth_trying(&bytes, &mut work, &mut table));
            bytes[CHUNK / 2..].fill(19);
            assert!(worth_trying(&bytes, &mut work, &mut table));
        }

        #[test]
        fn trim_unused_runs_cleanly_on_live_heap() {
            let mut runtime = Runtime::new_web();
            runtime
                .eval("let arr = Array.from({length: 50000}, (_, i) => ({ i })); arr = null;")
                .unwrap();
            runtime.context().heap_mut().collect_full(&[]);
            trim_unused(&mut runtime);
        }
    }
}

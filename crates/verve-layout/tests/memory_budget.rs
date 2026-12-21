//! Allocation-counted steady-state memory and full-relayout peak regression suite for
//! `verve-layout`.
//!
//! Runs in its own integration-test binary with a tracking global allocator so live and peak
//! heap bytes reflect exact layout/display-list allocations without cross-test interference.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use verve::Runtime;
use verve_dom::Options;
use verve_layout::{HeadlessMeasurer, LayoutEngine};

struct CountingAlloc;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);

fn record_alloc(size: usize) {
    ALLOCS.fetch_add(1, Ordering::Relaxed);
    let now = LIVE.fetch_add(size, Ordering::Relaxed) + size;
    let mut prev = PEAK.load(Ordering::Relaxed);
    while now > prev {
        match PEAK.compare_exchange_weak(prev, now, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => prev = actual,
        }
    }
}

fn record_dealloc(size: usize) {
    LIVE.fetch_sub(size, Ordering::Relaxed);
}

// SAFETY: Delegates directly to `std::alloc::System` while maintaining exact atomic counters.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: Forwarded to `System::alloc`.
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            record_alloc(layout.size());
        }
        ptr
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: Forwarded to `System::alloc_zeroed`.
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            record_alloc(layout.size());
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        record_dealloc(layout.size());
        // SAFETY: Forwarded to `System::dealloc`.
        unsafe { System.dealloc(ptr, layout) };
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: Forwarded to `System::realloc`.
        let next = unsafe { System.realloc(ptr, layout, new_size) };
        if !next.is_null() {
            ALLOCS.fetch_add(1, Ordering::Relaxed);
            if new_size >= layout.size() {
                let delta = new_size - layout.size();
                let now = LIVE.fetch_add(delta, Ordering::Relaxed) + delta;
                let mut prev = PEAK.load(Ordering::Relaxed);
                while now > prev {
                    match PEAK.compare_exchange_weak(
                        prev,
                        now,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => break,
                        Err(actual) => prev = actual,
                    }
                }
            } else {
                LIVE.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        next
    }
}

#[global_allocator]
static ALLOCATOR: CountingAlloc = CountingAlloc;

fn reset_peak() -> (usize, usize) {
    let live = LIVE.load(Ordering::SeqCst);
    PEAK.store(live, Ordering::SeqCst);
    let allocs = ALLOCS.load(Ordering::SeqCst);
    (live, allocs)
}

fn finish_measure(base_live: usize, base_allocs: usize) -> (isize, usize, usize) {
    let live = LIVE.load(Ordering::SeqCst);
    let peak = PEAK.load(Ordering::SeqCst);
    let allocs = ALLOCS.load(Ordering::SeqCst);
    (
        live as isize - base_live as isize,
        peak.saturating_sub(base_live),
        allocs.saturating_sub(base_allocs),
    )
}

fn build_large_feed_html(rows: usize) -> String {
    let mut html = String::with_capacity(rows * 260 + 1024);
    html.push_str(
        "<style>\
         body { margin: 0; font-family: sans-serif; font-size: 14px; }\
         .feed { display: flex; flex-direction: column; gap: 6px; padding: 12px; }\
         .card { display: flex; flex-direction: column; gap: 4px; padding: 8px 12px; background: #fff; }\
         .hdr { display: flex; justify-content: space-between; align-items: center; }\
         .title { font-weight: 600; color: #111; }\
         .meta { color: #666; font-size: 12px; }\
         .desc { color: #333; line-height: 1.4; }\
         .tags { display: flex; gap: 6px; }\
         .tag { padding: 2px 6px; background: #eef; color: #224; }\
         </style><div class='feed'>",
    );
    for i in 0..rows {
        use std::fmt::Write;
        let _ = write!(
            html,
            "<div class='card'>\
             <div class='hdr'><span class='title'>Item #{i}</span><span class='meta'>2m ago</span></div>\
             <div class='desc'>Layout memory benchmark row {i} with realistic text content.</div>\
             <div class='tags'><span class='tag'>rust</span><span class='tag'>layout</span></div>\
             </div>"
        );
    }
    html.push_str("</div>");
    html
}

#[test]
#[allow(clippy::too_many_lines)]
fn large_document_steady_and_relayout_peak_memory_profile() {
    const STACK: usize = 64 << 20;
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(|| {
            verve::set_thread_stack(STACK);
            let mut runtime = Runtime::new();
            let document = verve_dom::install(
                &mut runtime,
                Options {
                    viewport: (1024., 768.),
                    ..Options::default()
                },
            )
            .expect("install");
            let html = build_large_feed_html(1500);
            let json = serde_json::to_string(&html).expect("json");
            runtime
                .eval(&format!("document.body.innerHTML = {json};"))
                .expect("eval");
            let first = document.update();
            document.set_viewport(&mut runtime, 960., 768.);
            let resized = document.update();
            document.set_scroll_offsets(&mut runtime, [(resized.snapshot.dom.html, [0., 240.])]);
            let scrolled = document.update();

            let mut engine = LayoutEngine::new(Arc::new(HeadlessMeasurer));

            // 1. Cold full layout + display list build (split into geometry vs display-list).
            let (b0, a0) = reset_peak();
            assert!(engine.update_geometry(&first.snapshot, &first.changes).changed);
            let (geom_steady, geom_peak, geom_allocs) = finish_measure(b0, a0);
            let (bp, ap) = reset_peak();
            let _ = engine.ensure_display_list();
            let (dl_steady, dl_peak, dl_allocs) = finish_measure(bp, ap);
            let cold_steady = LIVE.load(Ordering::SeqCst) as isize - b0 as isize;
            let cold_peak = geom_peak.max((bp - b0) + dl_peak);
            let cold_allocs = geom_allocs + dl_allocs;
            let mem = engine.memory();
            let boxes = mem
                .iter()
                .find_map(|&(k, v)| (k == "boxes").then_some(v))
                .unwrap_or(0);
            let items = mem
                .iter()
                .find_map(|&(k, v)| (k == "items").then_some(v))
                .unwrap_or(0);
            let shaped_runs = mem
                .iter()
                .find_map(|&(k, v)| (k == "shaped_runs").then_some(v))
                .unwrap_or(0);
            let shaped_run_bytes = mem
                .iter()
                .find_map(|&(k, v)| (k == "shaped_run_bytes").then_some(v))
                .unwrap_or(0);
            let holders = mem
                .iter()
                .find_map(|&(k, v)| (k == "holders").then_some(v))
                .unwrap_or(0);
            let chunks = mem
                .iter()
                .find_map(|&(k, v)| (k == "chunks").then_some(v))
                .unwrap_or(0);

            // 2. Full relayout triggered by viewport width change.
            let (b1, a1) = reset_peak();
            assert!(engine.update(&resized.snapshot, &resized.changes));
            let (relayout_delta, relayout_peak_over_steady, relayout_allocs) =
                finish_measure(b1, a1);
            let total_relayout_peak =
                (b1 as isize - b0 as isize) + relayout_peak_over_steady as isize;
            let post_relayout_steady = LIVE.load(Ordering::SeqCst) as isize - b0 as isize;

            // 3. Frame scroll update.
            let (b2, a2) = reset_peak();
            assert!(engine.update(&scrolled.snapshot, &scrolled.changes));
            let (scroll_delta, scroll_peak, scroll_allocs) = finish_measure(b2, a2);

            eprintln!(
                "LAYOUT_MEM_PROFILE boxes={boxes} holders={holders} items={items} chunks={chunks} \
                 shaped_runs={shaped_runs}({shaped_run_bytes}B) \
                 size_of(PaintItem)={} size_of(BoxItem)={}",
                std::mem::size_of::<verve_layout::PaintItem>(),
                std::mem::size_of::<verve_layout::BoxItem>(),
            );
            eprintln!(
                "  cold:     steady={cold_steady}B ({:.2} MiB) [geom={:.2} MiB peak={:.2} MiB allocs={geom_allocs}, \
                 dl=+{:.2} MiB dl_peak=+{:.2} MiB dl_allocs={dl_allocs}] peak={cold_peak}B ({:.2} MiB) allocs={cold_allocs}",
                cold_steady as f64 / (1024. * 1024.),
                geom_steady as f64 / (1024. * 1024.),
                geom_peak as f64 / (1024. * 1024.),
                dl_steady as f64 / (1024. * 1024.),
                dl_peak as f64 / (1024. * 1024.),
                cold_peak as f64 / (1024. * 1024.),
            );
            eprintln!(
                "  relayout: steady={post_relayout_steady}B ({:.2} MiB) delta={relayout_delta}B \
                 peak_above_steady={relayout_peak_over_steady}B ({:.2} MiB) total_peak={total_relayout_peak}B ({:.2} MiB) allocs={relayout_allocs}",
                post_relayout_steady as f64 / (1024. * 1024.),
                relayout_peak_over_steady as f64 / (1024. * 1024.),
                total_relayout_peak as f64 / (1024. * 1024.),
            );
            eprintln!(
                "  scroll:   delta={scroll_delta}B peak={scroll_peak}B allocs={scroll_allocs}"
            );

            assert!(boxes >= 7000, "expected >= 7000 boxes, got {boxes}");
            assert!(items >= 7000, "expected >= 7000 items, got {items}");

            // Hard regression guardrails (measured on 12,003 boxes / 24,006 items:
            // cold_steady ~11.0 MiB, cold_peak ~11.7 MiB, relayout_peak_above_steady ~0.74 MiB,
            // total_relayout_peak ~11.7 MiB, scroll_peak < 1 KiB).
            const MIB: usize = 1024 * 1024;
            assert!(
                std::mem::size_of::<verve_layout::BoxItem>() <= 64,
                "BoxItem grew beyond 64B: {}",
                std::mem::size_of::<verve_layout::BoxItem>()
            );
            assert!(
                std::mem::size_of::<verve_layout::PaintItem>() <= 72,
                "PaintItem grew beyond 72B: {}",
                std::mem::size_of::<verve_layout::PaintItem>()
            );
            assert!(
                cold_steady <= (13 * MIB) as isize,
                "cold steady memory regressed: {cold_steady}B (> 13 MiB)"
            );
            assert!(
                cold_peak <= 14 * MIB + MIB / 2,
                "cold peak memory regressed: {cold_peak}B (> 14.5 MiB)"
            );
            assert!(
                relayout_peak_over_steady <= 3 * MIB,
                "full relayout peak above steady regressed: {relayout_peak_over_steady}B (> 3 MiB)"
            );
            assert!(
                total_relayout_peak <= (14 * MIB + MIB / 2) as isize,
                "full relayout total peak regressed: {total_relayout_peak}B (> 14.5 MiB)"
            );
            assert!(
                scroll_peak <= 16 * 1024,
                "frame scroll peak regressed: {scroll_peak}B (> 16 KiB)"
            );
            drop(engine);
        })
        .expect("spawn")
        .join()
        .expect("join");
}

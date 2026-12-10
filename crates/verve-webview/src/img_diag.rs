//! Per-frame GPUI paint/upload/bake diagnostics gated on `VERVE_IMAGE_TRACE`.

use std::cell::RefCell;

#[derive(Default)]
pub(crate) struct FrameDiag {
    pub frame_seq: u64,
    pub prepaint_ms: f64,
    pub plan_ms: f64,
    pub hitboxes: usize,
    pub commands: usize,
    pub drop_img_ms: f64,
    pub drop_img_n: usize,
    pub img_draw_n: usize,
    pub img_new_n: usize,
    pub img_new_ms: f64,
    pub gpui_paint_img_ms: f64,
    pub rc_gpu_n: usize,
    pub rc_cpu_n: usize,
    pub rc_cpu_ms: f64,
    pub rc_sample: Option<String>,
    pub bake_hit_n: usize,
    pub bake_miss_n: usize,
    pub bake_miss_ms: f64,
    pub end_frame_ms: f64,
    pub evict_mask_n: usize,
    pub evict_page_n: usize,
}

thread_local! {
    static DIAG: RefCell<FrameDiag> = RefCell::new(FrameDiag::default());
}

#[inline]
pub(crate) fn enabled() -> bool {
    verve_dom::img_trace::enabled()
}

pub(crate) fn with_mut(f: impl FnOnce(&mut FrameDiag)) {
    if !enabled() {
        return;
    }
    DIAG.with(|d| f(&mut d.borrow_mut()));
}

pub(crate) fn reset_prepaint(prepaint_ms: f64, plan_ms: f64, hitboxes: usize, commands: usize) {
    with_mut(|d| {
        let next = d.frame_seq + 1;
        *d = FrameDiag {
            frame_seq: next,
            prepaint_ms,
            plan_ms,
            hitboxes,
            commands,
            ..FrameDiag::default()
        };
    });
}

pub(crate) fn flush_frame(paint_ms: f64) {
    if !enabled() {
        return;
    }
    DIAG.with(|cell| {
        let d = cell.borrow();
        let total = d.prepaint_ms + paint_ms;
        let interesting = total >= 6.0
            || d.img_new_n > 0
            || d.bake_miss_n > 0
            || d.evict_mask_n > 0
            || d.evict_page_n > 0
            || d.rc_cpu_n > 0
            || d.frame_seq.is_multiple_of(60);
        if !interesting {
            return;
        }
        let sample = d.rc_sample.as_deref().unwrap_or("-");
        verve_dom::img_trace::log(
            "FRAME",
            format_args!(
                "seq={} total={total:.1}ms pre={:.1}ms(plan={:.1}ms hb={} cmd={}) paint={paint_ms:.1}ms drop={:.1}ms({}) img_draw={} img_new={}({:.1}ms) gpui_img={:.1}ms rc_gpu={} rc_cpu={}({:.1}ms) bake_hit={} bake_miss={}({:.1}ms) end={:.1}ms evict_m={} evict_p={} rc_why={sample}",
                d.frame_seq,
                d.prepaint_ms,
                d.plan_ms,
                d.hitboxes,
                d.commands,
                d.drop_img_ms,
                d.drop_img_n,
                d.img_draw_n,
                d.img_new_n,
                d.img_new_ms,
                d.gpui_paint_img_ms,
                d.rc_gpu_n,
                d.rc_cpu_n,
                d.rc_cpu_ms,
                d.bake_hit_n,
                d.bake_miss_n,
                d.bake_miss_ms,
                d.end_frame_ms,
                d.evict_mask_n,
                d.evict_page_n,
            ),
        );
    });
}

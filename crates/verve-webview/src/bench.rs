//! Timing benchmarks of the renderer's and the shell's work on a long page (P33). They are
//! `#[ignore]`d, print what they measured and assert nothing about time: run them in release,
//!
//! ```text
//! cargo test --release -p verve-gpui --features jit --lib bench:: -- --ignored --nocapture --test-threads=1
//! ```
//!
//! Each one drives the code a frame goes through, without a window: the renderer's layout engine
//! (`LayoutEngine::update`, `apply_scroll`) and the shell's `DomState::plan`, which is what the
//! GPUI element replays. What GPUI does with the plan (the scene, the GPU) is not here; the real
//! frame time of the window comes from `VERVE_FRAME_STATS` on `tests/electron/apps/list2000`.
//! `tests/idle_cpu.rs` measures the idle page, which needs the `electron` binary.
//!
//! The page is that fixture's: 2000 rows of an icon and three spans, in a 1280 by 720 window.

use std::sync::Arc;
use std::time::{Duration, Instant};

use verve::Runtime;
use verve_dom::{Changes, Document, NodeId, Options, Pointer, ScrollRequest};
use verve_layout::{HeadlessMeasurer, LayoutEngine};

use crate::dom_view::DomState;
use crate::frame_stats::percentile;

const PAGE: &str = include_str!("../../../tests/electron/apps/list2000/index.html");
const ROWS: &str = include_str!("../../../tests/electron/apps/list2000/rows.js");
const VIEWPORT: (f32, f32) = (1280., 720.);
const FRAMES: usize = 300;

/// Runs `f` on a thread with the stack Boa recurses in.
fn on_thread<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> R {
    const STACK: usize = 64 << 20;
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(move || {
            verve::set_thread_stack(STACK);
            f()
        })
        .expect("a thread")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// The page, built the way the fixture's script builds it, with the engine that laid it out.
struct Page {
    runtime: Runtime,
    document: Document,
    engine: LayoutEngine,
    list: NodeId,
}

fn millis(duration: Duration) -> f32 {
    duration.as_secs_f32() * 1000.
}

fn style_text() -> &'static str {
    let rest = PAGE
        .split("<style>")
        .nth(1)
        .expect("the fixture has a style");
    rest.split("</style>").next().expect("the style ends")
}

impl Page {
    /// Builds the page; answers it and how long each step took, in milliseconds: the script that
    /// makes the rows, the style and snapshot, and the first layout with its display list.
    fn build() -> (Self, [f32; 3]) {
        let mut runtime = Runtime::new();
        let document = verve_dom::install(
            &mut runtime,
            Options {
                viewport: VIEWPORT,
                ..Options::default()
            },
        )
        .expect("a document");
        let began = Instant::now();
        let script = format!(
            "{ROWS}\nconst style = document.createElement('style'); style.textContent = {:?};\n\
             document.head.append(style);\n\
             const list = document.createElement('div'); list.id = 'list'; document.body.append(list);\n\
             buildRows(list, 2000);",
            style_text()
        );
        runtime.eval(&script).expect("the page's script runs");
        let scripted = began.elapsed();
        let update = document.update();
        let styled = began.elapsed();
        let mut engine = LayoutEngine::new(Arc::new(HeadlessMeasurer));
        engine.update(&update.snapshot, &update.changes);
        let laid = began.elapsed();
        let list = update
            .snapshot
            .dom
            .descendants(update.snapshot.dom.document)
            .into_iter()
            .find(|node| update.snapshot.dom.get(*node).and_then(|n| n.attr("id")) == Some("list"))
            .expect("the list");
        let steps = [
            millis(scripted),
            millis(styled - scripted),
            millis(laid - styled),
        ];
        (
            Self {
                runtime,
                document,
                engine,
                list,
            },
            steps,
        )
    }

    /// What the shell holds of the window after the page published its list.
    fn shell(&self) -> DomState {
        let mut state = DomState::default();
        state.list = Some(self.engine.display_list());
        state.viewport = VIEWPORT;
        state
    }
}

fn report(what: &str, mut times: Vec<f32>) {
    // The first iteration alone: a one-off cost of the first run shows apart from a real path.
    let first = times.first().copied().unwrap_or(0.);
    let (p50, p95) = (percentile(&mut times, 0.5), percentile(&mut times, 0.95));
    let max = times.last().copied().unwrap_or(0.);
    println!(
        "{what}: n {} p50 {p50:.3} ms p95 {p95:.3} ms max {max:.3} ms (first {first:.3} ms)",
        times.len()
    );
}

#[test]
#[ignore = "timing: run in release"]
fn first_display_list() {
    on_thread(|| {
        let (page, [scripted, styled, laid]) = Page::build();
        println!(
            "first_display_list: script {scripted:.2} ms, style and snapshot {styled:.2} ms, layout and display list {laid:.2} ms"
        );
        let began = Instant::now();
        let mut state = page.shell();
        let plan = state.plan().expect("a plan");
        println!(
            "first_display_list: shell plan {:.2} ms, {} commands",
            millis(began.elapsed()),
            plan.commands.len()
        );
        assert!(page.engine.display_list().items.len() > 2000);
    });
}

#[test]
#[ignore = "timing: run in release"]
fn list_2000_scroll() {
    on_thread(|| {
        let (mut page, _) = Page::build();
        let (mut renderer, mut shell, mut both) = (Vec::new(), Vec::new(), Vec::new());
        let mut state = page.shell();
        let mut offset = 0.;
        for _ in 0..FRAMES {
            offset += 11.;
            // The shell predicts the offset at once and plans from the list it has; the renderer
            // scrolls its own boxes and publishes a list that the shell takes when it arrives.
            let began = Instant::now();
            state.predict(page.list, [0., offset]);
            let plan = state.plan();
            let drawn = millis(began.elapsed());
            let began = Instant::now();
            page.engine.apply_scroll(&ScrollRequest::By {
                node: page.list,
                left: 0.,
                top: 11.,
            });
            state.list = Some(page.engine.display_list());
            let published = millis(began.elapsed());
            // A scroll that did nothing is not a fast one: the list is at the offset asked for.
            assert_eq!(page.engine.scroll_offset(page.list), [0., offset]);
            assert!(plan.is_some());
            shell.push(drawn);
            renderer.push(published);
            both.push(drawn + published);
        }
        report("list_2000_scroll shell plan", shell);
        report("list_2000_scroll renderer scroll", renderer);
        report("list_2000_scroll both", both);
        // And the list the scrolls made is the one a layout from nothing makes at that offset.
        page.runtime
            .eval(&format!(
                "document.getElementById('list').scrollTop = {offset};"
            ))
            .expect("the page scrolls");
        let update = page.document.update();
        let mut fresh = LayoutEngine::new(Arc::new(HeadlessMeasurer));
        fresh.update(&update.snapshot, &Changes::default());
        assert_eq!(fresh.scroll_offset(page.list), [0., offset]);
        let (kept, whole) = (page.engine.display_list(), fresh.display_list());
        assert_eq!(kept.items, whole.items);
        assert_eq!(kept.scrolls, whole.scrolls);
    });
}

/// A text edit on a page whose lines hold atomic inlines (an inline-block badge and an image
/// each): what the atoms cost an edit that does not touch them.
#[test]
#[ignore = "timing: run in release"]
fn text_edit_latency_with_atoms() {
    on_thread(|| {
        let (mut page, _) = Page::build();
        page.runtime
            .eval(
                "const lines = document.createElement('div'); lines.id = 'lines';                  lines.innerHTML = Array.from({ length: 500 }, (_, i) => `<p class=\"line\"><span class=\"t\">Line ${i}</span>                  <span style=\"display: inline-block; padding: 0 4px; border: 1px solid #888\">badge ${i}</span>                  <img style=\"width: 12px; height: 12px\" alt=\"\"> and <span style=\"display: inline-flex\">flex ${i}</span> more</p>`).join('');                  document.body.append(lines);",
            )
            .expect("the lines are added");
        let update = page.document.update();
        page.engine.update(&update.snapshot, &update.changes);
        let mut times = Vec::new();
        for n in 0..100 {
            let began = Instant::now();
            page.runtime
                .eval(&format!(
                    "document.querySelectorAll('.line .t')[{}].textContent = 'Edited {n}';",
                    (n * 17) % 500
                ))
                .expect("the edit runs");
            let update = page.document.update();
            let stats = page
                .engine
                .update_with_stats(&update.snapshot, &update.changes);
            times.push(millis(began.elapsed()));
            // The edit was laid out in place: no box was placed for it, the tables are patched.
            assert!(
                stats.edited && !stats.moved && stats.changed,
                "step {n}: {stats:?}"
            );
            assert!(stats.relayout_nodes > 0, "step {n}");
        }
        report("text_edit_latency_with_atoms renderer", times);
    });
}

/// The pointer moving from row to row of the list, which has a `:hover` background on each row: a
/// restyle of two rows, and an engine that only repaints their chunks. `moved` says no box did.
#[test]
#[ignore = "timing: run in release"]
fn hover_latency() {
    on_thread(|| {
        let (mut page, _) = Page::build();
        let (mut renderer, mut shell) = (Vec::new(), Vec::new());
        let mut state = page.shell();
        for n in 0..FRAMES {
            let row = n % 20;
            let target = {
                let dom = page.document.dom();
                dom.query(dom.document, &format!("#list .row:nth-child({})", row + 1))
                    .expect("a row")
            };
            let began = Instant::now();
            page.document
                .hover(&mut page.runtime, Some(target), &Pointer::default());
            let update = page.document.update();
            let stats = page
                .engine
                .update_with_stats(&update.snapshot, &update.changes);
            renderer.push(millis(began.elapsed()));
            // The chunk repaint ran: something changed, a chunk was made again, nothing moved
            // and no box was laid out (a `Skip` would change nothing).
            assert!(stats.changed && stats.rebuilt_chunks >= 1, "step {n}");
            assert_eq!(stats.relayout_nodes, 0, "step {n}");
            assert!(!stats.moved, "step {n}");
            let began = Instant::now();
            state.list = Some(page.engine.display_list());
            state.plan();
            shell.push(millis(began.elapsed()));
        }
        report("hover_latency renderer (hover, restyle, repaint)", renderer);
        report("hover_latency shell plan", shell);
    });
}

/// A scroll and the first hover after it, which is where the boxes are not placed: the hover
/// paints its chunks from the places of the last layout and places nothing.
#[test]
#[ignore = "timing: run in release"]
fn hover_after_a_scroll_latency() {
    on_thread(|| {
        let (mut page, _) = Page::build();
        let mut times = Vec::new();
        for n in 0..FRAMES {
            page.runtime
                .eval(&format!(
                    "document.getElementById('list').scrollTop = {};",
                    (n + 1) * 29
                ))
                .expect("the page scrolls");
            let update = page.document.update();
            page.engine.update(&update.snapshot, &update.changes);
            // The row under (400, 300) once scrolled.
            let row = (300 + (n + 1) * 29) / 29 + 1;
            let target = {
                let dom = page.document.dom();
                dom.query(dom.document, &format!("#list .row:nth-child({row})"))
                    .expect("a row")
            };
            let began = Instant::now();
            page.document
                .hover(&mut page.runtime, Some(target), &Pointer::default());
            let update = page.document.update();
            let stats = page
                .engine
                .update_with_stats(&update.snapshot, &update.changes);
            times.push(millis(began.elapsed()));
            assert!(stats.changed && stats.rebuilt_chunks >= 1, "step {n}");
            assert!(!stats.moved, "step {n}");
            assert!(
                !page.engine.is_placed(),
                "the hover at step {n} placed the page"
            );
        }
        report("hover_after_a_scroll_latency renderer", times);
    });
}

#[test]
#[ignore = "timing: run in release"]
fn text_edit_latency() {
    on_thread(|| {
        let (mut page, _) = Page::build();
        let (mut renderer, mut shell) = (Vec::new(), Vec::new());
        let mut state = page.shell();
        for n in 0..100 {
            let began = Instant::now();
            let row = (n * 17) % 2000;
            page.runtime
                .eval(&format!(
                    "document.querySelectorAll('.name')[{row}].textContent = 'Edited {n}';"
                ))
                .expect("the edit runs");
            let update = page.document.update();
            let stats = page
                .engine
                .update_with_stats(&update.snapshot, &update.changes);
            renderer.push(millis(began.elapsed()));
            // The edit was laid out in place: no box was placed for it, the tables are patched.
            assert!(
                stats.edited && !stats.moved && stats.changed,
                "step {n}: {stats:?}"
            );
            let began = Instant::now();
            state.list = Some(page.engine.display_list());
            state.plan();
            shell.push(millis(began.elapsed()));
        }
        report(
            "text_edit_latency renderer (edit, restyle, layout, list)",
            renderer,
        );
        report("text_edit_latency shell plan", shell);
        // The layout from nothing, for scale.
        let update = page.document.update();
        let began = Instant::now();
        let mut fresh = LayoutEngine::new(Arc::new(HeadlessMeasurer));
        fresh.update(&update.snapshot, &Changes::default());
        println!(
            "text_edit_latency: a layout from nothing {:.3} ms",
            millis(began.elapsed())
        );
    });
}

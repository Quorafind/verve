//! What a wheel turn costs in the renderer of a long page, through the real path: the input
//! (`RendererGuest::input`, the page's `wheel` event and the scroll), the beat (`tick`) and the
//! view the shell is given (`publish`, which brings the document's layout up to date, takes the
//! update and the display list). P33's phase 2 made a scroll a number changed; this is where it
//! shows that the renderer does not undo it, which the engine's own benchmark
//! (`crates/verve-gpui/src/bench.rs`, `list_2000_scroll`) cannot see.
//!
//! Slow and sensitive to what else the machine is doing, so ignored by default:
//!
//! ```text
//! cargo test -p verve-electron --release --features jit --test scroll_bench -- --ignored --nocapture --test-threads=1
//! ```
//!
//! The page is the fixture of `tests/electron/apps/list2000`: 2000 rows in a 1280 by 720 window.
//! The variants differ in what the page's `scroll` handler does:
//! - `none`: nothing, a page that only scrolls;
//! - `scrollTop`: reads `scrollTop`, as CodeMirror's does; no layout is needed for it;
//! - `rect`: reads `getBoundingClientRect()`, which asks where a box is and places the page;
//! - `caret`: nothing in the handler, but a focused `contenteditable` with a caret is on the
//!   page, as in CodeMirror or Obsidian: the view asks where the caret is after every scroll
//!   (for the candidate window of an input method), which must not place the page.
#![allow(clippy::unwrap_used)]

use std::time::{Duration, Instant};

use verve::isolate::Guest;
use verve_dom::Pointer;
use verve_electron::msg::{ToRendererInput, WebPreferences};
use verve_electron::{ElectronOptions, Hub, RendererGuest};

const PAGE: &str = include_str!("../../../../tests/electron/apps/list2000/index.html");
const ROWS: &str = include_str!("../../../../tests/electron/apps/list2000/rows.js");
const FRAMES: usize = 300;

fn style_text() -> &'static str {
    let rest = PAGE.split("<style>").nth(1).expect("a style");
    rest.split("</style>").next().expect("the style ends")
}

/// Runs `f` on a thread with the stack Boa recurses in.
fn on_thread(f: impl FnOnce() + Send + 'static) {
    const STACK: usize = 64 << 20;
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(move || {
            verve::set_thread_stack(STACK);
            f()
        })
        .expect("a thread")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

fn millis(duration: Duration) -> f32 {
    duration.as_secs_f32() * 1000.
}

fn percentile(times: &mut [f32], at: f32) -> f32 {
    times.sort_by(f32::total_cmp);
    times[((times.len() as f32 - 1.) * at).round() as usize]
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

/// A wheel over the list, `FRAMES` times, and how long the guest took for each: the input and
/// the beat, and the view.
fn scroll(handler: &str, name: &str) {
    scroll_with(handler, "", name);
}

/// [`scroll`] on a page that `setup` also runs a script on.
fn scroll_with(handler: &str, setup: &str, name: &str) {
    let handler = handler.to_owned();
    let setup = setup.to_owned();
    let name = name.to_owned();
    on_thread(move || {
        let dir = std::env::temp_dir().join("verve-scroll-bench");
        std::fs::create_dir_all(&dir).expect("a folder");
        let hub = Hub::new(ElectronOptions {
            app_path: dir,
            dark: false,
        });
        let mut guest = RendererGuest::new(&hub, 1, 1, WebPreferences::default());
        guest.input(ToRendererInput::Viewport {
            width: 1280.,
            height: 720.,
            scale: 1.,
        });
        let script = format!(
            "{ROWS}\nconst style = document.createElement('style'); style.textContent = {:?};\n\
             document.head.append(style);\n\
             document.body.style.cssText = 'margin: 0; height: 100%';\n\
             const list = document.createElement('div'); list.id = 'list'; document.body.append(list);\n\
             buildRows(list, 2000);\n\
             let sink = 0; list.addEventListener('scroll', () => {{ {handler} }});
{setup}
0",
            style_text()
        );
        guest.eval(&script).expect("the page's script runs");
        guest.tick();
        assert!(guest.publish(1, true).is_some(), "a first view");
        // The shell's own hit test names the list as the wheel's target.
        let list = guest.find("#list");
        assert!(list.is_some(), "the list is there");
        let (mut input, mut view, mut both) = (Vec::new(), Vec::new(), Vec::new());
        for n in 0..FRAMES {
            let began = Instant::now();
            guest.input(ToRendererInput::Wheel {
                pointer: Pointer {
                    x: 400.,
                    y: 300.,
                    ..Pointer::default()
                },
                dx: 0.,
                dy: 11.,
                target: list,
                smooth: None,
            });
            guest.tick();
            let heard = began.elapsed();
            let began_view = Instant::now();
            let published = guest.publish(n as u64 + 2, true);
            let viewed = began_view.elapsed();
            assert!(published.is_some(), "the scroll was published");
            // A wheel that moved nothing is not a fast one: the list is at the offset it was due.
            assert_eq!(
                guest.eval("list.scrollTop").unwrap(),
                ((n + 1) as f32 * 11.).to_string(),
                "step {n}"
            );
            input.push(millis(heard));
            view.push(millis(viewed));
            both.push(millis(heard + viewed));
        }
        assert_eq!(
            guest.eval("list.scrollTop").unwrap(),
            (FRAMES as f32 * 11.).to_string()
        );
        // The page the scrolls made is the page of a layout from nothing at that offset: the
        // view's list says the list is where it should be.
        let list_view = guest.publish(FRAMES as u64 + 3, true);
        if let Some(view) = list_view {
            let list_node = guest.find("#list").expect("the list");
            let scrolls = &view.display_list.expect("a list").scrolls;
            assert_eq!(scrolls.get(&list_node), Some(&[0., FRAMES as f32 * 11.]));
        }
        report(&format!("renderer wheel [{name}] input and tick"), input);
        report(&format!("renderer wheel [{name}] publish"), view);
        report(&format!("renderer wheel [{name}] both"), both);
    });
}

#[test]
#[ignore = "benchmark: see the module comment"]
fn wheel_on_list_2000_through_the_renderer() {
    scroll("sink += 1;", "none");
}

#[test]
#[ignore = "benchmark: see the module comment"]
fn wheel_on_list_2000_with_a_scroll_handler_that_reads_scroll_top() {
    scroll("sink += list.scrollTop;", "scrollTop");
}

#[test]
#[ignore = "benchmark: see the module comment"]
fn wheel_on_list_2000_with_a_scroll_handler_that_reads_a_rect() {
    scroll("sink += list.getBoundingClientRect().top;", "rect");
}

#[test]
#[ignore = "benchmark: see the module comment"]
fn wheel_on_list_2000_with_a_focused_editor_with_a_caret() {
    scroll_with(
        "sink += 1;",
        "const ed = document.createElement('div'); ed.id = 'ed'; ed.contentEditable = 'true';          ed.textContent = 'caret here';          ed.style.cssText = 'position: fixed; left: 0; bottom: 0; width: 200px; height: 20px; background: #fff';          document.body.append(ed); ed.focus(); getSelection().collapse(ed.firstChild, 3);",
        "caret",
    );
}

/// A mouse wheel's notches, one every eight frames, eased: what a frame of the glide costs when
/// the page's `scroll` handler does `handler`. Each frame steps the container (a `scroll` event
/// each), so a handler that reads a rect now makes the engine place the page once a frame and not
/// once a notch.
fn glide(handler: &str, name: &str) {
    let handler = handler.to_owned();
    let name = name.to_owned();
    on_thread(move || {
        let mut guest = list_guest();
        let script =
            format!("let sink = 0; list.addEventListener('scroll', () => {{ {handler} }}); 0");
        guest.eval(&script).expect("the handler is added");
        let list = guest.find("#list");
        let (mut frames, mut notches) = (Vec::new(), Vec::new());
        let mut applied = 2;
        for _ in 0..40 {
            let began = Instant::now();
            guest.input(ToRendererInput::Wheel {
                pointer: Pointer {
                    x: 400.,
                    y: 300.,
                    ..Pointer::default()
                },
                dx: 0.,
                dy: 100.,
                target: list,
                smooth: Some(Instant::now()),
            });
            guest.tick();
            guest.publish(applied, true);
            notches.push(millis(began.elapsed()));
            applied += 1;
            for _ in 0..8 {
                std::thread::sleep(Duration::from_millis(16));
                let began = Instant::now();
                guest.input(ToRendererInput::Frame { now: 0. });
                guest.tick();
                guest.publish(applied, true);
                frames.push(millis(began.elapsed()));
                applied += 1;
            }
        }
        let top: f32 = guest.eval("list.scrollTop").unwrap().parse().unwrap();
        assert!(top > 3000., "the glide scrolled the list: {top}");
        report(&format!("renderer glide [{name}] notch"), notches);
        report(&format!("renderer glide [{name}] frame"), frames);
    });
}

#[test]
#[ignore = "benchmark: see the module comment"]
fn glide_on_list_2000_with_no_scroll_handler_work() {
    glide("sink += 1;", "none");
}

#[test]
#[ignore = "benchmark: see the module comment"]
fn glide_on_list_2000_with_a_scroll_handler_that_reads_a_rect() {
    glide("sink += list.getBoundingClientRect().top;", "rect");
}

/// A guest on the list2000 page, with its first view taken.
fn list_guest() -> RendererGuest {
    guest_with_rows(2000)
}

fn guest_with_rows(rows: usize) -> RendererGuest {
    let dir = std::env::temp_dir().join("verve-scroll-bench");
    std::fs::create_dir_all(&dir).expect("a folder");
    let hub = Hub::new(ElectronOptions {
        app_path: dir,
        dark: false,
    });
    let mut guest = RendererGuest::new(&hub, 1, 1, WebPreferences::default());
    guest.input(ToRendererInput::Viewport {
        width: 1280.,
        height: 720.,
        scale: 1.,
    });
    let script = format!(
        "{ROWS}\nconst style = document.createElement('style'); style.textContent = {:?};\n\
         document.head.append(style);\n\
         document.body.style.cssText = 'margin: 0; height: 100%';\n\
         const list = document.createElement('div'); list.id = 'list'; document.body.append(list);\n\
         buildRows(list, {rows});\n0",
        style_text()
    );
    guest.eval(&script).expect("the page's script runs");
    guest.tick();
    assert!(guest.publish(1, true).is_some(), "a first view");
    guest
}

/// A smooth wheel is eased a frame at a time, which the view says (it wants frames, and names
/// the container) until it has arrived, and not at all when the page prevents the wheel.
#[test]
fn a_smooth_wheel_wants_frames_until_it_arrives_and_a_prevented_one_wants_none() {
    on_thread(|| {
        let mut guest = guest_with_rows(60);
        let list = guest.find("#list");
        let notch = |guest: &mut RendererGuest| {
            guest.input(ToRendererInput::Wheel {
                pointer: Pointer {
                    x: 400.,
                    y: 300.,
                    ..Pointer::default()
                },
                dx: 0.,
                dy: 100.,
                target: list,
                smooth: Some(Instant::now()),
            });
            guest.tick();
        };
        notch(&mut guest);
        let view = guest.publish(2, true).expect("a view");
        assert!(view.wants_frame && view.gliding == [list.unwrap()]);
        assert_eq!(
            guest.eval("list.scrollTop").unwrap(),
            "0",
            "a frame steps it"
        );
        let mut applied = 3;
        let mut last = view;
        for _ in 0..100 {
            std::thread::sleep(Duration::from_millis(16));
            guest.input(ToRendererInput::Frame { now: 0. });
            guest.tick();
            last = guest.publish(applied, true).expect("a view");
            applied += 1;
            if !last.wants_frame {
                break;
            }
        }
        assert!(!last.wants_frame && last.gliding.is_empty(), "it arrived");
        assert_eq!(guest.eval("list.scrollTop").unwrap(), "100");
        guest
            .eval(
                "list.addEventListener('wheel', (e) => e.preventDefault(), { passive: false }); 0",
            )
            .unwrap();
        notch(&mut guest);
        let view = guest.publish(applied, true).expect("a view");
        assert!(!view.wants_frame && view.gliding.is_empty());
        assert_eq!(guest.eval("list.scrollTop").unwrap(), "100");
    });
}

/// The pointer moves to the row `n` of the list (a row is 29 pixels with its border), the way the
/// shell sends it: the move, with the node its hit test found; then the view is taken.
fn hover_row(guest: &mut RendererGuest, row: usize, at: [f32; 2], applied: u64) -> (f32, f32) {
    let target = guest.find(&format!("#list .row:nth-child({})", row + 1));
    assert!(target.is_some(), "row {row} is there");
    let began = Instant::now();
    guest.input(ToRendererInput::Pointer {
        kind: verve_electron::msg::PointerKind::Move,
        pointer: Pointer {
            x: at[0],
            y: at[1],
            ..Pointer::default()
        },
        target,
    });
    guest.tick();
    let heard = millis(began.elapsed());
    let began = Instant::now();
    assert!(
        guest.publish(applied, true).is_some(),
        "the hover was published"
    );
    (heard, millis(began.elapsed()))
}

/// The pointer moving from row to row of the list, which has a `:hover` background on its rows:
/// what a hover costs the renderer, through the input, the beat and the view. A `:hover` that
/// changes a background changes no box, so no layout and no page-wide repaint is due.
#[test]
#[ignore = "benchmark: see the module comment"]
fn hover_on_list_2000_through_the_renderer() {
    on_thread(|| {
        let mut guest = list_guest();
        let (mut input, mut view, mut both) = (Vec::new(), Vec::new(), Vec::new());
        for n in 0..FRAMES {
            let row = n % 20;
            let (heard, viewed) = hover_row(
                &mut guest,
                row,
                [400., 14. + row as f32 * 29.],
                n as u64 + 2,
            );
            input.push(heard);
            view.push(viewed);
            both.push(heard + viewed);
        }
        report("renderer hover input and tick", input);
        report("renderer hover publish", view);
        report("renderer hover both", both);
    });
}

/// A wheel turn with the pointer still, then the hover update that follows it (Chromium moves
/// `:hover` to what is under a pointer that did not move once the scroll ends): the row under the
/// point changes every turn. This is what a wheel costs with the mouse over a list that has
/// hover styles; without them it is `wheel_on_list_2000_through_the_renderer`.
#[test]
#[ignore = "benchmark: see the module comment"]
fn wheel_under_a_still_pointer() {
    on_thread(|| {
        let mut guest = list_guest();
        let list = guest.find("#list");
        let (mut scrolled, mut hovered, mut both) = (Vec::new(), Vec::new(), Vec::new());
        for n in 0..FRAMES {
            let began = Instant::now();
            guest.input(ToRendererInput::Wheel {
                pointer: Pointer {
                    x: 400.,
                    y: 300.,
                    ..Pointer::default()
                },
                dx: 0.,
                dy: 29.,
                target: list,
                smooth: None,
            });
            guest.tick();
            assert!(
                guest.publish(2 * n as u64 + 2, true).is_some(),
                "the scroll was published"
            );
            let scroll = millis(began.elapsed());
            // The row under (400, 300) is the one at the scrolled offset.
            let row = ((300. + (n + 1) as f32 * 29.) / 29.) as usize;
            let (heard, viewed) = hover_row(&mut guest, row, [400., 300.], 2 * n as u64 + 3);
            scrolled.push(scroll);
            hovered.push(heard + viewed);
            both.push(scroll + heard + viewed);
        }
        assert_eq!(
            guest.eval("list.scrollTop").unwrap(),
            (FRAMES as f32 * 29.).to_string()
        );
        report("renderer wheel and hover: the wheel", scrolled);
        report("renderer wheel and hover: the hover", hovered);
        report("renderer wheel and hover: both", both);
    });
}

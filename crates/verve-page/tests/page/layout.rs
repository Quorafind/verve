use std::sync::Arc;
use std::time::{Duration, Instant};

use verve::Runtime;
use verve_dom::{Document, Options};
use verve_layout::HeadlessMeasurer;
use verve_page::PageLayout;

fn on_page(run: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(8 << 20)
        .spawn(run)
        .expect("page test thread")
        .join()
        .expect("page test passed");
}

fn setup(html: &str) -> (Runtime, Document, PageLayout) {
    let mut runtime = Runtime::new();
    let document = verve_dom::install(
        &mut runtime,
        Options {
            viewport: (400., 300.),
            ..Options::default()
        },
    )
    .expect("installs dom");
    let layout = PageLayout::install(&document, Arc::new(HeadlessMeasurer));
    document.load_html(&mut runtime, "http://page.test/", html);
    (runtime, document, layout)
}

fn eval_text(runtime: &mut Runtime, script: &str) -> String {
    let value = runtime.eval(script).expect("script runs");
    verve::native::text_of(&value, runtime.context()).expect("string")
}

#[test]
fn incremental_layout_updates_box_queries_and_tracks_uses() {
    on_page(|| {
        let (mut runtime, _document, mut layout) = setup(
            r#"<!doctype html>
            <style>
              body { margin: 0; }
              #box { width: 120px; height: 40px; padding: 5px; border: 2px solid black; }
              #scroller { width: 100px; height: 50px; overflow: auto; }
              #tall { width: 200px; height: 180px; }
            </style>
            <div id="box">hello</div>
            <div id="scroller"><div id="tall"></div></div>"#,
        );

        let before_uses = layout.uses();
        let initial = eval_text(
            &mut runtime,
            r#"(() => {
                const b = document.getElementById('box');
                const r = b.getBoundingClientRect();
                const s = document.getElementById('scroller');
                return [
                    b.clientWidth, b.clientHeight,
                    b.offsetWidth, b.offsetHeight,
                    r.width, r.height,
                    s.scrollWidth, s.scrollHeight
                ].join(',');
            })()"#,
        );
        assert_eq!(initial, "130,50,134,54,134,54,200,180");
        assert!(layout.uses() > before_uses);
        assert!(layout.holds_layout());

        let (list1, changed1) = layout.list();
        assert!(changed1);
        assert!(!list1.items.is_empty());
        // Asking for the display list again with no mutations reports unchanged.
        let (list1_again, changed_again) = layout.list();
        assert!(!changed_again);
        assert_eq!(list1.revision, list1_again.revision);

        // Mutating box dimensions triggers an incremental layout and updates queries + display list.
        let after = eval_text(
            &mut runtime,
            r#"(() => {
                const b = document.getElementById('box');
                b.style.width = '200px';
                b.style.height = '80px';
                return b.clientWidth + 'x' + b.clientHeight;
            })()"#,
        );
        assert_eq!(after, "210x90");
        let (list2, changed2) = layout.list();
        assert!(changed2);
        assert!(list2.revision > list1.revision);
    });
}

#[test]
fn hibernate_releases_layout_caches_and_foreground_rebuilds_cleanly() {
    on_page(|| {
        let (mut runtime, document, mut layout) = setup(
            r#"<!doctype html>
            <style>
              body { margin: 0; }
              #s { height: 100px; overflow: auto; }
              #item { height: 500px; background: #123456; }
            </style>
            <div id="s"><div id="item">content</div></div>
            <script>window.__state = 'preserved';</script>"#,
        );

        document.ensure_layout();
        let (list_before, changed_before) = layout.list();
        assert!(changed_before);
        assert!(!list_before.items.is_empty());
        assert!(layout.holds_layout());

        // Start a smooth wheel glide, then hibernate the background tab.
        let t0 = Instant::now();
        layout.wheel_smoothly(&document, [10., 10.], [0., 120.], t0);
        assert_eq!(layout.gliding().len(), 1);

        layout.hibernate(&document);
        assert!(!layout.holds_layout(), "hibernate must drop layout tree");
        assert!(layout.gliding().is_empty(), "hibernate must cancel glides");
        assert!(!layout.memory().is_empty());

        // Returning to foreground: JS state survives, geometry query rebuilds layout on demand.
        assert_eq!(eval_text(&mut runtime, "window.__state"), "preserved");
        let h = eval_text(
            &mut runtime,
            "String(document.getElementById('item').offsetHeight)",
        );
        assert_eq!(h, "500");
        assert!(layout.holds_layout());

        // Publishing after hibernate reports a fresh changed display list.
        let (list_after, changed_after) = layout.list();
        assert!(changed_after);
        assert!(!list_after.items.is_empty());

        // Post-hibernation gliding still works from scratch.
        layout.wheel_smoothly(
            &document,
            [10., 10.],
            [0., 60.],
            t0 + Duration::from_secs(1),
        );
        assert_eq!(layout.gliding().len(), 1);
    });
}

#[test]
fn range_rects_hit_test_and_font_policy_work_through_page_layout() {
    on_page(|| {
        let mut runtime = Runtime::new();
        let document = verve_dom::install(
            &mut runtime,
            Options {
                viewport: (300., 200.),
                ..Options::default()
            },
        )
        .expect("dom");
        let _layout = PageLayout::install_with_fonts(&document, Arc::new(HeadlessMeasurer), false);
        document.load_html(
            &mut runtime,
            "http://page.test/",
            r#"<!doctype html>
            <style>body { margin: 0; } #target { width: 150px; height: 40px; }</style>
            <div id="target">Hello Verve</div>"#,
        );

        let hit_id = eval_text(
            &mut runtime,
            "document.elementFromPoint(20, 15)?.id ?? 'none'",
        );
        assert_eq!(hit_id, "target");

        let range_width: f64 = eval_text(
            &mut runtime,
            r#"(() => {
                const t = document.getElementById('target').firstChild;
                const r = document.createRange();
                r.setStart(t, 0);
                r.setEnd(t, 5);
                return String(r.getBoundingClientRect().width);
            })()"#,
        )
        .parse()
        .expect("numeric width");
        assert!(
            range_width > 0.0,
            "range width should be positive: {range_width}"
        );
    });
}

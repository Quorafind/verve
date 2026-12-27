use std::sync::Arc;
use std::time::{Duration, Instant};

use verve::Runtime;
use verve_dom::{Document, Options};
use verve_layout::{FontKey, FontMetrics, FontRequest, HeadlessMeasurer, ShapedRun, TextMeasurer};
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
    setup_with(Arc::new(HeadlessMeasurer), html)
}

fn setup_with(measurer: Arc<dyn TextMeasurer>, html: &str) -> (Runtime, Document, PageLayout) {
    let mut runtime = Runtime::new();
    let document = verve_dom::install(
        &mut runtime,
        Options {
            viewport: (400., 300.),
            ..Options::default()
        },
    )
    .expect("installs dom");
    let layout = PageLayout::install(&document, measurer);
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

#[test]
fn a_box_made_to_scroll_and_back_is_as_far_to_scroll_as_a_new_one() {
    on_page(|| {
        let (mut runtime, _document, _layout) = setup(
            r#"<!doctype html>
            <style>
              body { margin: 0; }
              .box { width: 0; height: 0; padding: 2px; }
            </style>
            <div id="kept" class="box"><div style="height: 2000px"></div></div>
            <div id="fresh"></div>"#,
        );
        // What the kept box says is held against a copy made in that state: what it was before
        // must not be seen.
        let wrong = eval_text(
            &mut runtime,
            r#"(() => {
                const kept = document.getElementById('kept');
                const size = box => box.scrollWidth + 'x' + box.scrollHeight;
                const wrong = [];
                for (const display of ['flex', 'block', 'flow-root', 'inline-block', 'grid']) {
                    for (const overflow of ['visible', 'hidden', 'clip', 'auto', 'visible']) {
                        kept.style.display = display;
                        kept.style.overflow = overflow;
                        const got = size(kept);
                        const copy = kept.cloneNode(true);
                        copy.id = '';
                        kept.after(copy);
                        const want = size(copy);
                        copy.remove();
                        if (got !== want) {
                            wrong.push(`${display} ${overflow}: ${got}, new ${want}`);
                        }
                    }
                }
                return wrong.join('\n');
            })()"#,
        );
        assert_eq!(wrong, "");
    });
}

#[test]
fn the_units_of_a_frame_are_of_its_own_viewport() {
    on_page(|| {
        let (mut runtime, _document, _layout) = setup(
            r#"<!doctype html>
            <style>body { margin: 0 } iframe { width: 200px; height: 100px; border: 0 }</style>
            <div id="outer" style="width: 50vw"></div>
            <iframe id="frame"></iframe>"#,
        );
        let got = eval_text(
            &mut runtime,
            r#"(() => {
                const frame = document.getElementById('frame');
                const doc = frame.contentDocument;
                doc.body.innerHTML = '<div style="width: 50vw; height: 100vmax"></div>'
                    + '<div style="width: min(25vw, 90%)"></div>';
                const [own, least] = doc.querySelectorAll('div');
                const said = () => {
                    const style = frame.contentWindow.getComputedStyle(own);
                    const width = least.getBoundingClientRect().width;
                    return [style.width, style.height, width].join(' ');
                };
                const before = said();
                frame.style.width = '300px';
                const after = said();
                const outer = getComputedStyle(document.getElementById('outer')).width;
                return [before, after, outer].join('; ');
            })()"#,
        );
        assert_eq!(got, "100px 200px 50; 150px 300px 75; 200px");
    });
}

fn finish_frames(document: &Document, runtime: &mut Runtime) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while document.is_loading() {
        assert!(Instant::now() < deadline, "frame did not load");
        document.pump_loads(runtime);
        runtime.run_due();
        runtime.run_microtasks();
    }
}

#[test]
fn iframe_root_client_height_distinguishes_quirks_from_standards_mode() {
    on_page(|| {
        let (mut runtime, document, _layout) = setup(
            r#"<!doctype html>
            <iframe height="120"></iframe><iframe height="120"></iframe>
            <script>
              const framesToMeasure = Array.from(document.querySelectorAll('iframe'));
              framesToMeasure.forEach((frame, index) => {
                const markup = (index ? '<!doctype html>' : '') +
                  '<body style="margin: 0"><div style="height: 350px"></div>';
                frame.src = URL.createObjectURL(new Blob([markup], {type: 'text/html'}));
              });
            </script>"#,
        );
        finish_frames(&document, &mut runtime);
        assert_eq!(
            eval_text(
                &mut runtime,
                "framesToMeasure.map(frame => frame.contentDocument.documentElement.clientHeight).join(',')"
            ),
            "350,120"
        );
    });
}

#[test]
fn xml_document_root_uses_its_frame_and_content_for_auto_sizes() {
    on_page(|| {
        let (mut runtime, document, _layout) = setup(
            r#"<!doctype html>
            <style>iframe { width: 246px; height: 123px; border: 0 }</style>
            <iframe id="xml"></iframe><iframe id="html"></iframe>
            <script>
              const frame = document.getElementById('xml');
              frame.src = URL.createObjectURL(new Blob(['<foo/>'], {type: 'application/xml'}));
            </script>"#,
        );
        finish_frames(&document, &mut runtime);
        let got = eval_text(
            &mut runtime,
            r#"(() => {
                const doc = frame.contentDocument;
                const root = doc.documentElement;
                const element = tag => doc.createElementNS('http://www.w3.org/1999/xhtml', tag);
                const sheet = root.appendChild(element('style'));
                const child = root.appendChild(element('div'));
                const change = css => {
                    sheet.textContent = ':root { all: initial; ' + css + ' } style { display: none }';
                };
                change('');
                const style = frame.contentWindow.getComputedStyle(root);
                const read = () => [style.display, style.width, style.height,
                                    style.inlineSize, style.blockSize].join(' ');
                const values = [root.localName, read()];
                child.style.height = '24px';
                frame.style.width = '182px';
                values.push(read());
                change('writing-mode: vertical-rl; block-size: 43px');
                values.push(read());
                change('display: none');
                values.push(read());
                const html = document.getElementById('html');
                values.push(html.contentWindow.getComputedStyle(html.contentDocument.documentElement).width);
                return values.join('; ');
            })()"#,
        );
        assert_eq!(
            got,
            "foo; block 246px 0px 246px 0px; block 182px 24px 182px 24px; \
             block 43px 123px 123px 43px; none auto auto auto auto; 246px"
        );
    });
}

/// Every character three tenths of an em wide, and a capital as high as the ascent.
struct NarrowMeasurer;

impl TextMeasurer for NarrowMeasurer {
    fn for_page(self: Arc<Self>) -> Arc<dyn TextMeasurer> {
        self
    }

    fn resolve(&self, families: &[String], request: FontRequest) -> FontKey {
        HeadlessMeasurer.resolve(families, request)
    }

    fn metrics(&self, font: FontKey, size: f32) -> FontMetrics {
        FontMetrics {
            x_height: size * 0.4,
            cap_height: 0.,
            ..HeadlessMeasurer.metrics(font, size)
        }
    }

    fn shape(&self, text: &str, font: FontKey, size: f32) -> Arc<ShapedRun> {
        let run = HeadlessMeasurer.shape(text, font, size);
        Arc::new(ShapedRun {
            width: run.width * 0.6,
            ..(*run).clone()
        })
    }
}

#[test]
fn the_units_of_a_font_are_what_the_measurer_says_of_it() {
    on_page(|| {
        let (mut runtime, _document, _layout) = setup_with(
            Arc::new(NarrowMeasurer),
            r#"<!doctype html>
            <style>
              html { font-size: 20px } body { margin: 0; font-size: 10px }
              #plain { width: 10ch; height: 10ex }
              #root { width: 10rch; height: 1cap }
              #least { width: min(20ch, 90%); height: calc(1ch + 1px) }
              #size { font-size: 5ch; width: 1em }
            </style>
            <div id="plain"></div><div id="root"></div><div id="least"></div>
            <div id="size"></div>"#,
        );
        let got = eval_text(
            &mut runtime,
            r#"['plain', 'root', 'least', 'size'].map(id => {
                const box = document.getElementById(id).getBoundingClientRect();
                return [box.width, box.height].map(Math.round).join('x');
            }).join(' ')"#,
        );
        assert_eq!(got, "30x40 60x8 60x4 15x0");
        // A font size that an animation moves takes the lengths in the font's units with it.
        let moved = eval_text(
            &mut runtime,
            r#"(() => {
                const box = document.getElementById('plain');
                box.animate({ fontSize: ['20px', '20px'] }, { duration: 1000, fill: 'both' });
                const style = getComputedStyle(box);
                return style.width + ' ' + style.height;
            })()"#,
        );
        assert_eq!(moved, "60px 80px");
    });
}

#[test]
fn a_box_scrolls_to_what_is_before_its_start_when_its_items_run_the_other_way() {
    on_page(|| {
        let (mut runtime, _document, _layout) = setup(
            r#"<!doctype html>
            <style>
              body { margin: 0 }
              .port { width: 100px; height: 50px; overflow: auto; scrollbar-width: none }
              .port > div { flex: none; width: 80px; height: 20px }
              #padded { padding: 10px }
              #padded > div { width: 200px; height: 200px }
            </style>
            <div class="port" id="reversed" style="display: flex; flex-direction: row-reverse">
              <div></div><div></div><div></div>
            </div>
            <div class="port" id="padded"><div></div></div>"#,
        );
        let got = eval_text(
            &mut runtime,
            r#"(() => {
                const reversed = document.getElementById('reversed');
                const padded = document.getElementById('padded');
                const ends = [-1000, NaN, -30, 1000].map(left => {
                    reversed.scrollLeft = left;
                    return reversed.scrollLeft;
                });
                return [reversed.scrollWidth, ...ends, padded.scrollWidth, padded.scrollHeight]
                    .join(' ');
            })()"#,
        );
        assert_eq!(got, "240 -140 0 -30 0 220 220");
    });
}

/// CSS Grid 1 §7.2.1: the resolved value lists every track the grid has, the implicit ones too.
#[test]
fn the_tracks_of_a_grid_include_those_its_items_made() {
    on_page(|| {
        let (mut runtime, _document, _layout) = setup(
            r#"<!doctype html>
            <style>
              #grid { display: grid; width: 100px; grid-template-columns: 40px;
                      grid-template-rows: 20px; grid-auto-rows: 30px; grid-auto-columns: 15px }
              #far { grid-area: 3 / 2 }
            </style>
            <div id="grid"><div></div><div id="far"></div></div>"#,
        );
        let got = eval_text(
            &mut runtime,
            r#"(() => {
                const style = getComputedStyle(document.getElementById('grid'));
                return style.gridTemplateRows + ' / ' + style.gridTemplateColumns;
            })()"#,
        );
        assert_eq!(got, "20px 30px 30px / 40px 15px");
    });
}

#[test]
fn viewport_resize_flushes_nested_container_queries_after_flex_sizing() {
    on_page(|| {
        let (mut runtime, doc, _layout) = setup(
            r#"<!doctype html>
            <style>
              html, body { margin: 0; overflow: hidden }
              body { display: flex }
              aside { flex: 0 0 96px }
              main { flex: 1 1 0px; min-width: 0; container-type: inline-size }
              .tile { height: 20px; color: rgb(255, 0, 0) }
              @container (min-width: 320px) {
                .tile { height: 48px; color: rgb(0, 0, 255) }
              }
            </style>
            <aside></aside><main><section><div class="tile"></div></section></main>"#,
        );

        // 先读孙节点几何，不能靠读取容器或样式提前刷新。视口始终宽于查询断点。
        let read = r#"(() => {
            const tile = document.querySelector('.tile');
            const rect = tile.getBoundingClientRect();
            const main = document.querySelector('main').getBoundingClientRect();
            return [main.width, rect.left, rect.width, rect.height, getComputedStyle(tile).color].join('|');
        })()"#;
        for width in [400_u16, 415, 416, 480, 416, 415, 400] {
            doc.set_viewport(&mut runtime, f32::from(width), 300.);
            let actual = eval_text(&mut runtime, read);
            let available = width - 96;
            let expected = if available >= 320 {
                "48|rgb(0, 0, 255)"
            } else {
                "20|rgb(255, 0, 0)"
            };
            assert_eq!(
                actual,
                format!("{available}|96|{available}|{expected}"),
                "viewport {width}"
            );
            let missed = doc.restyle_disagreements();
            assert!(missed.is_empty(), "viewport {width}: {missed:?}");
        }
    });
}

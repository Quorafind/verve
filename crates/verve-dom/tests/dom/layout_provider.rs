//! The layout provider: geometry a script reads is worked out for the document as it is, at
//! the read, and the drawer still hears of what the provider took on the way.

use std::cell::Cell;
use std::rc::Rc;

use crate::common::{Page, on_page};
use verve_dom::{Geometry, Layout, OffsetBox, Options, Rect};

/// A provider that gives the first `div` a box as wide as ten pixels for each child of the body,
/// and counts how often it is asked.
fn count_children(page: &Page, asked: &Rc<Cell<u32>>) {
    let asked = Rc::clone(asked);
    let div = page.find("div");
    page.document
        .set_layout_provider(Some(Box::new(move |update| {
            asked.set(asked.get() + 1);
            let dom = &update.snapshot.dom;
            let width = dom.children(dom.body).len() as f32 * 10.;
            Layout {
                rects: vec![(div, Rect::new(0., 0., width, 5.))],
                ..Layout::default()
            }
        })));
}

#[test]
fn detached_lazy_image_skips_cold_layout_until_reattach_or_geometry_read() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval("document.body.innerHTML = '<div></div><img loading=lazy src=https://example.org/off.png>'");
        let image = page.find("img");
        let div = page.find("div");
        let calls = Rc::new(Cell::new(0));
        let y = Rc::new(Cell::new(100_000.));
        let count = calls.clone();
        let top = y.clone();
        page.document.set_layout_provider(Some(Box::new(move |_| {
            count.set(count.get() + 1);
            Layout {
                rects: vec![
                    (div, Rect::new(0., 0., 42., 20.)),
                    (image, Rect::new(0., top.get(), 10., 10.)),
                ],
                ..Layout::default()
            }
        })));
        page.document.ensure_layout();
        assert!(page.image_requests().is_empty());
        page.eval("window.photo = document.querySelector('img'); photo.remove()");
        page.document.ensure_layout();
        let before = calls.get();
        page.document.forget_layout();
        page.document.deliver_layout(&mut page.runtime);
        assert_eq!(calls.get(), before);
        assert_eq!(
            page.eval("document.querySelector('div').getBoundingClientRect().width"),
            "42"
        );
        assert_eq!(calls.get(), before + 1);

        page.eval("document.body.appendChild(photo)");
        page.document.deliver_layout(&mut page.runtime);
        assert!(calls.get() > before + 1);
        assert!(page.image_requests().is_empty());
        y.set(20.);
        page.document.invalidate_layout();
        page.document.deliver_layout(&mut page.runtime);
        assert_eq!(page.image_requests(), ["https://example.org/off.png"]);
        page.document.deliver_layout(&mut page.runtime);
        assert!(page.image_requests().is_empty());
    });
}

#[test]
fn viewport_resize_measured_container_reaches_through_unchanged_children() {
    on_page(|| {
        let mut page = Page::new(Options {
            viewport: (800., 600.),
            ..Options::default()
        });
        page.eval(
            "document.head.innerHTML = '<style>main {container-type:inline-size;width:50vw} .leaf {height:10px} @container (min-width:650px) { .leaf {height:20px} }</style>';
             document.body.innerHTML = '<main><section><div><span class=leaf></span></div></section></main><aside>outside</aside>'",
        );
        let container = page.find("main");
        page.document
            .set_layout_provider(Some(Box::new(move |update| Layout {
                container_sizes: vec![(container, [update.snapshot.viewport.0 - 100., 40.])],
                ..Layout::default()
            })));
        for (width, expected) in [(800., "20px"), (700., "10px"), (820., "20px")] {
            page.document.set_viewport(&mut page.runtime, width, 600.);
            page.document.ensure_layout();
            assert_eq!(
                page.eval("getComputedStyle(document.querySelector('.leaf')).height"),
                expected,
                "width {width}"
            );
            assert!(page.document.restyle_disagreements().is_empty());
        }
    });
}

#[test]
fn viewport_resize_measured_fractional_threshold_is_not_lost_in_a_batch() {
    on_page(|| {
        let mut page = Page::new(Options {
            viewport: (800., 600.),
            ..Options::default()
        });
        page.eval(
            "document.head.innerHTML = '<style>main,aside {container-type:inline-size} .tile {width:10px} @container (min-width:400px) { .tile {width:42px} }</style>';
             document.body.innerHTML = '<aside></aside><main><div><span class=tile></span></div></main>'",
        );
        let other = page.find("aside");
        let container = page.find("main");
        page.document
            .set_layout_provider(Some(Box::new(move |update| {
                let delta = update.snapshot.viewport.0 - 800.;
                Layout {
                    container_sizes: vec![
                        (other, [200. + 2. * delta, 50.]),
                        (container, [399.75 + 0.375 * delta, 40.]),
                    ],
                    ..Layout::default()
                }
            })));
        for (width, expected) in [
            (800., "10px"),
            (801., "42px"),
            (802., "42px"),
            (800., "10px"),
        ] {
            page.document.set_viewport(&mut page.runtime, width, 600.);
            page.document.ensure_layout();
            assert_eq!(
                page.eval("getComputedStyle(document.querySelector('.tile')).width"),
                expected,
                "width {width}"
            );
            assert!(page.document.restyle_disagreements().is_empty());
        }
    });
}

#[test]
fn viewport_resize_measured_skips_unchanged_queries_and_keeps_first_geometry() {
    on_page(|| {
        let mut page = Page::new(Options {
            viewport: (800., 600.),
            ..Options::default()
        });
        page.eval(
            "document.head.innerHTML = '<style>main {container-type:inline-size;width:600px} span {color:red} @container (min-width:650px) { span {color:blue} }</style>';
             document.body.innerHTML = '<main><div><span>text</span></div></main>'",
        );
        let container = page.find("main");
        let count = Rc::new(Cell::new(0));
        let calls = Rc::clone(&count);
        let previous = Cell::new(0.);
        page.document
            .set_layout_provider(Some(Box::new(move |update| {
                calls.set(calls.get() + 1);
                let width = update.snapshot.viewport.0 - 200.;
                if previous.replace(width) == width {
                    // 这次只有文字颜色变化，布局引擎仍沿用第一遍的几何。
                    assert!(!update.changes.restyled.is_empty());
                    return Layout {
                        kept: true,
                        ..Layout::default()
                    };
                }
                Layout {
                    rects: vec![(container, Rect::new(0., 0., width, 24.))],
                    container_sizes: vec![(container, [width, 24.])],
                    ..Layout::default()
                }
            })));
        for (width, expected_calls, color) in [
            (800., 1, "rgb(255, 0, 0)"),
            (815., 2, "rgb(255, 0, 0)"),
            (870., 4, "rgb(0, 0, 255)"),
            (890., 5, "rgb(0, 0, 255)"),
            (840., 7, "rgb(255, 0, 0)"),
        ] {
            page.document.set_viewport(&mut page.runtime, width, 600.);
            page.document.ensure_layout();
            assert_eq!(
                page.eval("document.querySelector('main').getBoundingClientRect().width"),
                (width - 200.).to_string()
            );
            assert_eq!(
                page.eval("getComputedStyle(document.querySelector('span')).color"),
                color
            );
            assert_eq!(count.get(), expected_calls);
            let update = page.document.update();
            assert_eq!(update.snapshot.viewport, (width, 600.));
            assert!(page.document.restyle_disagreements().is_empty());
        }
    });
}

#[test]
fn a_read_after_a_change_is_laid_out_once() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval("window.el = document.body.appendChild(document.createElement('div'))");
        let asked = Rc::new(Cell::new(0));
        count_children(&page, &asked);
        assert_eq!(page.eval("el.getBoundingClientRect().width"), "10");
        assert_eq!(page.eval("el.offsetHeight"), "5");
        assert_eq!(asked.get(), 1, "the second read found the layout current");
        page.eval("document.body.appendChild(document.createElement('div'))");
        assert_eq!(page.eval("el.getBoundingClientRect().width"), "20");
        assert_eq!(asked.get(), 2);
    });
}

/// A provider that says what it laid out is what the document has when a change comes with no
/// box moved, and gives the boxes when asked with no change (what a stale rect is).
#[test]
fn a_layout_that_is_kept_leaves_the_tables_as_they_were() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval("window.el = document.body.appendChild(document.createElement('div'))");
        let div = page.find("div");
        let (asked, whole) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
        let (counted, laid) = (Rc::clone(&asked), Rc::clone(&whole));
        page.document
            .set_layout_provider(Some(Box::new(move |update| {
                counted.set(counted.get() + 1);
                if !update.changes.is_empty() && counted.get() > 1 {
                    return Layout {
                        kept: true,
                        ..Layout::default()
                    };
                }
                laid.set(laid.get() + 1);
                Layout {
                    rects: vec![(div, Rect::new(0., 0., 10. * counted.get() as f32, 5.))],
                    ..Layout::default()
                }
            })));
        assert_eq!(page.eval("el.getBoundingClientRect().width"), "10");
        page.eval("el.style.color = 'red'");
        assert_eq!(page.eval("el.getBoundingClientRect().width"), "10");
        assert_eq!((asked.get(), whole.get()), (2, 1), "the change was kept");
        page.document.invalidate_layout();
        assert_eq!(page.eval("el.getBoundingClientRect().width"), "30");
        assert_eq!(
            (asked.get(), whole.get()),
            (3, 2),
            "a stale rect is read again"
        );
        // A scroll made the rects stale, then a change came that moved no box (kept): the next
        // read still gets the boxes as they are.
        page.document.invalidate_layout();
        page.eval("el.style.color = 'blue'");
        assert_eq!(page.eval("el.getBoundingClientRect().width"), "50");
        assert_eq!(whole.get(), 3, "the stale rects were read again, once");
    });
}

/// A kept layout can patch the tables: its entries replace the document's, the nodes it says are
/// gone are taken out, and what it does not mention stays.
#[test]
fn a_kept_layout_patches_the_tables_it_names() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval("window.el = document.body.appendChild(document.createElement('div')); window.other = document.body.appendChild(document.createElement('div'))");
        let (div, other) = (page.find("div"), page.find("div + div"));
        let asked = Rc::new(Cell::new(0));
        let counted = Rc::clone(&asked);
        page.document
            .set_layout_provider(Some(Box::new(move |update| {
                counted.set(counted.get() + 1);
                match counted.get() {
                    1 => Layout {
                        rects: vec![
                            (div, Rect::new(0., 0., 10., 5.)),
                            (other, Rect::new(0., 5., 20., 5.)),
                        ],
                        ..Layout::default()
                    },
                    2 => Layout {
                        kept: true,
                        rects: vec![(div, Rect::new(0., 0., 77., 5.))],
                        ..Layout::default()
                    },
                    _ => {
                        assert!(!update.changes.is_empty());
                        Layout {
                            kept: true,
                            gone: vec![other],
                            ..Layout::default()
                        }
                    }
                }
            })));
        assert_eq!(page.eval("el.getBoundingClientRect().width"), "10");
        page.eval("el.style.color = 'red'");
        assert_eq!(page.eval("el.getBoundingClientRect().width"), "77");
        assert_eq!(page.eval("other.getBoundingClientRect().width"), "20");
        page.eval("el.style.color = 'blue'");
        assert_eq!(page.eval("other.getBoundingClientRect().width"), "0");
        assert_eq!(page.eval("el.getBoundingClientRect().width"), "77");
    });
}

#[test]
fn what_the_layout_took_is_still_in_the_next_update() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval("window.el = document.body.appendChild(document.createElement('div'))");
        let asked = Rc::new(Cell::new(0));
        count_children(&page, &asked);
        page.eval("el.style.width = '30px'; el.getBoundingClientRect().width");
        assert_eq!(asked.get(), 1);
        let update = page.document.update();
        let div = page.find("div");
        assert!(update.changes.nodes.contains(&div));
        assert!(page.document.update().changes.is_empty());
    });
}

#[test]
fn a_page_without_a_provider_answers_from_the_boxes_it_was_given() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval("window.el = document.body.appendChild(document.createElement('div'))");
        let div = page.find("div");
        page.document
            .set_layout(&mut page.runtime, [(div, Rect::new(0., 0., 40., 6.))]);
        assert_eq!(page.eval("el.getBoundingClientRect().width"), "40");
        page.eval("el.style.width = '99px'");
        assert_eq!(page.eval("el.getBoundingClientRect().width"), "40");
    });
}

#[test]
fn a_change_after_an_early_layout_and_what_the_layout_took_both_reach_the_update() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval("window.el = document.body.appendChild(document.createElement('div'))");
        page.document.update();
        let asked = Rc::new(Cell::new(0));
        count_children(&page, &asked);
        page.eval("el.id = 'early'; el.getBoundingClientRect().width");
        page.eval("document.body.appendChild(document.createElement('span'))");
        let update = page.document.update();
        let (div, span) = (page.find("div"), page.find("span"));
        assert!(update.changes.nodes.contains(&div), "what the layout took");
        assert!(update.changes.nodes.contains(&span), "what came after it");
    });
}

#[test]
fn a_viewport_change_alone_asks_for_a_layout_that_a_resize_handler_can_read() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval("window.el = document.body.appendChild(document.createElement('div'))");
        let div = page.find("div");
        page.document
            .set_layout_provider(Some(Box::new(move |update| Layout {
                rects: vec![(div, Rect::new(0., 0., update.snapshot.viewport.0, 5.))],
                ..Layout::default()
            })));
        page.eval(
            "window.seen = []; addEventListener('resize', () => seen.push(el.getBoundingClientRect().width))",
        );
        page.document.set_viewport(&mut page.runtime, 300., 200.);
        assert_eq!(page.eval("seen.join()"), "300");
    });
}

#[test]
fn no_observer_hears_of_a_layout_a_read_made_until_the_turn_ends() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval("window.el = document.body.appendChild(document.createElement('div'))");
        let asked = Rc::new(Cell::new(0));
        count_children(&page, &asked);
        page.eval("window.heard = 0; new ResizeObserver(() => heard++).observe(el)");
        page.eval("el.getBoundingClientRect().width");
        assert_eq!(page.eval("heard"), "0", "a read runs no callback");
        page.document.ensure_layout();
        page.document.deliver_layout(&mut page.runtime);
        assert_eq!(page.eval("heard"), "1");
    });
}

#[test]
fn a_scroll_reads_back_clamped_and_by_is_not_doubled() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval("window.el = document.body.appendChild(document.createElement('div'))");
        let div = page.find("div");
        // A box with 100 px to scroll and 300 px of content.
        page.document
            .set_layout_provider(Some(Box::new(move |update| {
                let wanted = update.snapshot.scroll_offsets.get(&div).copied();
                Layout {
                    scroll_offsets: vec![(div, [0., wanted.unwrap_or_default()[1].min(100.)])],
                    scroll_extents: vec![(div, [50., 300.])],
                    ..Layout::default()
                }
            })));
        assert_eq!(page.eval("el.scrollHeight"), "300");
        page.eval("el.scrollBy(0, 40); el.scrollBy(0, 40)");
        assert_eq!(page.eval("el.scrollTop"), "80");
        page.eval("el.scrollTop = 9999");
        assert_eq!(page.eval("el.scrollTop"), "100", "clamped at once");
        assert_eq!(
            page.eval("el.scrollHeight"),
            "300",
            "not by what is scrolled"
        );
    });
}

#[test]
fn what_an_animation_restyled_makes_the_layout_stale() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.document
            .set_stylesheet("test", "#box { transition: opacity 100ms linear }");
        page.eval(
            "document.body.innerHTML = '<div id=box></div>'; window.box = document.getElementById('box');
             box.style.opacity = '1';",
        );
        page.document.update();
        let asked = Rc::new(Cell::new(0));
        count_children(&page, &asked);
        page.eval("box.getBoundingClientRect()");
        page.eval("box.style.opacity = '0'; box.getBoundingClientRect()");
        let before = asked.get();
        // The transition moves on a frame, and nothing in the document changes.
        for now in [0., 50.] {
            page.document.frame(&mut page.runtime, now);
        }
        page.eval("box.getBoundingClientRect()");
        assert!(
            asked.get() > before,
            "a frame of the transition laid out again"
        );
    });
}

#[test]
fn an_inline_elements_client_rects_follow_a_change_with_no_range_call_before_them() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            "window.span = document.body.appendChild(document.createElement('span'));
             span.textContent = 'x'",
        );
        let span = page.find("span");
        // One box for each child of the body: a change to the document moves what the span has.
        page.document
            .set_layout_provider(Some(Box::new(move |update| {
                let dom = &update.snapshot.dom;
                let count = dom.children(dom.body).len();
                let lines = (0..count)
                    .map(|line| Rect::new(0., line as f32 * 10., 10., 10.))
                    .collect();
                Layout {
                    rects: vec![(span, Rect::new(0., 0., 10., 10.))],
                    fragments: vec![(span, lines)],
                    ..Layout::default()
                }
            })));
        assert_eq!(page.eval("span.getClientRects().length"), "1");
        page.eval("document.body.appendChild(document.createElement('b'))");
        assert_eq!(page.eval("span.getClientRects().length"), "2");
    });
}

#[test]
fn the_text_position_under_a_point_comes_from_the_position_provider() {
    on_page(|| {
        let page = Page::new(Options::default());
        assert_eq!(page.document.text_position_at(1., 2.), None);
        let body = page.find("body");
        page.document
            .set_position_provider(Some(Box::new(move |x, y| {
                (x < y).then_some((body, x as usize))
            })));
        assert_eq!(page.document.text_position_at(1., 2.), Some((body, 1)));
        assert_eq!(page.document.text_position_at(3., 2.), None);
    });
}

#[test]
fn caret_range_and_position_from_a_point_name_the_text_the_provider_finds() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval("document.body.innerHTML = '<p id=p>hello</p>'");
        let text = page.eval(
            "document.getElementById('p').firstChild === document.body.firstChild.firstChild",
        );
        assert_eq!(text, "true");
        assert_eq!(
            page.eval(
                "String(document.caretRangeFromPoint(3, 4)) + document.caretPositionFromPoint(3, 4)"
            ),
            "nullnull",
            "no provider, no text to be near"
        );
        let node = page.find("p");
        let first = page.document.update().snapshot.dom.children(node)[0];
        page.document
            .set_position_provider(Some(Box::new(move |x, _| Some((first, x as usize)))));
        assert_eq!(
            page.eval(
                r#"const r = document.caretRangeFromPoint(3, 4);
                   const c = document.caretPositionFromPoint(2, 4);
                   [r.collapsed, r.startContainer.nodeValue, r.startOffset,
                    c.offsetNode === r.startContainer, c.offset].join()"#
            ),
            "true,hello,3,true,2"
        );
    });
}

#[test]
fn the_selection_is_readable_by_the_host_as_two_boundaries() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval("document.body.innerHTML = '<p id=p>hello</p>'");
        assert_eq!(page.document.selection_boundaries(&mut page.runtime), None);
        page.eval(
            "const s = document.getSelection(); const t = document.getElementById('p').firstChild; s.setBaseAndExtent(t, 1, t, 4)",
        );
        let text = page.document.update().snapshot.dom.children(page.find("p"))[0];
        assert_eq!(
            page.document.selection_boundaries(&mut page.runtime),
            Some(((text, 1), (text, 4)))
        );
    });
}

#[test]
fn get_bbox_is_the_box_the_provider_measured_in_the_drawings_own_units() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            "document.body.innerHTML = '<svg width=\"200\" height=\"100\"><rect id=\"r\" width=\"30\" height=\"20\"/></svg>'; window.r = document.getElementById('r')",
        );
        let rect = page.find("rect");
        page.document
            .set_layout_provider(Some(Box::new(move |_| Layout {
                // On the page the rectangle is at (30, 30), 60 by 40; in the drawing's units it
                // is at (10, 5), 30 by 20.
                rects: vec![(rect, Rect::new(30., 30., 60., 40.))],
                svg_boxes: vec![(rect, Rect::new(10., 5., 30., 20.))],
                ..Layout::default()
            })));
        let said = page.eval(
            "(() => { const b = r.getBBox(), c = r.getBoundingClientRect(); return [b.x, b.y, b.width, b.height, c.x, c.y, c.width, c.height].join(' '); })()",
        );
        assert_eq!(said, "10 5 30 20 30 30 60 40");
    });
}

#[test]
fn client_and_offset_are_asked_of_the_geometry_provider_and_rounded_half_up() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            "document.body.innerHTML = '<div id=\"a\"><div id=\"b\"></div></div><span id=\"i\"></span><p id=\"gone\"></p>'",
        );
        let body = page.find("body");
        let (a, b, inline) = (page.find("#a"), page.find("#b"), page.find("#i"));
        let rect = Rect::new;
        let place = |parent, rect| Some(OffsetBox { parent, rect });
        page.document
            .set_geometry_provider(Some(Box::new(move |node| match node {
                n if n == a => Geometry {
                    client: Some(rect(2., 1.5, 36.5, 10.4)),
                    offset: place(Some(body), rect(14.5, 10.4, 50.5, 20.4)),
                },
                n if n == b => Geometry {
                    client: Some(rect(0., 0., 10., 10.)),
                    offset: place(Some(a), rect(-10.5, -0.6, 10., 10.)),
                },
                n if n == inline => Geometry {
                    client: None,
                    offset: place(Some(a), rect(3., 4., 7., 1.)),
                },
                _ => Geometry::default(),
            })));
        let said = page.eval(
            "(() => { const e = (id) => document.getElementById(id); const read = (x) => [x.clientTop, x.clientLeft, x.clientWidth, x.clientHeight, x.offsetTop, x.offsetLeft, x.offsetWidth, x.offsetHeight, String(x.offsetParent && (x.offsetParent.id || x.offsetParent.tagName))].join(' '); return [read(e('a')), read(e('b')), read(e('gone')), e('i').offsetParent.id].join('; '); })()",
        );
        // A half rounds up (`-10.5` reads -10, `36.5` reads 37); an element the provider has no
        // box for reads 0 and has no parent.
        assert_eq!(
            said,
            "2 2 37 10 10 15 51 20 BODY; 0 0 10 10 -1 -10 10 10 a; 0 0 0 0 0 0 0 0 null; a"
        );
    });
}

#[test]
fn scroll_top_and_left_zero_fast_path_skips_layout() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval("window.el = document.body.appendChild(document.createElement('div'))");
        let div = page.find("div");
        let asked = Rc::new(Cell::new(0));
        let counted = Rc::clone(&asked);
        page.document
            .set_layout_provider(Some(Box::new(move |update| {
                counted.set(counted.get() + 1);
                let wanted = update.snapshot.scroll_offsets.get(&div).copied();
                Layout {
                    scroll_offsets: vec![(div, [0., wanted.unwrap_or_default()[1].min(100.)])],
                    ..Layout::default()
                }
            })));
        // Unscrolled reads stay 0 without forcing style or layout.
        assert_eq!(
            page.eval("[el.scrollTop, el.scrollLeft, window.scrollY, window.scrollX].join(' ')"),
            "0 0 0 0"
        );
        assert_eq!(asked.get(), 0, "zero offsets skip layout");
        // Writing a non-zero offset still forces layout so clamping applies immediately.
        page.eval("el.scrollTop = 9999");
        assert_eq!(page.eval("el.scrollTop"), "100");
        assert_eq!(asked.get(), 1, "non-zero offset clamps through layout");
        // Returning to 0 restores the zero fast path across subsequent DOM mutations.
        page.eval("el.scrollTop = 0; document.body.appendChild(document.createElement('span'))");
        assert_eq!(page.eval("el.scrollTop"), "0");
        assert_eq!(asked.get(), 1, "zero offset after reset skips layout");
    });
}

#[test]
fn style_offset_parent_skips_layout_and_handles_css_rules() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let asked = Rc::new(Cell::new(0));
        let counted = Rc::clone(&asked);
        page.document.set_layout_provider(Some(Box::new(move |_| {
            counted.set(counted.get() + 1);
            Layout::default()
        })));
        page.document.set_style_offset_parent(true);
        page.eval(
            r#"
            document.documentElement.id = 'html';
            document.body.id = 'body';
            document.body.innerHTML = `
              <div id="rel" style="position:relative">
                <div id="plain"><span id="in-rel">x</span></div>
                <div id="gone" style="display:none"><div id="under-gone"></div></div>
                <div id="contents" style="display:contents;position:relative"><div id="under-contents"></div></div>
                <div id="fix-vp" style="position:fixed"></div>
              </div>
              <div id="tx" style="transform:translate(1px,2px)">
                <div id="rel-in-tx" style="position:relative">
                  <div id="fix-tx" style="position:fixed"></div>
                </div>
              </div>
              <div id="flex" style="display:flex">
                <span id="flex-item" style="position:relative"><b id="in-flex-item"></b></span>
              </div>
              <table id="tbl"><tbody id="tb"><tr id="tr"><td id="td"><div id="in-td"></div><div id="abs-in-td" style="position:absolute"></div></td></tr></tbody></table>
            `;
            window.detached = document.createElement('div');
            window.op = (id) => {
              const p = document.getElementById(id).offsetParent;
              return p ? p.id : 'null';
            };
            "#,
        );
        assert_eq!(page.eval("op('html')"), "null");
        assert_eq!(page.eval("op('body')"), "null");
        assert_eq!(page.eval("String(detached.offsetParent)"), "null");
        assert_eq!(page.eval("op('in-rel')"), "rel");
        assert_eq!(page.eval("op('gone')"), "null");
        assert_eq!(page.eval("op('under-gone')"), "null");
        assert_eq!(page.eval("op('contents')"), "null");
        assert_eq!(page.eval("op('under-contents')"), "rel");
        assert_eq!(page.eval("op('fix-vp')"), "null");
        assert_eq!(page.eval("op('fix-tx')"), "tx");
        assert_eq!(page.eval("op('in-flex-item')"), "flex-item");
        assert_eq!(page.eval("op('in-td')"), "td");
        assert_eq!(page.eval("op('td')"), "tbl");
        assert_eq!(page.eval("op('tr')"), "tbl");
        assert_eq!(page.eval("op('abs-in-td')"), "body");
        // Dynamic style changes take effect immediately without forcing layout.
        page.eval("document.getElementById('gone').style.display = 'block'");
        assert_eq!(page.eval("op('under-gone')"), "rel");
        page.eval("document.getElementById('rel').style.position = 'static'");
        assert_eq!(page.eval("op('under-gone')"), "body");
        assert_eq!(asked.get(), 0, "offsetParent never forces layout");
    });
}

#[test]
fn style_offset_parent_reuses_clean_cache_and_tracks_invalidation() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        let asked = Rc::new(Cell::new(0));
        let counted = Rc::clone(&asked);
        page.document.set_layout_provider(Some(Box::new(move |_| {
            counted.set(counted.get() + 1);
            Layout::default()
        })));
        page.document.set_style_offset_parent(true);
        page.document.set_stylesheet(
            "test",
            "
            body { --pos: relative; }
            body.static-var { --pos: static; }
            #var-host { position: var(--pos); }
            .wrap:has(.mark) { position: relative; }
            .box:empty { display: none; }
            .prev.on + .next { position: relative; }
            html.big { font-size: 20px; }
            html.big #rem-holder { transform: translateX(1rem); }
            ",
        );
        page.eval(
            r#"
            document.body.id = 'body';
            document.body.innerHTML = `
              <div id="var-host"><div id="var-child"></div></div>
              <div id="wrap" class="wrap"><div id="wrap-child"></div></div>
              <div id="ebox" class="box">hi</div>
              <div id="prev" class="prev"></div><div id="next" class="next"><div id="next-child"></div></div>
              <div id="rem-holder"><div id="rem-fix" style="position:fixed"></div></div>
            `;
            window.op = (id) => {
              const p = document.getElementById(id).offsetParent;
              return p ? p.id : 'null';
            };
            "#,
        );
        // Populate the cached Computed styles before mutating.
        page.document.update();
        assert_eq!(page.eval("op('var-child')"), "var-host");

        // Appending a sibling under body marks body Touch::Children; clean prefix still resolves var(--pos).
        page.eval("const extra = document.createElement('div'); extra.id = 'extra'; document.getElementById('var-host').appendChild(extra);");
        assert_eq!(page.eval("op('extra')"), "var-host");

        // Changing body's class invalidates body and recomputes var(--pos) without layout.
        page.eval("document.body.classList.add('static-var')");
        assert_eq!(page.eval("op('var-child')"), "body");
        page.document.update();
        page.eval("document.body.classList.remove('static-var')");
        assert_eq!(page.eval("op('var-child')"), "var-host");
        page.document.update();

        // :has() subject invalidation on an ancestor.
        assert_eq!(page.eval("op('wrap-child')"), "body");
        page.eval("const m = document.createElement('span'); m.className = 'mark'; document.getElementById('wrap').appendChild(m);");
        assert_eq!(page.eval("op('wrap-child')"), "wrap");
        page.document.update();
        page.eval("document.querySelector('#wrap .mark').remove()");
        assert_eq!(page.eval("op('wrap-child')"), "body");
        page.document.update();

        // :empty invalidation when a child text node mutates (without touching .box directly).
        assert_eq!(page.eval("op('ebox')"), "body");
        page.eval("document.getElementById('ebox').firstChild.data = ''");
        assert_eq!(page.eval("op('ebox')"), "null");
        page.document.update();
        page.eval("document.getElementById('ebox').firstChild.data = 'x'");
        assert_eq!(page.eval("op('ebox')"), "body");
        page.document.update();

        // Sibling combinator invalidation (.prev.on + .next).
        assert_eq!(page.eval("op('next-child')"), "body");
        page.eval("document.getElementById('prev').classList.add('on')");
        assert_eq!(page.eval("op('next-child')"), "next");
        page.document.update();

        // Root element class/font-size change invalidates html and downstream rules.
        assert_eq!(page.eval("op('rem-fix')"), "null");
        page.eval("document.documentElement.classList.add('big')");
        assert_eq!(page.eval("op('rem-fix')"), "rem-holder");

        assert_eq!(asked.get(), 0, "offsetParent never forces layout");
    });
}

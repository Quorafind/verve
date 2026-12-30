//! `MutationObserver` hearing what a script changed, as the DOM records it, in a microtask;
//! `ResizeObserver` and `IntersectionObserver` driven by the boxes the drawer reports.

use crate::common::{Page, on_page};
use verve_dom::{Options, Rect};

#[test]
fn review_mutation_recipients_are_frozen_before_delivery() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        assert_eq!(page.eval(r#"
            (() => {
                const root = document.createElement('div');
                const inside = document.createElement('i'), outside = document.createElement('b');
                root.appendChild(inside);
                const observer = new MutationObserver(() => {});
                observer.observe(root, {subtree: true, attributes: true, attributeOldValue: true});
                inside.setAttribute('x', '1');
                inside.remove();
                inside.setAttribute('transient', '2');
                outside.setAttribute('y', '1');
                root.appendChild(outside);
                const late = new MutationObserver(() => {});
                late.observe(outside, {attributes: true});
                const result = observer.takeRecords().map(r => r.attributeName).join(',') + '|' + late.takeRecords().length;
                observer.disconnect(); late.disconnect();
                return result;
            })()
        "#), "x,transient|0");
    });
}

#[test]
fn a_mutation_observer_hears_child_lists_attributes_and_text() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            r#"
            document.body.innerHTML = '<div id="box"><p id="a">one</p></div><div id="elsewhere"></div>';
            globalThis.heard = [];
            const describe = (r) => {
                const nodes = (list) => [...list].map(n => n.nodeName).join('+');
                switch (r.type) {
                    case 'childList': return 'list ' + r.target.id + ' +' + nodes(r.addedNodes) + ' -' + nodes(r.removedNodes) + ' after ' + (r.previousSibling && r.previousSibling.id);
                    case 'attributes': return 'attr ' + r.target.id + ' ' + r.attributeName + ' was ' + r.oldValue;
                    default: return 'text ' + r.target.parentNode.id + ' was ' + r.oldValue;
                }
            };
            globalThis.observer = new MutationObserver((records, self) => {
                heard.push(records.map(describe).join('; ') + (self === observer ? '' : ' ?'));
            });
            observer.observe(document.getElementById('box'), { childList: true, subtree: true, attributes: true, attributeOldValue: true, characterData: true, characterDataOldValue: true, attributeFilter: ['class', 'title'] });
            const box = document.getElementById('box');
            const b = document.createElement('p');
            b.id = 'b';
            box.appendChild(b);
            document.getElementById('a').className = 'x';
            document.getElementById('a').setAttribute('data-ignored', '1');
            document.getElementById('a').firstChild.data = 'uno';
            document.getElementById('elsewhere').title = 'not watched';
            heard.push('sync ' + heard.length);
            "#,
        );
        page.runtime.run_microtasks();
        assert_eq!(
            page.eval("heard.join(' | ')"),
            "sync 0 | list box +P - after a; attr a class was null; text a was one"
        );
        // What is recorded and not yet heard is `takeRecords`'s; a disconnected observer hears
        // nothing more.
        page.eval("heard.length = 0; document.getElementById('b').remove(); globalThis.taken = observer.takeRecords().length; observer.disconnect(); document.getElementById('a').className = 'y'");
        page.runtime.run_microtasks();
        assert_eq!(page.eval("taken + ' ' + heard.length"), "1 0");
        assert_eq!(page.console(), "");
    });
}

#[test]
fn resize_and_intersection_observers_follow_the_painted_boxes() {
    on_page(|| {
        let mut page = Page::new(Options {
            viewport: (800., 600.),
            ..Options::default()
        });
        page.eval(
            r#"
            document.body.innerHTML = '<div id="panel"></div><div id="below"></div>';
            globalThis.sizes = [];
            globalThis.sights = [];
            new ResizeObserver((entries) => {
                for (const e of entries) sizes.push(e.target.id + ' ' + e.contentRect.width + 'x' + e.contentRect.height + ' ' + e.borderBoxSize[0].inlineSize);
            }).observe(document.getElementById('panel'));
            const io = new IntersectionObserver((entries) => {
                for (const e of entries) sights.push(e.target.id + ' ' + e.isIntersecting + ' ' + e.intersectionRatio);
            });
            io.observe(document.getElementById('panel'));
            io.observe(document.getElementById('below'));
            "#,
        );
        let panel = page.find("#panel");
        let below = page.find("#below");
        // Painted: each heard.
        page.document.set_layout(
            &mut page.runtime,
            [
                (panel, Rect::new(0., 0., 200., 100.)),
                (below, Rect::new(0., 700., 100., 100.)),
            ],
        );
        assert_eq!(page.eval("sizes.join(',')"), "panel 200x100 200");
        assert_eq!(page.eval("sights.join(',')"), "panel true 1,below false 0");
        // Painted the same: nothing new. Then bigger, and scrolled half into sight.
        page.document.set_layout(
            &mut page.runtime,
            [
                (panel, Rect::new(0., 0., 200., 100.)),
                (below, Rect::new(0., 700., 100., 100.)),
            ],
        );
        page.document.set_layout(
            &mut page.runtime,
            [
                (panel, Rect::new(0., 0., 300., 120.)),
                (below, Rect::new(0., 550., 100., 100.)),
            ],
        );
        assert_eq!(
            page.eval("sizes.join(',')"),
            "panel 200x100 200,panel 300x120 300"
        );
        assert_eq!(
            page.eval("sights.join(',')"),
            "panel true 1,below false 0,below true 0.5"
        );
        // getBoundingClientRect reads the same boxes.
        assert_eq!(
            page.eval("document.getElementById('below').getBoundingClientRect().top"),
            "550"
        );
        assert_eq!(page.console(), "");
    });
}

#[test]
fn resize_observer_reports_initial_box_after_existing_layout() {
    on_page(|| {
        let mut page = Page::new(Options {
            viewport: (800., 600.),
            ..Options::default()
        });
        page.eval("document.body.innerHTML = '<div id=\"carousel\"></div>';");
        let carousel = page.find("#carousel");
        // Layout is already known before JS attaches ResizeObserver.
        page.document.set_layout(
            &mut page.runtime,
            [(carousel, Rect::new(0., 0., 500., 280.))],
        );
        page.eval(
            r#"
            globalThis.seen = [];
            new ResizeObserver((entries) => {
                for (const e of entries) seen.push(e.contentRect.width + 'x' + e.contentRect.height);
            }).observe(document.getElementById('carousel'));
            "#,
        );
        page.document.deliver_layout(&mut page.runtime);
        assert_eq!(page.eval("seen.join(',')"), "500x280");
        // A second tick with no geometry change does not re-fire.
        page.document.deliver_layout(&mut page.runtime);
        assert_eq!(page.eval("seen.join(',')"), "500x280");
    });
}

#[test]
fn resize_observer_keeps_registration_order_across_sparse_changes_and_reobserve() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            r#"
            const batches = [];
            const ro = new ResizeObserver(entries => {
                batches.push(entries.map(e => e.target.id + ':' + e.contentRect.width).join(','));
                if (batches.length === 1) {
                    ro.unobserve(items[7]);
                    ro.observe(items[7]);
                }
            });
            const items = Array.from({length: 512}, (_, i) => {
                const item = document.createElement('div');
                item.id = 'n' + i;
                document.body.appendChild(item);
                ro.observe(item);
                return item;
            });
            "#,
        );
        let nodes = {
            let dom = page.document.dom();
            dom.children(dom.body).to_vec()
        };
        // 首次采样仅两个非零目标。回调重新注册 n7 后，它在下一次采样排到最后。
        page.document.set_layout(
            &mut page.runtime,
            [
                (nodes[7], Rect::new(0., 0., 10., 10.)),
                (nodes[511], Rect::new(0., 0., 20., 10.)),
            ],
        );
        assert_eq!(page.eval("batches.join('|')"), "n7:10,n511:20");
        page.document.deliver_layout(&mut page.runtime);
        for x in 1..=8 {
            page.document.update_layout(
                &mut page.runtime,
                [(nodes[511], Rect::new(x as f32, 0., 20., 10.))],
            );
        }
        assert_eq!(page.eval("batches.join('|')"), "n7:10,n511:20|n7:10");
        page.document.update_layout(
            &mut page.runtime,
            [
                (nodes[7], Rect::new(0., 0., 15., 10.)),
                (nodes[511], Rect::new(0., 0., 30., 10.)),
                (nodes[128], Rect::new(0., 0., 5., 10.)),
            ],
        );
        assert_eq!(page.eval("batches[2]"), "n128:5,n511:30,n7:15");
        page.eval("ro.disconnect(); ro.observe(items[128]);");
        page.document.deliver_layout(&mut page.runtime);
        assert_eq!(page.eval("batches.slice(3).join('|')"), "n128:5");
        assert_eq!(page.console(), "");
    });
}

#[test]
fn document_root_tracks_the_viewport_instead_of_all_descendant_boxes() {
    on_page(|| {
        let mut page = Page::new(Options {
            viewport: (800., 600.),
            ..Options::default()
        });
        page.eval(
            r#"
            document.body.innerHTML = '<main></main><div id="end"></div>';
            const end = document.getElementById('end');
            const hits = [[], []];
            const observers = [document, null].map((root, index) => {
                const io = new IntersectionObserver(([e]) => {
                    const b = e.rootBounds;
                    hits[index].push([e.isIntersecting, b.y, b.width, b.height].join('/'));
                }, { root, rootMargin: '0px 0px 600px 0px' });
                io.observe(end);
                return io;
            });
            "#,
        );
        let body = page.find("main");
        let end = page.find("#end");
        // 未滚动时不能把页尾当成可见。滚动到预取区再移出时各通知一次。
        for offset in [0., 3801., 3802., 0.] {
            page.document.set_layout(
                &mut page.runtime,
                [
                    (body, Rect::new(0., -offset, 800., 5000.)),
                    (end, Rect::new(0., 5000. - offset, 800., 10.)),
                ],
            );
        }
        assert_eq!(page.eval("observers[0].root === document"), "true");
        assert_eq!(
            page.eval("hits[0].join(',')"),
            "false/0/800/1200,true/0/800/1200,false/0/800/1200"
        );
        assert_eq!(page.eval("hits[0].join() === hits[1].join()"), "true");
        assert_eq!(page.console(), "");
    });
}

#[test]
fn intersection_sampling_tracks_targets_shifted_by_a_reentrant_getter() {
    on_page(|| {
        let mut page = Page::new(Options {
            viewport: (800., 600.),
            ..Options::default()
        });
        page.eval(
            r#"
            document.body.innerHTML = '<div id="a"></div><div id="b"></div>';
            const a = document.getElementById('a'), b = document.getElementById('b');
            const hits = [];
            const io = new IntersectionObserver(entries => {
                for (const e of entries) if (e.target === b) hits.push(e.isIntersecting);
            });
            io.observe(a);
            io.observe(b);
            Object.defineProperty(io, 'thresholds', {
                get() { io.unobserve(a); return [0]; }
            });
            "#,
        );
        let a = page.find("#a");
        let b = page.find("#b");
        // 读取配置时 a 被移除，b 的采样结果仍应写回 b，而不是旧索引。
        page.document.set_layout(
            &mut page.runtime,
            [
                (a, Rect::new(0., 0., 10., 10.)),
                (b, Rect::new(0., 700., 10., 10.)),
            ],
        );
        page.document.deliver_layout(&mut page.runtime);
        assert_eq!(page.eval("hits.join()"), "false");
        page.document
            .update_layout(&mut page.runtime, [(b, Rect::new(0., 0., 10., 10.))]);
        assert_eq!(page.eval("hits.join()"), "false,true");
        assert_eq!(page.console(), "");
    });
}

#[test]
fn layout_sampling_survives_observer_removal_in_getter_and_callback() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(r#"document.body.innerHTML = '<div id="a"></div><div id="b"></div>';"#);
        let a = page.find("#a");
        let b = page.find("#b");
        page.document.set_layout(
            &mut page.runtime,
            [
                (a, Rect::new(0., 0., 10., 10.)),
                (b, Rect::new(0., 0., 20., 20.)),
            ],
        );
        page.eval(
            r#"
            const order = [], a = document.getElementById('a'), b = document.getElementById('b');
            const removed = new IntersectionObserver(() => order.push('removed'));
            removed.observe(a);
            const first = new IntersectionObserver(entries => {
                order.push('first:' + entries.map(e => e.target.id).join(''));
                first.disconnect();
                Promise.resolve().then(() => order.push('microtask'));
            });
            first.observe(b);
            first.observe(a);
            Object.defineProperty(first, 'thresholds', {
                get() { removed.disconnect(); return [0]; }
            });
            new IntersectionObserver(entries => {
                order.push('next:' + entries.map(e => e.target.id).join(''));
            }).observe(a);
            const size = new ResizeObserver(entries => {
                order.push('size:' + entries.map(e => e.contentRect.width).join('/'));
            });
            size.observe(a);
            size.observe(b);
            new ResizeObserver(entries => {
                order.push('last:' + entries.map(e => e.target.id).join(''));
            }).observe(b);
            "#,
        );
        // 采样期间移除第一个观察者，回调期间再移除第二个。写回和派发都须按 id 复核。
        page.document.trace_resume_layout(&mut page.runtime);
        page.document.deliver_layout(&mut page.runtime);
        assert_eq!(
            page.eval("order.join(',')"),
            "first:ba,next:a,size:10/20,last:b,microtask"
        );
        page.document
            .update_layout(&mut page.runtime, [(a, Rect::new(0., 0., 30., 10.))]);
        assert_eq!(page.eval("order.slice(-1).join()"), "size:30");
        assert_eq!(page.console(), "");
    });
}

#[test]
fn intersection_observer_honors_root_margin_and_thresholds() {
    on_page(|| {
        let mut page = Page::new(Options {
            viewport: (800., 600.),
            ..Options::default()
        });
        page.eval(
            r#"
            document.body.innerHTML = '<div id="card"></div>';
            globalThis.hits = [];
            new IntersectionObserver((entries) => {
                for (const e of entries) hits.push(e.isIntersecting + ':' + Math.round(e.intersectionRatio * 100));
            }, { rootMargin: '50px 0px', threshold: [0, 0.5, 1] }).observe(document.getElementById('card'));
            "#,
        );
        let card = page.find("#card");
        // 620..720 is outside [0, 600] but intersects [-50, 650] by 30px (ratio 0.30).
        page.document
            .set_layout(&mut page.runtime, [(card, Rect::new(0., 620., 100., 100.))]);
        // Moving to 610..710 stays in (0, 0.5) band (ratio 0.40) -> no extra notification.
        page.document
            .set_layout(&mut page.runtime, [(card, Rect::new(0., 610., 100., 100.))]);
        // Moving to 590..690 crosses 0.5 threshold (ratio 0.60) -> fires again.
        page.document
            .set_layout(&mut page.runtime, [(card, Rect::new(0., 590., 100., 100.))]);
        // Fully inside [-50, 650] crosses 1.0 threshold -> fires again.
        page.document
            .set_layout(&mut page.runtime, [(card, Rect::new(0., 500., 100., 100.))]);
        assert_eq!(page.eval("hits.join(',')"), "true:30,true:60,true:100");
    });
}

#[test]
fn intersection_observer_entry_exposes_webidl_prototype_getters() {
    on_page(|| {
        let mut page = Page::new(Options {
            viewport: (800., 600.),
            ..Options::default()
        });
        // Polyfills feature-detect `"intersectionRatio" in IntersectionObserverEntry.prototype`.
        assert_eq!(
            page.eval(
                r#"
                const proto = IntersectionObserverEntry.prototype;
                const keys = [
                    'time', 'rootBounds', 'boundingClientRect', 'intersectionRect',
                    'isIntersecting', 'intersectionRatio', 'target'
                ];
                const allGetters = keys.every(k => {
                    const d = Object.getOwnPropertyDescriptor(proto, k);
                    return k in proto && d && typeof d.get === 'function' && d.set === undefined;
                });
                let threw = false;
                try { Object.getOwnPropertyDescriptor(proto, 'intersectionRatio').get.call({}); }
                catch (e) { threw = e instanceof TypeError; }
                `${allGetters}|${threw}`
                "#
            ),
            "true|true"
        );
    });
}

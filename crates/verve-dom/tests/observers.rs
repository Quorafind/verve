//! `MutationObserver` hearing what a script changed, as the DOM records it, in a microtask;
//! `ResizeObserver` and `IntersectionObserver` driven by the boxes the drawer reports.

mod common;

use common::{Page, on_page};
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

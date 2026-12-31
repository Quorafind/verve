fn on_big_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(16 << 20)
        .spawn(f)
        .expect("spawn test thread")
        .join()
        .expect("test thread panicked");
}

#[test]
fn a_snapshot_crosses_threads() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<super::Snapshot>();
    send_sync::<super::Changes>();
}

#[test]
fn hibernation_keeps_detached_nodes_until_the_last_strong_reference_is_gone() {
    on_big_stack(|| {
        let mut runtime = verve::Runtime::new();
        let doc = crate::install(&mut runtime, crate::Options::default()).expect("install dom");
        runtime
            .eval(
                r#"
                    document.body.innerHTML = '<div><span>a</span><span>b</span></div>';
                    globalThis.list = document.querySelectorAll('span');
                    globalThis.kept = list[0];
                    kept.draft = '未保存';
                    globalThis.weak = new WeakRef(kept);
                    kept.parentNode.remove();
                    "#,
            )
            .expect("detach draft");
        doc.release_transient_caches(&mut runtime);
        let live = runtime
            .eval("weak.deref() === kept && kept.draft === '未保存' && list[1].textContent === 'b'")
            .expect("read detached draft");
        assert_eq!(verve::print(&live), "true");
        runtime
            .eval("delete globalThis.kept; delete globalThis.list;")
            .expect("drop strong references");
        doc.release_transient_caches(&mut runtime);
        let dead = runtime
            .eval("weak.deref() === undefined")
            .expect("read weak");
        assert_eq!(verve::print(&dead), "true");
    });
}

#[test]
fn idle_release_preserves_selectors_styles_and_live_nodes() {
    on_big_stack(|| {
        let mut runtime = verve::Runtime::new();
        let doc = crate::install(&mut runtime, crate::Options::default()).expect("install dom");
        runtime
            .eval(
                r#"
                    document.body.innerHTML = '<div class="card" style="width:var(--w)"></div>';
                    document.body.style.setProperty('--w', '17px');
                    window.keptNode = document.querySelector('body > .card');
                    window.keptStyle = getComputedStyle(keptNode);
                    "#,
            )
            .expect("create live node and style");
        let old = doc.snapshot();
        let selector = "body > .card";
        let node = old.dom.query(old.dom.document, selector).expect("card");
        let held = crate::dom::parse_selector_cached(selector).expect("parse selector");
        assert_eq!(old.styles.get(node, "width"), Some("17px"));

        let before = runtime.context().heap().stats().full_collections;
        doc.release_transient_caches(&mut runtime);
        let delta = runtime.context().heap().stats().full_collections - before;
        assert!((1..=2).contains(&delta), "休眠时完整 GC 次数为 {delta}");
        doc.release_transient_caches(&mut runtime);
        let rebuilt = crate::dom::parse_selector_cached(selector).expect("reparse selector");
        assert!(!std::sync::Arc::ptr_eq(&held, &rebuilt));
        assert_eq!(held.select(&doc.dom(), [node], None, true), vec![node]);
        assert_eq!(doc.computed().get(node, "width"), Some("17px"));
        let result = runtime
                .eval(
                    r#"
                    document.body.style.setProperty('--w', '23px');
                    [keptNode === document.querySelector('body > .card'), keptStyle.width].join('/');
                    "#,
                )
                .expect("reuse node and update style");
        assert_eq!(verve::print(&result), "true/23px");
        assert_eq!(old.styles.get(node, "width"), Some("17px"));
    });
}

#[test]
fn clean_layout_after_hibernation_does_not_rebuild_the_selector_index() {
    on_big_stack(|| {
        let mut runtime = verve::Runtime::new();
        let doc = crate::install(&mut runtime, crate::Options::default()).expect("install dom");
        runtime
            .eval("document.head.innerHTML = '<style>body {width:17px}</style>'")
            .expect("stylesheet");
        let calls = std::rc::Rc::new(std::cell::Cell::new(0));
        let measured = calls.clone();
        doc.set_layout_provider(Some(Box::new(move |_| {
            measured.set(measured.get() + 1);
            crate::Layout::default()
        })));
        doc.ensure_layout();
        let before = doc.update().snapshot;
        let body = before.dom.query(before.dom.document, "body").expect("body");
        assert_eq!(before.styles.get(body, "width"), Some("17px"));
        assert!(doc.state.borrow().styler.is_some());

        doc.set_visibility(&mut runtime, true);
        doc.forget_layout();
        doc.release_transient_caches(&mut runtime);
        assert!(doc.state.borrow().styler.is_none());
        doc.set_visibility(&mut runtime, false);
        doc.ensure_layout();
        doc.ensure_layout();
        assert_eq!(calls.get(), 2, "initial layout and one rebuild");
        assert_eq!(
            doc.update().snapshot.styles.get(body, "width"),
            Some("17px")
        );
        assert!(doc.state.borrow().styler.is_none());
    });
}

#[test]
fn stylesheet_and_dom_edits_after_hibernation_rebuild_the_selector_index() {
    on_big_stack(|| {
        let mut runtime = verve::Runtime::new();
        let doc = crate::install(&mut runtime, crate::Options::default()).expect("install dom");
        runtime
            .eval("document.head.innerHTML = '<style>body {width:17px} .wide {width:45px}</style>'")
            .expect("stylesheet");
        let before = doc.update().snapshot;
        let body = before.dom.query(before.dom.document, "body").expect("body");
        doc.set_visibility(&mut runtime, true);
        doc.release_transient_caches(&mut runtime);
        // CSSOM 的修改没有替换 <style> 文本，仍必须在判断级联是否过期前读取。
        runtime
            .eval("document.head.firstChild.sheet.insertRule('body {width:32px}', 2)")
            .expect("insert rule");
        let changed = doc.update().snapshot;
        assert_eq!(changed.styles.get(body, "width"), Some("32px"));
        assert!(doc.state.borrow().styler.is_some());
        assert!(doc.restyle_disagreements().is_empty());

        doc.release_transient_caches(&mut runtime);
        runtime
            .eval("document.body.className = 'wide'")
            .expect("change class");
        doc.set_visibility(&mut runtime, false);
        assert_eq!(
            doc.update().snapshot.styles.get(body, "width"),
            Some("45px")
        );
        assert!(doc.restyle_disagreements().is_empty());
        assert_eq!(before.styles.get(body, "width"), Some("17px"));
    });
}

#[test]
fn viewport_scale_updates_script_media_and_snapshot_without_spurious_resize() {
    on_big_stack(|| {
        let mut runtime = verve::Runtime::new();
        let doc = crate::install(&mut runtime, crate::Options::default()).expect("install dom");
        doc.set_viewport(&mut runtime, 640., 480.);
        runtime
                .eval(
                    r#"
                    document.head.innerHTML = '<style>body {width:10px} @media (min-resolution:144dpi) { body {width:20px} }</style>';
                    window.query = matchMedia('(resolution: 1dppx)');
                    window.events = [];
                    query.addEventListener('change', e => events.push('media:' + e.matches));
                    addEventListener('resize', () => events.push('size:' + innerWidth + '@' + devicePixelRatio));
                    "#,
                )
                .expect("watch viewport");
        let values = |runtime: &mut verve::Runtime| {
            verve::print(
                    &runtime
                        .eval("[devicePixelRatio,query.matches,getComputedStyle(document.body).width,events.join(',')].join('/')")
                        .expect("read viewport"),
                )
        };
        assert_eq!(values(&mut runtime), "1/true/10px/");
        doc.set_viewport_with_scale(&mut runtime, 640., 480., 1.5);
        doc.set_viewport_with_scale(&mut runtime, 640., 480., 1.5);
        doc.set_viewport_with_scale(&mut runtime, 640., 480., f32::NAN);
        assert_eq!(values(&mut runtime), "1.5/false/20px/media:false");
        let snapshot = doc.snapshot();
        assert_eq!(snapshot.device_pixel_ratio, 1.5);
        assert_eq!(snapshot.viewport, (640., 480.));
        doc.set_viewport(&mut runtime, 720., 480.);
        doc.set_viewport_with_scale(&mut runtime, 800., 600., 1.);
        assert_eq!(
            values(&mut runtime),
            "1/true/10px/media:false,size:720@1.5,size:800@1,media:true"
        );
    });
}

#[test]
fn viewport_units_keep_the_index_until_rules_change() {
    on_big_stack(|| {
        let mut runtime = verve::Runtime::new();
        let doc = crate::install(&mut runtime, crate::Options::default()).expect("install dom");
        runtime
                .eval(
                    r#"document.head.innerHTML = '<style>body {width:50vw;height:10vh} @media (max-width:700px) { @media (max-height:600px) { body {width:25vw} } }</style>';"#,
                )
                .expect("stylesheet");
        let index = || {
            doc.update();
            std::rc::Rc::as_ptr(&doc.state.borrow_mut().styler())
        };
        let sizes = |runtime: &mut verve::Runtime| {
            verve::print(&runtime.eval("getComputedStyle(document.body).width + '/' + getComputedStyle(document.body).height").expect("sizes"))
        };
        let first = index();
        doc.set_viewport(&mut runtime, 980., 750.);
        assert_eq!(sizes(&mut runtime), "490px/75px");
        assert_eq!(first, index(), "same media, same selector index");
        // 内层高度条件此时仍被外层宽度挡住。之后第一次同时匹配时必须重建。
        doc.set_viewport(&mut runtime, 900., 500.);
        assert_eq!(sizes(&mut runtime), "450px/50px");
        doc.set_viewport(&mut runtime, 600., 500.);
        assert_eq!(sizes(&mut runtime), "150px/50px");
        assert!(doc.restyle_disagreements().is_empty());
        runtime
            .eval("document.head.firstChild.sheet.insertRule('body {height:35vh !important}',0)")
            .expect("change stylesheet");
        doc.set_viewport(&mut runtime, 580., 400.);
        assert_eq!(sizes(&mut runtime), "145px/140px");
        // 持有旧索引时不能在原位改变其环境。
        let held = doc.state.borrow_mut().styler();
        doc.set_viewport(&mut runtime, 560., 420.);
        assert_eq!(sizes(&mut runtime), "140px/147px");
        assert_ne!(std::rc::Rc::as_ptr(&held), index());
        assert!(doc.restyle_disagreements().is_empty());
    });
}

#[test]
fn viewport_restyle_media_targets_ids_classes_and_new_elements() {
    on_big_stack(|| {
        let mut runtime = verve::Runtime::new();
        let doc = crate::install(&mut runtime, crate::Options::default()).expect("install dom");
        runtime
                .eval(
                    r#"
                    document.head.innerHTML = '<style>#panel {font-size:14px} .tile {width:80px} @media (max-width:700px) { #panel {font-size:22px} .tile {width:42px} }</style>';
                    document.body.innerHTML = '<div id="panel"><span></span></div><div class="tile"></div><aside></aside>';
                    "#,
                )
                .expect("fixture");
        let sizes = |runtime: &mut verve::Runtime| {
            verve::print(&runtime.eval(
                    "getComputedStyle(document.querySelector('span')).fontSize + '/' + getComputedStyle(document.querySelector('.tile')).width"
                ).expect("inherited font size and width"))
        };
        doc.set_viewport(&mut runtime, 900., 600.);
        doc.update();
        assert_eq!(sizes(&mut runtime), "14px/80px");
        doc.set_viewport(&mut runtime, 600., 600.);
        assert!(!doc.update().changes.restyled_all);
        assert_eq!(sizes(&mut runtime), "22px/42px");
        assert!(doc.restyle_disagreements().is_empty());

        runtime
            .eval("document.body.appendChild(document.createElement('div')).className = 'tile'")
            .expect("insert tile");
        doc.update();
        let last = |runtime: &mut verve::Runtime| {
            verve::print(
                &runtime
                    .eval("getComputedStyle(document.body.lastElementChild).width")
                    .expect("new tile"),
            )
        };
        assert_eq!(last(&mut runtime), "42px");
        assert!(doc.restyle_disagreements().is_empty());
        doc.set_viewport(&mut runtime, 900., 600.);
        assert!(!doc.update().changes.restyled_all);
        assert_eq!(sizes(&mut runtime), "14px/80px");
        assert_eq!(last(&mut runtime), "80px");
        assert!(doc.restyle_disagreements().is_empty());
    });
}

#[test]
fn viewport_restyle_media_removes_pseudo_and_handles_pending_ancestor_change() {
    on_big_stack(|| {
        let mut runtime = verve::Runtime::new();
        let doc = crate::install(&mut runtime, crate::Options::default()).expect("install dom");
        runtime
                .eval(
                    r#"
                    document.head.innerHTML = '<style>.tile {width:80px} @media (max-width:700px) { .parent .tile {width:42px} } @media (max-width:500px) { .parent::before {content:"label"} }</style>';
                    document.body.className = 'parent';
                    document.body.innerHTML = '<div class="tile"></div>';
                    "#,
                )
                .expect("fixture");
        let body = doc.state.borrow().dom.body;
        let has_before = || {
            doc.view
                .borrow()
                .computed
                .cascaded_pseudo(body, crate::css::PseudoElement::Before)
                .is_some()
        };
        doc.set_viewport(&mut runtime, 400., 600.);
        doc.update();
        assert!(has_before());
        doc.set_viewport(&mut runtime, 600., 600.);
        doc.update();
        assert!(!has_before());
        assert!(doc.restyle_disagreements().is_empty());
        let width = |runtime: &mut verve::Runtime| {
            verve::print(
                &runtime
                    .eval("getComputedStyle(document.querySelector('.tile')).width")
                    .expect("tile width"),
            )
        };
        assert_eq!(width(&mut runtime), "42px");
        runtime
            .eval("document.body.classList.remove('parent')")
            .expect("remove ancestor class");
        doc.set_viewport(&mut runtime, 900., 600.);
        doc.update();
        assert_eq!(width(&mut runtime), "80px");
        assert!(doc.restyle_disagreements().is_empty());
    });
}

#[test]
fn viewport_restyle_media_lazy_activation_keeps_index_and_source_order() {
    on_big_stack(|| {
        let mut runtime = verve::Runtime::new();
        let doc = crate::install(&mut runtime, crate::Options::default()).expect("install dom");
        runtime
            .eval(
                r#"
                    document.head.innerHTML = `<style>
                        .tile { width:80px; color:rgb(0, 0, 255) }
                        @media (max-width:700px) {
                            @media (max-height:500px) {
                                .tile { width:42px; color:rgb(255, 0, 0); height:12px }
                            }
                        }
                        .tile { height:30px }
                    </style>`;
                    document.body.innerHTML = '<div class="tile"></div>';
                    "#,
            )
            .expect("fixture");
        doc.set_viewport(&mut runtime, 900., 700.);
        doc.update();
        let index = || std::rc::Rc::as_ptr(&doc.state.borrow_mut().styler());
        let initial = index();
        let check = |runtime: &mut verve::Runtime, width, height, expected: &str| {
            doc.set_viewport(runtime, width, height);
            assert!(!doc.update().changes.restyled_all);
            assert_eq!(index(), initial);
            let styles = runtime
                .eval(
                    r#"Array.from(document.querySelectorAll('.tile'), tile => {
                            const s = getComputedStyle(tile);
                            return [s.width, s.height, s.color].join('/');
                        }).join('|')"#,
                )
                .expect("computed tiles");
            assert_eq!(verve::print(&styles), expected);
            assert!(doc.restyle_disagreements().is_empty());
        };
        let off = "80px/30px/rgb(0, 0, 255)";
        let on = "42px/30px/rgb(255, 0, 0)";
        check(&mut runtime, 900., 400., off);
        check(&mut runtime, 600., 400., on);
        check(&mut runtime, 600., 700., off);
        runtime
            .eval("document.body.appendChild(document.createElement('div')).className = 'tile'")
            .expect("insert while inactive");
        let both_off = format!("{off}|{off}");
        let both_on = format!("{on}|{on}");
        check(&mut runtime, 600., 700., &both_off);
        for _ in 0..2 {
            check(&mut runtime, 600., 400., &both_on);
            check(&mut runtime, 900., 400., &both_off);
        }
    });
}

#[test]
fn sweep_reclaims_detached_cssom_rules_and_unadopted_sheets() {
    on_big_stack(|| {
        let mut runtime = verve::Runtime::new();
        let doc = crate::install(&mut runtime, crate::Options::default()).expect("install dom");
        runtime
            .eval(
                r#"
                    (() => {
                        const style = document.createElement('style');
                        style.textContent = '.a { color: red; } .b { color: blue; }';
                        document.head.appendChild(style);
                        const sheet = style.sheet;
                        globalThis.keptRule = sheet.cssRules[0];
                        sheet.deleteRule(0); // kept alive by globalThis.keptRule
                        sheet.deleteRule(0); // unreachable after GC
                        const tempSheet = new CSSStyleSheet();
                        tempSheet.replaceSync('.c { width: 10px; } .d { height: 20px; }');
                    })();
                    "#,
            )
            .expect("setup cssom");

        doc.sweep(&mut runtime);
        let kept_val = runtime
            .eval("globalThis.keptRule.cssText")
            .expect("kept rule alive");
        let kept_text = verve::print(&kept_val);
        assert!(
            kept_text.contains("color: red"),
            "detached rule held by JS must remain readable: {kept_text}"
        );
        assert_eq!(
            doc.state.borrow().cssom.rule_count(),
            1,
            "only keptRule should remain"
        );
        assert_eq!(
            doc.state.borrow().cssom.sheet_count(),
            1,
            "unadopted temporary constructed sheet should be reclaimed"
        );

        runtime
            .eval("globalThis.keptRule = null;")
            .expect("drop keptRule");
        doc.sweep(&mut runtime);
        assert_eq!(
            doc.state.borrow().cssom.rule_count(),
            0,
            "detached rule must be reclaimed once JS releases its wrapper"
        );
        assert!(
            doc.state.borrow().cssom_objects.is_empty(),
            "dead weak CSSOM wrappers must be pruned"
        );
    });
}

#[cfg(feature = "canvas")]
#[test]
fn sweep_reclaims_offscreen_and_transient_canvas_objects_while_preserving_bound_paints() {
    on_big_stack(|| {
        let mut runtime = verve::Runtime::new();
        let doc = crate::install(&mut runtime, crate::Options::default()).expect("install dom");
        runtime
                .eval(
                    r#"
                    const domCanvas = document.createElement('canvas');
                    domCanvas.width = 4;
                    domCanvas.height = 4;
                    document.body.appendChild(domCanvas);
                    const domCtx = domCanvas.getContext('2d');
                    // Bind a gradient to the live DOM canvas, then drop the JS variable.
                    {
                        const bound = domCtx.createLinearGradient(0, 0, 4, 0);
                        bound.addColorStop(0, '#ff0000');
                        bound.addColorStop(1, '#ff0000');
                        domCtx.fillStyle = bound;
                        // Create an unbound gradient, pattern, Path2D, and OffscreenCanvas + bitmap.
                        const unusedGrad = domCtx.createLinearGradient(0, 0, 2, 0);
                        unusedGrad.addColorStop(0, '#00ff00');
                        const off = new OffscreenCanvas(8, 8);
                        const offCtx = off.getContext('2d');
                        offCtx.fillStyle = '#0000ff';
                        offCtx.fillRect(0, 0, 8, 8);
                        domCtx.createPattern(off, 'repeat');
                        const bmp = off.transferToImageBitmap();
                        void bmp.width;
                        new Path2D('M 0 0 L 4 4');
                    }
                    globalThis.domCtx = domCtx;
                    "#,
                )
                .expect("setup canvas");

        assert!(doc.state.borrow().canvas.canvases.len() >= 2);
        assert_eq!(doc.state.borrow().canvas.gradients.len(), 2);
        assert_eq!(doc.state.borrow().canvas.patterns.len(), 1);
        assert_eq!(doc.state.borrow().canvas.paths.len(), 1);
        assert_eq!(doc.state.borrow().canvas.bitmaps.len(), 1);

        doc.sweep(&mut runtime);

        {
            let state = doc.state.borrow();
            assert_eq!(
                state.canvas.canvases.len(),
                1,
                "unreachable OffscreenCanvas must be reclaimed while DOM canvas stays"
            );
            assert_eq!(
                state.canvas.gradients.len(),
                1,
                "gradient bound to live canvas fillStyle must survive, unused gradient reclaimed"
            );
            assert_eq!(state.canvas.patterns.len(), 0);
            assert_eq!(state.canvas.paths.len(), 0);
            assert_eq!(state.canvas.bitmaps.len(), 0);
        }

        // Drawing with the surviving bound gradient must still paint red pixels.
        let red = runtime
            .eval(
                r#"
                    globalThis.domCtx.fillRect(0, 0, 4, 4);
                    globalThis.domCtx.getImageData(0, 0, 1, 1).data[0]
                    "#,
            )
            .expect("fill with bound gradient");
        assert_eq!(verve::print(&red), "255");
    });
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "The same storage event is checked against multiple document origins"
)]
fn dispatch_storage_event_fires_trusted_storage_event_only_on_same_origin() {
    on_big_stack(|| {
        let mut runtime = verve::Runtime::new();
        let doc = crate::install(
            &mut runtime,
            crate::Options {
                url: "https://app.example.test/page".into(),
                ..crate::Options::default()
            },
        )
        .expect("install dom");
        runtime
            .eval(
                r#"
                    globalThis.seen = [];
                    window.addEventListener('storage', (e) => {
                        globalThis.seen.push({
                            type: e.type,
                            trusted: e.isTrusted,
                            bubbles: e.bubbles,
                            cancelable: e.cancelable,
                            composed: e.composed,
                            key: e.key,
                            oldValue: e.oldValue,
                            newValue: e.newValue,
                            url: e.url,
                            sameArea: e.storageArea === window.localStorage,
                            isStorageEvent: e instanceof StorageEvent,
                        });
                    });
                    "#,
            )
            .expect("attach listener");

        let same_origin =
            verve::origin::OriginValue::parse("https://app.example.test").expect("same origin");
        let other_origin =
            verve::origin::OriginValue::parse("https://other.example.test").expect("other origin");

        // Cross-origin event must be ignored.
        doc.dispatch_storage_event(
            &mut runtime,
            &other_origin,
            &crate::StorageDelta {
                key: Some("secret".into()),
                old_value: None,
                new_value: Some("nope".into()),
            },
            "https://other.example.test/",
        );
        // Same-origin event must fire with exact fields.
        doc.dispatch_storage_event(
            &mut runtime,
            &same_origin,
            &crate::StorageDelta {
                key: Some("theme".into()),
                old_value: Some("light".into()),
                new_value: Some("dark".into()),
            },
            "https://app.example.test/settings",
        );
        // Clear event delivers null key/oldValue/newValue.
        doc.dispatch_storage_event(
            &mut runtime,
            &same_origin,
            &crate::StorageDelta {
                key: None,
                old_value: None,
                new_value: None,
            },
            "https://app.example.test/reset",
        );

        let report = runtime
            .eval("JSON.stringify(globalThis.seen)")
            .expect("read seen");
        let text = verve::print(&report);
        assert!(text.contains(r#""type":"storage""#), "{text}");
        assert!(text.contains(r#""trusted":true"#), "{text}");
        assert!(text.contains(r#""bubbles":false"#), "{text}");
        assert!(text.contains(r#""cancelable":false"#), "{text}");
        assert!(text.contains(r#""composed":false"#), "{text}");
        assert!(text.contains(r#""key":"theme""#), "{text}");
        assert!(text.contains(r#""oldValue":"light""#), "{text}");
        assert!(text.contains(r#""newValue":"dark""#), "{text}");
        assert!(
            text.contains(r#""url":"https://app.example.test/settings""#),
            "{text}"
        );
        assert!(text.contains(r#""sameArea":true"#), "{text}");
        assert!(text.contains(r#""isStorageEvent":true"#), "{text}");
        assert!(
            text.contains(r#""key":null,"oldValue":null,"newValue":null"#),
            "{text}"
        );
        assert!(!text.contains("secret"), "{text}");
    });
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "One popup bridge records the OAuth message exchange, opener isolation and close"
)]
fn remote_window_proxy_supports_oauth_popup_roundtrip_noopener_and_close() {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    };

    type PostedMessage = (u64, Option<String>, Vec<u8>);

    struct MockBridge {
        next: AtomicU64,
        posted: Mutex<Vec<PostedMessage>>,
        closed: Mutex<Vec<u64>>,
    }

    impl crate::RemoteWindowBridge for MockBridge {
        fn allocate_child(&self) -> Option<u64> {
            Some(self.next.fetch_add(1, Ordering::Relaxed) + 1)
        }

        fn post_message(&self, target: u64, target_origin: Option<String>, payload: Vec<u8>) {
            self.posted
                .lock()
                .expect("lock")
                .push((target, target_origin, payload));
        }

        fn close_window(&self, target: u64) {
            self.closed.lock().expect("lock").push(target);
        }
    }

    on_big_stack(|| {
        let parent_bridge = Arc::new(MockBridge {
            next: AtomicU64::new(100),
            posted: Mutex::default(),
            closed: Mutex::default(),
        });
        let mut parent_rt = verve::Runtime::new();
        let parent_doc = crate::install(
            &mut parent_rt,
            crate::Options {
                url: "https://app.example/login".into(),
                ..crate::Options::default()
            },
        )
        .expect("install parent");
        parent_doc.set_window_bridge(Some(parent_bridge.clone()));

        // noopener must return null and emit unlinked Request::Open.
        let noop = parent_rt
            .eval("window.open('https://auth.example/a', '_blank', 'noopener,width=500')")
            .expect("noopener open");
        assert!(noop.is_null());
        let reqs = parent_doc.take_requests();
        assert!(matches!(reqs.as_slice(), [crate::Request::Open { .. }]));

        // Normal window.open returns a live RemoteWindowProxy and emits OpenLinked(handle=101).
        parent_rt
                .eval(
                    r#"
                    globalThis.popup = window.open('https://auth.example/oauth', 'oauth', 'width=500');
                    globalThis.fromPopup = [];
                    window.addEventListener('message', (e) => {
                        globalThis.fromPopup.push({
                            data: e.data,
                            origin: e.origin,
                            sameSource: e.source === globalThis.popup,
                            trusted: e.isTrusted,
                        });
                    });
                    popup.postMessage({ step: 'init' }, 'https://auth.example');
                    "#,
                )
                .expect("open and post");
        let reqs = parent_doc.take_requests();
        assert!(matches!(
            reqs.as_slice(),
            [crate::Request::OpenLinked { handle: 101, .. }]
        ));
        let posted = parent_bridge.posted.lock().expect("lock").clone();
        assert_eq!(posted.len(), 1);
        assert_eq!(posted[0].0, 101);
        assert_eq!(posted[0].1.as_deref(), Some("https://auth.example"));

        // Child popup receives opener=10, checks targetOrigin, posts back to opener, and calls window.close().
        let child_bridge = Arc::new(MockBridge {
            next: AtomicU64::new(200),
            posted: Mutex::default(),
            closed: Mutex::default(),
        });
        let mut child_rt = verve::Runtime::new();
        let child_doc = crate::install(
            &mut child_rt,
            crate::Options {
                url: "https://auth.example/oauth".into(),
                ..crate::Options::default()
            },
        )
        .expect("install child");
        child_doc.set_window_bridge(Some(child_bridge.clone()));
        child_doc.set_opener_window(&mut child_rt, Some(10));
        child_rt
                .eval(
                    r#"
                    globalThis.gotInit = null;
                    window.addEventListener('message', (e) => {
                        globalThis.gotInit = e.data.step + '@' + e.origin + ':' + (e.source === window.opener);
                        window.opener.postMessage({ token: 'ok-123' }, 'https://app.example');
                        window.close();
                    });
                    "#,
                )
                .expect("setup child");

        let app_origin = verve::origin::OriginValue::parse("https://app.example").unwrap();
        // Wrong targetOrigin must be dropped.
        child_doc.dispatch_remote_window_message(
            &mut child_rt,
            10,
            &app_origin,
            Some("https://wrong.example"),
            &posted[0].2,
        );
        assert_eq!(
            verve::print(&child_rt.eval("String(globalThis.gotInit)").unwrap()),
            "null"
        );
        // Matching targetOrigin fires and replies to opener + requests close(0).
        child_doc.dispatch_remote_window_message(
            &mut child_rt,
            10,
            &app_origin,
            posted[0].1.as_deref(),
            &posted[0].2,
        );
        assert_eq!(
            verve::print(&child_rt.eval("globalThis.gotInit").unwrap()),
            "init@https://app.example:true"
        );
        assert_eq!(*child_bridge.closed.lock().expect("lock"), vec![0]);

        // Deliver child's reply back to parent; check e.source === popup and popup.closed.
        let reply = child_bridge.posted.lock().expect("lock").clone();
        assert_eq!(reply.len(), 1);
        assert_eq!(reply[0].0, 10);
        let auth_origin = verve::origin::OriginValue::parse("https://auth.example").unwrap();
        parent_doc.dispatch_remote_window_message(
            &mut parent_rt,
            101,
            &auth_origin,
            reply[0].1.as_deref(),
            &reply[0].2,
        );
        assert_eq!(
            verve::print(&parent_rt.eval("popup.closed").unwrap()),
            "false"
        );
        parent_doc.mark_remote_window_closed(101);
        assert_eq!(
            verve::print(&parent_rt.eval("popup.closed").unwrap()),
            "true"
        );
        let got_parent = verve::print(
            &parent_rt
                .eval("JSON.stringify(globalThis.fromPopup)")
                .unwrap(),
        );
        assert!(
            got_parent.contains(r#""token":"ok-123""#)
                && got_parent.contains(r#""origin":"https://auth.example""#)
                && got_parent.contains(r#""sameSource":true"#)
                && got_parent.contains(r#""trusted":true"#),
            "{got_parent}"
        );
    });
}

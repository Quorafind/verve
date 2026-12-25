//! Web Animations Level 1 tests: `new KeyframeEffect(...)`, `KeyframeEffect.prototype.getKeyframes()`,
//! `new Animation(...)`, `Element.getAnimations()` / `Document.getAnimations()` composite ordering
//! & `{ subtree: true }`, and CSS animation/transition event lifecycle & `elapsedTime`.

use crate::common::{Page, on_page};
use verve_dom::Options;

fn page_with(sheet: &str, html: &str) -> Page {
    let mut page = Page::new(Options::default());
    page.document.set_stylesheet("test", sheet);
    page.eval(&format!("document.body.innerHTML = `{html}`;"));
    page.document.update();
    page
}

fn frames(page: &mut Page, times: &[f64]) {
    for now in times {
        page.document.frame(&mut page.runtime, *now);
    }
}

#[test]
fn keyframe_effect_constructor_get_keyframes_and_new_animation() {
    on_page(|| {
        let mut page = page_with("", "<div id=a></div><div id=b></div>");
        page.eval(
            "window.a = document.getElementById('a');
             window.b = document.getElementById('b');
             window.eff = new KeyframeEffect(
                 a,
                 [
                     { opacity: '0' },
                     { opacity: '0.4' },
                     { offset: 0.8, opacity: '0.8', easing: 'ease-in', composite: 'add' },
                     { opacity: '1' },
                 ],
                 { duration: 200, delay: 10, fill: 'both', composite: 'replace', pseudoElement: '::before' }
             );",
        );
        assert_eq!(page.eval("eff instanceof KeyframeEffect"), "true");
        assert_eq!(page.eval("eff instanceof AnimationEffect"), "true");
        assert_eq!(page.eval("eff.target === a"), "true");
        assert_eq!(page.eval("eff.pseudoElement"), "::before");
        assert_eq!(page.eval("eff.composite"), "replace");
        assert_eq!(page.eval("eff.iterationComposite"), "replace");
        assert_eq!(
            page.eval("eff.getTiming().duration + '|' + eff.getTiming().delay + '|' + eff.getTiming().fill"),
            "200|10|both"
        );
        // `getKeyframes()` preserves author `offset` (null when omitted) and computes missing offsets per §5.3.
        assert_eq!(
            page.eval("eff.getKeyframes().map(k => String(k.offset) + ':' + k.computedOffset.toFixed(1) + ':' + k.opacity + ':' + k.easing + ':' + k.composite).join('|')"),
            "null:0.0:0:linear:auto|null:0.4:0.4:linear:auto|0.8:0.8:0.8:ease-in:add|null:1.0:1:linear:auto"
        );

        // Copy constructor `new KeyframeEffect(source)` clones keyframes, target, and timing.
        page.eval("window.copy = new KeyframeEffect(eff);");
        assert_eq!(
            page.eval("copy.target === a && copy.pseudoElement === '::before'"),
            "true"
        );
        assert_eq!(page.eval("copy.getKeyframes().length"), "4");

        // Property-indexed keyframes + `cssFloat` / custom properties round-trip.
        page.eval(
            "window.idx = new KeyframeEffect(a, { opacity: [0, 0.5, 1], cssFloat: ['left', 'right'], '--x': ['1px', '9px'] }, 100);",
        );
        assert_eq!(page.eval("idx.getKeyframes().length"), "7");
        assert_eq!(
            page.eval("idx.getKeyframes().some(k => k.cssFloat === 'left') && idx.getKeyframes().some(k => k['--x'] === '9px')"),
            "true"
        );

        // Out-of-range or unsorted explicit offsets throw `TypeError`.
        assert_eq!(
            page.eval("(() => { try { new KeyframeEffect(a, [{ offset: 1.5, opacity: 1 }]); return 'ok'; } catch (e) { return e.name; } })()"),
            "TypeError"
        );
        assert_eq!(
            page.eval("(() => { try { new KeyframeEffect(a, [{ offset: 0.7, opacity: 0 }, { offset: 0.2, opacity: 1 }]); return 'ok'; } catch (e) { return e.name; } })()"),
            "TypeError"
        );

        // `new Animation(effect, document.timeline)` starts idle, then drives styles on `play()`.
        page.eval(
            "window.e2 = new KeyframeEffect(b, [{ opacity: '0' }, { opacity: '1' }], { duration: 100, easing: 'linear', fill: 'both' });
             window.anim = new Animation(e2, document.timeline);",
        );
        assert_eq!(page.eval("anim.playState"), "idle");
        assert_eq!(page.eval("anim.effect === e2"), "true");
        page.eval("anim.play();");
        assert_eq!(page.eval("anim.playState"), "running");
        frames(&mut page, &[0., 50.]);
        let half: f32 = page.eval("getComputedStyle(b).opacity").parse().unwrap();
        assert!((half - 0.5).abs() < 0.05, "got {half}");

        // `setKeyframes()` and `target` setter update the effect cleanly.
        page.eval("e2.setKeyframes([{ opacity: '0.2' }, { opacity: '0.8' }]); e2.target = a;");
        assert_eq!(page.eval("e2.target === a"), "true");
        assert_eq!(page.eval("e2.getKeyframes()[0].opacity"), "0.2");
    });
}

#[test]
fn get_animations_returns_composite_order_and_supports_subtree_and_pseudos() {
    on_page(|| {
        let mut page = page_with(
            "@keyframes k1 { from { opacity: 0 } to { opacity: 1 } }
             @keyframes k2 { from { margin-top: 0px } to { margin-top: 10px } }
             #parent { transition: margin-left 100ms linear; margin-left: 0px; }
             #parent.go { animation: k2 100ms linear, k1 100ms linear; margin-left: 50px; }
             #child { animation: k1 100ms linear; }
             #child::before { content: 'x'; animation: k2 100ms linear; }",
            "<div id=parent><div id=child></div></div>",
        );
        page.eval(
            "window.parent = document.getElementById('parent');
             window.child = document.getElementById('child');
             // Start a script animation BEFORE CSS animation and transition exist.
             window.scr = parent.animate([{ paddingLeft: '0px' }, { paddingLeft: '20px' }], { duration: 100, id: 'script1' });
             parent.className = 'go';",
        );
        // `parent.getAnimations()` must return: CSSTransition -> CSSAnimation(k2) -> CSSAnimation(k1) -> script Animation!
        assert_eq!(
            page.eval(
                "parent.getAnimations().map(a => a instanceof CSSTransition ? 'tr:' + a.transitionProperty : a instanceof CSSAnimation ? 'css:' + a.animationName : 'js:' + a.id).join('|')"
            ),
            "tr:margin-left|css:k2|css:k1|js:script1"
        );
        // `{ subtree: true }` includes child and child::before in DOM + pseudo + composite order.
        assert_eq!(
            page.eval(
                "parent.getAnimations({ subtree: true }).map(a => a instanceof CSSTransition ? 'tr:' + a.transitionProperty : a instanceof CSSAnimation ? 'css:' + a.animationName + (a.effect.pseudoElement || '') : 'js:' + a.id).join('|')"
            ),
            "tr:margin-left|css:k2|css:k1|css:k1|css:k2::before|js:script1"
        );
        // `document.getAnimations()` matches the connected subtree and excludes disconnected script animations.
        page.eval("const detached = document.createElement('div'); detached.animate([{ opacity: 0 }, { opacity: 1 }], 100);");
        assert_eq!(
            page.eval(
                "document.getAnimations().length === parent.getAnimations({ subtree: true }).length"
            ),
            "true"
        );
    });
}

#[test]
fn css_animation_and_transition_event_lifecycle_and_cancel_guards() {
    on_page(|| {
        let mut page = page_with(
            "@keyframes pulse { from { opacity: 0 } to { opacity: 1 } }
             #a { animation: pulse 100ms linear 50ms 2 forwards; }
             #t { transition: opacity 100ms linear -120ms; opacity: 1; }",
            "<div id=a></div><div id=t></div>",
        );
        page.eval(
            "window.a = document.getElementById('a');
             window.t = document.getElementById('t');
             window.alog = [];
             window.tlog = [];
             for (const ev of ['animationstart', 'animationiteration', 'animationend', 'animationcancel']) {
                 a.addEventListener(ev, e => alog.push(ev + ':' + e.animationName + ':' + e.elapsedTime));
             }
             for (const ev of ['transitionrun', 'transitionstart', 'transitionend', 'transitioncancel']) {
                 t.addEventListener(ev, e => tlog.push(ev + ':' + e.propertyName + ':' + e.elapsedTime));
             }
             // Combined duration `100ms + (-120ms) <= 0`: must NOT start a transition or fire events.
             t.style.opacity = '0';",
        );
        page.document.update();
        frames(&mut page, &[0., 20.]);
        assert_eq!(page.eval("tlog.join('|')"), "");
        assert_eq!(page.eval("alog.join('|')"), "");

        // Advance through start (t=50), iteration (t=150), end (t=250).
        frames(&mut page, &[60., 160., 260.]);
        assert_eq!(
            page.eval("alog.join('|')"),
            "animationstart:pulse:0|animationiteration:pulse:0.1|animationend:pulse:0.2"
        );

        // Removing `animation-name` AFTER an animation already finished (`fill: forwards`) must NOT fire `animationcancel`.
        page.eval("a.style.animationName = 'none';");
        page.document.update();
        frames(&mut page, &[280.]);
        assert_eq!(
            page.eval("alog.join('|')"),
            "animationstart:pulse:0|animationiteration:pulse:0.1|animationend:pulse:0.2"
        );

        // Cancelling a delayed animation BEFORE `animationstart` must NOT fire `animationcancel`.
        page.eval("alog.length = 0; a.style.animation = 'pulse 100ms linear 100ms';");
        page.document.update();
        frames(&mut page, &[300., 320.]);
        page.eval("a.style.animationName = 'none';");
        page.document.update();
        frames(&mut page, &[340.]);
        assert_eq!(page.eval("alog.join('|')"), "");
    });
}

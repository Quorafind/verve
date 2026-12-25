//! HTML Popover API tests: attribute reflection, `showPopover`/`hidePopover`/`togglePopover`,
//! `:popover-open` & `:modal` matching, top-layer stack & nesting, `beforetoggle`/`toggle`
//! events, `popovertarget` button activation, and light-dismiss on outside pointer press & Escape.

use crate::common::{Page, on_page};
use verve_dom::{Key, Options, Pointer};

#[test]
fn popover_attribute_reflection_and_validity_errors() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            "document.body.innerHTML = '<div id=none></div><div id=empty popover></div><div id=auto popover=AUTO></div><div id=manual popover=manual></div><div id=bad popover=bogus></div>';
             window.none = document.getElementById('none');
             window.empty = document.getElementById('empty');
             window.autoEl = document.getElementById('auto');
             window.manual = document.getElementById('manual');
             window.bad = document.getElementById('bad');",
        );
        assert_eq!(page.eval("none.popover === null"), "true");
        assert_eq!(page.eval("empty.popover"), "auto");
        assert_eq!(page.eval("autoEl.popover"), "auto");
        assert_eq!(page.eval("manual.popover"), "manual");
        assert_eq!(page.eval("bad.popover"), "manual");

        // Setting `popover = null` removes the attribute.
        page.eval("bad.popover = null");
        assert_eq!(page.eval("bad.hasAttribute('popover')"), "false");
        assert_eq!(page.eval("bad.popover === null"), "true");

        // Non-popover throws `NotSupportedError`; disconnected popover throws `InvalidStateError`.
        assert_eq!(
            page.eval(
                "(() => { try { none.showPopover(); return 'ok'; } catch (e) { return e.name; } })()"
            ),
            "NotSupportedError"
        );
        assert_eq!(
            page.eval(
                "(() => { try { none.hidePopover(); return 'ok'; } catch (e) { return e.name; } })()"
            ),
            "NotSupportedError"
        );
        assert_eq!(
            page.eval(
                "(() => { const d = document.createElement('div'); d.popover = 'auto'; try { d.showPopover(); return 'ok'; } catch (e) { return e.name; } })()"
            ),
            "InvalidStateError"
        );
    });
}

#[test]
fn popover_show_hide_toggle_events_and_pseudo_class() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            "document.body.innerHTML = '<div id=p popover>Hello</div>';
             window.p = document.getElementById('p');
             window.log = [];
             p.addEventListener('beforetoggle', e => {
                 log.push('before:' + e.oldState + '->' + e.newState + ':' + e.cancelable + ':' + e.bubbles + ':' + p.matches(':popover-open'));
                 if (window.blockOpen && e.newState === 'open') e.preventDefault();
             });
             p.addEventListener('toggle', e => {
                 log.push('toggle:' + e.oldState + '->' + e.newState + ':' + e.cancelable + ':' + e.bubbles + ':' + p.matches(':popover-open'));
             });",
        );
        // Closed initially: hidden by UA rule `[popover]:where(:not(:popover-open)) { display: none }`.
        assert_eq!(page.eval("p.matches(':popover-open')"), "false");
        assert_eq!(page.eval("getComputedStyle(p).display"), "none");

        // Cancelable `beforetoggle` can prevent opening.
        page.eval("window.blockOpen = true; window.res = p.togglePopover(true);");
        assert_eq!(page.eval("window.res"), "false");
        assert_eq!(page.eval("p.matches(':popover-open')"), "false");
        assert_eq!(
            page.eval("log.join('|')"),
            "before:closed->open:true:false:false"
        );

        // Allowing `beforetoggle` opens popover, adds to top layer (not `:modal`), shows it, fires `toggle`.
        page.eval("log.length = 0; window.blockOpen = false; p.showPopover();");
        assert_eq!(page.eval("p.matches(':popover-open')"), "true");
        assert_eq!(page.eval("p.matches(':modal')"), "false");
        assert_eq!(page.eval("getComputedStyle(p).display"), "block");
        assert_eq!(
            page.eval("log.join('|')"),
            "before:closed->open:true:false:false|toggle:closed->open:false:false:true"
        );
        let p_id = page.find("#p");
        assert!(page.document.snapshot().dom.is_in_top_layer(p_id));

        // Calling `showPopover()` while already open is an idempotent no-op.
        page.eval("log.length = 0; p.showPopover();");
        assert_eq!(page.eval("log.join('|')"), "");

        // `hidePopover()` fires non-cancelable `beforetoggle` + `toggle` and removes from top layer.
        page.eval("p.hidePopover();");
        assert_eq!(page.eval("p.matches(':popover-open')"), "false");
        assert_eq!(page.eval("getComputedStyle(p).display"), "none");
        assert_eq!(
            page.eval("log.join('|')"),
            "before:open->closed:false:false:true|toggle:open->closed:false:false:false"
        );
        assert!(!page.document.snapshot().dom.is_in_top_layer(p_id));

        // `togglePopover()` opens and returns true, then closes and returns false.
        assert_eq!(page.eval("p.togglePopover()"), "true");
        assert_eq!(page.eval("p.togglePopover(false)"), "false");

        // Removing `popover` attribute or disconnecting while open closes the popover.
        page.eval("p.showPopover(); p.removeAttribute('popover');");
        assert_eq!(page.eval("p.matches(':popover-open')"), "false");
        assert!(!page.document.snapshot().dom.is_in_top_layer(p_id));
    });
}

#[test]
fn popover_auto_stack_nesting_and_manual_independence() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            "document.body.innerHTML = `
                <div id=m popover=manual>Manual</div>
                <div id=a1 popover=auto>
                    Outer
                    <div id=child popover=auto>Nested</div>
                </div>
                <div id=a2 popover=auto>Sibling</div>
             `;
             window.m = document.getElementById('m');
             window.a1 = document.getElementById('a1');
             window.child = document.getElementById('child');
             window.a2 = document.getElementById('a2');",
        );
        // Open manual + outer auto + nested child auto: all three stay open.
        page.eval("m.showPopover(); a1.showPopover(); child.showPopover();");
        assert_eq!(
            page.eval("[m, a1, child, a2].map(e => e.matches(':popover-open')).join(',')"),
            "true,true,true,false"
        );

        // Opening sibling auto `a2` hides `child` and `a1`, leaving `m` (manual) open.
        page.eval("a2.showPopover();");
        assert_eq!(
            page.eval("[m, a1, child, a2].map(e => e.matches(':popover-open')).join(',')"),
            "true,false,false,true"
        );

        // Re-open `a1` -> `child`; hiding `a1` also hides nested `child`.
        page.eval("a1.showPopover(); child.showPopover(); a1.hidePopover();");
        assert_eq!(
            page.eval("[m, a1, child, a2].map(e => e.matches(':popover-open')).join(',')"),
            "true,false,false,false"
        );
    });
}

#[test]
fn popover_light_dismiss_on_outside_pointer_escape_and_popovertarget() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            "document.body.innerHTML = `
                <button id=btn popovertarget=outer>Toggle</button>
                <div id=outside>Outside</div>
                <div id=man popover=manual>Manual</div>
                <div id=outer popover=auto>
                    <span id=inside>Inside</span>
                    <div id=inner popover=auto><span id=deep>Deep</span></div>
                </div>
             `;
             window.btn = document.getElementById('btn');
             window.man = document.getElementById('man');
             window.outer = document.getElementById('outer');
             window.inner = document.getElementById('inner');",
        );
        let btn = page.find("#btn");
        let outside = page.find("#outside");
        let inside = page.find("#inside");
        let deep = page.find("#deep");

        // Clicking `popovertarget` button toggles `#outer` open, then closed (no double-toggle).
        page.document.press(&mut page.runtime, btn);
        assert_eq!(page.eval("outer.matches(':popover-open')"), "true");
        page.document.press(&mut page.runtime, btn);
        assert_eq!(page.eval("outer.matches(':popover-open')"), "false");

        // Open manual + outer + inner.
        page.eval("man.showPopover(); outer.showPopover(); inner.showPopover();");

        // Pointer down inside `deep` keeps both `outer` and `inner` open.
        page.document
            .pointer_down_on(&mut page.runtime, deep, &Pointer::default());
        assert_eq!(
            page.eval("[man, outer, inner].map(e => e.matches(':popover-open')).join(',')"),
            "true,true,true"
        );

        // Pointer down inside `outer` (outside `inner`) dismisses only `inner`.
        page.document
            .pointer_down_on(&mut page.runtime, inside, &Pointer::default());
        assert_eq!(
            page.eval("[man, outer, inner].map(e => e.matches(':popover-open')).join(',')"),
            "true,true,false"
        );

        // Pointer down outside `outer` dismisses `outer`, leaving `man` (manual) open.
        page.document
            .pointer_down_on(&mut page.runtime, outside, &Pointer::default());
        assert_eq!(
            page.eval("[man, outer, inner].map(e => e.matches(':popover-open')).join(',')"),
            "true,false,false"
        );

        // Escape dismisses topmost auto popover one at a time, and never dismisses manual.
        page.eval("outer.showPopover(); inner.showPopover();");
        let esc = Key {
            key: "Escape".to_owned(),
            code: "Escape".to_owned(),
            ..Key::default()
        };
        page.document.key_down(&mut page.runtime, &esc);
        assert_eq!(
            page.eval("[man, outer, inner].map(e => e.matches(':popover-open')).join(',')"),
            "true,true,false"
        );
        page.document.key_down(&mut page.runtime, &esc);
        assert_eq!(
            page.eval("[man, outer, inner].map(e => e.matches(':popover-open')).join(',')"),
            "true,false,false"
        );
        page.document.key_down(&mut page.runtime, &esc);
        assert_eq!(page.eval("man.matches(':popover-open')"), "true");
    });
}

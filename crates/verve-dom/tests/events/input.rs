//! What a person does, as the document hears it through the input interface: the pointer
//! coming and going (with `:hover` following it), presses and their clicks, double clicks and
//! the other buttons, the wheel, keys and typing, the focus moving, forms submitted — and the
//! boxes the drawer painted, read back by `getBoundingClientRect` and `elementFromPoint`.
//! Ported in part from su-editor's Obsidian host's `tests/input.rs`.

#![allow(
    clippy::unwrap_used,
    reason = "the helpers outside a `#[test]` build fixtures; a failure there is the test failing"
)]

use crate::common::{Page, on_page};
use verve_dom::{Key, Modifiers, Options, Pointer, Rect, Request};

fn log(page: &mut Page) -> String {
    let log = page.eval("log.join(' ')");
    page.eval("log.length = 0");
    log
}

fn page() -> Page {
    let mut page = Page::new(Options::default());
    page.eval(
        r#"
        globalThis.log = [];
        document.head.innerHTML = '<style>.button:hover { color: rgb(255, 0, 0) } .button:active { outline-color: blue }</style>';
        document.body.innerHTML = `
          <div id="panel">
            <button id="go" class="button">Go</button>
            <form id="form"><input id="name" name="name"><input id="check" type="checkbox"><label id="label" for="check">tick</label></form>
            <textarea id="notes"></textarea>
          </div>`;
        const go = document.getElementById('go');
        for (const kind of ['pointerover', 'pointerenter', 'mouseover', 'mouseenter', 'mouseleave', 'mouseout', 'mousedown', 'mouseup', 'click', 'dblclick', 'contextmenu', 'auxclick']) {
            go.addEventListener(kind, (e) => log.push(kind + (e.isTrusted ? '' : '?')));
        }
        document.getElementById('panel').addEventListener('mouseenter', () => log.push('panel-enter'));
        document.getElementById('form').addEventListener('submit', (e) => { e.preventDefault(); log.push('submit ' + new FormData(e.target).get('name')); });
        document.getElementById('check').addEventListener('change', (e) => log.push('change ' + e.target.checked));
        window.addEventListener('wheel', (e) => { log.push('wheel ' + e.deltaY); e.preventDefault(); }, { passive: false });
        document.getElementById('name').addEventListener('keydown', (e) => { if (e.key === 'x') e.preventDefault(); });
        "#,
    );
    let dom = page.document.dom();
    let find = |s: &str| dom.query(dom.document, s).unwrap();
    let layout = [
        (find("#panel"), Rect::new(0., 0., 400., 300.)),
        (find("#go"), Rect::new(10., 10., 80., 20.)),
        (find("#name"), Rect::new(10., 40., 200., 20.)),
        (find("#check"), Rect::new(10., 70., 20., 20.)),
        (find("#label"), Rect::new(40., 70., 50., 20.)),
        (find("#notes"), Rect::new(10., 100., 200., 60.)),
    ];
    drop(dom);
    page.document.set_layout(&mut page.runtime, layout);
    page
}

#[test]
fn the_pointer_comes_goes_and_presses() {
    on_page(|| {
        let mut page = page();
        let go = page.find("#go");
        assert!(page.document.hover_sensitive(go));
        // Onto the button: entered from the outside in, `:hover` following.
        let at = Pointer {
            x: 20.,
            y: 15.,
            ..Pointer::default()
        };
        page.document.pointer_move(&mut page.runtime, &at);
        assert_eq!(
            log(&mut page),
            "pointerover pointerenter mouseover panel-enter mouseenter"
        );
        assert_eq!(
            page.document.computed().get(go, "color"),
            Some("rgb(255, 0, 0)")
        );
        // A press: `:active` while it is down, the click on the way up.
        page.document.pointer_down(&mut page.runtime, &at);
        assert_eq!(
            page.document.computed().get(go, "outline-color"),
            Some("rgb(0, 0, 255)")
        );
        page.document.pointer_up(&mut page.runtime, &at);
        assert_ne!(
            page.document.computed().get(go, "outline-color"),
            Some("rgb(0, 0, 255)")
        );
        assert_eq!(log(&mut page), "mousedown mouseup click");
        // The second press of a double click.
        let twice = Pointer { count: 2, ..at };
        page.document.pointer_down(&mut page.runtime, &twice);
        page.document.pointer_up(&mut page.runtime, &twice);
        assert_eq!(log(&mut page), "mousedown mouseup click dblclick");
        // The other buttons.
        for button in [1, 2] {
            let other = Pointer { button, ..at };
            page.document.pointer_down(&mut page.runtime, &other);
            page.document.pointer_up(&mut page.runtime, &other);
        }
        assert_eq!(
            log(&mut page),
            "mousedown mouseup auxclick mousedown mouseup auxclick contextmenu"
        );
        // Away again.
        page.document.pointer_move(
            &mut page.runtime,
            &Pointer {
                x: 300.,
                y: 250.,
                ..Pointer::default()
            },
        );
        assert_eq!(log(&mut page), "mouseout mouseleave");
        assert_ne!(
            page.document.computed().get(go, "color"),
            Some("rgb(255, 0, 0)")
        );
        // A click a script makes is not trusted.
        page.eval("document.getElementById('go').click()");
        assert_eq!(log(&mut page), "click?");
        // The wheel, prevented by its listener: the drawer should not scroll.
        assert!(!page.document.wheel(&mut page.runtime, &at, 0., 30.));
        assert_eq!(log(&mut page), "wheel 30");
    });
}

#[test]
fn painted_boxes_are_what_geometry_answers() {
    on_page(|| {
        let mut page = page();
        assert_eq!(
            page.eval("(() => { const r = document.getElementById('go').getBoundingClientRect(); return [r.left, r.top, r.width, r.height, r.right, document.getElementById('go').offsetWidth].join(',') })()"),
            "10,10,80,20,90,80"
        );
        assert_eq!(page.eval("document.elementFromPoint(15, 45).id"), "name");
        assert_eq!(page.eval("document.elementFromPoint(300, 200).id"), "panel");
        assert_eq!(page.eval("document.elementFromPoint(900, 900)"), "null");
        assert_eq!(page.document.hit_test(15., 75.), Some(page.find("#check")));
        // A box not measured answers the box round what of it was.
        assert_eq!(
            page.eval("document.getElementById('form').getBoundingClientRect().height"),
            "50"
        );
        // Scrolling asked for from code is the drawer's to do.
        page.document.take_requests();
        page.eval("document.getElementById('panel').scrollTop = 40; window.scrollTo(0, 10)");
        let requests = page.document.take_requests();
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert!(
            matches!(&requests[0], Request::Scroll(verve_dom::ScrollRequest::To { top: Some(t), .. }) if *t == 40.)
        );
        let panel = page.find("#panel");
        page.eval("globalThis.scrolled = 0; document.getElementById('panel').addEventListener('scroll', () => scrolled++)");
        // Where a script scrolled to reads at once, and `scroll` is heard a task later.
        page.settle();
        assert_eq!(
            page.eval("scrolled + ' ' + document.getElementById('panel').scrollTop"),
            "1 40"
        );
        // The person scrolled further.
        page.document
            .set_scroll_offsets(&mut page.runtime, [(panel, [0., 80.])]);
        assert_eq!(
            page.eval("scrolled + ' ' + document.getElementById('panel').scrollTop"),
            "2 80"
        );
    });
}

#[test]
fn keys_type_move_the_focus_and_submit() {
    on_page(|| {
        let mut page = page();
        // A press on a field gives it the focus.
        let name = page.find("#name");
        page.document.press(&mut page.runtime, name);
        log(&mut page);
        assert_eq!(page.document.focused(), Some(name));
        assert_eq!(page.eval("document.activeElement.id"), "name");
        page.document.type_text(&mut page.runtime, "Ada");
        // A key its listener prevents types nothing.
        page.document.type_text(&mut page.runtime, "x");
        assert_eq!(page.eval("document.getElementById('name').value"), "Ada");
        // The caret's keys and Backspace.
        page.document
            .key_down(&mut page.runtime, &Key::named("ArrowLeft"));
        page.document
            .key_down(&mut page.runtime, &Key::named("Backspace"));
        assert_eq!(page.eval("document.getElementById('name').value"), "Aa");
        assert_eq!(
            page.eval("document.getElementById('name').selectionStart"),
            "1"
        );
        page.document
            .key_down(&mut page.runtime, &chord("a", primary()));
        page.document.type_text(&mut page.runtime, "Grace");
        assert_eq!(page.eval("document.getElementById('name').value"), "Grace");
        // Enter in a form's field submits it.
        page.document
            .key_down(&mut page.runtime, &Key::named("Enter"));
        assert_eq!(log(&mut page), "submit Grace");
        // Tab: on to the next thing that takes the focus.
        page.document
            .key_down(&mut page.runtime, &Key::named("Tab"));
        assert_eq!(page.eval("document.activeElement.id"), "check");
        // Space on a box ticks it; a press on its label does too.
        page.document.key_down(&mut page.runtime, &Key::char(' '));
        page.document.key_up(&mut page.runtime, &Key::char(' '));
        assert_eq!(log(&mut page), "change true");
        let label = page.find("#label");
        page.document.press(&mut page.runtime, label);
        assert_eq!(log(&mut page), "change false");
        // A textarea takes its line breaks.
        let notes = page.find("#notes");
        page.document.focus(&mut page.runtime, Some(notes));
        page.document.type_text(&mut page.runtime, "a\nb");
        assert_eq!(
            page.eval("JSON.stringify(document.getElementById('notes').value)"),
            "\"a\\nb\""
        );
        // Focus events, with what the focus came from.
        page.eval("document.getElementById('name').addEventListener('focus', (e) => log.push('focus from ' + e.relatedTarget.id))");
        page.document.focus(&mut page.runtime, Some(name));
        assert_eq!(log(&mut page), "focus from notes");
        assert_eq!(page.console(), "");
    });
}

fn ring(page: &mut Page) -> String {
    page.eval("document.activeElement.id + ':' + document.activeElement.matches(':focus-visible')")
}

fn click_at(page: &mut Page, x: f32, y: f32) {
    let at = Pointer {
        x,
        y,
        count: 1,
        ..Pointer::default()
    };
    page.document.pointer_down(&mut page.runtime, &at);
    page.document.pointer_up(&mut page.runtime, &at);
}

#[test]
fn the_focus_ring_follows_what_the_person_did_as_chromium_shows_it() {
    on_page(|| {
        let mut page = page();
        // Observed in Electron 39.8.10: the pointer on a button shows no ring, on a field it does.
        click_at(&mut page, 20., 15.);
        assert_eq!(ring(&mut page), "go:false");
        click_at(&mut page, 20., 50.);
        assert_eq!(ring(&mut page), "name:true");
        // A script's focus after the pointer: a field shows it, a button does not.
        click_at(&mut page, 20., 15.);
        page.eval("document.getElementById('notes').focus()");
        assert_eq!(ring(&mut page), "notes:true");
        page.eval("document.getElementById('go').focus()");
        assert_eq!(ring(&mut page), "go:false");
        // A key pressed on the button the pointer focused makes the ring show, and Tab shows it.
        page.document
            .key_down(&mut page.runtime, &Key::named("ArrowLeft"));
        assert_eq!(ring(&mut page), "go:true");
        page.document
            .key_down(&mut page.runtime, &Key::named("Tab"));
        assert_eq!(ring(&mut page), "name:true");
        // Observed in Electron 39.8.10 (p32-review focus probes), from a button the mouse
        // focused: Shift alone, Shift+A, F5, Escape and a plain letter show the ring; Control or
        // Alt alone, Ctrl+A, Alt+A and Meta+A do not.
        for (key, shows) in [
            (Key::named("Shift"), true),
            (
                chord(
                    "Control",
                    Modifiers {
                        ctrl: true,
                        ..Modifiers::default()
                    },
                ),
                false,
            ),
            (
                chord(
                    "a",
                    Modifiers {
                        ctrl: true,
                        ..Modifiers::default()
                    },
                ),
                false,
            ),
            (
                chord(
                    "a",
                    Modifiers {
                        alt: true,
                        ..Modifiers::default()
                    },
                ),
                false,
            ),
            (
                chord(
                    "a",
                    Modifiers {
                        meta: true,
                        ..Modifiers::default()
                    },
                ),
                false,
            ),
            (
                chord(
                    "A",
                    Modifiers {
                        shift: true,
                        ..Modifiers::default()
                    },
                ),
                true,
            ),
            (Key::named("Escape"), true),
        ] {
            page.document.focus(&mut page.runtime, None);
            click_at(&mut page, 20., 15.);
            page.document.key_down(&mut page.runtime, &key);
            let expected = format!("go:{shows}");
            assert_eq!(ring(&mut page), expected, "{key:?}");
        }
    });
}

#[test]
fn pointer_events_have_no_click_count_and_the_buttons_held_are_reported() {
    on_page(|| {
        let mut page = page();
        page.eval(
            "globalThis.trace = []; { const target = document.getElementById('go'); \n             for (const kind of ['pointerdown', 'mousedown', 'pointermove', 'pointerup', 'mouseup', 'click', 'dblclick']) \n               target.addEventListener(kind, (e) => trace.push(kind + ':' + e.detail + ':' + e.buttons)); }",
        );
        // Onto the button first, so that what entering logs is not in the way.
        let over = Pointer {
            x: 20.,
            y: 15.,
            ..Pointer::default()
        };
        page.document.pointer_move(&mut page.runtime, &over);
        trace(&mut page);
        let down = Pointer {
            x: 20.,
            y: 15.,
            count: 2,
            buttons: 1,
            ..Pointer::default()
        };
        page.document.pointer_down(&mut page.runtime, &down);
        let drag = Pointer { count: 0, ..down };
        page.document.pointer_move(&mut page.runtime, &drag);
        let up = Pointer { buttons: 0, ..down };
        page.document.pointer_up(&mut page.runtime, &up);
        // Observed in Electron 39.8.10: `detail` is 0 on pointer events and the count on mouse events.
        assert_eq!(
            trace(&mut page),
            "pointerdown:0:1 mousedown:2:1 pointermove:0:1 pointerup:0:0 mouseup:2:0 click:2:0 dblclick:2:0"
        );
    });
}

/// 菜单快捷键的主修饰键。macOS 的 Ctrl+B 等组合是系统的光标键。
fn primary() -> Modifiers {
    Modifiers {
        ctrl: !cfg!(target_os = "macos"),
        meta: cfg!(target_os = "macos"),
        ..Modifiers::default()
    }
}

/// A key `name` with `modifiers` held.
fn chord(name: &str, modifiers: Modifiers) -> Key {
    Key {
        key: name.to_owned(),
        code: name.to_owned(),
        modifiers,
        repeat: false,
    }
}

#[test]
fn moving_events_have_no_detail_and_pointer_ones_no_button_and_cross_in_chromes_order() {
    on_page(|| {
        let mut page = page();
        page.eval(
            "globalThis.trace = []; \n             for (const kind of ['pointerout', 'pointerover', 'mouseout', 'mouseover', 'pointermove', 'mousemove', 'wheel']) \n               document.addEventListener(kind, (e) => trace.push(kind + ':' + e.target.id + ':' + e.detail + ':' + e.button), true);",
        );
        let on_button = Pointer {
            x: 20.,
            y: 15.,
            ..Pointer::default()
        };
        page.document.pointer_move(&mut page.runtime, &on_button);
        trace(&mut page);
        // Observed in Electron 39.8.10 (p32-review focus2 probe): from the button to the field it
        // is `pointerout, pointerover, mouseout, mouseover`; `detail` is 0 on all of them and
        // `button` is -1 on the pointer events and 0 on the mouse ones.
        let on_field = Pointer {
            x: 20.,
            y: 50.,
            ..Pointer::default()
        };
        page.document.pointer_move(&mut page.runtime, &on_field);
        assert_eq!(
            trace(&mut page),
            "pointerout:go:0:-1 pointerover:name:0:-1 mouseout:go:0:0 mouseover:name:0:0 pointermove:name:0:-1 mousemove:name:0:0"
        );
        page.document.wheel(&mut page.runtime, &on_field, 0., 10.);
        assert_eq!(trace(&mut page), "wheel:name:0:0");
    });
}

#[test]
fn a_move_with_a_target_hovers_that_target_whatever_is_painted_under_the_pointer() {
    on_page(|| {
        let mut page = page();
        let go = page.find("#go");
        // The pointer is over the field, but the shell says the button is on top there.
        let at = Pointer {
            x: 20.,
            y: 50.,
            ..Pointer::default()
        };
        page.document.pointer_move_on(&mut page.runtime, go, &at);
        assert_eq!(
            log(&mut page),
            "pointerover pointerenter mouseover panel-enter mouseenter"
        );
    });
}

#[test]
fn a_key_is_unhandled_unless_it_was_prevented_or_did_more_than_type() {
    on_page(|| {
        let mut page = page();
        let name = page.find("#name");
        page.document.focus(&mut page.runtime, Some(name));
        let ctrl = primary();
        // Electron 39.8.10 (menu-order probes): Ctrl+A in an input is its own, Ctrl+B is the
        // menu's; Backspace and the arrows in an input are its own; a typed letter is the menu's
        // as well; the keydown the page prevents is its own.
        for (key, unhandled) in [
            (chord("a", ctrl), false),
            (chord("b", ctrl), true),
            (Key::named("Backspace"), false),
            (Key::named("ArrowLeft"), false),
            (Key::char('q'), true),
            (Key::char('x'), false),
        ] {
            let got = page.document.key_down_unhandled(&mut page.runtime, &key);
            assert_eq!(got, unhandled, "{key:?}");
        }
        // Backspace on the body deletes nothing there, and is the menu's.
        page.document.focus(&mut page.runtime, None);
        let got = page
            .document
            .key_down_unhandled(&mut page.runtime, &Key::named("Backspace"));
        assert!(got);
    });
}

#[test]
fn alt_and_a_letter_types_nothing() {
    on_page(|| {
        let mut page = page();
        let name = page.find("#name");
        page.document.focus(&mut page.runtime, Some(name));
        let alt = Modifiers {
            alt: true,
            ..Modifiers::default()
        };
        page.document.key_down(&mut page.runtime, &chord("a", alt));
        assert_eq!(page.eval("document.getElementById('name').value"), "");
    });
}

/// What the document-level `trace` listeners heard, cleared.
fn trace(page: &mut Page) -> String {
    let heard = page.eval("trace.join(' ')");
    page.eval("trace.length = 0");
    heard
}

#[test]
fn a_paste_and_an_undo_that_changed_something_are_handled_and_one_with_nothing_to_undo_is_not() {
    on_page(|| {
        let mut page = page();
        let name = page.find("#name");
        page.document.focus(&mut page.runtime, Some(name));
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::default()
        };
        // Ctrl+V asks for the clipboard: the keydown's default action is the paste.
        let pasted = page
            .document
            .key_down_unhandled(&mut page.runtime, &chord("v", ctrl));
        assert!(!pasted);
        // Ctrl+Z in an input with nothing to undo does nothing: the menu's (observed in
        // Electron 39.8.10, menu-order probes).
        let undone = page
            .document
            .key_down_unhandled(&mut page.runtime, &chord("z", ctrl));
        assert!(undone);
    });
}

#[test]
fn a_click_away_during_a_composition_ends_it_as_it_stands_and_the_keyboard_works_after() {
    on_page(|| {
        let mut page = page();
        let name = page.find("#name");
        page.document.focus(&mut page.runtime, Some(name));
        page.eval(
            "globalThis.trace = []; for (const kind of ['compositionend', 'blur', 'input', 'keydown']) \
               document.addEventListener(kind, (e) => trace.push(kind + (e.data ? '=' + e.data : '') + (kind === 'keydown' ? ':' + e.key : '')), true);",
        );
        page.document.compose(&mut page.runtime, "jia", None);
        trace(&mut page);
        // Observed in Electron 39.8.10 (p32-review2 `imeblur` probe): the composed text stays,
        // `compositionend` comes before `blur`, and there is no further update or `input`.
        click_at(&mut page, 20., 15.);
        assert_eq!(trace(&mut page), "compositionend=jia blur");
        assert_eq!(page.eval("document.getElementById('name').value"), "jia");
        // The keyboard then works at the new focus: no `Process` key.
        page.document.key_down(&mut page.runtime, &Key::char('x'));
        assert_eq!(trace(&mut page), "keydown:x");
        assert!(!page.document.is_composing());
    });
}

#[test]
fn which_keydowns_are_handled_is_frozen_from_electron_39_8_10() {
    on_page(|| {
        let mut page = page();
        page.eval(
            "document.body.insertAdjacentHTML('beforeend', '<a id=\"lnk\" href=\"#x\">l</a><input id=\"ro\" readonly><div id=\"ed\" contenteditable></div>')",
        );
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::default()
        };
        // `(target, key, unhandled)`: the coordinator's `probe-keys` `keys`/`keys3` probes put a
        // menu item on each key; unhandled is the item being clicked. Ctrl+A on the body is the
        // one row that differs from Chromium (it selects the page there; verve-dom selects
        // nothing), and is frozen as verve-dom has it.
        let rows: Vec<(Option<&str>, Key, bool)> = vec![
            (Some("#name"), Key::named("Enter"), true),
            (Some("#notes"), Key::named("Enter"), true),
            (Some("#notes"), chord("Enter", ctrl), true),
            (Some("#go"), Key::named("Enter"), true),
            (Some("#go"), Key::char(' '), true),
            (Some("#check"), Key::char(' '), true),
            (Some("#name"), Key::char(' '), true),
            (None, Key::char(' '), true),
            (Some("#check"), Key::named("Backspace"), true),
            (Some("#ro"), Key::named("Backspace"), true),
            (Some("#name"), Key::named("Escape"), true),
            (Some("#lnk"), Key::named("Enter"), false),
            (Some("#name"), Key::named("Tab"), false),
            (Some("#name"), Key::named("Backspace"), false),
            (Some("#name"), Key::named("Delete"), false),
            (Some("#name"), Key::named("ArrowUp"), false),
            (Some("#name"), chord("a", ctrl), false),
            (None, chord("a", ctrl), true),
        ];
        for (selector, key, unhandled) in rows {
            let node = selector.map(|s| page.find(s));
            page.document.focus(&mut page.runtime, node);
            let got = page.document.key_down_unhandled(&mut page.runtime, &key);
            assert_eq!(got, unhandled, "{selector:?} {key:?}");
        }
    });
}

#[test]
fn an_undo_in_an_editing_region_that_has_something_to_undo_is_handled() {
    on_page(|| {
        let mut page = page();
        page.eval("document.body.insertAdjacentHTML('beforeend', '<div id=\"ed\" contenteditable></div>')");
        let ed = page.find("#ed");
        page.document.focus(&mut page.runtime, Some(ed));
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::default()
        };
        // Nothing to undo yet: the menu's. After typing, the undo runs and the key is handled.
        assert!(
            page.document
                .key_down_unhandled(&mut page.runtime, &chord("z", ctrl))
        );
        page.document.key_down(&mut page.runtime, &Key::char('x'));
        assert_eq!(page.eval("document.getElementById('ed').textContent"), "x");
        assert!(
            !page
                .document
                .key_down_unhandled(&mut page.runtime, &chord("z", ctrl))
        );
    });
}

#[test]
fn a_key_taken_by_an_input_method_is_handled() {
    on_page(|| {
        let mut page = page();
        let name = page.find("#name");
        page.document.focus(&mut page.runtime, Some(name));
        page.document.compose(&mut page.runtime, "ni", None);
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::default()
        };
        assert!(
            !page
                .document
                .key_down_unhandled(&mut page.runtime, &chord("b", ctrl))
        );
    });
}

#[test]
fn a_field_keeps_its_value_and_selection_as_its_type_says() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            r#"
            globalThis.log = [];
            document.body.innerHTML = '<input id=t value=foobar>';
            globalThis.t = document.getElementById('t');
            t.addEventListener('select', (e) => log.push(`select ${e.isTrusted} ${e.bubbles}`));
            "#,
        );
        // A new field's caret is at the start; a selection set the same twice changes once,
        // and its event comes in a task of its own.
        assert_eq!(
            page.eval("[t.selectionStart, t.selectionEnd].join()"),
            "0,0"
        );
        page.eval("t.setSelectionRange(1, 3, 'backward'); t.setSelectionRange(1, 3, 'backward');");
        assert_eq!(page.eval("log.length"), "0");
        page.settle();
        assert_eq!(page.eval("log.join()"), "select true true");
        assert_eq!(
            page.eval("[t.selectionStart, t.selectionEnd, t.selectionDirection].join()"),
            "1,3,backward"
        );
        // An end before the start puts both at the end; -1 is the largest offset there is.
        page.eval("t.setSelectionRange(4, 2); globalThis.a = [t.selectionStart, t.selectionEnd]; t.setSelectionRange(1, -1);");
        assert_eq!(
            page.eval("a.join() + ' ' + [t.selectionStart, t.selectionEnd]"),
            "2,2 1,6"
        );
        // setRangeText keeps the selection around what it replaced unless told otherwise.
        page.eval("t.value = 'foobar'; t.setSelectionRange(0, 3); t.setRangeText('foobar2');");
        assert_eq!(
            page.eval("[t.value, t.selectionStart, t.selectionEnd].join()"),
            "foobar2bar,0,7"
        );
        assert_eq!(
            page.eval("try { t.setRangeText('x', 2, 1); 'no' } catch (e) { e.name }"),
            "IndexSizeError"
        );
        // Each type has its value: an email's has no white space around it, a number's is a
        // number or nothing, a checkbox's is its attribute or `on`, and a type with nothing to select
        // has no selection.
        page.eval("t.value = '  a@b  '; t.type = 'email';");
        assert_eq!(page.eval("t.value + '|' + t.selectionStart"), "a@b|null");
        page.eval("t.type = 'number'");
        assert_eq!(page.eval("JSON.stringify(t.value)"), "\"\"");
        page.eval("t.type = 'checkbox'");
        assert_eq!(page.eval("t.value"), "foobar");
        page.eval("t.removeAttribute('value')");
        assert_eq!(page.eval("t.value"), "on");
        page.eval("t.value = 'yes'");
        assert_eq!(page.eval("t.getAttribute('value')"), "yes");
        page.eval("t.type = 'text'");
        assert_eq!(page.eval("[t.value, t.selectionStart].join()"), "yes,0");
        assert_eq!(
            page.eval("const n = document.createElement('input'); n.type = 'number'; try { n.selectionStart = 0; 'no' } catch (e) { e.name }"),
            "InvalidStateError"
        );
    });
}

#[test]
fn controls_are_checked_against_their_constraints() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            r#"
            globalThis.log = [];
            document.body.innerHTML = `<form id=f>
                <input id=name required>
                <input id=mail type=email value=nobody>
                <input id=code pattern="[a-z]+" value=abc1>
                <input id=odd pattern="a)(b" value=ab>
                <input id=age type=number min=18 step=2 value=19>
                <input id=off required disabled>
                <select id=pick required><option value="">Choose</option><option>a</option></select>
                <input type=radio name=r required><input type=radio name=r id=r2>
            </form>`;
            document.addEventListener('invalid', (e) => log.push(e.target.id || e.target.type), true);
            globalThis.states = (id) => {
                const v = document.getElementById(id).validity;
                return ['valueMissing', 'typeMismatch', 'patternMismatch', 'rangeUnderflow',
                        'stepMismatch'].filter((k) => v[k]).join('+') || 'valid';
            };
            "#,
        );
        assert_eq!(
            page.eval(
                "['name', 'mail', 'code', 'odd', 'age', 'off', 'pick', 'r2'].map(states).join()"
            ),
            "valueMissing,typeMismatch,patternMismatch,valid,stepMismatch,valid,valueMissing,valueMissing"
        );
        assert_eq!(
            page.eval("Object.prototype.toString.call(document.getElementById('name').validity)"),
            "[object ValidityState]"
        );
        // A disabled control is no candidate; the form's check sends each failing control its
        // event, in tree order.
        assert_eq!(
            page.eval("document.getElementById('off').willValidate"),
            "false"
        );
        assert_eq!(
            page.eval("document.getElementById('f').checkValidity()"),
            "false"
        );
        assert_eq!(page.eval("log.join()"), "name,mail,code,age,pick,radio,r2");
        page.eval(
            "log.length = 0; const name = document.getElementById('name'); name.value = 'x'; \
             name.setCustomValidity('taken');",
        );
        assert_eq!(
            page.eval("[name.checkValidity(), name.validity.customError, name.validationMessage, log].join()"),
            "false,true,taken,name"
        );
    });
}

#[test]
fn a_select_lists_and_picks_its_options_as_html_has_it() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            r#"
            document.body.innerHTML = `
                <select id=a><option disabled>x</option><option>y</option><hr></select>
                <select id=b><div><optgroup><div><option>in</option></div></optgroup></div></select>`;
            const hr = document.querySelector('#a hr');
            hr.appendChild(document.createElement('option')).textContent = 'no';
            const group = document.querySelector('#b optgroup');
            const inner = group.appendChild(document.createElement('optgroup'));
            inner.appendChild(document.createElement('option')).textContent = 'nested';
            "#,
        );
        assert_eq!(
            page.eval(
                "const a = document.getElementById('a'), b = document.getElementById('b'); \
                 [a.options.length, a.selectedIndex, a.options.selectedIndex, a.value, \
                  b.options.length, b.value, a.options instanceof HTMLOptionsCollection, \
                  a.options === a.options].join()"
            ),
            "2,1,1,y,1,in,true,true"
        );
        // A selected option in a wrapper becomes the choice when the wrapper goes in.
        assert_eq!(
            page.eval(
                "const w = document.createElement('div'); \
                 w.innerHTML = '<span><option selected>w</option></span>'; \
                 b.appendChild(w); [b.options.length, b.value, b.selectedIndex].join()"
            ),
            "2,w,1"
        );
        assert_eq!(
            page.eval(
                "a.options.selectedIndex = 0; \
                 a.options.add(new Option('z')); \
                 [a.selectedIndex, a.options.length, a.options[2].text].join()"
            ),
            "0,3,z"
        );
        assert_eq!(
            page.eval(
                "const t = document.createElement('textarea'); \
                 t.setAttribute('autocomplete', ' Section-A  SHIPPING email'); \
                 const h = document.createElement('input'); h.type = 'hidden'; \
                 h.setAttribute('autocomplete', 'on'); \
                 [t.autocomplete, h.autocomplete, document.createElement('form').autocomplete].join('|')"
            ),
            "section-a shipping email||on"
        );
    });
}

#[test]
fn numbers_dates_and_steps_are_read_and_set_as_each_type_has_them() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            r#"
            globalThis.make = (type, value, attrs = {}) => {
                const input = document.createElement('input');
                input.type = type;
                for (const [k, v] of Object.entries(attrs)) input.setAttribute(k, v);
                if (value !== undefined) input.value = value;
                return input;
            };
            "#,
        );
        assert_eq!(
            page.eval(
                "[make('date', '2019-12-10').valueAsNumber, make('month', '2019-12').valueAsNumber, \
                  make('time', '12:00').valueAsNumber, make('text', '5').valueAsNumber].join()"
            ),
            "1575936000000,599,43200000,NaN"
        );
        assert_eq!(
            page.eval(
                "const w = make('week'); w.valueAsNumber = 0; \
                 const m = make('month'); m.valueAsDate = new Date('2019-12-10T00:00:00Z'); \
                 const t = make('time', '23:59'); t.valueAsDate = null; \
                 [w.value, m.value, m.valueAsDate.toISOString(), JSON.stringify(t.value), \
                  make('datetime-local').valueAsDate].join()"
            ),
            "1970-W01,2019-12,2019-12-01T00:00:00.000Z,\"\","
        );
        assert_eq!(
            page.eval(
                "let errors = []; \
                 try { make('text').stepUp(); } catch (e) { errors.push(e.name); } \
                 try { make('number', '1', {step: 'any'}).stepUp(); } catch (e) { errors.push(e.name); } \
                 try { make('number').valueAsNumber = Infinity; } catch (e) { errors.push(e.name); } \
                 try { make('date').valueAsDate = {}; } catch (e) { errors.push(e.name); } \
                 const r = make('range'); r.stepUp(); \
                 const n = make('number', '', {min: '7', max: '10'}); n.stepDown(); \
                 const c = make('number', undefined, {max: '7', step: '3'}); c.valueAsNumber = 0; c.stepUp(3); \
                 const f = make('number', '0.1', {step: '0.1'}); f.stepUp(2); \
                 [errors.join('+'), r.value, n.value, c.value, f.value].join()"
            ),
            "InvalidStateError+InvalidStateError+TypeError+TypeError,51,7,6,0.3"
        );
        assert_eq!(
            page.eval(
                "const g = make('range', undefined, {value: '  foobar  '}); g.type = 'text'; g.value"
            ),
            "50"
        );
    });
}

#[test]
fn meters_owners_and_directions_read_as_html_has_them() {
    on_page(|| {
        let mut page = Page::new(Options::default());
        page.eval(
            r#"
            document.body.innerHTML = `
                <meter id=m min=10 max=5 value=30 low=1 high=40 optimum=-3></meter>
                <form id=f><input id=empty form=""><fieldset id=fs></fieldset></form>
                <span id=s></span><input id=named form=s>
                <div id=auto dir=auto><bdi>\u{5D0}</bdi>abc</div>
                <div dir=auto><b>\u{5D0}</b> abc<p id=inner></p></div>
                <input id=field dir=auto value="\u{5D0}">`;
            "#,
        );
        assert_eq!(
            page.eval(
                "const m = document.getElementById('m'); \
                 [m.value, m.min, m.max, m.low, m.high, m.optimum].join()"
            ),
            "10,10,10,10,10,10"
        );
        assert_eq!(
            page.eval(
                "const $ = (id) => document.getElementById(id); \
                 const loose = document.createElement('form'); \
                 const inside = loose.appendChild(document.createElement('input')); \
                 inside.setAttribute('form', 'nowhere'); \
                 [$('empty').form, $('fs').form && $('fs').form.id, $('named').form, \
                  inside.form === loose].join()"
            ),
            ",f,,true"
        );
        assert_eq!(
            page.eval(
                "const d = (id) => document.getElementById(id).matches(':dir(rtl)') ? 'rtl' : 'ltr'; \
                 const field = document.getElementById('field'); \
                 const before = d('field'); field.value = 'abc'; \
                 [d('auto'), d('inner'), before, d('field')].join()"
            ),
            "ltr,rtl,rtl,ltr"
        );
    });
}

#[test]
fn a_typed_field_reports_change_once_when_it_is_left_or_submitted() {
    on_page(|| {
        let mut page = page();
        page.eval(
            "document.body.innerHTML = '<input id=a><textarea id=b></textarea><input id=n type=number value=1 step=2 max=6>';
             var seen = [];
             for (const type of ['input', 'change', 'blur'])
               document.addEventListener(type, e => seen.push(type[0] + ':' + e.target.id), true);",
        );
        let press = |page: &mut Page, key: Key| {
            page.document.key_down(&mut page.runtime, &key);
        };
        let seen = |page: &mut Page| page.eval("seen.splice(0).join(' ')");
        page.eval("a.focus()");
        press(&mut page, Key::char('x'));
        press(&mut page, Key::named("Tab"));
        assert_eq!(seen(&mut page), "i:a c:a b:a");
        // 没有改动时不触发。
        page.eval("a.focus()");
        press(&mut page, Key::named("Tab"));
        assert_eq!(seen(&mut page), "b:b b:a");
        press(&mut page, Key::char('y'));
        press(&mut page, Key::named("Backspace"));
        page.eval("b.blur()");
        assert_eq!(seen(&mut page), "i:b i:b b:b");
        // 回车先报告 change，再离开时不重复。
        page.eval("a.focus()");
        press(&mut page, Key::char('z'));
        press(&mut page, Key::named("Enter"));
        page.eval("a.blur()");
        assert_eq!(seen(&mut page), "i:a c:a b:a");
        // 脚本改写的值不算用户的改动。
        page.eval("a.focus(); a.value = 'script'; a.blur()");
        assert_eq!(seen(&mut page), "b:a");
        // 数字框的上下键每次都报告 input 和 change。
        page.eval("n.focus()");
        press(&mut page, Key::named("ArrowUp"));
        press(&mut page, Key::named("ArrowUp"));
        press(&mut page, Key::named("ArrowUp"));
        assert_eq!(page.eval("n.value"), "5");
        page.eval("n.blur()");
        assert_eq!(seen(&mut page), "i:n c:n i:n c:n b:n");
    });
}

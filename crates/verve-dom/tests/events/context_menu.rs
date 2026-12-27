//! 右键按压、键盘唤起、命中及宿主菜单中的编辑命令。

use crate::common::{Page, on_page};
use verve_dom::{Options, Pointer, Rect, Request};

fn page(html: &str) -> Page {
    let mut page = Page::new(Options::default());
    page.eval(&format!(
        "document.body.innerHTML = {html:?};
         globalThis.log = [];
         for (const type of ['pointerup', 'mouseup', 'auxclick', 'contextmenu', 'dragstart']) {{
            document.addEventListener(type, e => log.push(type + ':' + (e.target.id || '-')));
         }}"
    ));
    page
}

fn right() -> Pointer {
    Pointer {
        button: 2,
        x: 12.,
        y: 15.,
        ..Pointer::default()
    }
}

#[test]
fn right_click_uses_the_actual_event_target_and_keeps_selection() {
    on_page(|| {
        let mut p =
            page("<div id=panel draggable=true><span id=a>文</span><span id=b>字</span></div>");
        let (panel, a, b) = (p.find("#panel"), p.find("#a"), p.find("#b"));
        p.eval("getSelection().selectAllChildren(document.getElementById('panel'))");
        p.document.pointer_down_on(&mut p.runtime, a, &right());
        let moved = Pointer {
            x: 80.,
            buttons: 2,
            ..right()
        };
        p.document.pointer_move_on(&mut p.runtime, b, &moved);
        assert_eq!(
            p.document.secondary_up(
                &mut p.runtime,
                Some(b),
                &Pointer {
                    buttons: 0,
                    ..moved
                }
            ),
            Some(panel)
        );
        assert_eq!(
            p.eval("log.join(' ')"),
            "pointerup:b mouseup:b auxclick:panel contextmenu:panel"
        );
        assert_eq!(p.document.context_selection(panel), "文字");
    });
}

#[test]
fn stale_hit_is_retested_and_menu_can_be_canceled() {
    on_page(|| {
        let mut p = page("<p id=old>Old</p><p id=new>New</p>");
        let (old, new) = (p.find("#old"), p.find("#new"));
        p.document
            .set_layout(&mut p.runtime, [(new, Rect::new(0., 0., 40., 50.))]);
        p.eval("document.getElementById('old').remove()");
        assert_eq!(
            p.document.secondary_up(&mut p.runtime, Some(old), &right()),
            Some(new)
        );
        p.eval("document.addEventListener('contextmenu', e => e.preventDefault())");
        assert_eq!(
            p.document.secondary_up(&mut p.runtime, Some(new), &right()),
            None
        );
        assert_eq!(
            p.eval("log.filter(s => s === 'contextmenu:new').length"),
            "2"
        );
    });
}

#[test]
fn release_outside_the_view_only_ends_the_press() {
    on_page(|| {
        let mut p = page("<button id=b>Go</button>");
        let b = p.find("#b");
        let outside = p.document.document_node();
        p.document.pointer_down_on(&mut p.runtime, b, &right());
        assert_eq!(
            p.document
                .secondary_up(&mut p.runtime, Some(outside), &right()),
            None
        );
        assert_eq!(p.eval("log.join(' ')"), "pointerup:- mouseup:-");
        assert_eq!(
            p.document.secondary_up(&mut p.runtime, Some(b), &right()),
            Some(b)
        );
    });
}

#[test]
fn standalone_menu_is_cancelable_and_checks_liveness_after_microtasks() {
    on_page(|| {
        let mut p = page("<button id=b>Go</button>");
        let b = p.find("#b");
        p.eval(
            "const btn = document.getElementById('b');
                btn.addEventListener('contextmenu', e => {
                    log.push([e.isTrusted, e.cancelable, e.clientX, e.clientY].join('/'));
                    e.preventDefault();
                }, {once: true})",
        );
        assert!(!p.document.context_menu_on(&mut p.runtime, b, &right()));
        assert_eq!(p.eval("log.join(' ')"), "true/true/12/15 contextmenu:b");
        p.eval(
            "btn.addEventListener('contextmenu', () => Promise.resolve().then(() => btn.remove()))",
        );
        assert!(!p.document.context_menu_on(&mut p.runtime, b, &right()));
        assert!(!p.document.dom().is_connected(b));
    });
}

#[test]
fn field_selection_is_scoped_and_passwords_stay_private() {
    on_page(|| {
        let mut p = page(
            "<p id=t>Other</p><input id=a value='a例子b'><input id=b type=PassWord value='hidden'>",
        );
        let (a, b, t) = (p.find("#a"), p.find("#b"), p.find("#t"));
        p.eval("const a = document.getElementById('a'); a.focus(); a.setSelectionRange(1, 3)");
        p.document.pointer_down_on(&mut p.runtime, a, &right());
        assert_eq!(
            p.document.secondary_up(&mut p.runtime, Some(a), &right()),
            Some(a)
        );
        assert_eq!(p.document.context_selection(a), "例子");
        assert_eq!(p.document.context_selection(t), "");
        p.eval("const b = document.getElementById('b'); b.focus(); b.select()");
        assert_eq!(p.document.context_selection(a), "");
        assert_eq!(p.document.context_selection(b), "");
        assert!(!p.document.copy(&mut p.runtime));
        assert!(!p.document.cut(&mut p.runtime));
        assert_eq!(p.eval("b.value"), "hidden");
        assert!(
            !p.document
                .take_requests()
                .iter()
                .any(|r| matches!(r, Request::WriteClipboard { .. }))
        );
    });
}

#[test]
fn menu_select_all_delete_cut_and_undo_respect_the_target() {
    on_page(|| {
        let mut p =
            page("<p id=t>Text</p><input id=a value=test><textarea id=r readonly>Read</textarea>");
        let (a, r, t) = (p.find("#a"), p.find("#r"), p.find("#t"));
        assert!(p.document.exec_command(&mut p.runtime, "selectAll", ""));
        assert!(p.document.context_selection(t).contains("Text"));
        p.document.focus(&mut p.runtime, Some(a));
        assert!(p.document.exec_command(&mut p.runtime, "selectAll", ""));
        assert_eq!(p.document.context_selection(a), "test");
        assert!(p.document.exec_command(&mut p.runtime, "delete", ""));
        assert_eq!(p.eval("document.getElementById('a').value"), "");
        assert!(p.document.exec_command(&mut p.runtime, "undo", ""));
        assert_eq!(p.document.context_selection(a), "test");
        assert!(p.document.cut(&mut p.runtime));
        assert!(p.document.exec_command(&mut p.runtime, "undo", ""));
        assert_eq!(p.document.context_selection(a), "test");
        p.document.focus(&mut p.runtime, Some(r));
        assert!(p.document.exec_command(&mut p.runtime, "selectAll", ""));
        assert_eq!(p.document.context_selection(r), "Read");
        assert!(!p.document.cut(&mut p.runtime));
        assert!(!p.document.exec_command(&mut p.runtime, "delete", ""));
        assert!(p.document.copy(&mut p.runtime));
    });
}

use std::rc::Rc;

use super::*;
use crate::app::tests::open_test_browser;
use gpui::{Modifiers, TestAppContext, size};

fn preview(browser: &mut BrowserWindow, window: &mut Window, cx: &mut Context<BrowserWindow>) {
    browser.open_from_page(
        browser.tabs[0].id,
        TabAction::Peek {
            url: "about:blank".into(),
            opening: Default::default(),
        },
        window,
        cx,
    );
    assert_eq!(browser.peek_parent(), Some(browser.tabs[0].id));
}

#[gpui::test]
fn narrow_peek_splits_right_of_the_source_without_reloading(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec!["about:blank".into(); 2], cx);
    cx.simulate_resize(size(px(480.), px(340.)));
    let (session, generation) = view.update_in(cx, |b, w, cx| {
        b.split_with(b.tabs[0].id, b.tabs[1].id, false, w, cx);
        preview(b, w, cx);
        let session = &b.tabs[b.active].session;
        (Rc::clone(session), session.borrow().generation())
    });
    cx.run_until_parked();
    if cfg!(debug_assertions) {
        let split = cx.debug_bounds("split-peek").expect("split button");
        let keep = cx.debug_bounds("keep-peek").expect("keep button");
        assert!(split.right() <= keep.origin.x);
        cx.simulate_click(split.center(), Modifiers::default());
    } else {
        view.update_in(cx, |b, w, cx| b.split_peek(w, cx));
    }
    view.read_with(cx, |b, _| {
        assert!(b.peek_parent().is_none());
        assert_eq!(b.tabs.len(), 3);
        let active = &b.tabs[b.active];
        assert_eq!(active.tier, Tier::Today);
        assert!(Rc::ptr_eq(&active.session, &session));
        assert_eq!(active.session.borrow().generation(), generation);
        let space = b.workspace.current();
        assert_eq!(space.selected, Some(active.id));
        assert_eq!(
            space.split.panes.iter().map(|p| p.id).collect::<Vec<_>>(),
            [b.tabs[0].id, active.id, b.tabs[1].id]
        );
    });
}

#[gpui::test]
fn full_split_leaves_the_peek_open_and_dismissible(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec!["about:blank".into(); Split::LIMIT], cx);
    view.update_in(cx, |b, w, cx| {
        let parent = b.tabs[0].id;
        for i in 1..Split::LIMIT {
            b.split_with(parent, b.tabs[i].id, false, w, cx);
        }
        let original = b.workspace.current().split.clone();
        preview(b, w, cx);
        let peek = b.active;
        b.split_peek(w, cx);
        assert_eq!(b.peek_parent(), Some(parent));
        assert_eq!(b.active, peek);
        assert_eq!(b.workspace.current().split, original);
        assert!(b.notice.is_some());
        b.dismiss_peek(w, cx);
        assert_eq!(b.tabs.len(), Split::LIMIT);
        assert_eq!(b.tabs[b.active].id, parent);
        assert_eq!(b.workspace.current().split, original);
    });
}

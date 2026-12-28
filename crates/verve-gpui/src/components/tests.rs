use super::*;
use crate::inspector::overlay::{PickEvent, pick_overlay};
use gpui::{AppContext as _, Modifiers, TestAppContext, point, px, size};
use std::cell::RefCell;
use verve_browser::shell::components::{Component, Dock};

#[gpui::test]
fn layout_changes_keep_the_same_page_and_restore_its_focus(cx: &mut TestAppContext) {
    let events = Rc::new(RefCell::new(Vec::new()));
    let received = events.clone();
    let (root, cx) = cx.add_window_view(move |_, cx| {
        let page = cx.new(|cx| {
            let mut page = DomView::new(None);
            page.attach(cx);
            page
        });
        ChromeRoot::new(
            page,
            None,
            move |event| received.borrow_mut().push(event),
            cx,
        )
    });
    let size_px = (1320., 760.);
    cx.simulate_resize(size(px(size_px.0), px(size_px.1)));
    cx.run_until_parked();
    let mut config = Config::default();
    config.place(Component::Tabs, Dock::Right, None);
    config.set_visible(Component::TabBar, true);
    let original = root.update_in(cx, |root, window, cx| {
        assert_eq!(root.page.read(cx).viewport(), size_px);
        let original = root.page.entity_id();
        root.apply(
            WindowOp::SetBrowserComponents(Some(config.clone())),
            window,
            cx,
        );
        original
    });
    cx.run_until_parked();
    root.update_in(cx, |root, window, cx| {
        let page = root.page.read(cx);
        assert_eq!(root.page.entity_id(), original);
        assert_eq!(page.viewport(), config.electron_viewport(size_px));
        let (x, y) = config.electron_origin(size_px);
        assert_eq!(page.read_handle().window_origin(), [x, y]);
        root.apply(WindowOp::SetBrowserCustomizing(true), window, cx);
        assert!(root.editor.editing());
        root.apply(WindowOp::SetBrowserCustomizing(false), window, cx);
        assert!(!root.editor.editing());
        root.apply(
            WindowOp::SetBrowserPage(BrowserPage {
                url: "https://example.test/".into(),
                ..Default::default()
            }),
            window,
            cx,
        );
        assert_eq!(root.url_editor.text(), "https://example.test/");
        root.url_editor.set_raw("draft");
        window.focus(&root.address_focus, cx);
        root.tabs.active_id = Some("stale".into());
        root.apply(WindowOp::SetBrowserComponents(None), window, cx);
        assert!(!root.url_editor.is_editing());
        assert_eq!(root.url_editor.text(), "");
        assert_eq!(root.page_info, BrowserPage::default());
        assert_eq!(root.tabs, BrowserTabs::default());
        assert!(
            root.page
                .read(cx)
                .focus_handle()
                .expect("attached")
                .is_focused(window)
        );
    });
    cx.run_until_parked();
    root.update_in(cx, |root, _, cx| {
        let page = root.page.read(cx);
        assert_eq!(root.page.entity_id(), original);
        assert_eq!(page.viewport(), size_px);
        assert_eq!(page.read_handle().window_origin(), [0., 0.]);
    });
    assert!(matches!(
        events.borrow().as_slice(),
        [
            WindowEvent::BrowserComponentsApplied,
            WindowEvent::BrowserComponentsApplied,
        ]
    ));
}

#[gpui::test]
fn picking_page_elements_does_not_capture_browser_controls(cx: &mut TestAppContext) {
    let clicks = Rc::new(RefCell::new(Vec::new()));
    let seen = clicks.clone();
    let config = Config::default();
    let size_px = (1050., 705.);
    let (x, y) = config.electron_origin(size_px);
    let (_, cx) = cx.add_window_view(move |_, cx| {
        let page = cx.new(|cx| {
            let mut page = DomView::new(None);
            page.attach(cx);
            page.set_picker_overlay(Some(pick_overlay(Rc::new(move |event| {
                if let PickEvent::Click(_) = event {
                    seen.borrow_mut().push(event);
                }
            }))));
            page
        });
        ChromeRoot::new(page, Some(config), |_| {}, cx)
    });
    cx.simulate_resize(size(px(size_px.0), px(size_px.1)));
    cx.run_until_parked();
    for (x, y) in [(x / 2., y + 200.), (x + 50., y / 2.)] {
        cx.simulate_click(point(px(x), px(y)), Modifiers::default());
    }
    assert!(clicks.borrow().is_empty());
    cx.simulate_click(point(px(x + 50.), px(y + 50.)), Modifiers::default());
    assert_eq!(clicks.borrow().len(), 1);
}

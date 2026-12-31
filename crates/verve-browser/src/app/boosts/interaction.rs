//! 用同一张本地文档验证原生窗口的选取、恢复、保存及脚本许可。

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{ClipboardItem, Modifiers, Pixels, Point, TestAppContext, VisualTestContext, point, px};

use super::*;
use crate::app::tests::open_test_browser;
use crate::boosts::{Field, Part, Pick, Property};
use crate::page_guest::WebPageGuest;

const WAIT: Duration = Duration::from_secs(3);

/// 等本地文档进入窗口，返回页面中 #ad 内一点的窗口坐标。
pub(in crate::app) fn ready_fixture(
    browser: &Entity<BrowserWindow>,
    session: &Rc<RefCell<TabSession>>,
    cx: &mut VisualTestContext,
) -> Point<Pixels> {
    session
        .borrow()
        .with_guest_blocking(WebPageGuest::load_boost_fixture, WAIT)
        .expect("load");
    let deadline = Instant::now() + WAIT;
    loop {
        browser.update_in(cx, |b, win, cx| b.pump(win, cx));
        cx.run_until_parked();
        let ready = browser.read_with(cx, |b, cx| {
            let read = b.tabs[b.active].view.read(cx).read_handle();
            let snapshot = read.snapshot()?;
            let element = snapshot.dom.query(snapshot.dom.document, "#ad")?;
            if read.hit_test(50., 50.) != Some(element) || session.borrow().is_loading() {
                return None;
            }
            Some(())
        });
        if ready.is_some() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "fixture did not reach the window"
        );
        std::thread::yield_now();
    }
    browser.read_with(cx, |b, cx| {
        let [left, top] = b.tabs[b.active].view.read(cx).read_handle().window_origin();
        point(px(left + 50.), px(top + 50.))
    })
}

#[gpui::test]
fn a_picker_click_previews_only_and_escape_reverses_the_change(cx: &mut TestAppContext) {
    let (browser, cx) = open_test_browser(vec!["about:blank".into()], cx);
    let session = browser.read_with(cx, |b, _| Rc::clone(&b.tabs[b.active].session));
    let at = ready_fixture(&browser, &session, cx);
    browser.update_in(cx, |b, win, cx| {
        b.open_boosts(win, cx);
        b.boost_action(Action::Section(Section::Picker(Pick::Hide)), win, cx);
    });
    cx.run_until_parked();
    browser.read_with(cx, |b, cx| {
        let read = b.tabs[b.active].view.read(cx).read_handle();
        assert!(read.pointer_blocked(), "picker did not capture the page");
        assert_eq!(
            read.snapshot().unwrap().url.as_str(),
            "https://boost.test/read"
        );
    });
    cx.simulate_mouse_move(at, None, Modifiers::default());
    cx.simulate_click(at, Modifiers::default());
    browser.read_with(cx, |b, _| {
        let edit = b
            .boost_panel
            .edit
            .as_ref()
            .expect("picker closed unexpectedly");
        assert_eq!(edit.model.draft().hidden, ["#ad"], "picker click at {at:?}");
        assert!(edit.model.previewed());
    });
    let status = || {
        session
            .borrow()
            .eval_blocking(
                "getComputedStyle(document.getElementById('ad')).display + '/' + window.clicks"
                    .into(),
                WAIT,
            )
            .expect("read style and click count")
    };
    assert_eq!(status(), "none/0");
    cx.simulate_keystrokes("escape");
    assert_eq!(status(), "block/0");
    browser.read_with(cx, |b, _| assert!(!b.boosts_open()));
}

#[gpui::test]
fn a_styled_element_updates_live_and_every_part_renders(cx: &mut TestAppContext) {
    let (browser, cx) = open_test_browser(vec!["about:blank".into()], cx);
    let session = browser.read_with(cx, |b, _| Rc::clone(&b.tabs[b.active].session));
    let at = ready_fixture(&browser, &session, cx);
    browser.update_in(cx, |b, win, cx| {
        b.open_boosts(win, cx);
        b.boost_action(Action::Section(Section::Picker(Pick::Style)), win, cx);
    });
    cx.run_until_parked();
    cx.simulate_mouse_move(at, None, Modifiers::default());
    cx.simulate_click(at, Modifiers::default());
    // 每一项都实际绘制一次，色板与数值控件使用不同的样式。
    for property in Property::ALL {
        browser.update_in(cx, |b, win, cx| {
            let part = Section::Element(Part::Property(property));
            b.boost_action(Action::Section(part), win, cx);
            b.boost_action(Action::Value(property.presets()[1]), win, cx);
        });
        cx.run_until_parked();
    }
    let style = || {
        session
            .borrow()
            .eval_blocking(
                "(s => s.color + '/' + s.borderTopLeftRadius)(getComputedStyle(document.getElementById('ad')))"
                    .into(),
                WAIT,
            )
            .expect("read style")
    };
    assert_eq!(style(), "rgb(91, 100, 117)/6px");
    browser.update_in(cx, |b, win, cx| {
        b.boost_action(Action::Section(Section::Element(Part::Selector)), win, cx);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("escape");
    browser.read_with(cx, |b, _| {
        let edit = b.boost_panel.edit.as_ref().expect("still editing");
        assert_eq!(edit.model.section(), Section::Elements);
        assert_eq!(edit.model.draft().styles[0].selector, "#ad");
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("escape");
    browser.read_with(cx, |b, _| assert!(!b.boosts_open()));
    assert!(style().ends_with("/0px"), "cancel restores the page");
}

#[gpui::test]
fn a_page_point_from_the_context_menu_selects_its_element(cx: &mut TestAppContext) {
    let (browser, cx) = open_test_browser(vec!["about:blank".into()], cx);
    let session = browser.read_with(cx, |b, _| Rc::clone(&b.tabs[b.active].session));
    ready_fixture(&browser, &session, cx);
    let section = |b: &BrowserWindow| {
        let edit = b.boost_panel.edit.as_ref().expect("Boosts opened");
        let selector = edit
            .model
            .element()
            .map(|element| element.selector().to_owned());
        (edit.model.section(), selector)
    };
    browser.update_in(cx, |b, win, cx| {
        b.style_element_at([50., 50.], win, cx);
        let part = Section::Element(Part::Property(Property::Color));
        assert_eq!(section(b), (part, Some("#ad".into())));
        b.dismiss_boosts(win, cx);
        // 点在页面以外时可以接着手动选取。
        b.style_element_at([-1., 50.], win, cx);
        assert_eq!(section(b), (Section::Picker(Pick::Style), None));
    });
}

#[gpui::test]
fn multiline_edits_run_only_after_explicit_approval(cx: &mut TestAppContext) {
    let (browser, cx) = open_test_browser(vec!["about:blank".into()], cx);
    let session = browser.read_with(cx, |b, _| Rc::clone(&b.tabs[b.active].session));
    session
        .borrow()
        .with_guest_blocking(WebPageGuest::load_boost_fixture, WAIT)
        .expect("load");
    let deadline = Instant::now() + WAIT;
    loop {
        browser.update_in(cx, |b, win, cx| b.pump(win, cx));
        if session.borrow().url() == "https://boost.test/read" && !session.borrow().is_loading() {
            break;
        }
        assert!(Instant::now() < deadline, "fixture not committed");
        std::thread::yield_now();
    }
    browser.update_in(cx, |b, win, cx| {
        b.open_boosts(win, cx);
        cx.write_to_clipboard(ClipboardItem::new_string(
            "// 自定义\nwindow.count = (window.count || 0) + 1".into(),
        ));
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("shift-tab secondary-v");
    browser.update_in(cx, |b, win, cx| b.boost_action(Action::RunScript, win, cx));
    cx.simulate_keystrokes("secondary-s");
    let count = || {
        session
            .borrow()
            .eval_blocking("window.count || 0".into(), WAIT)
            .expect("script counter")
    };
    assert_eq!(count(), "0");
    browser.update_in(cx, |b, win, cx| {
        assert!(
            b.boost_panel
                .edit
                .as_ref()
                .is_some_and(|edit| edit.model.section() == Section::Confirm)
        );
        b.boost_action(Action::Trust, win, cx);
        assert!(!b.boosts_open());
    });
    assert_eq!(count(), "1");
    browser.update_in(cx, |b, win, cx| {
        b.open_boosts(win, cx);
        b.boost_action(Action::Font(Typeface::Serif), win, cx);
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("tab g enter");
    browser.read_with(cx, |b, _| {
        assert!(
            b.boost_panel
                .edit
                .as_ref()
                .is_some_and(|e| e.model.section() == Section::Custom(Field::Background))
        );
    });
    cx.simulate_keystrokes("secondary-a a 3 f enter secondary-s");
    browser.read_with(cx, |b, _| {
        let rule = b
            .workspace
            .boosts
            .rule(b.tabs[b.active].profile, "https://boost.test")
            .expect("saved");
        assert_eq!(rule.colors()[0], Some(0xaa33ff));
        assert_eq!(rule.font, Typeface::Serif);
    });
    assert_eq!(count(), "1");
}

#[gpui::test]
fn the_code_editor_undoes_like_the_other_fields_and_keeps_window_shortcuts_out(
    cx: &mut TestAppContext,
) {
    let (browser, cx) = open_test_browser(vec!["about:blank".into()], cx);
    let session = browser.read_with(cx, |b, _| Rc::clone(&b.tabs[b.active].session));
    ready_fixture(&browser, &session, cx);
    browser.update_in(cx, |b, win, cx| {
        b.open_boosts(win, cx);
        b.boost_action(Action::Section(Section::Css), win, cx);
    });
    cx.run_until_parked();
    let text = |cx: &mut VisualTestContext| {
        browser.read_with(cx, |b, cx| {
            let edit = b.boost_panel.edit.as_ref().expect("still editing");
            edit.code
                .as_ref()
                .map(|code| code.read(cx).text().to_owned())
        })
    };
    cx.simulate_input("abc");
    cx.simulate_keystrokes("enter");
    cx.write_to_clipboard(ClipboardItem::new_string("d\r\n\te".into()));
    cx.simulate_keystrokes("secondary-v");
    assert_eq!(text(cx).as_deref(), Some("abc\nd\n\te"));
    // 粘贴、换行和连续输入各是一次撤销。
    cx.simulate_keystrokes("secondary-z secondary-z");
    assert_eq!(text(cx).as_deref(), Some("abc"));
    cx.simulate_keystrokes("secondary-z");
    assert_eq!(text(cx).as_deref(), Some(""));
    cx.simulate_keystrokes("secondary-shift-z secondary-w secondary-t");
    assert_eq!(text(cx).as_deref(), Some("abc"));
    browser.read_with(cx, |b, _| {
        assert_eq!(b.tabs.len(), 1);
        assert!(!b.palette_open());
    });
}

use super::*;
use crate::app::tests::open_test_browser;
use gpui::ClipboardItem;
use gpui::{
    Entity, Modifiers, MouseButton, MouseUpEvent, PlatformInput, TestAppContext, VisualTestContext,
    point,
};
use std::time::{Duration, Instant};

const WAIT: Duration = Duration::from_secs(4);

fn wait_for(
    browser: &Entity<BrowserWindow>,
    cx: &mut VisualTestContext,
    ready: impl Fn(&BrowserWindow, &gpui::App) -> bool,
) {
    let start = Instant::now();
    loop {
        browser.update_in(cx, |b, window, cx| b.pump(window, cx));
        cx.run_until_parked();
        if browser.read_with(cx, |b, cx| ready(b, cx)) {
            return;
        }
        assert!(start.elapsed() < WAIT, "waiting for page or context menu");
        std::thread::yield_now();
    }
}

fn right_click(browser: &Entity<BrowserWindow>, cx: &mut VisualTestContext) {
    let [x, y] = browser.read_with(cx, |b, cx| {
        b.tabs[b.active].view.read(cx).read_handle().window_origin()
    });
    cx.update(|window, cx| {
        let position = point(px(x + 50.), px(y + 50.));
        window.dispatch_event(
            PlatformInput::MouseDown(MouseDownEvent {
                button: MouseButton::Right,
                position,
                ..Default::default()
            }),
            cx,
        );
        window.dispatch_event(
            PlatformInput::MouseUp(MouseUpEvent {
                button: MouseButton::Right,
                position,
                ..Default::default()
            }),
            cx,
        );
    });
    wait_for(browser, cx, |b, _| b.page_menu.is_some());
}

#[gpui::test]
fn context_menu_routes_a_link_click_through_the_window_and_respects_cancel(
    cx: &mut TestAppContext,
) {
    let (browser, cx) = open_test_browser(vec!["about:blank".into()], cx);
    cx.run_until_parked();
    let session = browser.read_with(cx, |b, _| b.tabs[b.active].session.clone());
    let eval = |js: &str| session.borrow().eval_blocking(js.to_owned(), WAIT).unwrap();
    eval(
        r#"document.body.innerHTML = '<a href="https://example.org/item"><span id="card" style="position:absolute;left:30px;top:30px;width:120px;height:50px">Item</span></a>';
        window.contexts = 0; window.clicks = 0;
        document.addEventListener('click', () => clicks++);
        document.addEventListener('contextmenu', e => { contexts++; if (window.block) e.preventDefault() }); 0"#,
    );
    wait_for(&browser, cx, |b, cx| {
        let read = b.tabs[b.active].view.read(cx).read_handle();
        read.snapshot().is_some_and(|s| {
            s.dom
                .query(s.dom.document, "#card")
                .is_some_and(|node| read.hit_test(50., 50.) == Some(node))
        })
    });
    right_click(&browser, cx);
    let anchor = browser.read_with(cx, |b, cx| {
        let [left, top] = b.tabs[b.active].view.read(cx).read_handle().window_origin();
        point(px(left + 50.), px(top + 50.))
    });
    assert_eq!(cx.debug_bounds("page-context-menu").unwrap().origin, anchor);
    browser.read_with(cx, |b, _| {
        let menu = b.page_menu.as_ref().unwrap();
        assert_eq!(menu.params().link_url, "https://example.org/item");
        assert_eq!(menu.items()[3].action, Action::CopyLink);
    });
    let button = cx.debug_bounds("page-menu-item-3").expect("copy link item");
    cx.simulate_click(button.center(), Modifiers::default());
    browser.read_with(cx, |b, cx| {
        assert!(b.page_menu.is_none());
        assert_eq!(
            cx.read_from_clipboard().unwrap().text().as_deref(),
            Some("https://example.org/item")
        );
    });
    assert_eq!(eval("contexts + '/' + clicks"), "1/0");
    eval(
        "document.querySelector('a').href = 'file:///blocked'; window.releases = 0; document.addEventListener('keyup', () => releases++); 0",
    );
    right_click(&browser, cx);
    browser.read_with(cx, |b, _| {
        let menu = b.page_menu.as_ref().unwrap();
        assert!(
            menu.items()
                .iter()
                .all(|i| !matches!(i.action, Action::OpenLink | Action::Peek))
        );
    });
    cx.simulate_keystrokes("escape");
    cx.update(|window, cx| {
        window.dispatch_event(
            PlatformInput::KeyUp(gpui::KeyUpEvent {
                keystroke: gpui::Keystroke::parse("escape").unwrap(),
            }),
            cx,
        );
    });
    assert_eq!(eval("releases"), "0");
    browser.read_with(cx, |b, _| assert!(b.page_menu.is_none()));
    right_click(&browser, cx);
    cx.simulate_click(point(px(2.), px(2.)), Modifiers::default());
    browser.read_with(cx, |b, _| assert!(b.page_menu.is_none()));
    eval("window.block = true; document.querySelector('a').focus(); 0");
    cx.simulate_keystrokes("menu");
    assert_eq!(eval("contexts"), "4");
    browser.update_in(cx, |b, win, cx| {
        b.pump(win, cx);
        assert!(b.page_menu.is_none());
    });
}

#[gpui::test]
fn context_menu_edits_use_the_original_field_and_dom_clipboard_events(cx: &mut TestAppContext) {
    let (browser, cx) = open_test_browser(vec!["about:blank".into()], cx);
    cx.run_until_parked();
    let session = browser.read_with(cx, |b, _| b.tabs[b.active].session.clone());
    let eval = |js: &str| session.borrow().eval_blocking(js.to_owned(), WAIT).unwrap();
    eval(
        r#"document.body.innerHTML = '<input id="field" value="abc" style="position:absolute;left:30px;top:30px;width:140px;height:48px"><input id="other">';
        const field = document.getElementById('field');
        field.focus(); field.setSelectionRange(1, 2);
        window.actions = [];
        for (const kind of ['cut', 'paste', 'input']) document.addEventListener(kind, e => actions.push(e.type));
        0"#,
    );
    wait_for(&browser, cx, |b, cx| {
        let read = b.tabs[b.active].view.read(cx).read_handle();
        read.snapshot().is_some_and(|s| {
            s.dom
                .query(s.dom.document, "#field")
                .is_some_and(|node| read.hit_test(50., 50.) == Some(node))
        })
    });
    right_click(&browser, cx);
    cx.simulate_keystrokes("down enter");
    assert_eq!(
        eval("field.value + '/' + actions.join(',')"),
        "ac/cut,input"
    );
    wait_for(&browser, cx, |_, cx| {
        cx.read_from_clipboard()
            .and_then(|item| item.text())
            .as_deref()
            == Some("b")
    });
    right_click(&browser, cx);
    browser.read_with(cx, |b, _| {
        let params = b.page_menu.as_ref().unwrap().params();
        assert!(params.can_undo && !params.can_redo);
    });
    cx.simulate_keystrokes("home enter");
    assert_eq!(eval("field.value"), "abc");
    let paste = |cx: &mut VisualTestContext| {
        browser.update_in(cx, |b, window, cx| {
            let menu = b.page_menu.as_ref().unwrap();
            let i = menu
                .items()
                .iter()
                .position(|i| i.action == Action::Paste)
                .unwrap();
            cx.write_to_clipboard(ClipboardItem::new_string("z".into()));
            b.choose_menu_item(i, window, cx);
        });
    };
    right_click(&browser, cx);
    paste(cx);
    assert_eq!(
        eval("field.value + '/' + actions.slice(-2).join(',')"),
        "azc/paste,input"
    );
    right_click(&browser, cx);
    eval("document.getElementById('other').focus(); actions.length = 0; 0");
    paste(cx);
    assert_eq!(
        eval("document.activeElement.value + '/' + actions.length"),
        "/0"
    );
    right_click(&browser, cx);
    browser.update_in(cx, |b, window, cx| {
        b.navigate_active("about:blank", window, cx);
    });
    cx.run_until_parked();
    browser.read_with(cx, |b, _| assert!(b.page_menu.is_none()));
}

/// 真实窗口先收到修饰键的变化，再收到按键，页面的修饰键取自前者。
fn press_paste(cx: &mut VisualTestContext) {
    let held = cx.update(|_, cx| Modifiers::secondary_key(cx));
    cx.simulate_modifiers_change(held);
    cx.simulate_keystrokes("secondary-v");
    cx.simulate_modifiers_change(Modifiers::default());
}

/// 网页里的 ⌘V / Ctrl+V：页面先收到按键和粘贴事件，再按剪贴板的格式插入内容。
#[gpui::test]
fn the_paste_key_reaches_the_page_with_text_and_pictures(cx: &mut TestAppContext) {
    let (browser, cx) = open_test_browser(vec!["about:blank".into()], cx);
    cx.run_until_parked();
    let session = browser.read_with(cx, |b, _| b.tabs[b.active].session.clone());
    let eval = |js: &str| session.borrow().eval_blocking(js.to_owned(), WAIT).unwrap();
    eval(
        r#"document.body.innerHTML = '<input id="field">';
        const field = document.getElementById('field');
        window.heard = [];
        document.addEventListener('keydown', e => { if (e.key == 'v') heard.push(e.key) });
        document.addEventListener('paste', e => heard.push([...e.clipboardData.items].map(i => i.type).join('+')));
        field.focus(); 0"#,
    );
    browser.update_in(cx, |b, window, cx| b.focus_active_page(window, cx));
    cx.write_to_clipboard(ClipboardItem::new_string("粘贴 text".into()));
    press_paste(cx);
    wait_for(&browser, cx, |_, _| {
        eval("field.value + '/' + heard.join(',')") == "粘贴 text/v,text/plain"
    });

    // 没有输入框时，页面仍能接到粘贴的图片。
    let image = gpui::Image::from_bytes(gpui::ImageFormat::PNG, b"\x89PNG".to_vec());
    cx.write_to_clipboard(ClipboardItem::new_image(&image));
    eval("field.blur(); heard.length = 0; 0");
    press_paste(cx);
    wait_for(&browser, cx, |_, _| {
        eval("heard.join(',')") == "v,image/png"
    });

    // 脚本自己来读得不到内容，用户没有按键。
    eval(
        "window.read = ''; navigator.clipboard.readText().then(t => read = t, e => read = e.name); 0",
    );
    wait_for(&browser, cx, |_, _| eval("read") == "NotAllowedError");
}

/// 页面用脚本复制的图片和文字都进剪贴板。
#[gpui::test]
fn a_page_copies_more_than_text(cx: &mut TestAppContext) {
    let (browser, cx) = open_test_browser(vec!["about:blank".into()], cx);
    cx.run_until_parked();
    let session = browser.read_with(cx, |b, _| b.tabs[b.active].session.clone());
    browser.update_in(cx, |b, window, cx| b.focus_active_page(window, cx));
    session
        .borrow()
        .eval_blocking(
            r#"navigator.clipboard.write([new ClipboardItem({
                'text/plain': new Blob(['caption'], { type: 'text/plain' }),
                'image/png': new Blob([new Uint8Array([137, 80, 78, 71])], { type: 'image/png' }),
            })]); 0"#
                .to_owned(),
            WAIT,
        )
        .expect("the script runs");
    wait_for(&browser, cx, |_, cx| {
        let held = verve_webview::clipboard::read(cx);
        held.text.as_deref() == Some("caption")
            && held.image_png.as_deref() == Some(b"\x89PNG".as_slice())
    });
}

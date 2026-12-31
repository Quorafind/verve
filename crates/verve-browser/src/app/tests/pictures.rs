//! 不需要显示器，把真实的 GPUI 窗口画成图片。锁屏或远程登录时也能检查控件外观。
//!
//! 运行：`VERVE_PICTURES=<绝对路径> cargo test -p verve-browser --lib pictures -- --ignored`

use gpui::{HeadlessAppContext, Keystroke, WindowHandle, size};

use super::*;
use crate::boosts::{Action, Field, Part, Pick, Property, Section};
use crate::page_guest::WebPageGuest;
use crate::shell::commands::Mode;
use crate::shell::commands::Section as Settings;

struct Stage {
    cx: HeadlessAppContext,
    window: WindowHandle<BrowserWindow>,
    folder: PathBuf,
}

impl Stage {
    fn new(folder: PathBuf) -> Self {
        let mut cx = HeadlessAppContext::with_platform(
            gpui_platform::current_text_system(),
            Arc::new(()),
            gpui_platform::current_headless_renderer,
        );
        let (wake, _) = async_channel::bounded::<()>(16);
        let window = cx
            .open_window(size(px(1000.), px(620.)), |window, cx| {
                let measurer = Arc::new(GpuiMeasurer::new(Arc::clone(cx.text_system())));
                cx.new(|cx| {
                    BrowserWindow::new(
                        vec!["about:blank".into()],
                        measurer,
                        BrowserCookies::new(),
                        wake,
                        window,
                        cx,
                    )
                })
            })
            .expect("offscreen window");
        Self { cx, window, folder }
    }

    fn update<R>(
        &mut self,
        f: impl FnOnce(&mut BrowserWindow, &mut Window, &mut Context<BrowserWindow>) -> R,
    ) -> R {
        let window = self.window;
        let result = self
            .cx
            .update(|cx| window.update(cx, f))
            .expect("window stays open");
        self.cx.run_until_parked();
        result
    }

    fn keys(&mut self, keys: &'static str) {
        for key in keys.split(' ') {
            let key = Keystroke::parse(key).expect("key");
            self.cx
                .update_window(self.window.into(), |_, window, cx| {
                    window.dispatch_keystroke(key, cx);
                })
                .expect("window stays open");
            self.cx.run_until_parked();
        }
    }

    fn take(&mut self, name: &str) {
        self.update(|browser, window, cx| browser.pump(window, cx));
        let picture = self
            .cx
            .capture_screenshot(self.window.into())
            .expect("offscreen picture");
        let (width, height) = (picture.size().width.0, picture.size().height.0);
        let mut pixels = picture.into_bytes();
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        let side = |n: i32| u32::try_from(n).expect("picture size");
        let size = tiny_skia::IntSize::from_wh(side(width), side(height)).expect("picture size");
        let picture = tiny_skia::Pixmap::from_vec(pixels, size).expect("complete picture");
        let png = verve_webview::screenshot::encode_png(picture).expect("encode picture");
        std::fs::write(self.folder.join(name).with_extension("png"), png).expect("save picture");
    }
}

#[test]
#[ignore = "把窗口画成图片供人查看，需要 VERVE_PICTURES 指定目录"]
fn pictures_of_the_window_and_its_panels() {
    let Some(folder) = std::env::var_os("VERVE_PICTURES") else {
        return;
    };
    let mut stage = Stage::new(folder.into());
    let session = stage.update(|b, _, _| Rc::clone(&b.tabs[b.active].session));
    session
        .borrow()
        .with_guest_blocking(WebPageGuest::load_boost_fixture, Duration::from_secs(3))
        .expect("load");
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        stage.update(|browser, window, cx| browser.pump(window, cx));
        std::thread::sleep(Duration::from_millis(20));
        if !session.borrow().is_loading() {
            break;
        }
    }
    stage.take("page");
    let act = |stage: &mut Stage, action| {
        stage.update(|b, window, cx| b.boost_action(action, window, cx));
    };
    stage.update(|b, window, cx| b.open_boosts(window, cx));
    stage.take("boosts-design");
    for (name, section) in [
        ("boosts-custom", Section::Custom(Field::Background)),
        ("boosts-elements", Section::Elements),
        ("boosts-css", Section::Css),
        ("boosts-javascript", Section::Javascript),
        ("boosts-picker", Section::Picker(Pick::Style)),
    ] {
        act(&mut stage, Action::Section(section));
        stage.take(name);
    }
    stage.keys("escape");
    stage.update(|b, window, cx| b.style_element_at([50., 50.], window, cx));
    act(
        &mut stage,
        Action::Section(Section::Element(Part::Property(Property::Background))),
    );
    stage.take("boosts-element");
    // 第一次退回元素列表，第二次才关闭面板。
    stage.keys("escape escape");
    stage.keys(if cfg!(target_os = "macos") {
        "cmd-f"
    } else {
        "ctrl-f"
    });
    stage.take("find");
    stage.keys("escape");
    stage.keys(LOCATION);
    stage.take("address");
    stage.keys("escape");
    for (name, mode) in [
        ("commands", Mode::Search),
        ("downloads", Mode::Downloads),
        ("spaces", Mode::Spaces),
    ] {
        stage.update(|b, window, cx| b.prompt(mode, window, cx));
        stage.take(name);
        stage.keys("escape");
    }
    let theme = crate::shell::sidebar::MenuKind::Theme;
    stage.update(|b, window, cx| b.toggle_sidebar_menu(theme, window, cx));
    stage.take("theme");
    stage.keys("escape");
    stage.update(|b, window, cx| b.open_settings(Settings::Settings, window, cx));
    stage.take("settings");
    stage.update(|b, window, cx| b.open_internal(Settings::Storage, window, cx));
    stage.take("storage");
    stage.keys("down down down enter");
    stage.take("storage-confirm");
    stage.update(|b, window, cx| b.open_internal(Settings::Flags, window, cx));
    stage.take("flags");
    stage.update(|b, window, cx| {
        b.workspace.appearance = crate::appearance::Appearance::Dark;
        b.follow_appearance(window, cx);
        b.open_internal(Settings::Settings, window, cx);
    });
    stage.take("dark-settings");
    stage.update(|b, window, cx| b.prompt(Mode::Search, window, cx));
    stage.take("dark-commands");
}

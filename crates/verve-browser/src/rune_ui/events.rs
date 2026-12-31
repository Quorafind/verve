//! Rune 的按键捕获、输入法、指针与异步剪贴板。编辑、导航与快捷键选择交给 shell。

use rune::{Drag, Ime, KeyEvent, Phase, PointerButton, PointerEvent, Tx, WheelEvent};
use verve_browser::address_bar::AddressKeyOutcome;
use verve_browser::page_guest::MenuEdit;
use verve_browser::shell::commands::{Action, BrowserShortcut, Mode};
use verve_browser::shell::components::{Component, Dock};
use verve_browser::shell::default_browser::DefaultBrowser;
use verve_browser::shell::keys::TextClipboard;
use verve_browser::shell::line::LineUpdate;
use verve_browser::shell::navigation::Navigation;
use verve_browser::shell::panes::Swipe;
use verve_browser::shell::surface::SoftwareSurface;
use verve_dom::NodeId;
use verve_page::{ContextMenuParams, PageInput};

use super::{browser::Browser, clipboard, input, line};

pub(super) struct Clipboard<'a>(pub(super) &'a mut Tx);

#[derive(PartialEq)]
enum PastePosition {
    Address(verve_dom::Draft),
    Field(NodeId, verve_dom::Draft),
    Editable(NodeId, u64),
}

impl PastePosition {
    fn address(editor: &verve_browser::address_bar::UrlEditor) -> Self {
        Self::Address(editor.line().draft().clone())
    }
}

impl TextClipboard for Clipboard<'_> {
    // Rune 的读取是异步的，粘贴快捷键在调用单行编辑器之前单独处理。
    fn read_text(&mut self) -> Option<String> {
        None
    }
    fn write_text(&mut self, text: String) {
        self.0.copy(text);
    }
}

fn hit(surface: &SoftwareSurface, x: f32, y: f32) -> Option<NodeId> {
    if surface
        .published_viewport()
        .is_some_and(|(w, h)| x < 0. || y < 0. || x >= w || y >= h)
    {
        return surface.snapshot.as_ref().map(|s| s.dom.document);
    }
    surface.hit(x, y)
}

impl Browser {
    pub fn new_tab(&mut self) {
        self.command(Action::Mode(Mode::Search));
    }

    pub fn key_down(&mut self, e: &KeyEvent, tx: &mut Tx) -> bool {
        if !self.window_active {
            return false;
        }
        let shell = input::shell_key(e, tx);
        let key = shell.as_input();
        if self.capture_layout_key(e, key, tx) {
            return true;
        }
        if self.sidebar_menu.is_some() {
            self.sidebar_key(key, tx);
            return true;
        }
        if self.switcher_key(e, tx, true) {
            return true;
        }
        if self.page_dialog.is_open() {
            return self.dialog_key(e, tx);
        }
        if self.boosts_open() {
            return self.boost_key(e, tx);
        }
        if self.prompt_open() {
            return self.prompt_key(e, tx);
        }
        if self.snapshot_key(key) {
            return true;
        }
        if self.panes.dragging() || self.sidebar_drag.is_some() {
            if key.key == "escape" {
                self.cancel_pane_drag();
                self.cancel_sidebar_drag();
            }
            return true;
        }
        if self.menu_key(key, tx) {
            self.sync_focus();
            return true;
        }
        #[cfg(feature = "devtools")]
        if !self.is_little() && self.console_key(key, tx) {
            return true;
        }
        if self.little_key(e, tx) {
            return true;
        }
        self.route_browser_key(e, key, tx)
    }

    fn route_browser_key(
        &mut self,
        e: &KeyEvent,
        key: verve_browser::shell::keys::KeyInput<'_>,
        tx: &mut Tx,
    ) -> bool {
        let desk = if self.is_little() {
            None
        } else {
            self.model().desk_shortcut(key)
        };
        if let Some(shortcut @ BrowserShortcut::Command(Action::Tab(_) | Action::Close(_))) = desk {
            return self.shortcut(shortcut, tx);
        }
        if self.select_key(key) {
            self.sync_focus();
            return true;
        }
        if let Some(handled) = self.find_key(key, desk, tx) {
            return handled;
        }
        if self.editing && self.address.line().is_composing() {
            if key.key == "escape" {
                let _ = self.address.edit().cancel_composition();
            }
            return true;
        }
        // 网页里的粘贴键照常交给页面：它先收到按键，可以取消，再来读剪贴板。
        if self.editing && key.paste_shortcut() {
            self.paste(tx, None);
            return true;
        }
        let shortcut = desk
            .or_else(|| key.window_shortcut(self.fullscreen))
            .or_else(|| key.global_shortcut());
        if let Some(shortcut) = shortcut
            && (!matches!(shortcut, BrowserShortcut::StopLoading) || !self.editing)
            && self.shortcut(shortcut, tx)
        {
            return true;
        }
        if self.editing {
            match self.address.handle_typed_key(key, &mut Clipboard(tx)) {
                AddressKeyOutcome::Submit(value) => self.navigate(Navigation::Address(&value)),
                AddressKeyOutcome::Cancel => self.focus_page(),
                AddressKeyOutcome::Handled => {}
                AddressKeyOutcome::Propagate => return false,
            }
            return true;
        }
        if self.settings_key(key, tx) {
            return true;
        }
        self.page_key(e, tx, true)
    }

    pub(super) fn shortcut(&mut self, shortcut: BrowserShortcut, tx: &mut Tx) -> bool {
        use BrowserShortcut::*;
        match shortcut {
            FocusAddress | KeepAndFocusAddress => {
                if shortcut == KeepAndFocusAddress {
                    self.keep_peek();
                }
                self.focus_address();
                if self.component_config().dock(Component::Address) == Dock::Top
                    && self.component_visible(Component::Address)
                {
                    // 直接定位整行，避免地址框位于滚动区之外时只命中被裁剪的内部控件。
                    // 键盘激活须在首个输入前完成，已可见时保留当前滚动位置。
                    tx.scroll_center_unless_visible_in_instant(
                        "top-components",
                        "component-address",
                    );
                } else {
                    tx.scroll_into_view("address");
                }
            }
            ToggleWindowFullscreen => tx.toggle_full_screen(),
            ExitPageFullscreen => self.current().session.exit_fullscreen(),
            StopLoading if self.current().session.is_loading() => {
                self.navigate(Navigation::ReloadOrStop)
            }
            Consume => {}
            Command(action) => self.command(action),
            DismissPeek => self.dismiss_peek(),
            StopLoading => return false,
        }
        true
    }

    pub fn key_up(&mut self, e: &KeyEvent, tx: &mut Tx) -> bool {
        if self.layout_ui.consumed_key.as_ref() == Some(&e.key) {
            self.layout_ui.consumed_key = None;
            return true;
        }
        if self.switcher_key(e, tx, false) {
            return true;
        }
        if self.page_dialog.is_open() {
            self.keys.clear();
            return true;
        }
        if self.boosts_open() || self.find.is_typing() {
            return false;
        }
        if !self.window_active
            || self.editing
            || self.console_focused()
            || self.basic_interaction_blocked()
        {
            self.keys.clear();
            return true;
        }
        self.page_key(e, tx, false)
    }

    fn page_key(&mut self, e: &KeyEvent, tx: &Tx, down: bool) -> bool {
        if let Some(input) = input::page_key(e, tx, down) {
            let session = &self.tabs[self.active].session;
            return self.keys.send(session.keyboard_target(), input, |event| {
                session.dispatch_input(event).is_some()
            });
        }
        false
    }

    fn accepts_paste(&self) -> bool {
        self.window_active
            && !self.text_focused()
            && !self.basic_interaction_blocked()
            && !self.switcher_open()
            && !(self.editing && self.address.line().is_composing())
    }

    /// Rune 原生粘贴已带文本，不能再次请求系统剪贴板。
    pub(super) fn paste_address(&mut self, text: &str, _: &mut Tx) {
        if self.editing && self.accepts_paste() {
            self.address.insert(text);
        }
    }

    fn paste_target(&self) -> Option<(u64, u64, u64, PastePosition)> {
        if !self.accepts_paste() {
            return None;
        }
        let tab = self.current();
        let position = if self.editing {
            PastePosition::address(&self.address)
        } else {
            let snapshot = tab.surface.snapshot.as_ref()?;
            let id = snapshot.dom.focused?;
            if let Some(draft) = snapshot.dom.get(id)?.draft() {
                PastePosition::Field(id, draft.clone())
            } else {
                // 富文本选区由页面持有，保守拒绝读取期间变化的快照。
                snapshot.dom.editing_host(id)?;
                PastePosition::Editable(id, snapshot.revision)
            }
        };
        Some((
            tab.session.id(),
            tab.session.generation(),
            self.focus_epoch,
            position,
        ))
    }

    pub(super) fn paste(&self, tx: &mut Tx, params: Option<Box<ContextMenuParams>>) {
        let Some(target) = self.paste_target() else {
            return;
        };
        tx.read_clipboard(move |s: &mut Self, content, _| {
            if content.is_empty() || s.paste_target().as_ref() != Some(&target) {
                return;
            }
            match target.3 {
                PastePosition::Address(..) => s.address.insert(content.text()),
                PastePosition::Field(id, _) | PastePosition::Editable(id, _) => {
                    // 页面线程再次检查真实焦点，再以一次粘贴写入，换行不会触发 Enter。
                    let params = params.unwrap_or_else(|| {
                        Box::new(ContextMenuParams {
                            target: Some(id),
                            is_editable: true,
                            keyboard: true,
                            ..Default::default()
                        })
                    });
                    s.current().session.edit_from_menu(
                        params,
                        MenuEdit::Paste(Box::new(clipboard::data(content))),
                    );
                }
            }
        });
    }

    pub fn ime(&mut self, e: &Ime, tx: &mut Tx) -> bool {
        if !self.window_active || self.layout_open() {
            return false;
        }
        if self.page_dialog.is_open() {
            return self.dialog_ime(e);
        }
        if self.boosts_open() {
            return self.boost_ime(e);
        }
        if self.prompt_open() {
            return self.prompt_ime(e, tx);
        }
        if self.find.is_typing() {
            return self.find_ime(e);
        }
        #[cfg(feature = "devtools")]
        if self.console_focused() {
            return self.console_ime(e);
        }
        if self.basic_interaction_blocked()
            || self.switcher_open()
            || (!self.editing && self.current().surface.ime_rect.is_none())
        {
            return false;
        }
        if self.editing {
            let update = line::compose(self.address.edit(), e);
            if update == LineUpdate::Changed {
                self.address.complete_typed_text();
            }
            return update != LineUpdate::Handled;
        }
        let Some(event) = input::ime(e) else {
            return false;
        };
        self.current()
            .session
            .send_input(PageInput::Composition(event));
        true
    }

    pub fn focus(&mut self, active: bool, _: &mut Tx) {
        self.window_active = active;
        if active {
            DefaultBrowser::refresh();
        }
        if !active {
            #[cfg(feature = "devtools")]
            self.blur_console();
            self.cancel_switcher();
            self.cancel_sidebar_drag();
            self.cancel_pane_drag();
            self.keys.clear();
            self.layout_editor.dismiss_menu();
            self.layout_ui = Default::default();
            self.dismiss_popups();
            if self.address.line().is_composing() {
                let _ = self.address.edit().cancel_composition();
            }
            self.cancel_find_composition();
            self.cancel_dialog_composition();
            self.cancel_pointer();
        }
        self.sync_focus();
    }

    fn cancel_pointer(&mut self) {
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.hover_url.clear();
            tab.cancel_drag();
        }
    }

    /// 事件携带布局时的标签 ID，避免异步回调落在重排后的另一分栏。
    fn pointer_target(&self, id: u64) -> Option<usize> {
        if !self.window_active || self.basic_interaction_blocked() || self.switcher_open() {
            return None;
        }
        let model = self.model();
        let i = model.tab_index(id)?;
        (model.tab_visible(i)
            && (model.peek_parent().is_none() || i == self.active)
            && self.tabs[i].ready())
        .then_some(i)
    }

    pub fn drag(&mut self, id: u64, drag: &mut Drag, tx: &mut Tx) {
        let Some(index) = self.pointer_target(id) else {
            if let Some(i) = self.model().tab_index(id) {
                self.tabs[i].cancel_drag();
            }
            return;
        };
        if drag.phase == Phase::Down {
            if index != self.active {
                self.activate(index);
            }
            if self.editing || self.text_focused() {
                self.focus_page();
            }
            match tx.button() {
                PointerButton::Back => return self.navigate(Navigation::Back),
                PointerButton::Forward => return self.navigate(Navigation::Forward),
                _ => {}
            }
        }
        if index != self.active {
            return;
        }
        let tab = &mut self.tabs[index];
        if let Some(input) = tab.mouse.drag(drag, tx, |x, y| hit(&tab.surface, x, y)) {
            let serial = tab.session.send_input(input);
            // 脚本可能先更新标题。按下与释放都有帧回执，连续移动允许合并。
            if drag.phase != Phase::Move {
                tab.frames.wait_for_input(serial);
            }
        }
    }

    pub fn moved(&mut self, id: u64, event: PointerEvent, tx: &mut Tx) {
        let Some(i) = self.pointer_target(id) else {
            return;
        };
        let tab = &mut self.tabs[i];
        let mut hovered = None;
        if let Some(input) = tab.mouse.moved(event, tx, |x, y| {
            let node = hit(&tab.surface, x, y);
            hovered = Some(node);
            node
        }) {
            if let Some(node) = hovered {
                let next = node
                    .and_then(|n| {
                        tab.surface
                            .snapshot
                            .as_ref()
                            .and_then(|s| verve_webview::link::of(s, n))
                    })
                    .unwrap_or_default();
                if tab.hover_url != next {
                    tab.hover_url = next;
                }
            }
            tab.session.send_input(input);
        }
    }

    pub fn hover(&mut self, id: u64, inside: bool) {
        if !inside && let Some(i) = self.model().tab_index(id) {
            let tab = &mut self.tabs[i];
            tab.hover_url.clear();
            if let Some(input) = tab.mouse.leave() {
                tab.session.send_input(input);
            }
        }
    }

    pub fn wheel(&mut self, id: u64, event: WheelEvent) -> bool {
        let Some(i) = self.pointer_target(id) else {
            return false;
        };
        if !event.notch
            && !self.is_little()
            && !self.fullscreen
            && self.workspace.spaces.len() > 1
            && self.model().peek_parent().is_none()
            && let Some(dx) = Swipe::horizontal_delta(event.dx, event.dy)
        {
            let direction = self.swipe.push(dx, std::time::Instant::now());
            if direction != 0 {
                self.switch_space(self.workspace.adjacent(direction));
            }
            return true;
        }
        let tab = &mut self.tabs[i];
        let input = tab.mouse.wheel(event, |x, y| hit(&tab.surface, x, y));
        let Some(serial) = tab.session.dispatch_input(input) else {
            return false;
        };
        tab.frames.wait_for_input(serial);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{Browser, BrowserShortcut, Component, Dock, PastePosition};
    use rune::{Env, Runtime};
    use verve_browser::address_bar::UrlEditor;
    use verve_browser::workspace::Tier;

    #[test]
    fn paste_requires_unchanged_address_selection_and_caret() {
        let mut editor = UrlEditor::new("https://example.org");
        editor.focus_select_all("https://example.org");
        let selected = PastePosition::address(&editor);
        editor.edit().select_at(usize::MAX, false, 1);
        let end = PastePosition::address(&editor);
        assert!(selected != end);
        editor.edit().select_at(3, false, 1);
        assert!(end != PastePosition::address(&editor));
    }

    fn last_address_row(height: f32) -> Browser {
        let mut browser = Browser::new(None, false, None).expect("Rune window");
        browser.window_size = (900., height);
        browser.push_deferred("verve://settings".into(), Tier::Today);
        let mut config = browser.workspace.component_config();
        for item in [
            Component::Navigation,
            Component::Favorites,
            Component::Pinned,
            Component::Tabs,
            Component::Spaces,
            Component::TabBar,
            Component::Address,
        ] {
            config.place(item, Dock::Top, None);
        }
        browser.workspace.set_component_config(config);
        browser
    }

    #[test]
    fn native_paste_only_edits_the_focused_address() {
        let mut browser = last_address_row(360.);
        browser.focus_address();
        let mut rt = Runtime::new(
            browser,
            crate::rune_ui::view::window,
            (900., 360.),
            Env::new(false, 1.),
        );
        rt.frame(0.);
        rt.paste("https://例子.test/\r\n");
        rt.frame(0.);
        assert_eq!(rt.state.address.text(), "https://例子.test/");
        assert!(rt.take_clipboard_read_requests().is_empty());
        rt.update(|b, _| {
            let _ = b.address.edit().mark_utf16(None, "输", None);
        });
        rt.paste("ignored");
        rt.frame(0.);
        assert_eq!(rt.state.address.text(), "https://例子.test/输");
        rt.update(|b, _| b.focus_page());
        rt.paste("ignored");
        rt.frame(0.);
        assert_eq!(rt.state.address.text(), "verve://settings");
    }

    #[test]
    fn address_paste_from_menu_and_keyboard_checks_selection_before_delivery() {
        use rune::{ClipboardContent, Key, KeyEvent, Mods};
        use verve_browser::shell::components::Edit;

        let mut rt = Runtime::new(
            last_address_row(360.),
            crate::rune_ui::view::window,
            (900., 360.),
            Env::new(false, 1.),
        );
        rt.frame(0.);
        rt.update(|b, tx| {
            b.open_layout_menu(Some(Component::Address), (32., 60.));
            assert_eq!(b.layout_editor.key("enter"), Some(Edit::PasteAddress));
            b.choose_layout_item(Edit::PasteAddress, tx);
            assert!(b.editing && !b.layout_open());
        });
        let reads = rt.take_clipboard_read_requests();
        assert_eq!(reads.len(), 1);
        assert!(rt.complete_clipboard_read(reads[0].id, ClipboardContent::new("例子.test")));
        rt.frame(0.);
        assert_eq!(rt.state.address.text(), "例子.test");
        rt.update(|b, tx| {
            assert!(b.key_down(
                &KeyEvent {
                    key: Key::Command('v'),
                    mods: if cfg!(target_os = "macos") {
                        Mods::LOGO | Mods::CMD
                    } else {
                        Mods::CTRL | Mods::CMD
                    }
                },
                tx
            ));
            b.address.edit().select_at(0, false, 1);
        });
        let reads = rt.take_clipboard_read_requests();
        assert_eq!(reads.len(), 1);
        assert!(rt.complete_clipboard_read(reads[0].id, ClipboardContent::new("ignored")));
        rt.frame(0.);
        assert_eq!(rt.state.address.text(), "例子.test");
    }

    #[test]
    fn address_completion_previews_and_accepts_a_local_link() {
        use rune::{Key, KeyEvent, Mods, Tx};

        let mut browser = last_address_row(360.);
        browser.focus_address();
        let mut tx = Tx::default();
        let mut event = KeyEvent {
            key: Key::Text("git".into()),
            mods: Mods::NONE,
        };
        assert!(browser.key_down(&event, &mut tx));
        assert_eq!(browser.address.text(), "git");
        assert_eq!(browser.address.completion(), "hub.com");
        event.key = Key::Tab;
        assert!(browser.key_down(&event, &mut tx));
        assert_eq!(browser.address.text(), "github.com");
        assert!(browser.address.completion().is_empty());
        browser.push_deferred(verve_browser::url_bar::START_URL.into(), Tier::Today);
        browser.activate(1);
        assert_eq!(browser.address.text(), "");
        assert!(browser.address.completion().is_empty());
    }

    #[test]
    fn held_enter_after_done_cannot_submit_the_address() {
        use rune::{Key, KeyEvent, Mods, Tx};
        use verve_browser::shell::components::Edit;

        let mut browser = last_address_row(360.);
        browser.focus_address();
        browser.apply_layout(Edit::Start);
        assert!(browser.layout_open());
        let enter = KeyEvent {
            key: Key::Enter,
            mods: Mods::NONE,
        };
        let mut tx = Tx::default();
        assert!(browser.key_down(&enter, &mut tx));
        assert!(!browser.layout_open());
        tx.key_repeat = true;
        assert!(browser.key_down(&enter, &mut tx));
        assert!(browser.editing);
        assert!(browser.key_up(&enter, &mut tx));
        assert!(browser.layout_ui.consumed_key.is_none());
    }

    #[test]
    fn address_shortcut_reveals_the_last_top_row_before_typing() {
        // 360px 窗高可显示五行，底部工具面板占用 162px 时只剩一行。
        for height in [360., 198.] {
            let browser = last_address_row(height);
            let size = browser.window_size;
            let mut rt = Runtime::new(
                browser,
                crate::rune_ui::view::window,
                size,
                Env::new(false, 1.),
            );
            rt.frame(0.);
            rt.update(|b, tx| {
                assert!(b.shortcut(BrowserShortcut::FocusAddress, tx));
                assert!(b.editing);
            });
            rt.frame(1. / 60.);
            let ([_, top, _, area], _) = rt.presented("top-components").expect("top viewport");
            let ([_, y, _, h], _) = rt.presented("address").expect("address field");
            assert!(
                y >= top && y + h <= top + area,
                "address {y}+{h} outside {top}+{area}"
            );
        }
    }

    #[test]
    fn a_short_or_missing_toolbar_falls_back_without_rewriting_the_dock() {
        for height in [146., 160.] {
            let browser = last_address_row(height);
            assert!(!browser.component_visible(Component::Address));
            assert_eq!(
                browser.component_config().dock(Component::Address),
                Dock::Top
            );
            let mut rt = Runtime::new(
                browser,
                crate::rune_ui::view::window,
                (900., height),
                Env::new(false, 1.),
            );
            rt.frame(0.);
            rt.update(|b, tx| {
                assert!(b.shortcut(BrowserShortcut::FocusAddress, tx));
            });
            rt.frame(1. / 60.);
            assert!(rt.presented("top-address").is_some());
        }
    }
}

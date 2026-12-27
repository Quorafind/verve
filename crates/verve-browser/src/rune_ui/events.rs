//! Rune 的按键捕获、输入法、指针与异步剪贴板。编辑、导航与快捷键选择交给 shell。

use rune::{Drag, Ime, KeyEvent, Phase, PointerButton, PointerEvent, Tx, WheelEvent};
use verve_browser::address_bar::AddressKeyOutcome;
use verve_browser::page_guest::MenuEdit;
use verve_browser::shell::commands::{Action, BrowserShortcut, Mode};
use verve_browser::shell::keys::TextClipboard;
use verve_browser::shell::navigation::Navigation;
use verve_browser::shell::panes::Swipe;
use verve_browser::shell::surface::SoftwareSurface;
use verve_dom::NodeId;
use verve_page::{CompositionEvent, ContextMenuParams, PageInput};

use super::{browser::Browser, input};

pub(super) struct Clipboard<'a>(pub(super) &'a mut Tx);

#[derive(PartialEq)]
enum PastePosition {
    Address(String, usize, bool),
    Field(NodeId, verve_dom::Draft),
    Editable(NodeId, u64),
}

impl PastePosition {
    fn address(editor: &verve_browser::address_bar::UrlEditor) -> Self {
        Self::Address(
            editor.text().to_owned(),
            editor.caret(),
            editor.is_selected_all(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::PastePosition;
    use verve_browser::address_bar::UrlEditor;

    #[test]
    fn paste_requires_unchanged_address_selection_and_caret() {
        let mut editor = UrlEditor::new("https://example.org");
        editor.focus_select_all("https://example.org");
        let selected = PastePosition::address(&editor);
        editor.end();
        let end = PastePosition::address(&editor);
        assert!(selected != end);
        editor.move_left();
        assert!(end != PastePosition::address(&editor));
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
        if self.switcher_key(e, tx, true) {
            return true;
        }
        if self.boosts_open() {
            return self.boost_key(e, tx);
        }
        if self.prompt_open() {
            return self.prompt_key(e, tx);
        }
        let shell = input::shell_key(e, tx);
        let key = shell.as_input();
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
        if key.accel() && !key.alt && key.key == "v" {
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
            match self.address.handle_key(key, &mut Clipboard(tx)) {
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

    fn shortcut(&mut self, shortcut: BrowserShortcut, tx: &mut Tx) -> bool {
        use BrowserShortcut::*;
        match shortcut {
            FocusAddress => self.focus_address(),
            ToggleWindowFullscreen => tx.toggle_full_screen(),
            ExitPageFullscreen => self.current().session.exit_fullscreen(),
            StopLoading if self.current().session.is_loading() => {
                self.navigate(Navigation::ReloadOrStop)
            }
            Consume => {}
            Command(action) => self.command(action),
            DismissPeek => self.dismiss_peek(),
            KeepAndFocusAddress => {
                self.keep_peek();
                self.focus_address();
            }
            StopLoading => return false,
        }
        true
    }

    pub fn key_up(&mut self, e: &KeyEvent, tx: &mut Tx) -> bool {
        if self.switcher_key(e, tx, false) {
            return true;
        }
        if self.boosts_open() {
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
            return self
                .keys
                .send((session.id(), session.generation()), input, |event| {
                    session.send_input(event) != 0
                });
        }
        false
    }

    fn paste_target(&self) -> Option<(u64, u64, u64, PastePosition)> {
        if !self.window_active
            || self.console_focused()
            || self.basic_interaction_blocked()
            || self.switcher_open()
            || !self.preedit.is_empty()
        {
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
            if content.text().is_empty() || s.paste_target().as_ref() != Some(&target) {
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
                    s.current()
                        .session
                        .edit_from_menu(params, MenuEdit::Paste(content.text().to_owned()));
                }
            }
        });
    }

    pub fn ime(&mut self, e: &Ime, tx: &mut Tx) -> bool {
        if !self.window_active {
            return false;
        }
        if self.boosts_open() {
            return self.boost_ime(e);
        }
        if self.prompt_open() {
            return self.prompt_ime(e, tx);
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
        let Some(event) = input::ime(e) else {
            return false;
        };
        if self.editing {
            match event {
                CompositionEvent::Update { text, .. } => self.preedit = text,
                CompositionEvent::Commit(text) => {
                    self.preedit.clear();
                    self.address.insert(&text);
                }
                CompositionEvent::Cancel => self.preedit.clear(),
            }
        } else {
            self.current()
                .session
                .send_input(PageInput::Composition(event));
        }
        true
    }

    pub fn focus(&mut self, active: bool, _: &mut Tx) {
        self.window_active = active;
        if !active {
            #[cfg(feature = "devtools")]
            self.blur_console();
            self.cancel_switcher();
            self.cancel_sidebar_drag();
            self.cancel_pane_drag();
            self.keys.clear();
            self.dismiss_popups();
            self.preedit.clear();
            self.cancel_pointer();
        }
        self.sync_focus();
    }

    fn cancel_pointer(&mut self) {
        if let Some(tab) = self.tabs.get_mut(self.active) {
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
            if self.editing || self.console_focused() {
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
            tab.session.send_input(input);
        }
    }

    pub fn moved(&mut self, id: u64, event: PointerEvent, tx: &mut Tx) {
        let Some(i) = self.pointer_target(id) else {
            return;
        };
        let tab = &mut self.tabs[i];
        if let Some(input) = tab.mouse.moved(event, tx, |x, y| hit(&tab.surface, x, y)) {
            tab.session.send_input(input);
        }
    }

    pub fn hover(&mut self, id: u64, inside: bool) {
        if !inside && let Some(i) = self.model().tab_index(id) {
            let tab = &mut self.tabs[i];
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
        tab.session.send_input(input) != 0
    }
}

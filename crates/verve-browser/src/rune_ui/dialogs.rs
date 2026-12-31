//! 网页打开的文件选择框与 `alert`/`confirm`/`prompt` 对话框在 Rune 窗口中的连接。

use std::path::PathBuf;

use rune::{
    Color, El, FileDialogError, FileDialogOptions, FileDialogResult, Ime, KeyEvent, ScrollSpec,
    TextStyle, Tx, col, el, row, text,
};
use verve_browser::page_guest::{DialogCall, FileChoice};
use verve_browser::shell::dialog::{DialogEvent, PageDialog};
use verve_browser::shell::line::{LineEditor, LineUpdate};
use verve_browser::shell::theme::BrowserTheme as Theme;

use super::browser::Browser;
use super::events::Clipboard;
use super::input;
use super::line::{self, Line, Look};
use super::view::label;

const INPUT: &str = "page-dialog-input";

#[derive(Default)]
pub(super) struct DialogState {
    pub active: Option<PageDialog>,
    refocus: bool,
    revision: u64,
}

impl DialogState {
    pub(super) fn is_open(&self) -> bool {
        self.active.is_some()
    }
}

/// 打开系统的文件选择框。
pub(super) fn choose_files(choice: FileChoice, tx: &mut Tx) {
    let options = FileDialogOptions {
        title: choice.title().into(),
        filters: choice.filters(),
        add_to_recent: false,
        ..Default::default()
    };
    if choice.multiple() {
        tx.open_files(options, move |s: &mut Browser, answer, _| {
            s.chosen(&choice, answer);
        });
    } else {
        tx.open_file(
            options,
            move |s: &mut Browser, answer: FileDialogResult, _| {
                s.chosen(&choice, answer.map(|path| path.map(|path| vec![path])));
            },
        );
    }
}

impl Browser {
    fn chosen(
        &mut self,
        choice: &FileChoice,
        answer: Result<Option<Vec<PathBuf>>, FileDialogError>,
    ) {
        let paths = answer.unwrap_or_else(|error| {
            self.toast(error.to_string());
            None
        });
        let paths = paths.unwrap_or_default();
        // 标签可能已经换了位置，由会话认领自己的回答。
        for tab in &self.tabs {
            tab.session.answer_files(choice, paths.clone());
        }
    }

    pub(super) fn open_dialog(&mut self, call: DialogCall) {
        if self.page_dialog.active.is_some() {
            self.cancel_dialog();
        }
        self.dismiss_popups();
        let dialog = PageDialog::new(call);
        let has_input = dialog.has_input();
        self.page_dialog.active = Some(dialog);
        self.page_dialog.refocus = has_input;
        self.page_dialog.revision = self.page_dialog.revision.wrapping_add(1);
        self.focus_page();
    }

    pub(super) fn confirm_dialog(&mut self) {
        self.finish_dialog(true);
    }

    pub(super) fn cancel_dialog(&mut self) {
        self.finish_dialog(false);
    }

    fn finish_dialog(&mut self, confirmed: bool) {
        let Some(dialog) = self.page_dialog.active.take() else {
            return;
        };
        self.page_dialog.refocus = false;
        self.page_dialog.revision = self.page_dialog.revision.wrapping_add(1);
        let (answer, block) = if confirmed {
            dialog.confirm_answer()
        } else {
            dialog.cancel_answer()
        };
        let call = dialog.call();
        if let Some(tab) = self
            .tabs
            .iter_mut()
            .find(|tab| tab.meta.id == call.tab_id())
        {
            tab.session.answer_dialog(call, answer, block);
        }
        self.focus_page();
    }

    fn toggle_dialog_block(&mut self) {
        if let Some(dialog) = self.page_dialog.active.as_mut() {
            dialog.toggle_block_more();
        }
    }

    /// 切换标签或导航后自动取消挂起的对话框，并同步 `prompt` 输入框的焦点。
    pub(super) fn poll_dialog(&mut self, tx: &mut Tx) -> bool {
        let mut changed = false;
        let valid = self.page_dialog.active.as_ref().is_some_and(|dialog| {
            self.tabs
                .get(self.active)
                .is_some_and(|tab| dialog.call().belongs_to(&tab.session))
        });
        if self.page_dialog.active.is_some() && !valid {
            self.cancel_dialog();
            changed = true;
        }
        if std::mem::take(&mut self.page_dialog.refocus) {
            tx.focus_when_shown(INPUT, true);
        } else if self.page_dialog.active.is_none() && tx.focused() == Some(INPUT) {
            tx.blur();
        }
        changed
    }

    fn dialog_target(&self) -> Option<(u64, u64)> {
        let active = self.page_dialog.active.as_ref()?;
        (self.window_active
            && active.has_input()
            && !active.editor().is_some_and(LineEditor::is_composing))
        .then_some((active.call().tab_id(), self.page_dialog.revision))
    }

    pub(super) fn dialog_key(&mut self, e: &KeyEvent, tx: &mut Tx) -> bool {
        let Some(dialog) = self.page_dialog.active.as_mut() else {
            return false;
        };
        let shell = input::shell_key(e, tx);
        let key = shell.as_input();
        if dialog.editor().is_some_and(LineEditor::is_composing) {
            if key.key == "escape"
                && let Some(editor) = dialog.editor_mut()
            {
                let _ = editor.cancel_composition();
            }
            return true;
        }
        if dialog.has_input() && key.accel() && !key.alt && key.key == "v" {
            if let Some(target) = self.dialog_target() {
                tx.read_clipboard(move |s: &mut Self, content, _| {
                    if s.dialog_target() == Some(target)
                        && !content.text().is_empty()
                        && let Some(editor) = s
                            .page_dialog
                            .active
                            .as_mut()
                            .and_then(PageDialog::editor_mut)
                    {
                        let _ = editor.insert(content.text());
                        s.page_dialog.revision = s.page_dialog.revision.wrapping_add(1);
                    }
                });
            }
            return true;
        }
        match dialog.key(key, &mut Clipboard(tx)) {
            DialogEvent::Confirm => self.confirm_dialog(),
            DialogEvent::Cancel => self.cancel_dialog(),
            DialogEvent::Handled => {
                self.page_dialog.revision = self.page_dialog.revision.wrapping_add(1);
            }
            DialogEvent::Propagate => {
                if let Some(text) = key.typed_text()
                    && let Some(editor) = self
                        .page_dialog
                        .active
                        .as_mut()
                        .and_then(PageDialog::editor_mut)
                {
                    let _ = editor.type_text(text);
                    self.page_dialog.revision = self.page_dialog.revision.wrapping_add(1);
                }
            }
        }
        true
    }

    pub(super) fn dialog_ime(&mut self, event: &Ime) -> bool {
        let Some(editor) = self
            .page_dialog
            .active
            .as_mut()
            .and_then(PageDialog::editor_mut)
        else {
            return false;
        };
        let update = line::compose(editor, event);
        self.page_dialog.revision = self.page_dialog.revision.wrapping_add(1);
        update != LineUpdate::Handled
    }

    pub(super) fn cancel_dialog_composition(&mut self) {
        if let Some(editor) = self
            .page_dialog
            .active
            .as_mut()
            .and_then(PageDialog::editor_mut)
        {
            let _ = editor.cancel_composition();
        }
    }

    pub(super) fn dialog_line(&self) -> Option<&LineEditor> {
        self.page_dialog
            .active
            .as_ref()
            .and_then(PageDialog::editor)
    }

    pub(super) fn select_dialog(&mut self, index: usize, extend: bool, clicks: usize) {
        if let Some(editor) = self
            .page_dialog
            .active
            .as_mut()
            .and_then(PageDialog::editor_mut)
        {
            editor.select_at(index, extend, clicks);
            self.page_dialog.revision = self.page_dialog.revision.wrapping_add(1);
        }
    }
}

pub(super) fn overlay(s: &Browser, t: Theme, size: (f32, f32)) -> Option<El> {
    let dialog = s.page_dialog.active.as_ref()?;
    let width = (size.0 - 40.).clamp(280., 420.);
    let mut card = col()
        .key("page-dialog")
        .role("dialog")
        .label(dialog.heading().to_owned())
        .w(width)
        .padding(20.)
        .gap(14.)
        .radius(16.)
        .fill(Color::srgb(t.toolbar))
        .border(1., Color::srgb(t.border))
        .shadow(10., 32., Color::BLACK.alpha(0.28))
        .hit()
        .on_wheel(|_: &mut Browser, _, _| true)
        .child(
            text(dialog.heading().to_owned())
                .font(TextStyle::new(14., 620.).lh(20.))
                .color(Color::srgb(t.text))
                .wrap_anywhere(),
        );

    if !dialog.message().is_empty() {
        card = card.child(
            col()
                .key("page-dialog-message")
                .w_full()
                .max_h(240.)
                .scroll(ScrollSpec::default())
                .child(
                    text(dialog.message().to_owned())
                        .font(TextStyle::new(13., 430.).lh(19.))
                        .color(Color::srgb(t.text))
                        .wrap_anywhere(),
                ),
        );
    }
    if let Some(editor) = dialog.editor() {
        card = card.child(dialog_input(dialog.heading(), editor, t));
    }
    if dialog.can_block_more() {
        card = card.child(dialog_block(dialog.block_more(), t));
    }
    card = card.child(dialog_actions(dialog.has_cancel(), t));

    Some(
        el().key("page-dialog-scrim")
            .absolute(0., 0.)
            .size(size.0, size.1)
            .center()
            .fill(Color::BLACK.alpha(0.28))
            .modal(true, Browser::cancel_dialog)
            .modal_secondary_repost(false)
            .child(card),
    )
}

fn dialog_input(heading: &str, editor: &LineEditor, t: Theme) -> El {
    let look = Look {
        size: 13.,
        height: 18.,
        text: t.text,
        muted: t.muted,
        accent: t.accent,
        focused: true,
    };
    let input = line::field(editor, Line::Dialog, &look, "")
        .role("textbox")
        .label(heading.to_owned())
        .a11y_value(editor.text().to_owned())
        .focusable(true)
        .no_focus_ring();
    row()
        .w_full()
        .h(36.)
        .px(10.)
        .center_y()
        .radius(8.)
        .fill(Color::srgb(t.address))
        .border(1., Color::srgb(t.accent))
        .child(input)
}

fn dialog_block(checked: bool, t: Theme) -> El {
    let box_el = el()
        .size(15., 15.)
        .radius(4.)
        .center()
        .border(1., Color::srgb(if checked { t.accent } else { t.border }))
        .fill(Color::srgb(if checked { t.accent } else { t.address }));
    let box_el = if checked {
        box_el.child(label("✓", 11., 600., t.page))
    } else {
        box_el
    };
    row()
        .key("page-dialog-block")
        .role("checkbox")
        .label(PageDialog::block_label())
        .a11y_selected(checked)
        .gap(8.)
        .center_y()
        .on_press(Browser::toggle_dialog_block)
        .child(box_el)
        .child(
            text(PageDialog::block_label())
                .font(TextStyle::new(12., 430.).lh(16.))
                .color(Color::srgb(t.muted))
                .wrap_anywhere()
                .shrink(),
        )
}

fn dialog_actions(has_cancel: bool, t: Theme) -> El {
    let mut actions = row().w_full().gap(8.).center_y().child(el().grow(1.));
    if has_cancel {
        actions = actions.child(
            row()
                .key("page-dialog-cancel")
                .role("button")
                .label("Cancel")
                .h(32.)
                .px(14.)
                .center()
                .radius(8.)
                .fill(Color::srgb(t.address))
                .border(1., Color::srgb(t.border))
                .hover(Color::srgb(t.tab_hover))
                .on_press(Browser::cancel_dialog)
                .child(label("Cancel", 13., 480., t.text)),
        );
    }
    actions.child(
        row()
            .key("page-dialog-ok")
            .role("button")
            .label("OK")
            .h(32.)
            .px(16.)
            .center()
            .radius(8.)
            .fill(Color::srgb(t.accent))
            .on_press(Browser::confirm_dialog)
            .child(label("OK", 13., 550., t.page)),
    )
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    use rune::{Env, Key, KeyEvent, Mods, Runtime};

    use super::Browser;

    fn serve_html(html: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("loopback listener");
        let url = format!("http://{}/", listener.local_addr().expect("local addr"));
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let _ = stream.read(&mut [0; 4096]);
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                    html.len()
                );
            }
        });
        url
    }

    fn wait_until(rt: &mut Runtime<Browser>, what: &str, mut ready: impl FnMut(&Browser) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let mut done = false;
            rt.update(|b, tx| {
                b.poll(0., tx);
                done = ready(b);
            });
            rt.frame(1. / 60.);
            if done {
                return;
            }
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn rune_prompt_dialog_edits_and_confirms_with_enter() {
        let url = serve_html(
            r#"<!doctype html><title>RuneDialog</title>
            <script>
              window.addEventListener('keydown', () => {
                const name = prompt('Name?', 'old');
                document.title = 'Got:' + name;
              }, { once: true });
            </script>"#,
        );
        let mut browser = Browser::new(None, false, None).expect("Rune window");
        browser.open(url, true);
        let mut rt = Runtime::new(
            browser,
            crate::rune_ui::view::window,
            (960., 640.),
            Env::new(false, 1.),
        );
        wait_until(&mut rt, "page load", |b| {
            !b.current().session.is_loading() && b.current().session.title() == "RuneDialog"
        });

        rt.update(|b, _| {
            b.current().session.send_input(verve_page::PageInput::Key {
                down: true,
                key: verve_dom::Key {
                    key: "x".into(),
                    code: "KeyX".into(),
                    ..Default::default()
                },
            });
        });

        wait_until(&mut rt, "dialog open", |b| b.page_dialog.is_open());
        assert!(rt.presented("page-dialog").is_some());
        assert!(rt.presented("page-dialog-ok").is_some());
        assert!(rt.presented("page-dialog-cancel").is_some());

        rt.update(|b, tx| {
            let typed = KeyEvent {
                key: Key::Text("new".into()),
                mods: Mods::NONE,
            };
            assert!(b.key_down(&typed, tx));
            let enter = KeyEvent {
                key: Key::Enter,
                mods: Mods::NONE,
            };
            assert!(b.key_down(&enter, tx));
        });
        rt.frame(1. / 60.);
        wait_until(&mut rt, "script answer", |b| {
            b.current().session.title() == "Got:new"
        });
    }
}

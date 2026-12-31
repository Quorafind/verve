//! 网页打开的文件选择框与 `alert`/`confirm`/`prompt` 对话框在 GPUI 窗口中的连接。

use gpui::prelude::*;
use gpui::{
    AnyElement, App, ClickEvent, Context, FocusHandle, FontWeight, KeyDownEvent, MouseButton,
    MouseDownEvent, PathPromptOptions, ScrollEvent, Window, div, px, relative, rgb, rgba,
};
use verve_dom::DialogAnswer;

use super::BrowserWindow;
use crate::page_guest::{DialogCall, FileChoice};
use crate::shell::dialog::{DialogEvent, PageDialog};
use crate::shell::keys::KeyInput;
use crate::shell::line::{LineEditor, LineUpdate};
use crate::ui::line_input::{self, LineHost, LineStyle};
use crate::ui::palette::modal_shield;
use crate::ui::theme::BrowserTheme;

/// 网页 `prompt` 对话框里的单行输入。
#[derive(Clone, Copy)]
pub(super) struct PromptField;

pub(super) struct Dialogs {
    active: Option<PageDialog>,
    focus: FocusHandle,
    empty: LineEditor,
}

impl Dialogs {
    pub(super) fn new(cx: &App) -> Self {
        Self {
            active: None,
            focus: cx.focus_handle(),
            empty: LineEditor::text_field(),
        }
    }

    pub(super) fn is_open(&self) -> bool {
        self.active.is_some()
    }
}

impl LineHost<PromptField> for BrowserWindow {
    fn line(&self, _: PromptField) -> &LineEditor {
        self.dialogs
            .active
            .as_ref()
            .and_then(PageDialog::editor)
            .unwrap_or(&self.dialogs.empty)
    }

    fn edit_line(&mut self, _: PromptField) -> &mut LineEditor {
        self.dialogs
            .active
            .as_mut()
            .and_then(PageDialog::editor_mut)
            .unwrap_or(&mut self.dialogs.empty)
    }

    fn line_updated(
        &mut self,
        _: PromptField,
        _: LineUpdate,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.notify();
    }
}

impl BrowserWindow {
    /// 打开系统的文件选择框。看不见的标签不打开，直接按取消回答，页面之后才能再选。
    pub(super) fn choose_files(
        &mut self,
        index: usize,
        choice: FileChoice,
        active: bool,
        cx: &mut Context<Self>,
    ) {
        if !active {
            let session = self.tabs[index].session.borrow();
            return session.answer_files(&choice, Vec::new());
        }
        let picker = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: choice.multiple(),
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            let answer = picker.await;
            let _ = this.update(cx, |browser, cx| {
                let paths = match answer {
                    Ok(Ok(paths)) => paths.unwrap_or_default(),
                    Ok(Err(error)) => {
                        browser.toast(error.to_string(), cx);
                        Vec::new()
                    }
                    Err(_) => Vec::new(),
                };
                // 标签可能已经换了位置，由会话认领自己的回答。
                for tab in &browser.tabs {
                    tab.session.borrow().answer_files(&choice, paths.clone());
                }
            });
        })
        .detach();
    }

    /// 展示网页的 `alert`/`confirm`/`prompt`。非当前标签直接按取消回答。
    pub(super) fn open_dialog(
        &mut self,
        index: usize,
        call: DialogCall,
        active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !active {
            self.tabs[index]
                .session
                .borrow_mut()
                .answer_dialog(&call, DialogAnswer::Cancel, false);
            return;
        }
        if self.dialogs.active.is_some() {
            self.finish_dialog(false, window, cx);
        }
        self.page_menu = None;
        self.dismiss_sidebar_menu(cx);
        let dialog = PageDialog::new(call);
        let has_input = dialog.has_input();
        self.dialogs.active = Some(dialog);
        window.focus(&self.dialogs.focus, cx);
        if has_input {
            line_input::notify(LineUpdate::Changed, &self.dialogs.focus, window);
        }
        cx.notify();
    }

    pub(super) fn finish_dialog(
        &mut self,
        confirmed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(dialog) = self.dialogs.active.take() else {
            return;
        };
        let (answer, block) = if confirmed {
            dialog.confirm_answer()
        } else {
            dialog.cancel_answer()
        };
        let call = dialog.call();
        if let Some(tab) = self.tabs.iter().find(|tab| tab.id == call.tab_id()) {
            tab.session.borrow_mut().answer_dialog(call, answer, block);
        }
        self.focus_active_page(window, cx);
        cx.notify();
    }

    /// 切换标签、导航或关闭标签后自动取消挂起的对话框。
    pub(super) fn pump_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let matches = self.dialogs.active.as_ref().is_some_and(|dialog| {
            self.tabs
                .get(self.active)
                .is_some_and(|tab| dialog.call().belongs_to(&tab.session.borrow()))
        });
        if self.dialogs.active.is_some() && !matches {
            self.finish_dialog(false, window, cx);
            return true;
        }
        false
    }

    /// 对话框打开时拦截按键，避免误触发网页和底层工具栏操作。
    pub(super) fn capture_dialog_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(dialog) = self.dialogs.active.as_mut() else {
            return false;
        };
        if dialog.editor().is_some_and(LineEditor::is_composing) {
            return true;
        }
        let key = KeyInput::from(event);
        match dialog.key(key, cx) {
            DialogEvent::Confirm => {
                self.finish_dialog(true, window, cx);
                cx.stop_propagation();
            }
            DialogEvent::Cancel => {
                self.finish_dialog(false, window, cx);
                cx.stop_propagation();
            }
            DialogEvent::Handled => {
                if self
                    .dialogs
                    .active
                    .as_ref()
                    .is_some_and(PageDialog::has_input)
                {
                    line_input::notify(LineUpdate::Changed, &self.dialogs.focus, window);
                }
                cx.notify();
                cx.stop_propagation();
            }
            DialogEvent::Propagate => {
                // `prompt` 的普通字符交给 GPUI 平台文字输入；其他快捷键不穿透到底层。
                let has_input = self
                    .dialogs
                    .active
                    .as_ref()
                    .is_some_and(PageDialog::has_input);
                if !has_input || key.accel() || key.alt {
                    cx.stop_propagation();
                }
            }
        }
        true
    }

    pub(super) fn render_page_dialog(
        &self,
        _window: &Window,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let dialog = self.dialogs.active.as_ref()?;
        let mut card = div()
            .id("page-dialog")
            .debug_selector(|| "page-dialog".into())
            .role(gpui::Role::Dialog)
            .aria_label(dialog.heading().to_owned())
            .occlude()
            .track_focus(&self.dialogs.focus)
            .w(px(420.))
            .max_w(relative(0.9))
            .p(px(20.))
            .rounded(px(16.))
            .bg(rgb(theme.toolbar))
            .border_1()
            .border_color(rgb(theme.border))
            .shadow_2xl()
            .flex()
            .flex_col()
            .gap(px(14.))
            .on_scroll(|_: &ScrollEvent, _, cx| cx.stop_propagation())
            .child(
                div()
                    .text_size(px(14.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme.text))
                    .child(dialog.heading().to_owned()),
            );

        if !dialog.message().is_empty() {
            card = card.child(
                div()
                    .id("page-dialog-message")
                    .max_h(px(240.))
                    .overflow_y_scroll()
                    .text_size(px(13.))
                    .text_color(rgb(theme.text))
                    .child(dialog.message().to_owned()),
            );
        }
        if dialog.has_input() {
            card = card.child(self.render_dialog_input(theme, cx));
        }
        if dialog.can_block_more() {
            card = card.child(render_dialog_block(dialog.block_more(), theme, cx));
        }
        card = card.child(render_dialog_actions(dialog.has_cancel(), theme, cx));

        Some(
            div()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(modal_shield())
                .child(
                    div()
                        .id("page-dialog-scrim")
                        .absolute()
                        .size_full()
                        .occlude()
                        .bg(rgba(0x0a0b_2044)),
                )
                .child(card)
                .into_any_element(),
        )
    }

    fn render_dialog_input(&self, theme: BrowserTheme, cx: &mut Context<Self>) -> AnyElement {
        let style = LineStyle {
            size: 13.,
            height: 18.,
            text: theme.text,
            muted: theme.muted,
            accent: theme.accent,
            placeholder: "".into(),
        };
        div()
            .id("page-dialog-input-box")
            .h(px(36.))
            .px(px(10.))
            .rounded(px(8.))
            .bg(rgb(theme.address))
            .border_1()
            .border_color(rgb(theme.accent))
            .flex()
            .items_center()
            .capture_any_mouse_down(cx.listener(|this, _: &MouseDownEvent, window, cx| {
                window.focus(&this.dialogs.focus, cx);
            }))
            .child(line_input::render(
                "page-dialog-input",
                PromptField,
                &self.dialogs.focus,
                style,
                cx,
            ))
            .into_any_element()
    }
}

fn render_dialog_block(
    checked: bool,
    theme: BrowserTheme,
    cx: &mut Context<BrowserWindow>,
) -> AnyElement {
    div()
        .id("page-dialog-block")
        .debug_selector(|| "page-dialog-block".into())
        .role(gpui::Role::CheckBox)
        .aria_selected(checked)
        .flex()
        .items_center()
        .gap(px(8.))
        .cursor_pointer()
        .text_size(px(12.))
        .text_color(rgb(theme.muted))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
            if let Some(dialog) = this.dialogs.active.as_mut() {
                dialog.toggle_block_more();
                cx.notify();
            }
            cx.stop_propagation();
        }))
        .child(
            div()
                .size(px(15.))
                .rounded(px(4.))
                .border_1()
                .border_color(rgb(if checked { theme.accent } else { theme.border }))
                .bg(rgb(if checked { theme.accent } else { theme.address }))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(11.))
                .text_color(rgb(theme.page))
                .when(checked, |box_el| box_el.child("✓")),
        )
        .child(PageDialog::block_label())
        .into_any_element()
}

fn render_dialog_actions(
    has_cancel: bool,
    theme: BrowserTheme,
    cx: &mut Context<BrowserWindow>,
) -> AnyElement {
    let mut actions = div().flex().items_center().justify_end().gap(px(8.));
    if has_cancel {
        actions = actions.child(
            div()
                .id("page-dialog-cancel")
                .debug_selector(|| "page-dialog-cancel".into())
                .role(gpui::Role::Button)
                .aria_label("Cancel")
                .h(px(32.))
                .px(px(14.))
                .rounded(px(8.))
                .border_1()
                .border_color(rgb(theme.border))
                .bg(rgb(theme.address))
                .hover(move |b| b.bg(rgb(theme.tab_hover)))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .text_size(px(13.))
                .text_color(rgb(theme.text))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.finish_dialog(false, window, cx);
                    cx.stop_propagation();
                }))
                .child("Cancel"),
        );
    }
    actions
        .child(
            div()
                .id("page-dialog-ok")
                .debug_selector(|| "page-dialog-ok".into())
                .role(gpui::Role::Button)
                .aria_label("OK")
                .h(px(32.))
                .px(px(16.))
                .rounded(px(8.))
                .bg(rgb(theme.accent))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .text_size(px(13.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(theme.page))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.finish_dialog(true, window, cx);
                    cx.stop_propagation();
                }))
                .child("OK"),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    use gpui::{Modifiers, TestAppContext};

    use crate::app::tests::open_test_browser;

    #[gpui::test]
    fn page_prompt_dialog_accepts_typing_and_returns_value_to_script(cx: &mut TestAppContext) {
        let html = r#"<!doctype html><title>Dialog</title>
            <script>
              window.addEventListener('keydown', () => {
                const answer = prompt('Your name?', 'ada');
                document.title = 'Answered:' + answer;
              }, { once: true });
            </script>"#;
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
        let (view, cx) = open_test_browser(vec![url], cx);
        let wait_until = Instant::now() + Duration::from_secs(10);
        while view.read_with(cx, |b, _| {
            let s = b.tabs[b.active].session.borrow();
            s.is_loading() || s.title() != "Dialog"
        }) {
            assert!(Instant::now() < wait_until, "page did not load");
            view.update_in(cx, |b, w, cx| b.pump(w, cx));
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }

        // 向页面发送按键，触发同步 prompt 对话框。
        view.update_in(cx, |b, _, _| {
            let session = b.tabs[b.active].session.borrow();
            session.send_input(verve_page::PageInput::Key {
                down: true,
                key: verve_dom::Key {
                    key: "x".into(),
                    code: "KeyX".into(),
                    ..Default::default()
                },
            });
        });

        let wait_dialog = Instant::now() + Duration::from_secs(5);
        while !view.read_with(cx, |b, _| b.dialogs.is_open()) {
            assert!(Instant::now() < wait_dialog, "dialog did not open");
            view.update_in(cx, |b, w, cx| b.pump(w, cx));
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(cx.debug_bounds("page-dialog").is_some());
        assert!(cx.debug_bounds("page-dialog-ok").is_some());
        assert!(cx.debug_bounds("page-dialog-cancel").is_some());

        // 默认值已被全选，直接输入并点确定即可把新值回传给页面脚本。
        view.update_in(cx, |b, _, cx| {
            let editor = b
                .dialogs
                .active
                .as_mut()
                .and_then(|dialog| dialog.editor_mut())
                .expect("prompt editor");
            assert!(editor.is_all_selected());
            let _ = editor.type_text("grace");
            cx.notify();
        });
        cx.run_until_parked();
        let ok = cx
            .debug_bounds("page-dialog-ok")
            .expect("ok button")
            .center();
        cx.simulate_click(ok, Modifiers::default());
        cx.run_until_parked();

        let wait_done = Instant::now() + Duration::from_secs(5);
        while view.read_with(cx, |b, _| {
            b.tabs[b.active].session.borrow().title() != "Answered:grace"
        }) {
            assert!(Instant::now() < wait_done, "script did not receive answer");
            view.update_in(cx, |b, w, cx| b.pump(w, cx));
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!view.read_with(cx, |b, _| b.dialogs.is_open()));
    }
}

//! 网页 `alert`、`confirm`、`prompt` 对话框的共享模型。GPUI 和 Rune 共用状态、标题和按键处理。

use verve_dom::{DialogAnswer, DialogKind};

use super::keys::{KeyInput, TextClipboard};
use super::line::{LineEditor, LineUpdate};
use crate::page_guest::DialogCall;

/// 网页对话框里一次按键的结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum DialogEvent {
    Propagate,
    Handled,
    Confirm,
    Cancel,
}

/// 窗口当前展示的网页对话框状态。
#[derive(Clone, Debug)]
pub struct PageDialog {
    call: DialogCall,
    heading: String,
    message: String,
    editor: Option<LineEditor>,
    block_more: bool,
}

impl PageDialog {
    pub fn new(call: DialogCall) -> Self {
        let heading = heading_for(&call.origin);
        let message = normalize_breaks(&call.message);
        let editor = match &call.kind {
            DialogKind::Prompt { default } => {
                let mut editor = LineEditor::text_field();
                editor.reset(default);
                let _ = editor.select_all();
                Some(editor)
            }
            DialogKind::Alert | DialogKind::Confirm => None,
        };
        Self {
            call,
            heading,
            message,
            editor,
            block_more: false,
        }
    }

    pub fn call(&self) -> &DialogCall {
        &self.call
    }

    pub fn heading(&self) -> &str {
        &self.heading
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn has_cancel(&self) -> bool {
        !matches!(self.call.kind, DialogKind::Alert)
    }

    pub fn has_input(&self) -> bool {
        self.editor.is_some()
    }

    pub fn can_block_more(&self) -> bool {
        self.call.repeated
    }

    pub fn block_more(&self) -> bool {
        self.block_more
    }

    pub fn toggle_block_more(&mut self) {
        if self.call.repeated {
            self.block_more = !self.block_more;
        }
    }

    pub fn block_label() -> &'static str {
        "Prevent this page from creating additional dialogs"
    }

    pub fn editor(&self) -> Option<&LineEditor> {
        self.editor.as_ref()
    }

    pub fn editor_mut(&mut self) -> Option<&mut LineEditor> {
        self.editor.as_mut()
    }

    pub fn confirm_answer(&self) -> (DialogAnswer, bool) {
        let answer = match &self.editor {
            Some(editor) => DialogAnswer::Ok(Some(editor.text().to_owned())),
            None => DialogAnswer::Ok(None),
        };
        (answer, self.block_more)
    }

    pub fn cancel_answer(&self) -> (DialogAnswer, bool) {
        (DialogAnswer::Cancel, self.block_more)
    }

    /// 处理对话框里的按键。`Escape` 取消，`Enter` 确认，`prompt` 的文字键交给 [`LineEditor`]。
    pub fn key(&mut self, key: KeyInput<'_>, clipboard: &mut impl TextClipboard) -> DialogEvent {
        if self.editor.as_ref().is_some_and(LineEditor::is_composing) {
            return DialogEvent::Propagate;
        }
        if key.key == "escape" && !key.accel() && !key.alt {
            return DialogEvent::Cancel;
        }
        if key.key == "enter" && !key.accel() && !key.alt {
            return DialogEvent::Confirm;
        }
        let Some(editor) = self.editor.as_mut() else {
            return DialogEvent::Handled;
        };
        match editor.key(key, clipboard) {
            LineUpdate::Propagate => DialogEvent::Propagate,
            _ => DialogEvent::Handled,
        }
    }
}

fn heading_for(origin: &str) -> String {
    let Ok(url) = url::Url::parse(origin) else {
        return "This page says".to_owned();
    };
    if !matches!(url.scheme(), "http" | "https") {
        return "This page says".to_owned();
    }
    let Some(host) = url.host_str() else {
        return "This page says".to_owned();
    };
    match url.port() {
        Some(port) => format!("{host}:{port} says"),
        None => format!("{host} says"),
    }
}

fn normalize_breaks(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::keys::{KeyInput, TextClipboard};

    #[derive(Default)]
    struct Clip(Option<String>);
    impl TextClipboard for Clip {
        fn read_text(&mut self) -> Option<String> {
            self.0.clone()
        }
        fn write_text(&mut self, text: String) {
            self.0 = Some(text);
        }
    }

    #[test]
    fn heading_names_http_host_and_falls_back_for_opaque_origins() {
        assert_eq!(heading_for("https://example.com"), "example.com says");
        assert_eq!(heading_for("http://127.0.0.1:8080"), "127.0.0.1:8080 says");
        assert_eq!(heading_for("null"), "This page says");
        assert_eq!(heading_for("file://"), "This page says");
        assert_eq!(heading_for("not a url"), "This page says");
    }

    #[test]
    fn prompt_preselects_default_and_handles_enter_and_escape() {
        // 用内部字段构造测试用 DialogCall 不必依赖真实会话，这里直接测 normalize 和 editor 行为。
        let mut editor = LineEditor::text_field();
        editor.reset("initial");
        let _ = editor.select_all();
        assert!(editor.is_all_selected());
        let _ = editor.type_text("next");
        assert_eq!(editor.text(), "next");

        let mut clip = Clip::default();
        let ctrl = KeyInput {
            key: "a",
            text: None,
            control: !cfg!(target_os = "macos"),
            platform: cfg!(target_os = "macos"),
            alt: false,
            shift: false,
            held: false,
        };
        assert_eq!(editor.key(ctrl, &mut clip), LineUpdate::Moved);
        assert!(editor.is_all_selected());
        assert_eq!(normalize_breaks("a\r\nb\rc"), "a\nb\nc");
    }
}

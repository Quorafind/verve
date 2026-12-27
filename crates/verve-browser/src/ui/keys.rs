//! GPUI 输入适配。外壳只借用事件中的逻辑键和文本，剪贴板按操作读取。

use gpui::{ClipboardItem, Context, KeyDownEvent};

use crate::address_bar::{AddressKeyOutcome, UrlEditor};
use crate::shell::keys::{KeyInput, TextClipboard};

impl<'a> From<&'a KeyDownEvent> for KeyInput<'a> {
    fn from(event: &'a KeyDownEvent) -> Self {
        let stroke = &event.keystroke;
        Self {
            key: &stroke.key,
            text: stroke.key_char.as_deref(),
            control: stroke.modifiers.control,
            platform: stroke.modifiers.platform,
            alt: stroke.modifiers.alt,
            shift: stroke.modifiers.shift,
            held: event.is_held,
        }
    }
}

impl<T> TextClipboard for Context<'_, T> {
    fn read_text(&mut self) -> Option<String> {
        self.read_from_clipboard().and_then(|item| item.text())
    }

    fn write_text(&mut self, text: String) {
        self.write_to_clipboard(ClipboardItem::new_string(text));
    }
}

pub fn handle_key<T>(
    editor: &mut UrlEditor,
    event: &KeyDownEvent,
    cx: &mut Context<T>,
) -> AddressKeyOutcome {
    editor.handle_key(event.into(), cx)
}

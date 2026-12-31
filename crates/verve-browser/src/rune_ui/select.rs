//! Rune 只负责将选择框画到网页上方。弹层的位置、命中、键盘选择与提交由网页视图共用。

use std::time::Instant;

use rune::{Color, El, Phase, TextStyle, col, el, row, text};
use verve_browser::shell::keys::KeyInput;
use verve_browser::shell::theme::BrowserTheme;
use verve_webview::popup::{EDGE, Outcome, Popup, ROW, Row};

use super::browser::Browser;

impl Browser {
    /// 同一帧的快照决定焦点，绘制清单决定锚点和选项。切换文档时不沿用旧节点。
    pub fn refresh_select(&mut self) {
        if self.layout_open() {
            self.close_select();
            return;
        }
        let surface = &mut self.tabs[self.active].surface;
        let request = surface.open_select.take();
        if request.is_none() && self.select.is_none() {
            return;
        }
        self.select = match (&surface.snapshot, &surface.list) {
            (Some(snapshot), Some(list)) if !self.editing && self.page_menu.is_none() => {
                match request {
                    Some(id) => Popup::from_page(id, snapshot, list),
                    None => self.select.take().and_then(|p| p.refresh(snapshot, list)),
                }
            }
            _ => None,
        };
        surface.pointer_blocked = self.select.is_some();
    }

    pub fn close_select(&mut self) {
        // 关闭最后一个标签后，宿主可能正在创建替补标签，还没有可访问的活动页。
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.surface.open_select = None;
            if self.select.is_some() {
                tab.surface.pointer_blocked = false;
            }
        }
        self.select = None;
    }

    fn apply_select(&mut self, outcome: Outcome) {
        let input = outcome.apply(&mut self.select);
        let tab = &mut self.tabs[self.active];
        tab.surface.pointer_blocked = self.select.is_some();
        if let Some(input) = input {
            tab.session.send_input(input);
        }
    }

    pub fn select_key(&mut self, key: KeyInput<'_>) -> bool {
        let Some(popup) = &mut self.select else {
            return false;
        };
        let outcome = popup.key(page_key(key), key.alt, Instant::now());
        self.apply_select(outcome);
        true
    }
}

/// 外壳使用小写逻辑键名，选择框接收 DOM KeyboardEvent.key 和布局产生的实际文字。
fn page_key(input: KeyInput<'_>) -> &str {
    match input.key {
        "space" => " ",
        "f4" => "F4",
        key => verve_dom::keys::accelerator_code(key)
            .or(input.text)
            .unwrap_or(if input.accel() { "" } else { key }),
    }
}

fn entry(popup: &Popup, item: &Row, t: BrowserTheme) -> El {
    let line = row().w_full().h(ROW).center_y().px(6.);
    let (line, label, weight, ink) = match *item {
        Row::Group(ref label) => (line, label, 700., t.text),
        Row::Option(i) => {
            let option = &popup.options[i];
            let mut line = line
                .key(format!("select-option-{i}"))
                .role("option")
                .label(option.label.clone())
                .a11y_selected(option.selected)
                .disabled(option.disabled);
            if option.group.is_some() {
                line = line.pl(16.);
            }
            if popup.active == Some(i) && !option.disabled {
                line = line.fill(Color::srgb(t.accent).alpha(0.22));
            }
            let ink = if option.disabled { t.muted } else { t.text };
            (line, &option.label, 400., ink)
        }
    };
    line.child(
        text(label.clone())
            .font(TextStyle::new(13., weight))
            .color(Color::srgb(ink))
            .shrink()
            .truncate(),
    )
}

pub(super) fn overlay(s: &Browser, t: BrowserTheme) -> Option<El> {
    let popup = s.select.as_ref()?;
    let rect = popup.rect;
    let [x, y] = s.current().origin;
    let panel = col()
        .key("page-select")
        .role("listbox")
        .absolute(x + rect.x, y + rect.y)
        .size(rect.width.min(s.current().viewport.0), rect.height)
        .padding(EDGE)
        .fill(Color::srgb(t.page))
        .border(EDGE, Color::srgb(t.muted))
        .shadow(4., 12., Color::BLACK.alpha(0.18))
        .children(
            popup
                .visible_rows()
                .iter()
                .map(|item| entry(popup, item, t)),
        );

    // 全窗命中层拦截外部点击，再把事件换算回该分栏的页面坐标。
    Some(
        el().key("select-overlay")
            .absolute(0., 0.)
            .w_full()
            .h_full()
            .hit()
            .on_drag(move |s: &mut Browser, d, tx| {
                if d.phase == Phase::Down
                    && let Some(popup) = &s.select
                {
                    let outcome = popup.press(d.x - x, d.y - y);
                    s.apply_select(outcome);
                    tx.instant();
                }
            })
            .on_pointer_move_local(move |s: &mut Browser, point, tx| {
                if let Some(popup) = &mut s.select {
                    popup.hover(point.x - x, point.y - y);
                    tx.instant();
                }
            })
            .on_wheel(move |s: &mut Browser, e, tx| {
                if let Some(popup) = &mut s.select
                    && popup.contains(e.x - x, e.y - y)
                    && !e.cancelled
                {
                    // Rune 的滚轮增量表示内容平移方向，正值对应更靠前的选项。
                    popup.scroll((-e.dy / 40.).round().clamp(-3., 3.) as i32);
                    tx.instant();
                }
                true
            })
            .on_secondary_press(|s: &mut Browser, _, _| s.close_select())
            .on_middle_press(|s: &mut Browser| s.close_select())
            .preserve_focus_on_press(true)
            .child(panel),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn popup_receives_dom_names_and_layout_text() {
        for (key, expected) in [
            ("up", "ArrowUp"),
            ("down", "ArrowDown"),
            ("pageup", "PageUp"),
            ("pagedown", "PageDown"),
            ("tab", "Tab"),
            ("enter", "Enter"),
            ("escape", "Escape"),
            ("space", " "),
            ("f4", "F4"),
        ] {
            assert_eq!(
                page_key(KeyInput {
                    key,
                    ..Default::default()
                }),
                expected
            );
        }
        let key = KeyInput {
            key: "a",
            text: Some("苹"),
            ..Default::default()
        };
        assert_eq!(page_key(key), "苹");
        assert_eq!(
            page_key(KeyInput {
                platform: true,
                text: None,
                ..key
            }),
            ""
        );
    }

    #[test]
    fn grouped_options_keep_page_indices_across_rune_rows_and_keyboard_selection() {
        use verve_dom::Rect;
        use verve_layout::SelectOption;
        use verve_page::PageInput;

        let options = ["Apple", "Banana", "Cherry"].map(|label| SelectOption {
            value: label.into(),
            label: label.into(),
            selected: label == "Apple",
            disabled: label == "Banana",
            group: Some("Fruit".into()),
        });
        let mut popup = Popup::open(
            7,
            options.into(),
            Rect::new(5., 5., 120., 20.),
            (400., 300.),
        );
        let press = |popup: &mut Popup, key| {
            popup.key(
                page_key(KeyInput {
                    key,
                    ..Default::default()
                }),
                false,
                Instant::now(),
            )
        };
        assert_eq!(press(&mut popup, "down"), Outcome::Keep);
        let rows = popup.visible_rows();
        assert!(matches!(rows[0], Row::Group(_)));
        let last = entry(&popup, &rows[3], BrowserTheme::new(false));
        assert_eq!(last.key_ref(), Some("select-option-2"));
        let outcome = press(&mut popup, "enter");
        let mut open = Some(popup);
        assert!(matches!(
            outcome.apply(&mut open),
            Some(PageInput::Choose {
                select: 7,
                index: 2
            })
        ));
        assert!(open.is_none());
    }
}

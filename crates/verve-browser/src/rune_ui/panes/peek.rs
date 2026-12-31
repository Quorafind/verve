//! Peek 是覆盖在来源页面上的临时标签。保留和转分屏都复用现有页面会话。

use rune::{Color, El, col, el, row};
use verve_browser::page_guest::Opening;
use verve_browser::shell::icons::ChromeIcon as Icon;
use verve_browser::shell::layout::truncate_title;
use verve_browser::shell::navigation::Navigation;
use verve_browser::shell::panes::{PEEK_HEADER, PEEK_INSET, PEEK_RADIUS, PeekLayout};
use verve_browser::shell::theme::BrowserTheme as Theme;
use verve_browser::workspace::Tier;

use super::{Browser, SPLIT_LIMIT, icon, view};

impl Browser {
    pub(crate) fn open_peek(&mut self, url: String, opening: Opening) {
        if self.is_little() {
            self.open_from(url, opening);
            return;
        }
        if self.model().peek_parent().is_some() {
            self.navigate(Navigation::Link(&url, &opening));
            return;
        }
        self.cancel_pane_drag();
        if self.fullscreen {
            self.current().session.exit_fullscreen();
            self.fullscreen = false;
        }
        let parent = self.current().meta.id;
        let id = self.push_tab(url, Tier::Peek { parent }, opening);
        if let Some(index) = self.model().tab_index(id) {
            self.activate(index);
        }
    }

    pub(crate) fn dismiss_peek(&mut self) {
        if self.model().peek_parent().is_some() {
            self.close(self.current().meta.id);
        }
    }

    pub(crate) fn keep_peek(&mut self) {
        if self.model().peek_parent().is_some() {
            self.tabs[self.active].meta.tier = Tier::Today;
            self.activate(self.active);
        }
    }

    fn split_peek(&mut self) {
        let scope = self.model();
        let Some(parent) = scope.peek_parent() else {
            return;
        };
        if self.fullscreen
            || self.is_little()
            || !scope
                .tab_index(parent)
                .is_some_and(|i| scope.tab_visible(i))
        {
            return;
        }
        // 四栏已满时不改变标签层级，原会话仍能继续预览、保留或关闭。
        let target = self.current().meta.id;
        if self
            .workspace
            .current_mut()
            .split
            .insert(parent, target, false)
        {
            self.keep_peek();
        } else {
            self.toast(SPLIT_LIMIT);
        }
    }
}

pub(crate) fn peek(s: &Browser, t: Theme, window: (f32, f32)) -> Option<El> {
    s.model().peek_parent()?;
    if s.fullscreen {
        return None;
    }
    let layout = PeekLayout::new(window);
    let (width, height) = layout.card;
    let (w, h) = layout.viewport;
    let page = view::page(s, s.active, t, 0.).clip_corners(s.model().page_corners(s.active));
    let card = col()
        .key("peek-card")
        .role("dialog")
        .label("Peek")
        .absolute((window.0 - width) * 0.5, (window.1 - height) * 0.5)
        .size(width, height)
        .padding(1.)
        .radius(PEEK_RADIUS)
        .border(1., Color::srgb(t.border))
        .shadow(8., 28., Color::BLACK.alpha(0.21))
        .fill(Color::srgb(t.toolbar))
        .no_window_drag()
        .hit()
        .modal(true, Browser::dismiss_peek)
        .modal_secondary_repost(false)
        .child(header(s, t, width))
        .child(
            row()
                .w_full()
                .h(h)
                .px(PEEK_INSET)
                .child(el().size(w, h).child(page)),
        );
    let card = if let Some(pill) = view::status_pill(s, t, (width, height)) {
        card.child(pill)
    } else {
        card
    };

    Some(
        el().key("peek-scrim")
            .absolute(0., 0.)
            .size(window.0, window.1)
            .fill(Color::srgb(0x11152a).alpha(0.4))
            .no_window_drag()
            .child(card),
    )
}

fn header(s: &Browser, t: Theme, width: f32) -> El {
    let accent = Color::srgb(t.accent);
    let mut bar = row().w_full().h(PEEK_HEADER).px(12.).gap(10.).center_y();
    if width >= 280. {
        bar = bar
            .child(icon(Icon::Eye, 16., accent))
            .child(view::label("Peek", 12., 600., t.text));
    }
    let action = |key: &'static str, img, name: &'static str, press: fn(&mut Browser)| {
        let button = row()
            .key(key)
            .role("button")
            .label(name)
            .h(26.)
            .px(8.)
            .gap(5.)
            .center_y()
            .radius(7.)
            .fill(Color::srgb(t.tab_active))
            .hover(Color::srgb(t.tab_hover))
            .on_press(press)
            .child(icon(img, 13., accent));
        if width >= 420. {
            button.child(view::label(name, 12., 500., t.accent))
        } else {
            button
        }
    };
    let url = truncate_title(s.current().session.url(), 128);
    bar.child(
        view::label(url, 12., 400., t.muted)
            .min_w(0.)
            .grow(1.)
            .shrink(),
    )
    .child(action(
        "split-peek",
        Icon::Split,
        "Open in split",
        Browser::split_peek,
    ))
    .child(action(
        "keep-peek",
        Icon::External,
        "Keep as tab",
        Browser::keep_peek,
    ))
    .child(
        el().key("close-peek")
            .role("button")
            .label("Close preview")
            .size(26., 26.)
            .center()
            .radius(7.)
            .hover(Color::srgb(t.tab_hover))
            .on_press(Browser::dismiss_peek)
            .child(icon(Icon::TabClose, 14., Color::srgb(t.text))),
    )
}

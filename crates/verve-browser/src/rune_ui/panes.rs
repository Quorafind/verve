//! Rune 只负责组合页面与接收拖放。标签作用域、分栏尺寸和 Peek 父子关系来自共享模型。

mod peek;
mod resize;

pub(super) use peek::peek;

use rune::{Color, El, col, el, row};
use verve_browser::shell::icons::ChromeIcon as Icon;
use verve_browser::shell::layout::{CONTENT_RADIUS, truncate_title};
use verve_browser::shell::panes::PANE_HEADER;
use verve_browser::shell::theme::BrowserTheme as Theme;
use verve_browser::url_bar::START_URL;
use verve_browser::workspace::{Split, Tier};

use super::{browser::Browser, icons::icon, sidebar::dragged_tab, view};

const SPLIT_LIMIT: &str = "Up to four pages fit in one split view.";

#[derive(Default)]
pub(super) struct Panes {
    drag: Option<resize::Resize>,
    drop_at: Option<(u64, bool)>,
}

impl Panes {
    pub(super) fn dragging(&self) -> bool {
        self.drag.is_some()
    }
}

impl Browser {
    pub(super) fn split_with(&mut self, host: u64, target: u64, left: bool) {
        self.panes.drop_at = None;
        let scope = self.model();
        if host == target || self.is_little() || self.fullscreen || scope.peek_parent().is_some() {
            return;
        }
        // 在侧栏将两个尚未激活的标签分屏时，也要校验双方所在的空间和账号。
        let Some(index) = scope.tab_index(target).filter(|&i| scope.tab_in_scope(i)) else {
            return;
        };
        if !scope.tab_index(host).is_some_and(|i| scope.tab_in_scope(i)) {
            return;
        }
        self.cancel_pane_drag();
        if !self
            .workspace
            .current_mut()
            .split
            .insert(host, target, left)
        {
            self.toast(SPLIT_LIMIT);
            return;
        }
        self.activate(index);
    }

    pub(super) fn open_new_pane(&mut self) {
        if self.is_little() || self.model().peek_parent().is_some() {
            return;
        }
        if self.fullscreen {
            self.current().session.exit_fullscreen();
            self.fullscreen = false;
        }
        if self.model().split_active() && self.workspace.current().split.panes.len() >= Split::LIMIT
        {
            self.toast(SPLIT_LIMIT);
            return;
        }
        let host = self.current().meta.id;
        let id = self.push_deferred(START_URL.to_owned(), Tier::Today);
        self.split_with(host, id, false);
        self.focus_address();
    }

    pub(super) fn end_split(&mut self) {
        self.cancel_pane_drag();
        self.workspace.current_mut().split.panes.clear();
        self.activate(self.active);
    }

    fn detach_pane(&mut self, id: u64) {
        let scope = self.model();
        let split = &self.workspace.current().split;
        if !scope.split_active() || scope.peek_parent().is_some() || !split.contains(id) {
            return;
        }
        let selected = if self.current().meta.id == id {
            let Some(other) = split
                .panes
                .iter()
                .filter(|p| p.id != id)
                .filter_map(|p| scope.tab_index(p.id))
                .find(|&i| scope.tab_in_scope(i))
            else {
                return;
            };
            other
        } else {
            self.active
        };
        self.cancel_pane_drag();
        self.workspace.current_mut().split.remove(id);
        self.activate(selected);
    }
}

pub(super) fn pages(
    s: &Browser,
    t: Theme,
    window: (f32, f32),
    content: (f32, f32),
    scale: f32,
) -> El {
    let scope = s.model();
    let split = scope.split_active();
    let mut viewport = row()
        .key("browser-viewport")
        .size(content.0, content.1)
        .clip_rounded(if s.fullscreen { 0. } else { CONTENT_RADIUS })
        .fill(Color::srgb(t.page));
    let sizes = scope.pane_viewports(window, content, scale);
    for (slot, (index, (width, height))) in sizes.into_iter().enumerate() {
        let tab = &s.tabs[index];
        if !s.fullscreen && matches!(tab.meta.tier, Tier::Peek { .. }) {
            // Peek 独立于窗口内容区挂载，不能在底层重复创建页面和输入目标。
            continue;
        }
        if slot > 0 {
            viewport = viewport.child(resize::divider(s, t, slot - 1, content.0, scale));
        }
        let mut pane = col()
            .key(format!("pane-{}", tab.meta.id))
            .size(width, content.1)
            .min_w(0.)
            .clip_rounded(0.);
        if split {
            pane = pane.child(header(s, t, index, width));
        }
        let page = view::page(s, index, t, 0.).clip_corners(scope.page_corners(index));
        pane = pane.child(el().key("pane-content").size(width, height).child(page));
        if !s.fullscreen && !s.is_little() && scope.peek_parent().is_none() {
            pane = drop_target(s, pane, tab.meta.id, width, t);
        }
        viewport = viewport.child(pane);
    }
    if let Some(indicator) = resize::indicator(s, t, content.0, scale) {
        viewport = viewport.child(indicator);
    }
    viewport
}

fn header(s: &Browser, t: Theme, index: usize, width: f32) -> El {
    let tab = &s.tabs[index];
    let id = tab.meta.id;
    let selected = s.model().base_id() == Some(id);
    let accent = if selected { t.accent } else { t.muted };
    let title = truncate_title(tab.display_title(&s.workspace), 100);
    let mut activate = row()
        .key(format!("pane-header-{id}"))
        .role("button")
        .label(&title)
        .min_w(0.)
        .grow(1.)
        .shrink()
        .h_full()
        .gap(8.)
        .center_y()
        .on_press(move |b: &mut Browser| b.select(id));
    if width >= 90. {
        let img = if tab.session.internal_page().is_some() {
            Icon::Settings
        } else {
            Icon::Globe
        };
        activate = activate.child(icon(img, 13., Color::srgb(accent)));
    }
    let detach = el()
        .key(format!("detach-{id}"))
        .role("button")
        .label("Remove from split")
        .size(21., 21.)
        .center()
        .radius(6.)
        .hover(Color::srgb(t.tab_hover))
        .on_press(move |b: &mut Browser| b.detach_pane(id))
        .child(icon(Icon::ClosePane, 14., Color::srgb(t.muted)));
    row()
        .key("pane-controls")
        .w_full()
        .h(PANE_HEADER)
        .px(if width >= 80. { 9. } else { 3. })
        .center_y()
        .fill(Color::srgb(if selected { t.tab_active } else { t.chrome }))
        .child(activate.child(view::label(title, 12., 450., t.text).min_w(0.).shrink()))
        .child(detach)
        .child(
            el().absolute(0., PANE_HEADER - 1.)
                .w_full()
                .h(1.)
                .fill(Color::srgb(if selected { t.accent } else { t.border })),
        )
}

fn drop_target(s: &Browser, pane: El, host: u64, width: f32, t: Theme) -> El {
    let mut pane = pane
        .accepts_payload(move |b: &Browser, payload| {
            dragged_tab(b, payload).is_some_and(|id| id != host)
        })
        .on_payload_hover(move |b: &mut Browser, hover, _| {
            if let Some(p) = hover.point() {
                b.panes.drop_at = Some((host, p.x < p.w * 0.5));
            } else if b.panes.drop_at.is_some_and(|(id, _)| id == host) {
                b.panes.drop_at = None;
            }
        })
        .on_payload_drop(move |b: &mut Browser, payload, p, _| {
            b.panes.drop_at = None;
            if let Some(target) = dragged_tab(b, payload) {
                b.split_with(host, target, p.x < p.w * 0.5);
            }
        });
    if let Some((id, left)) = s.panes.drop_at
        && id == host
    {
        let half = width * 0.5;
        pane = pane.child(
            el().key("pane-drop")
                .absolute(if left { 0. } else { half }, 0.)
                .w(half)
                .h_full()
                .radius(12.)
                .fill(Color::srgb(t.accent).alpha(0.14))
                .border(2., Color::srgb(t.accent)),
        );
    }
    pane
}

//! Rune 只负责组合页面与接收拖放。标签作用域、分栏尺寸和 Peek 父子关系来自共享模型。

mod peek;
mod resize;

pub(super) use peek::peek;

use rune::{Color, El, col, el, row};
#[cfg(feature = "devtools")]
use verve_browser::shell::console::ConsoleDock;
use verve_browser::shell::icons::ChromeIcon as Icon;
use verve_browser::shell::layout::CONTENT_RADIUS;
use verve_browser::shell::theme::BrowserTheme as Theme;
use verve_browser::url_bar::START_URL;
use verve_browser::workspace::Tier;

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

    pub(super) fn clear_drop(&mut self) {
        self.drop_at = None;
    }
}

impl Browser {
    pub(super) fn split_with(&mut self, host: u64, target: u64, left: bool) {
        self.apply_split(host, target, left, None);
    }

    fn apply_split(&mut self, host: u64, target: u64, left: bool, page_width: Option<f32>) {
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
        let split = &mut self.workspace.current_mut().split;
        let inserted = match page_width {
            Some(width) => split.insert_at_page(host, target, left, width),
            None => split.insert(host, target, left),
        };
        if !inserted {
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
        if !self.model().can_add_pane() {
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

    pub(super) fn detach_pane(&mut self, id: u64) {
        let Some(selected) = self.model().after_detaching_pane(id) else {
            return;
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
    let viewport_corners = if s.fullscreen {
        [0.; 4]
    } else {
        #[cfg(feature = "devtools")]
        match s.console_dock() {
            Some(ConsoleDock::Bottom) => [CONTENT_RADIUS, CONTENT_RADIUS, 0., 0.],
            Some(ConsoleDock::Top) => [0., 0., CONTENT_RADIUS, CONTENT_RADIUS],
            Some(ConsoleDock::Right) => [CONTENT_RADIUS, 0., 0., CONTENT_RADIUS],
            Some(ConsoleDock::Left) => [0., CONTENT_RADIUS, CONTENT_RADIUS, 0.],
            None => [CONTENT_RADIUS; 4],
        }
        #[cfg(not(feature = "devtools"))]
        {
            [CONTENT_RADIUS; 4]
        }
    };
    let mut viewport = row()
        .key("browser-viewport")
        .size(content.0, content.1)
        .clip_corners(viewport_corners)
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
            // 切页时旧文档已卸载，不应再与新页面交叉淡化。页内动效仍由网页控制。
            .transition(rune::Transition::none())
            .mount_whole()
            .size(width, content.1)
            .min_w(0.)
            .clip_rounded(0.);
        let page = view::page(s, index, t, 0.).clip_corners(s.page_corners(index));
        pane = pane.child(el().key("pane-content").size(width, height).child(page));
        if split && index == s.active {
            // 焦点标记不参与高度分配，网页顶端仍可点击。
            pane = pane.child(
                el().key(format!("pane-active-{}", tab.meta.id))
                    .absolute(0., 0.)
                    .w_full()
                    .h(2.)
                    .fill(Color::srgb(t.accent)),
            );
        }
        if !s.fullscreen && !s.is_little() && scope.peek_parent().is_none() {
            pane = drop_target(s, pane, tab.meta.id, (width, height), content.0, t);
        }
        viewport = viewport.child(pane);
    }
    if let Some(indicator) = resize::indicator(s, t, content.0, scale) {
        viewport = viewport.child(indicator);
    }
    if !s.fullscreen
        && scope.peek_parent().is_none()
        && let Some(pill) = view::status_pill(s, t, content)
    {
        viewport = viewport.child(pill);
    }
    viewport
}

fn drop_target(
    s: &Browser,
    pane: El,
    host: u64,
    (width, height): (f32, f32),
    content_width: f32,
    t: Theme,
) -> El {
    let mut pane = pane
        .accepts_payload(move |b: &Browser, payload| {
            dragged_tab(b, payload).is_some_and(|id| b.model().can_drop_on_page(host, id))
        })
        .on_payload_hover(move |b: &mut Browser, hover, tx| {
            if let Some(p) = hover.point() {
                let next = Some((host, p.x < p.w * 0.5));
                // Rune 默认会插值绝对定位。跨越中线时必须让预览立即跳到可放置的半区。
                if b.panes.drop_at != next {
                    tx.instant();
                }
                // 拖出悬浮侧栏时，立即露出其下的完整网页，最左一栏也能接收放置。
                b.sidebar_hover = false;
                b.hover_due = None;
                b.panes.drop_at = next;
            } else if b.panes.drop_at.is_some_and(|(id, _)| id == host) {
                tx.instant();
                b.panes.drop_at = None;
            }
        })
        .on_payload_drop(move |b: &mut Browser, payload, p, tx| {
            b.panes.drop_at = None;
            if let Some(target) = dragged_tab(b, payload)
                && b.model().can_drop_on_page(host, target)
            {
                // 在网页区只拆开被指向的那一栏。松手时重新取左右位置，不复用上一帧落点。
                tx.instant();
                b.apply_split(host, target, p.x < p.w * 0.5, Some(content_width));
            }
        });
    if let Some((id, left)) = s.panes.drop_at
        && id == host
    {
        pane = pane.child(drop_preview(width, height, left, t));
    }
    pane
}

fn drop_preview(width: f32, height: f32, left: bool, t: Theme) -> El {
    let half = width * 0.5;
    let inset = 6_f32.min(half * 0.1).min(height * 0.1);
    let accent = Color::srgb(t.accent);
    let mut preview = el()
        .key("pane-drop")
        .transition(rune::Transition::none())
        .absolute(if left { inset } else { half + inset }, inset)
        .size((half - 2. * inset).max(1.), (height - 2. * inset).max(1.))
        .radius(12.)
        .fill(accent.alpha(0.15))
        .border(2., accent.alpha(0.86))
        .center();
    if half >= 64. && height >= 64. {
        preview = preview.child(
            el().size(42., 42.)
                .radius(12.)
                .center()
                .fill(Color::srgb(t.tab_active))
                .shadow(3., 12., Color::BLACK.alpha(0.16))
                .child(icon(Icon::Split, 22., accent)),
        );
    }
    preview
}

#[test]
fn switching_tabs_presents_the_new_viewport_at_full_opacity() {
    let mut browser = Browser::new(None, false, None).unwrap();
    browser.push_deferred("about:blank".into(), Tier::Today);
    browser.push_deferred("about:blank".into(), Tier::Today);
    let mut rt = rune::Runtime::new(
        browser,
        view::window,
        (900., 600.),
        rune::Env::new(false, 1.),
    );
    rt.frame(0.);
    for index in [1, 0] {
        rt.update(|b, tx| {
            tx.animated();
            b.activate(index);
        });
        rt.frame(1. / 75.);
        assert_eq!(rt.presented("page-input").unwrap().1, 1.);
    }
}

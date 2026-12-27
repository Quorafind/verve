//! 最近标签切换器。预选期间保持原页面和键盘焦点，放开修饰键后才激活目标。

use rune::{Color, El, Key, KeyEvent, Mods, Tx, col, el, row};
use verve_browser::shell::icons::ChromeIcon as Icon;
use verve_browser::shell::switcher::{Recency, TabCycle};
use verve_browser::shell::tabs::{TabInfo, Tabs};
use verve_browser::shell::theme::BrowserTheme as Theme;
use verve_browser::url_bar::InternalPage;
use verve_browser::workspace::Tier;

use super::{browser::Browser, icons::icon, view::label};

#[derive(Default)]
pub(super) struct Switcher {
    recent: Recency,
    preview: Option<TabCycle>,
}

impl Switcher {
    pub(super) fn activated(&mut self, id: u64) {
        self.preview = None;
        self.recent.activated(id);
    }

    pub(super) fn closed(&mut self, id: u64) {
        self.preview = None;
        self.recent.closed(id);
    }
}

fn held(mods: Mods) -> bool {
    mods.ctrl || mods.logo || mods.cmd
}

fn candidate<T: TabInfo>(scope: &Tabs<'_, T>, id: u64) -> Option<usize> {
    let index = scope.tab_index(id)?;
    (scope.tab_in_scope(index) && !matches!(scope.tabs[index].meta().tier, Tier::Peek { .. }))
        .then_some(index)
}

/// 鼠标点击时也重新校验原始选择和候选范围，避免使用渲染时的旧索引。
fn resolve<T: TabInfo>(
    cycle: &TabCycle,
    scope: &Tabs<'_, T>,
    clicked: Option<u64>,
) -> Option<usize> {
    let selected = cycle.resolve(scope)?;
    let Some(id) = clicked else {
        return Some(selected);
    };
    if !cycle.ids().contains(&id) {
        return None;
    }
    candidate(scope, id)
}

impl Browser {
    pub(super) fn switcher_open(&self) -> bool {
        self.switcher.preview.is_some()
    }

    pub(super) fn cancel_switcher(&mut self) {
        self.switcher.preview = None;
    }

    fn can_switch(&self) -> bool {
        self.workspace.experiments.tab_switcher
            && self.window_active
            && !self.is_little()
            && !self.fullscreen
            && !self.basic_interaction_blocked()
            && self
                .tabs
                .get(self.active)
                .is_some_and(|tab| !matches!(tab.meta().tier, Tier::Peek { .. }))
    }

    fn confirm_switcher(&mut self, clicked: Option<u64>) {
        if let Some(cycle) = self.switcher.preview.take()
            && self.can_switch()
            && let Some(index) = resolve(&cycle, &self.model(), clicked)
        {
            self.activate(index);
        }
    }

    /// Rune 的普通按键捕获不会收到单独的 Ctrl 松开；由窗口 on_modifiers 驱动。
    pub(super) fn switcher_modifiers(&mut self, mods: Mods, tx: &mut Tx) {
        if !self.switcher_open() || held(mods) {
            tx.live_only();
        } else if tx.is_app_dragging() {
            self.cancel_switcher();
        } else {
            self.confirm_switcher(None);
        }
    }

    pub(super) fn switcher_key(&mut self, e: &KeyEvent, tx: &Tx, down: bool) -> bool {
        let open = self.switcher_open();
        if !down {
            // 无物理修饰键事件的宿主也可通过已松开 Ctrl 的 Tab 抬起完成确认。
            if open && matches!(e.key, Key::Tab) && !held(e.mods) {
                self.confirm_switcher(None);
            }
            return open;
        }
        if !matches!(e.key, Key::Tab) || !held(e.mods) || e.mods.alt {
            // 预选时 Ctrl+W 等非切换按键只取消，不能误操作当前页面。
            if open {
                self.cancel_switcher();
            }
            return open;
        }
        if !self.can_switch() || tx.is_app_dragging() {
            self.cancel_switcher();
            return false;
        }
        if !open {
            self.switcher.preview = self.switcher.recent.begin(&self.model());
        }
        if let Some(cycle) = &mut self.switcher.preview {
            cycle.step(e.mods.shift);
        }
        true
    }
}

fn visible_rows(cycle: &TabCycle, height: f32) -> std::ops::Range<usize> {
    let total = cycle.ids().len();
    let count = (((height - 84.) / 42.).clamp(1., 6.) as usize).min(total);
    let start = cycle
        .selected()
        .saturating_sub(count / 2)
        .min(total - count);
    start..start + count
}

fn entry(s: &Browser, t: Theme, id: u64, selected: bool) -> Option<El> {
    let tab = &s.tabs[candidate(&s.model(), id)?];
    let symbol = match tab.session.internal_page() {
        Some(InternalPage::Flags) => Icon::Sparkles,
        Some(_) => Icon::Settings,
        None => match tab.meta().tier {
            Tier::Favorite(_) => Icon::Star,
            Tier::Pinned(_) => Icon::Pin,
            _ => Icon::Globe,
        },
    };
    let title = tab.display_title(&s.workspace);
    let mut item = row()
        .key(format!("recent-tab-{id}"))
        .role("button")
        .label(title.to_owned())
        .a11y_selected(selected)
        .w_full()
        .h(40.)
        .center_y()
        .px(10.)
        .gap(10.)
        .radius(10.)
        .child(icon(
            symbol,
            16.,
            Color::srgb(if selected { t.accent } else { t.muted }),
        ))
        .child(
            label(title, 13., if selected { 600. } else { 450. }, t.text)
                .grow(1.)
                .min_w(0.)
                .shrink(),
        )
        .on_background_press(move |b: &mut Browser| b.confirm_switcher(Some(id)))
        .preserve_focus_on_press(true);
    if selected {
        item = item.fill(Color::srgb(t.address)).child(icon(
            Icon::ArrowRight,
            15.,
            Color::srgb(t.accent),
        ));
    } else {
        item = item.hover(Color::srgb(t.tab_hover));
    }
    Some(item)
}

pub(super) fn overlay(s: &Browser, t: Theme, (w, h): (f32, f32)) -> Option<El> {
    let cycle = s.switcher.preview.as_ref()?;
    if !s.can_switch() {
        return None;
    }
    cycle.resolve(&s.model())?;
    let rows = visible_rows(cycle, h);
    let width = (w * 0.91).min(416.);
    let height = 48. + 42. * rows.len() as f32;
    let count = format!("{} / {}", cycle.selected() + 1, cycle.ids().len());
    let mut panel = col()
        .key("recent-tabs")
        .role("dialog")
        .label("Recent tabs")
        .absolute((w - width) * 0.5, (h - height) * 0.5)
        .size(width, height)
        .padding(8.)
        .gap(2.)
        .radius(16.)
        .fill(Color::srgb(t.toolbar))
        .border(1., Color::srgb(t.border))
        .shadow(8., 26., Color::BLACK.alpha(0.22))
        .hit()
        .on_background_press(|_: &mut Browser| {})
        .preserve_focus_on_press(true)
        .child(
            row()
                .w_full()
                .h(32.)
                .px(10.)
                .center_y()
                .child(label("Recent tabs", 12., 500., t.muted).grow(1.))
                .child(label(count, 12., 450., t.muted)),
        );
    for i in rows {
        panel = panel.child(entry(s, t, cycle.ids()[i], i == cycle.selected())?);
    }
    let backdrop = el()
        .key("recent-scrim")
        .absolute(0., 0.)
        .w_full()
        .h_full()
        .fill(Color::srgb(0x0a0b20).alpha(0.22))
        .hit()
        .on_background_press(Browser::cancel_switcher)
        .on_secondary_press(|s: &mut Browser, _, _| s.cancel_switcher())
        .preserve_focus_on_press(true);
    Some(
        el().absolute(0., 0.)
            .w_full()
            .h_full()
            .no_window_drag()
            .on_wheel(|_: &mut Browser, _, _| true)
            .child(backdrop)
            .child(panel),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use verve_browser::shell::tabs::TabMeta;
    use verve_browser::workspace::Workspace;

    #[test]
    fn switching_keeps_preview_order_and_rechecks_clicked_tab() {
        let w = Workspace::default();
        let mut tabs: Vec<_> = (1..=9)
            .map(|id| TabMeta {
                id,
                space: w.active,
                profile: w.current().profile,
                tier: Tier::Today,
                last_seen: id,
            })
            .collect();
        let mut state = Switcher::default();
        state.activated(3);
        state.activated(1);
        let scope = Tabs {
            workspace: &w,
            tabs: &tabs,
            active: 0,
            fullscreen: false,
        };
        let mut cycle = state.recent.begin(&scope).unwrap();
        cycle.step(false);
        assert_eq!(resolve(&cycle, &scope, None), Some(2));
        assert_eq!(visible_rows(&cycle, 800.), 0..6);
        cycle.step(true);
        cycle.step(true);
        assert_eq!(visible_rows(&cycle, 800.), 3..9);
        assert_eq!(visible_rows(&cycle, 100.), 8..9);
        assert_eq!(resolve(&cycle, &scope, Some(3)), Some(2));
        assert_eq!(resolve(&cycle, &scope, Some(10)), None);
        tabs[2].tier = Tier::Peek { parent: 1 };
        let scope = Tabs {
            workspace: &w,
            tabs: &tabs,
            active: 0,
            fullscreen: false,
        };
        assert_eq!(resolve(&cycle, &scope, Some(3)), None);
        state.preview = Some(cycle);
        state.closed(3);
        assert!(state.preview.is_none());
    }

    #[test]
    fn only_control_or_platform_keeps_the_preview_open() {
        assert!(held(Mods::CTRL | Mods::SHIFT));
        assert!(held(Mods::LOGO));
        assert!(held(Mods::CMD));
        assert!(!held(Mods::SHIFT));
        assert!(!held(Mods::NONE));
    }
}

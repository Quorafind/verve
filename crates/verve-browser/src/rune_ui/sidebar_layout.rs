//! 折叠后的浮动侧栏覆盖网页，不改变页面大小。拖动宽度时仅提交最终视口。
use super::{browser::Browser, sidebar};
use rune::{Color, Cursor, Cx, Drag, El, Phase, Tx, WakeKey, el};
use std::time::Duration;
use verve_browser::shell::components::{Config, Dock, Edit};
use verve_browser::shell::layout::{FRAME_PAD, resize_sidebar};
use verve_browser::shell::theme::BrowserTheme as Theme;

const HOVER_WAKE: WakeKey = WakeKey::new(u64::from_be_bytes(*b"sidepeek"));

/// 只在绘制时应用预览值，取消、失焦或自动保存均不会留下拖动的中间宽度。
pub(super) struct Resize {
    dock: Dock,
    start: f32,
    pub(super) preview: Config,
}

impl Resize {
    fn new(dock: Dock, config: &Config) -> Option<Self> {
        let start = match dock {
            Dock::Left => config.left_width,
            Dock::Right => config.right_width,
            Dock::Top => return None,
        };
        Some(Self {
            dock,
            start,
            preview: config.clone(),
        })
    }

    fn update(&mut self, dx: f32) {
        let (width, delta) = match self.dock {
            Dock::Left => (&mut self.preview.left_width, dx),
            Dock::Right => (&mut self.preview.right_width, -dx),
            Dock::Top => return,
        };
        resize_sidebar(width, self.start + delta);
    }
}

impl Browser {
    pub(super) fn toggle_sidebar(&mut self) {
        self.cancel_sidebar_drag();
        self.apply_layout(Edit::Toggle(Dock::Left));
    }

    pub(super) fn toggle_right_sidebar(&mut self) {
        self.cancel_sidebar_drag();
        self.apply_layout(Edit::Toggle(Dock::Right));
    }

    pub(super) fn cancel_sidebar_drag(&mut self) {
        if self.sidebar_drag.take().is_some() {
            self.refresh_visibility();
        }
    }

    fn sidebar_resize(&mut self, dock: Dock, drag: &mut Drag) {
        if drag.phase == Phase::Down {
            if self.window_active
                && !self.fullscreen
                && !self.is_little()
                && !self.basic_interaction_blocked()
                && !self.switcher_open()
            {
                self.sidebar_drag = Resize::new(dock, self.component_config());
            }
            return;
        }
        let Some(resize) = self.sidebar_drag.as_mut().filter(|r| r.dock == dock) else {
            return;
        };
        if drag.cancelled() {
            self.cancel_sidebar_drag();
            return;
        }
        resize.update(drag.dx);
        if drag.phase == Phase::Up
            && let Some(resize) = self.sidebar_drag.take()
        {
            self.commit_layout(resize.preview);
        }
    }

    fn can_reveal_sidebar(&self) -> bool {
        self.workspace.experiments.hover_sidebar
            && !self.workspace.sidebar_open
            && self
                .workspace
                .components
                .visible(Dock::Left)
                .next()
                .is_some()
            && self.window_active
            && !self.fullscreen
            && !self.is_little()
            && self.model().peek_parent().is_none()
            && (!self.basic_interaction_blocked()
                || (self.sidebar_hover && self.floating_menu_open()))
            && !self.switcher_open()
    }

    fn floating_menu_open(&self) -> bool {
        self.sidebar_menu.is_some() || self.layout_editor.menu.is_some()
    }

    fn hover_edge(&mut self, inside: bool, tx: &mut Tx) {
        if !inside {
            self.hover_due = None;
            if !tx.is_app_dragging() && !self.floating_menu_open() {
                self.sidebar_hover = false;
            }
        } else if !self.sidebar_hover && self.can_reveal_sidebar() && !tx.is_app_dragging() {
            let delay = Duration::from_millis(150);
            // 与 Rune 帧时钟同步，离屏脚本不需要等待真实时间。
            self.hover_due = Some(tx.clock() + delay.as_secs_f64());
            tx.wake_after_key(HOVER_WAKE, delay);
        }
    }

    pub(super) fn poll_sidebar(&mut self, tx: &mut Tx) -> bool {
        if self
            .sidebar_menu
            .as_ref()
            .is_some_and(|m| !m.valid(&self.model()))
        {
            self.close_sidebar_menu();
            return true;
        }
        if !self.can_reveal_sidebar() {
            self.hover_due = None;
            return std::mem::take(&mut self.sidebar_hover);
        }
        if let Some(due) = self.hover_due {
            let now = tx.clock();
            if now < due {
                tx.wake_after_key(HOVER_WAKE, Duration::from_secs_f64(due - now));
            } else {
                self.hover_due = None;
                self.sidebar_hover = !tx.is_app_dragging();
                return self.sidebar_hover;
            }
        }
        false
    }
}

pub(super) fn grip(t: Theme, dock: Dock) -> El {
    let (key, label) = if dock == Dock::Right {
        ("sidebar-resize-handle-right", "Resize right sidebar")
    } else {
        ("sidebar-resize-handle", "Resize left sidebar")
    };
    el().key(key)
        .role("separator")
        .label(label)
        .w(FRAME_PAD)
        .h_full()
        .hit()
        .cursor(Cursor::ResizeColumn)
        .hover(Color::srgb(t.tab_hover))
        .on_drag(move |b: &mut Browser, d, _| b.sidebar_resize(dock, d))
        .on_secondary_press(|b: &mut Browser, p, _| b.open_layout_menu(None, (p.x, p.y)))
}

pub(super) fn floating(s: &Browser, t: Theme, cx: &mut Cx<Browser>) -> Option<El> {
    if !s.can_reveal_sidebar() {
        return None;
    }
    let edge = el()
        .key("sidebar-edge")
        .absolute(0., 0.)
        .h_full()
        .on_hover_change(Browser::hover_edge)
        .hit();
    Some(if s.sidebar_hover {
        let edge = edge
            .w(s.workspace.sidebar_width)
            .shadow(3., 14., Color::BLACK.alpha(0.14));
        let leading = cx.chrome_insets().leading;
        super::glass::floating(edge, cx, t.glass).child(sidebar::Panels::new(s, t).side(
            Dock::Left,
            s.workspace.sidebar_width,
            leading,
        ))
    } else {
        edge.w(5.)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opposing_grips_use_total_displacement_and_never_change_the_other_side() {
        let original = Config {
            left_width: 240.,
            right_width: 270.,
            ..Config::default()
        };
        for (dock, expected) in [(Dock::Left, (270., 270.)), (Dock::Right, (240., 240.))] {
            let mut resize = Resize::new(dock, &original).expect("side grip");
            resize.update(-10.);
            resize.update(30.);
            resize.update(f32::NAN);
            let preview = resize.preview;
            assert_eq!((preview.left_width, preview.right_width), expected);
            assert_eq!((original.left_width, original.right_width), (240., 270.));
        }
        assert!(Resize::new(Dock::Top, &original).is_none());
    }
}

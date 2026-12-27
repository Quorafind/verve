//! 折叠后的浮动侧栏覆盖网页，不改变页面大小。拖动宽度时仅提交最终视口。
use super::{browser::Browser, sidebar};
use rune::{Color, Cursor, Drag, El, Phase, Tx, WakeKey, el};
use std::time::Duration;
use verve_browser::shell::layout::{FRAME_PAD, resize_sidebar};
use verve_browser::shell::theme::BrowserTheme as Theme;

const HOVER_WAKE: WakeKey = WakeKey::new(u64::from_be_bytes(*b"sidepeek"));

impl Browser {
    pub(super) fn toggle_sidebar(&mut self) {
        self.cancel_sidebar_drag();
        self.sidebar_hover = false;
        self.hover_due = None;
        self.workspace.sidebar_open = !self.workspace.sidebar_open;
        self.refresh_visibility();
        self.persist_workspace();
    }

    pub(super) fn cancel_sidebar_drag(&mut self) {
        if let Some(width) = self.sidebar_drag.take() {
            self.workspace.sidebar_width = width;
            self.refresh_visibility();
        }
    }

    fn sidebar_resize(&mut self, drag: &mut Drag, _: &mut Tx) {
        if drag.phase == Phase::Down {
            self.sidebar_drag = Some(self.workspace.sidebar_width);
        } else if drag.cancelled() {
            self.cancel_sidebar_drag();
        } else if let Some(width) = self.sidebar_drag {
            resize_sidebar(&mut self.workspace.sidebar_width, width + drag.dx);
            if drag.phase == Phase::Up {
                self.sidebar_drag = None;
                self.refresh_visibility();
                self.persist_workspace();
            }
        }
    }

    fn can_reveal_sidebar(&self) -> bool {
        self.workspace.experiments.hover_sidebar
            && !self.workspace.sidebar_open
            && self.window_active
            && !self.fullscreen
            && !self.is_little()
            && self.model().peek_parent().is_none()
            && !self.basic_interaction_blocked()
            && !self.switcher_open()
    }

    fn hover_edge(&mut self, inside: bool, tx: &mut Tx) {
        if !inside {
            self.hover_due = None;
            if !tx.is_app_dragging() {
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

pub(super) fn grip(t: Theme) -> El {
    el().key("sidebar-resize-handle")
        .w(FRAME_PAD)
        .h_full()
        .hit()
        .cursor(Cursor::ResizeColumn)
        .hover(Color::srgb(t.tab_hover))
        .on_drag(Browser::sidebar_resize)
}

pub(super) fn floating(s: &Browser, t: Theme, leading: f32) -> Option<El> {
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
        edge.w(s.workspace.sidebar_width)
            .shadow(3., 14., Color::BLACK.alpha(0.14))
            .child(sidebar::sidebar(s, t, leading))
    } else {
        edge.w(5.)
    })
}

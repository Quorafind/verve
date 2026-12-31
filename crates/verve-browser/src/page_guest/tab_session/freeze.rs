//! 后台标签的冻结与回收。冻结由渲染进程确认，回收只针对已确认冻结的页面。

use std::sync::{Arc, Mutex};

use super::super::job::Job;
use super::TabSession;
use crate::timeline::VisitKind;

#[derive(Default)]
pub(super) struct BackgroundFreeze {
    pub(super) epoch: u64,
    pub(super) frozen: bool,
    pub(super) early_requested: bool,
    pub(super) manual: ManualFreeze,
}

impl BackgroundFreeze {
    /// 切换可见性后可能收到旧请求的回执，只有当前待确认的冻结可以更新状态。
    pub(super) fn complete_manual(&mut self, epoch: u64, accepted: bool) -> bool {
        if self.epoch != epoch {
            return false;
        }
        let ManualFreeze::Pending { was_held } = self.manual else {
            return false;
        };
        self.manual = if accepted || was_held {
            ManualFreeze::Held
        } else {
            ManualFreeze::Automatic
        };
        true
    }
    pub(super) fn reset(&mut self) {
        *self = Self {
            epoch: self.epoch.wrapping_add(1),
            ..Self::default()
        };
    }
}

#[derive(Clone, Copy, Default)]
pub(super) enum ManualFreeze {
    #[default]
    Automatic,
    Pending {
        was_held: bool,
    },
    Held,
}

impl TabSession {
    /// Whether the renderer confirmed a freeze for the current hidden visit.
    pub fn is_frozen(&self) -> bool {
        self.freeze.frozen
    }

    pub fn can_toggle_background_freeze(&self) -> bool {
        !self.visible
            && self.renderer.is_some()
            && !matches!(self.freeze.manual, ManualFreeze::Pending { .. })
            && (self.freeze.frozen || (!self.loading && !self.is_keep_alive()))
    }

    /// Requests a manual freeze or resume. The renderer can decline; until it answers, the
    /// automatic memory policy leaves this tab alone.
    pub fn toggle_background_freeze(&mut self) -> bool {
        self.request_manual_background_freeze(!self.freeze.frozen)
    }

    pub(crate) fn request_manual_background_freeze(&mut self, frozen: bool) -> bool {
        if !frozen && !self.freeze.frozen {
            return false;
        }
        let Some(renderer) = self
            .renderer
            .as_ref()
            .filter(|_| self.can_toggle_background_freeze())
        else {
            return false;
        };
        self.freeze.manual = ManualFreeze::Pending {
            was_held: matches!(self.freeze.manual, ManualFreeze::Held),
        };
        renderer.send(Job::ManualFreeze(frozen));
        true
    }

    /// Whether the automatic discard policy may rank this background page.
    pub fn can_schedule_auto_discard(&self) -> bool {
        self.can_discard() && !self.loading && matches!(self.freeze.manual, ManualFreeze::Automatic)
    }

    /// A running page can start background work between UI turns. Only an acknowledged,
    /// still-hidden frozen page is stable enough to retire automatically.
    pub fn can_discard_automatically(&self) -> bool {
        self.freeze.frozen && self.can_schedule_auto_discard()
    }

    pub fn request_early_freeze(&mut self) -> bool {
        let Some(renderer) = self.renderer.as_ref().filter(|_| {
            self.can_schedule_auto_discard() && !self.freeze.frozen && !self.freeze.early_requested
        }) else {
            return false;
        };
        self.freeze.early_requested = true;
        renderer.send(Job::EarlyFreeze);
        true
    }

    /// Whether [`TabSession::discard`] would let this tab's page go: it is hidden and live, the
    /// person has not typed into it, and it has no media playing.
    pub fn can_discard(&self) -> bool {
        !self.visible
            && !self.discarded
            && self.renderer.is_some()
            && !self.typed.get()
            && !self.is_keep_alive()
    }

    /// Whether a duplicate background tab sharing the exact URL of a newer/active tab can be
    /// discarded (allows reclaiming duplicate auto-playing video tabs while preserving unique
    /// background audio tabs such as music players).
    pub fn can_discard_duplicate(&self) -> bool {
        !self.visible && !self.discarded && self.renderer.is_some() && !self.typed.get()
    }

    /// Lets a background tab's page go: its isolate, and with it the script state, document,
    /// layout and all the memory they hold, is retired; the tab keeps its history and title.
    /// Showing the tab again loads its current entry afresh. Answers whether it did.
    pub fn discard(&mut self) -> bool {
        if !self.can_discard() {
            return false;
        }
        self.discard_unchecked()
    }

    /// Discards a duplicate background tab sharing the same URL as a newer/active tab.
    pub fn discard_duplicate(&mut self) -> bool {
        if !self.can_discard_duplicate() {
            return false;
        }
        self.discard_unchecked()
    }

    /// 固定项保留入口，已结束的渲染进程无法再响应普通冻结请求。
    #[cfg(feature = "renderer-process")]
    pub fn discard_exited_renderer(&mut self) {
        self.discard_unchecked();
    }

    fn discard_unchecked(&mut self) -> bool {
        self.dialogs.reset();
        #[cfg(feature = "renderer-process")]
        self.frames.get_mut().clear();
        self.viewport_tail = None;
        self.previous = None;
        self.visit = VisitKind::Restore;
        self.committed = false;
        self.dom_ready = false;
        self.renderer = None;
        self.live_videos = Arc::new(Mutex::new(None));
        self.last_live_video_rev = 0;
        self.discarded = true;
        self.crashed = false;
        self.freeze.reset();
        self.loading = false;
        true
    }
}

//! 将浏览器事件与本地时间线连接起来。所有文件读写和几何提取在后台执行。
#[cfg(test)]
mod tests;
mod viewer;

use super::BrowserWindow;
use crate::geometry::Frame;
use crate::shell::journal::{
    self, Copied, CopyKind, Copying, NOT_READY, PageStamp, Picked, Search, preview, timestamp,
    visit, web_url,
};
use crate::timeline::{SnapshotFrame, Visit, VisitKind};
use gpui::{ClipboardItem, Context, Image, ImageFormat, Window};
use std::path::PathBuf;
use std::time::{Duration, Instant};
#[cfg(test)]
use {super::Tier, crate::timeline::TimelineWorker};

pub(in crate::app) struct Notice {
    pub(super) text: String,
    pub(super) until: Instant,
    pub(super) snapshot: Option<(Visit, PathBuf)>,
}

#[derive(Default)]
pub(super) struct Journal {
    search: Search,
    snapshot: Option<viewer::Snapshot>,
    copying: Copying,
}

impl BrowserWindow {
    pub(super) fn record_visit(
        &mut self,
        idx: usize,
        kind: VisitKind,
        url: &str,
        title: &str,
        cx: &mut Context<Self>,
    ) {
        let (timeline, tab) = (self.timeline.as_ref(), self.tabs.get(idx));
        if let Err(message) = journal::record(&self.workspace, timeline, tab, kind, url, title) {
            self.toast(message, cx);
        }
    }

    pub(super) fn save_snapshot(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        let worker = self
            .timeline
            .as_ref()
            .ok_or("Snapshot storage unavailable")?;
        let tab = self
            .tabs
            .get(self.active)
            .filter(|_| self.tab_in_scope(self.active))
            .ok_or("No active page")?;
        if self.dragging_resize() || !tab.layout_ready(self.scale, cx) {
            return Err(NOT_READY.into());
        }
        let view = tab.view.read(cx);
        let session = tab.session.borrow();
        let frame =
            Frame::read(view, session.id(), session.generation(), self.scale).ok_or(NOT_READY)?;
        let capture = SnapshotFrame::capture(view, cx, frame).map_err(|e| e.to_string())?;
        let visit = visit(
            &self.workspace,
            tab,
            VisitKind::Snapshot,
            session.url(),
            session.title(),
        );
        drop(session);
        worker
            .save_snapshot(visit, capture)
            .map_err(|e| e.to_string())?;
        self.toast("Saving snapshot…", cx);
        Ok(())
    }

    /// 当前可以截取的页面。正在调整大小或还没排版时没有。
    fn page_stamp(&self, cx: &Context<Self>) -> Option<PageStamp> {
        let tab = self
            .tabs
            .get(self.active)
            .filter(|_| self.tab_in_scope(self.active))?;
        (!self.dragging_resize() && tab.layout_ready(self.scale, cx)).then(|| PageStamp {
            tab: tab.id,
            profile: tab.profile,
            generation: tab.session.borrow().generation(),
            viewport: (tab.last_viewport.0, tab.last_viewport.1, self.scale),
        })
    }

    pub(super) fn copy_page(&mut self, kind: CopyKind, cx: &mut Context<Self>) {
        let started = self.start_copy(kind, cx);
        if let Err(message) = started {
            self.toast(message, cx);
        }
    }

    fn start_copy(&mut self, kind: CopyKind, cx: &mut Context<Self>) -> Result<(), &'static str> {
        if let Some(busy) = self.journal.copying.busy(kind) {
            return Err(busy);
        }
        let page = self.page_stamp(cx).ok_or(NOT_READY)?;
        let view = self.tabs[self.active].view.read(cx);
        let frame = Frame::read(view, page.tab, page.generation, self.scale).ok_or(NOT_READY)?;
        let wake = self.wake_tx.clone();
        let wake = move || {
            let _ = wake.try_send(());
        };
        match kind {
            CopyKind::Screenshot => {
                let capture = SnapshotFrame::capture(view, cx, frame).map_err(|_| kind.failed())?;
                let work = move || Copied::screenshot(capture);
                self.journal.copying.start(kind, page, wake, work)
            }
            CopyKind::Elements => {
                let work = move || Copied::elements(&frame);
                self.journal.copying.start(kind, page, wake, work)
            }
        }
    }

    fn pump_copies(&mut self, cx: &mut Context<Self>) -> bool {
        if self.journal.copying.is_idle() {
            return false;
        }
        let mut changed = false;
        let page = self.page_stamp(cx);
        while let Some(result) = self.journal.copying.poll(page) {
            changed = true;
            let copied = match result {
                Ok(copied) => copied,
                Err(message) => {
                    self.toast(message, cx);
                    continue;
                }
            };
            self.toast(copied.message(), cx);
            cx.write_to_clipboard(match copied {
                Copied::Png(png) => {
                    ClipboardItem::new_image(&Image::from_bytes(ImageFormat::PNG, png))
                }
                Copied::Elements { json, .. } => ClipboardItem::new_string(json),
            });
        }
        changed
    }

    pub(super) fn search_history(&mut self, query: &str, snapshots: bool, cx: &mut Context<Self>) {
        self.journal.search = Search::new(self.active_profile(), query, snapshots);
        self.request_page(cx);
    }

    fn request_page(&mut self, cx: &mut Context<Self>) {
        let row = self.journal.search.request(self.timeline.as_ref());
        self.palette.update(cx, |p, cx| p.set_rows(vec![row], cx));
    }

    pub(super) fn choose_visit(&mut self, idx: usize, window: &mut Window, cx: &mut Context<Self>) {
        let mode = self.history_open();
        let timeline = self.timeline.as_ref();
        let search = &mut self.journal.search;
        match search.pick(timeline, &self.workspace, mode, idx) {
            None => {}
            Some(Picked::Rows(rows)) => self.palette.update(cx, |p, cx| p.set_rows(rows, cx)),
            Some(Picked::Snapshot(visit, path)) => {
                self.close_palette(window, cx);
                self.show_snapshot(visit, path, window, cx);
            }
            Some(Picked::Page(url)) => {
                self.close_palette(window, cx);
                self.open_tab(url, true, window, cx);
            }
            Some(Picked::Refused(message)) => self.toast(message, cx),
        }
    }

    pub(super) fn pump_journal(&mut self, cx: &mut Context<Self>) -> bool {
        let mut changed = self.pump_copies(cx);
        let mode = self.history_open();
        while let Some(update) = self.journal.search.poll(
            self.timeline.as_ref(),
            &self.workspace,
            mode,
            &mut self.url_editor,
        ) {
            changed |= !update.is_empty();
            match update.notice {
                Some(journal::Notice::Text(text)) => self.toast(text, cx),
                Some(journal::Notice::Saved(visit, path)) => {
                    self.toast_snapshot_saved(visit, path, cx);
                }
                None => {}
            }
            if let Some(rows) = update.rows {
                self.palette.update(cx, |p, cx| p.set_rows(rows, cx));
            }
        }
        changed
    }

    pub(super) fn toast(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.show_notice(text.into(), Duration::from_secs(3), None, cx);
    }

    fn toast_snapshot_saved(&mut self, visit: Visit, path: PathBuf, cx: &mut Context<Self>) {
        let text = journal::saved_text(&path);
        self.show_notice(text, Duration::from_secs(6), Some((visit, path)), cx);
    }

    fn show_notice(
        &mut self,
        text: String,
        delay: Duration,
        snapshot: Option<(Visit, PathBuf)>,
        cx: &mut Context<Self>,
    ) {
        if snapshot.is_none()
            && self
                .notice
                .as_ref()
                .is_some_and(|n| n.snapshot.is_none() && n.text == text && n.until > Instant::now())
        {
            return;
        }
        let until = Instant::now() + delay;
        self.notice = Some(Notice {
            text,
            until,
            snapshot,
        });
        cx.notify();
        let timer = cx.background_executor().timer(delay);
        cx.spawn(async move |this, cx| {
            timer.await;
            let _ = this.update(cx, |this, cx| {
                if this.notice.as_ref().is_some_and(|n| n.until == until) {
                    this.notice = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn open_notice_snapshot(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((visit, path)) = self.notice.take().and_then(|n| n.snapshot) else {
            return;
        };
        if visit.profile == self.active_profile() {
            self.show_snapshot(visit, path, window, cx);
        } else {
            cx.notify();
        }
    }

    pub(super) fn reveal_notice_snapshot(&mut self, cx: &mut Context<Self>) {
        let Some((_, path)) = self.notice.take().and_then(|n| n.snapshot) else {
            return;
        };
        cx.reveal_path(&path);
        cx.notify();
    }
}

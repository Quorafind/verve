//! 将浏览器事件与本地时间线连接起来。所有文件读写和几何提取在后台执行。
#[cfg(test)]
mod tests;
mod viewer;

use super::BrowserWindow;
use crate::geometry::Frame;
use crate::shell::journal::{Choice, Search, preview, timestamp, visit, web_url};
use crate::timeline::{SnapshotFrame, TimelineEvent, TimelineWorker, Visit, VisitKind};
use gpui::{ClipboardItem, Context, Window};
use std::time::{Duration, Instant};
#[cfg(test)]
use {super::Tier, crate::timeline::HistoryPage};

#[derive(Default)]
pub(super) struct Journal {
    search: Search,
    snapshot: Option<viewer::Snapshot>,
    copying: bool,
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
        if !self.workspace.record_history {
            return;
        }
        let (Some(worker), Some(tab)) = (&self.timeline, self.tabs.get(idx)) else {
            return;
        };
        let visit = visit(&self.workspace, tab, kind, url, title);
        if visit.is_recordable()
            && let Err(err) = worker.append(visit)
        {
            self.toast(format!("Could not record history · {err}"), cx);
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
            return Err("Waiting for the page to render".into());
        }
        let view = tab.view.read(cx);
        let session = tab.session.borrow();
        let frame = Frame::read(view, session.id(), session.generation(), self.scale)
            .ok_or("Waiting for the page to render")?;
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

    pub(super) fn copy_elements(&mut self, cx: &mut Context<Self>) {
        if self.journal.copying {
            self.toast("Collecting page elements…", cx);
            return;
        }
        let Some(tab) = self
            .tabs
            .get(self.active)
            .filter(|_| self.tab_in_scope(self.active))
        else {
            return;
        };
        let generation = tab.session.borrow().generation();
        let (id, profile) = (tab.id, tab.profile);
        if self.dragging_resize() || !tab.layout_ready(self.scale, cx) {
            self.toast("Waiting for the page to render", cx);
            return;
        }
        let viewport = tab.last_viewport;
        let Some(frame) = Frame::read(tab.view.read(cx), id, generation, self.scale) else {
            self.toast("Waiting for the page to render", cx);
            return;
        };
        self.journal.copying = true;
        let task = cx.background_executor().spawn(async move {
            let geometry = frame.geometry();
            serde_json::to_string(&geometry).map(|json| (geometry.elements.len(), json))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.journal.copying = false;
                if !this.tabs.get(this.active).is_some_and(|t| {
                    t.id == id
                        && t.profile == profile
                        && t.session.borrow().generation() == generation
                        && t.last_viewport == viewport
                        && !this.dragging_resize()
                        && t.layout_ready(this.scale, cx)
                }) {
                    this.toast("Page changed · Copy cancelled", cx);
                    return;
                }
                match result {
                    Ok((count, json)) => {
                        cx.write_to_clipboard(ClipboardItem::new_string(json));
                        this.toast(format!("Copied geometry for {count} elements"), cx);
                    }
                    Err(_) => this.toast("Could not export page elements", cx),
                }
            });
        })
        .detach();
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
        match self
            .journal
            .search
            .select(self.workspace.current().profile, mode, idx)
        {
            None => return,
            Some(Choice::Older(_) | Choice::Newer) => {}
            Some(Choice::Open(visit)) => {
                if visit.snapshot.is_some() {
                    let Some(path) = self
                        .timeline
                        .as_ref()
                        .and_then(|w| w.snapshot_path(&visit).ok())
                    else {
                        self.toast("Snapshot unavailable", cx);
                        return;
                    };
                    self.close_palette(window, cx);
                    self.show_snapshot(visit, path, window, cx);
                } else if web_url(&visit.url) {
                    self.close_palette(window, cx);
                    self.open_tab(visit.url, true, window, cx);
                } else {
                    self.toast("Cannot open this address", cx);
                }
                return;
            }
        }
        self.request_page(cx);
    }

    pub(super) fn pump_journal(&mut self, cx: &mut Context<Self>) -> bool {
        let mut changed = false;
        while let Some(event) = self.timeline.as_ref().and_then(TimelineWorker::try_recv) {
            match event {
                TimelineEvent::WriteError(e) => {
                    self.toast(format!("Could not save history · {e}"), cx)
                }
                TimelineEvent::Saved(Err(e)) => {
                    self.toast(format!("Could not save snapshot · {e}"), cx)
                }
                TimelineEvent::Saved(Ok(visit)) => {
                    if visit.profile != self.active_profile() {
                        continue;
                    }
                    self.toast("Snapshot saved", cx);
                    if self.history_open() == Some(true)
                        && self.journal.search.visible(visit.profile, Some(true))
                    {
                        self.journal.search.cursors.clear();
                        self.request_page(cx);
                    }
                }
                TimelineEvent::Page { request, result } => {
                    let mode = self.history_open();
                    let Some(rows) =
                        self.journal
                            .search
                            .receive(&self.workspace, mode, request, result)
                    else {
                        continue;
                    };
                    let skipped = self.journal.search.page.skipped;
                    if skipped > 0 {
                        self.toast(format!("Skipped {skipped} unreadable entries"), cx);
                    }
                    self.palette.update(cx, |p, cx| p.set_rows(rows, cx));
                }
            }
            changed = true;
        }
        changed
    }

    pub(super) fn toast(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        let text = text.into();
        if self
            .notice
            .as_ref()
            .is_some_and(|(message, until)| message == &text && *until > Instant::now())
        {
            return;
        }
        let delay = Duration::from_secs(3);
        let until = Instant::now() + delay;
        self.notice = Some((text, until));
        cx.notify();
        let timer = cx.background_executor().timer(delay);
        cx.spawn(async move |this, cx| {
            timer.await;
            let _ = this.update(cx, |this, cx| {
                if this
                    .notice
                    .as_ref()
                    .is_some_and(|(_, stamp)| *stamp == until)
                {
                    this.notice = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

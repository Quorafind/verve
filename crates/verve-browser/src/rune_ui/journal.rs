//! Rune 端只持有当前检索页和查看器。记录、快照和索引仍由共享时间线处理。

use super::{
    browser::{Browser, Tab},
    icons::icon,
    view::label,
};
use async_channel::Receiver;
use rune::{Color, El, Image, ImageCache, SurfaceFit, col, el, row};
use std::path::PathBuf;
use verve_browser::geometry::Frame;
use verve_browser::shell::journal::{Choice, Search, preview, timestamp, visit, web_url};
use verve_browser::shell::{
    icons::ChromeIcon, keys::KeyInput, tabs::TabInfo, theme::BrowserTheme as Theme,
};
#[cfg(test)]
use verve_browser::timeline::HistoryPage;
use verve_browser::timeline::{SnapshotFrame, TimelineEvent, TimelineWorker, Visit, VisitKind};

#[derive(Default)]
pub(super) struct Journal {
    search: Search,
    snapshot: Option<Snapshot>,
    copying: Option<CopyJob>,
    copying_screenshot: Option<CopyScreenshotJob>,
}

struct Snapshot {
    visit: Visit,
    path: PathBuf,
    image: Image,
    loading: bool,
}

struct CopyJob {
    tab: u64,
    profile: u64,
    generation: u64,
    viewport: (f32, f32, f32),
    result: Receiver<Result<(usize, String), serde_json::Error>>,
}

type RenderedScreenshot = (Vec<u8>, u32, u32, Vec<u8>);

struct CopyScreenshotJob {
    tab: u64,
    profile: u64,
    generation: u64,
    viewport: (f32, f32, f32),
    result: Receiver<std::io::Result<RenderedScreenshot>>,
}

impl Browser {
    pub(super) fn record_visit(&mut self, idx: usize, kind: VisitKind, url: &str, title: &str) {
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
            self.toast(format!("Could not record history · {err}"));
        }
    }

    pub(super) fn search_history(&mut self, query: &str, snapshots: bool) {
        self.journal.search = Search::new(self.workspace.current().profile, query, snapshots);
        self.request_page();
    }

    fn request_page(&mut self) {
        let row = self.journal.search.request(self.timeline.as_ref());
        self.history_results(vec![row]);
    }

    pub(super) fn choose_visit(&mut self, idx: usize) {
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
                        self.toast("Snapshot unavailable");
                        return;
                    };
                    self.close_prompt();
                    self.show_snapshot(visit, path);
                } else if web_url(&visit.url) {
                    self.close_prompt();
                    self.open(visit.url, true);
                } else {
                    self.toast("Cannot open this address");
                }
                return;
            }
        }
        self.request_page();
    }

    pub(super) fn poll_journal(&mut self) -> bool {
        let mut changed = self.poll_viewer() | self.poll_copy() | self.poll_copy_screenshot();
        while let Some(event) = self.timeline.as_ref().and_then(TimelineWorker::try_recv) {
            match event {
                TimelineEvent::WriteError(e) => self.toast(format!("Could not save history · {e}")),
                TimelineEvent::Saved(Err(e)) => {
                    self.toast(format!("Could not save snapshot · {e}"))
                }
                TimelineEvent::Saved(Ok(visit)) => {
                    if visit.profile != self.workspace.current().profile {
                        continue;
                    }
                    if let Some(path) = self
                        .timeline
                        .as_ref()
                        .and_then(|w| w.snapshot_path(&visit).ok())
                    {
                        self.toast_snapshot_saved(visit.clone(), path);
                    } else {
                        self.toast("Snapshot saved");
                    }
                    if self.history_open() == Some(true)
                        && self.journal.search.visible(visit.profile, Some(true))
                    {
                        self.journal.search.cursors.clear();
                        self.request_page();
                    }
                }
                TimelineEvent::Page { request, result } => {
                    if let Ok(page) = &result
                        && self.address.receive_history(
                            request,
                            self.workspace.current().profile,
                            page,
                        )
                    {
                        continue;
                    }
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
                        self.toast(format!("Skipped {skipped} unreadable entries"));
                    }
                    self.history_results(rows);
                }
            }
            changed = true;
        }
        changed
    }

    fn journal_frame(&self) -> Option<(&Tab, Frame)> {
        if !self.model().tab_in_scope(self.active) || !self.page_ready() {
            return None;
        }
        let tab = self.current();
        let frame = Frame::read(
            &tab.surface,
            tab.meta().id,
            tab.session.generation(),
            tab.viewport.2,
        )?;
        Some((tab, frame))
    }

    pub(super) fn save_snapshot(&mut self) {
        let Some(worker) = &self.timeline else {
            self.toast("Snapshot storage unavailable");
            return;
        };
        let Some((tab, frame)) = self.journal_frame() else {
            self.toast("Waiting for the page to render");
            return;
        };
        let visit = visit(
            &self.workspace,
            tab,
            VisitKind::Snapshot,
            tab.session.url(),
            tab.session.title(),
        );
        // 保存时冻结同一帧的图片、视频和字体映射，不再从活动标签取数据。
        let glyphs = self.fonts.snapshot(&frame.page.list);
        let capture = SnapshotFrame::new(
            frame,
            tab.surface.images.clone(),
            tab.capture_videos(),
            glyphs,
        );
        match worker.save_snapshot(visit, capture) {
            Ok(()) => self.toast("Saving snapshot…"),
            Err(err) => self.toast(format!("Could not save snapshot · {err}")),
        }
    }

    pub(super) fn copy_page_screenshot(&mut self) {
        if self.journal.copying_screenshot.is_some() {
            self.toast("Capturing page screenshot…");
            return;
        }
        let Some((tab, frame)) = self.journal_frame() else {
            self.toast("Waiting for the page to render");
            return;
        };
        let glyphs = self.fonts.snapshot(&frame.page.list);
        let capture = SnapshotFrame::new(
            frame,
            tab.surface.images.clone(),
            tab.capture_videos(),
            glyphs,
        );
        let (send, result) = async_channel::bounded(1);
        let job = CopyScreenshotJob {
            tab: tab.meta().id,
            profile: tab.meta().profile,
            generation: tab.session.generation(),
            viewport: tab.viewport,
            result,
        };
        let wake = self.wake.clone();
        let task = std::thread::Builder::new()
            .name("rune-page-screenshot".into())
            .spawn(move || {
                let _ = send.try_send(capture.render_png_and_rgba());
                wake();
            });
        if task.is_ok() {
            self.journal.copying_screenshot = Some(job);
        } else {
            self.toast("Could not capture page screenshot");
        }
    }

    pub(super) fn copy_elements(&mut self) {
        if self.journal.copying.is_some() {
            self.toast("Collecting page elements…");
            return;
        }
        let Some((tab, frame)) = self.journal_frame() else {
            self.toast("Waiting for the page to render");
            return;
        };
        let (send, result) = async_channel::bounded(1);
        let job = CopyJob {
            tab: tab.meta().id,
            profile: tab.meta().profile,
            generation: tab.session.generation(),
            viewport: tab.viewport,
            result,
        };
        let wake = self.wake.clone();
        let task = std::thread::Builder::new()
            .name("rune-page-elements".into())
            .spawn(move || {
                let geometry = frame.geometry();
                let json = serde_json::to_string(&geometry).map(|s| (geometry.elements.len(), s));
                let _ = send.try_send(json);
                wake();
            });
        if task.is_ok() {
            self.journal.copying = Some(job);
        } else {
            self.toast("Could not export page elements");
        }
    }

    fn poll_copy(&mut self) -> bool {
        let Some(job) = &self.journal.copying else {
            return false;
        };
        // 即使之后又切回原标签，切走时已失效的复制请求也不应覆盖剪贴板。
        let current = self.model().tab_in_scope(self.active)
            && self.tabs.get(self.active).is_some_and(|tab| {
                tab.meta().id == job.tab
                    && tab.meta().profile == job.profile
                    && tab.session.generation() == job.generation
                    && tab.viewport == job.viewport
            })
            && self.page_ready();
        if !current {
            self.journal.copying = None;
            self.toast("Page changed · Copy cancelled");
            return true;
        }
        match job.result.try_recv() {
            Err(async_channel::TryRecvError::Empty) => return false,
            Ok(Ok((count, json))) => {
                self.pending_clipboard = Some(json);
                self.toast(format!("Copied geometry for {count} elements"));
            }
            _ => self.toast("Could not export page elements"),
        }
        self.journal.copying = None;
        true
    }

    fn poll_copy_screenshot(&mut self) -> bool {
        let Some(job) = &self.journal.copying_screenshot else {
            return false;
        };
        let current = self.model().tab_in_scope(self.active)
            && self.tabs.get(self.active).is_some_and(|tab| {
                tab.meta().id == job.tab
                    && tab.meta().profile == job.profile
                    && tab.session.generation() == job.generation
                    && tab.viewport == job.viewport
            })
            && self.page_ready();
        if !current {
            self.journal.copying_screenshot = None;
            self.toast("Page changed · Copy cancelled");
            return true;
        }
        match job.result.try_recv() {
            Err(async_channel::TryRecvError::Empty) => return false,
            Ok(Ok((png, width, height, rgba))) => {
                match verve_browser::shell::clipboard_image::write_clipboard_image(
                    &png, width, height, &rgba,
                ) {
                    Ok(()) => self.toast("Page screenshot copied"),
                    Err(_) => self.toast("Could not copy page screenshot"),
                }
            }
            _ => self.toast("Could not copy page screenshot"),
        }
        self.journal.copying_screenshot = None;
        true
    }

    fn show_snapshot(&mut self, visit: Visit, path: PathBuf) {
        // 每次查看独立加载，关闭时释放解码图，不跨 Profile 复用文件缓存。
        let image = ImageCache::new(self.wake.clone()).file(&path, 1., 1.);
        self.journal.snapshot = Some(Snapshot {
            visit,
            path,
            image,
            loading: true,
        });
        self.sync_focus();
    }

    fn poll_viewer(&mut self) -> bool {
        let Some(snapshot) = &mut self.journal.snapshot else {
            return false;
        };
        if snapshot.visit.profile != self.workspace.current().profile {
            self.journal.snapshot = None;
            self.sync_focus();
            return true;
        }
        if snapshot.loading && (snapshot.image.is_ready() || snapshot.image.error().is_some()) {
            snapshot.loading = false;
            return true;
        }
        false
    }

    fn current_snapshot(&self) -> Option<&Snapshot> {
        self.journal
            .snapshot
            .as_ref()
            .filter(|s| s.visit.profile == self.workspace.current().profile)
    }

    pub(super) fn snapshot_open(&self) -> bool {
        self.current_snapshot().is_some()
    }

    pub(super) fn close_snapshot(&mut self) {
        if self.journal.snapshot.take().is_some() {
            self.focus_page();
        }
    }

    fn snapshot_live(&mut self) {
        let Some(snapshot) = self.current_snapshot() else {
            return;
        };
        if !web_url(&snapshot.visit.url) {
            self.toast("No web address for this snapshot");
            return;
        }
        let url = snapshot.visit.url.clone();
        self.close_snapshot();
        self.open(url, true);
    }

    fn snapshot_copy(&mut self) {
        if let Some(snapshot) = self.current_snapshot() {
            self.pending_clipboard = Some(snapshot.path.to_string_lossy().into_owned());
            self.toast("Snapshot path copied");
        }
    }

    fn snapshot_reveal(&mut self) {
        if let Some(snapshot) = self.current_snapshot()
            && rune::reveal_path(&snapshot.path).is_err()
        {
            self.toast("Could not reveal snapshot");
        }
    }

    pub(super) fn open_saved_snapshot(&mut self) {
        let Some((visit, path)) = self.message.take().and_then(|t| t.snapshot) else {
            return;
        };
        if visit.profile == self.workspace.current().profile {
            self.show_snapshot(visit, path);
        }
    }

    pub(super) fn reveal_saved_snapshot(&mut self) {
        let Some((_, path)) = self.message.take().and_then(|t| t.snapshot) else {
            return;
        };
        if rune::reveal_path(&path).is_err() {
            self.toast("Could not reveal snapshot");
        }
    }

    pub(super) fn snapshot_key(&mut self, key: KeyInput<'_>) -> bool {
        if !self.snapshot_open() {
            return false;
        }
        match key.key {
            "escape" => self.close_snapshot(),
            "enter" => self.snapshot_live(),
            "c" if key.control || key.platform => self.snapshot_copy(),
            _ => {}
        }
        true
    }
}

fn snapshot_header(visit: &Visit, t: Theme) -> El {
    let title = col()
        .grow(1.)
        .shrink()
        .gap(3.)
        .child(label(preview(&visit.title), 15., 600., t.text))
        .child(label(
            format!("{} · {}", timestamp(visit.unix_ms), preview(&visit.url)),
            12.,
            400.,
            t.muted,
        ));
    row()
        .w_full()
        .center_y()
        .gap(12.)
        .child(title)
        .child(super::view::button(
            t,
            "snapshot-close",
            "Close",
            ChromeIcon::TabClose,
            true,
            Browser::close_snapshot,
        ))
}

fn snapshot_preview(snapshot: &Snapshot, t: Theme) -> El {
    let preview = el()
        .key("snapshot-preview")
        .w_full()
        .min_h(0.)
        .grow(1.)
        .shrink()
        .center()
        .fill(Color::srgb(t.chrome));
    if snapshot.image.error().is_some() {
        preview.child(label("Snapshot unavailable", 14., 500., t.muted))
    } else if snapshot.loading {
        preview.child(label("Loading snapshot…", 14., 500., t.muted))
    } else {
        // 把图片从 flex 尺寸计算中移出，长图也不能把底部操作按钮挤出窗口。
        preview.child(
            el().key("snapshot-ready")
                .absolute(0., 0.)
                .w_full()
                .h_full()
                .pixels_fit(snapshot.image.pixels(), SurfaceFit::Fit),
        )
    }
}

fn snapshot_footer(visit: &Visit, t: Theme) -> El {
    let action = |key: &'static str, text: &'static str, image, press: fn(&mut Browser)| {
        row()
            .key(key)
            .role("button")
            .label(text)
            .h(32.)
            .px(9.)
            .radius(7.)
            .center_y()
            .gap(6.)
            .hover(Color::srgb(t.tab_hover))
            .child(icon(image, 15., Color::srgb(t.muted)))
            .child(label(text, 12., 500., t.text))
            .on_press(press)
    };
    let mut footer = row()
        .w_full()
        .gap(5.)
        .center_y()
        .child(el().grow(1.))
        .child(action(
            "snapshot-files",
            "Show in folder",
            ChromeIcon::FolderOpen,
            Browser::snapshot_reveal,
        ))
        .child(action(
            "snapshot-copy",
            "Copy path",
            ChromeIcon::Copy,
            Browser::snapshot_copy,
        ));
    if web_url(&visit.url) {
        footer = footer.child(action(
            "snapshot-open",
            "Open page",
            ChromeIcon::External,
            Browser::snapshot_live,
        ));
    }
    footer
}

pub(super) fn overlay(s: &Browser, t: Theme, size: (f32, f32)) -> Option<El> {
    let snapshot = s.current_snapshot()?;
    let scrim = el()
        .key("snapshot-scrim")
        .absolute(0., 0.)
        .w_full()
        .h_full()
        .no_window_drag()
        .hit()
        .fill(Color::BLACK.alpha(0.42))
        .on_background_press(Browser::close_snapshot);
    let panel = col()
        .key("snapshot-viewer")
        .absolute(size.0 * 0.03, size.1 * 0.04)
        .size(size.0 * 0.94, size.1 * 0.92)
        .no_window_drag()
        .hit()
        .on_background_press(|_: &mut Browser| {})
        .fill(Color::srgb(t.toolbar))
        .radius(14.)
        .padding(12.)
        .gap(10.)
        .border(1., Color::srgb(t.border))
        .shadow(5., 18., Color::BLACK.alpha(0.18))
        .child(snapshot_header(&snapshot.visit, t))
        .child(snapshot_preview(snapshot, t))
        .child(snapshot_footer(&snapshot.visit, t));
    Some(
        el().key("snapshot-overlay")
            .absolute(0., 0.)
            .w_full()
            .h_full()
            .child(scrim)
            .child(panel),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_selection_requires_the_same_profile_panel_and_query() {
        let mut visit = Visit::new(7, 1, 2, VisitKind::Snapshot, "https://example.org", "Saved");
        visit.snapshot = Some("a".repeat(32));
        let mut search = Search {
            profile: 7,
            snapshots: true,
            cursors: vec![90],
            page: HistoryPage {
                entries: vec![visit.clone()],
                next: Some(30),
                skipped: 0,
            },
            ..Default::default()
        };
        assert!(search.visible(7, Some(true)));
        assert!(!search.visible(7, None));
        assert!(!search.visible(8, Some(true)));
        assert_eq!(search.choice(0), Some(Choice::Open(visit)));
        assert_eq!(search.choice(1), Some(Choice::Older(30)));
        assert_eq!(search.choice(2), Some(Choice::Newer));
        search.pending = Some(13);
        assert_eq!(search.choice(1), None);
        search.pending = None;
        search.snapshots = false;
        assert_eq!(search.choice(0), None);
        search.snapshots = true;
        search.profile = 8;
        assert_eq!(search.choice(0), None);
    }

    #[test]
    fn offline_snapshot_never_navigates_to_local_or_inline_content() {
        for url in [
            "file:///page.png",
            "data:text/html,Saved",
            "https://user@example.org",
            "javascript:void(0)",
        ] {
            assert!(!web_url(url));
        }
        assert!(web_url("https://example.org"));
        assert_eq!(preview(&"页".repeat(200)).len(), 510);
    }

    #[test]
    fn saved_snapshot_toast_includes_path_and_opens_viewer() {
        let mut browser = Browser::new(None, false, None).expect("browser");
        let profile = browser.workspace.current().profile;
        let mut visit = Visit::new(
            profile,
            1,
            2,
            VisitKind::Snapshot,
            "https://example.org",
            "Saved",
        );
        visit.snapshot = Some("a".repeat(32));
        let path = PathBuf::from("snapshots").join("page.png");
        browser.toast_snapshot_saved(visit, path.clone());
        let toast = browser.message.as_ref().expect("saved toast");
        assert!(toast.text.contains(&path.to_string_lossy().into_owned()));
        assert!(toast.snapshot.is_some());
        browser.open_saved_snapshot();
        assert!(browser.snapshot_open());
        assert!(browser.message.is_none());
    }
}

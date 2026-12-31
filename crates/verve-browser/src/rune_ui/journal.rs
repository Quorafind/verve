//! Rune 端只持有当前检索页和查看器。记录、快照和索引仍由共享时间线处理。

use super::{
    browser::{Browser, Tab},
    icons::icon,
    view::label,
};
use rune::{
    ClipboardContent, ClipboardImage, Color, El, Image, ImageCache, SurfaceFit, col, el, row,
};
use std::path::PathBuf;
use verve_browser::geometry::Frame;
use verve_browser::shell::journal::{
    self, Copied, CopyKind, Copying, NOT_READY, PageStamp, Picked, Search, preview, timestamp,
    visit, web_url,
};
use verve_browser::shell::{
    icons::ChromeIcon, keys::KeyInput, tabs::TabInfo, theme::BrowserTheme as Theme,
};
use verve_browser::timeline::{SnapshotFrame, Visit, VisitKind};

#[derive(Default)]
pub(super) struct Journal {
    search: Search,
    snapshot: Option<Snapshot>,
    copying: Copying,
}

struct Snapshot {
    visit: Visit,
    path: PathBuf,
    image: Image,
    loading: bool,
}

impl Browser {
    pub(super) fn record_visit(&mut self, idx: usize, kind: VisitKind, url: &str, title: &str) {
        let (timeline, tab) = (self.timeline.as_ref(), self.tabs.get(idx));
        if let Err(message) = journal::record(&self.workspace, timeline, tab, kind, url, title) {
            self.toast(message);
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
        let timeline = self.timeline.as_ref();
        let search = &mut self.journal.search;
        match search.pick(timeline, &self.workspace, mode, idx) {
            None => {}
            Some(Picked::Rows(rows)) => self.history_results(rows),
            Some(Picked::Snapshot(visit, path)) => {
                self.close_prompt();
                self.show_snapshot(visit, path);
            }
            Some(Picked::Page(url)) => {
                self.close_prompt();
                self.open(url, true);
            }
            Some(Picked::Refused(message)) => self.toast(message),
        }
    }

    pub(super) fn poll_journal(&mut self) -> bool {
        let mut changed = self.poll_viewer() | self.poll_copies();
        let mode = self.history_open();
        while let Some(update) = self.journal.search.poll(
            self.timeline.as_ref(),
            &self.workspace,
            mode,
            &mut self.address,
        ) {
            changed |= !update.is_empty();
            match update.notice {
                Some(journal::Notice::Text(text)) => self.toast(text),
                Some(journal::Notice::Saved(visit, path)) => self.toast_snapshot_saved(visit, path),
                None => {}
            }
            if let Some(rows) = update.rows {
                self.history_results(rows);
            }
        }
        changed
    }

    /// 当前可以截取的页面。
    fn page_stamp(&self) -> Option<PageStamp> {
        if !self.model().tab_in_scope(self.active) || !self.page_ready() {
            return None;
        }
        let tab = self.current();
        Some(PageStamp {
            tab: tab.meta().id,
            profile: tab.meta().profile,
            generation: tab.session.generation(),
            viewport: tab.viewport,
        })
    }

    fn journal_frame(&self) -> Option<(&Tab, Frame, PageStamp)> {
        let page = self.page_stamp()?;
        let tab = self.current();
        let frame = Frame::read(&tab.surface, page.tab, page.generation, page.viewport.2)?;
        Some((tab, frame, page))
    }

    /// 冻结同一帧的图片、视频和字体映射，之后不再从活动标签取数据。
    fn freeze(&self, tab: &Tab, frame: Frame) -> SnapshotFrame {
        let glyphs = self.fonts.snapshot(&frame.page.list);
        let images = tab.surface.images.clone();
        SnapshotFrame::new(frame, images, tab.capture_videos(), glyphs)
    }

    pub(super) fn save_snapshot(&mut self) {
        let Some(worker) = &self.timeline else {
            self.toast("Snapshot storage unavailable");
            return;
        };
        let Some((tab, frame, _)) = self.journal_frame() else {
            self.toast(NOT_READY);
            return;
        };
        let visit = visit(
            &self.workspace,
            tab,
            VisitKind::Snapshot,
            tab.session.url(),
            tab.session.title(),
        );
        match worker.save_snapshot(visit, self.freeze(tab, frame)) {
            Ok(()) => self.toast("Saving snapshot…"),
            Err(err) => self.toast(format!("Could not save snapshot · {err}")),
        }
    }

    pub(super) fn copy_page(&mut self, kind: CopyKind) {
        if let Err(message) = self.start_copy(kind) {
            self.toast(message);
        }
    }

    fn start_copy(&mut self, kind: CopyKind) -> Result<(), &'static str> {
        if let Some(busy) = self.journal.copying.busy(kind) {
            return Err(busy);
        }
        let (tab, frame, page) = self.journal_frame().ok_or(NOT_READY)?;
        let wake = self.wake.clone();
        let wake = move || wake();
        match kind {
            CopyKind::Screenshot => {
                let capture = self.freeze(tab, frame);
                let work = move || Copied::screenshot(capture);
                self.journal.copying.start(kind, page, wake, work)
            }
            CopyKind::Elements => {
                let work = move || Copied::elements(&frame);
                self.journal.copying.start(kind, page, wake, work)
            }
        }
    }

    fn poll_copies(&mut self) -> bool {
        if self.journal.copying.is_idle() {
            return false;
        }
        let mut changed = false;
        let page = self.page_stamp();
        while let Some(result) = self.journal.copying.poll(page) {
            changed = true;
            let copied = match result {
                Ok(copied) => copied,
                Err(message) => {
                    self.toast(message);
                    continue;
                }
            };
            let message = copied.message();
            let content = match copied {
                Copied::Elements { json, .. } => ClipboardContent::new(json),
                Copied::Png(png) => {
                    let Some(image) = ClipboardImage::from_png(png) else {
                        self.toast(CopyKind::Screenshot.failed());
                        continue;
                    };
                    ClipboardContent::default().with_image(image)
                }
            };
            self.pending_clipboard = Some(content);
            self.toast(message);
        }
        changed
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
            self.pending_clipboard = Some(ClipboardContent::new(snapshot.path.to_string_lossy()));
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

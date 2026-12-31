//! 页面线程只负责唤醒。先接收完整的一批事件，再操作可能改变标签顺序的 UI。

use rune::Tx;
use std::time::Instant;
use verve_browser::page_guest::TabAction;
use verve_browser::shell::commands::Mode;
use verve_browser::shell::navigation::{Navigation, window_title};
use verve_browser::shell::surface;

use super::browser::{Browser, Tab};
use super::clipboard;
use super::dialogs::choose_files;
use super::video::Videos;

#[derive(Default)]
struct PageUpdates {
    pending: Vec<((u64, u64), TabAction)>,
    changed: bool,
    metadata: bool,
    refresh_select: bool,
    /// 只为下载而打开、已没有页面可显示的标签。
    abandoned: Vec<u64>,
}

impl Browser {
    pub(super) fn poll(&mut self, _: f64, tx: &mut Tx) -> bool {
        if self.closing {
            self.persist_workspace();
            tx.close_window();
            return false;
        }
        let mut changed = self.poll_little(tx);
        changed |= self.sync_appearance(tx);
        #[cfg(feature = "devtools")]
        {
            changed |= self.poll_console(tx);
        }
        let updates = self.poll_pages(tx);
        if updates.refresh_select {
            self.refresh_select();
        }
        changed |= updates.changed;
        changed |= self.dispatch_actions(updates.pending);
        for id in updates.abandoned {
            self.close(id);
            changed = true;
        }
        if self.applied_fullscreen != self.fullscreen {
            if self.fullscreen {
                self.layout_editor.dismiss_menu();
                self.layout_ui = Default::default();
                self.cancel_sidebar_drag();
            }
            self.applied_fullscreen = self.fullscreen;
            self.refresh_visibility();
            tx.set_full_screen(self.fullscreen);
            changed = true;
        }
        changed |= self.check_archive();
        changed |= self.poll_background(tx);
        changed |= self.poll_storage(tx, updates.metadata);
        changed |= self.poll_settings(tx);
        verve_browser::extensions::poll_extension_memory(
            &mut self.ext_memory_due,
            std::iter::once(&self.cookies).chain(self.profiles.values()),
        );
        changed |= self.poll_journal();
        changed |= self.pump_boosts();
        changed |= self.poll_dialog(tx);
        changed |= self.poll_find(tx);
        changed |= self.poll_downloads(tx);
        changed |= self.poll_sidebar(tx);
        changed |= self.poll_loader(tx);
        if let Some(content) = self.pending_clipboard.take() {
            tx.copy_rich_then(content, |s: &mut Self, result, _| {
                if result.is_err() {
                    s.toast("Could not write to the clipboard");
                }
            });
        }
        self.sync_focus();
        let now = Instant::now();
        if let Some(due) = self.archive_check {
            tx.wake_after(due.saturating_duration_since(now));
        }
        if let Some(toast) = self.message.as_ref() {
            if toast.until <= now {
                self.message = None;
                changed = true;
            } else {
                tx.wake_after(toast.until - now);
            }
        }
        let tab = &self.tabs[self.active];
        if self.window_title != tab.session.title() {
            self.window_title = tab.session.title().to_owned();
            tx.set_title(window_title(&self.window_title));
        }
        changed |= self.paint_visible_pages();
        if self.capture.pending() {
            changed |= self.capture.poll(self.window_ready(), tx);
        }
        changed
    }

    fn poll_pages(&mut self, tx: &mut Tx) -> PageUpdates {
        let mut updates = PageUpdates::default();
        for i in 0..self.tabs.len() {
            let active = i == self.active;
            let visible = self.model().tab_visible(i);
            let tab = &mut self.tabs[i];
            let source = (tab.meta.id, tab.session.generation());
            let (view, actions) = tab.session.poll();
            // 仍需 poll 归还帧额度，但不能让途中收到的旧帧重新占用后台表面。
            #[cfg(feature = "renderer-process")]
            let view = view.filter(|frame| {
                visible
                    || !frame
                        .display_list
                        .as_deref()
                        .is_some_and(verve_browser::page_guest::is_projected_frame)
            });
            if let Some(view) = view {
                let pending = tab.frames.input_pending();
                tab.frames.observe(&view);
                // 点击未改变内容或滚到边界时也要恢复页面就绪标记。
                updates.changed |= visible && pending && !tab.frames.input_pending();
                let result =
                    surface::present(&mut tab.surface, view, tab.session.has_live_videos());
                if visible {
                    tab.paint_needed |= result.content_changed || result.viewport_changed;
                    updates.changed |= result.redraw;
                    updates.refresh_select |= active;
                }
                if !active {
                    tab.surface.open_select = None;
                }
            }
            if visible {
                // macOS 的 Rune 已由显示链路驱动。再等 16 ms 会错过高刷屏的下一帧。
                let delay = if cfg!(target_os = "macos") && self.interactive {
                    tab.frames.tick_on_frame(&tab.session, tx.frame_id())
                } else {
                    tab.frames.tick(&tab.session)
                };
                if let Some(delay) = delay {
                    tx.wake_after(delay);
                }
            }
            for action in actions {
                match action {
                    #[cfg(feature = "renderer-process")]
                    TabAction::RendererExited => updates.pending.push((source, action)),
                    TabAction::CloseRequested => updates.pending.push((source, action)),
                    TabAction::DocumentChanged(_) => {
                        // 返回的显示清单属于前一代文档。
                        self.tabs[i].new_document();
                        if active {
                            self.dismiss_popups();
                            self.fullscreen = false;
                        }
                        updates.changed = true;
                    }
                    TabAction::MetaChanged => {
                        updates.metadata = true;
                        updates.changed = true;
                        let tab = &mut self.tabs[i];
                        if tab.session.internal_page().is_none() {
                            tab.settings_site = None;
                            tab.return_to = None;
                        }
                        if active {
                            self.address.sync_from_navigation(tab.session.url());
                        }
                    }
                    TabAction::Visit { kind, url, title } => {
                        updates.metadata = true;
                        self.record_visit(i, kind, &url, &title);
                    }
                    TabAction::Download { request, abandoned } => {
                        self.page_download(*request);
                        if abandoned && self.tabs.len() > 1 {
                            updates.abandoned.push(source.0);
                        }
                    }
                    TabAction::WriteClipboard(data) if active => {
                        if let Some(content) = clipboard::content(*data) {
                            tx.copy_rich(content);
                        }
                    }
                    TabAction::ReadClipboard(asked) if active => {
                        // 读取期间切走的标签不再接收粘贴，由会话核对。
                        tx.read_clipboard(move |s: &mut Self, content, _| {
                            let data = clipboard::data(content);
                            s.current().session.answer_clipboard(asked, data);
                        });
                    }
                    TabAction::ChooseFiles(choice) if active => choose_files(choice, tx),
                    // 看不见的标签不弹选择框，但要回答页面，之后才能再选。
                    TabAction::ChooseFiles(choice) => {
                        self.tabs[i].session.answer_files(&choice, Vec::new());
                    }
                    TabAction::Dialog(call) if active => {
                        self.open_dialog(call);
                        updates.changed = true;
                    }
                    TabAction::Dialog(call) => {
                        self.tabs[i].session.answer_dialog(
                            &call,
                            verve_dom::DialogAnswer::Cancel,
                            false,
                        );
                    }
                    TabAction::Notice(message) if active => {
                        self.toast(message);
                        updates.changed = true;
                    }
                    TabAction::FullscreenChanged(on) if active => {
                        self.fullscreen = on;
                        updates.changed = true;
                    }
                    TabAction::ContextMenu(_)
                    | TabAction::OpenTab { .. }
                    | TabAction::Peek { .. }
                    | TabAction::CommandBar
                    | TabAction::Zoom(_)
                        if visible =>
                    {
                        updates.pending.push((source, action))
                    }
                    _ => {}
                }
            }
        }
        updates
    }

    /// 前面的操作可能已切换空间、关闭预览或复用分栏，执行前重新确认原文档。
    fn dispatch_actions(&mut self, pending: Vec<((u64, u64), TabAction)>) -> bool {
        let mut changed = false;
        for ((id, generation), action) in pending {
            let Some(i) = self.model().tab_index(id) else {
                continue;
            };
            if self.tabs[i].session.generation() != generation {
                continue;
            }
            // 进程退出与脚本关窗也要处理后台和其他空间的标签，不能套用前台交互过滤。
            #[cfg(feature = "renderer-process")]
            if matches!(action, TabAction::RendererExited) {
                self.renderer_exited(i);
                changed = true;
                continue;
            }
            if matches!(action, TabAction::CloseRequested) {
                let id = self.tabs[i].meta.id;
                self.close(id);
                changed = true;
                continue;
            }
            if !self.model().tab_visible(i)
                || (self.model().peek_parent().is_some() && self.active != i)
            {
                continue;
            }
            let blocked = self.basic_interaction_blocked() || self.switcher_open();
            match action {
                TabAction::Zoom(step) => self.zoom_page(i, step),
                // 另开的紧凑窗口只接受地址，提交的内容在原窗口打开。
                TabAction::OpenTab { url, opening }
                    if self.is_little() && opening.body.is_some() =>
                {
                    self.navigate(Navigation::Link(&url, &opening))
                }
                TabAction::OpenTab { url, .. } | TabAction::Peek { url, .. }
                    if self.is_little() =>
                {
                    self.open_little(url)
                }
                TabAction::OpenTab { url, opening } if blocked => {
                    self.push_background(url, opening);
                    self.persist_workspace();
                }
                TabAction::OpenTab { url, opening } => self.open_from(url, opening),
                TabAction::Peek { url, opening } if !blocked => {
                    if i != self.active {
                        self.activate(i);
                    }
                    self.open_peek(url, opening)
                }
                TabAction::CommandBar if self.is_little() => self.focus_address(),
                TabAction::CommandBar if !blocked => self.prompt(Mode::Search),
                TabAction::ContextMenu(params) if i == self.active && !blocked => {
                    self.open_menu(params)
                }
                _ => continue,
            }
            changed = true;
        }
        changed
    }

    fn paint_visible_pages(&mut self) -> bool {
        let mut changed = false;
        let gpu = self.gpu.get();
        for tab in &mut self.tabs {
            if tab.hidden_since.is_some() || tab.surface.list.is_none() {
                continue;
            }
            // 导航动作处理完且新文档已发布，才可消费单消费者通道。
            let Some((w, h)) = tab.surface.published_viewport() else {
                continue;
            };
            let live = tab.session.live_videos_handle();
            if live.is_some() && tab.update_videos(gpu) {
                changed = true;
                tab.paint_needed |= !tab.pixels.composited();
            }
            if !std::mem::take(&mut tab.paint_needed) && tab.pixels.gpu_requested() == gpu {
                continue;
            }
            let surface = &tab.surface;
            if let Some(list) = &surface.list {
                let size = (w, h, tab.viewport.2);
                tab.paint_failed = !tab.pixels.paint(super::pixels::Frame {
                    list,
                    images: &surface.images,
                    videos: &surface.videos,
                    direct: tab.live.as_ref(),
                    sink: live.as_deref(),
                    glyphs: &*self.fonts,
                    viewport: size,
                    background: verve_layout::canvas_color(
                        surface.snapshot.as_ref(),
                        self.dark.get(),
                    ),
                    gpu,
                });
                changed = true;
            }
        }
        changed
    }
}

impl Tab {
    fn update_videos(&mut self, gpu: bool) -> bool {
        // CPU 启动时只借用快照。启用直通后始终以增量表为准，避免设备切换
        // 将已被取走的暂停帧误判为删除，也不再保留旧快照的像素引用。
        if gpu && self.live.is_none() {
            self.surface.videos = Default::default();
            self.session.reset_live_video_cursor();
            self.live = Some(Videos::default());
            self.paint_needed = true;
        }
        if let Some(videos) = &mut self.live {
            let changed = self
                .session
                .poll_live_videos_delta()
                .is_some_and(|(frames, removed)| videos.update(frames, &removed));
            #[cfg(all(windows, feature = "media"))]
            videos.check_presentation(gpu);
            changed
        } else {
            self.session
                .poll_live_videos()
                .is_some_and(|frames| self.surface.show_videos(frames))
        }
    }

    pub(super) fn capture_videos(&self) -> std::sync::Arc<verve_page::VideoFrameTable> {
        self.live
            .as_ref()
            .map_or_else(|| self.surface.videos.clone(), Videos::capture)
    }
}

#[cfg(all(test, feature = "renderer-process"))]
mod tests {
    use super::*;
    use verve_browser::url_bar::START_URL;
    use verve_browser::workspace::Tier;

    fn source(tab: &Tab) -> (u64, u64) {
        (tab.meta.id, tab.session.generation())
    }

    #[test]
    fn hidden_projected_surface_is_released_without_waiting_for_the_timer() {
        let mut b = Browser::new(None, false, None).unwrap();
        b.open("about:blank".into(), true);
        let index = b.active;
        b.tabs[index].surface.list = Some(std::sync::Arc::new(verve_layout::DisplayList {
            revision: u64::MAX,
            ..Default::default()
        }));
        b.open_peek("about:blank".into(), Default::default());
        assert!(b.tabs[index].surface.list.is_some());
        b.dismiss_peek();
        b.open("about:blank".into(), true);
        assert!(b.tabs[index].hidden_since.is_some());
        assert!(b.tabs[index].surface.list.is_none());
    }

    #[test]
    fn renderer_exits_in_a_batch_do_not_target_shifted_indices_or_close_the_window() {
        let mut b = Browser::new(None, false, None).unwrap();
        b.open("about:blank".into(), true);
        let first = source(b.current());
        b.open(START_URL.into(), true);
        let second = source(b.current());
        b.dispatch_actions(vec![
            (first, TabAction::RendererExited),
            ((second.0, second.1 - 1), TabAction::RendererExited),
        ]);
        // Hidden first tab is discarded rather than deleted; stale generation on active second tab is ignored.
        assert_eq!(b.tabs.len(), 2);
        assert_eq!(source(b.current()), second);
        let first_idx = b.model().tab_index(first.0).expect("first kept");
        assert!(b.tabs[first_idx].session.is_discarded());
        assert!(!b.current().session.is_crashed());

        // Visible active tab transitions to Sad Tab preserving URL and tab identity.
        b.dispatch_actions(vec![(second, TabAction::RendererExited)]);
        assert!(!b.closing);
        assert_eq!(b.current().meta.id, second.0);
        assert!(b.current().session.is_crashed());
        assert_eq!(b.current().session.url(), START_URL);
        let crashed_gen = b.current().session.generation();
        let active = b.active;
        b.tabs[active].session.reload();
        assert!(!b.current().session.is_crashed());
        assert!(b.current().session.generation() > crashed_gen);
    }

    #[test]
    fn renderer_exit_closes_peek_and_shows_sad_tab_for_parent() {
        let mut b = Browser::new(None, false, None).unwrap();
        b.open(START_URL.into(), true);
        let parent = source(b.current());
        b.open_peek("about:blank".into(), Default::default());
        let peek = source(b.current());
        b.dispatch_actions(vec![(peek, TabAction::RendererExited)]);
        assert_eq!(source(b.current()), parent);

        b.open_peek("about:blank".into(), Default::default());
        let peek = source(b.current());
        b.dispatch_actions(vec![(parent, TabAction::RendererExited)]);
        // Parent stays preserved behind the active peek as a Sad Tab without disturbing the peek.
        assert_eq!(b.tabs.len(), 2);
        assert_eq!(source(b.current()), peek);
        let parent_idx = b.model().tab_index(parent.0).expect("parent kept");
        assert!(b.tabs[parent_idx].session.is_crashed());
    }

    #[test]
    fn renderer_exit_in_split_shows_sad_tab_on_visible_pin_and_keeps_neighbor() {
        let mut b = Browser::new(None, false, None).unwrap();
        b.open(START_URL.into(), true);
        let host = source(b.current());
        let id = b.push_deferred("about:blank".into(), Tier::Pinned(None));
        b.split_with(host.0, id, false);
        let pin = source(b.current());
        b.dispatch_actions(vec![(pin, TabAction::RendererExited)]);
        assert!(b.model().split_active());
        let index = b.model().tab_index(id).expect("pin kept");
        assert!(b.tabs[index].session.is_crashed());
        assert!(b.tabs[index].session.generation() > pin.1);
        let host_idx = b.model().tab_index(host.0).expect("host kept");
        assert!(!b.tabs[host_idx].session.is_crashed());
    }
}

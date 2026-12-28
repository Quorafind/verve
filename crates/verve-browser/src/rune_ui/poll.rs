//! 页面线程只负责唤醒。先接收完整的一批事件，再操作可能改变标签顺序的 UI。

use rune::Tx;
use std::time::Instant;
use verve_browser::page_guest::TabAction;
use verve_browser::shell::commands::Mode;
use verve_browser::shell::navigation::window_title;
use verve_browser::shell::surface;

use super::browser::{Browser, Tab};
use super::video::Videos;

#[derive(Default)]
struct PageUpdates {
    pending: Vec<((u64, u64), TabAction)>,
    changed: bool,
    metadata: bool,
    refresh_select: bool,
}

impl Browser {
    pub(super) fn poll(&mut self, _: f64, tx: &mut Tx) -> bool {
        if self.closing {
            self.persist_workspace();
            tx.close_window();
            return false;
        }
        let mut changed = self.poll_little(tx);
        #[cfg(feature = "devtools")]
        {
            changed |= self.poll_console();
        }
        let updates = self.poll_pages(tx);
        if updates.refresh_select {
            self.refresh_select();
        }
        changed |= updates.changed;
        changed |= self.dispatch_actions(updates.pending);
        if self.applied_fullscreen != self.fullscreen {
            self.applied_fullscreen = self.fullscreen;
            self.refresh_visibility();
            tx.set_full_screen(self.fullscreen);
            changed = true;
        }
        changed |= self.check_archive();
        changed |= self.poll_background(tx);
        changed |= self.poll_storage(tx, updates.metadata);
        changed |= self.poll_settings(tx);
        changed |= self.poll_journal();
        changed |= self.pump_boosts();
        changed |= self.poll_sidebar(tx);
        changed |= self.poll_loader(tx);
        if let Some(text) = self.pending_clipboard.take() {
            tx.copy(text);
        }
        self.sync_focus();
        let now = Instant::now();
        if let Some(due) = self.archive_check {
            tx.wake_after(due.saturating_duration_since(now));
        }
        if let Some((_, until)) = self.message.as_ref() {
            if *until <= now {
                self.message = None;
                changed = true;
            } else {
                tx.wake_after(*until - now);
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
            if let Some(view) = view {
                tab.frames.observe(&view);
                let result =
                    surface::present(&mut tab.surface, view, tab.session.has_live_videos());
                if visible {
                    tab.paint_needed |= result.redraw || result.viewport_changed;
                    updates.refresh_select |= active;
                }
                if !active {
                    tab.surface.open_select = None;
                }
            }
            if visible && let Some(delay) = tab.frames.tick(&tab.session) {
                tx.wake_after(delay);
            }
            for action in actions {
                match action {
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
                    TabAction::WriteClipboard(text) if active => tx.copy(text),
                    TabAction::FullscreenChanged(on) if active => {
                        self.fullscreen = on;
                        updates.changed = true;
                    }
                    TabAction::ContextMenu(_)
                    | TabAction::OpenTab { .. }
                    | TabAction::Peek { .. }
                    | TabAction::CommandBar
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
            if self.tabs[i].session.generation() != generation
                || !self.model().tab_visible(i)
                || (self.model().peek_parent().is_some() && self.active != i)
            {
                continue;
            }
            let blocked = self.basic_interaction_blocked() || self.switcher_open();
            match action {
                TabAction::OpenTab { url, .. } | TabAction::Peek { url } if self.is_little() => {
                    self.open_little(url)
                }
                TabAction::OpenTab {
                    url,
                    user_activated,
                } if blocked => {
                    self.push_background(url, user_activated);
                    self.persist_workspace();
                }
                TabAction::OpenTab {
                    url,
                    user_activated,
                } => self.open(url, user_activated),
                TabAction::Peek { url } if !blocked => {
                    if i != self.active {
                        self.activate(i);
                    }
                    self.open_peek(url)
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
                    dark: self.dark,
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
            self.session
                .poll_live_videos_delta()
                .is_some_and(|(frames, removed)| videos.update(frames, &removed))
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

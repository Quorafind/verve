//! 收取渲染器的帧和事件，在所属文档有效时记录反馈，再处理导航和标签操作。
use super::*;

impl TabSession {
    /// Drains the newest view and any queued page events from the active isolate.
    pub fn poll(&mut self) -> (Option<PageView>, Vec<TabAction>) {
        if self.close_requested.swap(false, Ordering::AcqRel) {
            return (None, vec![TabAction::CloseRequested]);
        }
        #[cfg(feature = "renderer-process")]
        let (mut root_remote_frames, mut root_frame_events) = (None, Vec::new());
        let (mut view, events, incoming_dialog, dead) = match &mut self.renderer {
            None => return (None, Vec::new()),
            Some(Renderer::Local(isolate)) => {
                let guard = isolate.lock().unwrap_or_else(|e| e.into_inner());
                (
                    guard.take_view(),
                    guard.take_events(),
                    self.dialogs.take_local(),
                    matches!(guard.health(), verve::isolate::Health::Dead(_)),
                )
            }
            #[cfg(feature = "renderer-process")]
            Some(Renderer::Process(process)) => match process.poll() {
                Some(polled) => {
                    root_remote_frames = polled.remote_frames;
                    root_frame_events = polled.frame_events;
                    (
                        polled.frame,
                        polled.events,
                        polled
                            .dialog
                            .map(|(ticket, req)| dialog::IncomingDialog::Process(ticket, req)),
                        false,
                    )
                }
                None => {
                    // 退出优先于排队的导航或重载，不能为已被结束的标签重启进程。
                    self.freeze_feedback();
                    self.close();
                    return (None, vec![TabAction::RendererExited]);
                }
            },
        };
        if self.visible && !self.crashed {
            if let Some(frame) = &view {
                self.feedback
                    .frame(frame.applied, frame.wants_frame, Instant::now());
            }
            #[cfg(feature = "renderer-process")]
            if let Some(frame) = self.renderer_observation() {
                self.feedback
                    .frame(frame.applied, frame.wants_frame, Instant::now());
            }
        }
        self.drain_previous();
        let mut actions = Vec::new();
        let mut meta_dirty = false;
        if dead && self.loading {
            self.loading = false;
            meta_dirty = true;
        }
        let mut pending_nav = None;
        let mut pending_reload = None;
        let generation = self.generation;
        for event in events {
            if !self.crashed && generation == self.generation {
                self.feedback.event(&event);
            }
            meta_dirty |=
                self.apply_event(event, &mut actions, &mut pending_nav, &mut pending_reload);
        }
        if let Some(incoming) = incoming_dialog {
            self.receive_dialog(incoming, &mut actions);
        }
        #[cfg(feature = "renderer-process")]
        if self.generation == generation
            && matches!(self.renderer, Some(Renderer::Process(_)))
            && let Some(settings) = crate::page_guest::process::settings()
        {
            let mut oopif_dirty = false;
            let previous_keep_alive = self.is_keep_alive();
            let mut oopif_top_nav = None;
            if let Some(overlays) = root_remote_frames {
                oopif_dirty |= self.frames.borrow_mut().update_geometries(
                    0,
                    overlays,
                    self.viewport.2,
                    self.visible,
                );
            }
            let root_url = self.url().to_owned();
            let spawn_ctx = frames::SpawnContext {
                settings,
                tab_id: self.id,
                window_id: self.window_id,
                root_url: &root_url,
                generation: self.generation,
                scale: self.viewport.2,
                zoom: self.zoom,
                dark: self.dark,
                visible: self.visible,
                remote_fonts: self.remote_fonts,
                reduce_motion: self.reduce_motion,
                start_color: self.start_color,
                measurer: &self.measurer,
                cookies: &self.cookies,
                wake: &self.wake,
                #[cfg(feature = "devtools")]
                console: &self.console,
            };
            let root_send = |cmd: crate::page_guest::process::HostToFrame| {
                if let Some(Renderer::Process(process)) = &self.renderer {
                    process.send_frame_command(cmd);
                }
            };
            if !root_frame_events.is_empty() {
                oopif_dirty |= self.frames.borrow_mut().handle_frame_events(
                    0,
                    root_frame_events,
                    &spawn_ctx,
                    &root_send,
                    &mut oopif_top_nav,
                );
            }
            let polled_frames = self.frames.borrow_mut().poll_all(&spawn_ctx, &root_send);
            self.dialogs.prune_subframe(self.frames.get_mut());
            meta_dirty |= previous_keep_alive != self.is_keep_alive();
            oopif_dirty |= polled_frames.composite_dirty;
            if let Some(top) = polled_frames.top_nav {
                oopif_top_nav = Some(top);
            }
            for (frame, child_event) in polled_frames.events {
                match child_event {
                    TabEvent::ReadClipboard { call } => {
                        self.ask_clipboard(frame, call, &mut actions)
                    }
                    TabEvent::ChooseFiles(request) => {
                        actions.extend(self.ask_files(frame, request).map(TabAction::ChooseFiles));
                    }
                    event => {
                        meta_dirty |= self.apply_event(
                            event,
                            &mut actions,
                            &mut pending_nav,
                            &mut pending_reload,
                        );
                    }
                }
            }
            for (frame_tok, ticket, req) in polled_frames.dialogs {
                self.receive_dialog(
                    dialog::IncomingDialog::Subframe(frame_tok, ticket, req),
                    &mut actions,
                );
            }
            if let Some((url, user_activated)) = oopif_top_nav
                && pending_nav.is_none()
            {
                let mut opening = Opening::default();
                opening.source.user_activated = user_activated;
                pending_nav = Some((url, false, opening));
            }
            if view.is_some() || oopif_dirty {
                view = self.frames.get_mut().compose(view);
            }
        }
        if self.generation != generation {
            // 导航变成下载后已回到原页面，这一帧属于被放弃的文档。
            view = None;
        }
        if let Some((url, replace, opening)) = pending_nav {
            self.navigate_from(url, replace, opening);
            actions.push(TabAction::DocumentChanged(self.generation));
            meta_dirty = true;
        } else if let Some(source) = pending_reload {
            self.reload_from(source);
            actions.push(TabAction::DocumentChanged(self.generation));
            meta_dirty = true;
        }
        if meta_dirty {
            actions.push(TabAction::MetaChanged);
        }
        (view, actions)
    }

    fn commit_document(&mut self, url: String, actions: &mut Vec<TabAction>) {
        self.previous = None;
        self.committed = true;
        let kind = if same_address(self.url(), &url) {
            self.history.update_url(url.clone());
            self.visit
        } else {
            self.history.replace(url.clone());
            VisitKind::Redirect
        };
        let redirected = kind == VisitKind::Redirect;
        actions.push(self.visit_action(kind, url.clone()));
        // 重定向后可能换了网站。
        self.sync_zoom();
        self.sync_extensions_on_commit(&url, redirected);
    }

    fn update_in_page_url(&mut self, url: String, actions: &mut Vec<TabAction>) {
        self.history.update_url(url.clone());
        if self.committed {
            actions.push(self.visit_action(VisitKind::SameDocument, url));
        }
    }

    fn visit_action(&self, kind: VisitKind, url: String) -> TabAction {
        TabAction::Visit {
            kind,
            url,
            title: self.title().to_owned(),
        }
    }

    fn update_visit_title(&mut self, title: String, actions: &mut [TabAction]) {
        self.history.update_title(title);
        // 剪贴板等动作可能插在提交与标题事件之间。只给本批最后一次访问回填，
        // 即使 SPA 多次返回相同地址，也不改写先前步骤的标题。
        if self.committed
            && let Some(TabAction::Visit { url, title, .. }) = actions
                .iter_mut()
                .rev()
                .find(|action| matches!(action, TabAction::Visit { .. }))
            && url == self.url()
        {
            *title = self.title().to_owned();
        }
    }

    pub(super) fn apply_event(
        &mut self,
        event: TabEvent,
        actions: &mut Vec<TabAction>,
        pending_nav: &mut Option<(String, bool, Opening)>,
        pending_reload: &mut Option<RequestSource>,
    ) -> bool {
        match event {
            // 崩溃恢复页只用来展示静态说明与“Reload”按钮，绝不能覆盖原地址、标题或写入历史记录。
            TabEvent::LoadStarted
            | TabEvent::Committed { .. }
            | TabEvent::InPageUrl { .. }
            | TabEvent::DomContentLoaded
            | TabEvent::LoadFinished
            | TabEvent::LoadFailed { .. }
            | TabEvent::TitleChanged(_)
                if self.crashed =>
            {
                return false;
            }
            // 防止网页通过重定向、同文档变更或错误地址写入原生路由，
            // 否则后退、刷新或恢复工作区时会把它当成宿主发起的导航。
            TabEvent::Committed { ref url }
            | TabEvent::InPageUrl { ref url }
            | TabEvent::LoadFailed { ref url, .. }
                if InternalPage::parse(url).is_some() =>
            {
                return false;
            }
            TabEvent::ContextMenu(mut params) => {
                if self.visible {
                    for source in [&mut params.link_source, &mut params.src_source] {
                        *source = opening::reported(std::mem::take(source));
                    }
                    actions.push(TabAction::ContextMenu(params));
                }
                return false;
            }
            TabEvent::LoadStarted => {
                self.loading = true;
                self.dom_ready = false;
            }
            TabEvent::Committed { url } => self.commit_document(url, actions),
            TabEvent::InPageUrl { url } => self.update_in_page_url(url, actions),
            TabEvent::DomContentLoaded => {
                if !self.loading || self.dom_ready {
                    return false;
                }
                self.dom_ready = true;
            }
            TabEvent::LoadFinished => {
                self.loading = false;
                self.dom_ready = false;
            }
            TabEvent::LoadFailed { url, .. } => {
                self.previous = None;
                self.committed = false;
                self.dom_ready = false;
                self.history.update_url(url);
                self.loading = false;
            }
            TabEvent::TitleChanged(title) => self.update_visit_title(title, actions),
            TabEvent::NavigateRequest {
                url,
                replace,
                opening,
            } => {
                if is_allowed_navigation(&url)
                    && let Some(opening) =
                        navigation::reported(self.url(), &url, opening, self.last_activation.get())
                {
                    *pending_nav = Some((url, replace, opening));
                }
                return false;
            }
            TabEvent::ReloadRequest { source } => {
                *pending_reload = Some(opening::reported(source));
                return false;
            }
            TabEvent::OpenTab { url, opening } => {
                if opening.body.is_none()
                    && self.url() == START_URL
                    && url.trim_end_matches('/') == "verve://command"
                {
                    actions.push(TabAction::CommandBar);
                } else if is_allowed_navigation(&url)
                    && let Some(mut opening) =
                        navigation::reported(self.url(), &url, opening, self.last_activation.get())
                {
                    if let Some(handle) = opening.window_handle {
                        if self.cookies.windows().claim_child(self.window_id, handle) {
                            opening.opener_window = Some(self.window_id);
                        } else {
                            opening.window_handle = None;
                            opening.opener_window = None;
                        }
                    }
                    actions.push(TabAction::OpenTab { url, opening });
                }
                return false;
            }
            TabEvent::Download(download) => {
                let navigation = download.navigation;
                self.page_download(*download, actions);
                return navigation;
            }
            TabEvent::Peek { url, opening } => {
                if is_allowed_navigation(&url)
                    && let Some(opening) =
                        navigation::reported(self.url(), &url, opening, self.last_activation.get())
                {
                    actions.push(TabAction::Peek { url, opening });
                }
                return false;
            }
            TabEvent::FormProblem(message) => {
                let message = notice(&message);
                if self.visible && !message.is_empty() {
                    actions.push(TabAction::Notice(message));
                }
                return false;
            }
            TabEvent::WriteClipboard(data) => {
                actions.push(TabAction::WriteClipboard(data));
                return false;
            }
            TabEvent::ReadClipboard { call } => {
                self.ask_clipboard(0, call, actions);
                return false;
            }
            TabEvent::ChooseFiles(request) => {
                actions.extend(self.ask_files(0, request).map(TabAction::ChooseFiles));
                return false;
            }
            TabEvent::ZoomDelta { zoom_in } => {
                actions.push(TabAction::Zoom(if zoom_in { Step::In } else { Step::Out }));
                return false;
            }
            TabEvent::KeepAlive(on) => return std::mem::replace(&mut self.keep_alive, on) != on,
            TabEvent::FormDraft { epoch } => {
                return !self.visible && epoch == self.freeze.epoch && !self.typed.replace(true);
            }
            TabEvent::FreezeChanged { epoch, frozen } => {
                return !self.visible
                    && epoch == self.freeze.epoch
                    && std::mem::replace(&mut self.freeze.frozen, frozen) != frozen;
            }
            TabEvent::ManualFreezeResult { epoch, accepted } => {
                return !self.visible && self.freeze.complete_manual(epoch, accepted);
            }
            TabEvent::SlowPhase { .. } => return false,
            TabEvent::Found(report) => return self.note_found(report),
            TabEvent::FullscreenChanged(on) => {
                actions.push(TabAction::FullscreenChanged(on));
                return false;
            }
        }
        true
    }
}

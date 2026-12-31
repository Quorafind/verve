//! Shell input dispatch, media playback pumping, and DOM load/request event collection.

use std::time::{Duration, Instant};

use verve_dom::{LoadEvent, Request};
use verve_page::{DragInput, PageInput, PointerKind, dispatch_person_input, live_node, pump_media};

use super::{TabEvent, WebPageGuest};
use crate::url_bar::error_page_html;

/// 只接管显式预览和固定页的跨源链接，其他组合键由原有导航策略处理。
pub(super) fn configure_link_previews(
    document: &verve_dom::Document,
    pinned_links: bool,
    shift_click: bool,
) {
    document.set_link_preview_filter(move |page, link, modifiers| {
        matches!(link.scheme(), "http" | "https")
            && !modifiers.ctrl
            && !modifiers.meta
            && !modifiers.alt
            && if modifiers.shift {
                shift_click
            } else {
                pinned_links && page.origin() != link.origin()
            }
    });
}

impl WebPageGuest {
    /// Applies one shell input message to this page.
    pub fn apply_input(&mut self, input: PageInput) {
        if self.lifecycle.frozen {
            match input {
                PageInput::Visibility(visible) => {
                    self.set_tab_visibility(visible, self.lifecycle.visibility_epoch);
                }
                PageInput::Viewport {
                    width,
                    height,
                    scale,
                } => {
                    self.publish.pending_viewport = Some((width, height, scale));
                }
                PageInput::ColorScheme { dark } => {
                    self.lifecycle.deferred_color_scheme = Some(dark);
                }
                input @ (PageInput::ClipboardContents { .. }
                | PageInput::Files { .. }
                | PageInput::Pick { .. }
                | PageInput::Choose { .. }) => self.lifecycle.deferred_inputs.push(input),
                _ => {}
            }
            return;
        }
        if !matches!(input, PageInput::Visibility(false)) {
            self.note_activity();
        }
        // Coalesce consecutive pointer moves and viewport resizes within one isolate turn so
        // high-rate mice or rapid fullscreen/resize transitions never run redundant reflows.
        if matches!(
            input,
            PageInput::Pointer {
                kind: PointerKind::Move,
                ..
            }
        ) {
            self.publish.pending_pointer_move = Some(input);
            return;
        }
        if let PageInput::Viewport {
            width,
            height,
            scale,
        } = input
        {
            self.publish.pending_viewport = Some((width, height, scale));
            self.publish.ack_pending = true;
            return;
        }
        self.flush_viewport();
        self.flush_pointer_move();
        self.publish.ack_pending = true;
        match input {
            PageInput::Viewport { .. } => {}
            PageInput::ColorScheme { dark } => {
                self.document.set_color_scheme(&mut self.runtime, dark);
            }
            PageInput::ScrollOffsets(_) => {}
            PageInput::Wheel {
                pointer,
                dx,
                dy,
                target,
                smooth,
            } => self.handle_wheel(&pointer, (dx, dy), target, smooth),
            PageInput::Focus(on) => self.document.set_window_focus(&mut self.runtime, on),
            PageInput::Visibility(drawn) => {
                self.set_tab_visibility(drawn, self.lifecycle.visibility_epoch);
            }
            PageInput::Frame { .. } => self.handle_frame(),
            PageInput::Drag(drag) => self.handle_drag(drag),
            PageInput::ClipboardContents { call, data } => {
                self.document
                    .settle_clipboard(&mut self.runtime, call, &data);
            }
            other => self.handle_person_input(other),
        }
    }

    pub(super) fn flush_viewport(&mut self) {
        if let Some((width, height, scale)) = self.publish.pending_viewport.take() {
            // 合并连续变更后，图片选择、媒体查询和脚本只看到同一组最终尺寸与密度。
            self.images.set_scale(scale);
            self.document
                .set_viewport_with_scale(&mut self.runtime, width, height, scale);
        }
    }

    pub(super) fn flush_pointer_move(&mut self) {
        if let Some(input) = self.publish.pending_pointer_move.take() {
            self.handle_person_input(input);
        }
    }

    fn handle_wheel(
        &mut self,
        pointer: &verve_dom::Pointer,
        (dx, dy): (f32, f32),
        target: Option<verve_dom::NodeId>,
        smooth: Option<Instant>,
    ) {
        if dx != 0. || dy != 0. {
            self.lifecycle.last_scroll_input = Some(Instant::now());
        }
        let node = live_node(&self.document, target);
        let allowed = match node {
            Some(node) => self
                .document
                .wheel_on(&mut self.runtime, node, pointer, (dx, dy)),
            None => self.document.wheel(&mut self.runtime, pointer, dx, dy),
        };
        if !allowed {
            return;
        }
        if pointer.modifiers.ctrl && dy != 0. {
            self.pending_events
                .push(TabEvent::ZoomDelta { zoom_in: dy < 0. });
            return;
        }
        let at = [pointer.x, pointer.y];
        let by = if pointer.modifiers.shift && dx == 0. {
            [dy, 0.]
        } else {
            [dx, dy]
        };
        match smooth {
            Some(stamp) => self.layout.wheel_smoothly(&self.document, at, by, stamp),
            None => self.layout.wheel(&mut self.runtime, &self.document, at, by),
        }
    }

    fn handle_frame(&mut self) {
        if !self.document.is_hidden() && self.lifecycle.resume_turn != super::ResumeTurn::Thawed {
            let _phase = crate::diag::enter(&self.diag, crate::diag::Phase::Frame);
            self.layout
                .glide(&mut self.runtime, &self.document, Instant::now());
            let now = verve::now(self.runtime.context());
            self.document.frame(&mut self.runtime, now);
        }
    }

    fn handle_drag(&mut self, drag: DragInput) {
        let (runtime, document) = (&mut self.runtime, &self.document);
        self.publish.drop_effect = match drag {
            DragInput::Enter { data, pointer } => {
                Some(document.drag_enter(runtime, data, &pointer))
            }
            DragInput::Over { pointer } => Some(document.drag_over(runtime, &pointer)),
            DragInput::Leave => {
                document.drag_leave(runtime);
                None
            }
            DragInput::Drop { pointer } => {
                document.drop(runtime, &pointer);
                None
            }
        };
    }

    fn handle_person_input(&mut self, input: PageInput) {
        let _phase = crate::diag::enter(&self.diag, crate::diag::Phase::Input);
        let moves_caret = matches!(
            input,
            PageInput::Key { down: true, .. }
                | PageInput::Text(_)
                | PageInput::Composition(_)
                | PageInput::Pointer { .. }
        );
        let before = moves_caret.then(|| self.document.field_mark());
        if let Some(verve_page::PersonOutcome::ContextMenu { pointer, target }) =
            dispatch_person_input(&mut self.runtime, &self.document, input)
        {
            let params = verve_page::context_menu_params(&self.document, &pointer, target);
            self.pending_events
                .push(TabEvent::ContextMenu(Box::new(params)));
        }
        if before.is_some_and(|before| before != self.document.field_mark()) {
            self.layout.follow_caret(&mut self.runtime, &self.document);
        }
    }

    pub(super) fn collect_load_events(&mut self) {
        let mut failed: Option<(String, i32, String)> = None;
        for event in self.document.take_load_events() {
            match event {
                LoadEvent::Started => self.pending_events.push(TabEvent::LoadStarted),
                LoadEvent::Committed(url) => {
                    self.partition.set(&url);
                    self.url.clone_from(&url);
                    if let Some(diag) = &self.diag {
                        diag.set_url(&url);
                    }
                    self.pending_events.push(TabEvent::Committed { url });
                }
                LoadEvent::InPageUrl(url) => {
                    self.url.clone_from(&url);
                    self.pending_events.push(TabEvent::InPageUrl { url });
                }
                LoadEvent::DomContentLoaded => {
                    self.pending_events.push(TabEvent::DomContentLoaded);
                }
                LoadEvent::Loaded => self.pending_events.push(TabEvent::LoadFinished),
                LoadEvent::Failed {
                    code,
                    description,
                    url,
                } => {
                    if !self.stopped {
                        failed = Some((url, code, description));
                    }
                }
                LoadEvent::Title(title) => {
                    self.pending_events.push(TabEvent::TitleChanged(title));
                }
                LoadEvent::Icons(_) | LoadEvent::FirstPaintable | LoadEvent::Frame(_) => {}
            }
        }
        if let Some((url, code, description)) = failed {
            #[cfg(feature = "devtools")]
            crate::diag::emit_load_failed_to(
                self.diag
                    .as_ref()
                    .and_then(|watch| watch.local())
                    .as_deref(),
                self.diag_tab_id,
                &url,
                code,
                &description,
            );
            #[cfg(not(feature = "devtools"))]
            crate::diag::emit_load_failed(self.diag_tab_id, &url, code, &description);
            self.pending_events.push(TabEvent::LoadFailed {
                url: url.clone(),
                code,
                description: description.clone(),
            });
            let html = error_page_html(&url, code, &description);
            self.document.load_html(&mut self.runtime, &url, &html);
            let _ = self.document.take_load_events();
            self.pending_events.push(TabEvent::LoadFinished);
        }
    }

    pub(super) fn serve_media(&mut self) {
        let _phase = crate::diag::enter(&self.diag, crate::diag::Phase::BrowserMedia);
        self.media.next_due = self.media.backend.tick(Instant::now());
        let (activity, _) = pump_media(
            &self.document,
            &mut self.runtime,
            &self.media.broker,
            self.media.backend.as_mut(),
        );
        if activity {
            self.document.pump_loads(&mut self.runtime);
            self.media.next_due = Some(
                self.media
                    .backend
                    .tick(Instant::now())
                    .map_or(Duration::from_millis(2), |d| {
                        d.min(Duration::from_millis(2))
                    }),
            );
        }
        let keep_alive = self.document.media_audible();
        if keep_alive != self.media.said_keep_alive {
            self.media.said_keep_alive = keep_alive;
            self.pending_events.push(TabEvent::KeepAlive(keep_alive));
        }
    }

    pub(super) fn collect_requests(&mut self) {
        let mut scrolls = Vec::new();
        // 同一批请求可能跨越不同的用户操作，逐条使用发起时的快照。
        for (req, source) in self.document.take_requests_with_sources() {
            match req {
                Request::Scroll(scroll) => scrolls.push(scroll),
                Request::Preview { url } => self.pending_events.push(TabEvent::Peek { url }),
                Request::Navigate { url, replace } => {
                    self.pending_events.push(TabEvent::NavigateRequest {
                        url,
                        replace,
                        source,
                        post: None,
                    });
                }
                Request::PostForm { url, body } => {
                    self.pending_events.push(TabEvent::NavigateRequest {
                        url,
                        replace: false,
                        source,
                        post: Some(body),
                    });
                }
                Request::Reload => self.pending_events.push(TabEvent::ReloadRequest { source }),
                Request::Open { url, .. } => {
                    self.pending_events.push(TabEvent::OpenTab {
                        url,
                        user_activated: source.user_activated,
                    });
                }
                Request::WriteClipboard {
                    text: Some(text), ..
                } => {
                    self.pending_events.push(TabEvent::WriteClipboard { text });
                }
                Request::Title(title) => {
                    self.pending_events.push(TabEvent::TitleChanged(title));
                }
                Request::Fullscreen(_) => {
                    self.publish.needs_publish = true;
                }
                _ => {}
            }
        }
        let fullscreen = self.document.is_fullscreen();
        if fullscreen != self.publish.said_fullscreen {
            self.publish.said_fullscreen = fullscreen;
            self.publish.needs_publish = true;
            self.pending_events
                .push(TabEvent::FullscreenChanged(fullscreen));
        }
        // 帧回调中的滚动也会在清理前交付。与滚轮共用安静期，不能叠加两份宽限。
        if !scrolls.is_empty()
            && self.lifecycle.load_finished_at.is_some()
            && !self.document.is_hidden()
            && !self.document.is_loading()
        {
            self.lifecycle.last_scroll_input = Some(Instant::now());
        }
        self.layout
            .reveal(&mut self.runtime, &self.document, scrolls);
    }
}

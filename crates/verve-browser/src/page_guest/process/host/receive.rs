//! 按文档代次独占一个收件箱，所有服务和解码状态随连接一起销毁。
use std::collections::HashSet;
use std::io::{self, BufRead};
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

use verve_dom::NodeId;
use verve_page::LiveVideoFrames;
use verve_page::surface::{LiveSurfaceControl, LiveSurfaceEvent, MAX_LIVE_SURFACES_PER_TAB};

use super::extensions::HostExtensionBridge;
use super::wire::FrameToHost;
use super::{
    Connection, Decoder, Incoming, Mode, Observation, PageView, ProjectedOverlay, TabEvent, ToHost,
    ToPage, invalid, network, profile, wire,
};
use crate::downloads::MAX_PAGE_FILE;
use crate::net::Partition;

const MAX_EVENT_BYTES: usize = 16 * 1024 * 1024;
const MAX_DIALOG_BYTES: usize = 64 * 1024;
const MAX_PENDING_FRAME_EVENTS: usize = 128;
const MAX_FRAME_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_FRAME_URL_BYTES: usize = 64 * 1024;

impl Connection {
    fn publish(&self, push: impl FnOnce(&mut Incoming) -> io::Result<bool>) -> io::Result<()> {
        let wake = {
            let mut incoming = self.incoming.lock().unwrap_or_else(PoisonError::into_inner);
            push(&mut incoming)?
        };
        if wake {
            (self.wake)();
        }
        Ok(())
    }
}

impl Incoming {
    // poll 在同一把锁下取走三类消息。只在整个收件箱从空变为非空时唤醒，
    // 即便两条消息之间发生了 poll，后一条也能重新触发唤醒。
    fn is_empty(&self) -> bool {
        self.events.is_empty()
            && self.frame.is_none()
            && self.observed.is_none()
            && self.dialog.is_none()
            && self.remote_frames.is_none()
            && self.frame_events.is_empty()
    }

    fn push_dialog(&mut self, ticket: u64, request: verve_dom::DialogRequest) -> io::Result<bool> {
        let default_len = match &request.kind {
            verve_dom::DialogKind::Prompt { default } => default.len(),
            _ => 0,
        };
        if ticket == 0
            || self.dialog.is_some()
            || request.origin.len() > 2048
            || request.message.len() > MAX_DIALOG_BYTES
            || default_len > MAX_DIALOG_BYTES
        {
            return Err(invalid("invalid renderer dialog"));
        }
        let wake = self.is_empty();
        self.dialog = Some((ticket, request));
        Ok(wake)
    }

    fn push_frame(
        &mut self,
        view: PageView,
        remote_frames: Option<Vec<ProjectedOverlay>>,
    ) -> io::Result<bool> {
        if self.frame.is_some() {
            return Err(invalid("renderer exceeded frame credit"));
        }
        let wake = self.is_empty();
        self.frame = Some(view);
        if let Some(frames) = remote_frames {
            self.remote_frames = Some(frames);
        }
        Ok(wake)
    }

    fn push_frame_event(&mut self, event: FrameToHost) -> io::Result<bool> {
        if self.frame_events.len() >= MAX_PENDING_FRAME_EVENTS {
            return Err(invalid("renderer exceeded pending frame event limit"));
        }
        let wake = self.is_empty();
        self.frame_events.push(event);
        Ok(wake)
    }

    fn push_observation(&mut self, mode: Mode, observation: Observation) -> io::Result<bool> {
        if !matches!(mode, Mode::Check { .. })
            || self.observed.is_some()
            || observation.token == 0
            || !observation.heading.is_finite()
        {
            return Err(invalid("unexpected renderer observation"));
        }
        let wake = self.is_empty();
        self.observed = Some(observation);
        Ok(wake)
    }

    fn push_events(&mut self, mut events: Vec<TabEvent>, bytes: usize) -> io::Result<bool> {
        if events.is_empty()
            || events.len() > wire::MAX_EVENTS - self.events.len()
            || bytes > MAX_EVENT_BYTES - self.event_bytes
        {
            return Err(invalid("invalid pending renderer event batch"));
        }
        // 窗口取走之前，积压的文件内容同样有上限。超出的只丢弃内容，不中断页面。
        events.retain_mut(|event| {
            let Some(size) = event.content().map(|content| content.len()) else {
                return true;
            };
            let fits = size <= MAX_PAGE_FILE - self.file_bytes;
            if fits {
                self.file_bytes += size;
            } else if let TabEvent::Download(download) = event {
                download.file = None;
                return true;
            }
            // 去掉内容的表单会变成另一个请求，只能整条放弃。
            fits
        });
        let wake = self.is_empty();
        if self.events.is_empty() {
            self.events = events;
        } else {
            self.events.extend(events);
        }
        self.event_bytes += bytes;
        Ok(wake)
    }
}

pub(super) struct Inbox {
    #[cfg(feature = "devtools")]
    id: u64,
    pid: u32,
    mode: Mode,
    url: String,
    partition: Partition,
    net: network::Server,
    profile: profile::Server,
    extensions: HostExtensionBridge,
    decoder: Decoder,
    frame_shm: Option<verve_page::shm::ShmHost>,
    live_videos: Arc<LiveVideoFrames>,
    direct_surfaces: bool,
    active_surfaces: HashSet<NodeId>,
    last_remote_frames: Vec<ProjectedOverlay>,
    is_subframe: bool,
    sandbox: verve_dom::SandboxFlags,
    /// 尚未与下载事件配对的文件内容。
    file: Vec<u8>,
}

impl Inbox {
    pub(super) fn renderer_ready(&mut self, id: u64, generation: u64) {
        let pid = self.pid;
        // 子进程已在 Ready 前完成共享内存映射并关闭描述符，宿主立即移除系统命名/临时链接。
        if let Some(shm) = &mut self.frame_shm {
            shm.unlink();
        }
        crate::diag::emit_lifecycle(
            id,
            &self.url,
            "renderer_ready",
            &format!("pid={pid} generation={generation}"),
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        _id: u64,
        pid: u32,
        mode: Mode,
        url: String,
        partition: Partition,
        net: network::Server,
        profile: profile::Server,
        extensions: HostExtensionBridge,
        frame_shm: Option<verve_page::shm::ShmHost>,
        live_videos: Arc<LiveVideoFrames>,
        direct_surfaces: bool,
        slot_base: u32,
        is_subframe: bool,
        sandbox: verve_dom::SandboxFlags,
    ) -> Self {
        let mut decoder = Decoder::default();
        if mode == Mode::Rune {
            decoder.use_rgba_tiles();
        }
        decoder.set_slot_base(slot_base);
        Self {
            #[cfg(feature = "devtools")]
            id: _id,
            pid,
            mode,
            url,
            partition,
            net,
            profile,
            extensions,
            decoder,
            frame_shm,
            live_videos,
            direct_surfaces,
            active_surfaces: HashSet::new(),
            last_remote_frames: Vec::new(),
            is_subframe,
            sandbox,
            file: Vec::new(),
        }
    }

    pub(super) fn read(
        &mut self,
        link: &Arc<Connection>,
        mut output: impl BufRead,
    ) -> io::Result<()> {
        while !link.stopped.load(Ordering::Acquire) {
            let message = wire::read::<ToHost>(&mut output)?;
            if link.stopped.load(Ordering::Acquire) {
                break;
            }
            match message {
                ToHost::Ready { .. } => return Err(invalid("duplicate renderer handshake")),
                ToHost::Trace(event) => super::super::trace::record(self.pid, event)?,
                ToHost::Network(request) => self.net.receive(request)?,
                ToHost::Profile(ticket, request) => {
                    let response = self.profile.receive(request)?;
                    if ticket != 0 {
                        link.send(ToPage::Profile(ticket, response));
                    }
                }
                ToHost::Dialog(ticket, request) => self.handle_dialog(link, ticket, request)?,
                ToHost::Reply(serial, reply) => link.outgoing.complete(serial, reply)?,
                ToHost::Events(events) => self.events(link, events)?,
                ToHost::File(piece) => {
                    if piece.len() > MAX_PAGE_FILE - self.file.len() {
                        return Err(invalid("renderer file too large"));
                    }
                    self.file.extend(piece);
                }
                ToHost::Observed(observation) => {
                    link.publish(|incoming| incoming.push_observation(self.mode, observation))?;
                }
                ToHost::Screenshot(png) => {
                    let tx = link
                        .capture
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .take()
                        .ok_or_else(|| invalid("unsolicited screenshot"))?;
                    let _ = tx.send(png);
                }
                ToHost::Frame(frame) => {
                    if matches!(self.mode, Mode::Check { .. }) {
                        return Err(invalid("unexpected renderer frame"));
                    }
                    let view = self
                        .decoder
                        .receive_with_shm(frame, self.frame_shm.as_ref())?;
                    let next_rf = self.decoder.remote_frames();
                    let remote_frames = if next_rf != self.last_remote_frames.as_slice() {
                        self.last_remote_frames = next_rf.to_vec();
                        Some(self.last_remote_frames.clone())
                    } else {
                        None
                    };
                    link.publish(|incoming| incoming.push_frame(view, remote_frames))?;
                }
                ToHost::Hidden => self.decoder.reset(),
                #[cfg(feature = "devtools")]
                ToHost::Console {
                    level,
                    message,
                    position,
                } => {
                    self.log(link, level, message, position);
                }
                ToHost::Extension(ticket, raw) => {
                    let tx = Arc::clone(link);
                    self.extensions
                        .receive(&self.url, ticket, raw, move |reply| {
                            tx.send(ToPage::Extension(ticket, reply));
                        })?;
                }
                ToHost::LiveSurface(event) => self.handle_live_surface(link, event)?,
                ToHost::FrameEvent(event) => self.handle_frame_event(link, event)?,
            }
        }
        Ok(())
    }

    fn handle_dialog(
        &self,
        link: &Arc<Connection>,
        ticket: u64,
        mut request: verve_dom::DialogRequest,
    ) -> io::Result<()> {
        if !self.sandbox.allows_modals() {
            link.send(ToPage::Dialog(ticket, verve_dom::DialogAnswer::Cancel));
            return Ok(());
        }
        // 宿主强制用权威已提交源覆盖对话框显示的 origin，防止不可信子进程伪造父页源。
        if self.is_subframe {
            request.origin = authoritative_origin_text(&self.url, self.sandbox);
        }
        link.publish(|incoming| incoming.push_dialog(ticket, request))
    }

    fn handle_frame_event(&mut self, link: &Arc<Connection>, event: FrameToHost) -> io::Result<()> {
        match &event {
            FrameToHost::NavigateChild(req) => {
                if req.url.len() > MAX_FRAME_URL_BYTES || req.name.len() > 4096 {
                    return Err(invalid("invalid remote frame navigation request"));
                }
            }
            FrameToHost::PostMessage {
                payload,
                target_origin,
                ..
            } => {
                if payload.len() > MAX_FRAME_MESSAGE_BYTES
                    || target_origin.as_ref().is_some_and(|o| o.len() > 4096)
                {
                    return Err(invalid("oversized remote frame postMessage"));
                }
            }
            FrameToHost::NavigateTop { url, .. } => {
                if url.len() > MAX_FRAME_URL_BYTES {
                    return Err(invalid("oversized remote frame top navigation"));
                }
                if !self.is_subframe {
                    return Ok(());
                }
            }
            FrameToHost::RemoveChild { .. } => {}
        }
        link.publish(|incoming| incoming.push_frame_event(event))
    }

    fn handle_live_surface(
        &mut self,
        link: &Arc<Connection>,
        event: LiveSurfaceEvent,
    ) -> io::Result<()> {
        match event {
            LiveSurfaceEvent::Remove { node } => {
                self.active_surfaces.remove(&node);
                self.live_videos.remove_frame(node);
                Ok(())
            }
            LiveSurfaceEvent::Present {
                node,
                seq,
                kind,
                desc,
            } => {
                if !self.direct_surfaces {
                    // CPU 窗口、无头检查和子帧使用自身瓦片，不复制共享句柄。
                    disable_surface(link, node, seq);
                    return Ok(());
                }
                desc.validate()?;
                #[cfg(windows)]
                if matches!(kind, verve_page::surface::SharedSurfaceKind::GpuCanvas)
                    && !matches!(
                        desc,
                        verve_page::surface::SharedSurfaceDescriptor::Dxgi {
                            format: verve_page::surface::SharedSurfaceFormat::Bgra8,
                            ..
                        }
                    )
                {
                    return Err(invalid("invalid DXGI canvas format"));
                }
                if !self.active_surfaces.contains(&node)
                    && self.active_surfaces.len() >= MAX_LIVE_SURFACES_PER_TAB
                {
                    return Err(invalid("renderer exceeded live surface limit"));
                }
                self.import_live_surface(link, node, seq, kind, desc);
                Ok(())
            }
        }
    }

    fn import_live_surface(
        &mut self,
        link: &Arc<Connection>,
        node: NodeId,
        seq: u64,
        kind: verve_page::surface::SharedSurfaceKind,
        desc: verve_page::surface::SharedSurfaceDescriptor,
    ) {
        #[cfg(any(target_os = "macos", all(windows, feature = "media")))]
        use verve_page::surface::SharedSurfaceDescriptor;

        let imported = match desc {
            #[cfg(all(windows, feature = "media"))]
            SharedSurfaceDescriptor::Dxgi {
                texture_handle,
                ready_handle,
                release_handle,
                ready_value,
                release_value,
                width,
                height,
                format,
                bt601,
            } => link
                .duplicate_dxgi(texture_handle, ready_handle, release_handle)
                .ok()
                .map(|handles| {
                    let (on_disable, on_drop) = surface_callbacks(link, node, seq);
                    let output = match format {
                        verve_page::surface::SharedSurfaceFormat::Nv12 => {
                            verve_page::media::VideoOutput::Nv12
                        }
                        _ => verve_page::media::VideoOutput::Bgra,
                    };
                    let frame = verve_page::media::SharedVideoFrame::from_imported_handles(
                        seq,
                        width,
                        height,
                        bt601,
                        output,
                        handles.texture,
                        handles.ready,
                        handles.release,
                        ready_value,
                        release_value,
                        Some(on_disable),
                        Some(on_drop),
                    );
                    verve_page::media::VideoSample::Texture(frame)
                }),
            #[cfg(target_os = "macos")]
            SharedSurfaceDescriptor::IoSurface {
                surface_id,
                width,
                height,
                format,
                bt601,
            } => verve_page::surface::macos::OwnedIoSurface::lookup(
                surface_id, width, height, format,
            )
            .ok()
            .map(|surface| {
                let (on_disable, on_drop) = surface_callbacks(link, node, seq);
                let frame = verve_page::media::SharedIoSurfaceFrame::new(
                    seq,
                    bt601,
                    surface,
                    Some(on_disable),
                    Some(Box::new(move || on_drop(0))),
                );
                verve_page::media::VideoSample::IoSurface(frame)
            }),
            #[allow(unreachable_patterns)]
            _ => None,
        };
        if let Some(sample) = imported {
            if trace_surfaces() {
                eprintln!("[renderer-surface] import {kind:?} node={node} seq={seq}");
            }
            self.active_surfaces.insert(node);
            self.live_videos.set_sample(node, sample);
        } else {
            self.active_surfaces.remove(&node);
            self.live_videos.remove_frame(node);
            disable_surface(link, node, seq);
        }
    }

    fn events(&mut self, link: &Connection, mut events: Vec<TabEvent>) -> io::Result<()> {
        // 保持逐事件的字节预算。分区和诊断按原顺序更新，避免持收件箱锁调用外部服务。
        let mut bytes = 0;
        for event in &events {
            bytes += postcard::experimental::serialized_size(event)
                .map_err(|_| invalid("invalid renderer event"))?;
            if bytes > MAX_EVENT_BYTES {
                return Err(invalid("renderer event batch too large"));
            }
        }
        // 每批最多一个带内容的事件，内容已在它之前送达。
        let mut file = Some(std::mem::take(&mut self.file));
        for event in &mut events {
            if let Some(content) = event.content() {
                *content = file
                    .take()
                    .ok_or_else(|| invalid("renderer file without content"))?;
            }
            self.note_event(link, event)?;
        }
        if file.is_some_and(|file| !file.is_empty()) {
            return Err(invalid("unclaimed renderer file"));
        }
        // 宿主按权威 `SandboxFlags` 与子帧身份过滤越权事件，防止被攻破的 OOPIF 绕过 DOM 沙箱。
        let sandbox = self.sandbox;
        let is_subframe = self.is_subframe;
        events.retain(|event| match event {
            TabEvent::OpenTab { .. } | TabEvent::Peek { .. } if !sandbox.allows_popups() => false,
            TabEvent::Download(_) if !sandbox.allows_downloads() => false,
            TabEvent::TitleChanged(_) | TabEvent::FullscreenChanged(_) if is_subframe => false,
            _ => true,
        });
        if events.is_empty() {
            return Ok(());
        }
        link.publish(|incoming| incoming.push_events(events, bytes))
    }

    fn note_event(&mut self, link: &Connection, event: &TabEvent) -> io::Result<()> {
        if let TabEvent::Committed { url: next } = event {
            // 渲染子进程不可信：Committed 地址必须落在宿主网络层观测到的 MainFrame 导航/重定向集合内。
            if !self.net.is_observed_navigation(next) {
                return Err(invalid("renderer reported unobserved commit url"));
            }
            let redirected = !same_nav_address(&self.url, next);
            self.partition.set(next);
            self.url.clone_from(next);
            self.net.set_committed_url(next);
            self.profile.set_committed_url(next);
            link.set_committed_url(next);
            if redirected {
                self.extensions.replace_allowed_for_url(next);
            }
        } else if let TabEvent::InPageUrl { url: next } = event {
            // 同文档 history.pushState / hash 跳转必须严格与当前已提交文档同源。
            if !same_document_origin(&self.url, next) {
                return Err(invalid("renderer reported cross-origin in-page url"));
            }
            self.url.clone_from(next);
            self.net.set_committed_url(next);
            self.profile.set_committed_url(next);
            link.set_committed_url(next);
        }
        #[cfg(feature = "devtools")]
        if let TabEvent::LoadFailed {
            url,
            code,
            description,
        } = event
        {
            crate::diag::emit_load_failed_to(
                link.console().as_deref(),
                self.id,
                url,
                *code,
                description,
            );
        }
        Ok(())
    }

    #[cfg(feature = "devtools")]
    fn log(
        &self,
        link: &Connection,
        level: u8,
        message: String,
        position: Option<(String, u32, u32)>,
    ) {
        use verve::Level;
        let level = match level {
            1 => Level::Info,
            2 => Level::Warn,
            3 => Level::Error,
            4 => Level::Debug,
            _ => Level::Log,
        };
        let pos = position.map(|(file, line, column)| verve::SourcePos { file, line, column });
        crate::diag::emit_console_to(
            link.console().as_deref(),
            self.id,
            &self.url,
            level,
            &message,
            pos.as_ref(),
        );
    }
}

fn disable_surface(link: &Connection, node: NodeId, seq: u64) {
    link.send(ToPage::LiveSurface(LiveSurfaceControl::Release {
        node,
        seq,
        release_value: 0,
    }));
    link.send(ToPage::LiveSurface(LiveSurfaceControl::Disable { node }));
}

fn trace_surfaces() -> bool {
    static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TRACE.get_or_init(|| std::env::var_os("VERVE_VIDEO_TRACE").is_some())
}

#[cfg(any(target_os = "macos", all(windows, feature = "media")))]
#[allow(clippy::type_complexity)]
fn surface_callbacks(
    link: &Arc<Connection>,
    node: NodeId,
    seq: u64,
) -> (
    Arc<dyn Fn() + Send + Sync>,
    Box<dyn FnOnce(u64) + Send + Sync>,
) {
    let disable_tx = Arc::clone(link);
    let drop_tx = Arc::clone(link);
    let on_disable: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        if trace_surfaces() {
            eprintln!("[renderer-surface] disable node={node} seq={seq}");
        }
        disable_tx.send(ToPage::LiveSurface(LiveSurfaceControl::Disable { node }));
    });
    let on_drop = Box::new(move |release_value| {
        if trace_surfaces() {
            eprintln!("[renderer-surface] release node={node} seq={seq} value={release_value}");
        }
        drop_tx.send(ToPage::LiveSurface(LiveSurfaceControl::Release {
            node,
            seq,
            release_value,
        }));
    });
    (on_disable, on_drop)
}

fn authoritative_origin_text(url: &str, sandbox: verve_dom::SandboxFlags) -> String {
    if !sandbox.allows_same_origin() {
        return "null".to_owned();
    }
    url::Url::parse(url)
        .ok()
        .map(|u| verve::origin::OriginValue::from_url(&u).serialize())
        .unwrap_or_else(|| "null".to_owned())
}

fn same_nav_address(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    match (url::Url::parse(a), url::Url::parse(b)) {
        (Ok(mut ua), Ok(mut ub)) => {
            ua.set_fragment(None);
            ub.set_fragment(None);
            ua == ub
        }
        _ => false,
    }
}

fn same_document_origin(current: &str, next: &str) -> bool {
    if current == next {
        return true;
    }
    let (Ok(cur), Ok(nxt)) = (url::Url::parse(current), url::Url::parse(next)) else {
        return false;
    };
    if cur.origin().is_tuple() {
        cur.origin() == nxt.origin()
    } else {
        // Non-tuple schemes (e.g. `data:`, `about:blank`) only allow same-document fragment shifts.
        let mut cur_base = cur;
        let mut nxt_base = nxt;
        cur_base.set_fragment(None);
        nxt_base.set_fragment(None);
        cur_base == nxt_base
    }
}

#[cfg(test)]
mod tests {
    use super::super::RendererProcess;
    use super::*;
    use std::sync::{Arc, atomic::AtomicUsize};

    #[test]
    fn frame_and_events_share_a_wake_until_poll_in_either_order() {
        let wakes = Arc::new(AtomicUsize::new(0));
        let count = wakes.clone();
        let mut process = RendererProcess::test_process(Arc::new(move || {
            count.fetch_add(1, Ordering::Relaxed);
        }));
        let link = process.link.clone();
        let event = || link.publish(|state| state.push_events(vec![TabEvent::LoadStarted], 1));
        let frame = || {
            link.publish(|state| {
                state.push_frame(
                    PageView {
                        applied: 1,
                        update: None,
                        wants_frame: false,
                        gliding: Vec::new(),
                        ime_rect: None,
                        drop_effect: None,
                        display_list: None,
                        images: Arc::default(),
                        videos: Arc::default(),
                        open_select: None,
                    },
                    None,
                )
            })
        };
        for round in 1..=2 {
            if round == 1 {
                event().unwrap();
                frame().unwrap();
            } else {
                frame().unwrap();
                event().unwrap();
            }
            assert!(frame().is_err());
            assert_eq!(wakes.load(Ordering::Relaxed), round);
            let polled = process.poll().unwrap();
            assert!(polled.frame.is_some());
            assert!(matches!(polled.events.as_slice(), [TabEvent::LoadStarted]));
        }
        event().unwrap();
        assert!(process.poll().unwrap().frame.is_none());
        frame().unwrap();
        assert_eq!(wakes.load(Ordering::Relaxed), 4);
        assert!(process.poll().unwrap().frame.is_some());
    }

    #[test]
    fn observations_share_the_event_wake_without_releasing_credit() {
        let mode = Mode::Check { capture_tab: None };
        let observation = Observation {
            token: 1,
            applied: 1,
            wants_frame: false,
            revision: 1,
            items: 0,
            text: false,
            heading: 0.,
        };
        let mut state = Incoming::default();
        assert!(state.push_observation(mode, observation).unwrap());
        assert!(!state.push_events(vec![TabEvent::LoadStarted], 1).unwrap());
        assert!(state.push_observation(mode, observation).is_err());
        let mut state = Incoming::default();
        assert!(state.push_events(vec![TabEvent::LoadStarted], 1).unwrap());
        assert!(!state.push_observation(mode, observation).unwrap());
    }

    #[test]
    fn event_batches_wake_once_until_poll_and_reuse_the_first_buffer() {
        let mut state = Incoming::default();
        let events = vec![TabEvent::LoadStarted, TabEvent::LoadFinished];
        let allocation = events.as_ptr();
        assert!(state.push_events(events, 2).unwrap());
        assert_eq!(state.events.as_ptr(), allocation);
        assert!(
            !state
                .push_events(vec![TabEvent::KeepAlive(true)], 2)
                .unwrap()
        );
        assert_eq!(state.event_bytes, 4);
        assert!(matches!(
            state.events.as_slice(),
            [
                TabEvent::LoadStarted,
                TabEvent::LoadFinished,
                TabEvent::KeepAlive(true)
            ]
        ));
        state.events = Vec::new();
        state.event_bytes = 0;
        assert!(
            state
                .push_events(
                    vec![TabEvent::FreezeChanged {
                        epoch: 1,
                        frozen: true
                    }],
                    3
                )
                .unwrap()
        );
    }

    #[test]
    fn event_batches_reject_overflow_without_publishing_a_prefix() {
        let mut state = Incoming::default();
        assert!(state.push_events(vec![], 0).is_err());
        assert!(
            state
                .push_events(vec![TabEvent::LoadStarted], MAX_EVENT_BYTES - 1)
                .unwrap()
        );
        assert!(
            state
                .push_events(vec![TabEvent::LoadStarted; wire::MAX_EVENTS], 1)
                .is_err()
        );
        assert!(
            state
                .push_events(vec![TabEvent::LoadFinished; 2], 2)
                .is_err()
        );
        assert_eq!(state.events.len(), 1);
        assert_eq!(state.event_bytes, MAX_EVENT_BYTES - 1);
        assert!(!state.push_events(vec![TabEvent::LoadFinished], 1).unwrap());
    }

    #[test]
    fn same_document_origin_blocks_cross_origin_in_page_urls() {
        assert!(same_document_origin(
            "https://example.test/a",
            "https://example.test/b?x=1#frag"
        ));
        assert!(!same_document_origin(
            "https://example.test/a",
            "https://evil.test/a"
        ));
        assert!(!same_document_origin(
            "https://example.test/a",
            "http://example.test/a"
        ));
        assert!(!same_document_origin(
            "https://example.test/a",
            "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/popup.html"
        ));
        assert!(same_document_origin("about:blank", "about:blank#top"));
        assert!(!same_document_origin(
            "data:text/html,hi",
            "data:text/html,evil"
        ));
    }
}

//! 按文档代次独占一个收件箱，所有服务和解码状态随连接一起销毁。
use std::io::{self, BufRead};
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

use super::extensions::HostExtensionBridge;
use super::{
    Connection, Decoder, Incoming, Mode, Observation, PageView, TabEvent, ToHost, ToPage, invalid,
    network, profile, wire,
};
use crate::downloads::MAX_PAGE_FILE;
use crate::net::Partition;

const MAX_EVENT_BYTES: usize = 16 * 1024 * 1024;
const MAX_DIALOG_BYTES: usize = 64 * 1024;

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

    fn push_frame(&mut self, view: PageView) -> io::Result<bool> {
        if self.frame.is_some() {
            return Err(invalid("renderer exceeded frame credit"));
        }
        let wake = self.is_empty();
        self.frame = Some(view);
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
    /// 尚未与下载事件配对的文件内容。
    file: Vec<u8>,
}

impl Inbox {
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
    ) -> Self {
        let mut decoder = Decoder::default();
        if mode == Mode::Rune {
            decoder.use_rgba_tiles();
        }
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
                ToHost::Dialog(ticket, request) => {
                    link.publish(|incoming| incoming.push_dialog(ticket, request))?;
                }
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
                    let view = self.decoder.receive(frame)?;
                    link.publish(|incoming| incoming.push_frame(view))?;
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
            }
        }
        Ok(())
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
    use std::sync::{Arc, Mutex, atomic::AtomicUsize};

    #[test]
    fn frame_and_events_share_a_wake_until_poll_in_either_order() {
        let wakes = Arc::new(AtomicUsize::new(0));
        let count = wakes.clone();
        let link = Arc::new(Connection {
            stopped: Default::default(),
            child: Default::default(),
            outgoing: Default::default(),
            incoming: Mutex::new(Incoming {
                visible: true,
                ..Default::default()
            }),
            capture: Default::default(),
            allowed_extensions: Arc::default(),
            committed_url: Default::default(),
            wake: Arc::new(move || {
                count.fetch_add(1, Ordering::Relaxed);
            }),
            #[cfg(feature = "devtools")]
            console: Default::default(),
        });
        let mut process = RendererProcess {
            link: link.clone(),
            observation: None,
        };
        let event = || link.publish(|state| state.push_events(vec![TabEvent::LoadStarted], 1));
        let frame = || {
            link.publish(|state| {
                state.push_frame(PageView {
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
                })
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

//! 浏览器进程只持有本次文档的会话、最新可见帧和私有管道。
//! 收包线程同时负责等待与回收子进程，无轮询、无 UI 线程 wait。
mod extensions;
mod feedback;
mod queue;
mod receive;
#[cfg(windows)]
mod writer;

use std::collections::HashSet;
use std::io::{self, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use verve_extensions::{ExtensionId, HostToRenderer, encode_bounded_ipc};
use verve_page::{LiveVideoFrames, PageView, shm, surface::LiveSurfaceControl};

use super::super::job::{Complete, Job, Reply};
use super::super::{PageConfig, TabEvent, tab_session::Load};
use super::frame::ProjectedOverlay;
use super::wire::{self, BoundedExtBytes, FrameToHost, HostToFrame, Start, ToHost, ToPage};
use super::{Mode, Observation, Settings, frame::Decoder, invalid};
use crate::extensions::{TabExtensionDispatch, TabPushSink};
use crate::net::renderer::security::FrameSecurityContext;
use crate::{cookies::renderer as profile, net::renderer as network};
use feedback::Source;

type CaptureSender = mpsc::SyncSender<Vec<u8>>;

fn supports_direct_surfaces(mode: Mode, subframe: bool, has_receiver: bool) -> bool {
    if subframe || !has_receiver || !matches!(mode, Mode::Desktop | Mode::Rune) {
        return false;
    }
    #[cfg(all(windows, feature = "media"))]
    return super::super::WINDOW_VIDEO.get().is_some();
    #[cfg(not(all(windows, feature = "media")))]
    cfg!(target_os = "macos")
}

/// Host-authoritative configuration for spawning an out-of-process cross-origin `<iframe>` (OOPIF).
pub(in crate::page_guest) struct SubframeConfig {
    pub context: verve_dom::RemoteFrameContext,
    pub security: FrameSecurityContext,
    pub slot_base: u32,
    pub on_cross_origin_redirect: Option<Arc<dyn Fn(url::Url) + Send + Sync>>,
}

#[derive(Default)]
struct Incoming {
    frame: Option<PageView>,
    observed: Option<Observation>,
    dialog: Option<(u64, verve_dom::DialogRequest)>,
    remote_frames: Option<Vec<ProjectedOverlay>>,
    frame_events: Vec<FrameToHost>,
    visible: bool,
    visible_since: u64,
    events: Vec<TabEvent>,
    event_bytes: usize,
    file_bytes: usize,
}

struct FrameServices {
    partition: crate::net::Partition,
    net: network::Server,
    profile: profile::Server,
    ext_bridge: extensions::HostExtensionBridge,
    initial_extensions: BoundedExtBytes,
    remote_frame_ctx: Option<verve_dom::RemoteFrameContext>,
    slot_base: u32,
    sandbox: verve_dom::SandboxFlags,
}

struct Pipes {
    pid: u32,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

struct Connection {
    stopped: AtomicBool,
    feedback: feedback::Feedback,
    child: Mutex<Option<Child>>,
    outgoing: queue::Queue,
    incoming: Mutex<Incoming>,
    capture: Mutex<Option<CaptureSender>>,
    allowed_extensions: Arc<Mutex<HashSet<ExtensionId>>>,
    committed_url: Mutex<String>,
    wake: verve::Waker,
    #[cfg(feature = "devtools")]
    console: Mutex<std::sync::Weak<crate::diag::LocalConsole>>,
}

pub(in crate::page_guest) struct Polled {
    pub frame: Option<PageView>,
    pub events: Vec<TabEvent>,
    pub dialog: Option<(u64, verve_dom::DialogRequest)>,
    pub remote_frames: Option<Vec<ProjectedOverlay>>,
    pub frame_events: Vec<FrameToHost>,
}

pub(in crate::page_guest) struct RendererProcess {
    link: Arc<Connection>,
    observation: Option<Observation>,
}

impl RendererProcess {
    pub(in crate::page_guest) fn start(
        settings: &'static Settings,
        generation: u64,
        load: Load,
        config: PageConfig,
        wake: verve::Waker,
        #[cfg(feature = "devtools")] console: std::sync::Weak<crate::diag::LocalConsole>,
    ) -> Self {
        Self::start_with_subframe(
            settings,
            generation,
            load,
            config,
            wake,
            None,
            #[cfg(feature = "devtools")]
            console,
        )
    }

    pub(in crate::page_guest) fn start_with_subframe(
        settings: &'static Settings,
        generation: u64,
        load: Load,
        config: PageConfig,
        wake: verve::Waker,
        subframe: Option<SubframeConfig>,
        #[cfg(feature = "devtools")] console: std::sync::Weak<crate::diag::LocalConsole>,
    ) -> Self {
        let process = Self::unstarted(
            load.url.clone(),
            config.visible,
            wake,
            #[cfg(feature = "devtools")]
            console,
        );
        let link = &process.link;
        let reader = Arc::clone(link);
        let id = load.tab_id;
        let result = thread::Builder::new()
            .name(format!("tab-{id}-reader"))
            .stack_size(2 * 1024 * 1024)
            .spawn(move || {
                let guard = Reap(reader);
                if let Err((source, error)) =
                    guard.0.run(settings, generation, load, config, subframe)
                    && !guard.0.stopped.load(Ordering::Acquire)
                {
                    #[cfg(windows)]
                    guard.0.observe_disconnect(&error);
                    guard.0.stop_with_failure(Some((source, &error)));
                    eprintln!("verve renderer {id}/{generation} disconnected: {error}");
                }
            });
        if let Err(error) = result {
            link.stop_with_failure(Some((Source::ReaderStart, &error)));
            eprintln!("could not start renderer reader: {error}");
        }
        process
    }

    fn unstarted(
        url: String,
        visible: bool,
        wake: verve::Waker,
        #[cfg(feature = "devtools")] console: std::sync::Weak<crate::diag::LocalConsole>,
    ) -> Self {
        let link = Arc::new(Connection {
            stopped: AtomicBool::new(false),
            feedback: feedback::Feedback::default(),
            child: Mutex::default(),
            outgoing: queue::Queue::default(),
            incoming: Mutex::new(Incoming {
                visible,
                ..Default::default()
            }),
            capture: Mutex::default(),
            allowed_extensions: Arc::default(),
            committed_url: Mutex::new(url),
            wake,
            #[cfg(feature = "devtools")]
            console: Mutex::new(console),
        });
        Self {
            link,
            observation: None,
        }
    }

    #[cfg(test)]
    pub(in crate::page_guest) fn test_process(wake: verve::Waker) -> Self {
        Self::unstarted(
            String::new(),
            true,
            wake,
            #[cfg(feature = "devtools")]
            Default::default(),
        )
    }

    #[cfg(test)]
    pub(in crate::page_guest) fn take_test_job(&self) -> Option<Job> {
        let ToPage::Job { job, .. } = self.link.outgoing.try_next()? else {
            panic!("expected job")
        };
        Some(job)
    }

    pub(in crate::page_guest) fn submit(&self, job: Job, callback: Option<Complete>) -> u64 {
        let visibility = match &job {
            Job::Visibility { visible, .. }
            | Job::Input(verve_page::PageInput::Visibility(visible)) => Some(*visible),
            _ => None,
        };
        match self.link.outgoing.job(job, callback) {
            Ok(serial) => {
                if let Some(visible) = visibility {
                    let mut incoming = self
                        .link
                        .incoming
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if incoming.visible != visible {
                        incoming.visible = visible;
                        incoming.visible_since = serial;
                    }
                }
                serial
            }
            Err(error) => {
                self.link.fail(Source::QueueJob, error);
                0
            }
        }
    }

    pub(in crate::page_guest) fn poll(&mut self) -> Option<Polled> {
        if self.link.stopped.load(Ordering::Acquire) {
            return None;
        }
        let mut state = self
            .link
            .incoming
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let received = state.frame.take();
        self.observation = state.observed.take();
        let dialog = state.dialog.take();
        let remote_frames = state.remote_frames.take();
        let frame_events = std::mem::take(&mut state.frame_events);
        let consumed = received.is_some() || self.observation.is_some();
        // 切回前可能还在管道中的旧帧也要还额度，但不能再挂到这次显示上。
        let frame = received.filter(|view| state.visible && view.applied >= state.visible_since);
        let events = std::mem::take(&mut state.events);
        state.event_bytes = 0;
        state.file_bytes = 0;
        drop(state);
        if consumed {
            self.link.send(ToPage::FrameConsumed);
        }
        (!self.link.stopped.load(Ordering::Acquire)).then_some(Polled {
            frame,
            events,
            dialog,
            remote_frames,
            frame_events,
        })
    }

    pub(in crate::page_guest) fn send_frame_command(&self, cmd: HostToFrame) {
        self.link.send(ToPage::Frame(cmd));
    }

    pub(in crate::page_guest) fn answer_dialog(
        &self,
        ticket: u64,
        answer: verve_dom::DialogAnswer,
    ) {
        self.link.send(ToPage::Dialog(ticket, answer));
    }

    pub(in crate::page_guest) fn pid(&self) -> Option<u32> {
        self.link
            .child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(Child::id)
    }

    pub(in crate::page_guest) fn observation(&self) -> Option<Observation> {
        self.observation
    }

    pub(in crate::page_guest) fn capture(
        &self,
        frame: Observation,
        size: (u32, u32),
        timeout: Duration,
    ) -> io::Result<Vec<u8>> {
        let (tx, rx) = mpsc::sync_channel(1);
        {
            let mut pending = self
                .link
                .capture
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if pending.is_some() || self.link.stopped.load(Ordering::Acquire) {
                return Err(invalid("renderer cannot capture"));
            }
            *pending = Some(tx);
        }
        self.link.send(ToPage::Capture(frame.token));
        let bytes = rx.recv_timeout(timeout).map_err(io::Error::other)?;
        if !bytes.starts_with(b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR")
            || bytes.get(16..20) != Some(&size.0.to_be_bytes()[..])
            || bytes.get(20..24) != Some(&size.1.to_be_bytes()[..])
        {
            return Err(invalid("unexpected renderer screenshot"));
        }
        Ok(bytes)
    }

    pub(in crate::page_guest) fn attach_diag(&self) {
        self.link.send(ToPage::Diagnostics);
    }

    /// Authorizes `id` on this `(tab_id, generation)` renderer process so content scripts or
    /// dynamic injections for `id` may issue `ToHost::Extension` RPCs.
    pub(in crate::page_guest) fn allow_extension(&self, id: &ExtensionId) {
        self.link
            .allowed_extensions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.clone());
    }

    /// Replaces the entire `allowed_extensions` whitelist for this renderer (used after a
    /// server-side redirect commits a new URL so pre-redirect extensions are revoked).
    pub(in crate::page_guest) fn replace_allowed_extensions(
        &self,
        ids: impl IntoIterator<Item = ExtensionId>,
    ) {
        let next: HashSet<ExtensionId> = ids.into_iter().collect();
        *self
            .link
            .allowed_extensions
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = next;
    }

    /// Returns the host-verified committed URL for this renderer process.
    pub(in crate::page_guest) fn verified_url(&self) -> String {
        self.link
            .committed_url
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Builds a thread-safe [`TabExtensionDispatch`] forwarding `HostToRenderer` commands directly
    /// to this renderer subprocess without holding any `HostState` or `TabSession` locks.
    pub(in crate::page_guest) fn extension_dispatcher(&self) -> TabExtensionDispatch {
        let link = Arc::clone(&self.link);
        Arc::new(move |command| {
            if link.stopped.load(Ordering::Acquire) {
                return Err("Tab renderer process has exited.".to_owned());
            }
            link.authorize_command(&command);
            let payload = serde_json::to_string(&command).map_err(|e| e.to_string())?;
            let (tx, rx) = mpsc::sync_channel(1);
            link.outgoing
                .job(
                    Job::Extension(payload),
                    Some(Box::new(move |reply| {
                        let parsed = match reply {
                            Reply::Extension(text) => serde_json::from_str(&text)
                                .map_err(|e| format!("Invalid extension reply: {e}")),
                            _ => Err("Unexpected reply for extension job.".to_owned()),
                        };
                        let _ = tx.send(parsed);
                    })),
                )
                .map_err(|e| format!("Failed to enqueue extension command: {e}"))?;
            rx.recv_timeout(Duration::from_secs(5))
                .map_err(|_| "Extension tab command timed out.".to_owned())?
        })
    }

    /// Builds a non-blocking [`TabPushSink`] pushing `Port` and `StorageChanged` frames directly
    /// over `ToPage::Extension(0, ...)`.
    pub(in crate::page_guest) fn extension_push_sink(&self) -> TabPushSink {
        let link = Arc::clone(&self.link);
        Arc::new(move |command| {
            if link.stopped.load(Ordering::Acquire) {
                return;
            }
            link.authorize_command(&command);
            if let Ok(bytes) = encode_bounded_ipc(&command) {
                link.send(ToPage::Extension(0, BoundedExtBytes(bytes)));
            }
        })
    }

    #[cfg(feature = "devtools")]
    pub(in crate::page_guest) fn route_console(
        &self,
        console: std::sync::Weak<crate::diag::LocalConsole>,
    ) {
        *self
            .link
            .console
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = console;
        self.attach_diag();
    }
}

impl Drop for RendererProcess {
    fn drop(&mut self) {
        self.link.stop();
    }
}

struct Reap(Arc<Connection>);

impl Drop for Reap {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0
                .stop_with_failure(Some((Source::ReaderPanic, &io::ErrorKind::Other.into())));
        } else {
            self.0.stop();
        }
        let child = self
            .0
            .child
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(mut child) = child {
            // stop 在同一把锁下完成终止请求。只有回收线程同步等待。
            let _ = child.wait();
        }
    }
}

impl Connection {
    fn stop(&self) {
        self.stop_with_failure(None);
    }

    fn stop_with_failure(&self, failure: Option<(Source, &io::Error)>) {
        {
            // 标记与终止放在同一临界区，避免回收线程抢先取走句柄或重复终止。
            let mut child = self.child.lock().unwrap_or_else(PoisonError::into_inner);
            if self.stopped.load(Ordering::Acquire) {
                return;
            }
            if let Some((source, error)) = failure {
                self.remember_failure(source, error, child.as_mut());
            }
            self.stopped.store(true, Ordering::Release);
            if let Some(child) = child.as_mut() {
                // 操作持有的 Child，绝不凭可重用的裸 PID 结束进程。
                let _ = child.kill();
            }
        }
        self.outgoing.close();
        self.capture
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        (self.wake)();
    }

    fn fail(&self, source: Source, error: io::Error) {
        if !self.stopped.load(Ordering::Acquire) {
            self.stop_with_failure(Some((source, &error)));
            eprintln!("verve renderer IPC: {error}");
        }
    }

    fn send(&self, message: ToPage) {
        if let Err(error) = self.outgoing.send(message) {
            self.fail(Source::QueueControl, error);
        }
    }

    fn set_committed_url(&self, url: &str) {
        let mut slot = self
            .committed_url
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        slot.clear();
        slot.push_str(url);
    }

    fn authorize_command(&self, command: &HostToRenderer) {
        let mut allowed = self
            .allowed_extensions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match command {
            HostToRenderer::SetContentScripts { bundles, .. } => {
                allowed.clear();
                for b in bundles {
                    allowed.insert(b.extension_id.clone());
                }
            }
            HostToRenderer::ExecuteScript(inj) => {
                allowed.insert(inj.extension_id.clone());
            }
            _ => {}
        }
    }

    fn launch(
        &self,
        settings: &'static Settings,
        id: u64,
        generation: u64,
    ) -> io::Result<Option<Pipes>> {
        if self.stopped.load(Ordering::Acquire) {
            return Ok(None);
        }
        let mut child = match super::spare::take(settings) {
            Some(spare) => spare,
            None => verve_page::memory::spawn_renderer(
                settings
                    .renderer_command()
                    .arg(format!("--tab-id={id}"))
                    .arg(format!("--generation={generation}")),
            )?,
        };
        let pid = child.id();
        let input = child.stdin.take().expect("piped stdin");
        let output = BufReader::new(child.stdout.take().expect("piped stdout"));
        {
            let mut slot = self.child.lock().unwrap_or_else(PoisonError::into_inner);
            // 标签可能在 CreateProcess 返回前已被关闭。
            if self.stopped.load(Ordering::Acquire) {
                let _ = child.kill();
                drop(slot);
                let _ = child.wait();
                return Ok(None);
            }
            let _ = self.feedback.pid.set(pid);
            *slot = Some(child);
        }
        Ok(Some(Pipes { pid, input, output }))
    }

    fn create_frame_shm(&self, mode: Mode) -> Option<(shm::ShmHost, shm::ShmDescriptor)> {
        if matches!(mode, Mode::Check { .. }) {
            return None;
        }
        let child = self.child.lock().unwrap_or_else(PoisonError::into_inner);
        shm::create_renderer_frame_shm(child.as_ref()?)
    }

    #[cfg(all(windows, feature = "media"))]
    fn duplicate_dxgi(
        &self,
        texture: usize,
        ready: usize,
        release: usize,
    ) -> io::Result<verve_page::surface::windows::ImportedDxgiHandles> {
        let child = self.child.lock().unwrap_or_else(PoisonError::into_inner);
        let child = child
            .as_ref()
            .ok_or_else(|| invalid("renderer process exited before handle import"))?;
        verve_page::surface::windows::duplicate_dxgi_from_child(child, texture, ready, release)
    }

    fn configure_live_videos(self: &Arc<Self>, config: &PageConfig) -> Arc<LiveVideoFrames> {
        let live_videos = Arc::new(LiveVideoFrames::new());
        let live_waker = config
            .frame_waker
            .clone()
            .unwrap_or_else(|| Arc::clone(&self.wake));
        live_videos.set_waker(Some(live_waker));
        let size_tx = Arc::clone(self);
        live_videos.set_display_size_observer(Some(Arc::new(move |node, width, height| {
            size_tx.send(ToPage::LiveSurface(LiveSurfaceControl::DisplaySize {
                node,
                width,
                height,
            }));
        })));
        if let Some(slot) = &config.live_videos {
            *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&live_videos));
        }
        live_videos
    }

    fn frame_services(
        self: &Arc<Self>,
        load: &Load,
        cookies: crate::cookies::BrowserCookies,
        subframe: Option<SubframeConfig>,
    ) -> FrameServices {
        let id = load.tab_id;
        let url = &load.url;
        let partition = cookies.partition();
        let is_subframe = subframe.is_some();
        let (remote_frame_ctx, slot_base, net_security, on_swap) = match subframe {
            Some(sf) => {
                if let Some(top_site) = &sf.security.top_level_site {
                    partition.set(top_site);
                } else {
                    partition.set(url);
                }
                (
                    Some(sf.context),
                    sf.slot_base,
                    sf.security,
                    sf.on_cross_origin_redirect,
                )
            }
            None => {
                partition.set(url);
                (None, 0, FrameSecurityContext::top_level(url), None)
            }
        };
        let sandbox = remote_frame_ctx
            .as_ref()
            .map_or(verve_dom::SandboxFlags::NONE, |ctx| ctx.sandbox);
        let third_party = net_security.is_third_party(url);
        let frame_id = remote_frame_ctx.as_ref().map_or(0, |c| c.frame_id);
        let (ext_bridge, initial_extensions) =
            extensions::HostExtensionBridge::prepare_start_for_frame(
                id,
                frame_id,
                url,
                sandbox,
                cookies.extensions().clone(),
                Arc::clone(&self.allowed_extensions),
            );
        let tx = Arc::clone(self);
        let mut net = network::Server::new_with_security(
            id,
            url.clone(),
            net_security,
            on_swap,
            partition.clone(),
            cookies.clone(),
            Arc::new(move |reply| tx.send(ToPage::Network(reply))),
        );
        if !is_subframe && let Some(source) = load.form_source() {
            net.set_form_source(source);
        }
        let tx = Arc::clone(self);
        let profile = profile::Server::new_with_security(
            cookies,
            load.window_id,
            url,
            sandbox,
            third_party,
            Arc::new(move |rules| tx.send(ToPage::Profile(0, rules))),
        );
        FrameServices {
            partition,
            net,
            profile,
            ext_bridge,
            initial_extensions,
            remote_frame_ctx,
            slot_base,
            sandbox,
        }
    }

    fn prepare_renderer(
        self: &Arc<Self>,
        settings: &Settings,
        pid: u32,
        generation: u64,
        load: Load,
        config: PageConfig,
        subframe: Option<SubframeConfig>,
    ) -> (Start, receive::Inbox) {
        let id = load.tab_id;
        let (frame_shm, frame_shm_desc) = self.create_frame_shm(settings.mode).unzip();
        let live_videos = self.configure_live_videos(&config);
        let url = load.url.clone();
        let zoom = load.zoom;
        let is_subframe = subframe.is_some();
        let FrameServices {
            partition,
            net,
            mut profile,
            ext_bridge,
            initial_extensions,
            remote_frame_ctx,
            slot_base,
            sandbox,
        } = self.frame_services(&load, config.cookies, subframe);
        let direct_surfaces = supports_direct_surfaces(
            settings.mode,
            is_subframe,
            config.live_videos.is_some() && config.frame_waker.is_some(),
        );
        let start = Start {
            load,
            generation,
            viewport: config.viewport,
            scale: config.scale,
            zoom,
            dark: config.dark,
            visible: config.visible,
            remote_fonts: config.remote_fonts,
            languages: verve::default_languages(),
            network: net.available(),
            // 与同一窗口中的本地标签使用相同的代理探测与有效期。直连时
            // 不让每个子进程再次初始化 WinHTTP，不通过管道发送代理凭据。
            lookup_proxy: net.has_proxy(),
            rules: profile.subscribe(),
            diagnostics: crate::diag::enabled(),
            mode: settings.mode,
            timings: verve::timing::enabled(),
            trace: verve_layout::trace::enabled(),
            initial_extensions,
            frame_shm: frame_shm_desc,
            direct_surfaces,
            remote_frame: remote_frame_ctx,
        };
        let inbox = receive::Inbox::new(
            id,
            pid,
            settings.mode,
            url,
            partition,
            net,
            profile,
            ext_bridge,
            frame_shm,
            live_videos,
            direct_surfaces,
            slot_base,
            is_subframe,
            sandbox,
        );
        (start, inbox)
    }

    fn run(
        self: &Arc<Self>,
        settings: &'static Settings,
        generation: u64,
        load: Load,
        config: PageConfig,
        subframe: Option<SubframeConfig>,
    ) -> Result<(), (Source, io::Error)> {
        let id = load.tab_id;
        let Some(Pipes {
            pid,
            mut input,
            mut output,
        }) = self
            .launch(settings, id, generation)
            .map_err(|e| (Source::Launch, e))?
        else {
            return Ok(());
        };
        let (start, mut inbox) =
            self.prepare_renderer(settings, pid, generation, load, config, subframe);
        wire::write(&mut input, &ToPage::Start(Box::new(start)))
            .map_err(|e| (Source::HandshakeWrite, e))?;
        match wire::read::<ToHost>(&mut output).map_err(|e| (Source::HandshakeRead, e))? {
            ToHost::Ready {
                id: tab,
                generation: gen_id,
                pid: process,
            } if (tab, gen_id, process) == (id, generation, pid) => {}
            _ => return Err((Source::HandshakeRead, invalid("invalid renderer handshake"))),
        }
        let _ = self.feedback.ready.set(());
        inbox.renderer_ready(id, generation);
        let tx = Arc::clone(self);
        #[cfg(windows)]
        writer::start(tx, input).map_err(|e| (Source::WriterStart, e))?;
        #[cfg(not(windows))]
        thread::Builder::new()
            .name(format!("tab-{id}-writer"))
            .stack_size(2 * 1024 * 1024)
            .spawn(move || tx.write_packets(input))
            .map_err(|e| (Source::WriterStart, e))?;
        inbox.read(self, output).map_err(|e| (Source::Receive, e))
    }

    fn write_packets(self: Arc<Self>, mut input: ChildStdin) {
        while let Some(bytes) = self.outgoing.next() {
            if let Err(error) = input.write_all(&bytes) {
                #[cfg(windows)]
                self.observe_disconnect(&error);
                self.fail(Source::Write, error);
                break;
            }
        }
    }

    #[cfg(feature = "devtools")]
    fn console(&self) -> Option<Arc<crate::diag::LocalConsole>> {
        self.console
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .upgrade()
    }
}

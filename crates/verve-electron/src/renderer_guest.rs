//! One rendered page: the document, the runtime that changes it, and the frame the shell draws.
//!
//! The page's own thread does everything the page needs: it parses what it is told to load, runs
//! the script that changes the document, and publishes a [`RendererView`] for the shell to draw.
//! Nothing here calls the shell or the main process; what a page wants of them leaves as events
//! through the Hub, which is what keeps the page from ever holding anyone else up.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use verve::browser_net::RequestSource;
use verve::isolate::{Guest, InterruptHandle, Outbox as IsolateOutbox};
use verve::{Level, Runtime};
use verve_dom::{
    AutoplayPolicy, Document, FileStorage, FrameClock, LoadEvent, MediaCommand, MediaCommandKind,
    NodeId, Options,
};

use crate::api::{self, ipc_renderer::Outbox};
use crate::beat;
use crate::hub::Hub;
use crate::ids::ContentsId;
use crate::inspector;
use crate::loader::ElectronLoader;
use crate::log::Log;
use crate::media_host::{MediaBackend, Unsupported};
use crate::msg::{
    DragInput, EditCommand, FromRenderer, LoadOptions, PageEvent, RendererView, ToRenderer,
    ToRendererInput, WebPreferences,
};
use crate::renderer_net::{self, RendererNet};
use crate::renderer_permissions::PagePermissions;
use crate::{page_script, preload, probe};
use verve_page::{
    FindRequest, FindStep, MediaFetchBroker, PageImages, PageLayout, VideoFrameTable,
};

// 与绘制日志用同一个墙钟锚点对齐，不记录 URL、脚本内容或返回值。
// 跨线程仅用墙钟对齐，单段耗时使用单调时钟。
pub(crate) static TRACE_RESUME: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| std::env::var_os("VERVE_TRACE_RECLAIM").is_some_and(|v| v == "1"));

static TRACE_ACTIVITY: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| std::env::var_os("VERVE_TRACE_ACTIVITY").is_some_and(|v| v == "1"));

pub(crate) fn trace_resume(contents: ContentsId, fields: std::fmt::Arguments<'_>) {
    use std::io::Write;
    let time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros();
    let line = format!(
        "verve_resume pid={} contents={contents} time_us={time} {fields}\n",
        std::process::id()
    );
    let _ = std::io::stderr().write_all(line.as_bytes());
}

/// The most a form may send: one message to the main process has to hold it.
const MAX_FORM: usize = 64 * 1024 * 1024;

/// 短暂隐藏可以复用图片清单；深睡已释放缓存，必须用当前绘制清单重新同步。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Resume {
    Warm,
    Cold,
}

/// One page: the runtime its scripts run in, its document, and what it has yet to tell the main
/// process.
pub struct RendererGuest {
    runtime: Runtime,
    document: Document,
    /// Where the page's boxes are, and what the shell draws of them.
    layout: PageLayout,
    /// The pictures of the page, decoded.
    images: PageImages,
    /// What answers the page's `<video>` and `<audio>`.
    media: Box<dyn MediaBackend>,
    /// Page-thread byte broker for active media sources.
    media_broker: MediaFetchBroker,
    /// Last published live video frame table.
    published_videos: Arc<VideoFrameTable>,
    /// Everything the page has to tell the main process, in the order it happened: console lines,
    /// lifecycle, requests and IPC. It leaves as one job after each job the page runs.
    outbox: Outbox,
    contents: ContentsId,
    /// Which isolate this is among the page's: a reply meant for an earlier document's question
    /// carries another one and is dropped.
    generation: u64,
    /// What the page was made with; the Hub makes the isolate of the next document anew with
    /// the same ones.
    prefs: WebPreferences,
    /// What the page's document is loaded through; the other half is the document's.
    loader: ElectronLoader,
    /// The page's `fetch` of the schemes its session's main process answers.
    net: Rc<RendererNet>,
    /// The address the page last told the main process of, to see when the page moved within
    /// itself (`location.hash`, `pushState`).
    url: String,
    /// Where the page writes what it dumps for DevTools.
    log: Arc<Log>,
    /// What a drop from the system would do now, for the shell's cursor.
    drop_effect: Option<verve_dom::DropEffect>,
    /// The app's folder or `app.asar`: where a page that is not a `file:` page resolves modules.
    app_path: PathBuf,
    /// Whether the last view said the page wants frames: a change of it is published, so that
    /// the shell stops (or starts) sending them.
    said_wants_frame: bool,
    /// Whether this renderer has published at least one DOM snapshot since creation.
    has_published_snapshot: bool,
    /// 只在真正重显后设置，首次可见发布消费。重复显隐不能丢失尚未完成的冷恢复。
    resume: Option<Resume>,
    /// Set when shell input was processed so `view.applied` is acknowledged to the shell.
    ack_pending: bool,
    /// Last `Document::images_generation()` synced into [`Self::images`].
    synced_images_gen: u64,
    /// When the page's timers last ran: a page that is out of sight runs them once a second.
    timers_ran: Instant,
    idle: verve_page::IdleSweep,
    /// 最近一次任务或外部唤醒。空轮询不延长后台静默期。
    last_job: Instant,
    hidden_since: Option<Instant>,
    /// What the page tells the memory trace, when `VERVE_TRACE_MEMORY` is on.
    mem: Option<crate::memtrace::Source>,
    /// Active in-page search state for `webContents.findInPage` / `stopFindInPage`.
    find: verve_page::Find,
    /// Tab-level mute state set by `webContents.setAudioMuted`.
    audio_muted: bool,
    /// Active media elements `(generation, element_muted)` so tab-level mute can be toggled cleanly.
    active_media: BTreeMap<NodeId, (u64, bool)>,
}

impl RendererGuest {
    /// Page `contents` of the app `hub` routes, with an empty document, made with `prefs`, in
    /// the system theme the app started in. `about:blank` until something is loaded.
    pub fn new(
        hub: &Arc<Hub>,
        contents: ContentsId,
        generation: u64,
        prefs: WebPreferences,
    ) -> Self {
        crate::trace::mark(crate::trace::Point::RendererThread);
        crate::trace::set_role(format_args!("renderer-{contents}"));
        let dark = hub.dark();
        let session = hub.session_for(prefs.partition.as_deref());
        let session_preloads = session.frame_preload_paths();
        let has_session_preloads = session_preloads.iter().any(|p| p.is_absolute());
        let mut runtime =
            Self::runtime_for(hub, (contents, generation), &prefs, has_session_preloads);
        crate::trace::mark(crate::trace::Point::RendererRuntime);
        let local_storage = configure_session_storage(&mut runtime, hub, &session);
        let outbox = api::ipc_renderer::outbox(runtime.context());
        set_up_process(&mut runtime, &outbox);
        let lane = hub.lane_of(contents);
        let network = renderer_net::install(&mut runtime, (hub, lane), &prefs, &outbox);
        let permissions = PagePermissions::new(Arc::clone(&network.session), &outbox, generation);
        let loader = ElectronLoader::new(
            hub.overlay(),
            hub.protocol_calls(),
            network.session,
            network.privileged.clone(),
        )
        .with_web_security(prefs.web_security);
        let media: Box<dyn MediaBackend> = Box::new(Unsupported::new());
        let document = verve_dom::install(
            &mut runtime,
            page_dom_options(
                &loader,
                dark,
                local_storage,
                &network.privileged,
                network.cookies,
                permissions,
                &prefs,
                media.capability_checker(),
            ),
        )
        .expect("a page's document installs");
        preload::prepare(
            &mut runtime,
            &prefs,
            session_preloads,
            &outbox,
            hub.overlay(),
        );
        let layout = PageLayout::install(&document, hub.text_measurer().for_page());
        crate::trace::mark(crate::trace::Point::RendererRealm);
        Self {
            runtime,
            document,
            layout,
            images: PageImages::new(),
            media,
            media_broker: MediaFetchBroker::new(),
            published_videos: Arc::new(VideoFrameTable::default()),
            outbox,
            contents,
            generation,
            prefs,
            loader,
            net: network.net,
            url: String::new(),
            log: Arc::clone(hub.log()),
            drop_effect: None,
            app_path: hub.options().app_path.clone(),
            said_wants_frame: false,
            has_published_snapshot: false,
            resume: None,
            ack_pending: false,
            synced_images_gen: u64::MAX,
            timers_ran: Instant::now(),
            idle: verve_page::IdleSweep::new(Instant::now()),
            last_job: Instant::now(),
            hidden_since: None,
            mem: crate::memtrace::source(format!("renderer {contents}")),
            find: Default::default(),
            audio_muted: false,
            active_media: BTreeMap::new(),
        }
    }

    fn idle_sweep_delay(&self) -> Option<Duration> {
        if !self.idle.can_sweep(&self.document, &self.layout) {
            return None;
        }
        self.idle.delay(self.document.is_hidden())
    }

    fn hibernate_delay(&self) -> Option<Duration> {
        let since = self.hidden_since?;
        if self.idle.hibernated()
            || !self.document.is_hidden()
            || self.document.is_loading()
            || self.document.media_blocks_freeze()
            || self.document.is_fullscreen()
        {
            return None;
        }
        Some(
            self.idle
                .hibernate_after(Duration::from_secs(1))
                .saturating_sub(since.elapsed()),
        )
    }

    /// Says what this page holds to the memory trace, if it is on and a second has gone.
    fn say_memory(&self) {
        let Some(source) = self.mem.as_ref().filter(|source| source.due()) else {
            return;
        };
        let mut fields = crate::memtrace::gc(&self.runtime);
        fields.extend(crate::memtrace::code_cache(&self.runtime));
        fields.extend(self.layout.memory());
        fields.extend(self.images.memory());
        source.set(fields);
    }

    /// The realm of a page made with `prefs`: what it may do, how its modules resolve, and its
    /// `electron` module.
    fn runtime_for(
        hub: &Arc<Hub>,
        page: (ContentsId, u64),
        prefs: &WebPreferences,
        has_session_preloads: bool,
    ) -> Runtime {
        let mut runtime = Runtime::new();
        // Electron 创建的运行时带有宿主绑定。仅纯网页与 Browser 共用直编器，
        // 不在同一上下文中切换 Node 或预加载脚本的编译和缓存语义。
        #[cfg(feature = "oxc-direct")]
        runtime.context().set_oxc_direct(
            !prefs.node_integration && prefs.preload.is_none() && !has_session_preloads,
        );
        verve_page::memory::configure_page(&mut runtime);
        // The isolate a navigation gave the page has a profile of its own.
        let role = match page {
            (contents, 0) => format!("renderer-{contents}"),
            (contents, generation) => format!("renderer-{contents}-nav{generation}"),
        };
        hub.start_js_profile(&mut runtime, &role);
        hub.set_up_code_cache(&mut runtime, "renderer");
        runtime.set_permissions(preload::permissions_for_with(prefs, has_session_preloads));
        runtime.set_vfs(hub.overlay());
        // A page without Node resolves its modules as a browser does.
        runtime.set_web_modules(!preload::page_has_node(prefs));
        api::install_page(&mut runtime, Arc::clone(hub), page, prefs)
            .expect("a page's electron module installs");
        runtime
    }

    /// Whether tab-level audio mute (`webContents.setAudioMuted`) is active on this renderer.
    pub fn is_audio_muted(&self) -> bool {
        self.audio_muted
    }

    /// Code cache statistics collected by this renderer's runtime, if code caching is enabled.
    pub fn code_cache_stats(&self) -> Option<verve::CodeCacheStats> {
        self.runtime.code_cache_stats()
    }

    /// The page's `webContents.id`.
    pub fn contents(&self) -> ContentsId {
        self.contents
    }

    /// The preferences the page was made with.
    pub fn preferences(&self) -> &WebPreferences {
        &self.prefs
    }

    /// Lets work finished on another thread — a socket, a worker — wake the isolate.
    pub fn set_waker(&mut self, waker: verve::Waker) {
        self.images.set_waker(waker.clone());
        self.media_broker.set_waker(Some(waker.clone()));
        self.media.set_waker(Some(waker.clone()));
        self.runtime.set_waker(Some(waker));
    }

    /// What the main process asks of the page: a load, a message, a script to run, a sheet, an
    /// edit, or to close.
    pub fn apply(&mut self, msg: ToRenderer) {
        self.idle.note_activity();
        match msg {
            ToRenderer::Load { url, options } => self.load(&url, options),
            ToRenderer::Ipc { .. } | ToRenderer::Post { .. } | ToRenderer::InvokeReply { .. } => {
                api::ipc_renderer::receive(self.runtime.context(), msg);
                self.runtime.run_microtasks();
            }
            ToRenderer::ProtocolResponse { call, response } => {
                self.loader.answer(call, response);
                self.pump();
            }
            ToRenderer::ProtocolHead {
                call,
                status,
                status_text,
                headers,
            } => self.net.head(call, status, status_text, headers),
            ToRenderer::ProtocolChunk { call, bytes } => self.net.chunk(call, bytes),
            ToRenderer::ProtocolEnd { call, error } => self.net.end(call, error),
            ToRenderer::WebRequestReply { call, reply } => {
                self.net.web_reply(call, reply, self.runtime.context());
            }
            ToRenderer::PermissionReply { call, granted } => {
                if let Some(ask) = PagePermissions::ask_of(call, self.generation) {
                    self.document
                        .settle_permission(&mut self.runtime, ask, granted);
                }
            }
            command => self.apply_page_command(command),
        }
    }

    fn apply_page_command(&mut self, command: ToRenderer) {
        match command {
            ToRenderer::ExecuteJavaScript {
                call,
                code,
                world,
                user_gesture,
                frame,
            } => {
                let started = (*TRACE_RESUME).then(Instant::now);
                self.execute_javascript(call, &code, (world, frame), user_gesture);
                if let Some(started) = started {
                    trace_resume(
                        self.contents,
                        format_args!(
                            "stage=script call={call} hidden={} elapsed_us={}",
                            self.document.is_hidden(),
                            started.elapsed().as_micros()
                        ),
                    );
                }
            }
            ToRenderer::InsertCss { key, css, user } => {
                page_script::insert_css(&mut self.runtime, &key, &css, user);
            }
            ToRenderer::RemoveCss { key } => page_script::remove_css(&mut self.runtime, &key),
            // The clipboard is the shell's: the document asks for it and pastes when it is sent.
            ToRenderer::EditCommand(EditCommand::Paste) => {
                self.document.request_paste(&mut self.runtime, false);
            }
            ToRenderer::EditCommand(EditCommand::PasteAndMatchStyle) => {
                self.document.request_paste(&mut self.runtime, true);
            }
            ToRenderer::EditCommand(command) => {
                page_script::edit(&mut self.runtime, &self.document, command);
            }
            ToRenderer::ConsoleError { message } => {
                verve::console_line(self.runtime.context(), Level::Error, message);
            }
            ToRenderer::InspectTree { at } => {
                inspector::dump(&self.document, &self.log, self.contents, at);
            }
            ToRenderer::InspectorEval { call, code } => {
                inspector::eval(&mut self.runtime, call, &code);
            }
            ToRenderer::BeforeUnload { call } => self.before_unload(call),
            ToRenderer::Unload { call } => self.unload(call),
            ToRenderer::FindInPage {
                request_id,
                text,
                forward,
                find_next,
                match_case,
            } => self.find_in_page(request_id, &text, forward, find_next, match_case),
            ToRenderer::StopFindInPage { action } => self.find.finish(
                &mut self.runtime,
                &self.document,
                &mut self.layout,
                action != "clearSelection",
            ),
            ToRenderer::SetAudioMuted(muted) => self.set_audio_muted(muted),
            ToRenderer::SetZoomFactor(factor) => {
                crate::preload::setup(self.runtime.context())
                    .zoom
                    .set(factor);
            }
            ToRenderer::ClearStorage {
                local_storage: true,
                ..
            } => {
                let _ = self
                    .runtime
                    .eval("try { localStorage.clear(); } catch (_) {}");
            }
            _ => {}
        }
    }

    fn find_in_page(
        &mut self,
        request_id: u64,
        text: &str,
        forward: bool,
        find_next: bool,
        match_case: bool,
    ) {
        let step = match (forward, find_next) {
            (false, _) => FindStep::Previous,
            (true, true) => FindStep::Next,
            (true, false) => FindStep::Update,
        };
        let (runtime, document) = (&mut self.runtime, &self.document);
        if !find_next {
            self.find.finish(runtime, document, &mut self.layout, false);
        }
        let request = FindRequest {
            query: text.to_owned(),
            match_case,
            step,
        };
        let report = self
            .find
            .search(runtime, document, &mut self.layout, &request);
        self.tell(FromRenderer::FoundInPage {
            request_id,
            active_match_ordinal: report.active,
            matches: report.total,
            final_update: true,
        });
    }

    /// Runs `code` in `world` (as a person's gesture if asked) and settles `call` with the result.
    fn execute_javascript(
        &mut self,
        call: u64,
        code: &str,
        (world, frame): (i32, Option<u32>),
        user_gesture: bool,
    ) {
        // A frame other than the main one runs it in its document's realm, made if need be.
        let target = match frame {
            None => Some(None),
            Some(frame) => self
                .document
                .frame_world(&mut self.runtime, frame)
                .map(Some),
        };
        let runtime = &mut self.runtime;
        let mut run = || match target {
            Some(None) => page_script::run(runtime, code, world),
            Some(Some(world)) => page_script::run_in(runtime, code, world),
            None => Err(boa_engine::JsError::from_opaque(
                boa_engine::JsValue::undefined(),
            )),
        };
        let ran = if user_gesture {
            (self.document).with_activation(run)
        } else {
            run()
        };
        // A `window.open` is heard before the script's result, as it is in Electron, where it
        // has been done by then; a navigation after it, as a page that has gone away says nothing.
        let (opens, rest): (Vec<_>, Vec<_>) = self
            .document
            .take_requests_with_sources()
            .into_iter()
            .partition(|(request, _)| {
                use verve_dom::Request::{Open, Submit};
                matches!(
                    request,
                    Open { .. }
                        | Submit {
                            window: Some(_),
                            ..
                        }
                )
            });
        self.queue(opens);
        page_script::settle(&mut self.runtime, call, ran);
        self.queue(rest);
    }

    /// Tells the main process `message`, after what the page said before it.
    fn tell(&self, message: FromRenderer) {
        self.outbox.borrow_mut().push(message);
    }

    /// The window is closing: `beforeunload` is dispatched, and the answer is told to the main
    /// process.
    fn before_unload(&mut self, call: u64) {
        let proceed = self.document.before_unload(&mut self.runtime);
        self.tell(FromRenderer::BeforeUnloadReply { call, proceed });
    }

    /// The close goes ahead: `pagehide` and `unload` are dispatched, and the main process is told
    /// they were.
    fn unload(&mut self, call: u64) {
        self.document.unload(&mut self.runtime);
        self.tell(FromRenderer::UnloadReply { call });
    }

    /// Evaluates `code` in the page's realm, answering the result as JSON.
    pub fn eval(&mut self, code: &str) -> Result<String, String> {
        self.idle.note_activity();
        probe::evaluate(&mut self.runtime, code)
    }

    /// Applies tab-level audio mute (`webContents.setAudioMuted`) to all active media nodes.
    fn set_audio_muted(&mut self, muted: bool) {
        self.audio_muted = muted;
        for (&node, &(generation, element_muted)) in &self.active_media {
            self.media.submit(
                MediaCommand {
                    node,
                    generation,
                    request_id: 0,
                    kind: MediaCommandKind::SetMuted {
                        muted: muted || element_muted,
                    },
                },
                None,
            );
        }
    }

    /// Answers the media commands the page gave through the configured [`MediaBackend`],
    /// overlaying tab-level audio mute (`self.audio_muted`) onto active and newly loaded media.
    fn serve_media(&mut self) {
        let _ = self.media.tick(Instant::now());
        let mut activity = false;
        let commands = self.document.take_media_commands();
        for mut command in commands {
            match &mut command.kind {
                MediaCommandKind::Load { settings, .. } => {
                    self.active_media
                        .insert(command.node, (command.generation, settings.muted));
                    if self.audio_muted {
                        settings.muted = true;
                    }
                }
                MediaCommandKind::SetMuted { muted } => {
                    self.active_media
                        .insert(command.node, (command.generation, *muted));
                    if self.audio_muted {
                        *muted = true;
                    }
                }
                MediaCommandKind::Dispose => {
                    self.active_media.remove(&command.node);
                }
                _ => {}
            }
            let source = match &command.kind {
                MediaCommandKind::Load { src, .. } => {
                    Some(self.media_broker.open(&self.runtime, src))
                }
                _ => None,
            };
            self.media.submit(command, source);
            activity = true;
        }
        let (pumped, error) = verve_page::pump_media(
            &self.document,
            &mut self.runtime,
            &self.media_broker,
            self.media.as_mut(),
        );
        if activity || pumped {
            self.document.pump_loads(&mut self.runtime);
        }
        if let Some(error) = error {
            crate::log::stderr!("electron: a media answer was refused: {error}");
        }
    }

    /// The first element `selector` matches: what a shell's hit test would name as the target of
    /// an input over it.
    pub fn find(&mut self, selector: &str) -> Option<verve_dom::NodeId> {
        verve_dom::host::with_dom(self.runtime.context(), |dom| dom.query(dom.body, selector))
    }

    /// A person's click on the first element `selector` matches; `false` if there is none.
    /// P24/P32 bring the pointer itself, and this stays for shells that have no pointer.
    pub fn click(&mut self, selector: &str) -> bool {
        self.idle.note_activity();
        let found =
            verve_dom::host::with_dom(self.runtime.context(), |dom| dom.query(dom.body, selector));
        found.is_some_and(|node| {
            self.document.press(&mut self.runtime, node);
            true
        })
    }

    /// A person's typing into whatever has the focus.
    pub fn type_text(&mut self, text: &str) {
        self.idle.note_activity();
        self.document.type_text(&mut self.runtime, text);
    }

    /// What a person did to the window, to the page under it: the pointer, the wheel, keys and text
    /// act on the document ([`page_script::person`]). The viewport, the colour scheme and the
    /// frames act on the page; composition goes to the document (P24), focus is P32's.
    pub fn input(&mut self, msg: ToRendererInput) {
        if !matches!(msg, ToRendererInput::Visibility(false)) {
            self.idle.note_activity();
        }
        if !matches!(msg, ToRendererInput::Visibility(_)) {
            self.ack_pending = true;
        }
        match msg {
            ToRendererInput::Viewport {
                width,
                height,
                scale,
            } => (self.document).set_viewport_with_scale(&mut self.runtime, width, height, scale),
            ToRendererInput::ColorScheme { dark } => {
                self.document.set_color_scheme(&mut self.runtime, dark)
            }
            // The page hears `wheel`; unless a listener prevents it, the wheel scrolls, or with
            // Control held it asks to zoom (`zoom-changed`) and scrolls nothing. Shift turns a
            // vertical wheel into a horizontal scroll, while the page still hears `deltaY`.
            ToRendererInput::Wheel {
                pointer,
                dx,
                dy,
                target,
                smooth,
            } => self.wheel(&pointer, (dx, dy), target, smooth),
            ToRendererInput::Focus(on) => self.document.set_window_focus(&mut self.runtime, on),
            ToRendererInput::Visibility(drawn) => {
                // `backgroundThrottling: false` keeps a page that is not drawn running, as
                // Electron's documentation has it ("also affects the Page Visibility API").
                let was_hidden = self.document.is_hidden();
                let hidden = !drawn && self.prefs.background_throttling;
                let started = (*TRACE_RESUME).then(Instant::now);
                self.document.set_visibility(&mut self.runtime, hidden);
                let now = Instant::now();
                self.images.set_hidden(hidden, now);
                if !was_hidden && hidden {
                    self.idle
                        .hide(now, &mut self.images, self.runtime.context().heap_mut());
                    self.hidden_since = Some(now);
                    self.last_job = now;
                } else if was_hidden && !hidden {
                    self.hidden_since = None;
                    if self.idle.hibernated() {
                        self.resume = Some(Resume::Cold);
                    } else {
                        self.resume.get_or_insert(Resume::Warm);
                    }
                    self.idle.resume_page(&self.document, &mut self.images);
                }
                if let Some(started) = started {
                    trace_resume(
                        self.contents,
                        format_args!(
                            "stage=visibility hidden={hidden} changed={} cold={} elapsed_us={}",
                            hidden != was_hidden,
                            self.resume == Some(Resume::Cold),
                            started.elapsed().as_micros()
                        ),
                    );
                }
            }
            // The shell's display is ready for a frame: the callbacks run and animations move
            // on, on the renderer's own clock (the shell's `now` is on another one).
            // A page that is out of sight runs no frames, whatever a late `Frame` says.
            ToRendererInput::Frame { .. } => self.frame(),
            ToRendererInput::Drag(drag) => self.drag(drag),
            ToRendererInput::ClipboardContents { call, data } => {
                self.document
                    .settle_clipboard(&mut self.runtime, call, &data);
            }
            other => self.hear_person(other),
        }
    }

    /// A turn of the wheel: the page hears it, and unless a listener prevents it, it scrolls (or
    /// asks to zoom).
    fn wheel(
        &mut self,
        pointer: &verve_dom::Pointer,
        (dx, dy): (f32, f32),
        target: Option<verve_dom::NodeId>,
        smooth: Option<Instant>,
    ) {
        let node = page_script::live(&self.document, target);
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
            let zoom = PageEvent::ZoomChanged { zoom_in: dy < 0. };
            self.tell(FromRenderer::Lifecycle(zoom));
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

    /// The shell's display is ready for a frame.
    fn frame(&mut self) {
        if !self.document.is_hidden() {
            // Before the page's frame callbacks: they read the offsets of this frame.
            self.layout
                .glide(&mut self.runtime, &self.document, Instant::now());
            let now = verve::now(self.runtime.context());
            if *TRACE_ACTIVITY {
                let (ran, [animations, raf, lazy, observers]) =
                    self.document.trace_frame(&mut self.runtime, now);
                trace_resume(
                    self.contents,
                    format_args!(
                        "stage=activity_frame ran={ran} animation_us={animations} raf_us={raf} lazy_us={lazy} observers_us={observers}"
                    ),
                );
            } else {
                self.document.frame(&mut self.runtime, now);
            }
        }
    }

    /// A person's pointer, key or text, as [`page_script::person`] hears it.
    fn hear_person(&mut self, input: ToRendererInput) {
        let moves_caret = matches!(
            input,
            ToRendererInput::Key { down: true, .. }
                | ToRendererInput::Text(_)
                | ToRendererInput::Composition(_)
                | ToRendererInput::Pointer { .. }
        );
        let before = moves_caret.then(|| self.document.field_mark());
        let heard = page_script::person(&mut self.runtime, &self.document, input);
        // Only a message that changed the focused field's text or caret brings the
        // caret into view: one that left it alone (a mouse move, a lone Shift) does not
        // undo a scroll by the wheel or by the page.
        if before.is_some_and(|before| before != self.document.field_mark()) {
            self.layout.follow_caret(&mut self.runtime, &self.document);
        }
        if let Some(message) = heard {
            self.tell(message);
        }
    }

    /// A drag from the system: the document is told, and the shell is told what a drop would do.
    fn drag(&mut self, drag: DragInput) {
        let (runtime, document) = (&mut self.runtime, &self.document);
        self.drop_effect = match drag {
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

    /// Loads `url` into the document: the page is fetched and read as it arrives, and each stage
    /// is told to the main process as the loader reports it.
    fn load(&mut self, url: &str, options: LoadOptions) {
        // Whatever the last document was waiting for is of no use to this one.
        let asked = self.loader.abandon();
        self.net.abandon(asked, self.runtime.context());
        self.require_from(url);
        if let Some(agent) = options.user_agent.clone() {
            self.net.set_user_agent(agent.clone());
            self.runtime.set_user_agent(agent);
        }
        self.document
            .navigate_initial_as(&mut self.runtime, url, options.into(), preload::run);
        self.collect();
    }

    /// A page's `require` resolves names as Electron's does. A `file:` page's looks from the
    /// folder of the page. Any other page (`app://`, `https:`) finds packages in the app's
    /// `node_modules` and takes a relative path from the working directory (observed in
    /// Electron 39.8.10). The `require` the page was given at first resolves everything against
    /// the working directory, and is replaced once the page's address is known.
    fn require_from(&mut self, url: &str) {
        let prefs = &self.prefs;
        if !preload::page_has_node(prefs) {
            return;
        }
        let folder = preload::page_folder(url);
        let require = match &folder {
            Some(folder) => self.runtime.global_require_in(folder),
            None => {
                let app = self.runtime.global_require_in(&self.app_path.clone());
                let cwd = self.runtime.global_require();
                let context = self.runtime.context();
                match preload::split_require(context, &app, &cwd) {
                    Ok(require) => require,
                    Err(error) => {
                        verve::report(context, &error);
                        app
                    }
                }
            }
        };
        let context = self.runtime.context();
        let defined = preload::define_page_node(context, require, url, folder.as_deref());
        api::define::report(context, defined);
    }

    /// Takes what has arrived for the page and moves its load on.
    fn pump(&mut self) {
        self.document.pump_loads(&mut self.runtime);
        self.collect();
    }

    /// What the page asked of the window (a navigation, `window.open`, a dialog) goes to the
    /// outbox, in the order it happened with the rest.
    fn queue_requests(&mut self) {
        let requests = self.document.take_requests_with_sources();
        self.queue(requests);
    }

    fn queue(&mut self, requests: Vec<(verve_dom::Request, RequestSource)>) {
        use verve_dom::Request;
        let mut scrolls = Vec::new();
        {
            let mut outbox = self.outbox.borrow_mut();
            for (request, source) in requests {
                outbox.push(match request {
                    Request::Scroll(scroll) => {
                        scrolls.push(scroll);
                        continue;
                    }
                    Request::Reload => FromRenderer::Reload {
                        url: self.document.url(),
                    },
                    // The renderer reads `wants_frame` and the shell sends `Frame`: the main
                    // process has no use for a request on every `requestAnimationFrame`.
                    Request::Frame => continue,
                    Request::Submit { body, .. } if body.bytes.len() > MAX_FORM => {
                        let said = "The form was not sent: it is larger than 64 MB.".to_owned();
                        let context = self.runtime.context();
                        verve::console_line(context, verve::Level::Error, said);
                        continue;
                    }
                    Request::Navigate { .. }
                    | Request::Open { .. }
                    | Request::Submit { .. }
                    | Request::Download { .. } => FromRenderer::Goes(request, source),
                    other => FromRenderer::Dom(other),
                });
            }
        }
        // After the rest: what the scroll listeners write comes after what was asked before.
        self.layout
            .reveal(&mut self.runtime, &self.document, scrolls);
    }

    /// A page that is now at another address without a load (`location.hash = …`, `pushState`) has
    /// navigated within itself: the main process is told as `DidNavigateInPage`.
    fn report_move_within_page(&mut self) {
        let now = self.document.url();
        if self.url.is_empty() || now == self.url {
            return;
        }
        self.url.clone_from(&now);
        self.net.set_page(&now);
        let moved = PageEvent::DidNavigateInPage { url: now };
        self.tell(FromRenderer::Lifecycle(moved));
    }

    /// The stages the document went through, as events of the page's lifecycle, in the page's
    /// ordered outbox.
    fn collect(&mut self) {
        for event in self.document.take_load_events() {
            let event = match event {
                LoadEvent::Started => PageEvent::DidStartLoading,
                LoadEvent::Committed(url) => {
                    crate::trace::page_fetched();
                    self.url.clone_from(&url);
                    self.net.set_page(&url);
                    PageEvent::DidNavigate { url }
                }
                LoadEvent::DomContentLoaded => {
                    crate::trace::page_dom_ready();
                    PageEvent::DomReady
                }
                LoadEvent::Loaded => PageEvent::DidFinishLoad,
                LoadEvent::Failed {
                    code,
                    description,
                    url,
                } => PageEvent::DidFailLoad {
                    code,
                    description,
                    url,
                },
                LoadEvent::Title(title) => {
                    crate::trace::page_title(&title);
                    PageEvent::TitleUpdated(title)
                }
                LoadEvent::Icons(icons) => PageEvent::FaviconUpdated(icons),
                LoadEvent::FirstPaintable => PageEvent::FirstPaintable,
                LoadEvent::InPageUrl(_) => continue,
                LoadEvent::Frame(event) => PageEvent::Frame(event),
            };
            // With the console lines and requests, in the order they happened.
            self.tell(FromRenderer::Lifecycle(event));
        }
        self.report_move_within_page();
    }

    fn publish_hidden(&mut self, applied: u64, ran: bool) -> Option<RendererView> {
        if ran {
            self.last_job = Instant::now();
        }
        let flipped = std::mem::replace(&mut self.said_wants_frame, false);
        if !flipped {
            return None;
        }
        Some(RendererView {
            applied,
            update: None,
            wants_frame: false,
            gliding: Vec::new(),
            ime_rect: None,
            drop_effect: self.drop_effect,
            display_list: None,
            images: self.images.table().0,
            videos: Arc::clone(&self.published_videos),
            open_select: None,
        })
    }

    fn prepare_visible_layout(&mut self) {
        // What a task drew in a canvas is a change the layout has to hear of.
        self.document.commit_canvases();
        self.document.ensure_layout();
        self.layout.follow_focus(&mut self.runtime, &self.document);
        self.layout
            .show_selection(&mut self.runtime, &self.document);
    }

    fn refresh_published_videos(&mut self) -> bool {
        let latest_videos = self.media.snapshot_frames();
        let new_videos = !self.published_videos.same_seqs(&latest_videos);
        if new_videos {
            self.published_videos = Arc::new(latest_videos);
        }
        new_videos
    }

    /// Takes a fresh DOM update and syncs images/canvases only when the document or layout
    /// changed; strips heavy media payloads after syncing so published views do not keep raw
    /// pixel buffers alive across threads.
    fn sync_publish_update(
        &mut self,
        doc_changed: bool,
        list: Option<&verve_layout::DisplayList>,
    ) -> Option<verve_dom::Update> {
        if doc_changed {
            let mut update = self.document.update();
            self.has_published_snapshot = true;
            self.synced_images_gen = self.document.images_generation();
            self.images.sync(
                &update.snapshot.images,
                &update.snapshot.canvases,
                (list, update.snapshot.viewport),
            );
            update.snapshot = update.snapshot.without_media_payloads();
            return Some(update);
        }
        let images_gen = self.document.images_generation();
        if images_gen != self.synced_images_gen {
            let (images, canvases, viewport) = self.document.media_state();
            self.synced_images_gen = images_gen;
            self.images.sync(&images, &canvases, (None, viewport));
        } else if self.images.pending() > 0 || self.images.release_due() {
            self.images.poll_decoded();
        }
        None
    }
}

/// Builds the [`verve_dom::Options`] for a renderer page.
#[allow(clippy::too_many_arguments)]
fn page_dom_options(
    loader: &ElectronLoader,
    dark: bool,
    storage: Option<Box<dyn verve_dom::StorageBackend>>,
    privileged: &[crate::hub::Privileged],
    cookies: Box<dyn verve_dom::CookieBackend>,
    permissions: PagePermissions,
    prefs: &WebPreferences,
    media_can_play: verve_dom::MediaTypeCheck,
) -> Options {
    Options {
        loader: Some(Box::new(loader.clone())),
        frames: FrameClock::Host,
        dark,
        storage,
        standard_schemes: crate::hub::scheme_names(privileged, |p| p.standard),
        secure_schemes: crate::hub::scheme_names(privileged, |p| p.secure),
        cookies: Some(cookies),
        permissions: Some(Box::new(permissions)),
        workers_node: preload::workers_have_node(prefs),
        autoplay_policy: AutoplayPolicy::AllowAll,
        media_can_play: Some(media_can_play),
        web_security: prefs.web_security,
        ..Options::default()
    }
}

/// Connects a persistent session's `IndexedDB` and `Local Storage` paths to the page runtime.
fn configure_session_storage(
    runtime: &mut Runtime,
    hub: &Hub,
    session: &crate::hub::Session,
) -> Option<Box<dyn verve_dom::StorageBackend>> {
    let storage_root = hub.user_data().and_then(|dir| session.storage_path(&dir))?;
    runtime.set_storage_dir(Some(storage_root.join("IndexedDB")));
    Some(Box::new(FileStorage(
        storage_root.join("Local Storage").join("localStorage.json"),
    )))
}

/// Makes the realm's `process` a renderer's, and sends its console lines to `outbox`: the main
/// process hears of them as [`FromRenderer::Console`] events.
fn set_up_process(runtime: &mut Runtime, outbox: &Outbox) {
    if let Err(error) = runtime.set_process_info(preload::renderer_info()) {
        crate::log::stderr!("electron: process could not be set up: {error}");
    }
    let sink = Rc::clone(outbox);
    runtime.set_console_sink(Some(Box::new(move |level: Level, text, at| {
        sink.borrow_mut().push(FromRenderer::Console {
            level,
            message: text.to_owned(),
            line: at.map_or(0, |at| at.line),
            source: at.map(|at| at.file.clone()).unwrap_or_default(),
        });
    })));
}

impl Guest for RendererGuest {
    type View = RendererView;
    type Event = FromRenderer;

    fn tick(&mut self) {
        let tracing_resume = self.resume.is_some() && *TRACE_RESUME;
        let started = (tracing_resume || *TRACE_ACTIVITY).then(Instant::now);
        // 先发布 visibilitychange 和同批帧产生的结果。只将原来受节流的脚本计时器
        // 留到下一轮，消息、解码、工作线程和微任务照常处理。next_due 仍用原截止。
        let held = if self.document.is_hidden() {
            self.timers_ran.elapsed() < beat::HIDDEN_BEAT
        } else {
            self.resume.is_some()
        };
        if held {
            beat::run_held(&mut self.runtime);
        } else {
            beat::run(&mut self.runtime);
            self.timers_ran = Instant::now();
        }
        self.pump();
        // The page lays itself out and nobody reports the boxes: the observers hear once per
        // turn, after the timers, the frames and what the loader ran, and what their callbacks
        // ask for is drained next. Hidden pages defer observer layout until shown again.
        if !self.document.is_hidden() {
            // Electron 只在请求时报告计数，这里仅让高亮跟上页面变化。
            let _ = self.find.refresh(&self.document, &mut self.layout);
            let observers = started.map(|_| Instant::now());
            let stages = if *TRACE_ACTIVITY || (tracing_resume && self.resume == Some(Resume::Cold))
            {
                Some(self.document.trace_resume_layout(&mut self.runtime))
            } else {
                self.document.deliver_layout(&mut self.runtime);
                None
            };
            if let (Some(started), Some(observers)) = (started, observers) {
                if *TRACE_ACTIVITY && let Some([lazy, sampling, microtasks]) = stages {
                    trace_resume(
                        self.contents,
                        format_args!(
                            "stage=activity_tick beat_us={} lazy_us={lazy} sampling_us={sampling} microtasks_us={microtasks}",
                            (observers - started).as_micros()
                        ),
                    );
                }
                if tracing_resume {
                    trace_resume(
                        self.contents,
                        format_args!(
                            "stage=resume_layout beat_us={} observers_us={}",
                            (observers - started).as_micros(),
                            observers.elapsed().as_micros()
                        ),
                    );
                }
                if tracing_resume
                    && self.resume == Some(Resume::Cold)
                    && let Some([images, sampling, microtasks]) = stages
                {
                    trace_resume(
                        self.contents,
                        format_args!(
                            "stage=resume_delivery lazy_us={images} sampling_us={sampling} microtasks_us={microtasks}"
                        ),
                    );
                }
            }
        }
        let hidden = self.document.is_hidden();
        // 隐藏时不发布新帧，也要消费视口外图片到期事件，避免每毫秒重新唤醒。
        if hidden && (self.images.pending() != 0 || self.images.release_due()) {
            self.images.poll_decoded();
        }
        let pressure =
            self.idle
                .relieve_pressure(&self.document, &mut self.runtime, &mut self.images);
        if let Some(delay) = self.hibernate_delay() {
            // 休眠包含完整清理。短暂切换期间不先跑一轮普通 GC，再于一秒后重做。
            if delay.is_zero() || pressure >= verve_page::memory::Pressure::Collect {
                self.idle.hibernate_page(
                    &self.document,
                    &mut self.runtime,
                    &mut self.layout,
                    &mut self.images,
                );
            }
        } else if self.idle_sweep_delay() == Some(Duration::ZERO) {
            self.idle.sweep_page(&self.document, &mut self.runtime);
        }
    }

    fn next_due(&self) -> Option<Duration> {
        let held = self
            .document
            .is_hidden()
            .then(|| beat::HIDDEN_BEAT.saturating_sub(self.timers_ran.elapsed()));
        let due = beat::next_due_held(&self.runtime, held);
        // What the loader answers at once is taken before this is asked. What is left comes
        // from the main process (a custom scheme: its answer is a job, which wakes the page)
        // or from the network (looked at soon, since nothing says when it arrives).
        let unasked = self
            .document
            .pending_loads()
            .saturating_sub(self.loader.waiting());
        // A decoder that cannot wake the page is asked after.
        let decoding = self.images.pending() > 0 && !self.images.wakes();
        let soon = (unasked > 0 || decoding).then_some(Duration::from_millis(5));
        // An animated picture on show wakes the page at the end of its frame, by a timer.
        let frame = self.images.next_frame(Instant::now());
        let release = self.images.next_release();
        let idle_sweep = self.hibernate_delay().or_else(|| self.idle_sweep_delay());
        let find = (!self.document.is_hidden())
            .then(|| self.find.due(&self.layout))
            .flatten();
        due.into_iter()
            .chain(find)
            .chain(soon)
            .chain(frame)
            .chain(release)
            .chain(idle_sweep)
            .min()
    }

    fn needs_idle_poll(&self) -> bool {
        // 仅静止的节流页面可撤掉周期轮询。真正的任务和 poke 仍通过同一通道唤醒。
        !self.prefs.background_throttling
            || !self.document.is_hidden()
            || self.last_job.elapsed() < Duration::from_secs(1)
            || self.document.is_loading()
            || self.document.pending_loads() != 0
            || self.loader.waiting() != 0
            || self.document.is_fullscreen()
            || self.document.media_blocks_freeze()
            || self.images.pending() != 0
            || self.runtime.has_background_freeze_blockers()
    }

    fn park<R>(&mut self, jobs: &std::sync::mpsc::Receiver<R>) -> Option<R> {
        // isolate 仅在无需轮询且没有真实截止时间时进入此处。
        // SAFETY: 此时已离开 JS/JIT，隔离线程独占运行时，没有在途元素借用。
        unsafe { verve_page::memory::park(&mut self.runtime, jobs) }
    }

    fn drain(&mut self, _out: &mut IsolateOutbox<FromRenderer>) {
        self.say_memory();
        self.serve_media();
        self.collect();
        self.outbox.borrow_mut().extend(self.loader.take_outbox());
        self.queue_requests();
        api::ipc_renderer::flush(self.runtime.context());
    }

    fn publish(&mut self, applied: u64, ran: bool) -> Option<RendererView> {
        if self.document.is_hidden() {
            return self.publish_hidden(applied, ran);
        }
        let resume = self.resume.take();
        let tracing_resume = resume.is_some() && *TRACE_RESUME;
        let started = (tracing_resume || *TRACE_ACTIVITY).then(Instant::now);
        let forced = resume.is_some() || !self.has_published_snapshot;
        let ack = std::mem::take(&mut self.ack_pending);
        self.prepare_visible_layout();
        let (list, new_list) = self.layout.list();
        let doc_changed = forced || new_list || self.document.has_pending_update();
        let sync_list = new_list || resume == Some(Resume::Cold);
        let syncing = started.map(|_| Instant::now());
        let update = self.sync_publish_update(doc_changed, sync_list.then_some(&*list));
        self.document.wake_frames(&mut self.runtime);
        let changed = update.as_ref().is_some_and(|u| !u.changes.is_empty());
        let (images, new_images) = self.images.table();
        let (list, moved) = self.images.animate(&list, Instant::now());
        let new_videos = self.refresh_published_videos();
        let open_select = self.document.take_open_select();
        // The shell sends frames while the view says the page wants them, and a change of what
        // it wants is published.
        let gliding = self.layout.gliding();
        let wants_frame = self.document.wants_frame() || !gliding.is_empty();
        let flipped = std::mem::replace(&mut self.said_wants_frame, wants_frame) != wants_frame;
        let list_changed = forced || new_list || moved;
        let wanted = forced
            || ack
            || changed
            || list_changed
            || new_images
            || new_videos
            || open_select.is_some()
            || flipped;
        if let (Some(started), Some(syncing)) = (started, syncing) {
            let layout = (syncing - started).as_micros();
            let sync = syncing.elapsed().as_micros();
            if tracing_resume {
                trace_resume(
                    self.contents,
                    format_args!(
                        "stage=resume_publish cold={} layout_list_us={layout} sync_and_frames_us={sync}",
                        resume == Some(Resume::Cold),
                    ),
                );
            }
            if *TRACE_ACTIVITY {
                trace_resume(
                    self.contents,
                    format_args!(
                        "stage=activity_publish layout_us={layout} sync_us={sync} new_list={new_list} changed={changed} moved={moved} images={new_images} wants={wants_frame} wanted={wanted}"
                    ),
                );
            }
        }
        wanted.then(|| {
            crate::trace::mark(crate::trace::Point::FirstPublish);
            crate::trace::page_published();
            let ime_rect = update
                .is_some()
                .then(|| {
                    self.document
                        .focused()
                        .and_then(|field| list.caret_of(field))
                        .or_else(|| self.document.caret_rect())
                })
                .flatten();
            RendererView {
                applied,
                update,
                wants_frame,
                gliding,
                ime_rect,
                drop_effect: self.drop_effect,
                display_list: Some(list),
                images,
                videos: Arc::clone(&self.published_videos),
                open_select,
            }
        })
    }

    fn interrupt_handle(&mut self) -> Option<InterruptHandle> {
        Some(self.runtime.interrupt_handle())
    }

    fn shutdown(&mut self) {
        #[cfg(feature = "oxc-direct")]
        if *TRACE_RESUME {
            let ctx = self.runtime.context();
            let [scripts, modules] = ctx.oxc_compilation_counts();
            trace_resume(
                self.contents,
                format_args!(
                    "stage=frontend direct={} scripts={scripts} modules={modules}",
                    ctx.oxc_direct()
                ),
            );
        }
        self.runtime.flush_code_cache();
        let role = format_args!("renderer {}", self.contents);
        crate::trace::code_cache(role, self.runtime.code_cache_stats());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(background_throttling: bool) -> RendererGuest {
        let hub = Hub::new(crate::ElectronOptions {
            app_path: std::env::current_dir().unwrap(),
            dark: false,
        });
        let prefs = WebPreferences {
            background_throttling,
            ..WebPreferences::default()
        };
        RendererGuest::new(&hub, 1, 0, prefs)
    }

    #[test]
    #[cfg(feature = "oxc-direct")]
    fn direct_compilation_is_limited_to_web_only_pages() {
        let mut web = page(true);
        let before = web.runtime.context().oxc_compilation_counts();
        assert!(web.runtime.context().oxc_direct());
        assert_eq!(web.eval("21 * 2").unwrap(), "42");
        assert!(web.runtime.context().oxc_compilation_counts()[0] > before[0]);
        let hub = Hub::new(crate::ElectronOptions {
            app_path: std::env::current_dir().unwrap(),
            dark: false,
        });
        for (node, preload, session) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            let prefs = WebPreferences {
                node_integration: node,
                preload: preload.then(|| "preload.js".into()),
                ..WebPreferences::default()
            };
            let mut runtime = RendererGuest::runtime_for(&hub, (2, 0), &prefs, session);
            assert!(!runtime.context().oxc_direct());
        }
    }

    #[test]
    fn show_publishes_before_held_timers_and_keeps_their_deadline() {
        let mut page = page(true);
        page.input(ToRendererInput::Visibility(false));
        page.eval(
            r#"window.log = [];
            document.addEventListener('visibilitychange', () => {
                log.push(document.visibilityState);
                Promise.resolve().then(() => log.push('micro'));
            });
            setTimeout(() => log.push('timer'), 0); 0"#,
        )
        .unwrap();
        page.input(ToRendererInput::Visibility(true));
        page.tick();
        assert!(page.publish(1, true).unwrap().update.is_some());
        assert_eq!(page.eval("log.join()").unwrap(), r#""visible,micro""#);
        assert_eq!(page.next_due(), Some(Duration::ZERO));
        page.input(ToRendererInput::Visibility(true));
        page.tick();
        assert_eq!(page.eval("log.join()").unwrap(), r#""visible,micro,timer""#);
    }

    #[test]
    fn cold_resume_survives_repeated_visibility_in_one_batch() {
        let mut page = page(true);
        page.input(ToRendererInput::Visibility(false));
        page.hidden_since = Some(Instant::now() - Duration::from_secs(3));
        page.tick();
        assert!(page.idle.hibernated());
        for show in [true, false, true] {
            page.input(ToRendererInput::Visibility(show));
        }
        assert!(page.resume == Some(Resume::Cold));
        page.tick();
        let frame = page.publish(3, true).unwrap();
        assert!(frame.update.is_some() && frame.display_list.is_some());
        assert!(page.resume.is_none());
    }

    #[test]
    fn unthrottled_page_keeps_running_timers_when_shown() {
        let mut page = page(false);
        page.input(ToRendererInput::Visibility(false));
        page.eval("window.n = 0; setTimeout(() => n++, 0); 0")
            .unwrap();
        page.input(ToRendererInput::Visibility(true));
        page.tick();
        assert_eq!(page.eval("n").unwrap(), "1");
        assert!(page.resume.is_none());
    }
}

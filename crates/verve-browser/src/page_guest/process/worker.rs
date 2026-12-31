//! 子进程入口。输入管道随父进程而关闭，即使 JS 卡住也能结束进程。
//! 文档线程执行脚本和布局，主线程按宿主发放的单帧额度栅格化。
mod extensions;
#[cfg(windows)]
pub(super) mod media;

use std::collections::HashMap;
use std::io::{self, BufReader};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;

use verve::isolate::{Health, Isolate};
use verve_page::PageInput;
use verve_webview::screenshot::GlyphRaster;

use super::super::{PageConfig, TabEvent, WebPageGuest, job::Job, sandbox_runtime};
use super::wire::{self, Start, ToHost, ToPage};
use super::zoom::Zoom;
use super::{
    Mode,
    frame::{Encoder, FramePacket},
    inspection::Inspector,
    invalid,
};
use crate::{cookies::renderer as profile, net::renderer as network};

// Windows 标准输入输出每次读写都要查询是否为控制台。渲染器的两个端点
// 固定为二进制管道，启动时各复制一次句柄，避免逐包查询和按换行符拆写。
#[cfg(windows)]
static OUTPUT: std::sync::OnceLock<std::fs::File> = std::sync::OnceLock::new();

// 热缓存分块连同末尾 End 可在一次 ReadFile 中接收。管道短读时仍由解码器续读。
#[cfg(windows)]
const PIPE_READ_CAPACITY: usize = wire::CACHE_BATCH;

#[cfg(windows)]
fn input_pipe() -> io::Result<std::fs::File> {
    use std::os::windows::io::AsHandle;

    let input = io::stdin().as_handle().try_clone_to_owned()?;
    let output = io::stdout().as_handle().try_clone_to_owned()?;
    OUTPUT
        .set(output.into())
        .map_err(|_| invalid("duplicate renderer output"))?;
    Ok(input.into())
}

fn with_output(write: impl FnOnce(&mut dyn io::Write) -> io::Result<()>) -> io::Result<()> {
    // 沿用同一把锁覆盖整条报文，包含像素分段写入与末尾 flush。
    #[cfg(windows)]
    {
        let _guard = io::stdout().lock();
        let mut pipe = OUTPUT
            .get()
            .ok_or_else(|| invalid("missing renderer output"))?;
        write(&mut pipe)
    }
    #[cfg(not(windows))]
    {
        write(&mut io::stdout().lock())
    }
}

fn emit(message: ToHost) -> io::Result<()> {
    // 帧中大块像素直接写入管道，其他消息在持锁前完成编码。报文不可交错。
    if matches!(
        message,
        ToHost::Frame(FramePacket::Update(_)) | ToHost::Screenshot(_)
    ) {
        return with_output(|mut output| wire::write_pixels(&mut output, message));
    }
    let mut scratch = [0; wire::SHORT_OUTPUT];
    let bytes = wire::encode_output(&message, &mut scratch)?;
    drop(message);
    with_output(|output| {
        output.write_all(&bytes)?;
        output.flush()
    })
}

/// 文件和表单内容按块发送，不占用事件的字节预算，也不会超过单条报文的上限。
fn emit_events(events: Vec<TabEvent>) -> io::Result<()> {
    const PIECE: usize = 4 * 1024 * 1024;
    let mut batch = Vec::with_capacity(events.len());
    for mut event in events {
        if let Some(content) = event.content() {
            if !batch.is_empty() {
                emit(ToHost::Events(std::mem::take(&mut batch)))?;
            }
            for piece in std::mem::take(content).chunks(PIECE) {
                emit(ToHost::File(piece.to_vec()))?;
            }
        }
        batch.push(event);
    }
    if !batch.is_empty() {
        emit(ToHost::Events(batch))?;
    }
    Ok(())
}

pub(super) fn send(message: ToHost) {
    if let Err(error) = emit(message) {
        eprintln!("renderer output: {error}");
        std::process::exit(1);
    }
}

#[derive(Default)]
struct Calls {
    next: AtomicU64,
    pending: Mutex<HashMap<u64, mpsc::SyncSender<profile::Response>>>,
}

impl Calls {
    fn request(&self, request: profile::Request) -> Option<profile::Response> {
        let ticket = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = mpsc::sync_channel(1);
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(ticket, tx);
        send(ToHost::Profile(ticket, request));
        // 只有文档线程可同步读取站点状态。独立的输入线程在管道断开时终止进程。
        rx.recv().ok()
    }

    fn answer(&self, ticket: u64, response: profile::Response) -> io::Result<()> {
        let tx = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&ticket)
            .ok_or_else(|| invalid("unknown profile response"))?;
        tx.send(response)
            .map_err(|_| invalid("profile receiver gone"))
    }
}

/// 网页的 `alert`/`confirm`/`prompt`：文档线程阻塞等待宿主回答，输入线程接收回执唤醒。
#[derive(Default)]
struct Dialogs {
    next: AtomicU64,
    pending: Mutex<HashMap<u64, mpsc::SyncSender<verve_dom::DialogAnswer>>>,
}

impl Dialogs {
    fn ask(&self, mut request: verve_dom::DialogRequest) -> verve_dom::DialogAnswer {
        const MAX_TEXT: usize = 16 * 1024;
        clip_bytes(&mut request.origin, 2048);
        clip_bytes(&mut request.message, MAX_TEXT);
        if let verve_dom::DialogKind::Prompt { default } = &mut request.kind {
            clip_bytes(default, MAX_TEXT);
        }
        let ticket = self.next.fetch_add(1, Ordering::Relaxed) + 1;
        let (tx, rx) = mpsc::sync_channel(1);
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(ticket, tx);
        send(ToHost::Dialog(ticket, request));
        rx.recv().unwrap_or(verve_dom::DialogAnswer::Cancel)
    }

    fn answer(&self, ticket: u64, answer: verve_dom::DialogAnswer) -> io::Result<()> {
        let tx = self
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&ticket)
            .ok_or_else(|| invalid("unknown dialog response"))?;
        tx.send(answer).map_err(|_| invalid("dialog receiver gone"))
    }
}

fn clip_bytes(text: &mut String, max_bytes: usize) {
    if text.len() > max_bytes {
        text.truncate(text.floor_char_boundary(max_bytes));
    }
}

#[derive(Clone, Copy)]
struct Presentation {
    visible: bool,
    generation_start: u64,
    dark: bool,
    zoom: Zoom,
}

/// 只有绘制线程取帧，只有输入线程归还额度。两者共用一个状态，
/// 避免回执落在检查额度与登记等待之间，导致帧槽无人再读。
struct FrameCredit(AtomicU8);

impl FrameCredit {
    const READY: u8 = 0;
    const BUSY: u8 = 1;
    const DEFERRED: u8 = 2;

    fn new() -> Self {
        Self(AtomicU8::new(Self::READY))
    }

    fn take<T>(&self, visible: bool, take_view: impl FnOnce() -> Option<T>) -> Option<T> {
        if !visible {
            // 冻结时丢弃帧槽，取消等待但不能提前归还旧帧的额度。
            drop(take_view());
            let _ = self.0.compare_exchange(
                Self::DEFERRED,
                Self::BUSY,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            return None;
        }
        // 回执先到就直接读帧槽，否则由回执唤醒。等待期间由 Isolate 合并快照。
        let state = self.0.compare_exchange(
            Self::BUSY,
            Self::DEFERRED,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        if state != Err(Self::READY) {
            return None;
        }
        let view = take_view()?;
        self.0.store(Self::BUSY, Ordering::Release);
        Some(view)
    }

    fn consumed(&self) -> bool {
        self.0.swap(Self::READY, Ordering::AcqRel) == Self::DEFERRED
    }
}

struct Control {
    page: Mutex<Isolate<WebPageGuest>>,
    wake: verve::Waker,
    calls: Arc<Calls>,
    dialogs: Arc<Dialogs>,
    ext_calls: Arc<extensions::ExtensionCalls>,
    profile: Arc<profile::Client>,
    net: Arc<network::Client>,
    diagnostics: Arc<AtomicBool>,
    display: Arc<Mutex<Presentation>>,
    credit: FrameCredit,
    capture: AtomicU64,
}

impl Control {
    fn read(&self, mut reader: impl io::BufRead) -> io::Result<()> {
        let trace = std::env::var_os("VERVE_TRACE_RECLAIM").is_some();
        let mut first_eval = false;
        let mut expected_serial: u64 = 1;
        loop {
            match wire::read::<ToPage>(&mut reader)? {
                ToPage::Start(_) => return Err(invalid("duplicate renderer start")),
                ToPage::Profile(0, rules) => self.profile.receive(rules)?,
                ToPage::Profile(ticket, value) => self.calls.answer(ticket, value)?,
                ToPage::Dialog(ticket, answer) => self.dialogs.answer(ticket, answer)?,
                ToPage::Extension(0, raw) => {
                    if let Ok(cmd) = verve_extensions::decode_bounded_ipc::<
                        verve_extensions::HostToRenderer,
                    >(&raw.0)
                    {
                        let page = self.page.lock().unwrap_or_else(PoisonError::into_inner);
                        page.send(move |guest, _| {
                            let _ = guest.handle_extension_command(cmd);
                        });
                    }
                }
                ToPage::Extension(ticket, raw) => self.ext_calls.answer(ticket, raw)?,
                ToPage::Network(response) => self.net.receive(response),
                ToPage::Diagnostics => self.diagnostics.store(true, Ordering::Release),
                ToPage::Capture(token) => {
                    if token == 0 || self.capture.swap(token, Ordering::AcqRel) != 0 {
                        return Err(invalid("invalid capture request"));
                    }
                    (self.wake)();
                }
                ToPage::FrameConsumed => {
                    if self.credit.consumed() {
                        (self.wake)();
                    }
                }
                ToPage::Interrupt => {
                    self.page
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .interrupt();
                }
                ToPage::Job { serial, mut job } => {
                    // 只记录显隐、随后第一次脚本及慢脚本，不记录页面内容。
                    let timing = if trace {
                        let action = match &job {
                            Job::Visibility { visible, .. }
                            | Job::Input(PageInput::Visibility(visible)) => {
                                first_eval = *visible;
                                Some(if *visible { "show" } else { "hide" })
                            }
                            Job::Evaluate(_) if std::mem::take(&mut first_eval) => {
                                Some("first_eval")
                            }
                            Job::Evaluate(_) => Some("eval"),
                            _ => None,
                        };
                        action.map(|action| (action, std::time::Instant::now()))
                    } else {
                        None
                    };
                    let page = self.page.lock().unwrap_or_else(PoisonError::into_inner);
                    if serial != expected_serial {
                        return Err(invalid("out-of-order renderer job"));
                    }
                    expected_serial += 1;
                    let next_applied = page.last_sent() + 1;
                    if matches!(job, Job::Zoom(factor) if !Zoom::valid(factor)) {
                        return Err(invalid("invalid page zoom"));
                    }
                    let display = Arc::clone(&self.display);
                    let wake = Arc::clone(&self.wake);
                    page.send(move |guest, _| {
                        let started = timing.map(|_| std::time::Instant::now());
                        // 只在文档线程应用对应命令时更新绘制参数，不能抢跑到旧帧前面。
                        match &mut job {
                            Job::Input(PageInput::Viewport {
                                width,
                                height,
                                scale,
                            }) => {
                                let mut state =
                                    display.lock().unwrap_or_else(PoisonError::into_inner);
                                state.zoom.window = (*width, *height);
                                state.zoom.density = *scale;
                                job = Job::Input(state.zoom.input());
                            }
                            Job::Zoom(factor) => {
                                let mut state =
                                    display.lock().unwrap_or_else(PoisonError::into_inner);
                                state.zoom.factor = *factor;
                                // 按旧比例排好的画面不能用新比例换算，等页面重新布局。
                                state.generation_start = next_applied;
                                job = Job::Input(state.zoom.input());
                            }
                            Job::Input(PageInput::ColorScheme { dark }) => {
                                display.lock().unwrap_or_else(PoisonError::into_inner).dark = *dark;
                            }
                            Job::Visibility { visible, .. }
                            | Job::Input(PageInput::Visibility(visible)) => {
                                let mut state =
                                    display.lock().unwrap_or_else(PoisonError::into_inner);
                                if state.visible != *visible {
                                    state.visible = *visible;
                                    state.generation_start = next_applied;
                                    wake();
                                }
                            }
                            Job::Input(
                                PageInput::Pointer { target, .. } | PageInput::Wheel { target, .. },
                            ) => {
                                // UI 只持有裁剪过的投影。真实命中要尊重完整布局的变换与滚动。
                                if *target != Some(guest.document.dom().document) {
                                    *target = None;
                                }
                            }
                            _ => {}
                        }
                        let zoom = display.lock().unwrap_or_else(PoisonError::into_inner).zoom;
                        zoom.enter(&mut job);
                        let flush = matches!(job, Job::Flush);
                        let result = job.apply(guest);
                        if flush {
                            verve::js_profile::flush();
                        }
                        let finished = timing.map(|_| std::time::Instant::now());
                        send(ToHost::Reply(serial, result));
                        if let (Some((action, queued)), Some(start), Some(end)) =
                            (timing, started, finished)
                            && (action != "eval" || queued.elapsed().as_millis() >= 8)
                        {
                            eprintln!(
                                "[tab-job] pid={} serial={serial} action={action} queue_us={} apply_us={} reply_us={}",
                                std::process::id(),
                                start.duration_since(queued).as_micros(),
                                end.duration_since(start).as_micros(),
                                end.elapsed().as_micros(),
                            );
                        }
                    });
                }
            }
        }
    }

    fn present(
        &self,
        signal: mpsc::Receiver<()>,
        glyphs: Option<&dyn GlyphRaster>,
        mut inspector: Option<Inspector>,
        rgba_tiles: bool,
    ) -> io::Result<()> {
        let mut encoder = Encoder::default();
        if rgba_tiles {
            encoder.use_rgba_tiles();
        }
        let mut hidden = false;
        while signal.recv().is_ok() {
            let token = self.capture.swap(0, Ordering::AcqRel);
            if token != 0 {
                let inspector = inspector
                    .as_ref()
                    .ok_or_else(|| invalid("capture outside check mode"))?;
                emit(ToHost::Screenshot(inspector.capture(token, glyphs)?))?;
            }
            let (mut events, view, display) = {
                let page = self.page.lock().unwrap_or_else(PoisonError::into_inner);
                if let Health::Dead(reason) = page.health() {
                    return Err(io::Error::other(reason));
                }
                // 读出帧槽前不能让新的可见性命令生效，否则会误丢恢复后的首帧。
                let display = self.display.lock().unwrap_or_else(PoisonError::into_inner);
                let view = self.credit.take(display.visible, || {
                    page.take_view()
                        .filter(|view| view.applied >= display.generation_start)
                });
                (page.take_events(), view, *display)
            };
            // 同一轮提交与标题要一起交给宿主，不能在两者之间唤醒窗口。
            // 事件独立于帧额度，隐藏页的冻结回执也不能等待绘制。
            display.zoom.leave(&mut events);
            emit_events(events)?;
            if !display.visible && !hidden {
                encoder.reset();
                encoder.trim_paint_caches(glyphs);
                emit(ToHost::Hidden)?;
            }
            hidden = !display.visible;
            if let Some(view) = view {
                if let Some(inspector) = &mut inspector {
                    let timings = verve::timing::enabled() || verve_layout::trace::enabled();
                    emit(ToHost::Observed(inspector.observe(view, timings)?))?;
                } else {
                    encoder.set_zoom(display.zoom);
                    let frame = encoder.encode(view, glyphs, display.dark)?;
                    emit(ToHost::Frame(frame.into_packet()))?;
                }
            }
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn make_guest(
    config: PageConfig,
    profile: Arc<profile::Client>,
    network: Option<Arc<network::Client>>,
    dialogs: Arc<Dialogs>,
    ext_calls: Arc<extensions::ExtensionCalls>,
    initial_extensions: Option<crate::extensions::InitialExtensions>,
    lookup_proxy: bool,
    #[cfg(feature = "devtools")] diagnostics: Arc<AtomicBool>,
) -> WebPageGuest {
    let partition = config.cookies.partition();
    let shared = network.is_some();
    let mut runtime = sandbox_runtime(
        network.map(|transport| transport as Arc<dyn verve::transport::Transport>),
        (lookup_proxy && !shared)
            .then(crate::proxy::detect)
            .flatten(),
    );
    if lookup_proxy && shared {
        // 共享 HTTP 已在宿主选路。仅在本地套接字（如 WebSocket）首次需要时探测。
        runtime.set_proxy_detector(crate::proxy::detect);
    }
    // 当存在已启用的 DNR 扩展规则时，将拦截评估交由宿主 `net/renderer/intercept.rs` 统一仲裁，
    // 以便扩展的本地 surrogate 重定向优先于内置 Protection 拦截生效。
    let defer_filter_to_host = shared
        && initial_extensions
            .as_ref()
            .is_some_and(|init| init.has_active_dnr);
    if !defer_filter_to_host {
        runtime.set_request_filter(Some(profile.clone()));
    }
    let cookies: Box<dyn verve_dom::CookieBackend> = if shared {
        // HTTP Cookie 由宿主按请求附加，只有 document.cookie 可走脚本接口。
        Box::new((*profile).clone())
    } else {
        eprintln!("verve renderer: shared network disabled, using temporary cookies");
        runtime.set_cookie_jar(Some(Arc::new(config.cookies.clone())));
        Box::new(config.cookies.clone())
    };
    #[cfg(feature = "devtools")]
    runtime.set_console_sink(Some(Box::new(move |level, message, position| {
        if diagnostics.load(Ordering::Acquire) {
            use verve::Level;
            send(ToHost::Console {
                level: match level {
                    Level::Log => 0,
                    Level::Info => 1,
                    Level::Warn => 2,
                    Level::Error => 3,
                    Level::Debug => 4,
                },
                message: message.to_owned(),
                position: position.map(|p| (p.file.clone(), p.line, p.column)),
            });
        }
    })));
    #[cfg(windows)]
    let media = media::deferred();
    #[cfg(not(windows))]
    let media = verve_page::default_media_backend();
    let ext_loader = initial_extensions
        .as_ref()
        .and_then(|init| init.extension_page.as_ref())
        .map(|page| {
            ext_calls.set_vfs_extension(page.extension_id.clone());
            if !page.is_sandboxed {
                ext_calls
                    .set_privileged_extension(page.extension_id.clone(), page.ui_locale.clone());
            }
            crate::extensions::BrowserExtensions::remote_dom_loader(
                page.extension_id.clone(),
                Arc::clone(&ext_calls) as Arc<dyn verve_extensions::RemoteVfsClient>,
            )
        });
    let remote_ext_apis = super::super::extensions::RemoteExtensionApis {
        content: Arc::clone(&ext_calls) as Arc<dyn verve_extensions::ContentIpcClient>,
        vfs: Arc::clone(&ext_calls) as Arc<dyn verve_extensions::RemoteVfsClient>,
        host: Arc::clone(&ext_calls) as Arc<dyn verve_extensions::ExtensionHost>,
        dnr: ext_calls as Arc<dyn verve_extensions::RemoteDnrClient>,
    };
    let mut guest = WebPageGuest::install_with_extensions(
        config,
        media,
        partition,
        runtime,
        Box::new((*profile).clone()),
        cookies,
        ext_loader,
        Some(remote_ext_apis),
        initial_extensions,
    );
    guest
        .document
        .set_dialog_handler(move |request| dialogs.ask(request));
    guest.lifecycle.release_hidden_early = true;
    guest
}

pub(super) fn run(
    id: u64,
    generation: u64,
    fonts: impl FnOnce() -> Result<super::Fonts, String>,
) -> io::Result<()> {
    #[cfg(windows)]
    let mut reader = BufReader::with_capacity(PIPE_READ_CAPACITY, input_pipe()?);
    #[cfg(not(windows))]
    let mut reader = BufReader::new(io::stdin());
    let ToPage::Start(start) = wire::read::<ToPage>(&mut reader)? else {
        return Err(invalid("expected renderer startup"));
    };
    if (start.load.tab_id, start.generation) != (id, generation) {
        return Err(invalid("renderer identity mismatch"));
    }
    // 每份文档独占进程。限制单个进程的 T2 后台编译并发，避免每个标签
    // 都创建一整组编译线程和临时缓冲。热点判断与同步编译策略不变。
    #[cfg(all(feature = "jit", any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        let _ = verve::boa_engine::set_background_jit_worker_limit(std::num::NonZeroUsize::MIN);
    }
    if start.trace {
        super::trace::forward();
    }
    if !verve::set_default_languages(&start.languages) {
        return Err(invalid("page languages"));
    }
    let Start {
        mode,
        viewport,
        remote_fonts,
        timings,
        ..
    } = *start;
    let inspector = match mode {
        Mode::Check { capture_tab } => Some(Inspector::new(
            (viewport.0 as u32, viewport.1 as u32),
            capture_tab == Some(id),
        )),
        _ => None,
    };
    crate::locations::initialize(None)?;
    if timings {
        verve::timing::enable(|_| {});
        if inspector.is_some() {
            verve::timing::set_tick(crate::shell::frame::sample_startup);
        }
    }
    let (measurer, glyphs) = if (mode == Mode::Headless || inspector.is_some()) && !remote_fonts {
        let measurer: Arc<dyn verve_layout::TextMeasurer> =
            Arc::new(verve_layout::HeadlessMeasurer);
        (measurer, None)
    } else {
        let (measurer, glyphs) = fonts().map_err(io::Error::other)?;
        (measurer, Some(glyphs))
    };
    // 字体加载完成后立即启用统一内核态 OS 沙箱（macOS Seatbelt / Linux Landlock+seccomp-bpf / Windows 低完整性令牌），失败时 fail-closed。
    // 注：在 WebSocket 尚未迁入宿主网络代理前保留 outbound network，后续可直接收紧为 false。
    if let Err(err) = verve_page::memory::harden_page_renderer_sandbox(true) {
        eprintln!("verve renderer {id}/{generation} OS sandbox failed: {err}");
        return Err(err);
    }
    emit(ToHost::Ready {
        id,
        generation,
        pid: std::process::id(),
    })?;
    let (control, signal) = Control::spawn(*start, measurer)?;
    let input = Arc::clone(&control);
    thread::Builder::new()
        .name("renderer-control".into())
        .stack_size(2 * 1024 * 1024)
        .spawn(move || {
            // 输入端独立于脚本和绘制。父进程消失、断管或读取异常都不能留下孤儿。
            let status =
                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| input.read(reader)))
                {
                    Ok(Ok(())) => 0,
                    Ok(Err(error)) if error.kind() == io::ErrorKind::UnexpectedEof => 0,
                    Ok(Err(error)) => {
                        eprintln!("renderer input: {error}");
                        1
                    }
                    Err(_) => 1,
                };
            std::process::exit(status);
        })?;
    control.present(signal, glyphs.as_deref(), inspector, mode == Mode::Rune)
}

impl Control {
    fn spawn(
        start: Start,
        measurer: Arc<dyn verve_layout::TextMeasurer>,
    ) -> io::Result<(Arc<Self>, mpsc::Receiver<()>)> {
        let Start {
            load,
            viewport,
            scale,
            zoom,
            dark,
            visible,
            remote_fonts,
            network,
            lookup_proxy,
            rules,
            diagnostics,
            generation,
            initial_extensions,
            ..
        } = start;
        let initial_ext = if initial_extensions.0.is_empty() {
            None
        } else {
            verve_extensions::decode_bounded_ipc::<crate::extensions::InitialExtensions>(
                &initial_extensions.0,
            )
            .ok()
        };
        let calls = Arc::<Calls>::default();
        let dialogs = Arc::<Dialogs>::default();
        let ext_calls = Arc::<extensions::ExtensionCalls>::default();
        let caller = Arc::clone(&calls);
        let profile = profile::Client::new(
            Arc::new(move |request| caller.request(request)),
            Arc::new(|request| send(ToHost::Profile(0, request))),
        );
        profile.receive(rules)?;
        let net = network::Client::new(Arc::new(|request| send(ToHost::Network(request))));
        let diagnostics = Arc::new(AtomicBool::new(diagnostics));
        if !Zoom::valid(zoom) {
            return Err(invalid("invalid page zoom"));
        }
        let zoom = Zoom {
            factor: zoom,
            window: viewport,
            density: scale,
        };
        let config = PageConfig {
            viewport: zoom.viewport(),
            scale: zoom.scale(),
            dark,
            visible,
            measurer,
            remote_fonts,
            cookies: crate::cookies::BrowserCookies::new(),
            frame_waker: None,
            live_videos: None,
        };
        let (tx, signal) = mpsc::sync_channel(1);
        let wake: verve::Waker = Arc::new(move || {
            let _ = tx.try_send(());
        });
        let client = Arc::clone(&profile);
        let dialog_client = Arc::clone(&dialogs);
        let ext_client = Arc::clone(&ext_calls);
        let transport = network.then(|| Arc::clone(&net));
        #[cfg(feature = "devtools")]
        let diag = Arc::clone(&diagnostics);
        let changed = Arc::clone(&wake);
        let page = Isolate::spawn(
            load.options(generation),
            move || {
                make_guest(
                    config,
                    client,
                    transport,
                    dialog_client,
                    ext_client,
                    initial_ext,
                    lookup_proxy,
                    #[cfg(feature = "devtools")]
                    diag,
                )
            },
            move || changed(),
        )?;
        let poker = page.poker();
        page.send(move |guest, _| {
            guest.attach_waker(poker);
            guest.diag_tab_id = load.tab_id;
            load.run(guest);
        });
        let control = Arc::new(Self {
            page: Mutex::new(page),
            wake,
            calls,
            dialogs,
            ext_calls,
            profile,
            net,
            diagnostics,
            display: Arc::new(Mutex::new(Presentation {
                visible,
                generation_start: 1,
                dark,
                zoom,
            })),
            credit: FrameCredit::new(),
            capture: AtomicU64::new(0),
        });
        Ok((control, signal))
    }
}

#[cfg(test)]
mod tests {
    use super::FrameCredit;

    #[cfg(windows)]
    #[test]
    fn cached_chunk_and_end_fit_one_pipe_read() {
        use super::{BufReader, PIPE_READ_CAPACITY, ToPage, network, wire};
        use std::io::Read;

        struct Pipe<'a>(&'a [u8], usize);
        impl Read for Pipe<'_> {
            fn read(&mut self, data: &mut [u8]) -> std::io::Result<usize> {
                self.1 += 1;
                self.0.read(data)
            }
        }
        let data = vec![0xab; 64 * 1024];
        let chunk = ToPage::Network(network::Response::Chunk(u64::MAX, data.clone()));
        let mut packet = wire::encode_queued(&chunk).unwrap();
        packet.extend(wire::encode(&ToPage::Network(network::Response::End(u64::MAX))).unwrap());
        let mut reader = BufReader::with_capacity(PIPE_READ_CAPACITY, Pipe(&packet, 0));
        let ToPage::Network(network::Response::Chunk(id, bytes)) = wire::read(&mut reader).unwrap()
        else {
            panic!("expected cached network chunk");
        };
        assert_eq!(id, u64::MAX);
        assert_eq!(bytes, data);
        assert!(matches!(
            wire::read(&mut reader).unwrap(),
            ToPage::Network(network::Response::End(u64::MAX))
        ));
        assert_eq!(reader.get_ref().1, 1);
    }

    #[cfg(windows)]
    #[test]
    fn binary_pipe_preserves_bytes_and_packet_boundaries() {
        use super::{BufReader, ToHost, ToPage, emit, input_pipe, network, wire};
        use std::process::{Command, Stdio};

        // 只在子测试进程安装专用端点，覆盖换行、NUL 和非 UTF-8 字节。
        const MARKER: &str = "verve-binary-pipe-child";
        if std::env::args_os().any(|arg| arg == MARKER) {
            let mut input =
                BufReader::with_capacity(super::PIPE_READ_CAPACITY, input_pipe().unwrap());
            let ToPage::Network(network::Response::Chunk(id, bytes)) =
                wire::read(&mut input).unwrap()
            else {
                panic!("expected network chunk");
            };
            assert_eq!(id, 10);
            emit(ToHost::Hidden).unwrap();
            emit(ToHost::Screenshot(bytes)).unwrap();
            return;
        }
        let (_, module) = module_path!().split_once("::").unwrap();
        let test = format!("{module}::binary_pipe_preserves_bytes_and_packet_boundaries");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test, "--nocapture", "--skip", MARKER])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let bytes = (0..=255u8).collect::<Vec<_>>();
        wire::write(
            &mut child.stdin.take().unwrap(),
            &ToPage::Network(network::Response::Chunk(10, bytes.clone())),
        )
        .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        let mut expected = wire::encode(&ToHost::Hidden).unwrap();
        expected.extend(wire::encode(&ToHost::Screenshot(bytes)).unwrap());
        assert!(output.stdout.windows(expected.len()).any(|w| w == expected));
    }

    #[test]
    fn early_ack_needs_no_wake_and_empty_slots_spend_no_credit() {
        let credit = FrameCredit::new();
        assert_eq!(credit.take(true, || Some(1)), Some(1));
        assert!(!credit.consumed());
        assert_eq!(credit.take(true, || None::<u64>), None);
        assert_eq!(credit.take(true, || Some(2)), Some(2));
        assert!(!credit.consumed());
    }

    #[test]
    fn late_ack_wakes_once_and_keeps_the_newest_pending_view() {
        let credit = FrameCredit::new();
        assert_eq!(credit.take(true, || Some(1)), Some(1));
        let mut slot = None;
        for version in 2..=8 {
            slot = Some(version);
            assert_eq!(credit.take(true, || slot.take()), None);
            assert_eq!(slot, Some(version));
        }
        assert!(credit.consumed());
        assert!(!credit.consumed());
        assert_eq!(credit.take(true, || slot.take()), Some(8));
    }

    #[test]
    fn hiding_discards_the_slot_but_restore_still_respects_the_old_ack() {
        for ack_before_restore in [false, true] {
            let credit = FrameCredit::new();
            assert_eq!(credit.take(true, || Some(1)), Some(1));
            let mut slot = Some(2);
            assert_eq!(credit.take(true, || slot.take()), None);
            assert_eq!(credit.take(false, || slot.take()), None);
            assert!(slot.is_none());
            slot = Some(3);
            if ack_before_restore {
                assert!(!credit.consumed());
            } else {
                assert_eq!(credit.take(true, || slot.take()), None);
                assert!(credit.consumed());
            }
            assert_eq!(credit.take(true, || slot.take()), Some(3));
        }
    }
}

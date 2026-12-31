//! 文档线程仍然运行 RendererGuest。读线程可在 JS 等待 sendSync 或同步
//! 网络请求时投递回复。绘制线程只处理最新快照，不阻塞输入或宿主。

use std::fs::File;
use std::io::{self, BufReader};
use std::process::ExitCode;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use verve_browser::page_guest::process::frame::{Encoder, FramePacket};
use verve_browser::page_guest::process::zoom::Zoom;
use verve_browser::paint::screenshot::GlyphRaster;
use verve_layout::TextMeasurer;

use super::{
    Boot, Command, Event, MAX_EVENTS, ROLE, Role, Transfer, invalid, pipe, ports::Ports, start,
    thread,
};
use crate::hub::{Hub, lock};
use crate::msg::{ContentsId, FromRenderer, RendererView, SyncReply, ToRenderer, ToRendererInput};
use crate::renderer_guest::{TRACE_RESUME, trace_resume};

type Fonts = (Arc<dyn TextMeasurer>, Arc<dyn GlyphRaster>);

/// 必须在启动应用、GPUI 和 Node 模式之前分派，不把命令行作为配置来源。
pub fn worker_entry(fonts: impl FnOnce() -> Fonts) -> Option<ExitCode> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(ROLE.as_ref()) {
        return None;
    }
    if args.next().is_some() {
        return Some(ExitCode::FAILURE);
    }
    Some(
        match verve_page::memory::limit_renderer_process().and_then(|()| run(fonts)) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                crate::log::stderr!("electron renderer: {error}");
                ExitCode::FAILURE
            }
        },
    )
}

#[derive(Clone)]
struct Output(Arc<Mutex<File>>);

impl Output {
    fn send(&self, event: Event) {
        let mut writer = lock(&self.0);
        let sent = match &event {
            Event::InputDone | Event::Hidden(_) | Event::Frame(FramePacket::Repeat { .. }) => {
                pipe::write_short(&mut *writer, &event)
            }
            _ => pipe::write(&mut *writer, &event),
        };
        if let Err(error) = sent {
            // 宿主可能已经先退出。此时控制线程会从 EOF 开始收尾。
            if error.kind() == io::ErrorKind::BrokenPipe {
                return;
            }
            crate::log::stderr!("electron renderer write: {error}");
            std::process::exit(1);
        }
    }
}

#[derive(Clone, Copy)]
struct Display {
    applied: u64,
    dark: bool,
    zoom: Zoom,
}

impl Display {
    /// 超出 Chromium 范围的比例按最近的边界绘制。
    fn set_factor(&mut self, factor: f64) {
        if factor > 0. {
            self.zoom.factor = factor.clamp(0.25, 5.) as f32;
        }
    }
}

struct Pending {
    view: Option<RendererView>,
    published: Option<Instant>,
    display: Display,
    trim: bool,
}

pub(in crate::hub) struct Worker {
    pub(in crate::hub) generation: u64,
    output: Output,
    ports: Ports,
    sync: Mutex<Option<SyncReply>>,
    display: Mutex<Display>,
    pending: Mutex<Pending>,
    trace_frames: bool,
    background_throttling: bool,
    credit: verve_page::FrameCredit,
    retired: Mutex<Option<mpsc::Sender<()>>>,
    wake: mpsc::SyncSender<()>,
}

impl Worker {
    pub(in crate::hub) fn wake(&self) {
        // 已经有待绘制的快照时，让 RendererSlot 合并更新。
        let _ = self.wake.try_send(());
    }

    pub(in crate::hub) fn retirement_signal(&self) -> Option<mpsc::Sender<()>> {
        lock(&self.retired).take()
    }

    pub(in crate::hub) fn publish(&self, mut view: RendererView) {
        let published = self.trace_frames.then(Instant::now);
        // 缩放、主题和输入编号都取文档生成此帧时的值。
        let display = *lock(&self.display);
        view.applied = display.applied;
        let mut pending = lock(&self.pending);
        pending.display = display;
        pending.published = published;
        crate::hub::renderers::store_view(&mut pending.view, view);
    }

    pub(in crate::hub) fn events(&self, events: Vec<FromRenderer>) {
        let mut batch = Vec::new();
        let zoom = lock(&self.display).zoom;
        for mut value in events {
            if let FromRenderer::ContextMenu(params) = &mut value {
                params.x *= zoom.factor;
                params.y *= zoom.factor;
            }
            match value {
                FromRenderer::Gone { .. } => std::process::exit(1),
                FromRenderer::SendSync {
                    channel,
                    args,
                    reply,
                } => {
                    if !batch.is_empty() {
                        self.output.send(Event::Batch(std::mem::take(&mut batch)));
                    }
                    // 本文档只有一个 JS 线程，且 sendSync 在收到答复前不会再发起调用。
                    assert!(lock(&self.sync).replace(reply).is_none());
                    self.output.send(Event::Sync { channel, args });
                }
                _ => {
                    let ports = match &mut value {
                        FromRenderer::Post { ports, .. } => self
                            .ports
                            .export(std::mem::take(ports))
                            .expect("cannot export renderer ports"),
                        _ => Vec::new(),
                    };
                    batch.push(Transfer { value, ports });
                    if batch.len() == MAX_EVENTS {
                        self.output.send(Event::Batch(std::mem::take(&mut batch)));
                    }
                }
            }
        }
        if !batch.is_empty() {
            self.output.send(Event::Batch(batch));
        }
    }

    fn apply(
        &self,
        hub: &Arc<Hub>,
        contents: ContentsId,
        transfer: Transfer<ToRenderer>,
    ) -> io::Result<()> {
        let Transfer { mut value, ports } = transfer;
        if let ToRenderer::Post { ports: ends, .. } = &mut value {
            *ends = self.ports.import(ports)?;
        } else if !ports.is_empty() {
            return Err(invalid("unexpected application ports"));
        }
        if let ToRenderer::ExecuteJavaScript { call, .. } = &value
            && *TRACE_RESUME
        {
            trace_resume(contents, format_args!("stage=script_received call={call}"));
        }
        if let ToRenderer::SetZoomFactor(factor) = value {
            let app = Arc::clone(hub);
            hub.on_renderer(contents, move |guest| {
                let worker = app.worker().expect("worker role");
                let zoom = {
                    let mut display = lock(&worker.display);
                    display.set_factor(factor);
                    display.zoom
                };
                // 窗口还没报告尺寸时，随后的第一个视口会带上这个比例。
                if zoom.is_valid() {
                    guest.input(zoom.input());
                }
            });
        }
        // 保留同步 XHR 的 Lane 分流。子进程永不负责导航换代。
        if hub.to_renderer(contents, value) {
            return Err(invalid("multiple documents on one renderer connection"));
        }
        Ok(())
    }

    fn read(
        &self,
        hub: &Arc<Hub>,
        contents: ContentsId,
        mut reader: BufReader<File>,
        answers: mpsc::SyncSender<start::Answer>,
    ) -> io::Result<()> {
        loop {
            match pipe::read(&mut reader)? {
                Command::Session(answer) => answers
                    .try_send(answer)
                    .map_err(|_| invalid("unexpected renderer session reply"))?,
                Command::Port(packet) => self.ports.receive(packet)?,
                Command::FrameConsumed => {
                    if self.credit.consumed() {
                        self.wake();
                    }
                }
                Command::Sync(value) => {
                    let reply = lock(&self.sync)
                        .take()
                        .ok_or_else(|| invalid("unexpected synchronous reply"))?;
                    if let Some(value) = value {
                        reply.send(value);
                    }
                }
                Command::Apply(transfer) => {
                    self.apply(hub, contents, *transfer)?;
                }
                Command::Input {
                    serial,
                    person,
                    input,
                } => {
                    if let ToRendererInput::Visibility(visible) = &*input
                        && *TRACE_RESUME
                    {
                        trace_resume(
                            contents,
                            format_args!(
                                "stage=visibility_received visible={visible} serial={serial}"
                            ),
                        );
                    }
                    let app = Arc::clone(hub);
                    hub.on_renderer(contents, move |guest| {
                        let worker = app.worker().expect("worker role");
                        let mut input = *input;
                        // 投影只含可见节点，命中仍按完整文档的布局计算。
                        match &mut input {
                            ToRendererInput::Pointer { target, .. }
                            | ToRendererInput::Wheel { target, .. } => *target = None,
                            ToRendererInput::Viewport {
                                width,
                                height,
                                scale,
                            } => {
                                let mut display = lock(&worker.display);
                                // 窗口可以小到只剩标题栏，页面仍至少有一个像素可画。
                                display.zoom.window = (width.max(1.), height.max(1.));
                                display.zoom.density = *scale;
                                input = display.zoom.input();
                            }
                            ToRendererInput::ColorScheme { dark } => {
                                lock(&worker.display).dark = *dark
                            }
                            ToRendererInput::Visibility(drawn) if worker.background_throttling => {
                                // 静态文档隐藏时可能不发布任何帧。单独唤醒绘制线程，
                                // 若在消费前又显示则撤销清理，不改变原有发布与确认时序。
                                lock(&worker.pending).trim = !*drawn;
                                if !*drawn {
                                    worker.wake();
                                }
                            }
                            _ => {}
                        }
                        let zoom = lock(&worker.display).zoom;
                        zoom.enter_input(&mut input);
                        guest.input(input);
                        lock(&worker.display).applied = serial;
                        if person {
                            worker.output.send(Event::InputDone);
                        }
                    });
                }
            }
        }
    }
}

fn maybe_harden_electron_sandbox(
    contents: ContentsId,
    generation: u64,
    prefs: &crate::msg::WebPreferences,
    mut ro_paths: Vec<std::path::PathBuf>,
    rw_paths: Vec<std::path::PathBuf>,
) -> io::Result<()> {
    let enabled = prefs.sandbox
        && !prefs.node_integration
        && !prefs.node_integration_in_worker
        && !prefs.node_integration_in_sub_frames
        && !matches!(
            std::env::var_os("VERVE_ELECTRON_SANDBOX")
                .map(|v| v.to_string_lossy().trim().to_ascii_lowercase())
                .as_deref(),
            Some("0" | "false" | "off" | "no")
        );
    if !enabled {
        return Ok(());
    }
    if let Some(preload) = &prefs.preload {
        let dir = preload
            .parent()
            .map_or_else(|| preload.clone(), std::path::PathBuf::from);
        if !dir.as_os_str().is_empty() && !ro_paths.contains(&dir) {
            ro_paths.push(dir);
        }
    }
    verve_page::memory::harden_electron_renderer_sandbox(ro_paths, rw_paths, true).inspect_err(
        |err| {
            crate::log::stderr!(
                "electron renderer {contents}/{generation} OS sandbox failed: {err}"
            );
        },
    )
}

fn run(fonts: impl FnOnce() -> Fonts) -> io::Result<()> {
    let (input, output) = pipe::worker_stdio()?;
    let mut reader = BufReader::new(input);
    let Boot {
        start,
        contents,
        generation,
        prefs,
        graphical,
        frame_shm,
    } = pipe::read(&mut reader)?;
    let (ro_paths, rw_paths) = start.sandbox_paths();
    let hub = start.open()?;
    let glyphs = if graphical {
        let (measurer, glyphs) = fonts();
        hub.set_text_measurer(measurer);
        Some(glyphs)
    } else {
        None
    };
    // 在启用内核态 OS 沙箱前映射宿主帧共享内存；映射在沙箱内持续有效。
    let frame_shm = verve_page::shm::open_renderer_frame_shm(
        frame_shm.as_ref(),
        &format!("electron renderer {contents}/{generation}"),
    );
    maybe_harden_electron_sandbox(contents, generation, &prefs, ro_paths, rw_paths)?;
    let output = Output(Arc::new(Mutex::new(output)));
    let session = output.clone();
    let answers = start::connect(&hub, &prefs, move |query| {
        session.send(Event::Session(query));
        Ok(())
    });
    let relay = output.clone();
    let (wake, signal) = mpsc::sync_channel(1);
    let (retired, done) = mpsc::channel();
    let mut display = Display {
        applied: 0,
        dark: hub.dark(),
        zoom: Zoom {
            factor: 1.,
            window: (0., 0.),
            density: 1.,
        },
    };
    display.set_factor(prefs.zoom_factor);
    let worker = Worker {
        generation,
        ports: Ports::new(move |packet| relay.send(Event::Port(packet))),
        output: output.clone(),
        sync: Mutex::default(),
        display: Mutex::new(display),
        pending: Mutex::new(Pending {
            view: None,
            published: None,
            display,
            trim: false,
        }),
        trace_frames: pipe::frame_trace(),
        background_throttling: prefs.background_throttling,
        credit: verve_page::FrameCredit::new(),
        retired: Mutex::new(Some(retired)),
        wake,
    };
    hub.process
        .set(Role::Worker(Box::new(worker)))
        .map_err(|_| invalid("duplicate renderer configuration"))?;
    // 先保留第一条消息的位置。页面线程启动时可能立刻查询会话。
    let mut greeting = lock(&output.0);
    hub.create_renderer(contents, prefs);
    let control = Arc::clone(&hub);
    thread("electron-renderer-input", move || {
        run_control(control, contents, reader, answers, done);
    })?;

    pipe::write(&mut *greeting, &Event::Ready(std::process::id()))?;
    drop(greeting);

    paint_frames(
        hub.worker().expect("worker role"),
        signal,
        glyphs,
        frame_shm,
    )
}

fn run_control(
    control: Arc<Hub>,
    contents: ContentsId,
    reader: BufReader<File>,
    answers: mpsc::SyncSender<start::Answer>,
    done: mpsc::Receiver<()>,
) {
    // 即使文档在跑无限循环，宿主退出时也要随管道 EOF 退出。
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        control
            .worker()
            .expect("worker role")
            .read(&control, contents, reader, answers)
    }));
    std::process::exit(match result {
        Ok(Err(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
            // 中断旧脚本，再等 isolate 完成 shutdown 和析构。只有控制线程等待。
            if let Some(slot) = control.slot(contents) {
                crate::hub::renderers::stop(&slot);
            }
            lock(&control.worker().expect("worker role").sync).take();
            match done.recv_timeout(Duration::from_secs(4)) {
                Err(mpsc::RecvTimeoutError::Disconnected) => 0,
                _ => 1,
            }
        }
        Ok(Err(e)) => {
            crate::log::stderr!("electron renderer input: {e}");
            1
        }
        _ => 1,
    });
}

fn paint_frames(
    worker: &Worker,
    signal: mpsc::Receiver<()>,
    glyphs: Option<Arc<dyn GlyphRaster>>,
    mut frame_shm: Option<verve_page::shm::ShmChild>,
) -> io::Result<()> {
    let mut encoder = Encoder::transparent();
    let mut seq = 0_u64;
    while signal.recv().is_ok() {
        let (view, display, trim, published) = {
            let mut pending = lock(&worker.pending);
            let is_hidden = pending
                .view
                .as_ref()
                .is_some_and(|v| v.display_list.is_none());
            let view = if is_hidden {
                pending.view.take()
            } else {
                worker.credit.take(true, || pending.view.take())
            };
            (
                view,
                pending.display,
                std::mem::take(&mut pending.trim),
                pending.published.take(),
            )
        };
        if let Some(view) = view {
            if view.display_list.is_none() {
                worker.output.send(Event::Hidden(view.applied));
            } else {
                let started = published.map(|_| Instant::now());
                encoder.set_zoom(display.zoom);
                let mut frame = encoder.encode(view, glyphs.as_deref(), display.dark)?;
                if let Some(shm) = &mut frame_shm {
                    frame.externalize_to_shm(shm);
                }
                let event = Event::Frame(frame.into_packet());
                let repeat = matches!(&event, Event::Frame(FramePacket::Repeat { .. }));
                if let (Some(published), Some(started)) = (published, started) {
                    seq += 1;
                    let send_us = pipe::wall_us();
                    let sending = Instant::now();
                    worker.output.send(event);
                    let write_us = sending.elapsed().as_micros();
                    pipe::trace_line(format_args!(
                        "verve_electron_worker pid={} seq={seq} applied={} queue_us={} encode_us={} send_us={send_us} write_us={write_us} repeat={repeat}",
                        std::process::id(),
                        display.applied,
                        (started - published).as_micros(),
                        (sending - started).as_micros()
                    ));
                } else {
                    worker.output.send(event);
                }
            }
        }
        if trim {
            encoder.trim_paint_caches(glyphs.as_deref());
        }
    }
    Ok(())
}

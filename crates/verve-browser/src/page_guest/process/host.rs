//! 浏览器进程只持有本次文档的会话、最新可见帧和私有管道。
//! 收包线程同时负责等待与回收子进程，无轮询、无 UI 线程 wait。
mod queue;
mod receive;
#[cfg(windows)]
mod writer;

use std::io::{self, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use verve_page::PageView;

use super::super::job::{Complete, Job};
use super::super::{PageConfig, TabEvent, tab_session::Load};
use super::wire::{self, Start, ToHost, ToPage};
use super::{Mode, Observation, ROLE, Settings, frame::Decoder, invalid};
use crate::{cookies::renderer as profile, net::renderer as network};

type CaptureSender = mpsc::SyncSender<Vec<u8>>;

#[derive(Default)]
struct Incoming {
    frame: Option<PageView>,
    observed: Option<Observation>,
    dialog: Option<(u64, verve_dom::DialogRequest)>,
    visible: bool,
    visible_since: u64,
    events: Vec<TabEvent>,
    event_bytes: usize,
    file_bytes: usize,
}

struct Pipes {
    pid: u32,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

struct Connection {
    stopped: AtomicBool,
    child: Mutex<Option<Child>>,
    outgoing: queue::Queue,
    incoming: Mutex<Incoming>,
    capture: Mutex<Option<CaptureSender>>,
    wake: verve::Waker,
    #[cfg(feature = "devtools")]
    console: Mutex<std::sync::Weak<crate::diag::LocalConsole>>,
}

pub(in crate::page_guest) struct Polled {
    pub frame: Option<PageView>,
    pub events: Vec<TabEvent>,
    pub dialog: Option<(u64, verve_dom::DialogRequest)>,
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
        let link = Arc::new(Connection {
            stopped: AtomicBool::new(false),
            child: Mutex::default(),
            outgoing: queue::Queue::default(),
            incoming: Mutex::new(Incoming {
                visible: config.visible,
                ..Default::default()
            }),
            capture: Mutex::default(),
            wake,
            #[cfg(feature = "devtools")]
            console: Mutex::new(console),
        });
        let reader = Arc::clone(&link);
        let id = load.tab_id;
        let result = thread::Builder::new()
            .name(format!("tab-{id}-reader"))
            .stack_size(2 * 1024 * 1024)
            .spawn(move || {
                let guard = Reap(reader);
                if let Err(error) = guard.0.run(settings, generation, load, config)
                    && !guard.0.stopped.load(Ordering::Acquire)
                {
                    eprintln!("verve renderer {id}/{generation} disconnected: {error}");
                }
            });
        if let Err(error) = result {
            eprintln!("could not start renderer reader: {error}");
            link.stop();
        }
        Self {
            link,
            observation: None,
        }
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
                self.link.fail(error);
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
        })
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
        self.0.stop();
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
        {
            // 标记与终止放在同一临界区，避免回收线程抢先取走句柄或重复终止。
            let mut child = self.child.lock().unwrap_or_else(PoisonError::into_inner);
            if self.stopped.swap(true, Ordering::AcqRel) {
                return;
            }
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

    fn fail(&self, error: io::Error) {
        if !self.stopped.load(Ordering::Acquire) {
            eprintln!("verve renderer IPC: {error}");
            self.stop();
        }
    }

    fn send(&self, message: ToPage) {
        if let Err(error) = self.outgoing.send(message) {
            self.fail(error);
        }
    }

    fn launch(&self, settings: &Settings, id: u64, generation: u64) -> io::Result<Option<Pipes>> {
        if self.stopped.load(Ordering::Acquire) {
            return Ok(None);
        }
        let mut child = verve_page::memory::spawn_renderer(
            Command::new(&settings.executable)
                .arg(ROLE)
                .arg(format!("--tab-id={id}"))
                .arg(format!("--generation={generation}"))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit()),
        )?;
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
            *slot = Some(child);
        }
        Ok(Some(Pipes { pid, input, output }))
    }

    fn run(
        self: &Arc<Self>,
        settings: &Settings,
        generation: u64,
        load: Load,
        config: PageConfig,
    ) -> io::Result<()> {
        let id = load.tab_id;
        let Some(Pipes {
            pid,
            mut input,
            mut output,
        }) = self.launch(settings, id, generation)?
        else {
            return Ok(());
        };
        let url = load.url.clone();
        let zoom = load.zoom;
        let partition = config.cookies.partition();
        partition.set(&url);
        let tx = Arc::clone(self);
        let net = network::Server::new(
            partition.clone(),
            config.cookies.clone(),
            Arc::new(move |reply| tx.send(ToPage::Network(reply))),
        );
        let tx = Arc::clone(self);
        let mut profile = profile::Server::new(
            config.cookies,
            Arc::new(move |rules| tx.send(ToPage::Profile(0, rules))),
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
        };
        wire::write(&mut input, &ToPage::Start(Box::new(start)))?;
        match wire::read::<ToHost>(&mut output)? {
            ToHost::Ready {
                id: tab,
                generation: gen_id,
                pid: process,
            } if (tab, gen_id, process) == (id, generation, pid) => {}
            _ => return Err(invalid("invalid renderer handshake")),
        }
        crate::diag::emit_lifecycle(
            id,
            &url,
            "renderer_ready",
            &format!("pid={pid} generation={generation}"),
        );
        let tx = Arc::clone(self);
        #[cfg(windows)]
        writer::start(tx, input)?;
        #[cfg(not(windows))]
        thread::Builder::new()
            .name(format!("tab-{id}-writer"))
            .stack_size(2 * 1024 * 1024)
            .spawn(move || tx.write_packets(input))?;
        receive::Inbox::new(id, pid, settings.mode, url, partition, net, profile).read(self, output)
    }

    fn write_packets(self: Arc<Self>, mut input: ChildStdin) {
        while let Some(bytes) = self.outgoing.next() {
            if let Err(error) = input.write_all(&bytes) {
                self.fail(error);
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

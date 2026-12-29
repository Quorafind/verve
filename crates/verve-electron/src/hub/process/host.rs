//! 宿主只持有当前文档的句柄、输入队列与最新的页面投影。
//! UI 不等管道和脚本。正常关页由文档自行落盘，读线程在断管后回收。
use std::io::{self, BufReader};
use std::process::{Child, Command as Launch, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::time::{Duration, Instant};

use verve_browser::page_guest::process::frame::Decoder;

use super::{
    Boot, Command, Event, ROLE, Role, Transfer, invalid, pipe, ports::Ports, start, thread,
};
use crate::hub::{Hub, lock};
use crate::msg::{
    Cloned, ContentsId, FromRenderer, GoneReason, SessionId, SyncReply, ToRenderer,
    ToRendererInput, WebPreferences,
};
use crate::renderer_permissions::PagePermissions;

struct ChildHandle(Mutex<Option<Child>>);

impl ChildHandle {
    fn stop(&self) {
        if let Some(child) = lock(&self.0).as_mut() {
            let _ = child.kill();
        }
    }
}

impl Drop for ChildHandle {
    fn drop(&mut self) {
        // 启动读线程失败时也必须收回已经创建的子进程。
        if let Some(mut child) = lock(&self.0).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct Outgoing {
    queue: mpsc::SyncSender<Command>,
    child: Arc<ChildHandle>,
}

impl Outgoing {
    fn send(&self, cmd: Command) -> bool {
        if self.queue.try_send(cmd).is_err() {
            // 控制消息有顺序依赖。发生背压时不能静默跳过命令或无限积压。
            self.child.stop();
            return false;
        }
        true
    }
}

/// 主进程不等待同步 IPC。丢弃未回答的 event 时同样要唤醒等待的页面。
pub(crate) struct SyncReturn(Weak<Outgoing>);

impl std::fmt::Debug for SyncReturn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SyncReturn")
    }
}

impl SyncReturn {
    pub(crate) fn send(mut self, value: Cloned) -> bool {
        std::mem::take(&mut self.0)
            .upgrade()
            .is_some_and(|out| out.send(Command::Sync(Some(value))))
    }
}

impl Drop for SyncReturn {
    fn drop(&mut self) {
        if let Some(out) = self.0.upgrade() {
            out.send(Command::Sync(None));
        }
    }
}

pub(in crate::hub) struct Remote {
    pid: u32,
    out: Arc<Outgoing>,
    ports: Ports,
    serial: AtomicU64,
    closing: Arc<Mutex<Option<Instant>>>,
    exited: mpsc::Receiver<()>,
}

impl Remote {
    pub(in crate::hub) fn spawn(
        hub: &Arc<Hub>,
        contents: ContentsId,
        generation: u64,
        prefs: WebPreferences,
        previous: Option<mpsc::Receiver<()>>,
    ) -> io::Result<Self> {
        let Some(Role::Host {
            executable,
            graphical,
        }) = hub.process.get()
        else {
            return Err(invalid("missing renderer executable"));
        };
        let start = start::Start::capture(hub, &prefs)?;
        let session = hub.session_for(prefs.partition.as_deref()).id();
        let boot = Boot {
            start,
            contents,
            generation,
            prefs: prefs.clone(),
            graphical: *graphical,
        };
        let mut child = Launch::new(executable)
            .arg(ROLE)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let pid = child.id();
        let mut input = child.stdin.take().expect("piped renderer input");
        let output = child.stdout.take().expect("piped renderer output");
        let child = Arc::new(ChildHandle(Mutex::new(Some(child))));
        let (queue, commands) = mpsc::sync_channel(1024);
        let out = Arc::new(Outgoing {
            queue,
            child: Arc::clone(&child),
        });
        let sender = Arc::downgrade(&out);
        let ports = Ports::new(move |packet| {
            if let Some(out) = sender.upgrade() {
                out.send(Command::Port(packet));
            }
        });
        let closing = Arc::default();
        let reader = Reader {
            hub: Arc::downgrade(hub),
            contents,
            generation,
            session,
            prefs,
            pid,
            out: Arc::downgrade(&out),
            ports: ports.clone(),
            closing: Arc::clone(&closing),
        };
        let writer_child = Arc::downgrade(&child);
        let (ready, started) = mpsc::channel();
        let (finished, exited) = mpsc::channel();
        thread("electron-renderer-write", move || {
            // 新进程可并行启动，只有加载新文档必须等上一个进程释放存储。
            if let Some(previous) = previous
                && matches!(
                    previous.recv_timeout(Duration::from_secs(6)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                )
            {
                return;
            }
            let result = pipe::write(&mut input, &boot).and_then(|()| {
                started
                    .recv_timeout(Duration::from_secs(15))
                    .map_err(|_| invalid("renderer did not start"))?;
                for cmd in commands {
                    pipe::write(&mut input, &cmd)?;
                }
                // 释放最后一个发送端即正常退役。即使 JS 停滞也有独立控制线程接收 EOF。
                drop(input);
                if matches!(
                    started.recv_timeout(Duration::from_secs(5)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    return Err(invalid("renderer did not exit"));
                }
                Ok(())
            });
            if result.is_err()
                && let Some(child) = writer_child.upgrade()
            {
                child.stop();
            }
        })?;
        thread("electron-renderer-read", move || {
            let mut reason = GoneReason::LaunchFailed;
            let outcome = reader.receive(BufReader::new(output), &mut reason, &ready);
            if let Some(hub) = reader.hub.upgrade()
                && let Some(slot) = hub.slot(contents)
            {
                if let Err(error) = outcome
                    && slot.generation() == generation
                    && reader.out.strong_count() > 0
                {
                    crate::log::stderr!("electron: renderer {contents}/{generation}: {error}");
                }
                slot.disconnected(generation, reason);
            }
            child.stop();
            let reap = lock(&child.0).take();
            if let Some(mut process) = reap {
                let _ = process.wait();
            }
            drop(ready);
            drop(finished);
        })?;
        Ok(Self {
            pid,
            out,
            ports,
            serial: AtomicU64::new(0),
            closing,
            exited,
        })
    }

    pub(in crate::hub) fn abort(self) {
        self.out.child.stop();
    }

    pub(in crate::hub) fn retire(self) -> mpsc::Receiver<()> {
        self.exited
    }

    pub(in crate::hub) fn pid(&self) -> u32 {
        self.pid
    }

    pub(in crate::hub) fn input(&self, input: ToRendererInput, person: bool) -> u64 {
        let serial = self.serial.fetch_add(1, Ordering::Relaxed) + 1;
        if self.out.send(Command::Input {
            serial,
            person,
            input: Box::new(input),
        }) {
            serial
        } else {
            0
        }
    }

    pub(in crate::hub) fn apply(&self, mut value: ToRenderer) {
        if matches!(
            value,
            ToRenderer::BeforeUnload { .. } | ToRenderer::Unload { .. }
        ) {
            *lock(&self.closing) = Some(Instant::now());
        }
        let mut ports = Vec::new();
        if let ToRenderer::Post { ports: ends, .. } = &mut value {
            let Ok(ids) = self.ports.export(std::mem::take(ends)) else {
                self.out.child.stop();
                return;
            };
            ports = ids;
        }
        self.out
            .send(Command::Apply(Box::new(Transfer { value, ports })));
    }

    pub(in crate::hub) fn busy_for(&self) -> Option<Duration> {
        lock(&self.closing).map(|start| start.elapsed())
    }
}

struct Reader {
    hub: Weak<Hub>,
    contents: ContentsId,
    generation: u64,
    session: SessionId,
    prefs: WebPreferences,
    pid: u32,
    out: Weak<Outgoing>,
    ports: Ports,
    closing: Arc<Mutex<Option<Instant>>>,
}

impl Reader {
    fn receive(
        &self,
        mut stream: impl io::Read,
        reason: &mut GoneReason,
        ready: &mpsc::Sender<()>,
    ) -> io::Result<()> {
        if !matches!(pipe::read(&mut stream)?, Event::Ready(pid) if pid == self.pid) {
            return Err(invalid("wrong renderer pid"));
        }
        *reason = GoneReason::Crashed;
        ready.send(()).map_err(|_| invalid("writer stopped"))?;
        let mut decoder = Decoder::default();
        loop {
            let event = pipe::read(&mut stream)?;
            let Some(out) = self.out.upgrade() else {
                // 关页后仍需排空已在传输的内容，让文档正常退出。
                continue;
            };
            let Some(hub) = self.hub.upgrade() else {
                continue;
            };
            let Some(slot) = hub.slot(self.contents) else {
                continue;
            };
            if slot.generation() != self.generation {
                continue;
            }
            match event {
                Event::Ready(_) => return Err(invalid("duplicate renderer greeting")),
                Event::Frame(frame) => {
                    slot.received(self.generation, decoder.decode(*frame)?);
                    hub.wake();
                }
                Event::Hidden(applied) => {
                    slot.received(
                        self.generation,
                        crate::msg::RendererView {
                            applied,
                            update: None,
                            wants_frame: false,
                            gliding: Vec::new(),
                            ime_rect: None,
                            drop_effect: None,
                            display_list: None,
                            images: Default::default(),
                            videos: Default::default(),
                            open_select: None,
                        },
                    );
                    hub.wake();
                }
                Event::Session(query) => {
                    out.send(Command::Session(start::answer(&hub, &self.prefs, query)?));
                }
                Event::Port(packet) => self.ports.receive(packet)?,
                Event::InputDone => slot.finished_input(self.generation),
                Event::Sync { channel, args } => {
                    let reply = SyncReply::remote(SyncReturn(self.out.clone()));
                    hub.from_renderer(
                        self.contents,
                        self.generation,
                        FromRenderer::SendSync {
                            channel,
                            args,
                            reply,
                        },
                    );
                }
                Event::Batch(batch) => {
                    let events = batch
                        .into_iter()
                        .map(|transfer| self.accept(&hub, transfer))
                        .collect::<io::Result<Vec<_>>>()?;
                    let wake = events
                        .iter()
                        .any(|e| matches!(e, FromRenderer::Console { .. }))
                        && hub.any_devtools.load(Ordering::Relaxed);
                    hub.from_renderer_batch(self.contents, self.generation, events);
                    if wake {
                        hub.wake();
                    }
                }
            }
        }
    }

    fn accept(&self, hub: &Hub, transfer: Transfer<FromRenderer>) -> io::Result<FromRenderer> {
        let Transfer { mut value, ports } = transfer;
        if let FromRenderer::Post { ports: ends, .. } = &mut value {
            *ends = self.ports.import(ports)?;
        } else if !ports.is_empty() {
            return Err(invalid("unexpected renderer ports"));
        }
        match &value {
            FromRenderer::Gone { .. } | FromRenderer::SendSync { .. } => {
                return Err(invalid("unexpected renderer event"));
            }
            FromRenderer::Protocol { session, .. }
            | FromRenderer::Cookies { session, .. }
            | FromRenderer::Permission { session, .. }
            | FromRenderer::WebRequest { session, .. }
                if *session != self.session =>
            {
                return Err(invalid("wrong renderer session"));
            }
            FromRenderer::Permission { call, .. }
                if PagePermissions::ask_of(*call, self.generation).is_none() =>
            {
                return Err(invalid("wrong renderer permission generation"));
            }
            FromRenderer::WebRequest { stage, call, .. } => {
                if stage.blocks() != (*call != 0) {
                    return Err(invalid("invalid renderer request"));
                }
                hub.session_for(self.prefs.partition.as_deref())
                    .note_web_request();
            }
            FromRenderer::BeforeUnloadReply { .. } | FromRenderer::UnloadReply { .. } => {
                *lock(&self.closing) = None
            }
            _ => {}
        }
        Ok(value)
    }
}

//! 宿主只持有当前文档的句柄、输入队列与最新的页面投影。
//! UI 不等管道和脚本。正常关页由文档自行落盘，读线程在断管后回收。
use std::io::{self, BufReader};
use std::process::{Child, Command as Launch, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak, mpsc};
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

struct ChildHandle {
    process: Mutex<Option<Child>>,
    // 保留最早的主动干预，读线程在断管后的清理不能覆盖它。
    stop_request: OnceLock<&'static str>,
}

impl ChildHandle {
    fn new(process: Child) -> Self {
        Self {
            process: Mutex::new(Some(process)),
            stop_request: OnceLock::new(),
        }
    }

    fn stop(&self, source: &'static str) {
        if let Some(child) = lock(&self.process).as_mut()
            && !matches!(child.try_wait(), Ok(Some(_)))
        {
            let _ = self.stop_request.set(source);
            let _ = child.kill();
        }
    }

    fn source(&self) -> &'static str {
        self.stop_request.get().copied().unwrap_or("none")
    }

    fn status(&self) -> Option<ExitStatus> {
        lock(&self.process).as_mut()?.try_wait().ok().flatten()
    }

    fn reap(&self) -> io::Result<ExitStatus> {
        let mut child = lock(&self.process).take().expect("single renderer reader");
        if let Ok(Some(status)) = child.try_wait() {
            return Ok(status);
        }
        let _ = self.stop_request.set("reader_cleanup");
        let _ = child.kill();
        child.wait()
    }
}

fn native_exit(status: ExitStatus) -> String {
    // Windows 的异常码可能被标准库解释为负数，同时保留原始位模式。
    match status.code() {
        Some(code) => format!("{code} (0x{:08X})", code as u32),
        None => status.to_string(),
    }
}

impl Drop for ChildHandle {
    fn drop(&mut self) {
        // 启动读线程失败时也必须收回已经创建的子进程。
        if let Some(mut child) = lock(&self.process).take() {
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
        if let Err(error) = self.queue.try_send(cmd) {
            // 控制消息有顺序依赖。发生背压时不能静默跳过命令或无限积压。
            self.child.stop(match error {
                mpsc::TrySendError::Full(_) => "queue_full",
                mpsc::TrySendError::Disconnected(_) => "writer_disconnected",
            });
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
        let mut child = verve_page::memory::spawn_renderer(
            Launch::new(executable)
                .arg(ROLE)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit()),
        )?;
        let (frame_shm, frame_shm_desc) =
            verve_page::shm::create_renderer_frame_shm(&child).unzip();
        let boot = Boot {
            start,
            contents,
            generation,
            prefs: prefs.clone(),
            graphical: *graphical,
            frame_shm: frame_shm_desc,
        };
        let pid = child.id();
        let input = child.stdin.take().expect("piped renderer input");
        let output = child.stdout.take().expect("piped renderer output");
        let child = Arc::new(ChildHandle::new(child));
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
        let mut reader = Reader {
            hub: Arc::downgrade(hub),
            contents,
            generation,
            session,
            prefs,
            pid,
            out: Arc::downgrade(&out),
            ports: ports.clone(),
            closing: Arc::clone(&closing),
            frame_shm,
        };
        let writer_child = Arc::downgrade(&child);
        let (ready, started) = mpsc::channel();
        let (finished, exited) = mpsc::channel();
        thread("electron-renderer-write", move || {
            write_commands(input, boot, commands, previous, started, writer_child);
        })?;
        thread("electron-renderer-read", move || {
            reader.run(output, &child, &ready);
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
        self.out.child.stop("force_crash");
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
                self.out.child.stop("port_export");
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

fn write_commands(
    mut input: std::process::ChildStdin,
    boot: Boot,
    commands: mpsc::Receiver<Command>,
    previous: Option<mpsc::Receiver<()>>,
    started: mpsc::Receiver<()>,
    writer_child: Weak<ChildHandle>,
) {
    // 新进程可并行启动，只有加载新文档必须等上一个进程释放存储。
    if let Some(previous) = previous
        && matches!(
            previous.recv_timeout(Duration::from_secs(6)),
            Err(mpsc::RecvTimeoutError::Timeout)
        )
    {
        if let Some(child) = writer_child.upgrade() {
            let _ = child.stop_request.set("previous_timeout");
        }
        return;
    }
    let mut stage = "boot_write";
    let result = pipe::write(&mut input, &boot).and_then(|()| {
        stage = "greeting_wait";
        started
            .recv_timeout(Duration::from_secs(15))
            .map_err(|_| invalid("renderer did not start"))?;
        stage = "command_write";
        for cmd in commands {
            pipe::write(&mut input, &cmd)?;
        }
        // 释放最后一个发送端即正常退役。即使 JS 停滞也有独立控制线程接收 EOF。
        drop(input);
        stage = "exit_timeout";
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
        child.stop(stage);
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
    frame_shm: Option<verve_page::shm::ShmHost>,
}

impl Reader {
    fn run(
        &mut self,
        output: std::process::ChildStdout,
        child: &ChildHandle,
        ready: &mpsc::Sender<()>,
    ) {
        let (contents, generation, pid) = (self.contents, self.generation, self.pid);
        let mut reason = GoneReason::LaunchFailed;
        let outcome = self.receive(BufReader::new(output), &mut reason, ready);
        let mut pending_exit = false;
        if let Some(hub) = self.hub.upgrade()
            && let Some(slot) = hub.slot(contents)
        {
            if let Err(error) = outcome
                && slot.generation() == generation
                && self.out.strong_count() > 0
            {
                // 输出管道可能先于进程句柄关闭。仅异常断开时在独立读线程
                // 给原生退出状态一次短暂的到达机会，不在 UI 线程或持锁等待。
                let status = child.status().or_else(|| {
                    std::thread::sleep(Duration::from_millis(5));
                    child.status()
                });
                pending_exit = status.is_none();
                let native = status.map(native_exit).unwrap_or_else(|| "pending".into());
                pipe::trace_line(format_args!(
                    "electron: renderer {contents}/{generation}: {error} pid={pid} reason={reason:?} stop_request={} native_exit={native}",
                    child.source()
                ));
            }
            slot.disconnected(generation, reason);
        }
        let result = child.reap();
        if pending_exit || result.is_err() {
            let native = result
                .map(native_exit)
                .unwrap_or_else(|e| format!("wait_failed({e})"));
            pipe::trace_line(format_args!(
                "electron: renderer {contents}/{generation} reaped pid={pid} stop_request={} native_exit={native}",
                child.source()
            ));
        }
    }

    fn receive(
        &mut self,
        mut stream: impl io::Read,
        reason: &mut GoneReason,
        ready: &mpsc::Sender<()>,
    ) -> io::Result<()> {
        if !matches!(pipe::read(&mut stream)?, Event::Ready(pid) if pid == self.pid) {
            return Err(invalid("wrong renderer pid"));
        }
        if let Some(shm) = &mut self.frame_shm {
            shm.unlink();
        }
        *reason = GoneReason::Crashed;
        ready.send(()).map_err(|_| invalid("writer stopped"))?;
        let mut decoder = Decoder::default();
        let trace_frames = pipe::frame_trace();
        let mut seq = 0_u64;
        loop {
            let event = pipe::read(&mut stream)?;
            let received = (trace_frames && matches!(&event, Event::Frame(_)))
                .then(|| (pipe::wall_us(), Instant::now()));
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
                    // 增量必须逐帧解码，解码完成后立即归还帧额度以便渲染器复用 SHM。
                    let view = decoder.receive_with_shm(frame, self.frame_shm.as_ref())?;
                    out.send(Command::FrameConsumed);
                    let decoded = received.map(|_| Instant::now());
                    let wake = slot.received(self.generation, view);
                    if wake {
                        hub.wake();
                    }
                    if let (Some((recv_us, started)), Some(decoded)) = (received, decoded) {
                        seq += 1;
                        let notify_us = decoded.elapsed().as_micros();
                        pipe::trace_line(format_args!(
                            "verve_electron_host pid={} seq={seq} recv_us={recv_us} decode_us={} notify_us={notify_us} wake={wake}",
                            self.pid,
                            (decoded - started).as_micros()
                        ));
                    }
                }
                Event::Hidden(applied) => {
                    if slot.received(self.generation, decoder.hidden_view(applied)) {
                        hub.wake();
                    }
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
                Event::Batch(batch) => self.receive_batch(&hub, batch)?,
            }
        }
    }

    fn receive_batch(&self, hub: &Hub, batch: Vec<Transfer<FromRenderer>>) -> io::Result<()> {
        let events = batch
            .into_iter()
            .map(|transfer| self.accept(hub, transfer))
            .collect::<io::Result<Vec<_>>>()?;
        let wake = events
            .iter()
            .any(|e| matches!(e, FromRenderer::Console { .. }))
            && hub.any_devtools.load(Ordering::Relaxed);
        hub.from_renderer_batch(self.contents, self.generation, events);
        if wake {
            hub.wake();
        }
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_exit_and_first_stop_request_survive_cleanup() {
        // 正常退出和阻塞两个子测试进程，均不启动 UI 或页面。
        const EXIT: &str = "renderer-test-exit-37";
        const BLOCK: &str = "renderer-test-block";
        if std::env::args_os().any(|arg| arg == EXIT) {
            std::process::exit(37);
        }
        if std::env::args_os().any(|arg| arg == BLOCK) {
            use std::io::Read;
            let _ = io::stdin().read_exact(&mut [0]);
            return;
        }
        let (_, module) = module_path!().split_once("::").unwrap();
        let test = format!("{module}::native_exit_and_first_stop_request_survive_cleanup");
        let spawn = |marker: &str| {
            Launch::new(std::env::current_exe().unwrap())
                .args(["--exact", &test, "--skip", marker])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap()
        };
        let natural = ChildHandle::new(spawn(EXIT));
        let started = Instant::now();
        while natural.status().is_none() {
            assert!(started.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(1));
        }
        natural.stop("command_write");
        assert_eq!(native_exit(natural.reap().unwrap()), "37 (0x00000025)");
        assert_eq!(natural.source(), "none");

        let child = Arc::new(ChildHandle::new(spawn(BLOCK)));
        let (queue, _receiver) = mpsc::sync_channel(0);
        let out = Outgoing {
            queue,
            child: Arc::clone(&child),
        };
        assert!(!out.send(Command::Sync(None)));
        child.stop("force_crash");
        assert!(!child.reap().unwrap().success());
        assert_eq!(child.source(), "queue_full");
    }

    #[cfg(windows)]
    #[test]
    fn windows_exception_preserves_the_native_bits() {
        use std::os::windows::process::ExitStatusExt;

        assert_eq!(
            native_exit(ExitStatus::from_raw(0xC000_0005)),
            "-1073741819 (0xC0000005)"
        );
    }
}

//! 每个已开启持久化的 Profile 独占一个后台写入器。信号队列只留一个槽，
//! 持续写入时每 500ms 取一份最新快照，退出屏障不等待定时器。

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use verve::origin::OriginValue;

use super::lock;
use super::store::Store;
use crate::cookies::brokers::IdbStore;
use crate::cookies::{Area, Areas, Entries, WebStorageArea, persistable_origin};

const INTERVAL: Duration = Duration::from_millis(500);

enum Command {
    Dirty,
    Flush(mpsc::Sender<io::Result<()>>),
    /// 删除已保存的文件并停止。
    Discard(mpsc::Sender<io::Result<()>>),
    Stop,
}

/// 页面变更的通知。存储区域只持有它，不持有写入器，否则最后一个区域可能在自己的
/// 锁内等待写入器退出。
#[derive(Default)]
struct Signal {
    dirty: AtomicBool,
    commands: Mutex<Option<SyncSender<Command>>>,
}

impl Signal {
    fn changed(&self) {
        // 若队列中的 Flush 占据唯一槽位，Flush 也会消费这个脏标记。
        if let Some(commands) = &*lock(&self.commands)
            && !self.dirty.swap(true, Ordering::AcqRel)
        {
            let _ = commands.try_send(Command::Dirty);
        }
    }
}

#[derive(Default)]
struct Notifications {
    wake: Option<async_channel::Sender<()>>,
    error: Option<String>,
}

fn report(notifications: &Mutex<Notifications>, error: &io::Error) {
    let wake = {
        let mut notifications = lock(notifications);
        notifications.error = Some(format!("Profile not saved · {error}"));
        notifications.wake.clone()
    };
    if let Some(wake) = wake {
        let _ = wake.try_send(());
    }
}

/// 一个 Profile 的保存开关，由它的所有标签共用。可以在使用中开启和关闭。
#[derive(Default)]
pub(in crate::cookies) struct Saver {
    signal: Arc<Signal>,
    notifications: Arc<Mutex<Notifications>>,
    writer: Mutex<Option<Writer>>,
}

impl Saver {
    /// 新建的区域总是带上通知，稍后开启保存时不必逐个补上。
    pub(in crate::cookies) fn area(&self, origin: &OriginValue) -> Area {
        let mut area = WebStorageArea::default();
        if persistable_origin(origin) {
            self.watch(&mut area);
        }
        Arc::new(Mutex::new(area))
    }

    fn watch(&self, area: &mut WebStorageArea) {
        let signal = Arc::clone(&self.signal);
        area.on_change(Arc::new(move || signal.changed()));
    }

    pub(in crate::cookies) fn changed(&self) {
        self.signal.changed();
    }

    pub(super) fn is_running(&self) -> bool {
        lock(&self.writer).is_some()
    }

    /// 读入已保存的数据并开始保存。内存中已有的登录状态优先于文件里的旧值。
    pub(super) fn start(
        &self,
        directory: &Path,
        identity: &[u8; 16],
        entries: &Arc<Mutex<Entries>>,
        areas: &Areas,
        idb: &IdbStore,
    ) -> io::Result<()> {
        let mut writer = lock(&self.writer);
        if writer.is_some() {
            return Ok(());
        }
        let (store, saved, local, saved_idb) = Store::open(directory, identity)?;
        lock(entries).restore(saved);
        self.restore(local, areas);
        idb.restore(saved_idb);
        let (commands, incoming) = mpsc::sync_channel(1);
        let thread = {
            let (entries, areas, idb) = (Arc::clone(entries), Arc::clone(areas), idb.clone());
            let signal = Arc::clone(&self.signal);
            let notifications = Arc::clone(&self.notifications);
            thread::Builder::new()
                .name("verve-profile-save".into())
                .spawn(move || run(incoming, store, entries, areas, idb, signal, notifications))?
        };
        self.signal.dirty.store(false, Ordering::Release);
        *lock(&self.signal.commands) = Some(commands.clone());
        *writer = Some(Writer {
            commands,
            thread: Some(thread),
        });
        Ok(())
    }

    fn restore(&self, local: HashMap<OriginValue, WebStorageArea>, areas: &Areas) {
        let mut areas = lock(areas);
        for (origin, mut saved) in local {
            self.watch(&mut saved);
            // 打开的页面持有同一个区域，只能替换内容，不能换成另一个区域。
            let area = areas.entry(origin).or_default();
            let mut area = lock(area);
            if area.items().is_empty() {
                *area = saved;
            }
        }
    }

    pub(super) fn flush(&self) -> io::Result<()> {
        let commands = lock(&self.writer).as_ref().map(|w| w.commands.clone());
        commands.map_or(Ok(()), |commands| ask(&commands, Command::Flush))
    }

    /// 停止保存并删除文件。返回之前没有开启时为 `None`。
    pub(super) fn discard(&self) -> Option<io::Result<()>> {
        let writer = lock(&self.writer).take()?;
        *lock(&self.signal.commands) = None;
        Some(ask(&writer.commands, Command::Discard))
    }

    pub(super) fn set_wake(&self, wake: async_channel::Sender<()>) {
        // Little 转入主窗口后，旧队列可能已无人接收。接管窗口也要看到尚未消费的错误。
        let (_old, pending) = {
            let mut notifications = lock(&self.notifications);
            (
                notifications.wake.replace(wake.clone()),
                notifications.error.is_some(),
            )
        };
        if pending {
            let _ = wake.try_send(());
        }
    }

    pub(super) fn error(&self) -> Option<String> {
        lock(&self.notifications).error.take()
    }
}

fn ask(
    commands: &SyncSender<Command>,
    command: impl FnOnce(mpsc::Sender<io::Result<()>>) -> Command,
) -> io::Result<()> {
    let (tx, rx) = mpsc::channel();
    let stopped = || io::Error::new(io::ErrorKind::BrokenPipe, "Profile writer stopped");
    commands.send(command(tx)).map_err(|_| stopped())?;
    rx.recv().map_err(|_| stopped())?
}

struct Writer {
    commands: SyncSender<Command>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Writer {
    fn drop(&mut self) {
        if let Some(thread) = self.thread.take() {
            let _ = self.commands.send(Command::Stop);
            if thread.join().is_err() {
                eprintln!("verve-browser: profile writer stopped unexpectedly");
            }
        }
    }
}

fn run(
    incoming: Receiver<Command>,
    mut store: Store,
    entries: Arc<Mutex<Entries>>,
    areas: Areas,
    idb: IdbStore,
    signal: Arc<Signal>,
    notifications: Arc<Mutex<Notifications>>,
) {
    let mut retry = false;
    while let Ok(mut command) = incoming.recv() {
        if matches!(command, Command::Dirty)
            && let Ok(next) = incoming.recv_timeout(INTERVAL)
        {
            command = next;
        }
        if let Command::Discard(reply) = command {
            let _ = reply.send(store.discard());
            break;
        }
        let result = if signal.dirty.swap(false, Ordering::AcqRel) || retry {
            store.save(&entries, &areas, &idb)
        } else {
            Ok(())
        };
        retry = result.is_err();
        if let Err(e) = &result {
            report(&notifications, e);
        }
        match command {
            Command::Flush(reply) => {
                let _ = reply.send(result);
            }
            Command::Stop => {
                if let Err(e) = result {
                    eprintln!("verve-browser: failed to save profile · {e}");
                }
                break;
            }
            Command::Dirty | Command::Discard(_) => {}
        }
    }
}

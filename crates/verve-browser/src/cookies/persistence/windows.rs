//! 每个已开启持久化的 Profile 独占一个后台写入器。信号队列只留一个槽，
//! 持续写入时每 500ms 取一份最新快照，退出屏障不等待定时器。

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use super::BrowserCookies;
use crate::cookies::{Area, Areas, Entries, WebStorageArea};

mod dpapi;
mod store;
#[cfg(test)]
mod tests;

use store::Store;

const INTERVAL: Duration = Duration::from_millis(500);

enum Command {
    Dirty,
    Flush(mpsc::Sender<io::Result<()>>),
    Stop,
}

#[derive(Default)]
struct Status {
    dirty: AtomicBool,
    notifications: Mutex<Notifications>,
}

#[derive(Default)]
struct Notifications {
    wake: Option<async_channel::Sender<()>>,
    error: Option<String>,
}

impl Status {
    fn notifications(&self) -> std::sync::MutexGuard<'_, Notifications> {
        self.notifications.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn report(&self, error: &io::Error) {
        let wake = {
            let mut notifications = self.notifications();
            notifications.error = Some(format!("Profile not saved · {error}"));
            notifications.wake.clone()
        };
        if let Some(wake) = wake {
            let _ = wake.try_send(());
        }
    }
}

pub(in crate::cookies) struct Writer {
    commands: SyncSender<Command>,
    notify: Arc<dyn Fn() + Send + Sync>,
    status: Arc<Status>,
    thread: Option<JoinHandle<()>>,
}

impl Writer {
    pub(super) fn open(directory: &Path, identity: &[u8; 16]) -> io::Result<BrowserCookies> {
        let (store, entries, local) = Store::open(directory, identity)?;
        let (commands, incoming) = mpsc::sync_channel(1);
        let (entries, areas) = (Arc::new(Mutex::new(entries)), Areas::default());
        let tx = commands.clone();
        let status = Arc::new(Status::default());
        let state = status.clone();
        // 回调只持有信号发送端，避免区域与写入器相互引用，阻止关闭。
        let mut writer = Self {
            commands,
            notify: Arc::new(move || {
                // 若队列中的 Flush 占据唯一槽位，Flush 也会消费这个脏标记。
                if !state.dirty.swap(true, Ordering::AcqRel) {
                    let _ = tx.try_send(Command::Dirty);
                }
            }),
            status: status.clone(),
            thread: None,
        };
        {
            let mut map = areas.lock().unwrap_or_else(|e| e.into_inner());
            for (origin, area) in local {
                map.insert(origin, writer.area(area));
            }
        }
        let profile = BrowserCookies {
            entries: entries.clone(),
            local: areas.clone(),
            ..BrowserCookies::new()
        };
        writer.thread = Some(
            thread::Builder::new()
                .name("verve-profile-save".into())
                .spawn(move || run(incoming, store, entries, areas, status))?,
        );
        Ok(BrowserCookies {
            persistence: Some(Arc::new(writer)),
            ..profile
        })
    }

    pub(in crate::cookies) fn area(&self, mut area: WebStorageArea) -> Area {
        area.on_change(self.notify.clone());
        Arc::new(Mutex::new(area))
    }

    pub(in crate::cookies) fn changed(&self) {
        (self.notify)();
    }

    pub(super) fn flush(&self) -> io::Result<()> {
        let (tx, rx) = mpsc::channel();
        let stopped = || io::Error::new(io::ErrorKind::BrokenPipe, "Profile writer stopped");
        self.commands
            .send(Command::Flush(tx))
            .map_err(|_| stopped())?;
        rx.recv().map_err(|_| stopped())?
    }

    pub(super) fn set_wake(&self, wake: async_channel::Sender<()>) {
        // Little 转入主窗口后，旧队列可能已无人接收。接管窗口也要看到尚未消费的错误。
        let (_old, pending) = {
            let mut notifications = self.status.notifications();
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
        self.status.notifications().error.take()
    }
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
    status: Arc<Status>,
) {
    let mut retry = false;
    while let Ok(mut command) = incoming.recv() {
        if matches!(command, Command::Dirty)
            && let Ok(next) = incoming.recv_timeout(INTERVAL)
        {
            command = next;
        }
        let result = if status.dirty.swap(false, Ordering::AcqRel) || retry {
            store.save(&entries, &areas)
        } else {
            Ok(())
        };
        retry = result.is_err();
        if let Err(e) = &result {
            status.report(e);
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
            Command::Dirty => {}
        }
    }
}

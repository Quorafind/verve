//! 每个窗口顺序写入，检索通过同一队列中的屏障再交给读取线程。
//! 这样刚打开历史面板时能看见先前的访问，慢检索也不会延迟保存后续访问。

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use async_channel::{Receiver, Sender, TrySendError};

use super::{HistoryPage, SnapshotFrame, Timeline, Visit};

/// 窗口从 `pump` 排空的通知。普通记录只在失败时通知。
#[derive(Debug)]
pub enum TimelineEvent {
    Page {
        request: u64,
        result: io::Result<HistoryPage>,
    },
    Saved(io::Result<Visit>),
    WriteError(io::Error),
}

struct Query {
    request: u64,
    profile: u64,
    query: String,
    snapshots_only: bool,
    before: Option<u64>,
    limit: usize,
}

enum Job {
    Append(Visit),
    Snapshot(Visit, Box<SnapshotFrame>),
    Search(Query),
    Clear(u64, mpsc::Sender<io::Result<()>>),
}

#[derive(Clone)]
struct Replies {
    events: Sender<TimelineEvent>,
    wake: Sender<()>,
}

impl Replies {
    fn send(&self, event: TimelineEvent) {
        if self.events.try_send(event).is_ok() {
            // 窗口可能已有一次唤醒排队，或正在退出。
            let _ = self.wake.try_send(());
        }
    }
}

/// 后台日志和截图工作线程。销毁时取消检索，等待所有已经入队的写入完成。
pub struct TimelineWorker {
    timeline: Timeline,
    jobs: Sender<Job>,
    events: Receiver<TimelineEvent>,
    latest: Arc<AtomicU64>,
    saving: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl TimelineWorker {
    /// `root` 为浏览器数据目录，`wake_tx` 与页面消息共用同一窗口的唤醒通道。
    pub fn new(root: PathBuf, wake_tx: Sender<()>) -> io::Result<Self> {
        Self::start(Timeline::new(root), wake_tx)
    }

    /// 直接使用用户选择的历史与快照根目录，两类数据只访问各自目录。
    pub fn with_dirs(
        history: PathBuf,
        snapshots: PathBuf,
        wake_tx: Sender<()>,
    ) -> io::Result<Self> {
        Self::start(Timeline::with_dirs(history, snapshots), wake_tx)
    }

    fn start(timeline: Timeline, wake_tx: Sender<()>) -> io::Result<Self> {
        let (tx, events) = async_channel::unbounded();
        let replies = Replies {
            events: tx,
            wake: wake_tx,
        };
        let (jobs, incoming) = async_channel::bounded(1024);
        let (queries, searches) = async_channel::unbounded();
        let latest = Arc::new(AtomicU64::new(0));
        let saving = Arc::new(AtomicBool::new(false));
        let reader = {
            let latest = latest.clone();
            let replies = replies.clone();
            let store = timeline.clone();
            thread::Builder::new()
                .name("history-search".into())
                .spawn(move || read_queries(store, searches, replies, latest))?
        };
        let writer = {
            let saving = saving.clone();
            let store = timeline.clone();
            thread::Builder::new()
                .name("history-write".into())
                .spawn(move || write_visits(store, incoming, queries, replies, saving))?
        };
        Ok(Self {
            timeline,
            jobs,
            events,
            latest,
            saving,
            threads: vec![writer, reader],
        })
    }

    /// 在第一次读写前为该编号关联持久身份，读写线程和窗口回看路径共用此绑定。
    pub fn bind_profile(&self, profile: u64, identity: [u8; 16]) -> io::Result<()> {
        self.timeline.bind_profile(profile, identity)
    }

    /// 记录一次访问，不等待磁盘。
    pub fn append(&self, visit: Visit) -> io::Result<()> {
        if visit.is_recordable() {
            self.enqueue(Job::Append(visit))?;
        }
        Ok(())
    }

    /// 每个窗口最多保留一个待保存的整帧，避免快速连按快捷键积压大图。
    pub fn save_snapshot(&self, visit: Visit, frame: SnapshotFrame) -> io::Result<()> {
        if self.saving.swap(true, Ordering::AcqRel) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "A snapshot is already being saved",
            ));
        }
        let result = self.enqueue(Job::Snapshot(visit, Box::new(frame)));
        if result.is_err() {
            self.saving.store(false, Ordering::Release);
        }
        result
    }

    /// 返回请求序号。新查询会取消同一窗口尚未完成的旧查询。
    pub fn search(
        &self,
        profile: u64,
        query: &str,
        snapshots_only: bool,
        before: Option<u64>,
        limit: usize,
    ) -> io::Result<u64> {
        let request = self.latest.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        self.enqueue(Job::Search(Query {
            request,
            profile,
            query: query.to_owned(),
            snapshots_only,
            before,
            limit,
        }))?;
        Ok(request)
    }

    /// 删除访问记录，包括此前已经入队的。结果从返回的通道读取，不要在界面线程等待。
    pub fn clear(&self, profile: u64) -> io::Result<mpsc::Receiver<io::Result<()>>> {
        let (reply, result) = mpsc::channel();
        self.enqueue(Job::Clear(profile, reply))?;
        Ok(result)
    }

    /// 得到下一个后台通知，不阻塞渲染线程。
    pub fn try_recv(&self) -> Option<TimelineEvent> {
        self.events.try_recv().ok()
    }

    /// 当前快照的离线 PNG 路径。
    pub fn snapshot_path(&self, visit: &Visit) -> io::Result<PathBuf> {
        self.timeline.snapshot_path(visit)
    }

    fn enqueue(&self, job: Job) -> io::Result<()> {
        self.jobs.try_send(job).map_err(|error| match error {
            TrySendError::Full(_) => {
                io::Error::new(io::ErrorKind::WouldBlock, "History queue is full")
            }
            TrySendError::Closed(_) => {
                io::Error::new(io::ErrorKind::BrokenPipe, "History writer stopped")
            }
        })
    }
}

impl Drop for TimelineWorker {
    fn drop(&mut self) {
        self.latest.fetch_add(1, Ordering::Release);
        self.jobs.close();
        for thread in self.threads.drain(..) {
            if thread.join().is_err() {
                eprintln!("verve-browser: history worker terminated unexpectedly");
            }
        }
    }
}

fn write_visits(
    store: Timeline,
    incoming: Receiver<Job>,
    queries: Sender<Query>,
    replies: Replies,
    saving: Arc<AtomicBool>,
) {
    while let Ok(job) = incoming.recv_blocking() {
        match job {
            Job::Append(visit) => {
                if let Err(error) = store.append(&visit) {
                    replies.send(TimelineEvent::WriteError(error));
                }
            }
            Job::Snapshot(visit, frame) => {
                let saved = store.save_snapshot(visit, *frame);
                saving.store(false, Ordering::Release);
                replies.send(TimelineEvent::Saved(saved));
            }
            Job::Clear(profile, reply) => {
                // 发起操作的页面可能已经关闭。
                let _ = reply.send(store.clear(profile));
            }
            Job::Search(query) => {
                let request = query.request;
                if queries.try_send(query).is_err() {
                    replies.send(TimelineEvent::Page {
                        request,
                        result: Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "History reader stopped",
                        )),
                    });
                }
            }
        }
    }
}

fn read_queries(
    store: Timeline,
    searches: Receiver<Query>,
    replies: Replies,
    latest: Arc<AtomicU64>,
) {
    while let Ok(query) = searches.recv_blocking() {
        let request = query.request;
        let cancelled = || latest.load(Ordering::Acquire) != request;
        if cancelled() {
            continue;
        }
        let result = store.scan(
            query.profile,
            &query.query,
            query.snapshots_only,
            query.before,
            query.limit,
            cancelled,
        );
        if !cancelled() {
            replies.send(TimelineEvent::Page { request, result });
        }
    }
}

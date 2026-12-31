//! 下载管理。整个进程共用一份列表，窗口只读取快照、提交动作并执行系统对话框。
//! 传输使用浏览器的网络服务和发起页面的 Profile。文件先写入同目录的未完成文件，
//! 收齐后才改为最终名称。

mod disk;
mod journal;
#[cfg(test)]
mod tests;
mod transfer;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use verve::browser_net::PageReferrer;

pub use disk::{default_folder, folder_label};
use journal::{Journal, Profile, Snapshot};

use crate::cookies::BrowserCookies;

/// 同时传输的数量。其余的按加入顺序等待，不抢占网页的连接。
const MAX_ACTIVE: usize = 6;
/// 已结束的记录只保留最近一批。
const KEEP_FINISHED: usize = 100;
/// 未经用户允许的下载最多占用的行数，避免脚本刷满列表。
const MAX_HELD: usize = 5;

/// 随工作区保存的下载偏好。修改后立即对新的下载生效，文件夹直接使用所选路径。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub folder: Option<String>,
    pub ask: bool,
}

impl Preferences {
    pub fn folder(&self) -> Option<PathBuf> {
        self.folder
            .as_ref()
            .map(PathBuf::from)
            .or_else(default_folder)
    }

    /// 工作区以 JSON 保存，不能表示的路径在选择时就拒绝，避免之后整份工作区无法写入。
    pub fn set_folder(&mut self, folder: Option<&Path>) -> Result<(), &'static str> {
        self.folder = match folder {
            None => None,
            Some(path) if !path.is_absolute() => return Err("Choose a folder on this computer"),
            Some(path) => Some(
                path.to_str()
                    .ok_or("This folder's name can't be saved. Choose another one.")?
                    .to_owned(),
            ),
        };
        Ok(())
    }
}

/// 网页自己生成的文件。脚本会在点击后立刻撤销 `blob:` 地址，内容须随请求一起交出。
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "renderer-process", derive(Serialize, Deserialize))]
pub struct PageFile {
    pub mime: String,
    #[cfg_attr(feature = "renderer-process", serde(with = "serde_bytes"))]
    pub bytes: Vec<u8>,
}

/// 单个文档一次最多交出的内容。更大的生成文件需要网页提供可以请求的地址。
pub const MAX_PAGE_FILE: usize = 64 * 1024 * 1024;

#[derive(Clone)]
pub struct Request {
    pub url: String,
    /// 链接的 `download` 属性，响应没有给出名称时使用。
    pub filename: Option<String>,
    pub file: Option<PageFile>,
    pub cookies: BrowserCookies,
    /// 发起下载的页面地址，用来识别从安全页面降级的传输。
    pub page: String,
    /// 决定请求带上的 `Referer`。有些网站只把图片发给自己的页面。
    pub referrer: Option<PageReferrer>,
    /// 用户操作直接触发，或页面第一次自行发起。
    pub allowed: bool,
}

// Cookie 句柄没有可比较的内容，其余字段足以区分两次请求。
impl PartialEq for Request {
    fn eq(&self, other: &Self) -> bool {
        (
            &self.url,
            &self.filename,
            &self.file,
            &self.page,
            &self.referrer,
            self.allowed,
        ) == (
            &other.url,
            &other.filename,
            &other.file,
            &other.page,
            &other.referrer,
            other.allowed,
        )
    }
}

impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Request")
            .field("url", &self.url)
            .field("filename", &self.filename)
            .field("bytes", &self.file.as_ref().map(|file| file.bytes.len()))
            .field("allowed", &self.allowed)
            .finish_non_exhaustive()
    }
}

/// 开始传输前需要用户确认的原因。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hold {
    Repeated,
    Insecure,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    Waiting,
    /// 响应已到达，等待用户选择保存位置。
    Choosing,
    Running,
    Paused,
    Done,
    Cancelled,
    Failed(String),
    Held(Hold),
}

impl State {
    /// 仍会占用网络或等待用户决定。
    pub fn is_open(&self) -> bool {
        matches!(
            self,
            Self::Waiting | Self::Choosing | Self::Running | Self::Paused | Self::Held(_)
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub id: u64,
    pub name: String,
    pub url: String,
    /// 完成后为文件的位置，传输中为将要使用的位置。
    pub path: Option<PathBuf>,
    pub received: u64,
    pub total: Option<u64>,
    /// 最近一秒的速度，单位为字节每秒。
    pub speed: u64,
    pub state: State,
    /// 来自上一次运行。窗口不再为它的原状态显示提示。
    pub restored: bool,
}

impl Item {
    pub fn progress(&self) -> Option<f32> {
        let total = self.total.filter(|total| *total > 0)?;
        Some((self.received as f64 / total as f64).min(1.) as f32)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Open(u64),
    Reveal(u64),
    CopyLink(u64),
    Pause(u64),
    /// 继续、重试，或允许被拦下的下载。
    Resume(u64),
    Cancel(u64),
    Remove(u64),
    Clear,
    Folder,
}

/// 只有窗口能完成的后续操作。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    None,
    Open(PathBuf),
    Reveal(PathBuf),
    Copy(String),
    Note(&'static str),
}

/// 询问保存位置时预填的文件夹和名称。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    pub id: u64,
    pub folder: PathBuf,
    pub name: String,
}

#[derive(Clone)]
enum Source {
    Web(BrowserCookies),
    Page(Arc<PageFile>),
    /// 网页交出的内容已经写入文件。
    Spent,
}

enum Signal {
    Net(transfer::Net),
    Chosen(PathBuf),
    /// 状态已改变，传输线程醒来后会发现自己的轮次过期。
    Stop,
}

struct Entry {
    item: Item,
    source: Source,
    page: String,
    referrer: Option<PageReferrer>,
    filename: Option<String>,
    prefs: Preferences,
    /// 用户在保存对话框中确认的完整路径，允许覆盖同名文件。
    target: Option<PathBuf>,
    part: Option<PathBuf>,
    /// 续传时交给 `If-Range` 的强校验值。
    validator: Option<String>,
    insecure_allowed: bool,
    asked: bool,
    /// 每次暂停、取消和重试都会换一轮，旧线程的写入从此无效。
    run: u64,
    signal: Option<mpsc::Sender<Signal>>,
    worker: Option<JoinHandle<()>>,
    /// 未完成文件中已确认落盘的长度。
    synced: u64,
    key: u64,
    /// 保存这条记录的 Profile 目录，内存模式没有。
    home: Option<PathBuf>,
}

impl Entry {
    /// 结束当前一轮。返回的线程仍可能在写最后一块，操作未完成文件前须等它退出。
    fn stop(&mut self) -> Option<JoinHandle<()>> {
        self.run += 1;
        self.item.speed = 0;
        if let Some(signal) = self.signal.take() {
            let _ = signal.send(Signal::Stop);
        }
        self.worker.take()
    }
}

#[derive(Default)]
struct Book {
    entries: Vec<Entry>,
    next: u64,
    last_key: u64,
}

impl Book {
    fn next_id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    /// 以创建时间为键，系统时间回拨或同一刻创建多条时仍保持递增。
    fn next_key(&mut self) -> u64 {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |age| age.as_nanos() as u64);
        self.last_key = now.max(self.last_key + 1);
        self.last_key
    }
}

type Wake = dyn Fn() + Send + Sync;

#[derive(Default)]
struct Shared {
    // 需要同时持有两把锁时，先取记录，再取列表。
    journal: Mutex<Journal>,
    book: Mutex<Book>,
    revision: AtomicU64,
    wakers: Mutex<Vec<Weak<Wake>>>,
}

impl Shared {
    fn book(&self) -> MutexGuard<'_, Book> {
        self.book.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn journal(&self) -> MutexGuard<'_, Journal> {
        self.journal.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 条目有变化。先写入记录，再通知窗口。
    fn changed(&self) {
        self.journal().save(|| Snapshot::of(&self.book().entries));
        self.notify();
    }

    /// 只有进度变化时不必写入记录。
    fn notify(&self) {
        self.revision.fetch_add(1, Ordering::Release);
        let mut wakers = self.wakers.lock().unwrap_or_else(PoisonError::into_inner);
        wakers.retain(|wake| {
            wake.upgrade().is_some_and(|wake| {
                wake();
                true
            })
        });
    }

    /// 仅在这一轮仍有效时修改条目。返回 `None` 表示线程应立即退出。
    fn edit<R>(&self, id: u64, run: u64, change: impl FnOnce(&mut Entry) -> R) -> Option<R> {
        let mut book = self.book();
        let entry = book
            .entries
            .iter_mut()
            .find(|e| e.item.id == id && e.run == run)?;
        Some(change(entry))
    }
}

/// 所有窗口共用的句柄，克隆后指向同一份列表。
#[derive(Clone, Default)]
pub struct Downloads(Arc<Shared>);

impl Downloads {
    /// 本进程的下载列表。关闭发起下载的窗口不会中断传输。
    pub fn shared() -> Self {
        static SHARED: OnceLock<Downloads> = OnceLock::new();
        SHARED.get_or_init(Self::default).clone()
    }

    /// 列表变化时唤醒窗口。窗口释放回调后自动取消登记。
    pub fn subscribe(&self, wake: &Arc<Wake>) {
        self.0
            .wakers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Arc::downgrade(wake));
    }

    pub fn revision(&self) -> u64 {
        self.0.revision.load(Ordering::Acquire)
    }

    /// 最近加入的排在最前。
    pub fn items(&self) -> Vec<Item> {
        let book = self.0.book();
        book.entries.iter().rev().map(|e| e.item.clone()).collect()
    }

    pub fn is_empty(&self) -> bool {
        self.0.book().entries.is_empty()
    }

    /// 载入 Profile 目录里的下载记录，之后使用 `cookies` 的下载也记到那里。
    pub fn open(
        &self,
        dir: &Path,
        cookies: &BrowserCookies,
        prefs: &Preferences,
    ) -> std::io::Result<()> {
        let restored = {
            let mut journal = self.0.journal();
            let next = || self.0.book().next_id();
            let restored = journal.open(dir, &Profile { cookies, prefs }, next)?;
            let mut book = self.0.book();
            let any = !restored.is_empty();
            // 上次的下载排在本次之前。
            book.entries.splice(0..0, restored);
            any
        };
        if restored {
            self.0.changed();
        }
        Ok(())
    }

    /// 记录无法写入时的说明，只取一次。
    pub fn take_trouble(&self) -> Option<String> {
        self.0.journal().take_trouble()
    }

    pub fn start(&self, request: Request, prefs: &Preferences) {
        let Request {
            url,
            filename,
            file,
            cookies,
            page,
            referrer,
            allowed,
        } = request;
        // `data:` 地址本身就是内容，解码后不再保留整段地址。
        let (url, file) = match url::Url::parse(&url) {
            Ok(parsed) if parsed.scheme() == "data" => {
                let file = verve::encoding::data_url(&parsed)
                    .map(|(mime, bytes)| PageFile { mime, bytes })
                    .ok();
                ("data:".to_owned(), file)
            }
            _ => (url, file),
        };
        let name = transfer::provisional_name(&url, filename.as_deref(), file.as_ref());
        let home = self.0.journal().home(&cookies);
        let mut book = self.0.book();
        if !allowed {
            let held = |e: &&Entry| e.item.state == State::Held(Hold::Repeated);
            let waiting = book.entries.iter().filter(held);
            if waiting.clone().count() >= MAX_HELD || waiting.clone().any(|e| e.item.url == url) {
                return;
            }
        }
        let (id, key) = (book.next_id(), book.next_key());
        book.entries.push(Entry {
            item: Item {
                id,
                name,
                url,
                path: None,
                received: 0,
                total: None,
                speed: 0,
                state: if allowed {
                    State::Waiting
                } else {
                    State::Held(Hold::Repeated)
                },
                restored: false,
            },
            source: match file {
                Some(file) => Source::Page(Arc::new(file)),
                None => Source::Web(cookies),
            },
            page,
            referrer,
            filename,
            prefs: prefs.clone(),
            target: None,
            part: None,
            validator: None,
            insecure_allowed: false,
            asked: false,
            run: 0,
            signal: None,
            worker: None,
            synced: 0,
            key,
            home: home.clone(),
        });
        // 每个 Profile 各自保留最近一批。
        let finished = |e: &Entry| e.home == home && !e.item.state.is_open();
        if book.entries.iter().filter(|e| finished(e)).count() > KEEP_FINISHED
            && let Some(oldest) = book.entries.iter().position(finished)
        {
            discard(book.entries.remove(oldest));
        }
        self.fill(&mut book);
        drop(book);
        self.0.changed();
    }

    /// 为等待中的条目启动传输，直到占满并发数。
    fn fill(&self, book: &mut Book) {
        let mut active = book.entries.iter().filter(|e| e.signal.is_some()).count();
        for entry in &mut book.entries {
            if active >= MAX_ACTIVE {
                return;
            }
            if entry.item.state != State::Waiting || entry.signal.is_some() {
                continue;
            }
            let (signal, inbox) = mpsc::channel();
            let previous = entry.worker.take();
            let job = transfer::Job::new(
                self.clone(),
                entry.item.id,
                entry.run,
                signal.clone(),
                inbox,
            );
            let spawned = thread::Builder::new()
                .name("verve-download".into())
                .spawn(move || {
                    // 上一轮可能还在写最后一块，两轮不能同时操作未完成文件。
                    if let Some(previous) = previous {
                        let _ = previous.join();
                    }
                    job.run();
                });
            match spawned {
                Ok(worker) => {
                    entry.signal = Some(signal);
                    entry.worker = Some(worker);
                    active += 1;
                }
                Err(error) => entry.item.state = State::Failed(error.to_string()),
            }
        }
    }

    /// 传输线程结束时让出名额。
    fn release(&self, id: u64, run: u64) {
        self.0.edit(id, run, |entry| {
            entry.signal = None;
            entry.item.speed = 0;
        });
        let mut book = self.0.book();
        self.fill(&mut book);
        drop(book);
        self.0.changed();
    }

    /// 取走一个尚未询问的保存位置。每个问题只交给一个窗口。
    pub fn question(&self) -> Option<Question> {
        let mut book = self.0.book();
        let entry = book
            .entries
            .iter_mut()
            .find(|e| e.item.state == State::Choosing && !e.asked)?;
        entry.asked = true;
        let folder = entry.prefs.folder().unwrap_or_default();
        Some(Question {
            id: entry.item.id,
            folder,
            name: entry.item.name.clone(),
        })
    }

    /// 回答 [`Self::question`]。没有选择位置时取消这次下载。
    pub fn answer(&self, id: u64, path: Option<PathBuf>) {
        let Some(path) = path else {
            self.perform(Action::Cancel(id));
            return;
        };
        let mut book = self.0.book();
        if let Some(entry) = book.entries.iter_mut().find(|e| e.item.id == id)
            && entry.item.state == State::Choosing
            && let Some(signal) = &entry.signal
        {
            let _ = signal.send(Signal::Chosen(path));
        }
    }

    pub fn perform(&self, action: Action) -> Effect {
        let mut book = self.0.book();
        let effect = match action {
            Action::Clear => {
                let (open, finished) = std::mem::take(&mut book.entries)
                    .into_iter()
                    .partition(|e| e.item.state.is_open());
                book.entries = open;
                let finished: Vec<Entry> = finished;
                finished.into_iter().for_each(discard);
                Effect::None
            }
            Action::Folder => return Effect::None,
            Action::Open(id)
            | Action::Reveal(id)
            | Action::CopyLink(id)
            | Action::Pause(id)
            | Action::Resume(id)
            | Action::Cancel(id)
            | Action::Remove(id) => {
                let Some(index) = book.entries.iter().position(|e| e.item.id == id) else {
                    return Effect::None;
                };
                if action == Action::Remove(id) {
                    discard(book.entries.remove(index));
                    Effect::None
                } else {
                    book.entries[index].perform(action)
                }
            }
        };
        self.fill(&mut book);
        drop(book);
        self.0.changed();
        effect
    }

    /// 退出前停止传输。下次可以续传的未完成文件会保留，其余的不留在用户的文件夹里。
    pub fn shut_down(&self) {
        self.0.journal().close();
        let mut entries = std::mem::take(&mut self.0.book().entries);
        let deadline = Instant::now() + Duration::from_secs(1);
        for entry in &mut entries {
            let worker = entry.stop();
            while worker.as_ref().is_some_and(|w| !w.is_finished()) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            if entry.home.is_some() && entry.is_resumable() {
                if worker.is_none_or(|w| w.is_finished()) {
                    entry.synced = entry.part.as_deref().map_or(0, disk::flush);
                }
            } else if let Some(part) = entry.part.take() {
                let _ = std::fs::remove_file(part);
            }
        }
        self.0.journal().finish(Snapshot::of(&entries));
    }
}

impl Entry {
    fn perform(&mut self, action: Action) -> Effect {
        let state = &self.item.state;
        match action {
            Action::Open(_) | Action::Reveal(_) => {
                let Some(path) = self.item.path.clone().filter(|_| *state == State::Done) else {
                    return Effect::None;
                };
                if !path.exists() {
                    return Effect::Note("This file was moved or deleted.");
                }
                return if matches!(action, Action::Open(_)) {
                    Effect::Open(path)
                } else {
                    Effect::Reveal(path)
                };
            }
            Action::CopyLink(_) if matches!(self.source, Source::Web(_)) => {
                return Effect::Copy(self.item.url.clone());
            }
            Action::Pause(_) if matches!(state, State::Waiting | State::Running) => {
                self.worker = self.stop();
                self.item.state = State::Paused;
            }
            Action::Resume(_)
                if matches!(
                    state,
                    State::Paused | State::Cancelled | State::Failed(_) | State::Held(_)
                ) =>
            {
                self.insecure_allowed |= *state == State::Held(Hold::Insecure);
                self.asked = false;
                self.item.state = State::Waiting;
            }
            Action::Cancel(_) if state.is_open() => {
                let worker = self.stop();
                self.item.state = State::Cancelled;
                self.item.received = 0;
                self.item.path = None;
                self.target = None;
                self.validator = None;
                self.synced = 0;
                self.worker = clean_up(worker, self.part.take());
            }
            _ => {}
        }
        Effect::None
    }
}

/// 移出列表。已完成的文件不受影响，未完成的部分一并删除。
fn discard(mut entry: Entry) {
    let worker = entry.stop();
    clean_up(worker, entry.part.take());
}

/// 等旧线程退出后再删除它的文件，不让界面线程等待磁盘。
fn clean_up(worker: Option<JoinHandle<()>>, part: Option<PathBuf>) -> Option<JoinHandle<()>> {
    let Some(part) = part else {
        return worker;
    };
    thread::Builder::new()
        .name("verve-download-cleanup".into())
        .spawn(move || {
            if let Some(worker) = worker {
                let _ = worker.join();
            }
            let _ = std::fs::remove_file(part);
        })
        .ok()
}

//! 单个下载的传输线程。每次修改条目前都核对轮次，暂停或取消后不会再写回旧状态。

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use url::Url;
use verve::browser_net::NetError;

use super::{Downloads, Entry, Hold, PageFile, Signal, Source, State, disk};
use crate::cookies::BrowserCookies;
use crate::error_page::Problem;
use crate::net::host::{Event, Fetch};
use crate::shell::components::file_name;

const MAX_REDIRECTS: usize = 20;
/// 已取得部分内容后，连接中断时自动续传的次数。每次有新进展都会重新计数。
const RETRIES: u32 = 4;
/// 提前请求的数据块，每块最多 64 KB。写盘跟不上时不会在内存中堆积。
const WINDOW: usize = 16;
/// 每收到这么多内容落盘一次。意外断电后最多重新下载这一段。
const SYNC: u64 = 64 * 1024 * 1024;
/// 进度最多每秒通知窗口十次。
const REPORT: Duration = Duration::from_millis(100);

/// 请求编号随事件传递，上一跳重定向或上一次连接的事件会被忽略。
pub(super) type Net = (u64, Event);

enum Stop {
    /// 条目已换到下一轮或被移除。
    Stale,
    Hold(Hold),
    Failed(String),
    /// 连接中断，已写入的部分仍然有效。
    Lost(String),
    /// 服务器上的文件已改变，已写入的部分作废。
    Restart,
}

type Outcome<T> = Result<T, Stop>;

pub(super) struct Job {
    downloads: Downloads,
    id: u64,
    run: u64,
    signal: Sender<Signal>,
    inbox: Receiver<Signal>,
    /// 等待用户选择位置时收到的网络事件。
    early: RefCell<VecDeque<Net>>,
}

struct Head {
    status: u16,
    headers: Vec<(String, String)>,
    url: Url,
}

impl Head {
    fn get(&self, name: &str) -> &str {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map_or("", |(_, value)| value.trim())
    }

    /// `Content-Range: bytes 起点-终点/总长`。
    fn range(&self) -> Option<(u64, Option<u64>)> {
        let (range, total) = self
            .get("content-range")
            .strip_prefix("bytes ")?
            .split_once('/')?;
        let (start, _) = range.split_once('-')?;
        Some((start.trim().parse().ok()?, total.trim().parse().ok()))
    }

    /// 续传只接受强校验值。弱 ETag 只保证内容等价，不保证逐字节相同。
    fn validator(&self) -> Option<String> {
        if self.get("accept-ranges").eq_ignore_ascii_case("none") {
            return None;
        }
        [self.get("etag"), self.get("last-modified")]
            .into_iter()
            .find(|value| !value.is_empty() && !value.starts_with("W/"))
            .map(str::to_owned)
    }
}

fn last_segment(url: &Url) -> Option<&str> {
    matches!(url.scheme(), "http" | "https")
        .then(|| url.path_segments()?.next_back())
        .flatten()
}

/// 收到响应头之前在列表中显示的名称。
pub(super) fn provisional_name(url: &str, given: Option<&str>, file: Option<&PageFile>) -> String {
    let url = Url::parse(url).ok();
    let mime = file.map_or("", |file| essence(&file.mime));
    file_name::suggest("", given, url.as_ref().and_then(last_segment), mime)
}

fn essence(mime: &str) -> &str {
    mime.split(';').next().unwrap_or("").trim()
}

fn loopback(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(name)) => name == "localhost" || name.ends_with(".localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

fn describe(code: &str) -> String {
    match NetError::from_node_code(code).code {
        // 没有更具体的原因时，下载总是中途断开的。
        -2 => Problem::of(-101),
        _ => Problem::of_node_code(code),
    }
    .summary
    .to_owned()
}

fn disk_error(error: &io::Error) -> Stop {
    Stop::Failed(match error.kind() {
        io::ErrorKind::StorageFull => "There isn't enough disk space".to_owned(),
        io::ErrorKind::WouldBlock => "Another Verve window is saving this file".to_owned(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => {
            "Verve isn't allowed to save in this folder".to_owned()
        }
        _ => format!("Couldn't save the file · {error}"),
    })
}

struct Output {
    file: File,
    received: u64,
    /// 已确认落盘的长度。
    synced: u64,
    /// 上次通知窗口的时间和当时的字节数。
    reported: (Instant, u64),
    mark: (Instant, u64),
    speed: u64,
}

impl Output {
    fn new(file: File, received: u64) -> Self {
        let now = Instant::now();
        Self {
            file,
            received,
            synced: received,
            reported: (now, received),
            mark: (now, received),
            speed: 0,
        }
    }

    fn write(&mut self, job: &Job, bytes: &[u8]) -> Outcome<()> {
        self.file.write_all(bytes).map_err(|e| disk_error(&e))?;
        self.received += bytes.len() as u64;
        if self.received - self.synced >= SYNC {
            // 有些网络磁盘不支持落盘，此时保留上一次确认的长度。
            if self.file.sync_data().is_ok() {
                job.edit(|entry| entry.synced = self.received)?;
                job.downloads.0.changed();
            }
            self.synced = self.received;
        }
        let now = Instant::now();
        if now.duration_since(self.reported.0) >= REPORT {
            let elapsed = now.duration_since(self.mark.0);
            if elapsed >= Duration::from_secs(1) || self.speed == 0 {
                let gained = self.received - self.mark.1;
                self.speed = (gained as f64 / elapsed.as_secs_f64().max(0.001)) as u64;
                if elapsed >= Duration::from_secs(1) {
                    self.mark = (now, self.received);
                }
            }
            self.report(job)?;
        }
        Ok(())
    }

    /// 数据停顿时多久检查一次。进度和速度都已如实显示后可以一直等待。
    fn patience(&self) -> Option<Duration> {
        (self.received != self.reported.1 || self.speed != 0).then_some(REPORT)
    }

    /// 连接停住时补报最后一段进度，并让速度归零。
    fn idle(&mut self, job: &Job) -> Outcome<()> {
        let stalled = self.reported.0.elapsed() >= Duration::from_secs(1);
        if stalled {
            self.speed = 0;
            self.mark = (Instant::now(), self.received);
        }
        if stalled || self.received != self.reported.1 {
            self.report(job)?;
        }
        Ok(())
    }

    fn report(&mut self, job: &Job) -> Outcome<()> {
        self.reported = (Instant::now(), self.received);
        job.edit(|entry| {
            entry.item.received = self.received;
            entry.item.speed = self.speed;
        })?;
        job.downloads.0.notify();
        Ok(())
    }
}

impl Job {
    pub(super) fn new(
        downloads: Downloads,
        id: u64,
        run: u64,
        signal: Sender<Signal>,
        inbox: Receiver<Signal>,
    ) -> Self {
        Self {
            downloads,
            id,
            run,
            signal,
            inbox,
            early: RefCell::default(),
        }
    }

    pub(super) fn run(self) {
        let state = match self.transfer() {
            Ok(()) | Err(Stop::Stale) => None,
            Err(Stop::Hold(hold)) => Some(State::Held(hold)),
            Err(Stop::Failed(message) | Stop::Lost(message)) => Some(State::Failed(message)),
            Err(Stop::Restart) => Some(State::Failed(describe(""))),
        };
        if let Some(state) = state {
            let _ = self.edit(|entry| entry.item.state = state);
        }
        self.downloads.release(self.id, self.run);
    }

    fn edit<R>(&self, change: impl FnOnce(&mut Entry) -> R) -> Outcome<R> {
        self.downloads
            .0
            .edit(self.id, self.run, change)
            .ok_or(Stop::Stale)
    }

    fn transfer(&self) -> Outcome<()> {
        match self.edit(|entry| entry.source.clone())? {
            Source::Web(cookies) => self.fetch(&cookies),
            Source::Page(file) => self.save(&file),
            Source::Spent => Ok(()),
        }
    }

    /// 网页交出的内容已经在内存里，每次都从头写入。
    fn save(&self, file: &Arc<PageFile>) -> Outcome<()> {
        let total = file.bytes.len() as u64;
        self.edit(|entry| entry.item.total = Some(total))?;
        let name = self.edit(|entry| entry.item.name.clone())?;
        let mut output = self.output(name, 0)?;
        for chunk in file.bytes.chunks(1024 * 1024) {
            output.write(self, chunk)?;
        }
        self.finish(output)
    }

    fn fetch(&self, cookies: &BrowserCookies) -> Outcome<()> {
        let mut failures = 0;
        loop {
            let before = self.edit(|entry| entry.item.received)?;
            match self.attempt(cookies) {
                Err(Stop::Restart) => {
                    self.edit(|entry| {
                        entry.validator = None;
                        entry.item.received = 0;
                    })?;
                }
                Err(Stop::Lost(message)) => {
                    let (after, resumable) =
                        self.edit(|entry| (entry.item.received, entry.validator.is_some()))?;
                    failures = if after > before { 1 } else { failures + 1 };
                    if after == 0 || !resumable || failures > RETRIES {
                        return Err(Stop::Failed(message));
                    }
                    self.pause_for(Duration::from_millis(500 << failures))?;
                }
                result => return result,
            }
        }
    }

    fn attempt(&self, cookies: &BrowserCookies) -> Outcome<()> {
        let (part, validator) = self.edit(|entry| (entry.part.clone(), entry.validator.clone()))?;
        let offset = part
            .and_then(|part| part.metadata().ok())
            .filter(|_| validator.is_some())
            .map_or(0, |meta| meta.len());
        let (head, fetch) = self.connect(cookies, validator.filter(|_| offset > 0), offset)?;
        let resumed = match head.status {
            206 if offset > 0 => {
                if head.range().map(|(start, _)| start) != Some(offset) {
                    return Err(Stop::Restart);
                }
                true
            }
            416 if offset > 0 => return Err(Stop::Restart),
            204 | 205 => return Err(Stop::Failed("The server sent nothing to save".into())),
            200..=299 => false,
            status => return Err(Stop::Failed(format!("The server answered {status}"))),
        };
        let offset = if resumed { offset } else { 0 };
        let total = if resumed {
            head.range().and_then(|(_, total)| total)
        } else {
            head.get("content-length").parse().ok()
        };
        self.edit(|entry| {
            entry.item.total = total;
            entry.item.received = offset;
            entry.validator = head.validator();
        })?;
        let given = self.edit(|entry| entry.filename.clone())?;
        let name = file_name::suggest(
            head.get("content-disposition"),
            given.as_deref(),
            last_segment(&head.url),
            essence(head.get("content-type")),
        );
        let mut output = self.output(name, offset)?;
        for _ in 0..WINDOW {
            fetch.pull();
        }
        loop {
            let Some(event) = self.next_within(fetch.id(), output.patience())? else {
                output.idle(self)?;
                continue;
            };
            match event {
                Event::Chunk(bytes) => {
                    output.write(self, &bytes)?;
                    fetch.pull();
                }
                Event::End => break,
                Event::Fail(code) => {
                    output.report(self)?;
                    return Err(Stop::Lost(describe(&code)));
                }
                Event::Head(..) => {}
            }
        }
        if total.is_some_and(|total| total != output.received) {
            output.report(self)?;
            return Err(Stop::Lost(describe("")));
        }
        self.finish(output)
    }

    /// 发出请求并跟随重定向。每一跳都重新按宿主的 Cookie 和代理设置决定。
    fn connect(
        &self,
        cookies: &BrowserCookies,
        validator: Option<String>,
        offset: u64,
    ) -> Outcome<(Head, Fetch)> {
        let (raw, page, referrer, insecure_allowed) = self.edit(|entry| {
            (
                entry.item.url.clone(),
                entry.page.clone(),
                entry.referrer.clone(),
                entry.insecure_allowed,
            )
        })?;
        let unsupported = || {
            Stop::Failed(if raw.starts_with("blob:") {
                "The page removed this file, or it is larger than 64 MB".to_owned()
            } else {
                "This address can't be downloaded".to_owned()
            })
        };
        let mut url = Url::parse(&raw).map_err(|_| unsupported())?;
        let asked = url.clone();
        let mut secure = page.starts_with("https://");
        for _ in 0..=MAX_REDIRECTS {
            if !matches!(url.scheme(), "http" | "https") {
                return Err(unsupported());
            }
            if secure && url.scheme() == "http" && !loopback(&url) && !insecure_allowed {
                return Err(Stop::Hold(Hold::Insecure));
            }
            secure |= url.scheme() == "https";
            url.set_fragment(None);
            let mut headers = vec![
                ("Accept".to_owned(), "*/*".to_owned()),
                // 保存的内容必须与服务器上的文件逐字节一致，续传的偏移也以此为准。
                ("Accept-Encoding".to_owned(), "identity".to_owned()),
            ];
            if let Some(page) = &referrer {
                let said = page.said_to(&asked, &url);
                if !said.is_empty() {
                    headers.push(("Referer".to_owned(), said));
                }
            }
            if let Some(validator) = &validator {
                headers.push(("Range".to_owned(), format!("bytes={offset}-")));
                headers.push(("If-Range".to_owned(), validator.clone()));
            }
            let signal = self.signal.clone();
            let fetch = Fetch::start(&url, headers, cookies, move |id, event| {
                let _ = signal.send(Signal::Net((id, event)));
            })
            .map_err(|error| Stop::Failed(error.to_owned()))?;
            let (status, headers) = loop {
                match self.next(fetch.id())? {
                    Event::Head(status, headers) => break (status, headers),
                    Event::Fail(code) => return Err(Stop::Lost(describe(&code))),
                    Event::Chunk(_) | Event::End => {}
                }
            };
            let head = Head {
                status,
                headers,
                url,
            };
            let location = head.get("location");
            if !matches!(status, 301 | 302 | 303 | 307 | 308) || location.is_empty() {
                return Ok((head, fetch));
            }
            url = head.url.join(location).map_err(|_| unsupported())?;
        }
        Err(Stop::Failed("The server redirected too many times".into()))
    }

    /// 等待属于请求 `id` 的下一个事件。
    fn next(&self, id: u64) -> Outcome<Event> {
        loop {
            if let Some(event) = self.next_within(id, None)? {
                return Ok(event);
            }
        }
    }

    /// 超过 `patience` 没有新事件时返回 `None`。
    fn next_within(&self, id: u64, patience: Option<Duration>) -> Outcome<Option<Event>> {
        loop {
            let early = self.early.borrow_mut().pop_front();
            let (from, event) = match early {
                Some(net) => net,
                None => {
                    let signal = match patience {
                        Some(patience) => match self.inbox.recv_timeout(patience) {
                            Err(RecvTimeoutError::Timeout) => return Ok(None),
                            signal => signal.map_err(|_| Stop::Stale)?,
                        },
                        None => self.inbox.recv().map_err(|_| Stop::Stale)?,
                    };
                    match signal {
                        Signal::Net(net) => net,
                        Signal::Stop => return Err(Stop::Stale),
                        Signal::Chosen(_) => continue,
                    }
                }
            };
            if from == id {
                return Ok(Some(event));
            }
        }
    }

    fn pause_for(&self, delay: Duration) -> Outcome<()> {
        let until = Instant::now() + delay;
        loop {
            match self
                .inbox
                .recv_timeout(until.saturating_duration_since(Instant::now()))
            {
                Ok(Signal::Stop) | Err(RecvTimeoutError::Disconnected) => return Err(Stop::Stale),
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => return Ok(()),
            }
        }
    }

    /// 打开未完成文件并定位到 `offset`。第一次调用时确定名称和位置。
    fn output(&self, name: String, offset: u64) -> Outcome<Output> {
        let part = self.edit(|entry| entry.part.clone())?;
        if let Some(part) = part.filter(|part| part.exists()) {
            let mut file = OpenOptions::new()
                .write(true)
                .open(part)
                .and_then(|file| {
                    disk::hold(&file)?;
                    file.set_len(offset).map(|()| file)
                })
                .map_err(|e| disk_error(&e))?;
            file.seek(SeekFrom::Start(offset))
                .map_err(|e| disk_error(&e))?;
            self.edit(|entry| {
                entry.item.state = State::Running;
                entry.synced = entry.synced.min(offset);
            })?;
            self.downloads.0.changed();
            return Ok(Output::new(file, offset));
        }
        let ask = self.edit(|entry| {
            entry.item.name.clone_from(&name);
            entry.prefs.ask && entry.target.is_none()
        })?;
        if ask {
            let target = self.choose()?;
            self.edit(|entry| entry.target = Some(target))?;
        }
        let (target, folder) = self.edit(|entry| (entry.target.clone(), entry.prefs.folder()))?;
        let (path, part, file) = match target {
            Some(path) => disk::reserve_exact(&path).map(|(part, file)| (path, part, file)),
            None => {
                let folder = folder
                    .ok_or_else(|| Stop::Failed("Choose a downloads folder in Settings".into()))?;
                disk::reserve(&folder, &name)
            }
        }
        .and_then(|placed| disk::hold(&placed.2).map(|()| placed))
        .map_err(|e| disk_error(&e))?;
        let placed = self.edit(|entry| {
            if let Some(name) = path.file_name() {
                entry.item.name = name.to_string_lossy().into_owned();
            }
            entry.item.path = Some(path);
            entry.part = Some(part.clone());
            entry.synced = 0;
            entry.item.state = State::Running;
        });
        if let Err(stop) = placed {
            // 取消恰好发生在创建之后，条目不知道这个文件。
            drop(file);
            let _ = std::fs::remove_file(part);
            return Err(stop);
        }
        self.downloads.0.changed();
        Ok(Output::new(file, 0))
    }

    fn choose(&self) -> Outcome<PathBuf> {
        self.edit(|entry| {
            entry.item.state = State::Choosing;
            entry.asked = false;
        })?;
        self.downloads.0.changed();
        loop {
            match self.inbox.recv().map_err(|_| Stop::Stale)? {
                Signal::Chosen(path) => return Ok(path),
                Signal::Net(net) => self.early.borrow_mut().push_back(net),
                Signal::Stop => return Err(Stop::Stale),
            }
        }
    }

    fn finish(&self, output: Output) -> Outcome<()> {
        let received = output.received;
        drop(output);
        let part = self.edit(|entry| entry.part.clone())?;
        if let Some(part) = &part {
            disk::mark_downloaded(part);
        }
        // 改名在条目锁内完成，取消只能发生在它之前或之后。
        self.edit(|entry| {
            let (Some(part), Some(path)) = (entry.part.clone(), entry.item.path.clone()) else {
                return Ok(());
            };
            let path = disk::finish(&part, &path, entry.target.is_some())
                .map_err(|error| disk_error(&error))?;
            entry.part = None;
            if let Some(name) = path.file_name() {
                entry.item.name = name.to_string_lossy().into_owned();
            }
            entry.item.path = Some(path);
            entry.item.received = received;
            entry.item.total = Some(received);
            entry.item.state = State::Done;
            // 释放网页交出的内容。
            if matches!(entry.source, Source::Page(_)) {
                entry.source = Source::Spent;
            }
            Ok(())
        })?
    }
}

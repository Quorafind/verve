//! 跨平台媒体分片字节源（[`MediaByteSource`]）与页面侧拉取代理（[`MediaFetchBroker`]）。
//!
//! 所有媒体字节（`http(s):`、`blob:`、`data:`、`file:`、自定义协议）均经由 Verve 自己的
//! `Document::fetch_media` / `Runtime::object_url_bytes` 读取，后台解码线程永不越权自行联网。

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use web_time::Instant;

use verve_dom::{Document, LoadResult};

/// 每次 HTTP Range 请求的分片大小（256 KiB）。
pub const CHUNK_SIZE: u64 = 256 * 1024;

/// 单路媒体流内存缓存的最大分片数（64 × 256 KiB = 16 MiB）。
const MAX_CACHED_CHUNKS: usize = 64;

/// How long a read waits for the chunk it needs before it fails (and the next read asks for the
/// chunk again): a fetch that never settles must not block a decoder thread for ever.
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// 流元数据快照。
#[derive(Clone, Debug, Default)]
pub struct StreamMeta {
    pub total_len: Option<u64>,
    pub seekable: bool,
    pub content_type: Option<String>,
}

struct ChunkRequest {
    url: String,
    chunk_idx: u64,
    range: (u64, u64),
    stream: MediaByteSource,
}

struct CachedChunk {
    bytes: Arc<[u8]>,
    last_use: u64,
}

struct StreamInner {
    url: String,
    /// 非 `None` 时代表整份资源已在内存中（`blob:`、`data:` 或 `200 OK` 完整响应）。
    full: Option<Arc<[u8]>>,
    total_len: Option<u64>,
    seekable: bool,
    content_type: Option<String>,
    chunks: HashMap<u64, CachedChunk>,
    in_flight: HashSet<u64>,
    /// Chunks whose last fetch failed, with why: the read waiting for one fails, and the next
    /// read asks again (a failure is no longer the whole stream's).
    failed: HashMap<u64, String>,
    clock: u64,
    error: Option<String>,
    cancelled: bool,
}

/// 跨线程可读可寻址的媒体字节源，供 Windows `IMFByteStream` / macOS `AVAssetResourceLoader`
/// / Linux `appsrc` 共享复用。
#[derive(Clone)]
pub struct MediaByteSource {
    state: Arc<(Mutex<StreamInner>, Condvar)>,
    tx: Option<Sender<ChunkRequest>>,
    waker: Arc<Mutex<Option<verve::Waker>>>,
}

impl MediaByteSource {
    /// 构造纯内存随机可读源（`blob:`、`data:` 或单元测试）。
    pub fn from_memory(bytes: Arc<[u8]>, content_type: Option<String>) -> Self {
        let len = bytes.len() as u64;
        Self {
            state: Arc::new((
                Mutex::new(StreamInner {
                    url: String::new(),
                    full: Some(bytes),
                    total_len: Some(len),
                    seekable: true,
                    content_type,
                    chunks: HashMap::new(),
                    in_flight: HashSet::new(),
                    failed: HashMap::new(),
                    clock: 0,
                    error: None,
                    cancelled: false,
                }),
                Condvar::new(),
            )),
            tx: None,
            waker: Arc::new(Mutex::new(None)),
        }
    }

    /// 构造立即报错的失效源（例如无法解析的 `blob:` URL）。
    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            state: Arc::new((
                Mutex::new(StreamInner {
                    url: String::new(),
                    full: None,
                    total_len: None,
                    seekable: false,
                    content_type: None,
                    chunks: HashMap::new(),
                    in_flight: HashSet::new(),
                    failed: HashMap::new(),
                    clock: 0,
                    error: Some(message.into()),
                    cancelled: false,
                }),
                Condvar::new(),
            )),
            tx: None,
            waker: Arc::new(Mutex::new(None)),
        }
    }

    /// 本地解码 `data:[mime][;base64],<payload>` 为内存源，不走网络。
    pub fn from_data_url(url: &str) -> Option<Self> {
        let rest = url.strip_prefix("data:")?;
        let (meta, payload) = rest.split_once(',')?;
        let mut is_base64 = false;
        let mut mime = None;
        for (i, part) in meta.split(';').enumerate() {
            let trimmed = part.trim();
            if i == 0 && !trimmed.is_empty() && trimmed.contains('/') {
                mime = Some(trimmed.to_owned());
            } else if trimmed.eq_ignore_ascii_case("base64") {
                is_base64 = true;
            }
        }
        let bytes = if is_base64 {
            verve::encoding::unbase64(payload)?
        } else {
            verve::encoding::percent_decode(payload)
        };
        Some(Self::from_memory(Arc::from(bytes), mime))
    }

    fn open_remote(
        url: String,
        tx: Sender<ChunkRequest>,
        waker: Arc<Mutex<Option<verve::Waker>>>,
    ) -> Self {
        Self {
            state: Arc::new((
                Mutex::new(StreamInner {
                    url,
                    full: None,
                    total_len: None,
                    seekable: true,
                    content_type: None,
                    chunks: HashMap::new(),
                    in_flight: HashSet::new(),
                    failed: HashMap::new(),
                    clock: 0,
                    error: None,
                    cancelled: false,
                }),
                Condvar::new(),
            )),
            tx: Some(tx),
            waker,
        }
    }

    /// 取消所有阻塞读取并唤醒等待线程（`Dispose` / 换源 / 关闭标签时调用，防止死锁）。
    pub fn cancel(&self) {
        let (lock, cvar) = &*self.state;
        if let Ok(mut guard) = lock.lock() {
            guard.cancelled = true;
            cvar.notify_all();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.state.0.lock().is_ok_and(|g| g.cancelled)
    }

    /// 当前已知元数据快照。
    pub fn meta(&self) -> StreamMeta {
        self.state
            .0
            .lock()
            .map(|g| StreamMeta {
                total_len: g.total_len,
                seekable: g.seekable,
                content_type: g.content_type.clone(),
            })
            .unwrap_or_default()
    }

    /// 探测流头（拉取首块 0..CHUNK_SIZE-1），返回元数据。
    pub fn probe(&self) -> io::Result<StreamMeta> {
        let mut scratch = [0u8; 1];
        let _ = self.read_at(0, &mut scratch)?;
        Ok(self.meta())
    }

    /// 从逻辑偏移 `offset` 读取最多 `dst.len()` 字节，返回实际读取字节数（`0` 表示 EOF）。
    pub fn read_at(&self, offset: u64, dst: &mut [u8]) -> io::Result<usize> {
        if dst.is_empty() {
            return Ok(0);
        }
        let (lock, cvar) = &*self.state;
        let mut guard = lock
            .lock()
            .map_err(|_| io::Error::other("media stream lock poisoned"))?;
        let deadline = Instant::now() + READ_TIMEOUT;
        loop {
            if guard.cancelled {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "media stream cancelled",
                ));
            }
            if let Some(err) = &guard.error {
                return Err(io::Error::other(err.clone()));
            }
            if let Some(full) = &guard.full {
                return Ok(copy_slice(full, offset, dst));
            }
            if let Some(total) = guard.total_len
                && offset >= total
            {
                return Ok(0);
            }
            let chunk_idx = offset / CHUNK_SIZE;
            if let Some(copied) = read_from_cache(&mut guard, chunk_idx, offset, dst) {
                return Ok(copied);
            }
            if let Some(why) = guard.failed.remove(&chunk_idx) {
                return Err(io::Error::other(why));
            }
            self.ensure_chunk_requested(&mut guard, chunk_idx)?;
            let now = Instant::now();
            if now >= deadline {
                // The fetch may still come; a later read asks again if it does not.
                guard.in_flight.remove(&chunk_idx);
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "media chunk fetch timed out",
                ));
            }
            guard = cvar
                .wait_timeout(guard, deadline - now)
                .map_err(|_| io::Error::other("media stream condvar poisoned"))?
                .0;
        }
    }

    fn ensure_chunk_requested(&self, guard: &mut StreamInner, chunk_idx: u64) -> io::Result<()> {
        if guard.in_flight.contains(&chunk_idx) {
            return Ok(());
        }
        let Some(tx) = &self.tx else {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "no fetch broker attached",
            ));
        };
        let chunk_start = chunk_idx * CHUNK_SIZE;
        // A chunk a server answered in part is asked for the rest.
        let held = guard
            .chunks
            .get(&chunk_idx)
            .map_or(0, |chunk| chunk.bytes.len() as u64);
        let start = chunk_start + held;
        let end = guard.total_len.map_or(chunk_start + CHUNK_SIZE - 1, |t| {
            (chunk_start + CHUNK_SIZE - 1).min(t.saturating_sub(1))
        });
        guard.in_flight.insert(chunk_idx);
        let req = ChunkRequest {
            url: guard.url.clone(),
            chunk_idx,
            range: (start, end),
            stream: self.clone(),
        };
        if tx.send(req).is_err() {
            guard.in_flight.remove(&chunk_idx);
            guard.cancelled = true;
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "page media fetch broker closed",
            ));
        }
        if let Ok(waker_guard) = self.waker.lock()
            && let Some(waker) = waker_guard.as_ref()
        {
            waker();
        }
        Ok(())
    }

    /// 由页面线程在 `Document::fetch_media` 回调中交付一个分片或完整响应。`start` is the
    /// offset the request asked from.
    pub(crate) fn deliver_result(&self, chunk_idx: u64, start: u64, result: LoadResult) {
        let (lock, cvar) = &*self.state;
        let Ok(mut guard) = lock.lock() else {
            return;
        };
        guard.in_flight.remove(&chunk_idx);
        // Cancelled, or a whole body already arrived (another chunk's request was answered with
        // all of it): nothing to keep.
        if guard.cancelled || guard.full.is_some() {
            cvar.notify_all();
            return;
        }
        let bytes = match result.body {
            Ok(bytes) if result.status == 0 || (200..300).contains(&result.status) => bytes,
            Ok(_) if result.status == 416 => {
                // Range Not Satisfiable: the resource ends at or before `start`.
                let total = header_value(&result.headers, "content-range")
                    .and_then(parse_content_range)
                    .and_then(|(_, _, total)| total)
                    .unwrap_or_else(|| guard.total_len.map_or(start, |t| t.min(start)));
                guard.total_len = Some(total);
                cvar.notify_all();
                return;
            }
            Ok(_) => {
                guard
                    .failed
                    .insert(chunk_idx, format!("HTTP {}", result.status));
                cvar.notify_all();
                return;
            }
            Err(err) => {
                guard
                    .failed
                    .insert(chunk_idx, format!("{} ({})", err.description, err.code));
                cvar.notify_all();
                return;
            }
        };
        if guard.content_type.is_none() {
            guard.content_type = result
                .mime
                .or_else(|| header_value(&result.headers, "content-type").map(str::to_owned));
        }
        if result.status == 206 {
            let range =
                header_value(&result.headers, "content-range").and_then(parse_content_range);
            if let Some((_, _, Some(total))) = range {
                guard.total_len = Some(total);
            }
            guard.seekable = true;
            // Where the body starts. A server may answer from another offset or with more than
            // was asked (some ignore the end of a range): only the bytes of this chunk from
            // `start` on are kept, so a chunk never holds more than `CHUNK_SIZE`.
            let from = range.and_then(|(from, _, _)| from).unwrap_or(start);
            let len = bytes.len() as u64;
            if from > start || from + len <= start {
                guard.failed.insert(
                    chunk_idx,
                    format!("HTTP 206 answered bytes {from}.. for a request from {start}"),
                );
                cvar.notify_all();
                return;
            }
            let chunk_end = (chunk_idx + 1) * CHUNK_SIZE;
            let skip = (start - from) as usize;
            let keep = ((chunk_end - start) as usize).min(bytes.len() - skip);
            append_chunk(
                &mut guard,
                chunk_idx,
                start - chunk_idx * CHUNK_SIZE,
                &bytes[skip..skip + keep],
            );
        } else {
            // 200 OK 或本地协议返回完整体：直接驻留内存全随机可读。
            let len = bytes.len() as u64;
            guard.total_len = Some(len);
            guard.seekable = true;
            guard.chunks.clear();
            guard.full = Some(Arc::from(bytes));
        }
        cvar.notify_all();
    }
}

/// 页面线程侧媒体字节拉取代理：把后台线程发出的 [`ChunkRequest`] 路由到 `Document::fetch_media`。
pub struct MediaFetchBroker {
    tx: Sender<ChunkRequest>,
    rx: Receiver<ChunkRequest>,
    waker: Arc<Mutex<Option<verve::Waker>>>,
}

impl Default for MediaFetchBroker {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaFetchBroker {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            tx,
            rx,
            waker: Arc::new(Mutex::new(None)),
        }
    }

    pub fn set_waker(&self, waker: Option<verve::Waker>) {
        if let Ok(mut guard) = self.waker.lock() {
            *guard = waker;
        }
    }

    /// 为一条 `Load { src }` 命令打开对应的 [`MediaByteSource`]（零越权联网）。
    pub fn open(&self, runtime: &verve::Runtime, url: &str) -> MediaByteSource {
        if url.starts_with("blob:") {
            return match runtime.object_url_bytes(url) {
                Some(bytes) => MediaByteSource::from_memory(Arc::from(bytes), None),
                None => MediaByteSource::failed(format!("missing blob object URL: {url}")),
            };
        }
        if url.starts_with("data:") {
            return MediaByteSource::from_data_url(url)
                .unwrap_or_else(|| MediaByteSource::failed("invalid data: media URL"));
        }
        MediaByteSource::open_remote(url.to_owned(), self.tx.clone(), Arc::clone(&self.waker))
    }

    /// 在页面线程排空后台线程发起的字节块拉取请求并提交给 `Document::fetch_media`。
    pub fn pump(&self, document: &Document, runtime: &mut verve::Runtime) -> bool {
        let mut dispatched = false;
        while let Ok(req) = self.rx.try_recv() {
            if req.stream.is_cancelled() {
                continue;
            }
            let stream = req.stream;
            let chunk_idx = req.chunk_idx;
            let start = req.range.0;
            document.fetch_media(
                runtime,
                &req.url,
                Some(req.range),
                Box::new(move |result| stream.deliver_result(chunk_idx, start, result)),
            );
            dispatched = true;
        }
        dispatched
    }
}

fn copy_slice(src: &[u8], offset: u64, dst: &mut [u8]) -> usize {
    let Ok(start) = usize::try_from(offset) else {
        return 0;
    };
    if start >= src.len() {
        return 0;
    }
    let avail = src.len() - start;
    let count = avail.min(dst.len());
    dst[..count].copy_from_slice(&src[start..start + count]);
    count
}

fn read_from_cache(
    guard: &mut StreamInner,
    chunk_idx: u64,
    offset: u64,
    dst: &mut [u8],
) -> Option<usize> {
    guard.clock = guard.clock.wrapping_add(1);
    let stamp = guard.clock;
    let chunk_start = chunk_idx * CHUNK_SIZE;
    let whole = guard.total_len.map_or(CHUNK_SIZE, |t| {
        t.saturating_sub(chunk_start).min(CHUNK_SIZE)
    });
    let chunk = guard.chunks.get_mut(&chunk_idx)?;
    chunk.last_use = stamp;
    let within = (offset % CHUNK_SIZE) as usize;
    if within >= chunk.bytes.len() {
        // Past what a server answered of this chunk: the end of the resource only if the chunk
        // is whole, else the rest is asked for.
        return ((chunk.bytes.len() as u64) >= whole).then_some(0);
    }
    let count = (chunk.bytes.len() - within).min(dst.len());
    dst[..count].copy_from_slice(&chunk.bytes[within..within + count]);
    Some(count)
}

fn insert_chunk(guard: &mut StreamInner, chunk_idx: u64, bytes: Arc<[u8]>) {
    guard.clock = guard.clock.wrapping_add(1);
    let stamp = guard.clock;
    if guard.chunks.len() >= MAX_CACHED_CHUNKS
        && !guard.chunks.contains_key(&chunk_idx)
        && let Some((&evict, _)) = guard.chunks.iter().min_by_key(|(_, c)| c.last_use)
    {
        guard.chunks.remove(&evict);
    }
    guard.chunks.insert(
        chunk_idx,
        CachedChunk {
            bytes,
            last_use: stamp,
        },
    );
}

/// Keeps `bytes`, which start `at` bytes into chunk `chunk_idx`: the whole chunk, or the rest of
/// one a server answered in part. Bytes that do not continue what is held are dropped.
fn append_chunk(guard: &mut StreamInner, chunk_idx: u64, at: u64, bytes: &[u8]) {
    let held = guard
        .chunks
        .get(&chunk_idx)
        .map(|chunk| Arc::clone(&chunk.bytes));
    let joined: Arc<[u8]> = match held {
        Some(held) if held.len() as u64 == at => held.iter().chain(bytes).copied().collect(),
        Some(_) => return,
        None if at == 0 => Arc::from(bytes),
        None => return,
    };
    insert_chunk(guard, chunk_idx, joined);
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// 解析 HTTP `Content-Range` 头：`bytes start-end/total` 或 `bytes */total`。
pub(crate) fn parse_content_range(value: &str) -> Option<(Option<u64>, Option<u64>, Option<u64>)> {
    let rest = value.trim().strip_prefix("bytes")?.trim();
    let (span, total_str) = rest.split_once('/')?;
    let total = if total_str.trim() == "*" {
        None
    } else {
        Some(total_str.trim().parse::<u64>().ok()?)
    };
    if span.trim() == "*" {
        return Some((None, None, total));
    }
    let (start_s, end_s) = span.split_once('-')?;
    let start = start_s.trim().parse::<u64>().ok()?;
    let end = end_s.trim().parse::<u64>().ok()?;
    Some((Some(start), Some(end), total))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use web_time::Instant;

    #[test]
    fn parses_content_range_and_data_url() {
        assert_eq!(
            parse_content_range("bytes 0-1023/4096"),
            Some((Some(0), Some(1023), Some(4096)))
        );
        assert_eq!(
            parse_content_range("bytes */4096"),
            Some((None, None, Some(4096)))
        );
        let src = MediaByteSource::from_data_url("data:audio/wav;base64,UklGRg==")
            .expect("valid base64 data url");
        assert_eq!(src.meta().content_type.as_deref(), Some("audio/wav"));
        let mut buf = [0u8; 4];
        assert_eq!(src.read_at(0, &mut buf).expect("read"), 4);
        assert_eq!(&buf, b"RIFF");
    }

    fn spawn_range_server(
        payload: Arc<Vec<u8>>,
    ) -> (
        std::net::SocketAddr,
        Arc<AtomicBool>,
        std::thread::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        listener.set_nonblocking(true).expect("nonblocking");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::Relaxed) {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let _ = stream.set_nonblocking(false);
                let mut req_buf = [0u8; 4096];
                let n = stream.read(&mut req_buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&req_buf[..n]);
                let range_line = req
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                    .and_then(|l| l.split_once(':'))
                    .map(|(_, v)| v.trim().to_owned());
                let total = payload.len();
                if let Some(range) = range_line
                    && let Some(spec) = range.strip_prefix("bytes=")
                    && let Some((s, e)) = spec.split_once('-')
                    && let (Ok(start), Ok(end)) = (s.parse::<usize>(), e.parse::<usize>())
                {
                    let end = end.min(total - 1);
                    let slice = &payload[start..=end];
                    let head = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        slice.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(slice);
                } else {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&payload);
                }
            }
        });
        (addr, stop, handle)
    }

    #[test]
    fn streams_http_206_byte_ranges_through_verve_loader_and_supports_cancel() {
        let payload: Vec<u8> = (0..(CHUNK_SIZE as usize + 1024))
            .map(|i| (i % 251) as u8)
            .collect();
        let (addr, stop, server_thread) = spawn_range_server(Arc::new(payload.clone()));

        let mut runtime = verve::Runtime::new();
        runtime.set_permissions(verve::Permissions {
            outbound: vec![verve::NetworkRule {
                host: Some("127.0.0.1".into()),
                port: Some(addr.port()),
            }],
            ..verve::Permissions::none()
        });
        let doc = verve_dom::install(
            &mut runtime,
            verve_dom::Options {
                url: format!("http://{addr}/index.html"),
                ..verve_dom::Options::default()
            },
        )
        .expect("installs");
        let broker = MediaFetchBroker::new();
        let source = broker.open(&runtime, &format!("http://{addr}/clip.mp4"));
        let reader_source = source.clone();
        let expected_tail = payload[CHUNK_SIZE as usize..CHUNK_SIZE as usize + 64].to_vec();
        let expected_head = payload[0..32].to_vec();
        let total_len = payload.len() as u64;

        let reader = std::thread::spawn(move || {
            let meta = reader_source.probe().expect("probe succeeds");
            assert_eq!(meta.total_len, Some(total_len));
            assert_eq!(meta.content_type.as_deref(), Some("video/mp4"));
            assert!(meta.seekable);
            let mut head = [0u8; 32];
            assert_eq!(reader_source.read_at(0, &mut head).expect("head"), 32);
            assert_eq!(head.as_slice(), expected_head.as_slice());
            let mut tail = [0u8; 64];
            assert_eq!(
                reader_source.read_at(CHUNK_SIZE, &mut tail).expect("tail"),
                64
            );
            assert_eq!(tail.as_slice(), expected_tail.as_slice());
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        while !reader.is_finished() && Instant::now() < deadline {
            broker.pump(&doc, &mut runtime);
            runtime.run_due();
            runtime.run_microtasks();
            doc.pump_loads(&mut runtime);
            std::thread::sleep(Duration::from_millis(5));
        }
        reader.join().expect("reader thread passed");
        source.cancel();
        let mut after_cancel = [0u8; 8];
        assert!(matches!(
            source.read_at(0, &mut after_cancel),
            Err(e) if e.kind() == io::ErrorKind::Interrupted
        ));
        stop.store(true, Ordering::Relaxed);
        let _ = server_thread.join();
    }

    /// A remote source whose chunk requests the test answers itself, as a server would.
    fn answered_source(
        payload: Vec<u8>,
        answer: impl Fn(&[u8], (u64, u64), usize) -> LoadResult + Send + 'static,
        reads: impl FnOnce(MediaByteSource) + Send + 'static,
    ) -> usize {
        let (tx, rx) = mpsc::channel::<ChunkRequest>();
        let source = MediaByteSource::open_remote(
            "https://media.test/clip.mp4".into(),
            tx,
            Arc::new(Mutex::new(None)),
        );
        let reader_source = source.clone();
        let reader = std::thread::spawn(move || reads(reader_source));
        let mut asked = 0;
        while !reader.is_finished() {
            if let Ok(req) = rx.recv_timeout(Duration::from_millis(20)) {
                let result = answer(&payload, req.range, asked);
                asked += 1;
                req.stream
                    .deliver_result(req.chunk_idx, req.range.0, result);
            }
        }
        reader.join().expect("the reads passed");
        let held: usize = source
            .state
            .0
            .lock()
            .expect("lock")
            .chunks
            .values()
            .map(|chunk| chunk.bytes.len())
            .max()
            .unwrap_or(0);
        assert!(held as u64 <= CHUNK_SIZE, "a chunk holds {held} bytes");
        asked
    }

    fn partial(payload: &[u8], from: usize, to: usize) -> LoadResult {
        LoadResult {
            status: 206,
            url: "https://media.test/clip.mp4".parse().expect("url"),
            mime: Some("video/mp4".into()),
            headers: vec![(
                "Content-Range".into(),
                format!("bytes {from}-{}/{}", to - 1, payload.len()),
            )],
            body: Ok(payload[from..to].to_vec()),
        }
    }

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn a_range_answered_with_the_rest_of_the_file_keeps_one_chunk() {
        let payload = pattern(3 * CHUNK_SIZE as usize);
        let expected = payload[CHUNK_SIZE as usize + 7..CHUNK_SIZE as usize + 39].to_vec();
        // The server honours the start of a range only, and sends everything after it.
        answered_source(
            payload,
            |payload, (start, _), _| partial(payload, start as usize, payload.len()),
            move |source| {
                let mut buf = [0u8; 32];
                assert_eq!(source.read_at(CHUNK_SIZE + 7, &mut buf).expect("read"), 32);
                assert_eq!(buf.as_slice(), expected.as_slice());
            },
        );
    }

    #[test]
    fn a_server_that_caps_ranges_is_asked_for_the_rest_of_the_chunk() {
        let payload = pattern(CHUNK_SIZE as usize + 100);
        let at = 100 * 1024;
        let expected = payload[at..at + 16].to_vec();
        // Every answer stops after 64 KiB.
        let asked = answered_source(
            payload,
            |payload, (start, end), _| {
                let to = (end as usize + 1).min(start as usize + 64 * 1024);
                partial(payload, start as usize, to)
            },
            move |source| {
                let mut buf = [0u8; 16];
                assert_eq!(source.read_at(at as u64, &mut buf).expect("read"), 16);
                assert_eq!(buf.as_slice(), expected.as_slice(), "not an early end");
            },
        );
        assert_eq!(asked, 2, "the first 64 KiB, then the rest");
    }

    #[test]
    fn a_failed_chunk_fails_one_read_and_the_next_read_asks_again() {
        let payload = pattern(1000);
        let expected = payload[..8].to_vec();
        answered_source(
            payload,
            |payload, (start, end), asked| {
                if asked == 0 {
                    return LoadResult {
                        status: 503,
                        url: "https://media.test/clip.mp4".parse().expect("url"),
                        mime: None,
                        headers: Vec::new(),
                        body: Ok(Vec::new()),
                    };
                }
                partial(
                    payload,
                    start as usize,
                    (end as usize + 1).min(payload.len()),
                )
            },
            move |source| {
                let mut buf = [0u8; 8];
                let first = source.read_at(0, &mut buf);
                assert!(first.is_err(), "the 503 fails this read: {first:?}");
                assert_eq!(source.read_at(0, &mut buf).expect("retried"), 8);
                assert_eq!(buf.as_slice(), expected.as_slice());
            },
        );
    }
}

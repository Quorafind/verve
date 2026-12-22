//! One request on its way: it takes a connection from its pool, or a stream of the pool's HTTP/2
//! session (`http2`), sends itself, reads the head and relays the body as the reader pulls it.
//!
//! As Chromium's network service fills a page's data pipe, the service hands the reader the first
//! [`PUSHED`] bytes of a body without waiting to be asked, then one chunk of at most 64 KB for each
//! pull. It also reads ahead of the reader, up to [`READ_AHEAD`] bytes it has not handed over: a
//! response that fits is read whole and its connection goes back to the pool at once, whether the
//! page reads the body later or never. A request that is cancelled is dropped where it stands, so
//! a body that is not finished closes its connection.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::SystemTime;

use url::Position;

use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc::UnboundedReceiver;
use verve_http1::{Action, Head, Mode, Parser};

use crate::cache::rules::{self, Times};
use crate::cache::{Cache, Entry, Key, Lookup};
use crate::failure::Failure;
use crate::guarded::Guarded;
use crate::pool::{Connection, Handle, Lease, PoolKey};
use crate::stream::{Stream, fill};
use crate::{Request, http2, wire};

/// The pulls of a request that no chunk has answered yet, one message each.
pub(crate) type Pulls = UnboundedReceiver<()>;

/// How much of a body goes to its reader before the reader asks. A page whose thread is busy
/// with script hears a small response whole when it gets to it, not one chunk each time it
/// comes back to ask for the next.
const PUSHED: usize = 512 * 1024;

/// How much of a body the service holds that its reader has not been given. A page that never
/// reads a body that fits, or that waits on a synchronous request meanwhile, then holds no
/// connection for it.
pub(crate) const READ_AHEAD: usize = 512 * 1024;

/// The most one chunk holds when the pieces read together are joined.
const CHUNK: usize = 64 * 1024;

/// Runs `request` to its end, and tells `sink` how it ended.
pub(crate) async fn run(
    pool: Handle,
    cache: Arc<Cache>,
    mut request: Request,
    sink: Guarded,
    mut pulls: Pulls,
) {
    let outcome = through_cache(&pool, &cache, &mut request, &sink, &mut pulls).await;
    match outcome {
        Ok(()) => sink.end(),
        Err(failure) => sink.fail(&failure.code, failure.message),
    }
    cache.purge_worker_thread();
}

/// Answers `request` from the cache, or from the network with what the cache wants of the answer:
/// a `304` to a validation is answered with the stored response, freshened, and a response that
/// may be stored is kept as it is read.
async fn through_cache(
    pool: &Handle,
    cache: &Cache,
    request: &mut Request,
    sink: &Guarded,
    pulls: &mut Pulls,
) -> Result<(), Failure> {
    let asked = request.headers.clone();
    let key = Key::of(request);
    let (validating, store) = match cache.consult(request, &asked, &key).await {
        Lookup::Use(entry) => return serve(&entry, Vec::new(), sink, pulls).await,
        Lookup::Miss => return Err(Failure::cache_miss()),
        Lookup::Unavailable => return serve(&Entry::unavailable(), Vec::new(), sink, pulls).await,
        Lookup::Validate(entry) => (Some(entry), true),
        Lookup::Network { store } => (None, store),
    };
    let mut keeping = Keeping {
        validating: validating.is_some(),
        limit: store.then(|| cache.entry_limit()),
        asked,
        requested: SystemTime::now(),
        head: None,
        validated: None,
        status: None,
        locations: Vec::new(),
    };
    let read = exchange(pool, request, sink, pulls, &mut keeping).await?;
    let succeeded = keeping
        .status
        .is_some_and(|status| (200..400).contains(&status));
    if !matches!(
        request.method.as_str(),
        "GET" | "HEAD" | "OPTIONS" | "TRACE"
    ) && succeeded
    {
        cache.invalidate(&key);
        // The URLs the response names as changed too, on the request's own origin.
        for location in &keeping.locations {
            let Ok(url) = request.url.join(location) else {
                continue;
            };
            if url.origin() == request.url.origin() {
                cache.invalidate(&Key {
                    url: url[..Position::AfterQuery].to_owned(),
                    ..key.clone()
                });
            }
        }
    }
    let times = |received| Times {
        requested: keeping.requested,
        received,
    };
    if let (Some(stored), Some((headers, received))) = (validating, keeping.validated.take()) {
        // The cookies a `304` sets are set: they are not stored, but the realm reads them here.
        let cookies = headers
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("set-cookie"))
            .cloned()
            .collect();
        let entry = cache.freshen(key, &stored, &headers, times(received));
        return serve(&entry, cookies, sink, pulls).await;
    }
    let mut body = read.body;
    if let (Ok(()), Some((bytes, _)), Some(head)) =
        (&read.ended, body.record.take(), keeping.head.take())
    {
        let names = rules::vary_names(&head.headers).unwrap_or_default();
        cache.store(
            key,
            Entry {
                status: head.status,
                reason: head.reason,
                headers: rules::stored_headers(&head.headers),
                body: bytes,
                vary: rules::vary_values(&names, &keeping.asked),
                times: times(head.received),
            },
        );
    }
    body.drain(sink, pulls).await?;
    read.ended
}

/// Answers the reader with a stored response incrementally (without duplicating the full body
/// into an upfront queue of chunks), appending `extra` headers after its own.
async fn serve(
    entry: &Entry,
    extra: Vec<(String, String)>,
    sink: &Guarded,
    pulls: &mut Pulls,
) -> Result<(), Failure> {
    let mut headers = entry.headers.clone();
    headers.extend(extra);
    sink.head(entry.status, entry.reason.clone(), headers);
    let mut free = PUSHED;
    let mut credit = 0usize;
    for piece in entry.body.chunks(CHUNK) {
        while credit == 0 && free == 0 {
            pulls.recv().await.ok_or_else(Failure::stopped)?;
            credit += 1;
        }
        if credit > 0 {
            credit -= 1;
        } else {
            free = free.saturating_sub(piece.len());
        }
        sink.chunk(piece.to_vec());
    }
    Ok(())
}

/// What the cache wants of a response from the network.
pub(crate) struct Keeping {
    /// A `304` validates the stored response: it is not passed on.
    validating: bool,
    /// Whether a response that may be stored is kept as it is read, and the most its body may be.
    limit: Option<usize>,
    /// The request's headers as the page gave them.
    asked: Vec<(String, String)>,
    requested: SystemTime,
    /// The head of the response being kept.
    head: Option<Kept>,
    /// The headers of the `304` that validated the stored response, and when it came.
    validated: Option<(Vec<(String, String)>, SystemTime)>,
    /// The status of the final head.
    pub status: Option<u16>,
    /// The final head's `Location` and `Content-Location`.
    locations: Vec<String>,
}

struct Kept {
    status: u16,
    reason: String,
    headers: Vec<(String, String)>,
    received: SystemTime,
}

impl Keeping {
    /// Gives the sink the response's head, unless it is a `304` that validates the stored
    /// response, and starts keeping its body if it may be stored.
    pub(crate) fn head(
        &mut self,
        sink: &Guarded,
        status: u16,
        reason: String,
        headers: Vec<(String, String)>,
        body: &mut Body,
    ) {
        self.status = Some(status);
        self.locations = headers
            .iter()
            .filter(|(name, _)| {
                name.eq_ignore_ascii_case("location")
                    || name.eq_ignore_ascii_case("content-location")
            })
            .map(|(_, value)| value.clone())
            .collect();
        let received = SystemTime::now();
        if self.validating && status == 304 {
            self.validated = Some((headers, received));
            return;
        }
        let times = Times {
            requested: self.requested,
            received,
        };
        if let Some(limit) = self.limit
            && !skip_streaming_record(&headers, limit)
            && rules::storable(&self.asked, status, &headers, times)
        {
            body.record = Some((Vec::new(), limit));
            self.head = Some(Kept {
                status,
                reason: reason.clone(),
                headers: headers.clone(),
                received,
            });
        }
        sink.head(status, reason, headers);
    }
}

/// Avoids buffering uncacheable oversized payloads (known via `Content-Length`) or streaming
/// `video/*` / `audio/*` responses into an extra in-memory copy while reading the body.
fn skip_streaming_record(headers: &[(String, String)], limit: usize) -> bool {
    if let Some(len) =
        rules::header(headers, "content-length").and_then(|v| v.trim().parse::<usize>().ok())
        && len > limit
    {
        return true;
    }
    rules::header(headers, "content-type").is_some_and(|ct| {
        let ct = ct.trim();
        ct.get(..6)
            .is_some_and(|p| p.eq_ignore_ascii_case("video/") || p.eq_ignore_ascii_case("audio/"))
    })
}

/// Why an attempt on a connection stopped.
pub(crate) enum Attempt {
    /// The request is worth sending once more: on HTTP/1.1, a connection taken from the idle list
    /// closed before a byte of the answer came (the server closed it while it idled); on HTTP/2,
    /// the server did not take the stream, or a session that had carried requests broke.
    Lost(Failure),
    Failed(Failure),
}

/// A response whose head the sink has: what of the body the reader has not been given yet, and
/// how the body ended (complete, or failed after what `body` holds).
pub(crate) struct Read {
    pub body: Body,
    pub ended: Result<(), Failure>,
}

/// Sends the request on a connection of its pool. One that was lost before it answered is tried
/// again, once, on a connection that has just come up or another session: whatever the method,
/// as Chromium does.
async fn exchange(
    pool: &Handle,
    request: &Request,
    sink: &Guarded,
    pulls: &mut Pulls,
    keeping: &mut Keeping,
) -> Result<Read, Failure> {
    let key = Arc::new(PoolKey::of(request)?);
    let mut bytes = None;
    let mut fresh = false;
    loop {
        let read = match pool.acquire(&key, fresh).await? {
            Lease::Exclusive(connection) => {
                let bytes = bytes.get_or_insert_with(|| wire::encode(request, &key));
                http1(pool, connection, request, bytes, sink, pulls, keeping).await
            }
            Lease::Shared(shared) => http2::answer(shared, request, sink, pulls, keeping).await,
        };
        match read {
            Ok(read) => return Ok(read),
            Err(Attempt::Lost(_)) if !fresh => fresh = true,
            Err(Attempt::Lost(failure) | Attempt::Failed(failure)) => return Err(failure),
        }
    }
}

/// The request on an HTTP/1.1 connection of its own. The connection goes back to the pool as soon
/// as the response is read, before the reader has all of the body.
async fn http1(
    pool: &Handle,
    mut connection: Connection,
    request: &Request,
    bytes: &[u8],
    sink: &Guarded,
    pulls: &mut Pulls,
    keeping: &mut Keeping,
) -> Result<Read, Attempt> {
    match answer(&mut connection.stream, request, bytes, sink, pulls, keeping).await {
        Ok(answered) => {
            if answered.keep && answered.ended.is_ok() {
                connection.used = true;
                pool.release(connection);
            }
            Ok(Read {
                body: answered.body,
                ended: answered.ended,
            })
        }
        // A connection that came up for the request was not one the server could have closed
        // while it idled.
        Err(Attempt::Lost(failure)) if !connection.reused => Err(Attempt::Failed(failure)),
        Err(attempt) => Err(attempt),
    }
}

/// A response read from its connection.
struct Answered {
    /// Whether the connection can carry another request.
    keep: bool,
    /// What of the body the reader has not pulled yet.
    body: Body,
    /// How the body ended: complete, or failed after what `body` holds.
    ended: Result<(), Failure>,
}

/// Writes the request, gives the sink the head, and reads the body ahead of the reader.
async fn answer(
    stream: &mut Stream,
    request: &Request,
    bytes: &[u8],
    sink: &Guarded,
    pulls: &mut Pulls,
    keeping: &mut Keeping,
) -> Result<Answered, Attempt> {
    let sent = async {
        stream.write_all(bytes).await?;
        stream.flush().await
    };
    sent.await
        .map_err(|error| Attempt::Lost(Failure::io("write", &error)))?;
    let mut parser = Parser::new(true);
    parser.lenient = request.lenient;
    parser.head_request = request.method.eq_ignore_ascii_case("HEAD");
    let head = read_head(stream, &mut parser).await?;
    let keep = wire::persists(head.version, &head.headers)
        && !wire::closes(&request.headers)
        && !matches!(parser.mode, Mode::UntilClose);
    let mut body = Body::new();
    keeping.head(sink, head.status, head.reason, head.headers, &mut body);
    let ended = read_body(stream, &mut parser, sink, pulls, &mut body).await;
    Ok(Answered {
        keep: keep && parser.buffer.is_empty(),
        body,
        ended,
    })
}

/// Reads until the final head, passing over the informational ones.
async fn read_head(stream: &mut Stream, parser: &mut Parser) -> Result<Head, Attempt> {
    let mut informational = false;
    loop {
        match parser.step() {
            Ok(Some(Action::Head(head))) if head.upgrade => {
                return Err(Attempt::Failed(Failure::new(
                    "HPE_INVALID_STATUS",
                    format!("Parse Error: unexpected {} {}", head.status, head.reason),
                )));
            }
            Ok(Some(Action::Head(head))) if head.status >= 200 => return Ok(head),
            Ok(Some(Action::Head(_))) => informational = true,
            Ok(Some(_)) => {}
            Ok(None) => {
                let silent = parser.buffer.is_empty() && !informational;
                match fill(stream, &mut parser.buffer).await {
                    Ok(0) if parser.close() => {}
                    Ok(0) => return Err(unanswered(silent, Failure::hang_up())),
                    Ok(_) => {}
                    Err(error) => return Err(unanswered(silent, Failure::io("read", &error))),
                }
            }
            Err(code) => return Err(Attempt::Failed(Failure::parse(&code))),
        }
    }
}

/// A connection that ended before the head: lost when it had said nothing at all.
fn unanswered(silent: bool, failure: Failure) -> Attempt {
    if silent {
        Attempt::Lost(failure)
    } else {
        Attempt::Failed(failure)
    }
}

/// A body read ahead of its reader: the chunks it has not been given, the pulls no chunk has
/// answered yet, and how much it may still be given unasked.
pub(crate) struct Body {
    chunks: VecDeque<Vec<u8>>,
    pub held: usize,
    pub credit: usize,
    free: usize,
    /// The whole body as it is read, for the cache, and the most it may be: dropped when it
    /// grows past that.
    pub record: Option<(Vec<u8>, usize)>,
}

impl Body {
    pub(crate) fn new() -> Self {
        Self {
            chunks: VecDeque::new(),
            held: 0,
            credit: 0,
            free: PUSHED,
            record: None,
        }
    }

    /// Keeps a piece of the body, joined to the last chunk while that stays within [`CHUNK`].
    pub(crate) fn keep(&mut self, bytes: Vec<u8>) {
        if let Some((record, limit)) = &mut self.record {
            if record.len() + bytes.len() > *limit {
                self.record = None;
            } else {
                record.extend_from_slice(&bytes);
            }
        }
        self.held += bytes.len();
        match self.chunks.back_mut() {
            Some(last) if last.len() + bytes.len() <= CHUNK => last.extend_from_slice(&bytes),
            _ => self.chunks.push_back(bytes),
        }
    }

    /// Gives the reader the chunks it may have: one for each pull, and those that fit in what it
    /// may still be given unasked.
    pub(crate) fn give(&mut self, sink: &Guarded) {
        while let Some(next) = self.chunks.front() {
            if self.credit > 0 {
                self.credit -= 1;
            } else if self.free > 0 {
                self.free = self.free.saturating_sub(next.len());
            } else {
                return;
            }
            if let Some(chunk) = self.chunks.pop_front() {
                self.held -= chunk.len();
                sink.chunk(chunk);
            }
        }
    }

    /// Hands the reader what is left: what it may still have unasked, then a chunk for each pull.
    async fn drain(mut self, sink: &Guarded, pulls: &mut Pulls) -> Result<(), Failure> {
        loop {
            self.give(sink);
            if self.chunks.is_empty() {
                return Ok(());
            }
            pulls.recv().await.ok_or_else(Failure::stopped)?;
            self.credit += 1;
        }
    }
}

/// Reads the body into `body` while it holds less than [`READ_AHEAD`], and gives the reader what
/// it may have each time the socket has no more for now: `Ok` once the response is complete.
async fn read_body(
    stream: &mut Stream,
    parser: &mut Parser,
    sink: &Guarded,
    pulls: &mut Pulls,
    body: &mut Body,
) -> Result<(), Failure> {
    loop {
        match parser.step() {
            Ok(Some(Action::Body(bytes))) => body.keep(bytes),
            Ok(Some(Action::End)) => return Ok(()),
            Ok(Some(_)) => {}
            Ok(None) => {
                body.give(sink);
                if body.held >= READ_AHEAD {
                    pulls.recv().await.ok_or_else(Failure::stopped)?;
                    body.credit += 1;
                    continue;
                }
                tokio::select! {
                    pull = pulls.recv() => {
                        pull.ok_or_else(Failure::stopped)?;
                        body.credit += 1;
                    }
                    filled = fill(stream, &mut parser.buffer) => match filled {
                        Ok(0) if matches!(parser.mode, Mode::UntilClose) => return Ok(()),
                        Ok(0) => return Err(Failure::aborted()),
                        Ok(_) => {}
                        Err(error) => return Err(Failure::io("read", &error)),
                    },
                }
            }
            Err(code) => return Err(Failure::parse(&code)),
        }
    }
}

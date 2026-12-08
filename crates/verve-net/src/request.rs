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

use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc::UnboundedReceiver;
use verve_http1::{Action, Head, Mode, Parser};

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
pub(crate) async fn run(pool: Handle, request: Request, sink: Guarded, mut pulls: Pulls) {
    let outcome = exchange(&pool, &request, &sink, &mut pulls).await;
    match outcome {
        Ok(()) => sink.end(),
        Err(failure) => sink.fail(&failure.code, failure.message),
    }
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
) -> Result<(), Failure> {
    let key = Arc::new(PoolKey::of(request)?);
    let mut bytes = None;
    let mut fresh = false;
    loop {
        let read = match pool.acquire(&key, fresh).await? {
            Lease::Exclusive(connection) => {
                let bytes = bytes.get_or_insert_with(|| wire::encode(request, &key));
                http1(pool, connection, request, bytes, sink, pulls).await
            }
            Lease::Shared(shared) => http2::answer(shared, request, sink, pulls).await,
        };
        match read {
            Ok(read) => {
                read.body.drain(sink, pulls).await?;
                return read.ended;
            }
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
) -> Result<Read, Attempt> {
    match answer(&mut connection.stream, request, bytes, sink, pulls).await {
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
    sink.head(head.status, head.reason, head.headers);
    let mut body = Body::new();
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
}

impl Body {
    pub(crate) fn new() -> Self {
        Self {
            chunks: VecDeque::new(),
            held: 0,
            credit: 0,
            free: PUSHED,
        }
    }

    /// Keeps a piece of the body, joined to the last chunk while that stays within [`CHUNK`].
    pub(crate) fn keep(&mut self, bytes: Vec<u8>) {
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

//! One request on its way: it takes a connection from its pool, writes itself, reads the head
//! and relays the body as the reader pulls it.
//!
//! The service reads a socket for a body only while the reader has a pull outstanding, and a
//! pull answers with one chunk of at most 64 KB. A request that is cancelled is dropped where it
//! stands, so a body that is not finished closes its connection.

use std::sync::Arc;

use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc::UnboundedReceiver;
use verve_http1::{Action, Head, Mode, Parser};

use crate::failure::Failure;
use crate::guarded::Guarded;
use crate::pool::{Handle, PoolKey};
use crate::stream::{Stream, fill};
use crate::{Request, wire};

/// The pulls of a request that no chunk has answered yet, one message each.
pub(crate) type Pulls = UnboundedReceiver<()>;

/// Runs `request` to its end, and tells `sink` how it ended.
pub(crate) async fn run(pool: Handle, request: Request, sink: Guarded, mut pulls: Pulls) {
    let outcome = exchange(&pool, &request, &sink, &mut pulls).await;
    match outcome {
        Ok(()) => sink.end(),
        Err(failure) => sink.fail(&failure.code, failure.message),
    }
}

/// Why an attempt on a connection stopped.
enum Attempt {
    /// The connection closed before a byte of the answer came: one taken from the idle list was
    /// closed by the server while it idled, and the request is worth sending once more.
    Lost(Failure),
    Failed(Failure),
}

/// Sends the request on a connection of its pool. One taken from the idle list that was dropped
/// before it answered is tried again, once, on a connection that has just come up: whatever the
/// method, as Chromium does.
async fn exchange(
    pool: &Handle,
    request: &Request,
    sink: &Guarded,
    pulls: &mut Pulls,
) -> Result<(), Failure> {
    let key = Arc::new(PoolKey::of(request)?);
    let bytes = wire::encode(request, &key);
    let mut fresh = false;
    loop {
        let mut connection = pool.acquire(&key, fresh).await?;
        let reused = connection.reused;
        match answer(&mut connection.stream, request, &bytes, sink, pulls).await {
            Ok(keep) => {
                if keep {
                    connection.used = true;
                    pool.release(connection);
                }
                return Ok(());
            }
            Err(Attempt::Lost(_)) if reused => fresh = true,
            Err(Attempt::Lost(failure) | Attempt::Failed(failure)) => return Err(failure),
        }
    }
}

/// Writes the request and relays the answer: whether the connection can carry another request.
async fn answer(
    stream: &mut Stream,
    request: &Request,
    bytes: &[u8],
    sink: &Guarded,
    pulls: &mut Pulls,
) -> Result<bool, Attempt> {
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
    relay_body(stream, &mut parser, sink, pulls)
        .await
        .map_err(Attempt::Failed)?;
    Ok(keep && parser.buffer.is_empty())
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

/// Hands the body to the sink, a chunk for each pull, reading the socket only for a pull.
async fn relay_body(
    stream: &mut Stream,
    parser: &mut Parser,
    sink: &Guarded,
    pulls: &mut Pulls,
) -> Result<(), Failure> {
    // Whether a pull has been taken and no chunk has answered it.
    let mut taken = false;
    loop {
        match parser.step() {
            Ok(Some(Action::Body(bytes))) => {
                take(pulls, &mut taken).await?;
                taken = false;
                sink.chunk(bytes);
            }
            Ok(Some(Action::End)) => return Ok(()),
            Ok(Some(_)) => {}
            Ok(None) => {
                take(pulls, &mut taken).await?;
                match fill(stream, &mut parser.buffer).await {
                    Ok(0) if matches!(parser.mode, Mode::UntilClose) => return Ok(()),
                    Ok(0) => return Err(Failure::aborted()),
                    Ok(_) => {}
                    Err(error) => return Err(Failure::io("read", &error)),
                }
            }
            Err(code) => return Err(Failure::parse(&code)),
        }
    }
}

/// Waits for a pull, unless one is taken already.
async fn take(pulls: &mut Pulls, taken: &mut bool) -> Result<(), Failure> {
    if !*taken {
        pulls.recv().await.ok_or_else(Failure::stopped)?;
        *taken = true;
    }
    Ok(())
}

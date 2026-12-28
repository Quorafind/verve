//! HTTP/2: a connection whose TLS handshake chose `h2` carries every request of its pool, each on
//! a stream of its own.
//!
//! The pool keeps the connection as a [`Session`] and gives each request a lease of it
//! (`pool::Shared`). The `h2` crate does the framing, HPACK and flow control, and queues a stream
//! the server's `MAX_CONCURRENT_STREAMS` has no room for yet until one ends. A body is read ahead
//! of its reader and handed over as an HTTP/1.1 one is ([`Body`]); the window of its stream is
//! released as the service takes the data, so the server may have up to a window more in flight.
//!
//! A server that says `GOAWAY` takes no more streams on the connection. A request it did not take,
//! or one it refused with `REFUSED_STREAM`, is sent once more, on another connection or stream;
//! any other `RST_STREAM` fails only its own request.

use std::future::poll_fn;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};

use bytes::Bytes;
use h2::client::{self, Connection, ResponseFuture, SendRequest};
use h2::{Reason, RecvStream, SendStream};
use http::header::{CONTENT_LENGTH, HeaderMap, HeaderName, HeaderValue};
use http::{Method, Response, Uri};
use tokio::time::Instant;
use url::Position;

use crate::failure::Failure;
use crate::guarded::Guarded;
use crate::pool::Shared;
use crate::request::{Attempt, Body, Keeping, Pulls, READ_AHEAD, Read};
use crate::stream::Stream;
use crate::{Request, wire};

/// The window of each stream: how much of a body the server may send before the service has taken
/// it. Chromium's: 6 MB.
const STREAM_WINDOW: u32 = 6 * 1024 * 1024;

/// The window of the connection, which its streams share. Chromium's: 15 MB.
const CONNECTION_WINDOW: u32 = 15 * 1024 * 1024;

/// The largest head the service takes, as Chromium: 256 KB.
const HEAD_LIMIT: u32 = 256 * 1024;

/// The headers that belong to an HTTP/1.1 connection and have no place in HTTP/2 (RFC 9113
/// §8.2.2). `Host` becomes `:authority`.
const CONNECTION_SPECIFIC: [&str; 6] = [
    "connection",
    "keep-alive",
    "proxy-connection",
    "transfer-encoding",
    "upgrade",
    "host",
];

/// An HTTP/2 connection whose preface is sent, not running yet.
pub(crate) struct Handshaken {
    sender: SendRequest<Bytes>,
    connection: Connection<Stream, Bytes>,
}

/// Starts HTTP/2 on a connection whose TLS handshake chose it.
pub(crate) async fn handshake(stream: Stream) -> Result<Handshaken, Failure> {
    let (sender, connection) = client::Builder::new()
        .initial_window_size(STREAM_WINDOW)
        .initial_connection_window_size(CONNECTION_WINDOW)
        .max_header_list_size(HEAD_LIMIT)
        .enable_push(false)
        .handshake(stream)
        .await
        .map_err(|error| failure(&error))?;
    Ok(Handshaken { sender, connection })
}

impl Handshaken {
    /// Runs the connection on a task of its own, which drops `held` when the connection ends.
    pub(crate) fn run<H: Send + 'static>(self, held: H) -> Session {
        let state = Arc::new(State::new());
        let ended = Arc::clone(&state);
        let connection = self.connection;
        tokio::spawn(async move {
            // How the connection ended reaches each request through its own stream.
            let _ = connection.await;
            ended.closed.store(true, Ordering::Release);
            drop(held);
        });
        Session {
            sender: self.sender,
            state,
        }
    }
}

/// A running HTTP/2 connection, as its pool keeps it. Dropping it leaves the connection to the
/// requests that hold a lease of it, and the connection closes once they are done.
pub(crate) struct Session {
    pub sender: SendRequest<Bytes>,
    pub state: Arc<State>,
}

/// What the pool and the requests on a session know of it.
pub(crate) struct State {
    /// The connection has ended.
    closed: AtomicBool,
    /// No new stream goes on it: the server said `GOAWAY`, or a request found it broken.
    retired: AtomicBool,
    streams: Mutex<Streams>,
}

struct Streams {
    /// The leases given out and not dropped yet.
    active: usize,
    /// Whether a stream was submitted. A cancelled lease need not open a stream.
    used: bool,
    /// When the last lease was dropped, or the session came up.
    quiet_since: Instant,
}

impl State {
    fn new() -> Self {
        Self {
            closed: AtomicBool::new(false),
            retired: AtomicBool::new(false),
            streams: Mutex::new(Streams {
                active: 0,
                used: false,
                quiet_since: Instant::now(),
            }),
        }
    }

    fn streams(&self) -> MutexGuard<'_, Streams> {
        self.streams.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a new request may go on it.
    pub(crate) fn is_usable(&self) -> bool {
        !self.closed.load(Ordering::Acquire) && !self.retired.load(Ordering::Acquire)
    }

    /// Takes no more requests.
    pub(crate) fn retire(&self) {
        self.retired.store(true, Ordering::Release);
    }

    /// A lease is given: whether the session had already carried a request.
    pub(crate) fn begin(&self) -> bool {
        let mut streams = self.streams();
        streams.active += 1;
        streams.used
    }

    // 冷启动时样式会先提交，租约顺序不再代表流的顺序。只在冷批次
    // 核对实际流号。后续租约已确认连接用过，不再读取流号或重复加锁。
    fn submitted(&self, stream: &SendStream<Bytes>) -> bool {
        let reused = stream.stream_id().as_u32() != 1;
        if !reused {
            self.streams().used = true;
        }
        reused
    }

    /// A lease is dropped: whether it was the last one out.
    pub(crate) fn end(&self) -> bool {
        let mut streams = self.streams();
        streams.active = streams.active.saturating_sub(1);
        if streams.active > 0 {
            return false;
        }
        streams.quiet_since = Instant::now();
        true
    }

    /// Since when no request has held it, and whether one ever has; `None` while one does.
    pub(crate) fn quiet(&self) -> Option<(Instant, bool)> {
        let streams = self.streams();
        (streams.active == 0).then_some((streams.quiet_since, streams.used))
    }
}

/// Sends `request` on a stream of the session `shared` leases, gives the sink the head, and reads
/// the body ahead of the reader.
pub(crate) async fn answer(
    mut shared: Shared,
    request: &Request,
    sink: &Guarded,
    pulls: &mut Pulls,
    keeping: &mut Keeping,
) -> Result<Read, Attempt> {
    let head = head_of(request).map_err(Attempt::Failed)?;
    let opening = shared.before_headers().await;
    let lost = |error: h2::Error| {
        let used = shared.reused || shared.state.streams().used;
        before_head(&shared, &error, used)
    };
    let mut sender = shared.sender.clone().ready().await.map_err(lost)?;
    let upload = request.body.as_deref().filter(|body| !body.is_empty());
    let (response, send) = sender.send_request(head, upload.is_none()).map_err(lost)?;
    let reused = shared.reused || shared.state.submitted(&send);
    drop(opening);
    let response = match upload {
        None => response.await,
        Some(body) => while_sending(response, send, Bytes::copy_from_slice(body)).await,
    }
    .map_err(|error| before_head(&shared, &error, reused))?;
    let (parts, mut stream) = response.into_parts();
    let mut body = Body::new();
    keeping.head(
        sink,
        parts.status.as_u16(),
        String::new(),
        headers_of(&parts.headers),
        &mut body,
    );
    let ended = read_body(&mut stream, sink, pulls, &mut body)
        .await
        .map_err(|error| match error {
            Broken::Stream(error) => {
                retire_if_broken(&shared, &error);
                in_body(&error)
            }
            Broken::Stopped(failure) => failure,
        });
    Ok(Read { body, ended })
}

/// The head as `h2` sends it: the method, `:scheme`, `:authority` (the request's own `Host`, else
/// the URL's) and `:path`, then the request's headers lower-cased and without the ones of an
/// HTTP/1.1 connection, and the length of the body as HTTP/1.1 would send it.
fn head_of(request: &Request) -> Result<http::Request<()>, Failure> {
    let method = Method::from_bytes(request.method.as_bytes()).map_err(|_| {
        Failure::new(
            "ERR_INVALID_HTTP_TOKEN",
            format!("Method must be a valid HTTP token [\"{}\"]", request.method),
        )
    })?;
    let authority = request
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("host"))
        .map_or_else(|| wire::authority(&request.url), |(_, value)| value.clone());
    let uri = Uri::builder()
        .scheme(request.url.scheme())
        .authority(authority)
        .path_and_query(&request.url[Position::BeforePath..Position::AfterQuery])
        .build()
        .map_err(|_| Failure::new("ERR_INVALID_URL", format!("Invalid URL: {}", request.url)))?;
    let mut head = http::Request::new(());
    *head.method_mut() = method;
    *head.uri_mut() = uri;
    let headers = head.headers_mut();
    for (name, value) in &request.headers {
        let lower = name.to_ascii_lowercase();
        let trailers_only = lower == "te" && !value.trim().eq_ignore_ascii_case("trailers");
        if CONNECTION_SPECIFIC.contains(&lower.as_str()) || trailers_only {
            continue;
        }
        let name = HeaderName::from_bytes(lower.as_bytes()).map_err(|_| {
            Failure::new(
                "ERR_INVALID_HTTP_TOKEN",
                format!("Header name must be a valid HTTP token [\"{name}\"]"),
            )
        })?;
        let value = HeaderValue::from_bytes(&wire::bytes_of(value.clone())).map_err(|_| {
            Failure::new(
                "ERR_INVALID_CHAR",
                format!("Invalid character in header content [\"{name}\"]"),
            )
        })?;
        headers.append(name, value);
    }
    if let Some(length) = wire::content_length(request) {
        headers.insert(CONTENT_LENGTH, HeaderValue::from(length));
    }
    Ok(head)
}

/// A response's headers as the sink takes them: each value its own entry, each byte a character.
fn headers_of(headers: &HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(name, value)| {
            let text = value.as_bytes().iter().copied().map(char::from).collect();
            (name.as_str().to_owned(), text)
        })
        .collect()
}

/// Waits for the response while the body goes out as the windows allow. A server may answer
/// before it has the whole body: what is left of it is not sent.
async fn while_sending(
    response: ResponseFuture,
    mut send: SendStream<Bytes>,
    body: Bytes,
) -> Result<Response<RecvStream>, h2::Error> {
    let sending = upload(&mut send, body);
    let mut response = std::pin::pin!(response);
    let mut sending = std::pin::pin!(sending);
    let mut sent = false;
    loop {
        tokio::select! {
            answer = &mut response => return answer,
            // An upload that fails fails the stream, and the response says how.
            _ = &mut sending, if !sent => sent = true,
        }
    }
}

/// Sends `body` as the stream's and the connection's windows let it go, and ends the stream.
async fn upload(send: &mut SendStream<Bytes>, mut body: Bytes) -> Result<(), h2::Error> {
    while !body.is_empty() {
        send.reserve_capacity(body.len());
        let granted = match poll_fn(|context| send.poll_capacity(context)).await {
            Some(granted) => granted?,
            // The stream is closed: the server has answered, or reset it.
            None => return Ok(()),
        };
        if granted == 0 {
            continue;
        }
        let piece = body.split_to(granted.min(body.len()));
        send.send_data(piece, body.is_empty())?;
    }
    Ok(())
}

/// Why a body stopped before its end.
enum Broken {
    Stream(h2::Error),
    Stopped(Failure),
}

/// Reads the body into `body` while it holds less than [`READ_AHEAD`], and gives the reader what
/// it may have each time the stream has no more for now: `Ok` once the response is complete.
async fn read_body(
    stream: &mut RecvStream,
    sink: &Guarded,
    pulls: &mut Pulls,
    body: &mut Body,
) -> Result<(), Broken> {
    loop {
        // What has come already, joined into chunks as the pieces of one read are.
        while body.held < READ_AHEAD {
            match ready_data(stream) {
                Poll::Ready(Some(Ok(bytes))) => take(stream, body, bytes),
                Poll::Ready(Some(Err(error))) => return Err(Broken::Stream(error)),
                Poll::Ready(None) => return Ok(()),
                Poll::Pending => break,
            }
        }
        body.give(sink);
        if body.held >= READ_AHEAD {
            pulls
                .recv()
                .await
                .ok_or_else(|| Broken::Stopped(Failure::stopped()))?;
            body.credit += 1;
            continue;
        }
        tokio::select! {
            pull = pulls.recv() => {
                pull.ok_or_else(|| Broken::Stopped(Failure::stopped()))?;
                body.credit += 1;
            }
            data = stream.data() => match data {
                Some(Ok(bytes)) => take(stream, body, bytes),
                Some(Err(error)) => return Err(Broken::Stream(error)),
                None => return Ok(()),
            },
        }
    }
}

/// The next piece of the body if it has come, without waiting for one.
fn ready_data(stream: &mut RecvStream) -> Poll<Option<Result<Bytes, h2::Error>>> {
    // The waker does nothing: the `select!` that waits next registers the task's own.
    stream.poll_data(&mut Context::from_waker(Waker::noop()))
}

/// Keeps a piece of the body and gives its room in the windows back to the server.
fn take(stream: &mut RecvStream, body: &mut Body, bytes: Bytes) {
    // A stream that has ended has no window left to give back.
    let _ = stream.flow_control().release_capacity(bytes.len());
    body.keep(Vec::from(bytes));
}

/// What an error before the head means for the request. A request the server did not take (its
/// `GOAWAY` came first, or it answered `REFUSED_STREAM`) may be sent again, and so may one on a
/// session that had carried requests before and turned out broken: it may have broken while it
/// idled. A session that broke or is going away takes no more requests.
fn before_head(shared: &Shared, error: &h2::Error, reused: bool) -> Attempt {
    retire_if_broken(shared, error);
    let refused = (error.is_go_away() && error.is_remote())
        || (error.is_reset() && error.reason() == Some(Reason::REFUSED_STREAM));
    let broken = error.is_io() || error.is_go_away();
    if refused || (broken && reused) {
        Attempt::Lost(failure(error))
    } else {
        Attempt::Failed(failure(error))
    }
}

fn retire_if_broken(shared: &Shared, error: &h2::Error) {
    if error.is_io() || error.is_go_away() {
        shared.state.retire();
    }
}

/// An error in the middle of a body: the connection's end is `aborted`, as for HTTP/1.1.
fn in_body(error: &h2::Error) -> Failure {
    if error.is_io() {
        Failure::aborted()
    } else {
        failure(error)
    }
}

/// An `h2` error in Node's words: an I/O error as one, a `RST_STREAM` or `GOAWAY` by its code as
/// Node's `http2` names them.
fn failure(error: &h2::Error) -> Failure {
    if let Some(io) = error.get_io() {
        return Failure::io("read", io);
    }
    match error.reason() {
        Some(reason) if error.is_go_away() => Failure::new(
            "ERR_HTTP2_SESSION_ERROR",
            format!("Session closed with error code NGHTTP2_{reason:?}"),
        ),
        Some(reason) => Failure::new(
            "ERR_HTTP2_STREAM_ERROR",
            format!("Stream closed with error code NGHTTP2_{reason:?}"),
        ),
        None => Failure::new("ERR_HTTP2_ERROR", error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CacheMode, Route};

    fn request(url: &str, headers: &[(&str, &str)], body: Option<&[u8]>) -> Request {
        Request {
            id: 1,
            method: "POST".to_owned(),
            url: url::Url::parse(url).unwrap_or_else(|error| panic!("{error}")),
            headers: headers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            body: body.map(<[u8]>::to_vec),
            route: Route::Direct,
            lenient: false,
            credentials: false,
            cache: CacheMode::Default,
            partition: String::new(),
        }
    }

    #[test]
    fn a_head_drops_the_connection_headers_and_lower_cases_the_rest() {
        let head = head_of(&request(
            "https://a.test:8443/p?q=1#frag",
            &[
                ("Connection", "keep-alive"),
                ("Keep-Alive", "timeout=5"),
                ("Transfer-Encoding", "chunked"),
                ("Upgrade", "websocket"),
                ("Proxy-Connection", "keep-alive"),
                ("TE", "gzip"),
                ("X-Mixed-Case", "kept"),
                ("Accept", "*/*"),
            ],
            Some(b"abc"),
        ))
        .unwrap_or_else(|failure| panic!("{failure:?}"));
        assert_eq!(head.uri().to_string(), "https://a.test:8443/p?q=1");
        let names: Vec<_> = head.headers().keys().map(HeaderName::as_str).collect();
        // A body the request framed with chunks in HTTP/1.1 is framed by its stream.
        assert_eq!(names, ["x-mixed-case", "accept"]);
    }

    #[test]
    fn a_host_header_becomes_the_authority_and_te_trailers_is_kept() {
        let head = head_of(&request(
            "https://a.test/",
            &[("Host", "b.test:444"), ("te", "trailers")],
            None,
        ))
        .unwrap_or_else(|failure| panic!("{failure:?}"));
        assert_eq!(
            head.uri().authority().map(|a| a.as_str()),
            Some("b.test:444")
        );
        assert_eq!(head.headers()["te"], "trailers");
        assert!(!head.headers().contains_key("host"));
        assert_eq!(head.headers()["content-length"], "0");
    }

    #[test]
    fn a_header_value_that_cannot_be_sent_fails_the_request() {
        let failed = head_of(&request("https://a.test/", &[("x-a", "b\r\nc")], None))
            .expect_err("a value with a line break");
        assert_eq!(failed.code, "ERR_INVALID_CHAR");
    }
}

//! An HTTP/2 server on the loopback address, over TLS with ALPN `h2`, from the `h2` crate. It reads
//! each request whole, asks the test's handler how to answer, and counts what the tests look at:
//! the connections, the streams open at once, and the bytes of the bodies it sent.
#![allow(dead_code, clippy::unwrap_used)]

use std::future::poll_fn;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use h2::server::SendResponse;
use h2::{Reason, RecvStream, SendStream};
use tokio::net::TcpListener;
use tokio::runtime::Runtime;
use tokio::sync::{mpsc, oneshot};
use tokio_rustls::TlsAcceptor;

use super::Identity;

/// A request as the server read it.
#[derive(Debug)]
pub struct Asked {
    pub stream: u32,
    /// The connection it came on, counting from 0 in the order they were accepted.
    pub connection: usize,
    pub method: String,
    pub authority: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Asked {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(spelled, _)| spelled == name)
            .map(|(_, value)| value.as_str())
    }
}

/// How the server answers a request.
pub struct Answer {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// How long it waits before it answers.
    pub delay: Duration,
    /// It resets the stream with this code instead of answering.
    pub reset: Option<Reason>,
    /// It says `GOAWAY` before it answers: it answers this stream and those before it, and takes
    /// no new one on the connection.
    pub going_away: bool,
    /// Drops the underlying connection abruptly without sending `GOAWAY`.
    pub drop_connection: bool,
}

impl Answer {
    pub fn ok(body: impl Into<Vec<u8>>) -> Self {
        Self {
            status: 200,
            headers: Vec::new(),
            body: body.into(),
            delay: Duration::ZERO,
            reset: None,
            going_away: false,
            drop_connection: false,
        }
    }

    pub fn reset(reason: Reason) -> Self {
        Self {
            reset: Some(reason),
            ..Self::ok("")
        }
    }

    pub fn after(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    pub fn going_away(mut self) -> Self {
        self.going_away = true;
        self
    }

    pub fn drop_connection(mut self) -> Self {
        self.drop_connection = true;
        self
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }
}

type Handler = dyn Fn(&Asked) -> Answer + Send + Sync;

/// What the server has counted.
#[derive(Default)]
pub struct Counts {
    pub accepted: AtomicUsize,
    /// Streams whose request has been read and whose answer has not ended.
    pub open: AtomicUsize,
    /// The most streams that were open at once.
    pub peak: AtomicUsize,
    /// The bytes of response bodies sent.
    pub sent: AtomicUsize,
}

pub struct H2Server {
    pub port: u16,
    pub counts: Arc<Counts>,
    runtime: Option<Runtime>,
}

impl H2Server {
    /// A server for `identity` that offers `h2` in ALPN, and allows `max_streams` streams at once
    /// on each connection when it is given.
    pub fn start<F>(identity: &Identity, max_streams: Option<u32>, handler: F) -> Self
    where
        F: Fn(&Asked) -> Answer + Send + Sync + 'static,
    {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
        let port = listener.local_addr().unwrap().port();
        let acceptor = TlsAcceptor::from(identity.speaking(&[b"h2"]));
        let counts = Arc::new(Counts::default());
        let handler: Arc<Handler> = Arc::new(handler);
        let shared = Arc::clone(&counts);
        runtime.spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let index = shared.accepted.fetch_add(1, Ordering::SeqCst);
                let (acceptor, handler, counts) =
                    (acceptor.clone(), Arc::clone(&handler), Arc::clone(&shared));
                tokio::spawn(async move {
                    let Ok(tls) = acceptor.accept(tcp).await else {
                        return;
                    };
                    serve(index, tls, max_streams, handler, counts).await;
                });
            }
        });
        Self {
            port,
            counts,
            runtime: Some(runtime),
        }
    }

    pub fn accepted(&self) -> usize {
        self.counts.accepted.load(Ordering::SeqCst)
    }

    pub fn peak(&self) -> usize {
        self.counts.peak.load(Ordering::SeqCst)
    }

    pub fn sent(&self) -> usize {
        self.counts.sent.load(Ordering::SeqCst)
    }
}

impl Drop for H2Server {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

async fn serve<T>(
    index: usize,
    io: T,
    max_streams: Option<u32>,
    handler: Arc<Handler>,
    counts: Arc<Counts>,
) where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut builder = h2::server::Builder::new();
    builder.max_header_list_size(256 * 1024);
    if let Some(max) = max_streams {
        builder.max_concurrent_streams(max);
    }
    let Ok(mut connection) = builder.handshake::<_, Bytes>(io).await else {
        return;
    };
    // A stream that is to say `GOAWAY` asks the connection to, and answers once it is said.
    let (go_away, mut asked) = mpsc::unbounded_channel::<oneshot::Sender<()>>();
    let (abort_tx, mut abort_rx) = mpsc::unbounded_channel::<oneshot::Sender<()>>();
    let mut said = Vec::new();
    loop {
        tokio::select! {
            next = connection.accept() => match next {
                Some(Ok((request, respond))) => {
                    let (handler, counts, go_away, abort_tx) = (
                        Arc::clone(&handler),
                        Arc::clone(&counts),
                        go_away.clone(),
                        abort_tx.clone(),
                    );
                    tokio::spawn(stream(index, request, respond, handler, counts, go_away, abort_tx));
                }
                _ => return,
            },
            Some(done) = asked.recv() => said.push(done),
            Some(dropped) = abort_rx.recv() => {
                // Close the underlying TLS/TCP transport before the requesting stream drops its
                // `SendResponse`, so `h2` cannot flush an implicit `RST_STREAM(CANCEL)` first.
                drop(connection);
                let _ = dropped.send(());
                return;
            }
        }
        for done in said.drain(..) {
            // `GOAWAY` naming the last stream there may be, then, a round trip later, the last
            // stream it took: the streams it has taken are still answered.
            connection.graceful_shutdown();
            let _ = done.send(());
        }
    }
}

async fn stream(
    connection: usize,
    request: http::Request<RecvStream>,
    mut respond: SendResponse<Bytes>,
    handler: Arc<Handler>,
    counts: Arc<Counts>,
    go_away: mpsc::UnboundedSender<oneshot::Sender<()>>,
    abort_tx: mpsc::UnboundedSender<oneshot::Sender<()>>,
) {
    let (parts, mut body) = request.into_parts();
    let mut bytes = Vec::new();
    while let Some(Ok(piece)) = body.data().await {
        let _ = body.flow_control().release_capacity(piece.len());
        bytes.extend_from_slice(&piece);
    }
    let asked = Asked {
        stream: respond.stream_id().as_u32(),
        connection,
        method: parts.method.to_string(),
        authority: parts
            .uri
            .authority()
            .map(ToString::to_string)
            .unwrap_or_default(),
        path: parts
            .uri
            .path_and_query()
            .map(ToString::to_string)
            .unwrap_or_default(),
        headers: parts
            .headers
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_owned(),
                    String::from_utf8_lossy(value.as_bytes()).into_owned(),
                )
            })
            .collect(),
        body: bytes,
    };
    let open = counts.open.fetch_add(1, Ordering::SeqCst) + 1;
    counts.peak.fetch_max(open, Ordering::SeqCst);
    let answer = handler(&asked);
    if answer.going_away {
        let (done, said) = oneshot::channel();
        if go_away.send(done).is_ok() {
            let _ = said.await;
        }
    }
    if !answer.delay.is_zero() {
        tokio::time::sleep(answer.delay).await;
    }
    if answer.drop_connection {
        let (dropped_tx, dropped_rx) = oneshot::channel();
        if abort_tx.send(dropped_tx).is_ok() {
            let _ = dropped_rx.await;
        }
        drop(respond);
        counts.open.fetch_sub(1, Ordering::SeqCst);
        return;
    }
    if let Some(reason) = answer.reset {
        respond.send_reset(reason);
    } else {
        let mut response = http::Response::builder().status(answer.status);
        for (name, value) in &answer.headers {
            response = response.header(name, value);
        }
        let end = answer.body.is_empty();
        if let Ok(mut send) = respond.send_response(response.body(()).unwrap(), end)
            && !end
        {
            send_all(&mut send, Bytes::from(answer.body), &counts).await;
        }
    }
    counts.open.fetch_sub(1, Ordering::SeqCst);
}

/// Sends `body` in pieces of at most 16 KB as the client's windows allow, counting each.
async fn send_all(send: &mut SendStream<Bytes>, mut body: Bytes, counts: &Counts) {
    while !body.is_empty() {
        send.reserve_capacity(body.len().min(16 * 1024));
        let Some(Ok(granted)) = poll_fn(|context| send.poll_capacity(context)).await else {
            return;
        };
        if granted == 0 {
            continue;
        }
        let piece = body.split_to(granted.min(body.len()));
        counts.sent.fetch_add(piece.len(), Ordering::SeqCst);
        if send.send_data(piece, body.is_empty()).is_err() {
            return;
        }
    }
}

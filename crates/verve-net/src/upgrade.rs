//! Full-duplex HTTP/1.1 `Upgrade` transport (for WebSockets) running on `verve-net`'s Tokio
//! runtime, reusing its Happy Eyeballs dialer, proxy `CONNECT` tunnels, and `rustls` root store.

use std::pin::pin;
use std::sync::{Arc, Mutex, PoisonError};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc::Receiver;
use tokio::time::timeout;
use url::Url;
use verve_http1::{Action, Parser};

use crate::Route;
use crate::connect::Dialer;
use crate::failure::Failure;
use crate::stream::{Stream, fill};

const READ_CHUNK: usize = 64 * 1024;

/// An HTTP/1.1 `Upgrade` handshake request (e.g. RFC 6455 WebSocket).
pub struct UpgradeRequest {
    /// Unique identifier matching [`crate::NetService::write_upgrade`], `close_upgrade`, and
    /// `cancel_upgrade`.
    pub id: u64,
    /// `ws:`, `wss:`, `http:`, or `https:`.
    pub url: Url,
    /// Upgrade headers in wire order. `Host` is added automatically when absent.
    pub headers: Vec<(String, String)>,
    /// Direct or HTTP proxy route (`CONNECT` tunnel is used for both plain and TLS upgrades).
    pub route: Route,
}

/// Callback sink receiving an upgraded stream's HTTP response head and raw duplex byte frames.
pub trait UpgradeSink: Send {
    /// Called once with the server's final response head. Return `true` to keep the upgraded
    /// stream open and start pumping raw bytes, or `false` to abort immediately (without calling
    /// `closed` or `fail`).
    fn head(&mut self, status: u16, reason: String, headers: Vec<(String, String)>) -> bool;
    /// Raw bytes received after the `101 Switching Protocols` head.
    fn data(&mut self, bytes: Vec<u8>);
    /// Peer closed the upgraded connection cleanly (EOF).
    fn closed(self: Box<Self>);
    /// Connection, handshake, or I/O failed.
    fn fail(self: Box<Self>, code: &str, message: String);
}

enum State {
    Ready(Box<dyn UpgradeSink>),
    Calling,
    Done,
}

/// Cancel-safe wrapper around [`UpgradeSink`] guaranteeing no callback begins after `withdraw()`.
#[derive(Clone)]
pub(crate) struct GuardedUpgrade(Arc<Mutex<State>>);

impl GuardedUpgrade {
    pub(crate) fn new(sink: Box<dyn UpgradeSink>) -> Self {
        Self(Arc::new(Mutex::new(State::Ready(sink))))
    }

    pub(crate) fn is(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub(crate) fn withdraw(&self) {
        let mut guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = State::Done;
    }

    fn lend<R>(&self, default: R, call: impl FnOnce(&mut dyn UpgradeSink) -> R) -> R {
        let mut sink = {
            let mut guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            match std::mem::replace(&mut *guard, State::Calling) {
                State::Ready(sink) => sink,
                other => {
                    *guard = other;
                    return default;
                }
            }
        };
        let out = call(sink.as_mut());
        let mut guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(*guard, State::Calling) {
            *guard = State::Ready(sink);
        }
        out
    }

    fn take(&self) -> Option<Box<dyn UpgradeSink>> {
        let mut guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        match std::mem::replace(&mut *guard, State::Done) {
            State::Ready(sink) => Some(sink),
            _ => None,
        }
    }

    pub(crate) fn head(&self, status: u16, reason: String, headers: Vec<(String, String)>) -> bool {
        self.lend(false, |sink| sink.head(status, reason, headers))
    }

    pub(crate) fn data(&self, bytes: Vec<u8>) {
        self.lend((), |sink| sink.data(bytes));
    }

    pub(crate) fn closed(&self) {
        if let Some(sink) = self.take() {
            sink.closed();
        }
    }

    pub(crate) fn fail(&self, failure: &Failure) {
        if let Some(sink) = self.take() {
            sink.fail(&failure.code, failure.message.clone());
        }
    }
}

pub(crate) async fn run(
    dialer: Arc<Dialer>,
    request: UpgradeRequest,
    sink: GuardedUpgrade,
    writes: Receiver<Vec<u8>>,
) {
    let target = match parse_target(&request.url) {
        Ok(target) => target,
        Err(err) => {
            sink.fail(&err);
            return;
        }
    };
    let mut stream = match dialer
        .open_upgrade(&target.host, target.port, target.secure, &request.route)
        .await
    {
        Ok(stream) => stream,
        Err(err) => {
            sink.fail(&err);
            return;
        }
    };
    let (head, leftover) = match timeout(
        dialer.connect_timeout(),
        handshake(&mut stream, &target, &request.headers),
    )
    .await
    {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => {
            sink.fail(&err);
            return;
        }
        Err(_) => {
            sink.fail(&Failure::timed_out(&format!(
                "{}:{}",
                target.host, target.port
            )));
            return;
        }
    };
    if !sink.head(head.status, head.reason, head.headers) {
        sink.withdraw();
        return;
    }
    if !leftover.is_empty() {
        sink.data(leftover);
    }
    pump(stream, sink, writes).await;
}

struct Target {
    secure: bool,
    host: String,
    port: u16,
    host_header: String,
    path_and_query: String,
}

fn parse_target(url: &Url) -> Result<Target, Failure> {
    let secure = match url.scheme() {
        "wss" | "https" => true,
        "ws" | "http" => false,
        other => {
            return Err(Failure::new(
                "ERR_INVALID_PROTOCOL",
                format!("Unsupported upgrade protocol: {other}:"),
            ));
        }
    };
    let host = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| Failure::new("ERR_INVALID_URL", format!("Invalid URL: {url}")))?
        .to_owned();
    let default_port = if secure { 443 } else { 80 };
    let port = url.port().unwrap_or(default_port);
    let host_header = if port == default_port {
        host.clone()
    } else {
        format!("{host}:{port}")
    };
    let path_and_query = match url.query() {
        Some(q) => format!("{}?{q}", url.path()),
        None => url.path().to_owned(),
    };
    Ok(Target {
        secure,
        host,
        port,
        host_header,
        path_and_query,
    })
}

async fn handshake(
    stream: &mut Stream,
    target: &Target,
    headers: &[(String, String)],
) -> Result<(verve_http1::Head, Vec<u8>), Failure> {
    let mut head_bytes = format!("GET {} HTTP/1.1\r\n", target.path_and_query).into_bytes();
    let has_host = headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("host"));
    if !has_host {
        head_bytes.extend_from_slice(b"Host: ");
        head_bytes.extend_from_slice(target.host_header.as_bytes());
        head_bytes.extend_from_slice(b"\r\n");
    }
    for (name, value) in headers {
        head_bytes.extend_from_slice(name.as_bytes());
        head_bytes.extend_from_slice(b": ");
        head_bytes.extend_from_slice(value.as_bytes());
        head_bytes.extend_from_slice(b"\r\n");
    }
    head_bytes.extend_from_slice(b"\r\n");
    stream
        .write_all(&head_bytes)
        .await
        .map_err(|err| Failure::io("write", &err))?;
    stream
        .flush()
        .await
        .map_err(|err| Failure::io("write", &err))?;

    let mut parser = Parser::new(true);
    parser.lenient = true;
    loop {
        match parser.step() {
            Ok(Some(Action::Head(head))) => {
                let leftover = std::mem::take(&mut parser.buffer);
                return Ok((head, leftover));
            }
            Ok(Some(_)) => {}
            Ok(None) => match fill(stream, &mut parser.buffer).await {
                Ok(0) => return Err(Failure::hang_up()),
                Ok(_) => {}
                Err(err) => return Err(Failure::io("read", &err)),
            },
            Err(code) => return Err(Failure::parse(&code)),
        }
    }
}

async fn pump(stream: Stream, sink: GuardedUpgrade, writes: Receiver<Vec<u8>>) {
    let (reader, writer) = tokio::io::split(stream);
    let mut read = pin!(read_loop(reader, sink.clone()));
    let mut write = pin!(write_loop(writer, writes));
    let outcome = tokio::select! {
        r = &mut read => r,
        w = &mut write => match w {
            Ok(()) => read.await,
            Err(err) => Err(err),
        },
    };
    match outcome {
        Ok(()) => sink.closed(),
        Err(err) => sink.fail(&err),
    }
}

async fn read_loop<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    sink: GuardedUpgrade,
) -> Result<(), Failure> {
    let mut buf = vec![0u8; READ_CHUNK];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => return Ok(()),
            Ok(n) => sink.data(buf[..n].to_vec()),
            Err(err) => return Err(Failure::io("read", &err)),
        }
    }
}

async fn write_loop<W: tokio::io::AsyncWrite + Unpin>(
    mut writer: W,
    mut writes: Receiver<Vec<u8>>,
) -> Result<(), Failure> {
    while let Some(bytes) = writes.recv().await {
        writer
            .write_all(&bytes)
            .await
            .map_err(|err| Failure::io("write", &err))?;
        writer
            .flush()
            .await
            .map_err(|err| Failure::io("write", &err))?;
    }
    let _ = writer.shutdown().await;
    Ok(())
}

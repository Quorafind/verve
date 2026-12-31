//! One mio poller per realm. Read credits bound queued plaintext to one chunk per socket;
//! listeners likewise accept only after the preceding accept has reached JavaScript.

#[cfg(not(target_arch = "wasm32"))]
mod dns;
#[cfg(not(target_arch = "wasm32"))]
mod poll;
#[cfg(not(target_arch = "wasm32"))]
mod tcp;
#[cfg(not(target_arch = "wasm32"))]
mod tls;
#[cfg(not(target_arch = "wasm32"))]
mod tunnel;
#[cfg(not(target_arch = "wasm32"))]
mod udp;

#[cfg(all(not(target_arch = "wasm32"), feature = "node"))]
use mio::net::{TcpListener, TcpStream};
#[cfg(not(target_arch = "wasm32"))]
use mio::{Poll, Token, Waker};
#[cfg(not(target_arch = "wasm32"))]
use std::thread;
use std::{
    io,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
};

pub(crate) type Id = u64;

pub(crate) enum Command {
    Connect(Id, String, u16, u8),
    /// A connection to a target through a proxy: the target is what permissions are checked
    /// against, and it is never resolved here.
    ConnectVia(Id, String, u16, super::proxy::Via),
    /// The proxies the embedder configured, which need no outbound rule of their own.
    Proxies(Vec<(String, u16)>),
    Listen(Id, SocketAddr, i32, bool),
    Accept(Id),
    Adopt(Id, Id),
    Read(Id, bool),
    Write(Id, Vec<u8>),
    End(Id),
    Close(Id),
    NoDelay(Id, bool),
    KeepAlive(Id, bool, u64),
    Timeout(Id, u64),
    Dns(Id, super::dns::Query),
    DnsResult(Id, Result<super::dns::Answer, String>),
    TlsClient(Id, super::tls::Options),
    TlsServer(Id, super::tls::Options),
    TlsAuthorize(Id),
    UdpBind(Id, SocketAddr, bool),
    UdpSend(Id, Id, String, u16, Vec<u8>),
    UdpConnect(Id, Id, String, u16),
    UdpOption(Id, String, String, String),
    /// The parent's end of a child process's pipe, to be polled like a socket.
    #[cfg(feature = "node")]
    Pipe(Id, crate::child_process::Io, crate::child_process::Flow),
    /// Writes bytes along with an ancillary file descriptor over a Unix IPC socketpair.
    #[cfg(all(unix, feature = "node"))]
    PipeWriteWithFd(Id, Vec<u8>, std::os::fd::OwnedFd),
    /// Exports a live TCP socket or listener for IPC handle transfer.
    #[cfg(feature = "node")]
    ExportHandle {
        id: Id,
        target_pid: u32,
        keep_open: bool,
        reply: mpsc::SyncSender<
            Result<
                (
                    crate::child_process::HandleKind,
                    crate::child_process::ExportedHandle,
                ),
                String,
            >,
        >,
    },
    /// Registers an already-connected TCP stream transferred over IPC.
    #[cfg(all(not(target_arch = "wasm32"), feature = "node"))]
    ImportSocket(Id, TcpStream),
    /// Registers an already-listening TCP listener transferred over IPC.
    #[cfg(all(not(target_arch = "wasm32"), feature = "node"))]
    ImportListener(Id, TcpListener),
    /// A child process to report on when it ends.
    #[cfg(feature = "node")]
    Track(Id, crate::child_process::Process),
    /// Signal a tracked child process.
    #[cfg(feature = "node")]
    Kill(Id, i32),
    /// A tracked child process may have ended: Windows' wake-up from its wait callback. On Unix
    /// the reactor looks at every turn.
    #[cfg(all(windows, feature = "node"))]
    Reap,
    Stop,
}

#[derive(Debug)]
pub(crate) enum Event {
    Connected(SocketAddr, SocketAddr),
    Listening(SocketAddr),
    Accepted(Id, SocketAddr, SocketAddr),
    Data(Vec<u8>),
    #[cfg(unix)]
    DataWithFds(Vec<u8>, Vec<std::os::fd::OwnedFd>),
    Written(usize),
    Finished,
    End,
    Closed,
    Timeout,
    Secure(super::tls::SessionInfo),
    Dns(Result<super::dns::Answer, String>),
    Datagram(Vec<u8>, SocketAddr),
    /// A datagram went out, or failed with this code on its way to the address, if it had one.
    DatagramSent(Id, Result<usize, (&'static str, Option<SocketAddr>)>),
    DatagramConnected(SocketAddr, SocketAddr),
    DatagramBuffers(usize, usize),
    Error(String, String),
    /// A call of the system failed with this code.
    Failed(&'static str),
    /// A child process ended: with this exit code, or because of this signal.
    Exited(Option<i64>, Option<i32>),
    /// The proxy answered a `CONNECT` with this status rather than 200.
    TunnelRefused(u16, String),
}

#[derive(Clone)]
pub(crate) struct Sender {
    tx: mpsc::Sender<Command>,
    #[cfg(not(target_arch = "wasm32"))]
    wake: Arc<Waker>,
}

impl Sender {
    pub fn send(&self, command: Command) {
        let _ = self.tx.send(command);
        #[cfg(not(target_arch = "wasm32"))]
        let _ = self.wake.wake();
    }
}

#[derive(Default)]
pub(crate) struct Counters {
    pub reactor_threads: AtomicUsize,
    pub dns_threads: AtomicUsize,
    pub open_sockets: AtomicUsize,
    pub queued_read_bytes: AtomicUsize,
    pub(super) stopped: AtomicBool,
}

pub(super) struct ThreadCount<'a>(&'a AtomicUsize);

impl<'a> ThreadCount<'a> {
    pub(super) fn new(value: &'a AtomicUsize) -> Self {
        value.fetch_add(1, Ordering::Relaxed);
        Self(value)
    }
}

impl Drop for ThreadCount<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(crate) struct Output {
    tx: mpsc::Sender<(Id, Event)>,
    pub(super) counters: Arc<Counters>,
    wake: Arc<crate::WakeSlot>,
}

impl Output {
    pub(crate) fn send(&self, event: (Id, Event)) -> Result<(), ()> {
        let n = match &event.1 {
            Event::Data(bytes) | Event::Datagram(bytes, _) => bytes.len(),
            #[cfg(unix)]
            Event::DataWithFds(bytes, _) => bytes.len(),
            _ => 0,
        };
        self.counters
            .queued_read_bytes
            .fetch_add(n, Ordering::Relaxed);
        let result = self.tx.send(event).map_err(|_| ());
        if result.is_ok() {
            self.wake.wake();
        } else {
            self.counters
                .queued_read_bytes
                .fetch_sub(n, Ordering::Relaxed);
        }
        result
    }
}

pub(crate) struct Reactor {
    pub events: mpsc::Receiver<(Id, Event)>,
    pub sender: Sender,
    pub counters: Arc<Counters>,
}

impl Reactor {
    #[cfg(target_arch = "wasm32")]
    pub fn new(
        _permissions: super::Permissions,
        _proxies: Vec<(String, u16)>,
        _host: Arc<crate::WakeSlot>,
    ) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "native sockets are unavailable on wasm32",
        ))
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn new(
        permissions: super::Permissions,
        proxies: Vec<(String, u16)>,
        host: Arc<crate::WakeSlot>,
    ) -> io::Result<Self> {
        let poll = Poll::new()?;
        let wake = Arc::new(Waker::new(poll.registry(), Token(0))?);
        let (tx, commands) = mpsc::channel();
        let (out, events) = mpsc::channel();
        let counters = Arc::new(Counters::default());
        let out = Output {
            tx: out,
            counters: counters.clone(),
            wake: host,
        };
        let sender = Sender { tx, wake };
        let dns_tx = dns::spawn_workers(sender.clone(), counters.clone())?;
        thread::Builder::new()
            .name("verve-network".into())
            .spawn(move || {
                let counters = out.counters.clone();
                let _count = ThreadCount::new(&counters.reactor_threads);
                let mut reactor =
                    poll::ReactorLoop::new(poll, commands, out, dns_tx, permissions, proxies);
                reactor.run();
            })?;
        Ok(Self {
            events,
            sender,
            counters,
        })
    }

    pub fn send(&self, command: Command) {
        self.sender.send(command);
    }
}

impl Drop for Reactor {
    fn drop(&mut self) {
        self.counters.stopped.store(true, Ordering::Release);
        self.sender.send(Command::Stop);
    }
}

pub(super) fn error_code(error: &io::Error) -> &'static str {
    #[cfg(feature = "node")]
    if let Some(name) = crate::os::errno_name(error) {
        return name;
    }
    // `WSAEMSGSIZE`, which has no kind of its own.
    if cfg!(windows) && error.raw_os_error() == Some(10040) {
        return "EMSGSIZE";
    }
    match error.kind() {
        io::ErrorKind::ConnectionRefused => "ECONNREFUSED",
        io::ErrorKind::ConnectionReset => "ECONNRESET",
        io::ErrorKind::ConnectionAborted => "ECONNABORTED",
        io::ErrorKind::AddrInUse => "EADDRINUSE",
        io::ErrorKind::AddrNotAvailable => "EADDRNOTAVAIL",
        io::ErrorKind::PermissionDenied => "EACCES",
        io::ErrorKind::TimedOut => "ETIMEDOUT",
        io::ErrorKind::BrokenPipe => "EPIPE",
        io::ErrorKind::HostUnreachable => "EHOSTUNREACH",
        io::ErrorKind::NetworkUnreachable => "ENETUNREACH",
        io::ErrorKind::NetworkDown => "ENETDOWN",
        io::ErrorKind::NotConnected => "ENOTCONN",
        io::ErrorKind::InvalidInput => "EINVAL",
        _ => "EIO",
    }
}

pub(super) fn send_error(out: &Output, id: Id, e: io::Error) {
    if e.raw_os_error().is_some() {
        let _ = out.send((id, Event::Failed(error_code(&e))));
        return;
    }
    let message = e.to_string();
    let tls_code = message
        .split_once(": ")
        .map(|(code, _)| code)
        .filter(|code| {
            code.starts_with("ERR_TLS_")
                || code.starts_with("ERR_SSL_")
                || code.starts_with("CERT_")
                || code.starts_with("UNABLE_TO_")
                || code.starts_with("DEPTH_ZERO_")
                || code.starts_with("SELF_SIGNED_")
        });
    let _ = out.send((
        id,
        Event::Error(tls_code.unwrap_or_else(|| error_code(&e)).into(), message),
    ));
}

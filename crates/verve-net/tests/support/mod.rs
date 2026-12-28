//! What the network service's tests stand on: servers on the loopback address (plain, TLS and a
//! proxy), and a sink that collects what a request is answered with. Every socket binds
//! `127.0.0.1`, and a test waits on an event or a short quiet, never on a long sleep.
#![allow(dead_code, clippy::unwrap_used)]

use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use url::Url;
use verve_net::{CacheMode, NetService, Request, Resolve, Route, Sink};

pub mod h2server;

/// How long a test waits for an event it expects, before it fails.
pub const WAIT: Duration = Duration::from_secs(10);
/// How long a test watches for an event that must not come.
pub const QUIET: Duration = Duration::from_millis(250);

/// What a request's sink was told.
#[derive(Debug)]
pub enum Event {
    Head {
        status: u16,
        reason: String,
        headers: Vec<(String, String)>,
    },
    Chunk(Vec<u8>),
    End,
    Fail {
        code: String,
        message: String,
    },
}

struct Collector(Sender<Event>);

impl Collector {
    fn tell(&self, event: Event) {
        // The test may have stopped listening.
        let _ = self.0.send(event);
    }
}

impl Sink for Collector {
    fn head(&mut self, status: u16, reason: String, headers: Vec<(String, String)>) {
        self.tell(Event::Head {
            status,
            reason,
            headers,
        });
    }

    fn chunk(&mut self, bytes: Vec<u8>) {
        self.tell(Event::Chunk(bytes));
    }

    fn end(self: Box<Self>) {
        self.tell(Event::End);
    }

    fn fail(self: Box<Self>, code: &str, message: String) {
        self.tell(Event::Fail {
            code: code.to_owned(),
            message,
        });
    }
}

/// A request in flight and what its sink hears.
pub struct Call {
    pub id: u64,
    events: Receiver<Event>,
}

impl Call {
    /// The next event, or a failed test when none comes in time.
    pub fn next(&self) -> Event {
        self.events
            .recv_timeout(WAIT)
            .unwrap_or_else(|error| panic!("request {} heard nothing: {error}", self.id))
    }

    /// Whether nothing comes for a short while, with the sink still there.
    pub fn is_quiet(&self) -> bool {
        matches!(
            self.events.recv_timeout(QUIET),
            Err(RecvTimeoutError::Timeout)
        )
    }

    /// The chunks that come before the sink goes quiet for a short while; anything else fails the
    /// test.
    pub fn unasked(&self) -> Vec<Vec<u8>> {
        let mut chunks = Vec::new();
        while let Ok(event) = self.events.recv_timeout(QUIET) {
            match event {
                Event::Chunk(bytes) => chunks.push(bytes),
                other => panic!("request {} heard {other:?} among its chunks", self.id),
            }
        }
        chunks
    }

    /// Whether the service dropped the sink, with no `end` or `fail`.
    pub fn is_dropped(&self) -> bool {
        loop {
            match self.events.recv_timeout(WAIT) {
                Ok(Event::End | Event::Fail { .. }) | Err(RecvTimeoutError::Timeout) => {
                    return false;
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Disconnected) => return true,
            }
        }
    }
}

pub fn start(service: &NetService, request: Request) -> Call {
    let (sender, events) = mpsc::channel();
    let id = request.id;
    service.start(request, Box::new(Collector(sender)));
    Call { id, events }
}

pub fn start_with_class(
    service: &NetService,
    request: Request,
    class: verve_net::RequestClass,
) -> Call {
    let (sender, events) = mpsc::channel();
    let id = request.id;
    service.start_with_class(request, Box::new(Collector(sender)), class);
    Call { id, events }
}

/// A `GET` of `url` for a page: no credentials, nothing in the headers.
pub fn get(url: &str) -> Request {
    static IDS: AtomicU64 = AtomicU64::new(1);
    Request {
        id: IDS.fetch_add(1, Ordering::Relaxed),
        method: "GET".to_owned(),
        url: Url::parse(url).unwrap(),
        headers: Vec::new(),
        body: None,
        route: Route::Direct,
        lenient: false,
        credentials: false,
        cache: CacheMode::Default,
        partition: String::new(),
    }
}

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(spelled, _)| spelled.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

#[derive(Debug)]
pub struct Failed {
    pub code: String,
    pub message: String,
}

/// Pulls the body of `call` chunk by chunk, to its end.
pub fn read_all(service: &NetService, call: &Call) -> Result<Response, Failed> {
    let mut head = None;
    let mut body = Vec::new();
    loop {
        match call.next() {
            Event::Head {
                status,
                reason,
                headers,
            } => {
                head = Some((status, reason, headers));
                service.pull(call.id);
            }
            Event::Chunk(bytes) => {
                body.extend(bytes);
                service.pull(call.id);
            }
            Event::End => {
                let (status, reason, headers) = head.expect("a head before the end");
                return Ok(Response {
                    status,
                    reason,
                    headers,
                    body,
                });
            }
            Event::Fail { code, message } => return Err(Failed { code, message }),
        }
    }
}

/// Sends `request` and reads its answer.
pub fn fetch(service: &NetService, request: Request) -> Result<Response, Failed> {
    read_all(service, &start(service, request))
}

/// Reads several calls at once: a call holds its connection until its body is read, so reading
/// them one after another would wait for a connection that a later call holds.
pub fn read_together(service: &NetService, calls: Vec<Call>) -> Vec<Result<Response, Failed>> {
    thread::scope(|scope| {
        let readers: Vec<_> = calls
            .into_iter()
            .map(|call| scope.spawn(move || read_all(service, &call)))
            .collect();
        readers
            .into_iter()
            .map(|reader| reader.join().unwrap())
            .collect()
    })
}

/// Maps `names` to the loopback address, as the embedder's `resolve` maps its own hosts.
pub fn resolving(names: &'static [&'static str]) -> Resolve {
    Arc::new(move |host| {
        names
            .contains(&host)
            .then_some(IpAddr::V4(Ipv4Addr::LOCALHOST))
    })
}

/// A socket the server side reads and writes, TLS or not.
pub trait Duplex: Read + Write {}

impl<T: Read + Write> Duplex for T {}

/// A door that is shut until a test opens it.
pub struct Gate {
    open: Mutex<bool>,
    changed: Condvar,
}

impl Gate {
    pub fn closed() -> Arc<Self> {
        Arc::new(Self {
            open: Mutex::new(false),
            changed: Condvar::new(),
        })
    }

    pub fn open(&self) {
        *self.open.lock().unwrap() = true;
        self.changed.notify_all();
    }

    pub fn wait(&self) {
        let mut open = self.open.lock().unwrap();
        while !*open {
            open = self.changed.wait(open).unwrap();
        }
    }
}

/// A request as a server read it: its head up to the blank line, and its body.
pub struct Received {
    pub head: String,
    pub body: Vec<u8>,
}

impl Received {
    pub fn request_line(&self) -> &str {
        self.head.lines().next().unwrap_or_default()
    }

    pub fn path(&self) -> &str {
        self.request_line().split(' ').nth(1).unwrap_or_default()
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().skip(1).find_map(|line| {
            let (spelled, value) = line.split_once(':')?;
            spelled.eq_ignore_ascii_case(name).then_some(value.trim())
        })
    }
}

/// The next request on `stream`, or `None` when the client has gone.
pub fn read_request(stream: &mut dyn Duplex) -> Option<Received> {
    let mut head = Vec::new();
    let mut byte = [0; 1];
    while !head.ends_with(b"\r\n\r\n") {
        match stream.read(&mut byte) {
            Ok(1) => head.push(byte[0]),
            _ => return None,
        }
    }
    let mut received = Received {
        head: String::from_utf8_lossy(&head).into_owned(),
        body: Vec::new(),
    };
    let length = received
        .header("content-length")
        .and_then(|length| length.parse().ok())
        .unwrap_or(0);
    received.body = vec![0; length];
    stream.read_exact(&mut received.body).ok()?;
    Some(received)
}

/// Writes a keep-alive answer.
pub fn reply(
    stream: &mut dyn Duplex,
    status: &str,
    headers: &[&str],
    body: &[u8],
) -> io::Result<()> {
    let mut head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n", body.len());
    for line in headers {
        head.push_str(line);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

pub fn ok(stream: &mut dyn Duplex, body: &str) -> io::Result<()> {
    reply(stream, "200 OK", &[], body.as_bytes())
}

/// Answers each request on the connection with its path, until the client leaves.
pub fn echo_paths(stream: &mut dyn Duplex) {
    while let Some(received) = read_request(stream) {
        if ok(stream, received.path()).is_err() {
            return;
        }
    }
}

/// A server on the loopback address, one thread for each connection.
pub struct Server {
    pub port: u16,
    accepted: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
}

impl Server {
    /// Hands each connection, with the number of connections before it, to `handler`.
    pub fn listen<F>(handler: F) -> Self
    where
        F: Fn(usize, TcpStream) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (count, halt) = (Arc::clone(&accepted), Arc::clone(&stop));
        let handler = Arc::new(handler);
        thread::spawn(move || {
            for stream in listener.incoming() {
                if halt.load(Ordering::SeqCst) {
                    return;
                }
                let Ok(stream) = stream else { continue };
                let index = count.fetch_add(1, Ordering::SeqCst);
                let handler = Arc::clone(&handler);
                thread::spawn(move || handler(index, stream));
            }
        });
        Self {
            port,
            accepted,
            stop,
        }
    }

    pub fn plain<F>(handler: F) -> Self
    where
        F: Fn(usize, &mut dyn Duplex) + Send + Sync + 'static,
    {
        Self::listen(move |index, mut stream| handler(index, &mut stream))
    }

    pub fn tls<F>(identity: &Identity, handler: F) -> Self
    where
        F: Fn(usize, &mut dyn Duplex) + Send + Sync + 'static,
    {
        let config = Arc::clone(&identity.config);
        Self::listen(move |index, tcp| {
            let connection = rustls::ServerConnection::new(Arc::clone(&config)).unwrap();
            handler(index, &mut rustls::StreamOwned::new(connection, tcp));
        })
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    /// How many connections have come in.
    pub fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // A connection wakes the thread that waits in `accept`, to end it.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

/// A certificate signed as the test runs, for one name, and the server configuration holding it.
pub struct Identity {
    /// The certificate in DER, to be trusted through `NetConfig::extra_roots`.
    pub certificate: Vec<u8>,
    config: Arc<rustls::ServerConfig>,
}

impl Identity {
    /// The server configuration, choosing among `protocols` in ALPN (in its order of preference).
    pub fn speaking(&self, protocols: &[&[u8]]) -> Arc<rustls::ServerConfig> {
        let mut config = (*self.config).clone();
        config.alpn_protocols = protocols.iter().map(|protocol| protocol.to_vec()).collect();
        Arc::new(config)
    }
}

pub fn identity(name: &str) -> Identity {
    let key = rcgen::KeyPair::generate().unwrap();
    let certificate = rcgen::CertificateParams::new(vec![name.to_owned()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    let private = rustls::pki_types::PrivateKeyDer::Pkcs8(
        rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()),
    );
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certificate.der().clone()], private)
        .unwrap();
    Identity {
        certificate: certificate.der().to_vec(),
        config: Arc::new(config),
    }
}

/// What a test proxy does.
#[derive(Clone, Copy)]
pub struct ProxyOptions {
    /// The `Proxy-Authorization` it asks for; it answers `407` to any other.
    pub authorization: Option<&'static str>,
    /// The `CONNECT` (counting from 1) that waits at the gate before it is answered.
    pub stall: Option<usize>,
}

/// A proxy on the loopback address: it tunnels `CONNECT` to the port it names, on `127.0.0.1`,
/// and answers any other request itself.
pub struct Proxy {
    server: Server,
    heads: Arc<Mutex<Vec<String>>>,
    /// Opens the `CONNECT` that `ProxyOptions::stall` holds; opened when the proxy is dropped.
    pub gate: Arc<Gate>,
    /// Hears when the stalled `CONNECT` has come and waits.
    pub stalled: Receiver<()>,
}

impl Proxy {
    pub fn start(options: ProxyOptions) -> Self {
        Self::with_stalls(options.authorization, move |n| options.stall == Some(n))
    }

    /// Holds each matching CONNECT (numbered from one) until the gate opens.
    pub fn with_stalls(
        authorization: Option<&'static str>,
        stall: impl Fn(usize) -> bool + Send + Sync + 'static,
    ) -> Self {
        let heads = Arc::new(Mutex::new(Vec::new()));
        let gate = Gate::closed();
        let (stalled_tx, stalled) = mpsc::channel();
        let connects = AtomicUsize::new(0);
        let (shared_heads, shared_gate) = (Arc::clone(&heads), Arc::clone(&gate));
        let server = Server::listen(move |_, client| {
            let mut client = client;
            while let Some(received) = read_request(&mut client) {
                shared_heads.lock().unwrap().push(received.head.clone());
                if let Some(expected) = authorization
                    && received.header("proxy-authorization") != Some(expected)
                {
                    let _ = reply(&mut client, "407 Proxy Authentication Required", &[], b"");
                    return;
                }
                if received.request_line().starts_with("CONNECT ") {
                    let number = connects.fetch_add(1, Ordering::SeqCst) + 1;
                    if stall(number) {
                        let _ = stalled_tx.send(());
                        shared_gate.wait();
                    }
                    tunnel(client, received.path());
                    return;
                }
                if ok(&mut client, "via proxy").is_err() {
                    return;
                }
            }
        });
        Self {
            server,
            heads,
            gate,
            stalled,
        }
    }

    pub fn port(&self) -> u16 {
        self.server.port
    }

    /// The heads of the requests it has read, in order.
    pub fn heads(&self) -> Vec<String> {
        self.heads.lock().unwrap().clone()
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.gate.open();
    }
}

/// Answers a `CONNECT` to `target` (`host:port`): connects to that port on the loopback address
/// and copies bytes both ways until either side is done.
fn tunnel(mut client: TcpStream, target: &str) {
    let Some(port) = target.rsplit(':').next().and_then(|port| port.parse().ok()) else {
        return;
    };
    let Ok(upstream) = TcpStream::connect(("127.0.0.1", port)) else {
        return;
    };
    if client
        .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
        .is_err()
    {
        return;
    }
    let (mut from_upstream, mut to_client) =
        (upstream.try_clone().unwrap(), client.try_clone().unwrap());
    let back = thread::spawn(move || {
        let _ = io::copy(&mut from_upstream, &mut to_client);
        let _ = to_client.shutdown(Shutdown::Both);
    });
    let mut to_upstream = upstream;
    let _ = io::copy(&mut client, &mut to_upstream);
    let _ = to_upstream.shutdown(Shutdown::Both);
    let _ = back.join();
}

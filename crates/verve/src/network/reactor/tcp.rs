//! TCP streams, listeners, and IPC handle import/export.

use mio::{
    Interest, Poll, Token,
    net::{TcpListener, TcpStream},
};
#[cfg(feature = "node")]
use std::sync::mpsc;
use std::{
    collections::{HashMap, VecDeque},
    io::{self, Read, Write},
    net::{IpAddr, Shutdown, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use super::{
    Event, Id, Output, dns,
    poll::ReactorLoop,
    send_error, tls,
    tunnel::{self, Tunnel},
};

pub(super) struct Connection {
    pub(super) socket: TcpStream,
    pub(super) connecting: bool,
    pub(super) credit: bool,
    pub(super) registered: bool,
    pub(super) writes: VecDeque<(Vec<u8>, usize)>,
    pub(super) end: bool,
    pub(super) ended: bool,
    pub(super) timeout: u64,
    pub(super) activity: Instant,
    pub(super) alternatives: VecDeque<SocketAddr>,
    pub(super) tls: Option<rustls::Connection>,
    pub(super) secured: bool,
    pub(super) tls_written: Option<usize>,
    pub(super) finishing: bool,
    pub(super) failed: bool,
    pub(super) tls_permitted: bool,
    pub(super) tls_server: bool,
    pub(super) tls_verification: Arc<Mutex<Option<String>>>,
    /// A `CONNECT` not yet answered: nothing else is read or written until it is.
    pub(super) tunnel: Option<Tunnel>,
}

impl Connection {
    pub(super) fn new(socket: TcpStream, connecting: bool) -> Self {
        Self {
            socket,
            connecting,
            credit: false,
            registered: false,
            writes: VecDeque::new(),
            end: false,
            ended: false,
            timeout: 0,
            activity: Instant::now(),
            alternatives: VecDeque::new(),
            tls: None,
            secured: false,
            tls_written: None,
            finishing: false,
            failed: false,
            tls_permitted: false,
            tls_server: false,
            tls_verification: Arc::default(),
            tunnel: None,
        }
    }

    pub(super) fn interest(&self) -> Option<Interest> {
        if self.failed {
            return None;
        }
        if let Some(t) = &self.tunnel
            && !self.connecting
        {
            return Some(if t.wants_write() {
                Interest::READABLE | Interest::WRITABLE
            } else {
                Interest::READABLE
            });
        }
        let readable = (self.credit && !self.ended && (self.tls.is_none() || self.tls_permitted))
            || self.tls.as_ref().is_some_and(|t| t.is_handshaking());
        let writable = self.connecting
            || (!self.writes.is_empty() && (self.tls.is_none() || self.tls_permitted))
            || self.tls.as_ref().is_some_and(|t| t.wants_write());
        match (readable, writable) {
            (true, true) => Some(Interest::READABLE | Interest::WRITABLE),
            (true, false) => Some(Interest::READABLE),
            (false, true) => Some(Interest::WRITABLE),
            (false, false) => None,
        }
    }

    pub(super) fn register(&mut self, poll: &Poll, id: Id) -> io::Result<()> {
        match self.interest() {
            Some(interest) if self.registered => {
                poll.registry()
                    .reregister(&mut self.socket, Token(id as usize), interest)
            }
            Some(interest) => {
                poll.registry()
                    .register(&mut self.socket, Token(id as usize), interest)?;
                self.registered = true;
                Ok(())
            }
            None if self.registered => {
                poll.registry().deregister(&mut self.socket)?;
                self.registered = false;
                Ok(())
            }
            None => Ok(()),
        }
    }
}

/// How many connections of one server are taken before its script has seen them. The system's own
/// queue is short, 128 on macOS, and a client that finds it full is reset.
const ACCEPT_AHEAD: usize = 128;

pub(super) struct Listener {
    pub(super) socket: TcpListener,
    pub(super) registered: bool,
}

/// What a connection still being resolved has been asked to do once it is open.
#[derive(Default)]
pub(super) struct Waiting {
    pub(super) read: bool,
    pub(super) writes: VecDeque<(Vec<u8>, usize)>,
    pub(super) end: bool,
    pub(super) timeout: u64,
    pub(super) tunnel: Option<Tunnel>,
}

pub(super) type Pending = HashMap<Id, Waiting>;

impl ReactorLoop {
    pub(super) fn handle_connect(&mut self, id: Id, host: String, port: u16, family: u8) {
        if !self.permissions.allows_outbound(&host, port) {
            let _ = self
                .out
                .send((id, Event::Error("EACCES".into(), "connect EACCES".into())));
            return;
        }
        self.start_connect(id, host, port, family, None);
    }

    pub(super) fn handle_connect_via(
        &mut self,
        id: Id,
        host: String,
        port: u16,
        via: crate::network::proxy::Via,
    ) {
        let proxy = &via.proxy;
        let configured = self
            .proxies
            .iter()
            .any(|(h, p)| h.eq_ignore_ascii_case(&proxy.host) && *p == proxy.port);
        if !self.permissions.allows_outbound(&host, port)
            || !(configured || self.permissions.allows_outbound(&proxy.host, proxy.port))
        {
            let _ = self
                .out
                .send((id, Event::Error("EACCES".into(), "connect EACCES".into())));
            return;
        }
        let tunnel = via
            .tunnel
            .then(|| Tunnel::new(&host, port, proxy.authorization.as_deref()));
        self.start_connect(id, via.proxy.host, via.proxy.port, 0, tunnel);
    }

    fn start_connect(
        &mut self,
        id: Id,
        host: String,
        port: u16,
        family: u8,
        tunnel: Option<Tunnel>,
    ) {
        self.pending.insert(
            id,
            Waiting {
                tunnel,
                ..Waiting::default()
            },
        );
        if let Ok(ip) = host.parse::<IpAddr>() {
            let result = vec![SocketAddr::new(ip, port)];
            open_connection(
                id,
                result,
                &mut self.sockets,
                &mut self.pending,
                &self.poll,
                &self.out,
            );
            return;
        }
        if self
            .dns
            .try_send((id, dns::connect_query(host, port, family)))
            .is_err()
        {
            self.pending.remove(&id);
            let _ = self.out.send((
                id,
                Event::Error("EAI_AGAIN".into(), "getaddrinfo queue is full".into()),
            ));
        }
    }

    pub(super) fn handle_listen(
        &mut self,
        id: Id,
        address: SocketAddr,
        backlog: i32,
        ipv6_only: bool,
    ) {
        if !self.permissions.allows_listen(address.ip()) {
            let _ = self
                .out
                .send((id, Event::Error("EACCES".into(), "listen EACCES".into())));
            return;
        }
        match bind_listener(address, backlog, ipv6_only).and_then(|mut socket| {
            let address = socket.local_addr()?;
            self.poll
                .registry()
                .register(&mut socket, Token(id as usize), Interest::READABLE)?;
            Ok((socket, address))
        }) {
            Ok((socket, address)) => {
                self.listeners.insert(
                    id,
                    Listener {
                        socket,
                        registered: true,
                    },
                );
                let _ = self.out.send((id, Event::Listening(address)));
            }
            Err(e) => send_error(&self.out, id, e),
        }
    }

    pub(super) fn handle_accept(&mut self, id: Id) {
        if let Some(l) = self.listeners.get_mut(&id)
            && !l.registered
            && self
                .poll
                .registry()
                .register(&mut l.socket, Token(id as usize), Interest::READABLE)
                .is_ok()
        {
            l.registered = true;
        }
    }

    pub(super) fn handle_adopt(&mut self, ticket: Id, id: Id) {
        if let Some((_, socket)) = self.accepted.remove(&ticket) {
            self.sockets.insert(id, Connection::new(socket, false));
        }
    }

    // A socket still connecting refuses these options (`WSAEINVAL`); the JS side
    // sends them again once `Event::Connected` arrives.
    pub(super) fn handle_no_delay(&mut self, id: Id, enabled: bool) {
        if let Some(c) = self.sockets.get(&id).filter(|c| !c.connecting)
            && let Err(e) = c.socket.set_nodelay(enabled)
        {
            send_error(&self.out, id, e);
        }
    }

    pub(super) fn handle_keep_alive(&mut self, id: Id, enabled: bool, delay: u64) {
        let Some(c) = self.sockets.get(&id).filter(|c| !c.connecting) else {
            return;
        };
        let sock = socket2::SockRef::from(&c.socket);
        let result = sock.set_keepalive(enabled).and_then(|_| {
            if enabled {
                sock.set_tcp_keepalive(
                    &socket2::TcpKeepalive::new().with_time(Duration::from_millis(delay.max(1000))),
                )
            } else {
                Ok(())
            }
        });
        if let Err(e) = result {
            send_error(&self.out, id, e);
        }
    }

    #[cfg(feature = "node")]
    pub(super) fn handle_export_handle(
        &mut self,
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
    ) {
        let res = if let Some(c) = self.sockets.get_mut(&id) {
            let exported = crate::child_process::handle::export_stream(&c.socket, target_pid);
            if exported.is_ok() && !keep_open {
                c.credit = false;
            }
            exported.map(|h| (crate::child_process::HandleKind::TcpSocket, h))
        } else if let Some(l) = self.listeners.get_mut(&id) {
            let exported = crate::child_process::handle::export_listener(&l.socket, target_pid);
            if exported.is_ok() && !keep_open && l.registered {
                let _ = self.poll.registry().deregister(&mut l.socket);
                l.registered = false;
            }
            exported.map(|h| (crate::child_process::HandleKind::TcpServer, h))
        } else {
            Err("handle is not an active TCP socket or server".to_owned())
        };
        let _ = reply.send(res);
    }

    #[cfg(feature = "node")]
    pub(super) fn handle_import_socket(&mut self, id: Id, stream: TcpStream) {
        self.sockets.insert(id, Connection::new(stream, false));
    }

    #[cfg(feature = "node")]
    pub(super) fn handle_import_listener(&mut self, id: Id, mut socket: TcpListener) {
        match self
            .poll
            .registry()
            .register(&mut socket, Token(id as usize), Interest::READABLE)
        {
            Ok(()) => {
                self.listeners.insert(
                    id,
                    Listener {
                        socket,
                        registered: true,
                    },
                );
            }
            Err(e) => send_error(&self.out, id, e),
        }
    }

    pub(super) fn pump_sockets(&mut self) {
        for (&id, c) in &mut self.sockets {
            if let Some((options, server)) = self.tls_options.remove(&id) {
                tls::attach_tls(c, id, options, server, &self.out);
            }
            if c.failed {
                let _ = c.register(&self.poll, id);
                continue;
            }
            maybe_finish_socket(c, id, &self.out);
            maybe_timeout_socket(c, id, &self.out);
            if c.tls.is_some()
                && !c.connecting
                && c.tunnel.is_none()
                && let Err(e) = tls::tls_step(c, id, false, &self.out)
            {
                c.failed = true;
                send_error(&self.out, id, e);
            }
            if let Err(e) = c.register(&self.poll, id) {
                send_error(&self.out, id, e);
            }
        }
    }

    pub(super) fn handle_listener_ready(&mut self, id: Id) {
        let Some(l) = self.listeners.get_mut(&id) else {
            return;
        };
        let unseen = |(listener, _): &&(Id, TcpStream)| *listener == id;
        let mut ahead = self.accepted.values().filter(unseen).count();
        while ahead < ACCEPT_AHEAD {
            match l.socket.accept() {
                Ok((socket, peer)) => {
                    let Ok(local) = socket.local_addr() else {
                        continue;
                    };
                    self.accept_id += 1;
                    self.accepted.insert(self.accept_id, (id, socket));
                    let _ = self
                        .out
                        .send((id, Event::Accepted(self.accept_id, local, peer)));
                    ahead += 1;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return,
                // The client gave up while it was in the queue.
                Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    send_error(&self.out, id, e);
                    return;
                }
            }
        }
        let _ = self.poll.registry().deregister(&mut l.socket);
        l.registered = false;
    }

    pub(super) fn handle_socket_ready(&mut self, id: Id, ready: &mio::event::Event) {
        let Some(c) = self.sockets.get_mut(&id) else {
            return;
        };
        if c.failed {
            return;
        }
        if c.connecting && !finish_connecting(c, id, &self.poll, &self.out) {
            return;
        }
        if c.tunnel.is_some() {
            tunnel::step(c, id, &self.out);
            return;
        }
        if c.tls.is_some() {
            if let Err(e) = tls::tls_step(c, id, ready.is_readable(), &self.out) {
                c.failed = true;
                send_error(&self.out, id, e);
            }
            return;
        }
        if ready.is_writable() {
            write_plain_socket(c, id, &self.out);
        }
        if c.failed {
            return;
        }
        if ready.is_readable() && c.credit && !c.ended {
            read_plain_socket(c, id, &self.out);
        }
    }
}

pub(super) fn open_connection(
    id: Id,
    addresses: Vec<SocketAddr>,
    sockets: &mut HashMap<Id, Connection>,
    pending: &mut Pending,
    poll: &Poll,
    out: &Output,
) {
    let mut addresses: VecDeque<_> = addresses.into();
    let mut last = io::Error::new(
        io::ErrorKind::AddrNotAvailable,
        "no address for requested family",
    );
    while let Some(address) = addresses.pop_front() {
        match TcpStream::connect(address) {
            Ok(socket) => {
                let mut c = Connection::new(socket, true);
                c.alternatives = addresses;
                if let Some(waiting) = pending.remove(&id) {
                    c.credit = waiting.read;
                    c.writes = waiting.writes;
                    c.end = waiting.end;
                    c.timeout = waiting.timeout;
                    c.tunnel = waiting.tunnel;
                }
                if let Err(e) = c.register(poll, id) {
                    send_error(out, id, e);
                } else {
                    sockets.insert(id, c);
                }
                return;
            }
            Err(e) => last = e,
        }
    }
    pending.remove(&id);
    send_error(out, id, last);
}

fn bind_listener(address: SocketAddr, backlog: i32, ipv6_only: bool) -> io::Result<TcpListener> {
    let socket = socket2::Socket::new(
        socket2::Domain::for_address(address),
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;
    #[cfg(not(windows))]
    socket.set_reuse_address(true)?;
    if address.is_ipv6() {
        socket.set_only_v6(ipv6_only)?;
    }
    socket.set_nonblocking(true)?;
    socket.bind(&address.into())?;
    socket.listen(backlog)?;
    let socket: std::net::TcpListener = socket.into();
    Ok(TcpListener::from_std(socket))
}

fn maybe_finish_socket(c: &mut Connection, id: Id, out: &Output) {
    if !(c.end
        && c.writes.is_empty()
        && c.tls_written.is_none()
        && !c.connecting
        && c.tunnel.is_none()
        && (c.tls.is_none() || c.tls_permitted))
    {
        return;
    }
    if let Some(tls) = c.tls.as_mut() {
        tls.send_close_notify();
        c.finishing = true;
    } else {
        let _ = c.socket.shutdown(Shutdown::Write);
        let _ = out.send((id, Event::Finished));
    }
    c.end = false;
}

fn maybe_timeout_socket(c: &mut Connection, id: Id, out: &Output) {
    if c.timeout != 0 && c.activity.elapsed() >= Duration::from_millis(c.timeout) {
        c.activity = Instant::now();
        let _ = out.send((id, Event::Timeout));
    }
}

fn finish_connecting(c: &mut Connection, id: Id, poll: &Poll, out: &Output) -> bool {
    match c.socket.take_error() {
        Ok(Some(e)) => {
            if let Some(address) = c.alternatives.pop_front() {
                let _ = poll.registry().deregister(&mut c.socket);
                c.registered = false;
                match TcpStream::connect(address) {
                    Ok(socket) => c.socket = socket,
                    Err(e) => {
                        c.failed = true;
                        send_error(out, id, e);
                    }
                }
            } else {
                c.connecting = false;
                c.failed = true;
                send_error(out, id, e);
            }
            return false;
        }
        Err(e) => {
            c.failed = true;
            send_error(out, id, e);
            return false;
        }
        Ok(None) => {}
    }
    let (Ok(local), Ok(peer)) = (c.socket.local_addr(), c.socket.peer_addr()) else {
        return false;
    };
    c.connecting = false;
    c.activity = Instant::now();
    if c.tunnel.is_none() {
        let _ = out.send((id, Event::Connected(local, peer)));
    }
    true
}

fn write_plain_socket(c: &mut Connection, id: Id, out: &Output) {
    // Fairness: at most one 64 KiB slice per ready socket per poll.
    let Some((data, position)) = c.writes.front_mut() else {
        return;
    };
    let end = (*position + 65536).min(data.len());
    match c.socket.write(&data[*position..end]) {
        Ok(n) => {
            *position += n;
            c.activity = Instant::now();
            if *position == data.len() {
                let n = data.len();
                c.writes.pop_front();
                let _ = out.send((id, Event::Written(n)));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
        Err(e) => {
            c.failed = true;
            send_error(out, id, e);
        }
    }
}

fn read_plain_socket(c: &mut Connection, id: Id, out: &Output) {
    let mut data = vec![0; 65536];
    match c.socket.read(&mut data) {
        Ok(0) => {
            c.credit = false;
            c.ended = true;
            let _ = out.send((id, Event::End));
        }
        Ok(n) => {
            data.truncate(n);
            c.credit = false;
            c.activity = Instant::now();
            let _ = out.send((id, Event::Data(data)));
        }
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
        Err(e) => {
            c.failed = true;
            send_error(out, id, e);
        }
    }
}

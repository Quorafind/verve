//! Main mio polling loop, command draining/dispatch, and ready-event routing.

use mio::{Events, Poll, net::TcpStream};
use std::{
    collections::HashMap,
    sync::{atomic::Ordering, mpsc},
    time::{Duration, Instant},
};

use super::{
    Command, Event, Id, Output,
    tcp::{Connection, Listener, Pending},
    udp::{Datagram, UdpJob},
};

pub(super) struct ReactorLoop {
    pub(super) poll: Poll,
    commands: mpsc::Receiver<Command>,
    pub(super) out: Output,
    pub(super) dns: mpsc::SyncSender<(Id, crate::network::dns::Query)>,
    pub(super) permissions: crate::network::Permissions,
    pub(super) proxies: Vec<(String, u16)>,
    pub(super) sockets: HashMap<Id, Connection>,
    pub(super) tls_options: HashMap<Id, (crate::network::tls::Options, bool)>,
    pub(super) datagrams: HashMap<Id, Datagram>,
    pub(super) udp_jobs: HashMap<Id, UdpJob>,
    pub(super) listeners: HashMap<Id, Listener>,
    pub(super) pending: Pending,
    pub(super) accepted: HashMap<Id, (Id, TcpStream)>,
    pub(super) accept_id: u64,
    #[cfg(feature = "node")]
    pipes: crate::child_process::Pipes,
}

impl ReactorLoop {
    pub(super) fn new(
        poll: Poll,
        commands: mpsc::Receiver<Command>,
        out: Output,
        dns: mpsc::SyncSender<(Id, crate::network::dns::Query)>,
        permissions: crate::network::Permissions,
        proxies: Vec<(String, u16)>,
    ) -> Self {
        Self {
            poll,
            commands,
            out,
            dns,
            permissions,
            proxies,
            sockets: HashMap::new(),
            tls_options: HashMap::new(),
            datagrams: HashMap::new(),
            udp_jobs: HashMap::new(),
            listeners: HashMap::new(),
            pending: HashMap::new(),
            accepted: HashMap::new(),
            accept_id: 1_u64 << 52,
            #[cfg(feature = "node")]
            pipes: crate::child_process::Pipes::default(),
        }
    }

    pub(super) fn run(&mut self) {
        let mut events = Events::with_capacity(1024);
        loop {
            if self.out.counters.stopped.load(Ordering::Acquire) {
                return;
            }
            self.out.counters.open_sockets.store(
                self.sockets.len()
                    + self.datagrams.len()
                    + self.listeners.len()
                    + self.accepted.len(),
                Ordering::Relaxed,
            );
            if !self.drain_commands() {
                return;
            }
            self.pump_datagrams();
            self.pump_sockets();
            #[cfg(feature = "node")]
            self.pipes.pump(&self.out);
            if self
                .poll
                .poll(&mut events, Some(Duration::from_millis(20)))
                .is_err()
            {
                return;
            }
            for ready in events.iter() {
                self.handle_ready_event(ready);
            }
        }
    }

    fn drain_commands(&mut self) -> bool {
        for _ in 0..4096 {
            let command = match self.commands.try_recv() {
                Ok(c) => c,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return false,
            };
            #[cfg(feature = "node")]
            let Some(command) = self.pipes.command(command, &self.poll, &self.out) else {
                continue;
            };
            if !self.dispatch_command(command) {
                return false;
            }
        }
        true
    }

    fn dispatch_command(&mut self, command: Command) -> bool {
        match command {
            Command::TlsAuthorize(id) => {
                if let Some(socket) = self.sockets.get_mut(&id) {
                    socket.tls_permitted = true;
                }
            }
            Command::TlsClient(id, options) => {
                self.tls_options.insert(id, (options, false));
            }
            Command::TlsServer(id, options) => {
                self.tls_options.insert(id, (options, true));
            }
            Command::UdpBind(id, address, inbound) => self.handle_udp_bind(id, address, inbound),
            Command::UdpSend(id, request, host, port, bytes) => {
                self.handle_udp_send(id, request, host, port, bytes);
            }
            Command::UdpConnect(id, request, host, port) => {
                self.handle_udp_connect(id, request, host, port);
            }
            Command::UdpOption(id, name, value, extra) => {
                self.handle_udp_option(id, &name, &value, &extra);
            }
            Command::Stop => return false,
            // Taken by `pipes` above; only names here for the match to be whole.
            #[cfg(feature = "node")]
            Command::Pipe(..) | Command::Track(..) | Command::Kill(..) => {}
            #[cfg(all(unix, feature = "node"))]
            Command::PipeWriteWithFd(..) => {}
            #[cfg(all(windows, feature = "node"))]
            Command::Reap => {}
            #[cfg(feature = "node")]
            Command::ExportHandle {
                id,
                target_pid,
                keep_open,
                reply,
            } => self.handle_export_handle(id, target_pid, keep_open, reply),
            #[cfg(feature = "node")]
            Command::ImportSocket(id, stream) => self.handle_import_socket(id, stream),
            #[cfg(feature = "node")]
            Command::ImportListener(id, socket) => self.handle_import_listener(id, socket),
            Command::Proxies(list) => self.proxies = list,
            Command::Connect(id, host, port, family) => self.handle_connect(id, host, port, family),
            Command::ConnectVia(id, host, port, via) => {
                self.handle_connect_via(id, host, port, via)
            }
            Command::Dns(id, query) => self.handle_dns_query(id, query),
            Command::DnsResult(id, result) => self.handle_dns_result(id, result),
            Command::Listen(id, address, backlog, ipv6_only) => {
                self.handle_listen(id, address, backlog, ipv6_only);
            }
            Command::Accept(id) => self.handle_accept(id),
            Command::Adopt(ticket, id) => self.handle_adopt(ticket, id),
            Command::Read(id, enabled) => self.handle_read(id, enabled),
            Command::Write(id, data) => self.handle_write(id, data),
            Command::End(id) => self.handle_end(id),
            Command::NoDelay(id, enabled) => self.handle_no_delay(id, enabled),
            Command::KeepAlive(id, enabled, delay) => self.handle_keep_alive(id, enabled, delay),
            Command::Timeout(id, ms) => self.handle_timeout(id, ms),
            Command::Close(id) => self.handle_close(id),
        }
        true
    }

    fn handle_read(&mut self, id: Id, enabled: bool) {
        if let Some(d) = self.datagrams.get_mut(&id) {
            d.credit = enabled;
        }
        if let Some(c) = self.sockets.get_mut(&id) {
            c.credit = enabled;
        }
        if let Some(p) = self.pending.get_mut(&id) {
            p.read = enabled;
        }
    }

    fn handle_write(&mut self, id: Id, data: Vec<u8>) {
        if let Some(c) = self.sockets.get_mut(&id) {
            c.writes.push_back((data, 0));
        } else if let Some(p) = self.pending.get_mut(&id) {
            p.writes.push_back((data, 0));
        }
    }

    fn handle_end(&mut self, id: Id) {
        if let Some(c) = self.sockets.get_mut(&id) {
            c.end = true;
        }
        if let Some(p) = self.pending.get_mut(&id) {
            p.end = true;
        }
    }

    fn handle_timeout(&mut self, id: Id, ms: u64) {
        if let Some(c) = self.sockets.get_mut(&id) {
            c.timeout = ms;
            c.activity = Instant::now();
        }
        if let Some(p) = self.pending.get_mut(&id) {
            p.timeout = ms;
        }
    }

    fn handle_close(&mut self, id: Id) {
        if let Some(mut c) = self.sockets.remove(&id) {
            let _ = self.poll.registry().deregister(&mut c.socket);
        }
        if let Some(mut l) = self.listeners.remove(&id) {
            let _ = self.poll.registry().deregister(&mut l.socket);
        }
        if let Some(mut d) = self.datagrams.remove(&id) {
            let _ = self.poll.registry().deregister(&mut d.socket);
        }
        self.udp_jobs.retain(|_, job| job.socket != id);
        self.tls_options.remove(&id);
        self.pending.remove(&id);
        self.accepted.remove(&id);
        self.accepted.retain(|_, (listener, _)| *listener != id);
        let _ = self.out.send((id, Event::Closed));
    }

    fn handle_ready_event(&mut self, ready: &mio::event::Event) {
        let id = ready.token().0 as Id;
        if id == 0 {
            return;
        }
        #[cfg(feature = "node")]
        if self.pipes.ready(id, ready) {
            return;
        }
        if self.datagrams.contains_key(&id) {
            self.handle_datagram_ready(id, ready);
            return;
        }
        if self.listeners.contains_key(&id) {
            self.handle_listener_ready(id);
            return;
        }
        self.handle_socket_ready(id, ready);
    }
}

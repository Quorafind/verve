//! UDP socket state, datagram command/option handling, and readiness polling.

use mio::{Interest, Poll, Token, net::UdpSocket};
use std::{
    collections::{HashSet, VecDeque},
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
};

use super::{Event, Id, Output, dns, error_code, poll::ReactorLoop, send_error};

pub(super) struct Datagram {
    pub(super) socket: UdpSocket,
    pub(super) registered: bool,
    pub(super) credit: bool,
    pub(super) inbound: bool,
    pub(super) peers: HashSet<SocketAddr>,
    pub(super) writes: VecDeque<(Id, SocketAddr, Vec<u8>)>,
}

pub(super) struct UdpJob {
    pub(super) socket: Id,
    pub(super) bytes: Option<Vec<u8>>,
}

impl ReactorLoop {
    pub(super) fn handle_udp_bind(&mut self, id: Id, address: SocketAddr, inbound: bool) {
        if inbound && !self.permissions.allows_listen(address.ip()) {
            let _ = self
                .out
                .send((id, Event::Error("EACCES".into(), "listen EACCES".into())));
            return;
        }
        let socket = match UdpSocket::bind(address) {
            Ok(socket) => socket,
            Err(e) => {
                send_error(&self.out, id, e);
                return;
            }
        };
        udp_buffers(&self.out, id, &socket);
        if let Ok(local) = socket.local_addr() {
            let _ = self.out.send((id, Event::Listening(local)));
        }
        self.datagrams.insert(
            id,
            Datagram {
                socket,
                registered: false,
                credit: true,
                inbound,
                peers: HashSet::new(),
                writes: VecDeque::new(),
            },
        );
    }

    pub(super) fn handle_udp_send(
        &mut self,
        id: Id,
        request: Id,
        host: String,
        port: u16,
        bytes: Vec<u8>,
    ) {
        // A connected peer is an OS-owned address, not the mutable JS metadata.
        if let Some(peer) = self
            .datagrams
            .get(&id)
            .and_then(|d| d.socket.peer_addr().ok())
        {
            if let Some(d) = self.datagrams.get_mut(&id) {
                d.writes.push_back((request, peer, bytes));
            }
            return;
        }
        if !self.permissions.allows_outbound(&host, port) {
            let _ = self
                .out
                .send((id, Event::DatagramSent(request, Err(("EACCES", None)))));
            return;
        }
        if let Ok(ip) = host.parse::<IpAddr>() {
            if let Some(d) = self.datagrams.get_mut(&id) {
                let address = SocketAddr::new(ip, port);
                d.peers.insert(address);
                d.writes.push_back((request, address, bytes));
            }
            return;
        }
        let family = self.udp_family(id);
        self.udp_jobs.insert(
            request,
            UdpJob {
                socket: id,
                bytes: Some(bytes),
            },
        );
        if self
            .dns
            .try_send((request, dns::connect_query(host, port, family)))
            .is_err()
        {
            self.udp_jobs.remove(&request);
            let _ = self
                .out
                .send((id, Event::DatagramSent(request, Err(("EAI_AGAIN", None)))));
        }
    }

    pub(super) fn handle_udp_connect(&mut self, id: Id, request: Id, host: String, port: u16) {
        if !self.permissions.allows_outbound(&host, port) {
            let _ = self
                .out
                .send((id, Event::Error("EACCES".into(), "connect EACCES".into())));
            return;
        }
        self.udp_jobs.insert(
            request,
            UdpJob {
                socket: id,
                bytes: None,
            },
        );
        let family = self.udp_family(id);
        if self
            .dns
            .try_send((request, dns::connect_query(host, port, family)))
            .is_err()
        {
            self.udp_jobs.remove(&request);
            let _ = self.out.send((
                id,
                Event::Error("EAI_AGAIN".into(), "getaddrinfo queue is full".into()),
            ));
        }
    }

    pub(super) fn handle_udp_option(&mut self, id: Id, name: &str, value: &str, extra: &str) {
        let Some(d) = self.datagrams.get_mut(&id) else {
            return;
        };
        match udp_option(&d.socket, name, value, extra) {
            Ok(()) => udp_buffers(&self.out, id, &d.socket),
            Err(e) => send_error(&self.out, id, e),
        }
    }

    pub(super) fn complete_udp_dns(
        &mut self,
        id: Id,
        job: UdpJob,
        result: Result<crate::network::dns::Answer, String>,
    ) {
        let address = match result {
            Ok(crate::network::dns::Answer::Connect(a)) => a.into_iter().next(),
            _ => None,
        };
        let Some(address) = address else {
            let _ = self.out.send((
                job.socket,
                Event::DatagramSent(id, Err(("ENOTFOUND", None))),
            ));
            return;
        };
        let Some(d) = self.datagrams.get_mut(&job.socket) else {
            return;
        };
        d.peers.insert(address);
        if let Some(bytes) = job.bytes {
            d.writes.push_back((id, address, bytes));
            return;
        }
        match d.socket.connect(address) {
            Ok(()) => {
                if let Ok(local) = d.socket.local_addr() {
                    let _ = self
                        .out
                        .send((job.socket, Event::DatagramConnected(local, address)));
                }
            }
            Err(e) => send_error(&self.out, job.socket, e),
        }
    }

    pub(super) fn pump_datagrams(&mut self) {
        for (&id, d) in &mut self.datagrams {
            if let Some((request, address, bytes)) = d.writes.front() {
                // macOS refuses an address on a connected socket, even its own peer's.
                let connected = d.socket.peer_addr().ok() == Some(*address);
                let sent = if connected {
                    d.socket.send(bytes)
                } else {
                    d.socket.send_to(bytes, *address)
                };
                match sent {
                    Ok(n) => {
                        let _ = self.out.send((id, Event::DatagramSent(*request, Ok(n))));
                        d.writes.pop_front();
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => {
                        let failed = (error_code(&e), (!connected).then_some(*address));
                        let _ = self
                            .out
                            .send((id, Event::DatagramSent(*request, Err(failed))));
                        d.writes.pop_front();
                    }
                }
            }
            if let Err(e) = register_datagram(d, &self.poll, id) {
                send_error(&self.out, id, e);
            }
        }
    }

    pub(super) fn handle_datagram_ready(&mut self, id: Id, ready: &mio::event::Event) {
        let Some(d) = self.datagrams.get_mut(&id) else {
            return;
        };
        if !(ready.is_readable() && d.credit) {
            return;
        }
        let mut bytes = vec![0; 65536];
        match d.socket.recv_from(&mut bytes) {
            Ok((n, peer)) => {
                if d.inbound || d.peers.contains(&peer) {
                    bytes.truncate(n);
                    d.credit = false;
                    let _ = self.out.send((id, Event::Datagram(bytes, peer)));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => send_error(&self.out, id, e),
        }
    }

    fn udp_family(&self, id: Id) -> u8 {
        self.datagrams
            .get(&id)
            .and_then(|d| d.socket.local_addr().ok())
            .map(|a| if a.is_ipv4() { 4 } else { 6 })
            .unwrap_or(0)
    }
}

fn register_datagram(d: &mut Datagram, poll: &Poll, id: Id) -> io::Result<()> {
    let interest = match (d.credit, !d.writes.is_empty()) {
        (true, true) => Some(Interest::READABLE | Interest::WRITABLE),
        (true, false) => Some(Interest::READABLE),
        (false, true) => Some(Interest::WRITABLE),
        (false, false) => None,
    };
    match interest {
        Some(i) if d.registered => poll
            .registry()
            .reregister(&mut d.socket, Token(id as usize), i),
        Some(i) => {
            d.registered = true;
            poll.registry()
                .register(&mut d.socket, Token(id as usize), i)
        }
        None if d.registered => {
            d.registered = false;
            poll.registry().deregister(&mut d.socket)
        }
        None => Ok(()),
    }
}

fn udp_buffers(out: &Output, id: Id, socket: &UdpSocket) {
    let socket = socket2::SockRef::from(socket);
    if let (Ok(recv), Ok(send)) = (socket.recv_buffer_size(), socket.send_buffer_size()) {
        let _ = out.send((id, Event::DatagramBuffers(recv, send)));
    }
}

fn udp_option(socket: &UdpSocket, name: &str, value: &str, extra: &str) -> io::Result<()> {
    let sock = socket2::SockRef::from(socket);
    let integer = || {
        value
            .parse::<u32>()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid socket option"))
    };
    let boolean = value == "true" || value == "1";
    let v6 = socket.local_addr()?.is_ipv6();
    match name {
        "setBroadcast" => socket.set_broadcast(boolean),
        "setTTL" => socket.set_ttl(integer()?),
        "setMulticastTTL" => {
            if v6 {
                sock.set_multicast_hops_v6(integer()?)
            } else {
                socket.set_multicast_ttl_v4(integer()?)
            }
        }
        "setMulticastLoopback" => {
            if v6 {
                socket.set_multicast_loop_v6(boolean)
            } else {
                socket.set_multicast_loop_v4(boolean)
            }
        }
        "setRecvBufferSize" => sock.set_recv_buffer_size(integer()? as usize),
        "setSendBufferSize" => sock.set_send_buffer_size(integer()? as usize),
        "setMulticastInterface" => {
            if v6 {
                sock.set_multicast_if_v6(integer()?)
            } else {
                sock.set_multicast_if_v4(&value.parse().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "invalid multicast interface")
                })?)
            }
        }
        "addMembership" | "dropMembership" => {
            udp_membership(socket, name == "addMembership", value, extra)
        }
        "disconnect" => udp_disconnect(&sock, v6),
        _ => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "unsupported datagram option",
        )),
    }
}

fn udp_disconnect(socket: &socket2::Socket, v6: bool) -> io::Result<()> {
    let nowhere = if v6 {
        SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
    } else {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
    };
    match socket.connect(&socket2::SockAddr::from(nowhere)) {
        // macOS lets go of the peer and then complains about the address.
        Err(_) if cfg!(target_vendor = "apple") && socket.peer_addr().is_err() => Ok(()),
        result => result,
    }
}

fn udp_membership(socket: &UdpSocket, join: bool, value: &str, extra: &str) -> io::Result<()> {
    let ip = value
        .parse::<IpAddr>()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid multicast address"))?;
    match ip {
        IpAddr::V4(ip) => {
            let iface = if extra.is_empty() {
                Ipv4Addr::UNSPECIFIED
            } else {
                extra.parse().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "invalid multicast interface")
                })?
            };
            if join {
                socket.join_multicast_v4(&ip, &iface)
            } else {
                socket.leave_multicast_v4(&ip, &iface)
            }
        }
        IpAddr::V6(ip) => {
            let iface = extra.parse::<u32>().unwrap_or(0);
            if join {
                socket.join_multicast_v6(&ip, iface)
            } else {
                socket.leave_multicast_v6(&ip, iface)
            }
        }
    }
}

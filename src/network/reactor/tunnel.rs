//! HTTP proxy `CONNECT` tunnel negotiation for reactor TCP connections.

use std::{
    io::{self, Read, Write},
    time::Instant,
};

use super::{Event, Id, Output, send_error, tcp::Connection};

/// A `CONNECT` request on its way to the proxy, and the proxy's answer as it arrives.
pub(super) struct Tunnel {
    request: Vec<u8>,
    sent: usize,
    response: Vec<u8>,
    target: String,
}

impl Tunnel {
    pub(super) fn new(host: &str, port: u16, authorization: Option<&str>) -> Self {
        let target = if host.contains(':') {
            format!("[{host}]:{port}")
        } else {
            format!("{host}:{port}")
        };
        let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
        if let Some(credentials) = authorization {
            request.push_str(&format!("Proxy-Authorization: {credentials}\r\n"));
        }
        request.push_str("\r\n");
        Self {
            request: request.into_bytes(),
            sent: 0,
            response: Vec::new(),
            target,
        }
    }

    pub(super) fn wants_write(&self) -> bool {
        self.sent < self.request.len()
    }
}

/// Where a tunnel stands after a step.
enum Tunneled {
    Waiting,
    Open,
    Refused(u16, String),
}

pub(super) fn step(c: &mut Connection, id: Id, out: &Output) {
    match advance(c) {
        Ok(Tunneled::Waiting) => {}
        Ok(Tunneled::Open) => {
            if let (Ok(local), Ok(peer)) = (c.socket.local_addr(), c.socket.peer_addr()) {
                let _ = out.send((id, Event::Connected(local, peer)));
            }
        }
        Ok(Tunneled::Refused(status, message)) => {
            c.failed = true;
            let _ = out.send((id, Event::TunnelRefused(status, message)));
        }
        Err(e) => {
            c.failed = true;
            send_error(out, id, e);
        }
    }
}

/// Sends what is left of the `CONNECT` and reads the answer's head, a byte at a time so that
/// nothing after it — the target's first bytes — is taken from the socket.
fn advance(c: &mut Connection) -> io::Result<Tunneled> {
    let Some(t) = c.tunnel.as_mut() else {
        return Ok(Tunneled::Open);
    };
    while t.sent < t.request.len() {
        match c.socket.write(&t.request[t.sent..]) {
            Ok(n) => t.sent += n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(Tunneled::Waiting),
            Err(e) => return Err(e),
        }
    }
    let mut byte = [0; 1];
    while !t.response.ends_with(b"\r\n\r\n") {
        if t.response.len() > 16 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the proxy's answer to CONNECT is too long",
            ));
        }
        match c.socket.read(&mut byte) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionReset,
                    format!(
                        "the proxy closed the connection before tunneling to {}",
                        t.target
                    ),
                ));
            }
            Ok(_) => t.response.push(byte[0]),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(Tunneled::Waiting),
            Err(e) => return Err(e),
        }
    }
    c.activity = Instant::now();
    let head = String::from_utf8_lossy(&t.response);
    let line = head.lines().next().unwrap_or_default().trim().to_owned();
    let status = line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|_| line.starts_with("HTTP/1."));
    match status {
        Some(200) => {
            c.tunnel = None;
            Ok(Tunneled::Open)
        }
        Some(status) => Ok(Tunneled::Refused(
            status,
            format!(
                "Failed to establish tunnel to {} through the proxy: {line}",
                t.target
            ),
        )),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the proxy answered CONNECT with something not HTTP: {line}"),
        )),
    }
}

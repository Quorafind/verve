//! TLS attachment and rustls I/O progression for reactor TCP connections.

use std::{
    io::{self, Read, Write},
    time::Instant,
};

use super::{Event, Id, Output, send_error, tcp::Connection};

pub(super) fn attach_tls(
    c: &mut Connection,
    id: Id,
    options: crate::network::tls::Options,
    server: bool,
    out: &Output,
) {
    c.tls_server = server;
    c.tls_verification = options.verification.clone();
    let result = if server {
        crate::network::tls::server(&options)
    } else {
        crate::network::tls::client(&options)
    };
    match result {
        Ok(mut tls) => {
            tls.set_buffer_limit(Some(65536));
            c.tls = Some(tls);
        }
        Err(e) => {
            c.failed = true;
            send_error(out, id, e);
        }
    }
}

pub(super) fn tls_step(c: &mut Connection, id: Id, readable: bool, out: &Output) -> io::Result<()> {
    if c.tls.is_none() {
        return Ok(());
    }
    if readable {
        read_tls_records(c)?;
    }
    publish_session_if_secured(c, id, out);
    enqueue_tls_plaintext(c)?;
    flush_tls_output(c, id, out)?;
    read_tls_plaintext(c, id, out)
}

fn read_tls_records(c: &mut Connection) -> io::Result<()> {
    let Some(tls) = c.tls.as_mut() else {
        return Ok(());
    };
    if !((c.credit && c.tls_permitted) || tls.is_handshaking()) || c.ended {
        return Ok(());
    }
    match tls.read_tls(&mut c.socket) {
        Ok(0) => {
            if tls.is_handshaking() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "TLS peer closed during handshake",
                ));
            }
            c.ended = true;
            // Drain any buffered plaintext before publishing EOF below.
        }
        Ok(_) => {
            let state = tls.process_new_packets().map_err(|error| {
                let saved = c
                    .tls_verification
                    .lock()
                    .ok()
                    .and_then(|saved| saved.clone());
                let code = saved
                    .as_deref()
                    .unwrap_or_else(|| crate::network::tls::certificate_code(&error));
                io::Error::other(format!("{code}: {error}"))
            })?;
            if state.peer_has_closed() {
                c.ended = true;
            }
            c.activity = Instant::now();
        }
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
        Err(e) => return Err(e),
    }
    Ok(())
}

fn publish_session_if_secured(c: &mut Connection, id: Id, out: &Output) {
    let Some(tls) = c.tls.as_ref() else {
        return;
    };
    if tls.is_handshaking() || c.secured {
        return;
    }
    c.secured = true;
    let protocol = match tls.protocol_version() {
        Some(rustls::ProtocolVersion::TLSv1_3) => "TLSv1.3",
        _ => "TLSv1.2",
    }
    .to_owned();
    let alpn = tls.alpn_protocol().unwrap_or_default().to_vec();
    let cipher = tls
        .negotiated_cipher_suite()
        .map(|s| format!("{:?}", s.suite()))
        .unwrap_or_default();
    let cert = tls
        .peer_certificates()
        .and_then(|v| v.first())
        .map(|v| v.as_ref().to_vec())
        .unwrap_or_default();
    let verification = c
        .tls_verification
        .lock()
        .ok()
        .and_then(|error| error.clone());
    let authorized = verification.is_none() && (!c.tls_server || !cert.is_empty());
    let _ = out.send((
        id,
        Event::Secure(crate::network::tls::SessionInfo {
            protocol,
            alpn,
            cipher,
            cert,
            authorized,
            authorization_error: verification,
        }),
    ));
}

fn enqueue_tls_plaintext(c: &mut Connection) -> io::Result<()> {
    let Some(tls) = c.tls.as_mut() else {
        return Ok(());
    };
    if !(c.secured && c.tls_permitted && c.tls_written.is_none()) {
        return Ok(());
    }
    let Some((bytes, offset)) = c.writes.front_mut() else {
        return Ok(());
    };
    match tls.writer().write(&bytes[*offset..]) {
        Ok(n) => {
            *offset += n;
            if *offset == bytes.len() {
                c.tls_written = Some(bytes.len());
                c.writes.pop_front();
            }
        }
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
        Err(e) => return Err(e),
    }
    Ok(())
}

fn flush_tls_output(c: &mut Connection, id: Id, out: &Output) -> io::Result<()> {
    let Some(tls) = c.tls.as_mut() else {
        return Ok(());
    };
    if tls.wants_write() {
        match tls.write_tls(&mut c.socket) {
            Ok(_) => {
                c.activity = Instant::now();
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
    }
    if !tls.wants_write() {
        if let Some(n) = c.tls_written.take() {
            let _ = out.send((id, Event::Written(n)));
        }
        if c.finishing {
            c.finishing = false;
            let _ = out.send((id, Event::Finished));
        }
    }
    Ok(())
}

fn read_tls_plaintext(c: &mut Connection, id: Id, out: &Output) -> io::Result<()> {
    let Some(tls) = c.tls.as_mut() else {
        return Ok(());
    };
    if !(c.credit && c.secured && c.tls_permitted) {
        return Ok(());
    }
    let mut bytes = vec![0; 65536];
    match tls.reader().read(&mut bytes) {
        Ok(0) => {
            if c.ended {
                c.credit = false;
                let _ = out.send((id, Event::End));
            }
        }
        Ok(n) => {
            bytes.truncate(n);
            c.credit = false;
            let _ = out.send((id, Event::Data(bytes)));
        }
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
        Err(e) => return Err(e),
    }
    Ok(())
}

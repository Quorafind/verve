//! DNS resolver worker pool and DNS command/result handling inside the reactor.

use std::{
    io,
    sync::{Arc, Mutex, atomic::Ordering, mpsc},
    thread,
};

use super::{Command, Counters, Event, Id, Sender, ThreadCount, poll::ReactorLoop, tcp};

pub(super) fn spawn_workers(
    resolver: Sender,
    counters: Arc<Counters>,
) -> io::Result<mpsc::SyncSender<(Id, crate::network::dns::Query)>> {
    let (dns_tx, dns_rx) = mpsc::sync_channel::<(Id, crate::network::dns::Query)>(1024);
    let dns_rx = Arc::new(Mutex::new(dns_rx));
    for n in 0..2 {
        let rx = dns_rx.clone();
        let sender = resolver.clone();
        let counters = counters.clone();
        thread::Builder::new()
            .name(format!("verve-connect-dns-{n}"))
            .spawn(move || {
                let _count = ThreadCount::new(&counters.dns_threads);
                loop {
                    if counters.stopped.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(rx) = rx.lock() else {
                        break;
                    };
                    let Ok((id, query)) = rx.recv() else {
                        break;
                    };
                    drop(rx);
                    if counters.stopped.load(Ordering::Acquire) {
                        break;
                    }
                    sender.send(Command::DnsResult(id, crate::network::dns::resolve(query)));
                }
            })?;
    }
    Ok(dns_tx)
}

pub(super) fn connect_query(host: String, port: u16, family: u8) -> crate::network::dns::Query {
    crate::network::dns::Query {
        host,
        kind: format!("connect:{port}"),
        family,
        #[cfg(feature = "dns-records")]
        servers: Vec::new(),
        #[cfg(feature = "dns-records")]
        ttl: false,
    }
}

impl ReactorLoop {
    pub(super) fn handle_dns_query(&mut self, id: Id, query: crate::network::dns::Query) {
        if !self.permissions.dns {
            let _ = self.out.send((id, Event::Dns(Err("EACCES".into()))));
            return;
        }
        if self.dns.try_send((id, query)).is_err() {
            let _ = self.out.send((id, Event::Dns(Err("EAI_AGAIN".into()))));
        }
    }

    pub(super) fn handle_dns_result(
        &mut self,
        id: Id,
        result: Result<crate::network::dns::Answer, String>,
    ) {
        if let Some(job) = self.udp_jobs.remove(&id) {
            self.complete_udp_dns(id, job, result);
            return;
        }
        if !self.pending.contains_key(&id) {
            let _ = self.out.send((id, Event::Dns(result)));
            return;
        }
        match result {
            Ok(crate::network::dns::Answer::Connect(addresses)) => {
                tcp::open_connection(
                    id,
                    addresses,
                    &mut self.sockets,
                    &mut self.pending,
                    &self.poll,
                    &self.out,
                );
            }
            _ => {
                self.pending.remove(&id);
                let _ = self.out.send((
                    id,
                    Event::Error("ENOTFOUND".into(), "getaddrinfo ENOTFOUND".into()),
                ));
            }
        }
    }
}

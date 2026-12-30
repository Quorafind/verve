//! 文档私有管道上的 MessagePort。每次转移只交出编号，原端点留在本端转发。
//! 收到 Ready 才开始转发积压消息，否则它们可能先于携带端口的 postMessage 到达。

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use verve::clone::Cloned;
use verve::messaging::{PortEnd, PortEvent, remote_port_pair};

use crate::hub::lock;

// 高位标记本端导入的端点。两边均从 1 开始，发包时换到收件方的编号空间。
const IMPORTED: u64 = 1 << 63;
const MAX_PORTS: usize = 65_536;

#[derive(Debug, Serialize, Deserialize)]
pub(super) enum Packet {
    Ready(u64),
    Message {
        id: u64,
        #[serde(with = "super::messages::cloned")]
        message: Cloned,
        #[serde(deserialize_with = "verve_dom::bounded_vec::<_, _, MAX_PORTS>")]
        ports: Vec<u64>,
    },
    Close(u64),
}

#[derive(Clone)]
pub(super) struct Ports(Arc<Bridge>);

struct Bridge {
    table: Mutex<Table>,
    send: Box<dyn Fn(Packet) + Send + Sync>,
}

#[derive(Default)]
struct Table {
    last: u64,
    ends: HashMap<u64, Arc<PortEnd>>,
    waiting: HashSet<u64>,
    wakes: VecDeque<u64>,
    draining: bool,
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid renderer port transfer")
}

impl Ports {
    pub(super) fn new(send: impl Fn(Packet) + Send + Sync + 'static) -> Self {
        Self(Arc::new(Bridge {
            table: Mutex::default(),
            send: Box::new(send),
        }))
    }

    pub(super) fn export(&self, ports: Vec<PortEnd>) -> io::Result<Vec<u64>> {
        if ports.is_empty() {
            return Ok(Vec::new());
        }
        let mut table = lock(&self.0.table);
        if ports.len() > MAX_PORTS - table.ends.len()
            || table.last + ports.len() as u64 >= IMPORTED
            || ports.iter().any(PortEnd::is_closed)
        {
            return Err(invalid());
        }
        let mut ids = Vec::with_capacity(ports.len());
        for port in ports {
            table.last += 1;
            let id = table.last;
            table.waiting.insert(id);
            table.ends.insert(id, Arc::new(port));
            ids.push(id);
        }
        Ok(ids)
    }

    pub(super) fn import(&self, ids: Vec<u64>) -> io::Result<Vec<PortEnd>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut table = lock(&self.0.table);
        // 整批先验证，后登记。拒绝重复编号时不能替换仍在使用的路由。
        let mut unique = HashSet::new();
        if ids.len() > MAX_PORTS - table.ends.len()
            || ids.iter().any(|&id| {
                !(1..IMPORTED).contains(&id)
                    || table.ends.contains_key(&(id | IMPORTED))
                    || !unique.insert(id)
            })
        {
            return Err(invalid());
        }
        let mut ports = Vec::with_capacity(ids.len());
        for &id in &ids {
            let (app, bridge) = remote_port_pair();
            ports.push(app);
            table.ends.insert(id | IMPORTED, Arc::new(bridge));
        }
        drop(table);
        for id in ids {
            self.listen(id | IMPORTED)?;
            (self.0.send)(Packet::Ready(id));
        }
        Ok(ports)
    }

    pub(super) fn receive(&self, packet: Packet) -> io::Result<()> {
        match packet {
            Packet::Ready(id) if id & IMPORTED == 0 => self.listen(id),
            Packet::Ready(_) => Err(invalid()),
            Packet::Close(id) => {
                self.remove(id);
                Ok(())
            }
            Packet::Message { id, message, ports } => {
                let table = lock(&self.0.table);
                if id & !IMPORTED == 0 || table.waiting.contains(&id) {
                    return Err(invalid());
                }
                let end = table.ends.get(&id).cloned();
                drop(table);
                let ports = self.import(ports)?;
                // 对端发消息时本端可能已经关闭。仍须接收并释放随附端口，让对端回收。
                if let Some(end) = end {
                    end.send(message, ports);
                }
                Ok(())
            }
        }
    }

    fn listen(&self, id: u64) -> io::Result<()> {
        let mut table = lock(&self.0.table);
        if id & IMPORTED == 0 && !table.waiting.remove(&id) {
            return Err(invalid());
        }
        let end = table.ends.get(&id).cloned().ok_or_else(invalid)?;
        drop(table);
        // set_waker 可立即同步回调。端口存活时间可以超过文档，不能反向持有整张表。
        let bridge = Arc::downgrade(&self.0);
        end.set_waker(Arc::new(move || {
            if let Some(bridge) = bridge.upgrade() {
                Ports(bridge).wake(id);
            }
        }));
        Ok(())
    }

    fn remove(&self, id: u64) {
        let mut table = lock(&self.0.table);
        table.waiting.remove(&id);
        let end = table.ends.remove(&id);
        drop(table);
        if let Some(end) = end {
            end.close();
        }
    }

    // 只有一个排空者。队列刚空时并发的下一次唤醒不能抢在上一条消息发出前处理。
    // 收发与关闭都可能同步唤醒别的端口，因此不持表锁做这些操作。
    fn wake(&self, id: u64) {
        let mut table = lock(&self.0.table);
        table.wakes.push_back(id);
        if table.draining {
            return;
        }
        table.draining = true;
        while let Some(id) = table.wakes.pop_front() {
            let Some(end) = table.ends.get(&id).cloned() else {
                continue;
            };
            drop(table);
            self.drain(id, &end);
            drop(end);
            table = lock(&self.0.table);
        }
        table.draining = false;
    }

    fn drain(&self, id: u64, end: &PortEnd) {
        while let Some(event) = end.receive() {
            if let PortEvent::Message(message, ports) = event
                && let Ok(ports) = self.export(ports)
            {
                (self.0.send)(Packet::Message {
                    id: id ^ IMPORTED,
                    message,
                    ports,
                });
            } else {
                // 端点关闭或转移超限。不能跳过一条消息后继续投递后续消息。
                self.remove(id);
                (self.0.send)(Packet::Close(id ^ IMPORTED));
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{Receiver, channel};

    use super::*;

    fn side() -> (Ports, Receiver<Packet>) {
        let (tx, rx) = channel();
        let ports = Ports::new(move |packet| {
            let _ = tx.send(packet);
        });
        (ports, rx)
    }

    fn deliver(from: &Receiver<Packet>, to: &Ports) {
        let bytes = postcard::to_allocvec(&from.try_recv().unwrap()).unwrap();
        to.receive(postcard::from_bytes(&bytes).unwrap()).unwrap();
    }

    fn message(port: &PortEnd, tag: u8) -> Vec<PortEnd> {
        let Some(PortEvent::Message(data, ports)) = port.receive() else {
            panic!("expected port message");
        };
        assert_eq!(data.to_bytes().unwrap(), [tag]);
        ports
    }

    #[test]
    fn transfer_drains_queued_data_then_close_even_for_nested_ports() {
        let (a, ab) = side();
        let (b, ba) = side();
        let (here, sent) = remote_port_pair();
        let (inner, nested) = remote_port_pair();
        here.send(Cloned::undefined(), vec![nested]);
        here.send(Cloned::from_bytes(&[1]).unwrap(), vec![]);
        here.close();
        inner.send(Cloned::undefined(), vec![]);
        let ids = a.export(vec![sent]).unwrap();
        let there = b.import(ids).unwrap().pop().unwrap();
        assert!(ab.try_recv().is_err());
        deliver(&ba, &a); // Ready
        deliver(&ab, &b);
        let child = message(&there, 0).pop().unwrap();
        assert!(child.receive().is_none());
        deliver(&ab, &b);
        assert!(message(&there, 1).is_empty());
        deliver(&ab, &b);
        assert!(matches!(there.receive(), Some(PortEvent::Closed)));
        assert!(ab.try_recv().is_err());
        deliver(&ba, &a); // 嵌套端口已登记
        deliver(&ab, &b);
        assert!(message(&child, 0).is_empty());
        child.send(Cloned::undefined(), vec![]);
        child.close();
        deliver(&ba, &a);
        deliver(&ba, &a);
        assert!(message(&inner, 0).is_empty());
        assert!(matches!(inner.receive(), Some(PortEvent::Closed)));
        assert!(lock(&a.0.table).ends.is_empty());
        assert!(lock(&b.0.table).ends.is_empty());
    }

    #[test]
    fn simultaneous_transfers_use_separate_ids_and_drop_with_the_document() {
        let (a, ab) = side();
        let (b, ba) = side();
        let (one, sent_one) = remote_port_pair();
        let (two, sent_two) = remote_port_pair();
        let ids = a.export(vec![sent_one]).unwrap();
        let other = b.export(vec![sent_two]).unwrap();
        assert_eq!(ids, other);
        let b_one = b.import(ids).unwrap().pop().unwrap();
        let a_two = a.import(other).unwrap().pop().unwrap();
        deliver(&ab, &b);
        deliver(&ba, &a);
        one.send(Cloned::undefined(), vec![]);
        a_two.send(Cloned::from_bytes(&[1]).unwrap(), vec![]);
        deliver(&ab, &b);
        deliver(&ab, &b);
        assert!(message(&b_one, 0).is_empty());
        assert!(message(&two, 1).is_empty());
        drop(a);
        assert!(matches!(one.receive(), Some(PortEvent::Closed)));
        assert!(matches!(a_two.receive(), Some(PortEvent::Closed)));
        drop(b);
        assert!(matches!(b_one.receive(), Some(PortEvent::Closed)));
        assert!(matches!(two.receive(), Some(PortEvent::Closed)));
    }

    #[test]
    fn closing_while_a_transfer_is_in_flight_releases_the_nested_port() {
        let (a, ab) = side();
        let (b, ba) = side();
        let (here, sent) = remote_port_pair();
        let (inner, nested) = remote_port_pair();
        let mut imported = b.import(a.export(vec![sent]).unwrap()).unwrap();
        deliver(&ba, &a);
        here.send(Cloned::undefined(), vec![nested]);
        imported.pop().unwrap().close();
        deliver(&ab, &b);
        deliver(&ba, &a); // 原端口关闭
        deliver(&ba, &a); // 在途端口接收后立刻释放
        deliver(&ba, &a);
        assert!(matches!(inner.receive(), Some(PortEvent::Closed)));
        assert!(lock(&a.0.table).ends.is_empty());
        assert!(lock(&b.0.table).ends.is_empty());
    }

    #[test]
    fn invalid_transfers_never_replace_a_live_end() {
        let (a, ab) = side();
        for ids in [vec![0], vec![IMPORTED | 1], vec![1, 1]] {
            assert!(a.import(ids).is_err());
        }
        assert!(ab.try_recv().is_err());
        let _ports = a.import(vec![1]).unwrap();
        assert!(a.import(vec![2, 1]).is_err());
        assert_eq!(lock(&a.0.table).ends.len(), 1);
        assert!(a.receive(Packet::Ready(1 | IMPORTED)).is_err());
        assert!(a.receive(Packet::Ready(1)).is_err());
        assert!(
            a.receive(Packet::Message {
                id: IMPORTED,
                message: Cloned::undefined(),
                ports: vec![2],
            })
            .is_err()
        );
        assert_eq!(lock(&a.0.table).ends.len(), 1);
    }
}

//! 多个网络回调与 UI 共用一个写入者。生产者只入队，慢管道不占用 UI 和网络线程。
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::{Condvar, Mutex, PoisonError};

use verve_page::{PageInput, PointerKind};

use super::super::super::job::{Complete, Job, Reply};
use super::super::{
    invalid,
    wire::{self, ToPage},
};

const MAX_QUEUE: usize = 2048;
const MAX_BYTES: usize = 64 * 1024 * 1024;
// 管道可写不代表页面已执行输入。让大部分积压留在宿主，才能在 JS 忙时合并。
const MAX_IN_FLIGHT: usize = 8;

#[derive(PartialEq, Eq, Clone, Copy)]
enum Replace {
    Viewport,
    Move,
    Frame,
}

fn replaceable(job: &Job) -> Option<Replace> {
    match job {
        Job::Input(PageInput::Viewport { .. }) => Some(Replace::Viewport),
        Job::Input(PageInput::Pointer {
            kind: PointerKind::Move,
            ..
        }) => Some(Replace::Move),
        Job::Input(PageInput::Frame { .. }) => Some(Replace::Frame),
        _ => None,
    }
}

enum Packet {
    Encoded(Vec<u8>),
    // 三种固定大小的高频输入只在真正发送时编码，不为被替换的样本分配缓冲区。
    Input(Replace, PageInput),
}

impl Packet {
    fn cost(&self) -> usize {
        match self {
            Self::Encoded(bytes) => bytes.len(),
            Self::Input(..) => size_of::<PageInput>(),
        }
    }

    fn encode(self, serial: u64) -> Vec<u8> {
        match self {
            Self::Encoded(bytes) => bytes,
            Self::Input(_, input) => wire::encode(&ToPage::Job {
                serial,
                job: Job::Input(input),
            })
            .expect("fixed-size renderer input"),
        }
    }
}

#[derive(Default)]
struct State {
    jobs: VecDeque<Packet>,
    // 记录入队时前一条作业的序号。正常按入队顺序写，作业额度用尽时允许控制包先走。
    controls: VecDeque<(u64, Vec<u8>)>,
    // 已写入管道的作业仍可能在卡住的 JS 后排队，须等应用回执才能释放字节额度。
    flight: VecDeque<usize>,
    bytes: usize,
    sent: u64,
    applied: u64,
    callbacks: HashMap<u64, Complete>,
    closed: bool,
}

impl State {
    fn reserve(&mut self, count: usize, bytes: usize) -> io::Result<()> {
        if self.closed
            || self.jobs.len() + self.controls.len() + count > MAX_QUEUE
            || self.bytes + bytes > MAX_BYTES
        {
            return Err(invalid("renderer queue closed or full"));
        }
        self.bytes += bytes;
        Ok(())
    }

    fn replace_offset(&self, kind: Replace) -> Option<usize> {
        let busy = self.sent - self.applied >= MAX_IN_FLIGHT as u64;
        if !busy
            && self
                .controls
                .back()
                .is_some_and(|(after, _)| *after == self.sent)
        {
            return None;
        }
        for (offset, packet) in self.jobs.iter().rev().enumerate() {
            let Packet::Input(previous, _) = packet else {
                break;
            };
            if *previous == kind {
                return Some(offset);
            }
            // 页面执行 Frame 前会依次提交尺寸和指针，不能跨帧替换这两项。
            // 没有积压时只合并连续同类输入，保留平时的派发节奏。
            if *previous == Replace::Frame || !busy {
                break;
            }
        }
        None
    }

    fn pop(&mut self) -> Option<Vec<u8>> {
        let written = self.applied + self.flight.len() as u64;
        let blocked = self.flight.len() == MAX_IN_FLIGHT;
        // 页面可能正在同步等 Cookie、站点存储或网络回复，不能让这些包等页面回执。
        if self
            .controls
            .front()
            .is_some_and(|(after, _)| blocked || *after <= written)
        {
            let (_, data) = self.controls.pop_front()?;
            self.bytes -= data.len();
            return Some(data);
        }
        if blocked {
            return None;
        }
        let packet = self.jobs.pop_front()?;
        self.flight.push_back(packet.cost());
        Some(packet.encode(written + 1))
    }
}

#[derive(Default)]
pub(super) struct Queue {
    state: Mutex<State>,
    ready: Condvar,
}

impl Queue {
    pub(super) fn job(&self, job: Job, callback: Option<Complete>) -> io::Result<u64> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let serial = state.sent + 1;
        let stop = matches!(job, Job::Stop);
        let kind = callback.is_none().then(|| replaceable(&job)).flatten();
        let packet = match (kind, job) {
            (Some(kind), Job::Input(input)) => {
                let packet = Packet::Input(kind, input);
                if let Some(offset) = state.replace_offset(kind) {
                    let index = state.jobs.len() - 1 - offset;
                    if kind == Replace::Frame {
                        // 宿主超时重试时，尚未发出的帧仍占原来的位置和作业编号。
                        state.jobs[index] = packet;
                        return Ok(state.sent - offset as u64 + 1);
                    }
                    // 保留 Move 与 Viewport 各自最新样本的相对顺序，序号在出队时写入。
                    state.jobs.remove(index);
                    state.jobs.push_back(packet);
                    return Ok(state.sent + 1);
                }
                packet
            }
            (_, job) => Packet::Encoded(wire::encode(&ToPage::Job { serial, job })?),
        };
        if serial - state.applied > MAX_QUEUE as u64 {
            return Err(invalid("renderer stopped consuming jobs"));
        }
        if stop {
            // Stop 仍按作业顺序修改文档；中断必须能到达正在阻塞作业窗口的脚本。
            let interrupt = wire::encode(&ToPage::Interrupt)?;
            state.reserve(2, packet.cost() + interrupt.len())?;
            state.controls.push_back((serial - 1, interrupt));
        } else {
            state.reserve(1, packet.cost())?;
        }
        state.jobs.push_back(packet);
        state.sent = serial;
        if let Some(callback) = callback {
            state.callbacks.insert(serial, callback);
        }
        if stop || state.flight.len() < MAX_IN_FLIGHT {
            self.ready.notify_one();
        }
        // 子进程序号 1 是初始化作业。
        Ok(serial + 1)
    }

    pub(super) fn send(&self, message: ToPage) -> io::Result<()> {
        let packet = wire::encode(&message)?;
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.reserve(1, packet.len())?;
        let after = state.sent;
        state.controls.push_back((after, packet));
        self.ready.notify_one();
        Ok(())
    }

    pub(super) fn next(&self) -> Option<Vec<u8>> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        while !state.closed {
            if let Some(packet) = state.pop() {
                return Some(packet);
            }
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        None
    }

    pub(super) fn complete(&self, serial: u64, result: Reply) -> io::Result<()> {
        let callback = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if serial != state.applied + 1 || serial > state.sent {
                return Err(invalid("invalid renderer job number"));
            }
            let bytes = state
                .flight
                .pop_front()
                .ok_or_else(|| invalid("renderer job not sent"))?;
            state.bytes -= bytes;
            state.applied = serial;
            if state.flight.len() == MAX_IN_FLIGHT - 1 && !state.jobs.is_empty() {
                self.ready.notify_one();
            }
            state.callbacks.remove(&serial)
        };
        if let Some(callback) = callback {
            callback(result);
        }
        Ok(())
    }

    pub(super) fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.closed = true;
        state.jobs.clear();
        state.controls.clear();
        state.callbacks.clear();
        self.ready.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pop(queue: &Queue) -> ToPage {
        // 直接检查是否可写，回归时无需等待一个永远不会来的回执。
        let bytes = queue.state.lock().unwrap().pop().expect("ready packet");
        wire::read(&mut &*bytes).unwrap()
    }

    fn saturate(queue: &Queue) -> u64 {
        for serial in 1..=MAX_IN_FLIGHT as u64 {
            assert_eq!(queue.job(Job::Flush, None).unwrap(), serial + 1);
            assert!(matches!(pop(queue), ToPage::Job { serial: n, .. } if n == serial));
        }
        MAX_IN_FLIGHT as u64
    }

    fn moved(x: f32) -> Job {
        Job::Input(PageInput::Pointer {
            kind: PointerKind::Move,
            pointer: verve_dom::Pointer {
                x,
                ..Default::default()
            },
            target: None,
        })
    }

    #[test]
    fn control_packets_keep_their_place_when_the_page_can_accept_jobs() {
        let queue = Queue::default();
        assert_eq!(queue.job(moved(1.), None).unwrap(), 2);
        queue.send(ToPage::FrameConsumed).unwrap();
        assert_eq!(queue.job(moved(2.), None).unwrap(), 3);
        assert!(matches!(pop(&queue), ToPage::Job { serial: 1, .. }));
        assert!(matches!(pop(&queue), ToPage::FrameConsumed));
        assert!(matches!(pop(&queue), ToPage::Job { serial: 2, .. }));
    }

    #[test]
    fn busy_page_bounds_motion_and_frame_retries_without_crossing_the_frame() {
        let queue = Queue::default();
        let before = saturate(&queue);
        for n in 0..=4096 {
            let x = n as f32;
            queue.job(moved(x), None).unwrap();
            queue
                .job(
                    Job::Input(PageInput::Viewport {
                        width: 600. + x,
                        height: 480.,
                        scale: 1.,
                    }),
                    None,
                )
                .unwrap();
            let frame = queue
                .job(Job::Input(PageInput::Frame { now: 0. }), None)
                .unwrap();
            assert_eq!(frame, before + 4);
        }
        queue.job(moved(5000.), None).unwrap();
        {
            let mut state = queue.state.lock().unwrap();
            assert!(state.pop().is_none());
            assert_eq!(state.jobs.len(), 5);
        }
        for n in 1..=5 {
            queue.complete(n, Reply::Done).unwrap();
            let ToPage::Job {
                serial,
                job: Job::Input(input),
            } = pop(&queue)
            else {
                panic!("expected queued input");
            };
            assert_eq!(serial, before + n);
            match (n, input) {
                (1, PageInput::Pointer { pointer, .. }) => assert_eq!(pointer.x, 0.),
                (2, PageInput::Viewport { width, .. }) => assert_eq!(width, 600.),
                (3, PageInput::Frame { .. }) => {}
                (4, PageInput::Viewport { width, .. }) => assert_eq!(width, 4696.),
                (5, PageInput::Pointer { pointer, .. }) => assert_eq!(pointer.x, 5000.),
                (_, input) => panic!("wrong input at {n}: {input:?}"),
            }
        }
        for n in 6..=before + 5 {
            queue.complete(n, Reply::Done).unwrap();
        }
        assert_eq!(queue.state.lock().unwrap().bytes, 0);
    }

    #[test]
    fn busy_page_can_receive_sync_responses_and_one_interrupt_before_ordered_stop() {
        use crate::{cookies::renderer::Response as Profile, net::renderer::Response as Network};

        let queue = Queue::default();
        let before = saturate(&queue);
        queue
            .job(
                Job::Visibility {
                    visible: false,
                    epoch: 7,
                },
                None,
            )
            .unwrap();
        queue.send(ToPage::Profile(1, Profile::Done)).unwrap();
        queue.send(ToPage::Network(Network::End(2))).unwrap();
        queue.send(ToPage::FrameConsumed).unwrap();
        assert_eq!(queue.job(Job::Stop, None).unwrap(), before + 3);
        assert!(matches!(pop(&queue), ToPage::Profile(1, Profile::Done)));
        assert!(matches!(pop(&queue), ToPage::Network(Network::End(2))));
        assert!(matches!(pop(&queue), ToPage::FrameConsumed));
        assert!(matches!(pop(&queue), ToPage::Interrupt));
        assert!(queue.state.lock().unwrap().pop().is_none());
        queue.complete(1, Reply::Done).unwrap();
        assert!(matches!(pop(&queue), ToPage::Job {
            serial, job: Job::Visibility { visible: false, epoch: 7 }
        } if serial == before + 1));
        queue.complete(2, Reply::Done).unwrap();
        assert!(matches!(pop(&queue), ToPage::Job {
            serial, job: Job::Stop
        } if serial == before + 2));
        assert!(queue.state.lock().unwrap().pop().is_none());
    }

    #[test]
    fn callbacks_are_ordered_and_never_replaced_by_pending_samples() {
        let queue = Queue::default();
        let before = saturate(&queue);
        let (tx, rx) = std::sync::mpsc::channel();
        for n in 1..=2 {
            let tx = tx.clone();
            let callback: Complete = Box::new(move |_| tx.send(n).unwrap());
            queue.job(moved(0.), None).unwrap();
            queue.job(moved(n as f32), Some(callback)).unwrap();
        }
        for n in 1..=4 {
            queue.complete(n, Reply::Done).unwrap();
            assert!(matches!(pop(&queue), ToPage::Job { serial, .. } if serial == before + n));
        }
        assert!(rx.try_recv().is_err());
        for n in 5..=before + 4 {
            queue.complete(n, Reply::Done).unwrap();
        }
        assert_eq!(rx.try_iter().collect::<Vec<_>>(), [1, 2]);
    }

    #[test]
    fn blocked_scripts_hold_bytes_until_execution() {
        let queue = Queue::default();
        queue
            .job(Job::Input(PageInput::Text("paste".repeat(8192))), None)
            .unwrap();
        assert!(queue.complete(1, Reply::Done).is_err());
        let bytes = queue.next().unwrap();
        assert_eq!(queue.state.lock().unwrap().bytes, bytes.len());
        queue.complete(1, Reply::Done).unwrap();
        assert_eq!(queue.state.lock().unwrap().bytes, 0);
    }

    #[test]
    fn only_adjacent_unsent_jobs_are_coalesced() {
        let queue = Queue::default();
        let size = |width| {
            Job::Input(PageInput::Viewport {
                width,
                height: 500.,
                scale: 1.,
            })
        };
        assert_eq!(queue.job(size(300.), None).unwrap(), 2);
        assert_eq!(queue.job(size(400.), None).unwrap(), 2);
        assert_eq!(queue.job(Job::EarlyFreeze, None).unwrap(), 3);
        assert_eq!(queue.job(size(500.), None).unwrap(), 4);
        let bytes = queue.next().unwrap();
        assert!(matches!(
            wire::read::<ToPage>(&mut &*bytes).unwrap(),
            ToPage::Job {
                serial: 1,
                job: Job::Input(PageInput::Viewport { width: 400., .. }),
                ..
            }
        ));
        assert!(queue.complete(2, Reply::Done).is_err());
        queue.complete(1, Reply::Done).unwrap();
        assert!(queue.complete(1, Reply::Done).is_err());
        queue.close();
        assert!(queue.next().is_none());
        assert!(queue.job(Job::Stop, None).is_err());
    }
}

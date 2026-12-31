//! 多个网络回调与 UI 共用一个写入者。生产者只入队，慢管道不占用 UI 和网络线程。
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::{Condvar, LazyLock, Mutex, PoisonError};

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
// 仅拼接已排队的小包，限制锁内拷贝和一次取出的报文数。
const MAX_BATCH_BYTES: usize = 8 * 1024;
const MAX_BATCH_PACKETS: usize = 32;

// 额度归还没有文档字段，所有窗口共用同一份不可变编码。
type Bytes = Cow<'static, [u8]>;
static FRAME_CONSUMED: LazyLock<Vec<u8>> =
    LazyLock::new(|| wire::encode(&ToPage::FrameConsumed).expect("fixed frame credit"));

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
}

#[derive(Default)]
struct State {
    jobs: VecDeque<Packet>,
    // 记录入队时前一条作业的序号。正常按入队顺序写，作业额度用尽时允许控制包先走。
    controls: VecDeque<(u64, Bytes)>,
    // 已写入管道的作业仍可能在卡住的 JS 后排队，须等应用回执才能释放字节额度。
    flight: VecDeque<usize>,
    bytes: usize,
    sent: u64,
    applied: u64,
    callbacks: HashMap<u64, Complete>,
    closed: bool,
    waiting: bool,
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

    fn pop(&mut self) -> Option<Bytes> {
        let written = self.applied + self.flight.len() as u64;
        let blocked = self.flight.len() == MAX_IN_FLIGHT;
        // 页面可能正在同步等 Cookie、站点存储或网络回复，不能让这些包等页面回执。
        let credit: &[u8] = if self
            .controls
            .front()
            .is_some_and(|(after, _)| blocked || *after <= written)
        {
            let (after, mut data) = self.controls.pop_front()?;
            // 热缓存往往连续返回 Head、正文、End。保留包头、不等待新数据、
            // 不跨作业边界。长正文只利用预留尾部，不在锁内重新分配大块。
            let limit = match &data {
                Cow::Borrowed(_) => MAX_BATCH_BYTES,
                Cow::Owned(v) => v.capacity().clamp(MAX_BATCH_BYTES, wire::CACHE_BATCH),
            };
            for _ in 1..MAX_BATCH_PACKETS {
                let Some((next, bytes)) = self.controls.front() else {
                    break;
                };
                if *next != after || data.len() + bytes.len() > limit {
                    break;
                }
                data.to_mut().extend_from_slice(bytes);
                self.controls.pop_front();
            }
            self.bytes -= data.len();
            // 宿主消费完一帧后可能立刻请求下一帧。仅在两者已相邻入队时合写，
            // 不等下一次刷新，也不越过尚未发出的控制包或作业额度。
            let Cow::Borrowed(credit) = data else {
                return Some(data);
            };
            if blocked
                || self
                    .controls
                    .front()
                    .is_some_and(|(next, _)| *next <= written)
                || !matches!(self.jobs.front(), Some(Packet::Input(Replace::Frame, _)))
            {
                return Some(Cow::Borrowed(credit));
            }
            credit
        } else {
            &[]
        };
        if blocked {
            return None;
        }
        let packet = self.jobs.pop_front()?;
        self.flight.push_back(packet.cost());
        let bytes = match packet {
            Packet::Encoded(bytes) => bytes,
            Packet::Input(_, input) => {
                wire::encode_input(written + 1, input, credit).expect("fixed-size renderer input")
            }
        };
        Some(Cow::Owned(bytes))
    }
}

#[derive(Default)]
pub(super) struct Queue {
    state: Mutex<State>,
    ready: Condvar,
}

impl Queue {
    /// sent 是分配给作业的序号，不等于写入管道的总数。反馈不能等写线程释放锁。
    pub(super) fn feedback_snapshot(&self) -> String {
        let Ok(state) = self.state.try_lock() else {
            return "queue=unavailable".to_owned();
        };
        let (enqueued, applied) = (state.sent, state.applied);
        let (pending, flight) = (state.jobs.len(), state.flight.len());
        let (controls, bytes) = (state.controls.len(), state.bytes);
        drop(state);
        format!(
            "jobs_enqueued={enqueued} jobs_applied={applied} jobs_pending={pending} \
             jobs_in_flight={flight} controls_pending={controls} reserved_bytes={bytes}"
        )
    }

    fn wake_writer(&self, state: &mut State) {
        // 每个连接只有一个写线程。与 wait 在同一把锁下交接，连续入队只唤醒一次。
        if std::mem::take(&mut state.waiting) {
            self.ready.notify_one();
        }
    }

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
            state
                .controls
                .push_back((serial - 1, Cow::Owned(interrupt)));
        } else {
            state.reserve(1, packet.cost())?;
        }
        state.jobs.push_back(packet);
        state.sent = serial;
        if let Some(callback) = callback {
            state.callbacks.insert(serial, callback);
        }
        if stop || state.flight.len() < MAX_IN_FLIGHT {
            self.wake_writer(&mut state);
        }
        // 子进程序号 1 是初始化作业。
        Ok(serial + 1)
    }

    pub(super) fn send(&self, message: ToPage) -> io::Result<()> {
        let packet = match message {
            ToPage::FrameConsumed => Cow::Borrowed(FRAME_CONSUMED.as_slice()),
            _ => Cow::Owned(wire::encode_queued(&message)?),
        };
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.reserve(1, packet.len())?;
        let after = state.sent;
        state.controls.push_back((after, packet));
        self.wake_writer(&mut state);
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn try_next(&self) -> Option<ToPage> {
        let bytes = self.state.lock().unwrap().pop()?;
        let mut input = bytes.as_ref();
        let packet = wire::read(&mut input).unwrap();
        assert!(input.is_empty());
        Some(packet)
    }

    pub(super) fn next(&self) -> Option<Bytes> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        while !state.closed {
            if let Some(packet) = state.pop() {
                return Some(packet);
            }
            state.waiting = true;
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
            state.waiting = false;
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
                self.wake_writer(&mut state);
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
        self.wake_writer(&mut state);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pop(queue: &Queue) -> ToPage {
        // 直接检查是否可写，回归时无需等待一个永远不会来的回执。
        queue.try_next().expect("ready packet")
    }

    #[test]
    fn feedback_does_not_wait_for_queue_lock() {
        let queue = Queue::default();
        let _held = queue.state.lock().expect("hold queue");
        assert_eq!(queue.feedback_snapshot(), "queue=unavailable");
    }

    #[test]
    fn frame_credit_is_shared_until_batched_without_changing_packet_order() {
        let queue = Queue::default();
        let first = wire::encode(&ToPage::FrameConsumed).unwrap();
        queue.send(ToPage::FrameConsumed).unwrap();
        let credit = queue.next().unwrap();
        assert!(matches!(credit, Cow::Borrowed(_)));
        assert_eq!(credit.as_ref(), first);
        queue.send(ToPage::FrameConsumed).unwrap();
        queue.send(ToPage::Diagnostics).unwrap();
        let batch = queue.next().unwrap();
        assert!(matches!(batch, Cow::Owned(_)));
        let mut input = batch.as_ref();
        assert!(matches!(
            wire::read(&mut input).unwrap(),
            ToPage::FrameConsumed
        ));
        assert!(matches!(
            wire::read(&mut input).unwrap(),
            ToPage::Diagnostics
        ));
        assert!(input.is_empty());
        queue.send(ToPage::FrameConsumed).unwrap();
        let next = queue.next().unwrap();
        assert_eq!(next.as_ptr(), credit.as_ptr());
        assert_eq!(next.as_ref(), first);
        assert_eq!(queue.state.lock().unwrap().bytes, 0);
    }

    #[test]
    fn queued_credit_and_next_frame_share_one_write_with_distinct_accounting() {
        let queue = Queue::default();
        queue.send(ToPage::FrameConsumed).unwrap();
        queue
            .job(Job::Input(PageInput::Frame { now: 1.25 }), None)
            .unwrap();
        queue.send(ToPage::Diagnostics).unwrap();
        let batch = queue.next().unwrap();
        let mut input = batch.as_ref();
        assert!(matches!(
            wire::read(&mut input).unwrap(),
            ToPage::FrameConsumed
        ));
        assert!(matches!(
            wire::read(&mut input).unwrap(),
            ToPage::Job {
                serial: 1,
                job: Job::Input(PageInput::Frame { now })
            } if now == 1.25
        ));
        assert!(input.is_empty());
        assert!(matches!(pop(&queue), ToPage::Diagnostics));
        assert_eq!(queue.state.lock().unwrap().bytes, size_of::<PageInput>());
        queue.complete(1, Reply::Done).unwrap();
        assert_eq!(queue.state.lock().unwrap().bytes, 0);
    }

    #[test]
    fn queued_credit_never_takes_a_blocked_frame_or_jumps_a_response() {
        use crate::net::renderer::Response;

        let queue = Queue::default();
        let before = saturate(&queue);
        queue.send(ToPage::FrameConsumed).unwrap();
        queue
            .job(Job::Input(PageInput::Frame { now: 1. }), None)
            .unwrap();
        assert!(matches!(pop(&queue), ToPage::FrameConsumed));
        assert!(queue.state.lock().unwrap().pop().is_none());
        queue.complete(1, Reply::Done).unwrap();
        assert!(matches!(pop(&queue), ToPage::Job { serial, .. } if serial == before + 1));

        let queue = Queue::default();
        queue.send(ToPage::FrameConsumed).unwrap();
        queue
            .send(ToPage::Network(Response::Chunk(
                1,
                vec![1; MAX_BATCH_BYTES],
            )))
            .unwrap();
        queue
            .job(Job::Input(PageInput::Frame { now: 2. }), None)
            .unwrap();
        assert!(matches!(pop(&queue), ToPage::FrameConsumed));
        assert!(matches!(
            pop(&queue),
            ToPage::Network(Response::Chunk(1, _))
        ));
        assert!(matches!(pop(&queue), ToPage::Job { serial: 1, .. }));
    }

    #[test]
    fn cached_chunk_and_end_share_one_write_without_moving_body() {
        use crate::net::renderer::Response as Network;

        let queue = Queue::default();
        let bytes = vec![11; 64 * 1024];
        queue
            .send(ToPage::Network(Network::Chunk(u64::MAX, bytes.clone())))
            .unwrap();
        let original = queue.state.lock().unwrap().controls[0].1.as_ptr();
        queue.send(ToPage::Network(Network::End(u64::MAX))).unwrap();
        queue.send(ToPage::FrameConsumed).unwrap();
        let batch = queue.next().unwrap();
        assert_eq!(batch.as_ptr(), original);
        assert_eq!(batch.len(), wire::CACHE_BATCH);
        let mut input = batch.as_ref();
        assert!(matches!(
            wire::read(&mut input).unwrap(),
            ToPage::Network(Network::Chunk(u64::MAX, data)) if data == bytes
        ));
        assert!(matches!(
            wire::read(&mut input).unwrap(),
            ToPage::Network(Network::End(u64::MAX))
        ));
        assert!(input.is_empty());
        assert!(matches!(pop(&queue), ToPage::FrameConsumed));
        assert_eq!(queue.state.lock().unwrap().bytes, 0);
    }

    #[test]
    fn cached_response_batches_without_crossing_large_chunks_or_jobs() {
        use crate::net::renderer::Response as Network;

        let queue = Queue::default();
        for packet in [
            Network::Head(1, 200, "OK".into(), vec![]),
            Network::Chunk(1, vec![10; 512]),
            Network::End(1),
            Network::Chunk(2, vec![20; wire::CACHE_BATCH]),
            Network::End(2),
        ] {
            queue.send(ToPage::Network(packet)).unwrap();
        }
        queue.job(Job::Flush, None).unwrap();
        queue.send(ToPage::FrameConsumed).unwrap();
        let batch = queue.state.lock().unwrap().pop().unwrap();
        let mut input = batch.as_ref();
        assert!(matches!(
            wire::read(&mut input).unwrap(),
            ToPage::Network(Network::Head(1, 200, ..))
        ));
        assert!(
            matches!(wire::read(&mut input).unwrap(), ToPage::Network(Network::Chunk(1, data)) if data == vec![10; 512])
        );
        assert!(matches!(
            wire::read(&mut input).unwrap(),
            ToPage::Network(Network::End(1))
        ));
        assert!(input.is_empty());
        assert!(
            matches!(pop(&queue), ToPage::Network(Network::Chunk(2, data)) if data == vec![20; wire::CACHE_BATCH])
        );
        assert!(matches!(pop(&queue), ToPage::Network(Network::End(2))));
        assert!(matches!(pop(&queue), ToPage::Job { serial: 1, .. }));
        assert!(matches!(pop(&queue), ToPage::FrameConsumed));
        queue.complete(1, Reply::Done).unwrap();
        assert_eq!(queue.state.lock().unwrap().bytes, 0);
    }

    fn saturate(queue: &Queue) -> u64 {
        for serial in 1..=MAX_IN_FLIGHT as u64 {
            assert_eq!(queue.job(Job::Flush, None).unwrap(), serial + 1);
            assert!(matches!(pop(queue), ToPage::Job { serial: n, .. } if n == serial));
        }
        MAX_IN_FLIGHT as u64
    }

    #[test]
    fn sleeping_writer_wakes_for_control_credit_and_close() {
        use std::sync::{Arc, mpsc};
        use std::time::{Duration, Instant};

        let queue = Arc::new(Queue::default());
        let before = saturate(&queue);
        let (tx, rx) = mpsc::channel();
        let reader = Arc::clone(&queue);
        let writer = std::thread::spawn(move || {
            for _ in 0..3 {
                tx.send(reader.next()).unwrap();
            }
        });
        let timeout = Duration::from_secs(3);
        let wait = || {
            let deadline = Instant::now() + timeout;
            while !queue.state.lock().unwrap().waiting {
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
        };
        wait();
        queue.job(Job::Flush, None).unwrap();
        assert!(queue.state.lock().unwrap().waiting);
        queue.send(ToPage::FrameConsumed).unwrap();
        let bytes = rx.recv_timeout(timeout).unwrap().unwrap();
        assert!(matches!(
            wire::read(&mut bytes.as_ref()).unwrap(),
            ToPage::FrameConsumed
        ));
        wait();
        queue.complete(1, Reply::Done).unwrap();
        let bytes = rx.recv_timeout(timeout).unwrap().unwrap();
        assert!(matches!(
            wire::read(&mut bytes.as_ref()).unwrap(),
            ToPage::Job { serial, .. } if serial == before + 1
        ));
        wait();
        queue.close();
        assert!(rx.recv_timeout(timeout).unwrap().is_none());
        writer.join().unwrap();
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
        let batch = queue.state.lock().unwrap().pop().unwrap();
        let mut input = batch.as_ref();
        assert!(matches!(
            wire::read(&mut input).unwrap(),
            ToPage::Profile(1, Profile::Done)
        ));
        assert!(matches!(
            wire::read(&mut input).unwrap(),
            ToPage::Network(Network::End(2))
        ));
        assert!(matches!(
            wire::read(&mut input).unwrap(),
            ToPage::FrameConsumed
        ));
        assert!(matches!(wire::read(&mut input).unwrap(), ToPage::Interrupt));
        assert!(input.is_empty());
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

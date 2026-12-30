//! Windows 连续导航时，只复用刚刚空闲的宿主写线程。每个活跃文档仍独占写线程。
use std::sync::mpsc::{SyncSender, TrySendError, sync_channel};

use super::{Arc, ChildStdin, Connection, Duration, Mutex, PoisonError, io, thread};

type Work = (Arc<Connection>, ChildStdin);
static IDLE: Mutex<Option<SyncSender<Work>>> = Mutex::new(None);
const GRACE: Duration = Duration::from_millis(250);

pub(super) fn start(link: Arc<Connection>, input: ChildStdin) -> io::Result<()> {
    let Some(work) = dispatch(&IDLE, (link, input)) else {
        return Ok(());
    };
    thread::Builder::new()
        .name("renderer-writer".into())
        .stack_size(2 * 1024 * 1024)
        .spawn(move || {
            let mut current = work;
            loop {
                let (link, input) = current;
                // 先释放整条连接和原管道，再登记空闲。新登记会唤醒并淘汰上个等待者。
                link.write_packets(input);
                let (tx, rx) = sync_channel(0);
                *IDLE.lock().unwrap_or_else(PoisonError::into_inner) = Some(tx);
                let Ok(next) = rx.recv_timeout(GRACE) else {
                    break;
                };
                current = next;
            }
        })?;
    Ok(())
}

fn dispatch<T>(idle: &Mutex<Option<SyncSender<T>>>, work: T) -> Option<T> {
    let Some(sender) = idle.lock().unwrap_or_else(PoisonError::into_inner).take() else {
        return Some(work);
    };
    // 零容量通道保证只有已在等待的线程能接手。遇到登记或超时竞态，
    // 由调用者取回完整任务另建线程，不等待旧线程退出，也不把连接留在槽里。
    match sender.try_send(work) {
        Ok(()) => None,
        Err(TrySendError::Full(work) | TrySendError::Disconnected(work)) => Some(work),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_hands_off_once_to_waiting_writer() {
        let (tx, rx) = sync_channel(0);
        let idle = Mutex::new(None);
        let writer = thread::spawn(move || rx.recv_timeout(Duration::from_secs(5)).unwrap());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            *idle.lock().unwrap() = Some(tx.clone());
            if dispatch(&idle, 42).is_none() {
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            thread::yield_now();
        }
        assert_eq!(dispatch(&idle, 43), Some(43));
        assert_eq!(writer.join().unwrap(), 42);
    }

    #[test]
    fn dispatch_keeps_work_when_writer_is_not_waiting_or_expired() {
        let (tx, rx) = sync_channel(0);
        let idle = Mutex::new(Some(tx));
        assert_eq!(dispatch(&idle, 1), Some(1));
        assert!(rx.recv().is_err());
        let (tx, rx) = sync_channel(0);
        drop(rx);
        *idle.lock().unwrap() = Some(tx);
        assert_eq!(dispatch(&idle, 2), Some(2));
        assert_eq!(dispatch(&idle, 3), Some(3));
    }
}

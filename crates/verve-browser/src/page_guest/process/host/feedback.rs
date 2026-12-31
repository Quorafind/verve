//! 快速反馈只读宿主已有状态。不要保留错误原文、URL、作业内容或渲染器发来的字符串。
use std::io;
use std::process::{Child, ExitStatus};
use std::sync::OnceLock;

use super::{Connection, RendererProcess};

#[derive(Default)]
pub(super) struct Feedback {
    pub(super) pid: OnceLock<u32>,
    pub(super) ready: OnceLock<()>,
    failure: OnceLock<String>,
}

/// 标注首先观察到故障的位置。收包失败可能源于网络、解码或校验，不等于子进程崩溃。
#[derive(Clone, Copy, Debug)]
pub(super) enum Source {
    ReaderStart,
    Launch,
    HandshakeWrite,
    HandshakeRead,
    WriterStart,
    Receive,
    Write,
    QueueJob,
    QueueControl,
    ReaderPanic,
}

impl RendererProcess {
    pub(in crate::page_guest) fn feedback_snapshot(&self) -> String {
        match self.link.feedback.failure.get() {
            Some(failure) => failure.clone(),
            None => format!("ipc_state=active {}", self.link.progress()),
        }
    }
}

impl Connection {
    /// Windows 可能先关闭管道才让进程句柄变为有信号。只允许读写线程短暂复查，
    /// 每次查询后立即释放锁，宿主仍可随时关闭标签，正常收包和复制报告无需等待。
    #[cfg(windows)]
    pub(super) fn observe_disconnect(&self, error: &io::Error) {
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        if !matches!(
            error.kind(),
            io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe
        ) {
            return;
        }
        for delay in [1, 2, 4, 8] {
            if self.stopped.load(Ordering::Acquire) {
                return;
            }
            if let Ok(mut guard) = self.child.try_lock()
                && !matches!(guard.as_mut().map(Child::try_wait), Some(Ok(None)))
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(delay));
        }
    }

    fn progress(&self) -> String {
        let (phase, pid) = match self.feedback.pid.get() {
            Some(pid) if self.feedback.ready.get().is_some() => ("ready", pid.to_string()),
            Some(pid) => ("handshake", pid.to_string()),
            None => ("launch", "unknown".to_owned()),
        };
        let outgoing = self.outgoing.feedback_snapshot();
        let incoming = match self.incoming.try_lock() {
            Ok(state) => format!(
                "events_pending={} frame_pending={}",
                state.events.len(),
                state.frame.is_some() || state.observed.is_some()
            ),
            Err(_) => "inbox=unavailable".to_owned(),
        };
        format!("ipc_phase={phase} renderer_pid={pid} {outgoing} {incoming}")
    }

    /// 在持有 Child 的停机临界区内调用，早于清空队列、发布 stopped 和宿主终止请求。
    pub(super) fn remember_failure(
        &self,
        source: Source,
        error: &io::Error,
        child: Option<&mut Child>,
    ) {
        // 仅采纳宿主发起终止前已确认的退出码。读到 EOF 时进程也可能尚未退出。
        let exit = before_termination(child.map(Child::try_wait));
        let os = error
            .raw_os_error()
            .map_or_else(String::new, |code| format!(" os_error={code}"));
        let _ = self.feedback.failure.set(format!(
            "ipc_state=stopped ipc_source={source:?} ipc_error={:?}{os} {exit} {}",
            error.kind(),
            self.progress()
        ));
    }
}

fn before_termination(observed: Option<io::Result<Option<ExitStatus>>>) -> String {
    let status = match observed {
        Some(Ok(Some(status))) => status,
        Some(Ok(None)) => return "exit_code=unknown termination=host_requested".to_owned(),
        Some(Err(_)) => return "exit_code=unknown termination=status_unavailable".to_owned(),
        None => return "exit_code=unavailable termination=no_child".to_owned(),
    };
    if let Some(code) = status.code() {
        // Windows 的 NTSTATUS 经 std::process 映射为有符号 i32，按原始位型显示。
        #[cfg(windows)]
        return format!("exit_code=0x{:08X} termination=observed", code as u32);
        #[cfg(not(windows))]
        return format!("exit_code={code} termination=observed");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return format!("exit_code=unavailable signal={signal} termination=observed");
        }
    }
    "exit_code=unknown termination=observed".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page_guest::process::host::{Job, Reply, ToPage};
    use std::sync::Arc;

    #[test]
    fn feedback_freezes_first_failure_and_pre_close_queue_without_payloads() {
        let mut process = RendererProcess::test_process(Arc::new(|| {}));
        let link = &process.link;
        assert!(process.feedback_snapshot().contains("ipc_phase=launch"));
        link.feedback.pid.set(345).expect("first pid");
        assert!(process.feedback_snapshot().contains("ipc_phase=handshake"));
        link.feedback.ready.set(()).expect("first handshake");
        let queue = &link.outgoing;
        queue.job(Job::Flush, None).expect("first job");
        queue.try_next().expect("writer takes first job");
        queue.complete(1, Reply::Done).expect("applied");
        queue.job(Job::Flush, None).expect("in flight job");
        queue.try_next().expect("writer takes second job");
        queue.job(Job::Flush, None).expect("pending job");
        queue.send(ToPage::FrameConsumed).expect("control");
        let busy = link.incoming.lock().expect("hold inbox");
        assert!(process.feedback_snapshot().contains("inbox=unavailable"));
        drop(busy);
        let error = io::Error::new(
            io::ErrorKind::InvalidData,
            "secret.example/?token=sensitive",
        );
        link.fail(Source::Receive, error);
        link.fail(Source::Write, io::ErrorKind::BrokenPipe.into());
        assert!(process.poll().is_none());
        let report = process.feedback_snapshot();
        for key in [
            "ipc_state=stopped",
            "ipc_source=Receive",
            "ipc_error=InvalidData",
            "termination=no_child",
            "ipc_phase=ready",
            "renderer_pid=345",
            "jobs_enqueued=3",
            "jobs_applied=1",
            "jobs_pending=1",
            "jobs_in_flight=1",
            "controls_pending=1",
        ] {
            assert!(
                report.split_whitespace().any(|value| value == key),
                "{key}: {report}"
            );
        }
        assert!(!report.contains("secret") && !report.contains("sensitive"));
        assert!(!report.contains("BrokenPipe"));
    }

    #[test]
    fn feedback_does_not_attribute_host_termination_to_child() {
        assert_eq!(
            before_termination(Some(Ok(None))),
            "exit_code=unknown termination=host_requested",
        );
        assert_eq!(
            before_termination(Some(Err(io::Error::other("private")))),
            "exit_code=unknown termination=status_unavailable",
        );
    }

    #[cfg(windows)]
    #[test]
    fn feedback_keeps_windows_status_bits() {
        use std::os::windows::process::ExitStatusExt;
        assert_eq!(
            before_termination(Some(Ok(Some(ExitStatus::from_raw(0xC000_0005))))),
            "exit_code=0xC0000005 termination=observed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn feedback_distinguishes_signal_and_exit_code() {
        use std::os::unix::process::ExitStatusExt;
        let observed = |raw| before_termination(Some(Ok(Some(ExitStatus::from_raw(raw)))));
        assert!(observed(9).contains("signal=9 "));
        assert!(observed(9 << 8).contains("exit_code=9 "));
    }
}

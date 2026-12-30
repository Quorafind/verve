//! 控制台提交后立即归还窗口线程。两种窗口共用同一截止时间和单次回包。
use std::time::{Duration, Instant};

use super::TabSession;

const WAIT_LIMIT: Duration = Duration::from_secs(5);
const TIMED_OUT: &str = "eval timed out waiting for page response";
const DISCONNECTED: &str = "eval renderer disconnected";

/// 已发给原文档的单次求值。等待方不持有标签或渲染器。
pub struct ConsoleEval {
    receiver: async_channel::Receiver<Result<String, String>>,
    deadline: Instant,
}

impl TabSession {
    /// 仅限制控制台的排队及回包等待。外层请求可缩短时限，不可延长。
    pub fn eval_console(&self, script: String, limit: Option<Instant>) -> ConsoleEval {
        let until = Instant::now() + WAIT_LIMIT;
        let deadline = limit.map_or(until, |limit| until.min(limit));
        let (sender, receiver) = async_channel::bounded(1);
        let wake = self.wake.clone();
        self.request_eval(script, deadline, move |reply| {
            // 结果按实际送达时间判定，避免窗口忙时把迟到的响应当成成功。
            let value = if Instant::now() < deadline {
                reply
            } else {
                Err(TIMED_OUT.into())
            };
            if sender.try_send(value).is_ok() {
                wake();
            }
        });
        ConsoleEval { receiver, deadline }
    }
}

impl ConsoleEval {
    /// 最晚等待到此时。页面一直忙时也要唤醒控制台。
    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    /// 由窗口事件循环读取。返回结果后不再轮询该命令。
    pub fn try_result(&self) -> Option<Result<String, String>> {
        match self.receiver.try_recv() {
            Ok(value) => Some(value),
            Err(async_channel::TryRecvError::Closed) => Some(Err(DISCONNECTED.into())),
            Err(async_channel::TryRecvError::Empty) if Instant::now() >= self.deadline => {
                Some(Err(TIMED_OUT.into()))
            }
            Err(async_channel::TryRecvError::Empty) => None,
        }
    }

    /// 使用窗口调度器的计时器，无需让工作线程阻塞或周期性轮询。
    #[cfg(feature = "gpui")]
    pub(crate) async fn wait(self, timer: impl Future) -> Result<String, String> {
        use std::{future::poll_fn, pin::pin, task::Poll};

        let mut reply = pin!(self.receiver.recv());
        let mut timer = pin!(timer);
        poll_fn(|cx| {
            if let Poll::Ready(result) = reply.as_mut().poll(cx) {
                return Poll::Ready(result.unwrap_or_else(|_| Err(DISCONNECTED.into())));
            }
            timer.as_mut().poll(cx).map(|_| Err(TIMED_OUT.into()))
        })
        .await
    }
}

#[cfg(test)]
mod tests;

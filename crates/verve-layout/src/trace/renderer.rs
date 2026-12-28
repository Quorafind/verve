//! 渲染进程只提供布局测量值。时间原点、线程分配和文件都由宿主管理。

use super::{Instant, NEXT_THREAD, ON, SINK, Sink, enabled, micros};
use std::cell::Cell;
use std::io;
use std::sync::OnceLock;
use std::sync::atomic::Ordering;

pub(super) static FORWARD: OnceLock<fn(RendererEvent<'_>)> = OnceLock::new();

/// 当前进程内的线程序号不等于操作系统线程号。瞬时事件没有持续时间。
#[derive(Clone, Copy)]
pub struct RendererEvent<'a> {
    pub cat: &'a str,
    pub name: &'a str,
    pub thread: u32,
    pub duration_us: Option<u64>,
    pub args: &'a [(&'a str, u64)],
}

/// 只在子进程启动时注册。转发不持有输出文件的锁。
pub fn forward_renderer(send: fn(RendererEvent<'_>)) {
    if FORWARD.set(send).is_ok() {
        ON.store(true, Ordering::Release);
    }
}

thread_local! {
    // 每条连接由独立的收包线程消费，区分渲染主线程和文档线程。
    static THREADS: [Cell<u32>; 16] = const { [const { Cell::new(0) }; 16] };
}

fn thread_id(number: u32) -> io::Result<u32> {
    THREADS.with(|threads| {
        let slot = number
            .checked_sub(1)
            .and_then(|n| threads.get(n as usize))
            .ok_or_else(|| io::Error::other("invalid renderer trace thread"))?;
        if slot.get() == 0 {
            slot.set(NEXT_THREAD.fetch_add(1, Ordering::Relaxed));
        }
        Ok(slot.get())
    })
}

/// 用连接对应的真实进程号记录事件。文件关闭后仍在途的诊断消息直接丢弃。
pub fn record_renderer(pid: u32, event: RendererEvent<'_>, delay_us: u64) -> io::Result<()> {
    let received = Instant::now();
    let Some(sink) = SINK.get() else {
        return Ok(());
    };
    let Ok(mut sink) = sink.lock() else {
        return Ok(());
    };
    if !enabled() {
        return Ok(());
    }
    let elapsed = micros(received.saturating_duration_since(sink.began));
    let duration = event.duration_us.unwrap_or_default();
    if duration > elapsed {
        return Err(io::Error::other("renderer span exceeds trace lifetime"));
    }
    // 墙钟调整不能改变区间长度或让结束时刻晚于收包时刻。
    let end = elapsed.saturating_sub(delay_us).max(duration);
    append(&mut sink, pid, event, end)
}

fn append(sink: &mut Sink, pid: u32, event: RendererEvent<'_>, end: u64) -> io::Result<()> {
    // event_line 只接收程序标识符，绝不接受可插入 JSON 的自由文本。
    let identifier = |s: &str| {
        (1..=64).contains(&s.len())
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    };
    if !identifier(event.cat)
        || !identifier(event.name)
        || event.args.iter().any(|(key, _)| !identifier(key))
    {
        return Err(io::Error::other("invalid renderer trace identifier"));
    }
    let thread = thread_id(event.thread)?;
    sink.append(
        (event.cat, event.name),
        end.saturating_sub(event.duration_us.unwrap_or_default()),
        event.duration_us,
        (pid, thread),
        event.args,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl Write for Buffer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .expect("trace buffer")
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn remote_spans_share_the_host_array_and_keep_source_and_duration() {
        let out = Buffer::default();
        let mut sink = Sink {
            out: Box::new(out.clone()),
            began: web_time::Instant::now(),
            written: 0,
        };
        sink.append(("browser", "navigation"), 0, None, (23, 1), &[]);
        let event = RendererEvent {
            cat: "layout",
            name: "renderer.update",
            thread: 1,
            duration_us: Some(120),
            args: &[("restyled", 3), ("relayout_nodes", 0), ("full", 0)],
        };
        for bad in [
            RendererEvent {
                name: "bad\"",
                ..event
            },
            RendererEvent { thread: 0, ..event },
            RendererEvent {
                thread: u32::MAX,
                ..event
            },
            RendererEvent {
                args: &[("\n", 3)],
                ..event
            },
        ] {
            assert!(append(&mut sink, 42, bad, 300).is_err());
        }
        append(&mut sink, 42, event, 300).expect("span");
        append(
            &mut sink,
            42,
            RendererEvent {
                duration_us: None,
                ..event
            },
            400,
        )
        .expect("instant");
        append(&mut sink, 42, RendererEvent { thread: 2, ..event }, 510).expect("other thread");
        sink.out.write_all(b"]").expect("close");
        let events: Vec<serde_json::Value> =
            serde_json::from_slice(&out.0.lock().expect("trace buffer")).expect("trace events");
        assert_eq!(events.len(), 4);
        assert_eq!(events[0]["pid"], 23);
        assert_eq!(events[1]["pid"], 42);
        assert_eq!(events[1]["ts"], 180);
        assert_eq!(events[1]["dur"], 120);
        assert_eq!(events[1]["ph"], "X");
        assert_eq!(events[1]["args"]["restyled"], 3);
        assert_eq!(events[2]["ph"], "i");
        assert_eq!(events[2]["ts"], 400);
        assert_eq!(events[1]["tid"], events[2]["tid"]);
        assert_ne!(events[1]["tid"], events[3]["tid"]);
    }
}

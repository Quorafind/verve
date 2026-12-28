//! `--trace=<file>`: what the renderer and the shell spend their time on, as Chrome Trace Event
//! JSON that `chrome://tracing` and Perfetto open.
//!
//! The file is one JSON array of events, which both viewers read even when the closing bracket is
//! missing, so a process that ends without [`finish`] leaves a usable trace. A span is a
//! "complete" event (`ph: "X"`) written when it ends; an instant is `ph: "i"`. Tracing that is
//! off costs one relaxed atomic read.
//!
//! The writer lives here, not in the shell, because the renderer's thread (layout, display list)
//! and the shell's (paint, frames) both write to it and this is the lowest crate they share.

use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use web_time::Instant;

static ON: AtomicBool = AtomicBool::new(false);
static SINK: OnceLock<Mutex<Sink>> = OnceLock::new();
static NEXT_THREAD: AtomicU32 = AtomicU32::new(1);

#[cfg(feature = "renderer-process")]
mod renderer;
#[cfg(feature = "renderer-process")]
pub use renderer::{RendererEvent, forward_renderer, record_renderer};

thread_local! {
    static THREAD: u32 = NEXT_THREAD.fetch_add(1, Ordering::Relaxed);
}

/// Where events go and the instant the trace began.
struct Sink {
    out: Box<dyn Write + Send>,
    began: Instant,
    written: u64,
}

/// Starts tracing into the file at `path`, replacing it. A second call does nothing.
pub fn start(path: &Path) -> io::Result<()> {
    let file = std::fs::File::create(path)?;
    start_into(Box::new(BufWriter::new(file)));
    Ok(())
}

/// 创建新的诊断文件。路径已存在时返回错误，保留之前的测量数据。
pub fn start_new(path: &Path) -> io::Result<()> {
    let file = std::fs::File::create_new(path)?;
    start_into(Box::new(BufWriter::new(file)));
    Ok(())
}

fn start_into(out: Box<dyn Write + Send>) {
    let sink = Mutex::new(Sink {
        out,
        began: Instant::now(),
        written: 0,
    });
    if SINK.set(sink).is_ok() {
        ON.store(true, Ordering::Release);
    }
}

/// Whether events are being written.
pub fn enabled() -> bool {
    ON.load(Ordering::Relaxed)
}

/// Writes what is buffered and the closing bracket. Events after it are dropped.
pub fn finish() {
    if !ON.swap(false, Ordering::AcqRel) {
        return;
    }
    if let Some(sink) = SINK.get()
        && let Ok(mut sink) = sink.lock()
    {
        // A trace that cannot be closed is still read by the viewers; nobody is left to tell.
        // 首个事件才会写入左方括号。打开文件后若提前退出，也保留合法的空数组。
        let end = if sink.written == 0 { b"[]\n" } else { b"\n]\n" };
        let _ = sink.out.write_all(end);
        let _ = sink.out.flush();
    }
}

/// A span that ends when it is dropped: `name` in the category `cat`, with numbers `args` the
/// viewer shows beside it (`dirty nodes`, `items`).
pub struct Span {
    name: &'static str,
    cat: &'static str,
    began: Option<Instant>,
    args: Vec<(&'static str, u64)>,
}

/// Begins a span; it is written when the returned value drops.
pub fn span(cat: &'static str, name: &'static str) -> Span {
    Span {
        name,
        cat,
        began: enabled().then(Instant::now),
        args: Vec::new(),
    }
}

impl Span {
    /// Adds a number the viewer shows with the span.
    pub fn arg(&mut self, key: &'static str, value: u64) {
        if self.began.is_some() {
            self.args.push((key, value));
        }
    }
}

impl Drop for Span {
    fn drop(&mut self) {
        if let Some(began) = self.began {
            write_event(self.cat, self.name, Some(began), &self.args);
        }
    }
}

/// A moment: `name` in the category `cat`, happening now.
pub fn instant(cat: &'static str, name: &'static str, args: &[(&'static str, u64)]) {
    if enabled() {
        write_event(cat, name, None, args);
    }
}

fn write_event(
    cat: &'static str,
    name: &'static str,
    began: Option<Instant>,
    args: &[(&'static str, u64)],
) {
    #[cfg(feature = "renderer-process")]
    if let Some(forward) = renderer::FORWARD.get() {
        forward(RendererEvent {
            cat,
            name,
            thread: THREAD.with(|id| *id),
            duration_us: began.map(|start| micros(start.elapsed())),
            args,
        });
        return;
    }
    let Some(sink) = SINK.get() else { return };
    let thread = THREAD.with(|id| *id);
    let Ok(mut sink) = sink.lock() else { return };
    // 页面线程仍可能刚好在结束一个较长的区间。关闭后不能在 JSON 末尾追加。
    if !enabled() {
        return;
    }
    let now = Instant::now();
    let start = began.unwrap_or(now);
    let timestamp = micros(start.saturating_duration_since(sink.began));
    #[cfg(target_arch = "wasm32")]
    let pid = 1;
    #[cfg(not(target_arch = "wasm32"))]
    let pid = std::process::id();
    sink.append(
        (cat, name),
        timestamp,
        began.map(|began| micros(now.saturating_duration_since(began))),
        (pid, thread),
        args,
    );
}

impl Sink {
    fn append(
        &mut self,
        (cat, name): (&str, &str),
        ts: u64,
        duration: Option<u64>,
        source: (u32, u32),
        args: &[(&str, u64)],
    ) {
        let phase = if duration.is_some() { 'X' } else { 'i' };
        let line = event_line(
            (cat, name, phase),
            ts,
            duration,
            source,
            args,
            self.written == 0,
        );
        self.written += 1;
        // A write that fails (a full disk) ends the trace; the app goes on.
        if self.out.write_all(line.as_bytes()).is_err() || self.out.flush().is_err() {
            ON.store(false, Ordering::Release);
        }
    }
}

fn micros(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

/// One event as the text that goes in the array, with the comma that separates it from the one
/// before. Names and categories are fixed identifiers of this program, so they need no escaping.
fn event_line(
    (cat, name, phase): (&str, &str, char),
    ts: u64,
    dur: Option<u64>,
    (pid, tid): (u32, u32),
    args: &[(&str, u64)],
    first: bool,
) -> String {
    let mut line = String::from(if first { "[\n" } else { ",\n" });
    line.push_str(&format!(
        "{{\"name\":\"{name}\",\"cat\":\"{cat}\",\"ph\":\"{phase}\",\"ts\":{ts},\"pid\":{pid},\"tid\":{tid}"
    ));
    if let Some(dur) = dur {
        line.push_str(&format!(",\"dur\":{dur}"));
    } else {
        line.push_str(",\"s\":\"t\"");
    }
    if !args.is_empty() {
        let body: Vec<String> = args
            .iter()
            .map(|(key, value)| format!("\"{key}\":{value}"))
            .collect();
        line.push_str(&format!(",\"args\":{{{}}}", body.join(",")));
    }
    line.push('}');
    line
}

#[cfg(test)]
mod tests {
    use super::event_line;

    #[test]
    fn a_span_is_a_complete_event_with_its_numbers() {
        let line = event_line(
            ("layout", "layout", 'X'),
            12,
            Some(34),
            (5, 6),
            &[("dirty", 7)],
            true,
        );
        assert_eq!(
            line,
            "[\n{\"name\":\"layout\",\"cat\":\"layout\",\"ph\":\"X\",\"ts\":12,\"pid\":5,\"tid\":6,\"dur\":34,\"args\":{\"dirty\":7}}"
        );
    }

    #[test]
    fn an_instant_is_thread_scoped_and_later_events_follow_a_comma() {
        let line = event_line(("shell", "frame", 'i'), 1, None, (1, 2), &[], false);
        assert_eq!(
            line,
            ",\n{\"name\":\"frame\",\"cat\":\"shell\",\"ph\":\"i\",\"ts\":1,\"pid\":1,\"tid\":2,\"s\":\"t\"}"
        );
    }
}

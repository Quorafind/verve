//! Lightweight opt-in image pipeline tracer enabled via `VERVE_IMAGE_TRACE=<path|1>`.
//!
//! When unset (the default), [`enabled`] reduces to a single relaxed atomic load so production
//! frames pay zero overhead. When enabled, all crates (`verve-dom`, `verve-page`, `verve-webview`,
//! `verve-browser`) append timestamped lines to one shared log file for end-to-end bottleneck
//! attribution across network fetch, layout/snapshot sync, decoding, and GPUI painting.

use std::fmt::Arguments;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

// 0 = uninitialized, 1 = disabled, 2 = enabled
static STATE: AtomicU8 = AtomicU8::new(0);
static START: OnceLock<Instant> = OnceLock::new();
static SINK: OnceLock<Option<Mutex<BufWriter<File>>>> = OnceLock::new();

/// Whether `VERVE_IMAGE_TRACE` is active in this process.
#[inline]
pub fn enabled() -> bool {
    match STATE.load(Ordering::Relaxed) {
        2 => true,
        1 => false,
        _ => init(),
    }
}

#[cold]
fn init() -> bool {
    let sink = SINK.get_or_init(|| {
        let raw = std::env::var_os("VERVE_IMAGE_TRACE")?;
        let text = raw.to_string_lossy();
        let trimmed = text.trim();
        if trimmed.is_empty() || trimmed == "0" || trimmed.eq_ignore_ascii_case("false") {
            return None;
        }
        let path = if trimmed == "1" || trimmed.eq_ignore_ascii_case("true") {
            "verve-image-trace.log"
        } else {
            trimmed
        };
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)
            .ok()?;
        let _ = START.set(Instant::now());
        Some(Mutex::new(BufWriter::new(file)))
    });
    let on = sink.is_some();
    STATE.store(if on { 2 } else { 1 }, Ordering::Release);
    on
}

/// Appends one timestamped diagnostic line when `VERVE_IMAGE_TRACE` is active.
#[inline]
pub fn log(tag: &str, args: Arguments<'_>) {
    if !enabled() {
        return;
    }
    write_line(tag, args);
}

#[cold]
fn write_line(tag: &str, args: Arguments<'_>) {
    let Some(Some(sink)) = SINK.get() else {
        return;
    };
    let ms = START
        .get()
        .map_or(0.0, |start| start.elapsed().as_secs_f64() * 1000.0);
    if let Ok(mut guard) = sink.lock() {
        let _ = writeln!(guard, "[+{ms:8.1}ms] [{tag}] {args}");
        let _ = guard.flush();
    }
}

/// Shortens a URL for readable trace output, keeping host and tail filename/query.
pub fn short_url(url: &str) -> String {
    if url.len() <= 96 {
        return url.to_owned();
    }
    let tail_start = url.char_indices().rev().nth(72).map_or(0, |(idx, _)| idx);
    let head_end = url.char_indices().nth(20).map_or(url.len(), |(idx, _)| idx);
    format!("{}...{}", &url[..head_end], &url[tail_start..])
}

thread_local! {
    static IMG_NET_TIMING: std::cell::RefCell<std::collections::HashMap<String, Instant>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

pub(crate) fn net_img_start(url: &str) {
    if !enabled() {
        return;
    }
    IMG_NET_TIMING.with(|map| {
        map.borrow_mut().insert(url.to_owned(), Instant::now());
    });
}

pub(crate) fn net_img_done(url: &str, status: u16, bytes: usize, mime: Option<&str>) {
    if !enabled() {
        return;
    }
    let (net_ms, inflight) = IMG_NET_TIMING.with(|map| {
        let mut map = map.borrow_mut();
        let ms = map
            .remove(url)
            .map_or(0.0, |t| t.elapsed().as_secs_f64() * 1000.0);
        (ms, map.len())
    });
    log(
        "NET_IMG",
        format_args!(
            "status={status} net_ms={net_ms:.1} kb={:.1} mime={} inflight={} url={}",
            bytes as f64 / 1024.0,
            mime.unwrap_or("-"),
            inflight,
            short_url(url),
        ),
    );
}

//! 只在诊断运行中记录同步 WebGL 调用。使用与宿主一致的墙钟对齐切换边界，
//! 使用单调时钟测耗时。字节数指输入视图大小，不代表驱动的实际传输量。

use std::io::Write;
use std::sync::LazyLock;
use web_time::{Instant, SystemTime, UNIX_EPOCH};

use super::CanvasId;

pub(super) fn enabled() -> bool {
    static TRACE: LazyLock<bool> =
        LazyLock::new(|| std::env::var_os("VERVE_TRACE_WEBGL").is_some_and(|v| v == "1"));
    *TRACE
}

pub(in crate::canvas) fn start() -> Option<Instant> {
    enabled().then(Instant::now)
}

#[cold]
pub(in crate::canvas) fn record(
    start: Instant,
    canvas: CanvasId,
    op: &str,
    source: &str,
    bytes: usize,
) {
    let elapsed = start.elapsed().as_micros();
    let end = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros();
    let line = format!(
        "verve_webgl pid={} time_us={end} canvas={canvas} op={op} source={source} bytes={bytes} elapsed_us={elapsed}\n",
        std::process::id(),
    );
    let _ = std::io::stderr().write_all(line.as_bytes());
}

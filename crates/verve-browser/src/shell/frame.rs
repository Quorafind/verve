//! 页面线程只接受一条尚未确认的动画帧。窗口可用系统回调，
//! 无窗口或定时轮询的宿主也能使用同样的回执和超时规则。

use std::io::{self, Write};
use std::sync::{Mutex, OnceLock, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};
use verve_dom::Rect;
use verve_layout::DisplayList;
use verve_page::{PageInput, PageView};

use crate::page_guest::TabSession;

/// Rune 纹理与独立渲染进程图块采用同一设备像素预算。新旧帧可能同时驻留，
/// 每帧 RGBA 最多 64 MiB，单边不超过桌面纹理上限。
pub const MAX_PIXELS: u64 = 16 * 1024 * 1024;
pub const MAX_SIDE: u32 = 8192;

/// HTTP 页面加载后，截图前留给异步排版和首段动画的默认时间。
pub const DEFAULT_SETTLE: Duration = Duration::from_millis(350);

const STALL: Duration = Duration::from_millis(250);
const INTERVAL: Duration = Duration::from_millis(16);

enum TimingMessage {
    Line(String),
    Flush(mpsc::SyncSender<()>),
}

struct TimingWriter {
    // 后台线程只持有 rx；此锁仅序列化生产者的内存入队，不随底层写端阻塞。
    tx: Mutex<mpsc::Sender<TimingMessage>>,
}

impl TimingWriter {
    fn spawn<W: Write + Send + 'static>(mut writer: W) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel::<TimingMessage>();
        thread::Builder::new()
            .name("verve-timing-io".into())
            .spawn(move || {
                while let Ok(message) = rx.recv() {
                    match message {
                        TimingMessage::Line(line) => {
                            let _ = writer.write_all(line.as_bytes());
                        }
                        TimingMessage::Flush(done) => {
                            let _ = writer.flush();
                            let _ = done.send(());
                        }
                    }
                }
                let _ = writer.flush();
            })?;
        Ok(Self { tx: Mutex::new(tx) })
    }

    fn write_line(&self, line: String) -> Result<(), String> {
        self.tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .send(TimingMessage::Line(line))
            .map_err(|err| match err.0 {
                TimingMessage::Line(line) => line,
                TimingMessage::Flush(_) => String::new(),
            })
    }

    fn flush(&self) {
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let sent = self
            .tx
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .send(TimingMessage::Flush(done_tx))
            .is_ok();
        if sent {
            let _ = done_rx.recv();
        }
    }
}

struct StderrLineWriter;

impl Write for StderrLineWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // 宿主和子进程可能共用 stderr。持锁一次性写出完整一行，避免跨进程交错。
        io::stderr().lock().write_all(buf)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        io::stderr().lock().flush()
    }
}

static TIMING_WRITER: OnceLock<Option<TimingWriter>> = OnceLock::new();

fn timing_writer() -> Option<&'static TimingWriter> {
    TIMING_WRITER
        .get_or_init(|| TimingWriter::spawn(StderrLineWriter).ok())
        .as_ref()
}

/// 宿主和子进程可能共用 stderr。先拼好整行再交给后台线程顺序落盘，避免磁盘写回或
/// 文件过滤抖动在热路径中阻塞页面线程并污染计时账户。诊断输出失败不影响页面运行。
pub fn write_timing(args: std::fmt::Arguments<'_>) {
    let line = format!("{args}\n");
    if let Some(writer) = timing_writer() {
        if let Err(line) = writer.write_line(line) {
            let _ = io::stderr().lock().write_all(line.as_bytes());
        }
    } else {
        let _ = io::stderr().lock().write_all(line.as_bytes());
    }
}

/// 等待此前排队的计时日志全部写入并刷新到 stderr；未启用异步写入时无额外开销。
pub fn flush_timing() {
    if let Some(Some(writer)) = TIMING_WRITER.get() {
        writer.flush();
    }
}

/// 写出整行并等待此前排队日志与本行一起落盘，供跨进程/外部采样器读取分界标记。
pub fn write_timing_sync(args: std::fmt::Arguments<'_>) {
    write_timing(args);
    flush_timing();
}

/// 在页面线程已有的统计区间结束时采样，避免从主线程轮询 DOM、强制布局或等待脚本。
/// 数值为累计耗时，尚未结束的外层调用会在后续样本中计入。
pub fn sample_startup() {
    use verve::timing::Account as A;
    let stats = verve::timing::snapshot();
    let ms = |accounts: &[A]| {
        accounts
            .iter()
            .map(|&kind| stats.us[kind as usize])
            .sum::<u64>()
            / 1000
    };
    write_timing(format_args!(
        "[startup] wall_ms={} idle_ms={} compile_ms={} callbacks_ms={} style_ms={} layout_ms={} host_ms={}",
        stats.wall_us / 1000,
        ms(&[A::Idle]),
        ms(&[A::Compile]),
        ms(&[A::Script, A::Timers, A::Micro, A::Events, A::Frames]),
        ms(&[A::StyleForced, A::StyleFrame]),
        ms(&[A::LayoutForced, A::LayoutFrame]),
        ms(&[A::Turn]),
    ));
    if stats.wall_us < 30_000_000 {
        verve::timing::tick_at(Instant::now() + Duration::from_millis(500));
    }
}

/// --check 对两种渲染模式采用同一份原始绘制清单统计。图块已没有字形信息。
/// 大号可见文字区分导航和正文淡入，不能替代最终合成器上的 FCP 或 LCP。
pub fn paint_stats(list: &DisplayList, port: Rect) -> (usize, bool, f32) {
    use verve_layout::{Affine2D, PaintItem};
    use verve_webview::plan::text_target;
    let items = list.placed_within(&|_| None, port);
    let mut text = false;
    let mut heading = 0f32;
    for (i, placed) in items.iter().enumerate() {
        let PaintItem::Glyphs { color, size, .. } = placed.item else {
            continue;
        };
        let alpha = color[3] * placed.opacity;
        if alpha <= 0. || (text && (*size < 32. || alpha <= heading)) {
            continue;
        }
        let Some(mut rect) = text_target(&items, i) else {
            continue;
        };
        if let Some(m) = placed.transform {
            rect = Affine2D { m }.map_rect(rect);
        }
        if port.intersection(&rect).is_some() {
            text = true;
            if *size >= 32. {
                heading = heading.max(alpha);
                if heading >= 1. {
                    break;
                }
            }
        }
    }
    (list.items.len(), text, heading)
}

/// 两端截取相同的原始绘制清单，保持字体、视频与 PNG 编码路径一致。
#[derive(Default)]
pub struct Capture {
    pub list: Option<std::sync::Arc<DisplayList>>,
    pub images: std::sync::Arc<verve_layout::ImageTable>,
    pub videos: std::sync::Arc<verve_page::VideoFrameTable>,
}

impl Capture {
    pub fn png(
        &self,
        glyphs: Option<&dyn verve_webview::screenshot::GlyphRaster>,
        size: (u32, u32),
    ) -> Result<Vec<u8>, String> {
        use verve_webview::screenshot;
        let list = self.list.as_ref().ok_or("no page to draw")?;
        let white = Some([1.; 4]);
        let Some(glyphs) = glyphs else {
            return screenshot::png_with_videos(list, &self.images, &self.videos, size, white);
        };
        let picture = screenshot::render_with_text(
            list,
            &self.images,
            &self.videos,
            size,
            white,
            &|_| None,
            glyphs,
        )
        .ok_or("could not allocate screenshot")?;
        screenshot::encode_png(picture)
    }
}

#[derive(Default)]
pub struct FrameScheduler {
    wants_frame: bool,
    queued: bool,
    in_flight: Option<(u64, Instant)>,
    next_tick: Option<NextTick>,
    pending_interaction: Option<u64>,
}

enum NextTick {
    At(Instant),
    AfterFrame(u64),
}

impl FrameScheduler {
    // 页面脚本可在光栅化之前修改标题，截图需等对应的像素也提交到宿主。
    // 只跟踪明确要求回执的交互，不为指针移动或动画增加阻塞。
    pub fn wait_for_input(&mut self, serial: u64) {
        if serial != 0 {
            self.pending_interaction = Some(serial);
        }
    }

    pub fn input_pending(&self) -> bool {
        self.pending_interaction.is_some()
    }

    pub fn observe(&mut self, view: &PageView) {
        self.acknowledge(view.wants_frame, view.applied);
    }

    /// 无窗口检查只需帧请求和作业序号，无须传回图像或整份快照。
    pub fn acknowledge(&mut self, wants_frame: bool, applied: u64) {
        self.wants_frame = wants_frame;
        if self.pending_interaction.is_some_and(|job| applied >= job) {
            self.pending_interaction = None;
        }
        if self.in_flight.is_some_and(|(job, _)| applied >= job) {
            self.in_flight = None;
        }
    }

    /// 页面线程随文档重建，作业编号从头计数。丢弃上一代的请求和回执，
    /// 由新线程发布的第一份视图决定是否调度动画。
    pub fn document_changed(&mut self) {
        *self = Self::default();
    }
    /// 返回 true 时，宿主需在下一次显示刷新时调用一次 dispatch。
    pub fn request(&mut self, now: Instant) -> bool {
        if self
            .in_flight
            .is_some_and(|(_, sent)| now.saturating_duration_since(sent) >= STALL)
        {
            self.in_flight = None;
        }
        if !self.wants_frame || self.queued || self.in_flight.is_some() {
            return false;
        }
        self.queued = true;
        true
    }

    pub fn dispatch(&mut self, tab: &TabSession) {
        self.send(Instant::now(), || {
            tab.send_input(PageInput::Frame { now: 0. })
        });
    }

    fn send(&mut self, now: Instant, submit: impl FnOnce() -> u64) {
        if std::mem::take(&mut self.queued) && self.wants_frame {
            let job = submit();
            self.in_flight = (job != 0).then_some((job, now));
        }
    }

    /// 定时宿主专用。页面回执会唤醒宿主，额外计时器只负责节流和超时恢复。
    pub fn tick(&mut self, tab: &TabSession) -> Option<Duration> {
        self.tick_at(Instant::now(), None, || {
            tab.send_input(PageInput::Frame { now: 0. })
        })
    }

    /// 由显示刷新驱动的宿主可能在同一帧内多次轮询。帧号 0 表示在帧外收到唤醒。
    /// 返回零延迟时由宿主安排下一个显示帧。
    pub fn tick_on_frame(&mut self, tab: &TabSession, frame: u64) -> Option<Duration> {
        self.tick_at(Instant::now(), Some(frame), || {
            tab.send_input(PageInput::Frame { now: 0. })
        })
    }

    fn tick_at(
        &mut self,
        now: Instant,
        frame: Option<u64>,
        submit: impl FnOnce() -> u64,
    ) -> Option<Duration> {
        if !self.wants_frame {
            return None;
        }
        if let Some((_, sent)) = self.in_flight {
            let remaining = STALL.saturating_sub(now.saturating_duration_since(sent));
            if !remaining.is_zero() {
                return Some(remaining);
            }
        }
        match (&self.next_tick, frame) {
            (_, Some(0)) => return Some(Duration::ZERO),
            (Some(NextTick::At(next)), None) if *next > now => return Some(*next - now),
            (Some(NextTick::AfterFrame(last)), Some(id)) if *last == id => {
                return Some(Duration::ZERO);
            }
            _ => {}
        }
        if self.request(now) {
            self.send(now, submit);
            self.next_tick = Some(match frame {
                Some(id) => NextTick::AfterFrame(id),
                None => NextTick::At(now + INTERVAL),
            });
        }
        Some(if self.in_flight.is_some() {
            STALL
        } else {
            INTERVAL
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_callback_per_frame_and_acknowledgement() {
        let t = Instant::now();
        let mut frames = FrameScheduler::default();
        assert!(!frames.request(t));
        frames.acknowledge(true, 0);
        assert!(frames.request(t));
        assert!(!frames.request(t));
        frames.send(t, || 5);
        frames.acknowledge(true, 4);
        assert!(!frames.request(t));
        frames.acknowledge(true, 5);
        assert!(frames.request(t));
        frames.acknowledge(false, 5);
        frames.send(t, || panic!("已取消的动画不能发送帧"));
        frames.acknowledge(true, 5);
        assert!(frames.request(t));
    }

    #[test]
    fn an_older_frame_cannot_complete_a_new_interaction() {
        let mut frames = FrameScheduler::default();
        frames.wait_for_input(5);
        frames.wait_for_input(7);
        frames.wait_for_input(0);
        frames.acknowledge(false, 5);
        assert!(frames.input_pending());
        frames.acknowledge(false, 7);
        assert!(!frames.input_pending());
        frames.wait_for_input(8);
        frames.document_changed();
        assert!(!frames.input_pending());
    }

    #[test]
    fn display_frames_accept_fast_refresh_but_never_queue_two_callbacks() {
        let t = Instant::now();
        let step = Duration::from_secs_f64(1. / 120.);
        let mut frames = FrameScheduler::default();
        frames.acknowledge(true, 0);
        assert_eq!(
            frames.tick_at(t, Some(0), || panic!()),
            Some(Duration::ZERO)
        );
        assert_eq!(frames.tick_at(t, Some(1), || 1), Some(STALL));
        frames.acknowledge(true, 1);
        assert_eq!(
            frames.tick_at(t, Some(0), || panic!()),
            Some(Duration::ZERO)
        );
        assert_eq!(
            frames.tick_at(t, Some(1), || panic!()),
            Some(Duration::ZERO)
        );
        assert_eq!(frames.tick_at(t + step, Some(2), || 2), Some(STALL));
        assert_eq!(
            frames.tick_at(t + step * 2, Some(3), || panic!()),
            Some(STALL - step)
        );
        assert_eq!(frames.tick_at(t + step + STALL, Some(4), || 3), Some(STALL));
        frames.acknowledge(false, 3);
        assert_eq!(frames.tick_at(t + step + STALL, Some(5), || panic!()), None);
    }

    #[test]
    fn timed_host_throttles_recovers_and_resets_on_navigation() {
        let t = Instant::now();
        let mut frames = FrameScheduler::default();
        assert_eq!(frames.tick_at(t, None, || 1), None);
        frames.acknowledge(true, 0);
        assert_eq!(frames.tick_at(t, None, || 1), Some(STALL));
        assert_eq!(
            frames.tick_at(t + INTERVAL, None, || panic!()),
            Some(STALL - INTERVAL)
        );
        assert_eq!(frames.tick_at(t + STALL, None, || 2), Some(STALL));
        frames.acknowledge(true, 2);
        assert_eq!(frames.tick_at(t + STALL, None, || panic!()), Some(INTERVAL));
        frames.document_changed();
        assert_eq!(frames.tick_at(t + STALL, None, || panic!()), None);
        frames.acknowledge(true, 0);
        assert_eq!(frames.tick_at(t + STALL, None, || 0), Some(INTERVAL));
        assert!(frames.in_flight.is_none());
    }

    #[test]
    fn new_document_drops_old_callback_and_unacknowledged_job() {
        let t = Instant::now();
        let mut frames = FrameScheduler::default();
        frames.acknowledge(true, 0);
        assert!(frames.request(t));
        frames.document_changed();
        frames.send(t, || panic!("旧文档的刷新回调必须作废"));
        assert!(!frames.request(t));
        frames.acknowledge(true, 0);
        assert!(frames.request(t));
        frames.send(t, || 900);
        frames.document_changed();
        frames.acknowledge(true, 1);
        assert!(frames.request(t));
    }

    #[test]
    fn timing_writer_preserves_order_and_never_blocks_hot_caller_on_stalled_sink() {
        use std::sync::{Arc, Mutex};

        struct BlockingSink {
            started: Option<mpsc::SyncSender<()>>,
            release: Option<mpsc::Receiver<()>>,
            out: Arc<Mutex<Vec<u8>>>,
            flushes: Arc<Mutex<usize>>,
        }

        impl Write for BlockingSink {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if let Some(started) = self.started.take() {
                    let _ = started.send(());
                }
                if let Some(release) = self.release.take() {
                    let _ = release.recv();
                }
                self.out.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                *self.flushes.lock().unwrap() += 1;
                Ok(())
            }
        }

        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        let out = Arc::new(Mutex::new(Vec::new()));
        let flushes = Arc::new(Mutex::new(0));
        let writer = TimingWriter::spawn(BlockingSink {
            started: Some(started_tx),
            release: Some(release_rx),
            out: Arc::clone(&out),
            flushes: Arc::clone(&flushes),
        })
        .expect("spawn timing writer");

        writer.write_line("line-0\n".into()).unwrap();
        started_rx.recv().expect("sink entered blocking write");

        // 写端完全卡住时，热路径仍可连续入队而不阻塞。
        for i in 1..=10 {
            writer.write_line(format!("line-{i}\n")).unwrap();
        }
        assert!(
            out.lock().unwrap().is_empty(),
            "sink should still be blocked before release"
        );

        let unblocker = thread::spawn(move || {
            let _ = release_tx.send(());
        });
        writer.flush();
        unblocker.join().unwrap();

        let expected: String = (0..=10).map(|i| format!("line-{i}\n")).collect();
        assert_eq!(
            String::from_utf8(out.lock().unwrap().clone()).unwrap(),
            expected
        );
        assert!(*flushes.lock().unwrap() >= 1);
    }
}

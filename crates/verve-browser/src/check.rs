//! 无窗口页面检查。按需记录同一导航的多个里程碑，避免把 load 等待时间当作绘制耗时。
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, Instant};

use verve_browser::cookies::BrowserCookies;
use verve_browser::page_guest::{TabAction, TabInit, TabSession};
use verve_browser::shell::frame::{
    Capture, DEFAULT_SETTLE, FrameScheduler, flush_timing, paint_stats, sample_startup,
    write_timing, write_timing_sync,
};
use verve_browser::timeline::SystemGlyphs;
use verve_layout::{DisplayList, HeadlessMeasurer, TextMeasurer, trace};
use verve_webview::{GpuiMeasurer, screenshot::GlyphRaster};

const SIZE: (u32, u32) = (1280, 800);

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Options {
    pub timings: bool,
    pub feedback: bool,
    pub web_fonts: bool,
    pub reduce_motion: bool,
    pub repeat: bool,
    pub settle: Option<Duration>,
    pub viewport: Option<(u32, u32)>,
}

impl Options {
    pub(super) fn passes(self) -> u64 {
        if self.repeat { 2 } else { 1 }
    }
}

pub(super) fn viewport(raw: &str) -> Option<(u32, u32)> {
    let (width, height) = raw.split_once(['x', 'X'])?;
    let w = width.parse::<u32>().ok()?;
    let h = height.parse::<u32>().ok()?;
    // 无头检查也要限制栅格化和 PNG 缓冲区的峰值，先检查边长再求面积。
    ((1..=8192).contains(&w) && (1..=8192).contains(&h) && w * h <= 16_777_216).then_some((w, h))
}

#[derive(Default)]
struct Frame {
    local: Capture,
    #[cfg(feature = "renderer-process")]
    remote: Option<verve_browser::page_guest::process::Observation>,
}

impl Frame {
    fn items(&self) -> Option<usize> {
        #[cfg(feature = "renderer-process")]
        if let Some(observation) = self.remote {
            return Some(observation.items);
        }
        self.local.list.as_ref().map(|list| list.items.len())
    }

    fn save_screenshot(
        &self,
        tab: &TabSession,
        path: &Path,
        glyphs: Option<&SystemGlyphs>,
        size: (u32, u32),
        timings: bool,
    ) -> Result<(), String> {
        let paint = Instant::now();
        self.write(tab, path, glyphs, size)?;
        if timings {
            write_timing_sync(format_args!(
                "[check] screenshot_and_png_ms={}",
                paint.elapsed().as_millis()
            ));
        }
        Ok(())
    }

    fn write(
        &self,
        _tab: &TabSession,
        path: &Path,
        glyphs: Option<&SystemGlyphs>,
        size: (u32, u32),
    ) -> Result<(), String> {
        let glyphs = glyphs.map(|g| g as &dyn GlyphRaster);
        let local = || self.local.png(glyphs, size);
        #[cfg(feature = "renderer-process")]
        let png = match self.remote {
            Some(observation) => _tab
                .renderer_capture(observation, size, Duration::from_secs(5))
                .map_err(|e| e.to_string())?,
            None => local()?,
        };
        #[cfg(not(feature = "renderer-process"))]
        let png = local()?;
        std::fs::write(path, png).map_err(|e| e.to_string())
    }

    #[cfg(feature = "renderer-process")]
    fn observe_remote(
        &mut self,
        tab: &TabSession,
        clock: &mut FrameScheduler,
        times: &mut Milestones,
        now: Duration,
        track: bool,
    ) {
        let Some(observed) = tab.renderer_observation() else {
            return;
        };
        clock.acknowledge(observed.wants_frame, observed.applied);
        if track
            && observed.items > 0
            && self
                .remote
                .is_none_or(|old| old.revision != observed.revision)
        {
            times.observe_revision(now, || (observed.text, observed.heading));
        }
        self.remote = Some(observed);
    }
}

fn enable_startup_trace() -> std::io::Result<()> {
    // 独立测量不接触日常浏览目录，两轮之间只复用当前进程的内存状态与连接。
    verve_browser::locations::initialize(None)?;
    verve::timing::enable(|_| {});
    verve::timing::set_tick(sample_startup);
    Ok(())
}

pub(super) fn run(
    url: String,
    path: Option<PathBuf>,
    timeout: Duration,
    options: Options,
) -> ExitCode {
    if options.timings
        && let Err(e) = enable_startup_trace()
    {
        eprintln!("verve-browser: {e}");
        return ExitCode::FAILURE;
    }
    let local_fonts = options.web_fonts;
    #[cfg(feature = "renderer-process")]
    let local_fonts = local_fonts && !verve_browser::page_guest::process::renders_remotely(&url);
    let platform = local_fonts.then(|| gpui_platform::current_platform(false));
    let (measurer, glyphs): (Arc<dyn TextMeasurer>, _) = match &platform {
        Some(platform) => {
            let system = platform.text_system();
            let text = Arc::new(gpui::TextSystem::new(Arc::clone(&system)));
            (
                Arc::new(GpuiMeasurer::new(text)),
                Some(SystemGlyphs::new(system)),
            )
        }
        None => (Arc::new(HeadlessMeasurer), None),
    };
    let cookies = BrowserCookies::new();
    let size = options.viewport.unwrap_or(SIZE);
    let count = options.passes();
    let mut ok = true;
    for id in 1..=count {
        let start = Instant::now();
        trace::instant("browser", "navigation", &[("pass", id)]);
        verve_browser::net::prewarm(std::slice::from_ref(&url));
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let mut tab = TabSession::new_with_preferences(
            TabInit {
                id,
                url: url.clone(),
                viewport: (size.0 as f32, size.1 as f32, 1.),
                dark: false,
                visible: true,
                measurer: Arc::clone(&measurer),
                cookies: cookies.clone(),
                remote_fonts: options.web_fonts,
                wake: Arc::new(move || {
                    let _ = tx.try_send(());
                }),
            },
            false,
            options.reduce_motion,
        );
        let (frame, times) = observe(&mut tab, rx, start, timeout, options);
        trace::instant("browser", "observation.end", &[("pass", id)]);
        let elapsed_ms = start.elapsed().as_millis();
        let items = frame.items().unwrap_or(0);
        if options.feedback {
            println!("{}", tab.feedback_report().trim_end());
        } else {
            report(&tab, &url, elapsed_ms, items);
        }
        if options.timings {
            times.print(&tab, id, options.settle.unwrap_or(DEFAULT_SETTLE));
        }
        // 单独请求反馈时，慢页面可能一直不响应。不要再等待它执行诊断任务。
        if !options.feedback || options.timings {
            tab.flush_and_trace_blocking(Duration::from_secs(2));
        }
        verve::js_profile::flush();
        if id == count
            && let Some(path) = &path
            && let Err(err) =
                frame.save_screenshot(&tab, path, glyphs.as_ref(), size, options.timings)
        {
            eprintln!("verve-browser: screenshot failed: {err}");
            return ExitCode::FAILURE;
        }
        ok &= items > 0 && !tab.is_loading();
        tab.close();
    }
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn report(tab: &TabSession, url: &str, elapsed_ms: u128, items: usize) {
    const SANDBOX_CHECK: &str = "String(typeof process === 'undefined' && typeof require === 'undefined' && typeof Buffer === 'undefined')";
    let sandbox = tab
        .eval_blocking(SANDBOX_CHECK.into(), Duration::from_secs(2))
        .unwrap_or_else(|e| format!("err:{e}"));
    println!(
        "url={} final_url={} title={:?} elapsed_ms={} paint_items={} sandbox_clean={}",
        url,
        tab.url(),
        tab.title(),
        elapsed_ms,
        items,
        sandbox
    );
}

#[derive(Default)]
struct Milestones {
    commit: Option<Duration>,
    display: Option<Duration>,
    text: Option<Duration>,
    large_text_start: Option<Duration>,
    large_text: Option<Duration>,
    large_text_opaque: Option<Duration>,
    load: Option<Duration>,
    revisions: usize,
}

fn observe(
    tab: &mut TabSession,
    rx: std::sync::mpsc::Receiver<()>,
    start: Instant,
    timeout: Duration,
    options: Options,
) -> (Frame, Milestones) {
    let mut frame = Frame::default();
    let mut times = Milestones::default();
    let mut clock = FrameScheduler::default();
    while start.elapsed() < timeout {
        let (view, actions) = tab.poll();
        #[cfg(feature = "renderer-process")]
        if actions.contains(&TabAction::RendererExited) {
            eprintln!("verve-browser: renderer exited during page check");
            return (Frame::default(), times);
        }
        let now = start.elapsed();
        if actions.iter().any(|a| matches!(a, TabAction::Visit { .. })) {
            milestone(&mut times.commit, "commit", now);
        }
        if actions
            .iter()
            .any(|a| matches!(a, TabAction::DocumentChanged(_)))
        {
            // poll 先读取旧视图，再处理文档跳转。不能把旧帧作为新地址的截图。
            frame = Frame::default();
            clock.document_changed();
        } else if let Some(v) = view {
            clock.observe(&v);
            if let Some(list) = v.display_list {
                if (options.timings || trace::enabled())
                    && !list.items.is_empty()
                    && frame
                        .local
                        .list
                        .as_ref()
                        .is_none_or(|l| l.revision != list.revision)
                {
                    times.observe_list(&list, now, options.viewport.unwrap_or(SIZE));
                }
                frame.local.list = Some(list);
            }
            frame.local.images = v.images;
            if !tab.has_live_videos() {
                frame.local.videos = v.videos;
            }
        } else {
            #[cfg(feature = "renderer-process")]
            frame.observe_remote(
                tab,
                &mut clock,
                &mut times,
                now,
                options.timings || trace::enabled(),
            );
        }
        if let Some(videos) = tab.poll_live_videos() {
            frame.local.videos = videos;
        }
        if !tab.is_loading() {
            let since = milestone(&mut times.load, "load", now);
            if frame.items().is_some()
                && now.saturating_sub(since) >= options.settle.unwrap_or(DEFAULT_SETTLE)
            {
                break;
            }
        } else {
            times.load = None;
        }
        let idle = Duration::from_millis(15);
        let _ = rx.recv_timeout(clock.tick(tab).unwrap_or(idle).min(idle));
    }
    (frame, times)
}

fn milestone(value: &mut Option<Duration>, name: &'static str, now: Duration) -> Duration {
    *value.get_or_insert_with(|| {
        trace::instant("browser", name, &[]);
        now
    })
}

impl Milestones {
    fn observe_revision(&mut self, now: Duration, measure: impl FnOnce() -> (bool, f32)) {
        // 两种模式都继续累计不同清单的数量，仅在文字里程碑齐全前读取字形统计。
        self.revisions += 1;
        if self.large_text_opaque.is_some() {
            return;
        }
        let (text, alpha) = measure();
        milestone(&mut self.display, "display_list", now);
        if text {
            milestone(&mut self.text, "text", now);
        }
        if alpha > 0. {
            milestone(&mut self.large_text_start, "large_text.start", now);
        }
        if alpha >= 0.5 {
            milestone(&mut self.large_text, "large_text.half", now);
        }
        if alpha >= 0.95 {
            milestone(&mut self.large_text_opaque, "large_text.opaque", now);
        }
    }

    fn observe_list(&mut self, list: &DisplayList, now: Duration, size: (u32, u32)) {
        self.observe_revision(now, || {
            let port = verve_dom::Rect::new(0., 0., size.0 as f32, size.1 as f32);
            let (_, text, alpha) = paint_stats(list, port);
            (text, alpha)
        });
    }

    fn print(&self, tab: &TabSession, pass: u64, settle: Duration) {
        let ms =
            |time: Option<Duration>| time.map_or_else(|| "-".into(), |t| t.as_millis().to_string());
        write_timing_sync(format_args!(
            "[check] pass={pass} commit_ms={} first_list_ms={} first_text_list_ms={} first_large_text_start_ms={} first_large_text_list_ms={} first_large_text_opaque_ms={} load_ms={} display_revisions={} settle_ms={}",
            ms(self.commit),
            ms(self.display),
            ms(self.text),
            ms(self.large_text_start),
            ms(self.large_text),
            ms(self.large_text_opaque),
            ms(self.load),
            self.revisions,
            settle.as_millis()
        ));
        // Resource Timing 来自页面。只接受固定数量的数字，不输出资源 URL 或页面自定义字符串。
        if let Ok(raw) = tab.eval_blocking(RESOURCE_TIMES.into(), Duration::from_secs(1))
            && let Ok(rows) = serde_json::from_str::<[[u64; 5]; 6]>(&raw)
        {
            for (kind, [count, unique, first, last, slowest]) in
                ["css", "script", "font", "image", "other", "head_css"]
                    .into_iter()
                    .zip(rows)
            {
                if count > 0 {
                    write_timing(format_args!(
                        "[resources] {kind} count={count} unique={unique} first_start_ms={first} last_end_ms={last} longest_ms={slowest}"
                    ));
                }
            }
            flush_timing();
        }
    }
}

const RESOURCE_TIMES: &str = r#"(() => {
    const rows = Array.from({length:6}, () => [0,new Set(),Infinity,0,0]);
    const head = new Set(Array.from(document.head?.querySelectorAll('link[rel~="stylesheet"]') || [], link => link.href));
    function record(r,e) {
        r[0]++; r[1].add(e.name);
        r[2] = Math.min(r[2], e.startTime);
        r[3] = Math.max(r[3], e.responseEnd);
        r[4] = Math.max(r[4], e.responseEnd - e.startTime);
    }
    for (const e of performance.getEntriesByType('resource')) {
        const u = e.name.split(/[?#]/)[0];
        const j = /\.css$/i.test(u) ? 0 : /\.m?js$/i.test(u) || e.initiatorType === 'script' ? 1 :
            /\.(woff2?|otf|ttf)$/i.test(u) ? 2 : /\.(avif|webp|jpe?g|png|gif|svg)$/i.test(u) || e.initiatorType === 'img' ? 3 : 4;
        record(rows[j],e);
        if (j === 0 && head.has(e.name)) record(rows[5],e);
    }
    return JSON.stringify(rows.map(r => [r[0],r[1].size,r[0] ? Math.round(r[2]) : 0, Math.round(r[3]), Math.round(r[4])]));
})()"#;

#[cfg(test)]
mod tests {
    use super::*;
    use verve_layout::{FontKey, GlyphOrientation, PaintItem, PlacedGlyph};

    fn text(size: f32, y: f32, alpha: f32) -> DisplayList {
        let glyph = PlacedGlyph {
            id: 1,
            x: 0.,
            byte: 0,
            is_emoji: false,
            font: FontKey(1),
        };
        DisplayList {
            items: vec![
                PaintItem::PushOpacity {
                    node: 1,
                    opacity: alpha,
                },
                PaintItem::Glyphs {
                    node: 2,
                    origin: [0., y],
                    font: glyph.font,
                    size,
                    color: [0., 0., 0., 1.],
                    glyphs: vec![glyph].into(),
                    orientation: GlyphOrientation::Horizontal,
                },
                PaintItem::PopOpacity,
            ]
            .into(),
            ..Default::default()
        }
    }

    #[test]
    fn opaque_heading_keeps_counting_revisions_without_sampling_again() {
        let mut times = Milestones::default();
        let ms = Duration::from_millis;
        times.observe_revision(ms(3), || (true, 0.94));
        assert_eq!(times.large_text_opaque, None);
        times.observe_revision(ms(4), || (true, 0.95));
        times.observe_revision(ms(5), || panic!("already measured"));
        times.observe_list(&text(48., 100., 1.), ms(6), SIZE);
        assert_eq!(times.revisions, 4);
        assert_eq!(times.display, Some(ms(3)));
        assert_eq!(times.large_text, Some(ms(3)));
        assert_eq!(times.large_text_opaque, Some(ms(4)));
    }

    #[test]
    fn delayed_heading_is_distinct_from_navigation_and_hidden_glyphs() {
        let mut times = Milestones::default();
        let ms = Duration::from_millis;
        times.observe_list(&text(48., 100., 0.), ms(1), SIZE);
        times.observe_list(&text(48., 600., 1.), ms(2), (320, 480));
        assert_eq!(times.display, Some(ms(1)));
        assert_eq!(times.text, None);
        times.observe_list(&text(14., 20., 1.), ms(3), SIZE);
        times.observe_list(&text(48., 100., 0.25), ms(4), SIZE);
        assert_eq!(times.large_text_start, Some(ms(4)));
        assert_eq!(times.large_text, None);
        times.observe_list(&text(48., 100., 0.5), ms(5), SIZE);
        assert_eq!(times.large_text_opaque, None);
        times.observe_list(&text(48., 100., 1.), ms(6), SIZE);
        assert_eq!(times.text, Some(ms(3)));
        assert_eq!(times.large_text_start, Some(ms(4)));
        assert_eq!(times.large_text, Some(ms(5)));
        assert_eq!(times.large_text_opaque, Some(ms(6)));
        assert_eq!(times.revisions, 6);
    }
}

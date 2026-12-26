//! `verve-wpt [--reftest] [--web-fonts] [--headless-text] [--save-failures <dir>] <list>`: runs
//! web-platform-tests pages in headless browser tabs, one tab per page, and prints one JSON line
//! per test on stdout. `scripts/wpt/run.py` makes the lists, restarts the binary after a crash and
//! sums the lines up.
//!
//! The server's origins are `web-platform.test`, the names under it (`www`, `www1`, …) and
//! `not-web-platform.test`, as `scripts/wpt/config.json` has them: this process resolves all of
//! them to `127.0.0.1` itself ([`verve::map_host`]), so the tests that frame, fetch or message
//! another origin run, with no hosts file and no proxy in the way.
//!
//! A testharness list has a line `<url>\t<timeout ms>` per test. The pages must come from a
//! `wpt serve` whose `resources/testharnessreport.js` leaves the harness's results, as a JSON
//! string, in `window.__verveWptResult` (`scripts/wpt/testharnessreport.js`); the binary loads
//! each page and reads that string back. A test that never reports is a `TIMEOUT`.
//!
//! A reftest list (`--reftest`) has a line `<url>\t<timeout ms>` followed by one field per
//! reference, `<ref url> <== or !=> <min> <max> <min> <max>`: the allowed largest difference of a
//! channel and the allowed number of differing pixels. Each page is drawn at 800 x 600 once it has
//! loaded, its fonts are in and its root has no `reftest-wait` class; the test passes as soon as
//! one reference relates to it as that reference says, as wptrunner has it (references of
//! references are not followed).
//!
//! Text is measured and drawn with the system's fonts, through the same GPUI text system the
//! browser uses; `--headless-text` measures it with [`HeadlessMeasurer`]'s fixed advances
//! instead, and draws none. Pages' `@font-face` fonts are not loaded, as in the browser, unless
//! `--web-fonts` says so. `--font <path>` (any number of times) installs a font for every page
//! as if the system had it, as `wpt run --install-fonts` does with Ahem, which most CSS tests
//! draw with.

use std::collections::HashMap;
use std::io::{BufRead as _, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use gpui::{GlyphId, Platform, PlatformTextSystem, Point, RenderGlyphParams, TextSystem, px};
use tiny_skia::Pixmap;
use verve_browser::cookies::BrowserCookies;
use verve_browser::page_guest::{TabInit, TabSession};
use verve_layout::{DisplayList, FontKey, HeadlessMeasurer, ImageTable, TextMeasurer};
use verve_page::{PageInput, VideoFrameTable};
use verve_webview::GpuiMeasurer;
use verve_webview::screenshot::{self, GlyphMask, GlyphRaster};

/// What the page is asked each time it is probed: the harness's report, or nothing yet.
const PROBE: &str = "typeof window.__verveWptResult === 'string' ? window.__verveWptResult : ''";

/// What a reftest page is asked: whether it is done, as wptrunner waits for it (loaded, fonts in,
/// no `reftest-wait` on the root).
const READY: &str = "(document.readyState === 'complete' \
    && !(document.documentElement && document.documentElement.classList.contains('reftest-wait')) \
    && !(document.fonts && document.fonts.status === 'loading')) ? '1' : ''";

// 对齐 wptrunner 的 test-wait.js：只在首次就绪时排一次双帧回调。
const FIRST_RENDER: &str = "(() => { \
    if (document.readyState !== 'complete' || document.fonts?.status === 'loading') return ''; \
    const root = document.documentElement; \
    if (!root?.classList.contains('reftest-wait')) return '1'; \
    requestAnimationFrame(() => requestAnimationFrame(() => { \
        if (root.classList.contains('reftest-wait')) \
            root.dispatchEvent(new Event('TestRendered', { bubbles: true })); \
    })); \
    return 'wait'; \
})()";

/// How long one probe may wait for the page's thread, which a busy script holds.
const PROBE_WAIT: Duration = Duration::from_millis(1500);

/// Time between probes while the page is not done.
const PROBE_EVERY: Duration = Duration::from_millis(48);

/// One tick of the loop that stands in for the shell: it takes the page's views and, while the
/// page wants animation frames, sends it one a tick, as a 60 Hz display would.
const TICK: Duration = Duration::from_millis(16);

/// How long a done reftest page is still ticked, so the view drawn is the one after its last
/// change (wptrunner waits for two animation frames).
const SETTLE: Duration = Duration::from_millis(64);

/// The size wptrunner draws a reftest at, and the viewport every test gets.
const VIEWPORT: (u32, u32) = (800, 600);

/// The most reference pictures kept for the tests after the first that names them.
const REF_CACHE: usize = 48;

struct Args {
    list: PathBuf,
    reftest: bool,
    classic_scrollbars: bool,
    headless_text: bool,
    web_fonts: bool,
    fonts: Vec<PathBuf>,
    save_failures: Option<PathBuf>,
}

fn parse_args() -> Option<Args> {
    let mut args = std::env::args().skip(1);
    let mut list = None;
    let mut reftest = false;
    let mut classic_scrollbars = false;
    let mut headless_text = false;
    let mut web_fonts = false;
    let mut fonts = Vec::new();
    let mut save_failures = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--reftest" => reftest = true,
            "--classic-scrollbars" => classic_scrollbars = true,
            "--headless-text" => headless_text = true,
            "--web-fonts" => web_fonts = true,
            "--font" => fonts.push(PathBuf::from(args.next()?)),
            "--save-failures" => save_failures = Some(PathBuf::from(args.next()?)),
            _ if list.is_none() => list = Some(PathBuf::from(arg)),
            _ => return None,
        }
    }
    Some(Args {
        list: list?,
        reftest,
        classic_scrollbars,
        headless_text,
        web_fonts,
        fonts,
        save_failures,
    })
}

/// The text system: the platform's, or none for `--headless-text`. The platform is kept alive
/// with it, on this thread.
struct Text {
    _platform: Option<Rc<dyn Platform>>,
    raster: Option<SystemGlyphs>,
    measurer: Arc<dyn TextMeasurer>,
    /// The same measurer, for installing fonts: none for headless text.
    system: Option<Arc<GpuiMeasurer>>,
    /// Whether pages load their `@font-face` fonts.
    web_fonts: bool,
}

impl Text {
    fn new(headless: bool, web_fonts: bool) -> Self {
        if headless {
            return Self {
                _platform: None,
                raster: None,
                measurer: Arc::new(HeadlessMeasurer),
                system: None,
                web_fonts,
            };
        }
        let platform = gpui_platform::current_platform(false);
        let system = platform.text_system();
        let shared = Arc::new(TextSystem::new(Arc::clone(&system)));
        let measurer = Arc::new(GpuiMeasurer::new(shared));
        Self {
            _platform: Some(platform),
            raster: Some(SystemGlyphs {
                system,
                cache: Mutex::default(),
            }),
            measurer: Arc::clone(&measurer) as Arc<dyn TextMeasurer>,
            system: Some(measurer),
            web_fonts,
        }
    }

    /// Adds the font at `path` to the text system every page shares, under the family names
    /// the font gives itself: pages find it as they find an installed font. Headless text has
    /// no fonts to add it to.
    fn install(&self, path: &std::path::Path) -> Result<(), String> {
        let bytes = std::fs::read(path).map_err(|err| err.to_string())?;
        let Some(system) = &self.system else {
            return Ok(());
        };
        system
            .install_font(&bytes)
            .then_some(())
            .ok_or_else(|| "the text system did not take it".to_owned())
    }
}

/// Glyphs made into coverage by the platform text system the measurer shapes with, so the font
/// a [`FontKey`] names is the one drawn.
struct SystemGlyphs {
    system: Arc<dyn PlatformTextSystem>,
    cache: Mutex<GlyphCache>,
}

/// Each glyph drawn so far, by font, glyph and size (its bits): `None` for one with no outline.
type GlyphCache = HashMap<(FontKey, u32, u32), Option<Arc<GlyphMask>>>;

impl GlyphRaster for SystemGlyphs {
    fn glyph(&self, font: FontKey, glyph: u32, size: f32) -> Option<Arc<GlyphMask>> {
        let key = (font, glyph, size.to_bits());
        if let Some(found) = self
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
        {
            return found.clone();
        }
        let made = self.make(font, glyph, size).map(Arc::new);
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, made.clone());
        made
    }
}

impl SystemGlyphs {
    fn make(&self, font: FontKey, glyph: u32, size: f32) -> Option<GlyphMask> {
        let params = RenderGlyphParams {
            font_id: GpuiMeasurer::font_id(font),
            glyph_id: GlyphId(glyph),
            font_size: px(size),
            subpixel_variant: Point::default(),
            scale_factor: 1.,
            is_emoji: false,
            subpixel_rendering: false,
            dilation: 0,
        };
        let bounds = self.system.glyph_raster_bounds(&params).ok()?;
        if bounds.size.width.0 <= 0 || bounds.size.height.0 <= 0 {
            return None;
        }
        let (size, coverage) = self.system.rasterize_glyph(&params, bounds).ok()?;
        let (width, height) = (size.width.0 as u32, size.height.0 as u32);
        (coverage.len() == (width * height) as usize).then_some(GlyphMask {
            left: bounds.origin.x.0,
            top: bounds.origin.y.0,
            width,
            height,
            coverage,
        })
    }
}

fn main() -> ExitCode {
    for domain in ["web-platform.test", "not-web-platform.test"] {
        verve::map_host(domain, std::net::Ipv4Addr::LOCALHOST.into());
    }
    let Some(args) = parse_args() else {
        eprintln!(
            "usage: verve-wpt [--reftest] [--classic-scrollbars] [--headless-text] [--save-failures <dir>] <list>"
        );
        return ExitCode::FAILURE;
    };
    if !verve_layout::ScrollbarStyle::set_classic_by_default(args.classic_scrollbars) {
        eprintln!("verve-wpt: scrollbar mode already selected");
        return ExitCode::FAILURE;
    }
    let file = match std::fs::File::open(&args.list) {
        Ok(file) => file,
        Err(err) => {
            eprintln!("verve-wpt: cannot open {}: {err}", args.list.display());
            return ExitCode::FAILURE;
        }
    };
    let text = Text::new(args.headless_text, args.web_fonts);
    for path in &args.fonts {
        if let Err(err) = text.install(path) {
            eprintln!("verve-wpt: font {}: {err}", path.display());
            return ExitCode::FAILURE;
        }
    }
    let _ = verve::warm_realm_snapshot();
    let mut refs = RefCache::default();
    let stdout = std::io::stdout();
    for line in std::io::BufReader::new(file).lines().map_while(Result::ok) {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let started = Instant::now();
        let record = if args.reftest {
            let Some(test) = RefTest::parse(line) else {
                continue;
            };
            let outcome = run_reftest(&test, &text, &mut refs, args.save_failures.as_deref());
            reftest_line(test.url, &outcome, started.elapsed())
        } else {
            let Some((url, timeout)) = parse_entry(line) else {
                continue;
            };
            let outcome = run_testharness(url, timeout, &text);
            testharness_line(url, &outcome, started.elapsed())
        };
        let mut out = stdout.lock();
        if writeln!(out, "{record}")
            .and_then(|()| out.flush())
            .is_err()
        {
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

/// `<url>\t<timeout ms>`; a line without a timeout gets the harness's default of 10 s.
fn parse_entry(line: &str) -> Option<(&str, Duration)> {
    let mut fields = line.split('\t');
    let url = fields.next()?.trim();
    let ms = fields
        .next()
        .and_then(|ms| ms.trim().parse::<u64>().ok())
        .unwrap_or(10_000);
    Some((url, Duration::from_millis(ms)))
}

/// A tab with the part of the browser shell a test needs: it drains the page's views, keeping
/// the newest picture, and drives its animation frames (`requestAnimationFrame`, transitions,
/// observers) while the page asks for them. Without the frames a page waiting on one never goes
/// on.
struct Page {
    tab: TabSession,
    wants_frame: bool,
    list: Option<Arc<DisplayList>>,
    images: Arc<ImageTable>,
    videos: Arc<VideoFrameTable>,
}

impl Page {
    fn open(url: &str, text: &Text) -> Self {
        let tab = TabSession::new(TabInit {
            id: 1,
            url: url.to_owned(),
            viewport: (VIEWPORT.0 as f32, VIEWPORT.1 as f32, 1.),
            dark: false,
            visible: true,
            measurer: Arc::clone(&text.measurer),
            cookies: BrowserCookies::new(),
            remote_fonts: text.web_fonts,
            wake: Arc::new(|| {}),
        });
        Self {
            tab,
            wants_frame: false,
            list: None,
            images: Arc::default(),
            videos: Arc::default(),
        }
    }

    /// Takes the newest view and, if the page wants a frame, sends it one.
    fn tick(&mut self) {
        let (view, _actions) = self.tab.poll();
        if let Some(view) = view {
            self.wants_frame = view.wants_frame;
            if let Some(list) = view.display_list {
                self.list = Some(list);
            }
            self.images = view.images;
            self.videos = view.videos;
        }
        if self.wants_frame {
            self.tab.send_input(PageInput::Frame { now: 0. });
        }
    }

    /// Ticks until `probe` answers something other than nothing, or `deadline` passes.
    fn wait_for(&mut self, probe: &str, deadline: Instant) -> Option<String> {
        let mut probed = Instant::now();
        while Instant::now() < deadline {
            self.tick();
            if probed.elapsed() >= PROBE_EVERY {
                probed = Instant::now();
                if let Ok(answer) = self.tab.eval_blocking(probe.to_owned(), PROBE_WAIT)
                    && !answer.is_empty()
                {
                    return Some(answer);
                }
            }
            std::thread::sleep(TICK);
        }
        None
    }

    fn close(mut self) {
        self.tab.stop();
        self.tab.close();
    }
}

/// How a testharness test ended, as the driver reads it.
enum Outcome {
    /// The harness reported; the JSON it left in the page.
    Reported(String),
    /// Nothing reported within the test's timeout.
    Timeout,
}

/// Loads `url` in a fresh tab and waits for the harness's report.
fn run_testharness(url: &str, timeout: Duration, text: &Text) -> Outcome {
    let mut page = Page::open(url, text);
    let outcome = page
        .wait_for(PROBE, Instant::now() + timeout)
        .map_or(Outcome::Timeout, Outcome::Reported);
    page.close();
    outcome
}

/// One JSON line: the url, how it ended, the time it took and, when reported, the harness's JSON
/// verbatim (it is already JSON, made by `JSON.stringify` in the page).
fn testharness_line(url: &str, outcome: &Outcome, elapsed: Duration) -> String {
    let ms = elapsed.as_millis();
    let url = json_string(url);
    match outcome {
        Outcome::Reported(report) => {
            format!(r#"{{"url":{url},"outcome":"REPORTED","ms":{ms},"report":{report}}}"#)
        }
        Outcome::Timeout => format!(r#"{{"url":{url},"outcome":"TIMEOUT","ms":{ms}}}"#),
    }
}

/// One reftest line of the list.
struct RefTest<'a> {
    url: &'a str,
    timeout: Duration,
    refs: Vec<Reference<'a>>,
}

struct Reference<'a> {
    url: &'a str,
    /// `==`: the pictures must be the same; `!=`: they must not.
    matches: bool,
    /// The allowed largest difference of a channel, low and high.
    channel: (u8, u8),
    /// The allowed number of differing pixels, low and high.
    pixels: (u32, u32),
}

impl<'a> RefTest<'a> {
    fn parse(line: &'a str) -> Option<Self> {
        let mut fields = line.split('\t');
        let url = fields.next()?.trim();
        let timeout = Duration::from_millis(fields.next()?.trim().parse().ok()?);
        let refs = fields.map(Reference::parse).collect::<Option<Vec<_>>>()?;
        (!refs.is_empty()).then_some(Self { url, timeout, refs })
    }
}

impl<'a> Reference<'a> {
    /// `<url> <== or !=> <channel min> <channel max> <pixels min> <pixels max>`.
    fn parse(field: &'a str) -> Option<Self> {
        let mut parts = field.split(' ');
        let url = parts.next()?;
        let matches = match parts.next()? {
            "==" => true,
            "!=" => false,
            _ => return None,
        };
        let mut numbers = parts.map(|part| part.parse::<u32>().ok());
        let mut next = || numbers.next().flatten();
        let channel = (next()?.min(255) as u8, next()?.min(255) as u8);
        let pixels = (next()?, next()?);
        Some(Self {
            url,
            matches,
            channel,
            pixels,
        })
    }

    /// Whether a difference is within what this reference allows, as wptrunner's `check_pass`
    /// has it.
    fn allows(&self, (max, count): (u8, u32)) -> bool {
        (count == 0 && self.pixels.0 == 0)
            || (max == 0 && self.channel.0 == 0)
            || ((self.channel.0..=self.channel.1).contains(&max)
                && (self.pixels.0..=self.pixels.1).contains(&count))
    }
}

/// The reference pictures drawn so far, by url; the oldest goes when it is full.
#[derive(Default)]
struct RefCache {
    pictures: HashMap<String, Arc<Pixmap>>,
    order: std::collections::VecDeque<String>,
}

impl RefCache {
    fn get_or_draw(&mut self, url: &str, timeout: Duration, text: &Text) -> Option<Arc<Pixmap>> {
        if let Some(found) = self.pictures.get(url) {
            return Some(Arc::clone(found));
        }
        let drawn = Arc::new(draw_page(url, timeout, text)?);
        if self.order.len() >= REF_CACHE
            && let Some(oldest) = self.order.pop_front()
        {
            self.pictures.remove(&oldest);
        }
        self.order.push_back(url.to_owned());
        self.pictures.insert(url.to_owned(), Arc::clone(&drawn));
        Some(drawn)
    }
}

/// How a reftest ended.
enum RefOutcome {
    Pass,
    Fail {
        max_channel: u8,
        pixels: u32,
    },
    /// The test page was never done.
    Timeout,
    /// No reference page was ever done.
    RefTimeout,
}

/// Loads `url`, waits until it is done and draws it as wptrunner would take its screenshot.
fn draw_page(url: &str, timeout: Duration, text: &Text) -> Option<Pixmap> {
    let mut page = Page::open(url, text);
    let deadline = Instant::now() + timeout;
    let done = match page.wait_for(FIRST_RENDER, deadline).as_deref() {
        Some("1") => true,
        Some("wait") => page.wait_for(READY, deadline).is_some(),
        _ => false,
    };
    let settle = Instant::now() + SETTLE;
    while done && Instant::now() < settle {
        page.tick();
        std::thread::sleep(TICK);
    }
    page.tick();
    let white = Some([1., 1., 1., 1.]);
    let picture = match (done, page.list.as_ref(), &text.raster) {
        (true, Some(list), Some(raster)) => screenshot::render_with_text(
            list,
            &page.images,
            &page.videos,
            VIEWPORT,
            white,
            &|_| None,
            raster,
        ),
        (true, Some(list), None) => screenshot::render_with_videos(
            list,
            &page.images,
            &page.videos,
            VIEWPORT,
            white,
            &|_| None,
        ),
        _ => None,
    };
    page.close();
    picture
}

/// The largest difference of a channel between two pictures of one size, and how many pixels
/// differ at all.
fn difference(a: &Pixmap, b: &Pixmap) -> (u8, u32) {
    let mut max = 0u8;
    let mut count = 0u32;
    for (x, y) in a.pixels().iter().zip(b.pixels()) {
        if x == y {
            continue;
        }
        let (x, y) = (x.demultiply(), y.demultiply());
        let most = [
            x.red().abs_diff(y.red()),
            x.green().abs_diff(y.green()),
            x.blue().abs_diff(y.blue()),
            x.alpha().abs_diff(y.alpha()),
        ]
        .into_iter()
        .max()
        .unwrap_or(0);
        if most > 0 {
            count += 1;
            max = max.max(most);
        }
    }
    (max, count)
}

fn run_reftest(
    test: &RefTest,
    text: &Text,
    refs: &mut RefCache,
    save: Option<&std::path::Path>,
) -> RefOutcome {
    let Some(picture) = draw_page(test.url, test.timeout, text) else {
        return RefOutcome::Timeout;
    };
    let mut first_failure = None;
    for reference in &test.refs {
        let Some(expected) = refs.get_or_draw(reference.url, test.timeout, text) else {
            continue;
        };
        let diff = difference(&picture, &expected);
        if reference.allows(diff) == reference.matches {
            return RefOutcome::Pass;
        }
        first_failure.get_or_insert((diff, expected));
    }
    let Some(((max_channel, pixels), expected)) = first_failure else {
        return RefOutcome::RefTimeout;
    };
    if let Some(dir) = save {
        let stem = test
            .url
            .rsplit_once("://")
            .map_or(test.url, |(_, rest)| rest)
            .split_once('/')
            .map_or(test.url, |(_, path)| path)
            .replace(['/', '?', '#', '&', '='], "_");
        save_png(&picture, &dir.join(format!("{stem}.test.png")));
        save_png(&expected, &dir.join(format!("{stem}.ref.png")));
    }
    RefOutcome::Fail {
        max_channel,
        pixels,
    }
}

fn save_png(picture: &Pixmap, path: &std::path::Path) {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let written = screenshot::encode_png(picture.clone())
        .and_then(|bytes| std::fs::write(path, bytes).map_err(|err| err.to_string()));
    if let Err(err) = written {
        eprintln!("verve-wpt: {}: {err}", path.display());
    }
}

fn reftest_line(url: &str, outcome: &RefOutcome, elapsed: Duration) -> String {
    let ms = elapsed.as_millis();
    let url = json_string(url);
    match outcome {
        RefOutcome::Pass => format!(r#"{{"url":{url},"outcome":"PASS","ms":{ms}}}"#),
        RefOutcome::Fail {
            max_channel,
            pixels,
        } => format!(
            r#"{{"url":{url},"outcome":"FAIL","ms":{ms},"max_channel":{max_channel},"pixels":{pixels}}}"#
        ),
        RefOutcome::Timeout => format!(r#"{{"url":{url},"outcome":"TIMEOUT","ms":{ms}}}"#),
        RefOutcome::RefTimeout => format!(r#"{{"url":{url},"outcome":"REF_TIMEOUT","ms":{ms}}}"#),
    }
}

/// `text` as a JSON string literal.
fn json_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

//! `verve-browser [url ...]`: standalone multi-tab web browser powered by Verve + GPUI, with
//! zero Electron dependencies.
//!
//! Also supports `verve-browser --check <url> [--screenshot <path>] [--timeout <secs>]` for
//! headless smoke verification and software-rasterised screenshots of live websites.

#![cfg_attr(windows, windows_subsystem = "windows")]

// 在 Windows，按文档建立的轻量子进程与宿主都使用系统堆。显式启用分配
// 跟踪时仍使用它所包装的 mimalloc。一个程序的分配器不能在运行中更换。
#[cfg(not(all(windows, feature = "renderer-process", not(feature = "alloc-trace"))))]
mod allocator;
#[cfg(all(windows, feature = "renderer-process", not(feature = "alloc-trace")))]
use verve_browser::system_heap as allocator;
mod check;
#[cfg(feature = "rune")]
#[path = "rune_ui/main.rs"]
mod rune_ui;

#[cfg(feature = "rune")]
const RUNE_PREVIEW: bool = false;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use gpui::{App, Application, QuitMode};
use verve_browser::app::little;
use verve_browser::shell::launch::{self, Launch, Taken};
use verve_browser::terminal::attach_parent_console;
use verve_browser::url_bar::{START_URL, normalize_input};

enum Mode {
    Version,
    Help,
    Invalid(String),
    Gui {
        urls: Vec<String>,
        little: bool,
        data_dir: Option<PathBuf>,
        explicit_data_dir: bool,
        jitless: bool,
        console: bool,
        control_file: Option<PathBuf>,
        enable_control: bool,
    },
    Check {
        url: String,
        screenshot: Option<PathBuf>,
        layout_trace: Option<PathBuf>,
        timeout: Duration,
        jitless: bool,
        console: bool,
        options: check::Options,
    },
}

const USAGE: &str =
    "usage: verve-browser [--data-dir <dir> | --in-memory] [--console] [--control] [--control-file <path>] [--jitless] [url ...]
       verve-browser [--data-dir <dir> | --in-memory] --little [url-or-search]
       verve-browser [--data-dir <dir> | --in-memory] --external <http(s)-url>
       verve-browser --check <url> [--screenshot <path>] [--layout-trace <new-path>] [--viewport <width>x<height>] [--timeout <secs>] [--timings] [--feedback] [--web-fonts] [--reduce-motion] [--settle-ms <ms>] [--repeat-once] [--console] [--jitless]
       verve-browser --version";

fn timeout_arg(args: &mut impl Iterator<Item = String>) -> Option<Duration> {
    let secs = args.next()?.parse::<u64>().ok()?;
    Some(Duration::from_secs(secs.max(1)))
}

#[derive(Default)]
struct CheckArgs {
    url: Option<String>,
    options: check::Options,
    screenshot: Option<PathBuf>,
    layout_trace: Option<PathBuf>,
    timeout: Option<Duration>,
}

impl CheckArgs {
    fn consume(
        &mut self,
        arg: &str,
        args: &mut impl Iterator<Item = String>,
    ) -> Result<bool, &'static str> {
        match arg {
            "--check" => {
                let url = args.next().ok_or("--check requires a URL")?;
                let value = url.trim();
                if value.is_empty()
                    || value.starts_with("--")
                    || matches!(value, "-h" | "-v" | "-V")
                {
                    return Err("--check requires a URL");
                }
                self.url = Some(url);
            }
            "--timings" => self.options.timings = true,
            "--feedback" => self.options.feedback = true,
            "--web-fonts" => self.options.web_fonts = true,
            "--reduce-motion" => self.options.reduce_motion = true,
            "--viewport" => {
                self.options.viewport = Some(
                    args.next()
                        .as_deref()
                        .and_then(check::viewport)
                        .ok_or("--viewport requires width x height, e.g. 585x800")?,
                );
            }
            "--repeat-once" => self.options.repeat = true,
            "--settle-ms" => {
                let ms = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or("--settle-ms requires a non-negative integer")?;
                self.options.settle = Some(Duration::from_millis(ms));
            }
            "--screenshot" => self.screenshot = args.next().map(PathBuf::from),
            "--layout-trace" => {
                self.layout_trace =
                    Some(launch::path(args).ok_or("--layout-trace requires a path")?);
            }
            "--timeout" => self.timeout = timeout_arg(args).or(self.timeout),
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn validate(&self) -> Result<(), &'static str> {
        if let Some(trace) = &self.layout_trace {
            if self.url.is_none() {
                return Err("--layout-trace requires --check");
            }
            if self.screenshot.as_ref() == Some(trace) {
                return Err(OUTPUT_CONFLICT);
            }
        }
        if self.options != check::Options::default() && self.url.is_none() {
            return Err("measurement options require --check");
        }
        Ok(())
    }
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Mode {
    let mut launch = Launch::default();
    let mut check = CheckArgs::default();
    let mut jitless = false;
    let mut console = false;
    let mut enable_control = false;
    let mut control_file: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--jitless" => jitless = true,
            "--console" => console = true,
            "--control" => enable_control = true,
            "--control-file" => {
                let Some(path) = launch::path(&mut args) else {
                    return Mode::Invalid("--control-file requires a path".into());
                };
                enable_control = true;
                control_file = Some(path);
            }
            other => {
                let taken = match check.consume(other, &mut args) {
                    Ok(true) => continue,
                    Ok(false) => launch.take(other, &mut args),
                    Err(reason) => Err(reason),
                };
                match taken {
                    Ok(Taken::Yes) => {}
                    Ok(Taken::Help) => return Mode::Help,
                    Ok(Taken::Version) => return Mode::Version,
                    Ok(Taken::No) => return Mode::Invalid(format!("unknown option {other}")),
                    Err(reason) => return Mode::Invalid(reason.into()),
                }
            }
        }
    }

    if let Err(reason) = launch.check().and_then(|()| check.validate()) {
        return Mode::Invalid(reason.into());
    }
    if launch.little && (check.url.is_some() || enable_control || console) {
        return Mode::Invalid("Little windows accept no --check and no control server".into());
    }
    if let Some(url) = check.url {
        Mode::Check {
            url: normalize_input(&url),
            screenshot: check.screenshot,
            layout_trace: check.layout_trace,
            timeout: check.timeout.unwrap_or(Duration::from_secs(15)),
            jitless,
            console,
            options: check.options,
        }
    } else {
        Mode::Gui {
            explicit_data_dir: launch.data_dir.is_some(),
            // 控制台和自动化默认不读取或改写日常浏览工作区。
            data_dir: launch.data_root(
                enable_control
                    || console
                    || std::env::var_os("VERVE_CONTROL_FILE").is_some_and(|v| !v.is_empty()),
                verve_browser::workspace::default_data_dir,
            ),
            urls: launch.urls,
            little: launch.little,
            jitless,
            console,
            control_file,
            enable_control,
        }
    }
}

fn disable_jit_for_process() {
    // SAFETY: Called in `main` before any isolate, worker, or GPUI thread is spawned.
    unsafe {
        std::env::set_var("VERVE_JIT", "0");
    }
}

fn run_gui(urls: Vec<String>, little: bool, data_dir: Option<PathBuf>) -> ExitCode {
    // Overlap network service/TLS root-cert/preconnect, GPUI GPU warm-up, and Bushtit realm
    // snapshot prewarm in parallel before the window opens. WebGL initializes lazily on first
    // WebGL context so non-WebGL pages (such as video playback) avoid DX12 adapter overhead.
    verve_browser::net::prewarm(&urls);
    verve_webview::prewarm_gpu();
    // 网页只会使用其自身进程里的 JS 快照，宿主无需提前保留一份。
    #[cfg(feature = "renderer-process")]
    let warm_local = urls.is_empty()
        || urls
            .iter()
            .any(|url| !verve_browser::page_guest::process::renders_remotely(url));
    #[cfg(not(feature = "renderer-process"))]
    let warm_local = true;
    verve_browser::web_language::use_system();
    if warm_local {
        let _ = std::thread::Builder::new()
            .name("realm-prewarm".into())
            .spawn(|| {
                let _ = verve::warm_realm_snapshot();
            });
    }
    let platform = gpui_platform::current_platform(false);
    let fonts = platform.text_system();
    let application =
        Application::with_platform(platform).with_quit_mode(QuitMode::LastWindowClosed);
    let (links, incoming) = async_channel::bounded(32);
    application.on_open_urls(move |urls| {
        for url in urls.iter().filter_map(|url| little::external_url(url)) {
            let _ = links.try_send(url);
        }
    });
    verve_webview::clipboard::use_system();
    application.run(move |cx: &mut App| {
        cx.set_global(verve_browser::timeline::SnapshotFonts(fonts));
        verve_webview::finish_gpu_prewarm();
        little::launch(urls, little, data_dir, incoming, cx);
    });
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    if std::env::var_os("VERVE_MEM_DUMP").is_some_and(|v| !v.is_empty() && v != "0") {
        #[cfg(feature = "alloc-trace")]
        verve_browser::alloc_trace::dump_summary();
        #[cfg(not(all(windows, feature = "renderer-process", not(feature = "alloc-trace"))))]
        allocator::dump_stats();
        #[cfg(all(windows, feature = "renderer-process", not(feature = "alloc-trace")))]
        eprintln!("VERVE_MEM_DUMP: Windows system heap in use, no mimalloc statistics");
    }
    ExitCode::SUCCESS
}

const OUTPUT_CONFLICT: &str = "--layout-trace and --screenshot require different paths";

fn run_check(
    url: String,
    screenshot: Option<PathBuf>,
    layout_trace: Option<&Path>,
    timeout: Duration,
    options: check::Options,
) -> ExitCode {
    let Some(path) = layout_trace else {
        return check::run(url, screenshot, timeout, options);
    };
    if let Err(error) = verve_layout::trace::start_new(path) {
        eprintln!(
            "verve-browser: cannot create --layout-trace {}: {error}",
            path.display()
        );
        return ExitCode::FAILURE;
    }
    // 文件创建后才能解析指向它的符号链接和相对路径别名。
    let code = if let Some(image) = &screenshot
        && let (Ok(image), Ok(trace)) = (image.canonicalize(), path.canonicalize())
        && image == trace
    {
        eprintln!("verve-browser: {OUTPUT_CONFLICT}");
        ExitCode::FAILURE
    } else {
        check::run(url, screenshot, timeout, options)
    };
    verve_layout::trace::finish();
    code
}

// 普通窗口、扩展、外链和截窗走 Rune。原有 GPUI 调试控制与无头检查保持原协议。
#[cfg(feature = "rune")]
fn rune_window(args: &[String]) -> bool {
    !args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "--check"
                | "--control"
                | "--control-file"
                | "--console"
                | "--version"
                | "-v"
                | "-V"
                | "--help"
                | "-h"
        )
    })
}

fn main() -> ExitCode {
    allocator::init();
    #[cfg(feature = "renderer-process")]
    if let Some(code) = verve_browser::page_guest::process::worker_entry(|| {
        #[cfg(feature = "rune")]
        if verve_browser::page_guest::process::uses_rune_fonts() {
            return rune_ui::renderer_fonts();
        }
        // 子进程只排版和栅格化。窗口、事件循环、GPU 设备由浏览器持有。
        let system = gpui_platform::current_text_system();
        let text = std::sync::Arc::new(gpui::TextSystem::new(system.clone()));
        Ok((
            std::sync::Arc::new(verve_webview::GpuiMeasurer::new(text)),
            std::sync::Arc::new(verve_browser::timeline::SystemGlyphs::for_renderer(system)),
        ))
    }) {
        return code;
    }
    if std::env::var_os("VERVE_TRACE_STARTUP").is_some_and(|v| !v.is_empty() && v != "0") {
        verve::timing::enable(|_| {});
    }
    let args: Vec<_> = std::env::args().skip(1).collect();
    #[cfg(feature = "rune")]
    if rune_window(&args) {
        if args.iter().any(|arg| arg == "--jitless") {
            disable_jit_for_process();
        }
        return rune_ui::start();
    }
    let mode = parse_args(args.into_iter());
    #[cfg(feature = "renderer-process")]
    if matches!(mode, Mode::Gui { .. } | Mode::Check { .. }) {
        let Ok(exe) = std::env::current_exe() else {
            eprintln!("verve-browser: cannot locate renderer executable");
            return ExitCode::FAILURE;
        };
        use verve_browser::page_guest::process::{self, Mode as RendererMode};
        let purpose = match &mode {
            Mode::Check {
                screenshot,
                options,
                ..
            } => RendererMode::Check {
                // 每次访问各用一个标签。仅最后一次访问可能生成截图。
                capture_tab: screenshot.as_ref().map(|_| options.passes()),
            },
            _ => RendererMode::Desktop,
        };
        process::enable(exe, purpose);
    }
    run_mode(mode)
}

fn run_mode(mode: Mode) -> ExitCode {
    match mode {
        Mode::Version => {
            attach_parent_console();
            println!("verve-browser {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Mode::Help => {
            attach_parent_console();
            println!("{USAGE}");
            #[cfg(feature = "rune")]
            println!("\n{}", rune_ui::HELP);
            ExitCode::SUCCESS
        }
        Mode::Invalid(reason) => {
            attach_parent_console();
            eprintln!("verve-browser: {reason}\n{USAGE}");
            ExitCode::FAILURE
        }
        Mode::Check {
            url,
            screenshot,
            layout_trace,
            timeout,
            jitless,
            console,
            options,
        } => {
            if jitless {
                disable_jit_for_process();
            }
            let _ = init_console_diag(console, None);
            attach_parent_console();
            run_check(url, screenshot, layout_trace.as_deref(), timeout, options)
        }
        Mode::Gui {
            urls,
            little,
            data_dir,
            explicit_data_dir,
            jitless,
            console,
            control_file,
            enable_control,
        } => {
            // 在转交外链、启动网络预热和创建窗口之前固定这一进程的数据目录。
            let data_dir = match verve_browser::locations::initialize(data_dir) {
                Ok(root) => root,
                Err(error) if explicit_data_dir => {
                    attach_parent_console();
                    eprintln!("verve-browser: cannot use --data-dir: {error}");
                    return ExitCode::FAILURE;
                }
                Err(_) => None,
            };
            if little
                && let Some(dir) = data_dir.as_deref()
                && little::forward(dir, urls.first().map_or(START_URL, String::as_str))
            {
                return ExitCode::SUCCESS;
            }
            if jitless {
                disable_jit_for_process();
            }
            if little {
                return run_gui(urls, true, data_dir);
            }
            run_main_window(urls, data_dir, enable_control, console, control_file)
        }
    }
}

fn run_main_window(
    urls: Vec<String>,
    data_dir: Option<PathBuf>,
    enable_control: bool,
    console: bool,
    control_file: Option<PathBuf>,
) -> ExitCode {
    let ctl = if enable_control || console {
        let path = control_file.or_else(|| Some(verve_browser::ctl::default_control_path()));
        verve_browser::ctl::init(path)
    } else {
        verve_browser::ctl::init(None)
    };
    #[cfg(feature = "devtools")]
    if enable_control && ctl.is_none() {
        attach_parent_console();
        eprintln!(
            "verve-browser: cannot start local control. Choose an unused, writable --control-file path."
        );
        return ExitCode::FAILURE;
    }
    let _ = init_console_diag(console, ctl.as_deref());
    let code = run_gui(urls, false, data_dir);
    verve_browser::ctl::cleanup();
    code
}

fn init_console_diag(spawn_helper: bool, ctl_path: Option<&std::path::Path>) -> Option<PathBuf> {
    if spawn_helper {
        let log = verve_browser::diag::init(Some(verve_browser::diag::default_log_path()))?;
        let _ = verve_browser::diag::spawn_console_helper(&log, ctl_path);
        Some(log)
    } else {
        verve_browser::diag::init(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Mode {
        parse_args(args.iter().map(|s| (*s).to_owned()))
    }

    #[test]
    fn layout_trace_is_a_separate_check_output() {
        let Mode::Check {
            layout_trace,
            screenshot,
            options,
            ..
        } = parse(&[
            "--layout-trace",
            "trace.json",
            "--check",
            "example.org",
            "--timings",
            "--screenshot",
            "page.png",
        ])
        else {
            panic!("expected a traced check");
        };
        assert_eq!(layout_trace.as_deref(), Some(Path::new("trace.json")));
        assert_eq!(screenshot.as_deref(), Some(Path::new("page.png")));
        assert!(options.timings);
    }

    #[test]
    fn layout_trace_requires_check_and_a_distinct_output_path() {
        for args in [
            &["--layout-trace", "trace.json"][..],
            &["--check", "example.org", "--layout-trace"],
            &["--check", "example.org", "--layout-trace", "--timings"],
            &[
                "--check",
                "example.org",
                "--screenshot",
                "out",
                "--layout-trace",
                "out",
            ],
        ] {
            assert!(matches!(parse(args), Mode::Invalid(_)), "{args:?}");
        }
    }

    #[test]
    #[cfg(feature = "rune")]
    fn feedback_and_rune_choose_the_right_host() {
        for flags in [
            &[][..],
            &["--demo", "--cpu"],
            &["--load-extension", "ext"],
            &["--jitless", "example.com"],
            &["--external", "https://example.org"],
        ] {
            assert!(rune_window(
                &flags.iter().map(|s| s.to_string()).collect::<Vec<_>>()
            ));
        }
        for option in [
            "--check",
            "--console",
            "--control",
            "--control-file",
            "--version",
            "--help",
        ] {
            assert!(!rune_window(&[option.to_owned()]));
        }
        assert!(matches!(parse(&["--feedback"]), Mode::Invalid(_)));
        assert!(
            matches!(parse(&["--check", "example.org", "--feedback"]), Mode::Check{options,..} if options.feedback)
        );
    }

    #[test]
    fn measurements_require_check_and_preserve_zero_settle() {
        let Mode::Check { options, .. } = parse(&[
            "--timings",
            "--web-fonts",
            "--reduce-motion",
            "--repeat-once",
            "--viewport",
            "585x800",
            "--settle-ms",
            "0",
            "--check",
            "example.org",
        ]) else {
            panic!("expected a measurement");
        };
        assert!(options.timings && options.web_fonts && options.repeat);
        assert!(options.reduce_motion);
        assert_eq!(options.viewport, Some((585, 800)));
        assert_eq!(options.settle, Some(Duration::ZERO));
    }

    #[test]
    fn missing_check_url_never_launches_a_window_or_consumes_a_flag() {
        for args in [
            &["--check"][..],
            &["--check", "--timings"],
            &["--check", " "],
            &["--check", "example.org", "--check"],
        ] {
            assert!(
                matches!(parse(args), Mode::Invalid(reason) if reason == "--check requires a URL"),
                "{args:?}"
            );
        }
    }

    #[test]
    fn measurement_flags_require_check_and_settle_requires_milliseconds() {
        for args in [
            &["--timings"][..],
            &["--web-fonts"],
            &["--reduce-motion"],
            &["--viewport", "585x800"],
            &["--check", "example.org", "--viewport", "0x800"],
            &["--check", "example.org", "--viewport", "8000x8000"],
            &["--check", "example.org", "--viewport", "800x"],
            &["--check", "example.org", "--viewport"],
            &["--repeat-once"],
            &["--settle-ms", "0"],
            &["--check", "example.org", "--settle-ms"],
            &["--check", "example.org", "--settle-ms", "--timings"],
            &["--settle-ms", "-1", "--check", "example.org"],
        ] {
            assert!(matches!(parse(args), Mode::Invalid(_)), "{args:?}");
        }
    }

    #[test]
    fn little_is_explicit_and_does_not_change_regular_url_launches() {
        let Mode::Gui { urls, little, .. } = parse(&["example.org", "localhost:8000"]) else {
            panic!("expected a regular browser window")
        };
        assert!(!little);
        assert_eq!(urls, ["https://example.org", "http://localhost:8000"]);
        let Mode::Gui {
            urls,
            little,
            data_dir,
            ..
        } = parse(&["--little", "--in-memory", "two words"])
        else {
            panic!("expected a search in a Little window")
        };
        assert!(little);
        assert_eq!(data_dir, None);
        assert_eq!(urls, [normalize_input("two words")]);
        assert!(matches!(parse(&["--little", "a", "b"]), Mode::Invalid(_)));
        assert!(matches!(
            parse(&["--little", "--control"]),
            Mode::Invalid(_)
        ));
    }

    #[test]
    fn system_handler_does_not_interpret_an_external_link_as_options_or_a_search() {
        let Mode::Gui {
            urls,
            little,
            data_dir,
            ..
        } = parse(&[
            "--data-dir",
            "test-data",
            "--external",
            "https://example.org/path?q=42",
        ])
        else {
            panic!("expected an external link")
        };
        assert!(little);
        assert_eq!(data_dir, Some(PathBuf::from("test-data")));
        assert_eq!(urls, ["https://example.org/path?q=42"]);
        for args in [
            &["--external"][..],
            &["--external", "--control"],
            &["--external", "https://example.org", "--in-memory"],
            &["--external", "not a URL"],
            &["--external", "file:///local"],
            &["--external", "data:text/html,test"],
            &[
                "--check",
                "about:blank",
                "--external",
                "https://example.org",
            ],
        ] {
            assert!(matches!(parse(args), Mode::Invalid(_)), "{args:?}");
        }
    }

    #[test]
    fn automation_is_in_memory_unless_given_a_directory() {
        for option in ["--control", "--console", "--in-memory"] {
            assert!(matches!(parse(&[option]), Mode::Gui { data_dir: None, .. }));
        }
        assert!(matches!(
            parse(&["--control-file", "control.txt", "--data-dir", "profiles"]),
            Mode::Gui { data_dir: Some(dir), enable_control: true, .. } if dir == std::path::Path::new("profiles")
        ));
        assert!(matches!(parse(&["--data-dirr", "d"]), Mode::Invalid(_)));
        assert!(matches!(parse(&["--control-file"]), Mode::Invalid(_)));
        assert!(matches!(
            parse(&["--control-file", "--little"]),
            Mode::Invalid(_)
        ));
    }
}

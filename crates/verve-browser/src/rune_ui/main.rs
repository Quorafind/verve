//! 可选 Rune 宿主。只通过 verve_browser 的公共接口使用壳层与页面会话。
#![forbid(unsafe_code)]
#![cfg_attr(windows, windows_subsystem = "windows")]

mod address;
mod background;
mod boosts;
mod browser;
mod capture;
mod commands;
#[cfg(feature = "devtools")]
mod console;
mod customize;
mod desk;
mod events;
mod fonts;
mod glass;
mod icons;
mod input;
mod journal;
mod layout_actions;
mod little;
mod menu;
mod panes;
mod pixels;
mod poll;
mod prompt;
mod select;
mod settings;
mod sidebar;
mod sidebar_layout;
mod storage;
mod switcher;
mod tabs;
mod titlebar;
mod video;
mod view;

use rune::tooling::{FlagValue, flags};
use rune::{AppSpec, CpuFirst};
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use tempfile::NamedTempFile;
use verve_browser::shell::{inbox, layout::TOP_FRAME_HEIGHT};
use verve_browser::url_bar::{START_URL, normalize_input};
use verve_browser::{locations, workspace};

use browser::Browser;

const SIZE: (f32, f32) = (1200., 800.);
const HELP: &str = "Verve Browser · Rune (experimental)
Usage: verve-browser-rune [URL | --demo] [--dark] [--cpu] [Rune options]

  --demo            Open the built-in offline interaction sample
  --in-memory       Start a temporary workspace
  --data-dir DIR    Use a specific workspace directory
  --little          Open a compact window
  --external URL    Open a single HTTP(S) link in a compact window
  --dark            Start with dark browser chrome and prefer dark pages
  --cpu             Use Rune's software window renderer
  --snap FILE.png   Capture the whole window after all visible pages load (30s timeout)
  --settle-ms MS    Extra time after load for automatic capture (HTTP(S) 350, local 0)
  --script FILE     Run a custom Rune script instead of the automatic page wait
  --at SECONDS      Capture at this virtual time (independent of the page timeout)
  --help, -h        Show this help
  --version, -V     Print the version

Example: verve-browser-rune --demo --cpu --snap garden.png
Interactive windows use a separate Rune profile. Demo and tooling runs default to memory.";

#[derive(Default)]
struct Options {
    url: Option<String>,
    dark: bool,
    cpu: bool,
    demo: bool,
    little: bool,
    in_memory: bool,
    data_dir: Option<PathBuf>,
    rune: Vec<String>,
    wait_for_page: bool,
    settle_ms: Option<u32>,
}

impl Options {
    fn parse(args: impl IntoIterator<Item = String>) -> Result<Option<Self>, String> {
        let mut options = Self::default();
        let mut args = args.into_iter().peekable();
        let mut snap = false;
        let mut script = false;
        while let Some(arg) = args.next() {
            let url = match arg.as_str() {
                "--help" | "-h" => {
                    println!("{HELP}");
                    return Ok(None);
                }
                "--version" | "-V" => {
                    println!("Verve Browser {} (Rune)", env!("CARGO_PKG_VERSION"));
                    return Ok(None);
                }
                "--cpu" => {
                    options.cpu = true;
                    continue;
                }
                "--dark" => {
                    options.dark = true;
                    continue;
                }
                "--demo" => {
                    options.demo = true;
                    demo_url()
                }
                "--little" => {
                    options.little = true;
                    continue;
                }
                "--external" => {
                    let url = args
                        .next()
                        .and_then(|url| inbox::external_url(&url))
                        .ok_or("--external requires an HTTP(S) URL")?;
                    if options.little || options.url.is_some() || args.peek().is_some() {
                        return Err("--external must be followed by a single URL".into());
                    }
                    options.little = true;
                    url
                }
                "--settle-ms" => {
                    let ms = args
                        .next()
                        .and_then(|s| s.parse().ok())
                        .ok_or("--settle-ms requires a non-negative integer")?;
                    options.settle_ms = Some(ms);
                    continue;
                }
                "--in-memory" => {
                    options.in_memory = true;
                    continue;
                }
                "--data-dir" => {
                    let value = args
                        .next_if(|s| !s.starts_with('-') && !s.is_empty())
                        .ok_or("--data-dir requires a directory")?;
                    options.data_dir = Some(PathBuf::from(value));
                    continue;
                }
                _ if arg.starts_with('-') => {
                    snap |= arg == "--snap";
                    script |= arg == "--script";
                    options.rune_option(arg, &mut args)?;
                    continue;
                }
                _ => normalize_input(&arg),
            };
            if options.url.replace(url).is_some() {
                return Err("Please specify one startup URL or --demo.".to_owned());
            }
        }
        if options.in_memory && options.data_dir.is_some() {
            return Err("Choose either --in-memory or --data-dir".into());
        }
        options.wait_for_page = snap && !script;
        if options.settle_ms.is_some() && !options.wait_for_page {
            return Err("--settle-ms applies to --snap without a custom --script".into());
        }
        Ok(Some(options))
    }

    fn rune_option(
        &mut self,
        arg: String,
        args: &mut std::iter::Peekable<impl Iterator<Item = String>>,
    ) -> Result<(), String> {
        // 依照 Rune 公布的参数表取值，避免把文件名当成启动 URL。
        let flag = flags()
            .iter()
            .find(|flag| flag.name == arg)
            .ok_or_else(|| format!("Unknown option: {arg}"))?;
        self.rune.push(arg);
        let value = match flag.value {
            FlagValue::Required(name) => Some(
                args.next_if(|s| !s.starts_with("--"))
                    .ok_or_else(|| format!("{} requires {name}", flag.name))?,
            ),
            FlagValue::Optional(_) => args.next_if(|s| !s.starts_with('-')),
            _ => None,
        };
        self.rune.extend(value);
        Ok(())
    }

    fn data_root(&self) -> Option<PathBuf> {
        if let Some(dir) = &self.data_dir {
            return Some(dir.clone());
        }
        // 日常截屏、脚本和演示不读写交互窗口的会话。
        if self.in_memory || self.demo || !self.rune.is_empty() {
            return None;
        }
        workspace::default_data_dir().map(|dir| dir.with_file_name("Browser-Rune"))
    }

    fn prepare_capture(&mut self) -> Result<Option<NamedTempFile>, String> {
        if !self.wait_for_page {
            return Ok(None);
        }
        // Rune 只从文件读取脚本。在第 0 帧等待真实页面，即使 --at 0 也不会抢先截图。
        let mut file = NamedTempFile::new().map_err(|e| format!("Create capture script: {e}"))?;
        let timeout = 30. + self.capture_delay().as_secs_f64();
        write!(
            file,
            r#"[{{"t":0,"type":"move","key":"page-ready","wait_s":{timeout}}}]"#
        )
        .map_err(|e| format!("Write capture script: {e}"))?;
        let path = file
            .path()
            .to_str()
            .ok_or("Non-UTF-8 capture script path")?;
        self.rune.extend(["--script".into(), path.to_owned()]);
        Ok(Some(file))
    }
}

fn demo_url() -> String {
    let html = include_str!("../../tests/fixtures/rune.html");
    // data: 的正文不是表单，空格要保留为 %20。
    let encoded: String = url::form_urlencoded::byte_serialize(html.as_bytes()).collect();
    format!(
        "data:text/html;charset=utf-8,{}",
        encoded.replace('+', "%20")
    )
}

fn run() -> Result<(), String> {
    let Some(mut options) = Options::parse(std::env::args().skip(1))? else {
        return Ok(());
    };
    #[cfg(feature = "renderer-process")]
    verve_browser::page_guest::process::enable(
        std::env::current_exe().map_err(|error| error.to_string())?,
        verve_browser::page_guest::process::Mode::Rune,
    );
    // 文件要保留到 Rune 的事件循环完成读取。
    let _wait_script = options.prepare_capture()?;
    #[cfg(windows)]
    rune::set_app_icon_resource(1);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    rune::set_app_icon(include_bytes!("../../../../assets/verve-icons/verve.png").to_vec())?;
    #[cfg(all(windows, feature = "media"))]
    if !options.cpu {
        verve_browser::page_guest::use_window_video();
    }
    let capture = capture::Capture::new(options.capture_delay());
    let root = match locations::initialize(options.data_root()) {
        Ok(root) => root,
        Err(e) if options.data_dir.is_some() => return Err(e.to_string()),
        Err(_) => None,
    };
    let mut browser = if options.little {
        let url = options.url.unwrap_or_else(|| START_URL.into());
        if root.as_deref().is_some_and(|dir| inbox::forward(dir, &url)) {
            return Ok(());
        }
        let mut browser = Browser::new(Some(url), options.dark, None)?;
        browser.load_little_workspace(root.as_deref());
        browser.init_little();
        browser
    } else {
        Browser::new(options.url, options.dark, root)?
    };
    if let Some(error) = locations::startup_error() {
        browser.toast(error);
    }
    browser.cpu_only = options.cpu;
    browser.capture = capture;
    // Rune 默认快速退出。正常析构才能等待后台数据写入和字体线程结束。
    rune::orderly_exit();
    let app = browser_app(browser);
    #[cfg(windows)]
    let app = if !options.cpu && !options.rune.is_empty() {
        app.compositor(video::CaptureDevice::new())
    } else {
        app
    };
    app.args(options.rune).try_run()
}

fn browser_app(browser: Browser) -> rune::App<Browser> {
    let cpu_only = browser.cpu_only;
    let little = browser.is_little();
    let spec = AppSpec {
        setup: Some(Browser::setup),
        poll: Some(Browser::poll),
        min_size: Some(if little { (480., 320.) } else { (480., 360.) }),
        ..AppSpec::without_init(
            "Verve Browser · Rune",
            if little { (720., 620.) } else { SIZE },
            view::window,
        )
    };
    let app = rune::App::new(spec);
    let own = app.handle();
    let mut app = app
        .init(move || {
            let mut state = browser;
            state.little.attach(own);
            state
        })
        .titlebar(rune::Titlebar::new(TOP_FRAME_HEIGHT).own_frame(true))
        .on_key_capture(Browser::key_down)
        .on_key_up_capture(Browser::key_up)
        .on_modifiers(Browser::switcher_modifiers)
        .on_ime(Browser::ime)
        .on_focus(Browser::focus)
        .on_close(Browser::window_closed);
    if cpu_only {
        app = app.cpu_first(CpuFirst::Only);
    } else if !little {
        // 主窗口才向系统申请桌面材质。CPU 启动或合成器拒绝时，视图绘制不透明色层。
        #[cfg(windows)]
        {
            app = app
                .transparent(true)
                .window_backdrop(rune::WindowBackdrop::Acrylic);
        }
        #[cfg(target_os = "linux")]
        {
            app = app
                .transparent(true)
                .window_backdrop(rune::WindowBackdrop::Blur);
        }
        #[cfg(target_os = "macos")]
        {
            app = app.transparent(true);
        }
    }
    app
}

fn main() -> ExitCode {
    #[cfg(all(windows, feature = "renderer-process"))]
    verve_browser::system_heap::init();
    #[cfg(feature = "renderer-process")]
    if let Some(code) = verve_browser::page_guest::process::worker_entry(|| {
        let fonts = std::sync::Arc::new(fonts::RuneFonts::new()?);
        Ok((fonts.clone(), fonts))
    }) {
        return code;
    }
    verve_browser::terminal::attach_parent_console();
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("Verve Browser (Rune): {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(args: &[&str]) -> Options {
        Options::parse(args.iter().map(|s| s.to_string()))
            .unwrap()
            .unwrap()
    }

    #[test]
    fn keep_rune_arguments_separate_from_navigation() {
        let opts = options(&[
            "--cpu",
            "example.org",
            "--snap",
            "example.png",
            "--scale",
            "1",
        ]);
        assert!(opts.cpu);
        assert_eq!(
            opts.url.as_deref(),
            Some(normalize_input("example.org").as_str())
        );
        assert_eq!(opts.rune, ["--snap", "example.png", "--scale", "1"]);
        assert!(options(&["--snap", "empty.png"]).url.is_none());
        assert!(Options::parse(["--demo".into(), "other".into()]).is_err());
        let url = options(&["--demo"]).url.unwrap();
        assert!(url.starts_with("data:text/html"));
        assert!(!url.contains(['#', '+']));
    }

    #[test]
    fn tools_are_isolated_unless_a_directory_is_requested() {
        for args in [
            &["--demo"][..],
            &["--in-memory"],
            &["--tree", "a.json"],
            &["--snap", "a.png"],
        ] {
            assert!(options(args).data_root().is_none());
        }
        assert_eq!(
            options(&["--data-dir", "profile", "--snap", "a.png"]).data_root(),
            Some(PathBuf::from("profile"))
        );
        assert!(options(&["--external", "https://example.org/"]).little);
        for args in [
            &["--data-dir", "a", "--in-memory"][..],
            &["--external", "file:///"],
            &["--external", "https://example.org/", "--cpu"],
        ] {
            assert!(Options::parse(args.iter().map(|s| s.to_string())).is_err());
        }
    }

    #[test]
    fn custom_script_and_time_are_forwarded_without_an_extra_wait() {
        let args = [
            "--snap",
            "my shot.png",
            "--script",
            "my input.json",
            "--at",
            "0",
            "example.org",
        ];
        let mut opts = options(&args);
        assert!(opts.prepare_capture().unwrap().is_none());
        assert_eq!(opts.url.unwrap(), normalize_input("example.org"));
        assert_eq!(opts.rune, args[..6]);
        assert!(!opts.cpu);
        assert!(!options(&["--demo"]).wait_for_page);
        assert!(Options::parse(["--snap".into(), "--cpu".into()]).is_err());
        assert!(Options::parse(["--script".into()]).is_err());
    }
}

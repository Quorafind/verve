//! `electron [--headless] [options] [app-directory | file.js | url]`: the command line of Electron
//! 39. `--headless` runs the app on a shell with no display that prints what the windows do.
//!
//! What the arguments mean is `verve_electron::launcher`'s; this decides what to do with it: print
//! a version, run as Node (`ELECTRON_RUN_AS_NODE`) before any window system is touched, or start
//! the app's processes in this one.

// A Windows GUI program, as Electron's `electron.exe` is, so that starting it does not open a console
// window; what it has to say to a terminal reaches it through `attach_parent_console`.
#![cfg_attr(windows, windows_subsystem = "windows")]

use std::ffi::OsString;
use std::io::Write as _;
use std::process::ExitCode;

use verve_electron::fuses::Fuses;
use verve_electron::launcher::{self, Env, Launch, USAGE};
use verve_electron::log::attach_parent_console;

fn main() -> ExitCode {
    let fuses = Fuses::embedded();
    launcher::forget_ignored_env(&fuses);
    let mut args = std::env::args_os();
    let argv0 = args.next().unwrap_or_else(|| OsString::from("electron"));
    let mut rest: Vec<OsString> = args.collect();
    let headless = rest.first().is_some_and(|arg| arg == "--headless");
    if headless {
        rest.remove(0);
        attach_parent_console();
    }
    let screenshot = match screenshot_path(&mut rest) {
        Ok(path) => path,
        Err(message) => return fail(&message),
    };
    match launcher::parse(
        rest,
        &launcher::exe_path(),
        &Env::from_process_under(&fuses),
    ) {
        Ok(Launch::Version) => print_line(&format!("v{}", verve_electron::ELECTRON_VERSION)),
        Ok(Launch::Abi) => print_line(verve_electron::MODULES_VERSION),
        Ok(Launch::Help) => print_line(USAGE),
        Ok(Launch::Interactive) => fail("REPL is not supported by Verve"),
        Ok(Launch::RunAsNode { args }) => {
            attach_parent_console();
            launcher::run_as_node(argv0, args)
        }
        Ok(Launch::Start(start)) => match launcher::boot(*start) {
            Ok((hub, program)) if headless => finish(verve_electron::headless::run(&hub, program)),
            Ok((hub, program)) => match screenshot {
                Some(path) => finish(verve_gpui::run_screenshot(hub, program, path)),
                None => finish(verve_gpui::run(hub, program)),
            },
            Err(message) => fail(&message),
        },
        Err(message) => fail(&message),
    }
}

/// Takes `--screenshot <path>` (or `--screenshot=<path>`) out of the arguments: the picture the
/// first window's page is drawn into before the app ends.
fn screenshot_path(args: &mut Vec<OsString>) -> Result<Option<std::path::PathBuf>, String> {
    let Some(at) = args.iter().position(|arg| {
        arg == "--screenshot" || arg.to_string_lossy().starts_with("--screenshot=")
    }) else {
        return Ok(None);
    };
    let arg = args.remove(at);
    if let Some(path) = arg.to_string_lossy().strip_prefix("--screenshot=") {
        return Ok(Some(path.into()));
    }
    if at < args.len() {
        return Ok(Some(args.remove(at).into()));
    }
    Err("--screenshot needs a path".to_owned())
}

fn print_line(text: &str) -> ExitCode {
    attach_parent_console();
    println!("{text}");
    ExitCode::SUCCESS
}

fn fail(message: &str) -> ExitCode {
    attach_parent_console();
    eprintln!("{message}");
    ExitCode::FAILURE
}

/// Ends the process with the app's code, whole: Windows takes 32 bits, and GPUI's own quit would
/// have ended a macOS process with 0.
fn finish(code: i32) -> ! {
    // A flush that fails has nowhere left to say so.
    let _ = (std::io::stdout().flush(), std::io::stderr().flush());
    std::process::exit(code)
}

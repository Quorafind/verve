//! Verve Browser Setup — lightweight dual-mode (online/offline) native installer with original
//! Verve brand animations and Windows Default Browser registration.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(any(windows, test))]
mod anim;
mod archive;
mod cli;
mod install;
mod net;
mod payload;
#[cfg(windows)]
mod theme;
#[cfg(windows)]
mod ui;
mod verify;
mod windows_sys_ext;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;

use cli::CliOptions;
use install::InstallConfig;
#[cfg(windows)]
use install::Stage;
use payload::EmbeddedPayload;
#[cfg(windows)]
use ui::layout::{Model, Screen};
use windows_sys_ext as sys;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opts = match CliOptions::parse(args) {
        Ok(o) => o,
        Err(err) => {
            attach_console_if_needed();
            eprintln!("verve-setup: {err}\n");
            eprintln!("{}", CliOptions::help_text());
            return ExitCode::from(2);
        }
    };

    if opts.show_help {
        attach_console_if_needed();
        print!("{}", CliOptions::help_text());
        return ExitCode::SUCCESS;
    }
    if opts.show_version {
        attach_console_if_needed();
        println!("Verve Browser Setup {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    let self_exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("verve-setup.exe"));
    let embedded = EmbeddedPayload::detect(&self_exe).unwrap_or(None);
    let existing = sys::detect_existing_install();

    let install_dir = opts
        .install_dir
        .clone()
        .or_else(|| existing.as_ref().map(|e| e.install_dir.clone()))
        .unwrap_or_else(sys::default_install_dir);

    let edition = embedded
        .as_ref()
        .map(|p| p.meta.parsed_edition())
        .unwrap_or(opts.edition);

    if opts.should_run_silent() {
        attach_console_if_needed();
        return run_silent(&opts, self_exe, install_dir, edition, embedded);
    }

    #[cfg(not(windows))]
    let result: Result<(), &str> = if opts.snap_path.is_some() {
        Err("PNG snapshot rendering with GDI ClearType is only available on Windows")
    } else {
        Err("Verve Setup GUI currently targets Windows; use --silent on other platforms")
    };

    #[cfg(windows)]
    let result = {
        let lang = opts.lang.unwrap_or_else(sys::detect_language);
        if let Some(snap_path) = &opts.snap_path {
            let dark = opts.dark_override.unwrap_or_else(sys::detect_dark_mode);
            let model = build_snapshot_model(&opts, edition, install_dir, embedded, existing);
            ui::render_snapshot_png(&model, dark, lang, snap_path)
        } else {
            let model = build_gui_model(&opts, edition, install_dir, embedded, existing);
            ui::run_gui(model, opts.dark_override, lang)
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            attach_console_if_needed();
            eprintln!("verve-setup: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
fn build_gui_model(
    opts: &CliOptions,
    edition: cli::Edition,
    install_dir: PathBuf,
    embedded: Option<EmbeddedPayload>,
    existing: Option<sys::ExistingInstall>,
) -> Model {
    let reduce_motion = !sys::animations_enabled();
    Model {
        screen: if opts.uninstall {
            Screen::UninstallConfirm
        } else {
            Screen::Ready
        },
        edition,
        install_dir,
        version_override: opts.version.clone(),
        offline_zip: opts.offline_zip.clone(),
        embedded,
        existing,
        api_base: opts
            .api_base
            .clone()
            .unwrap_or_else(|| net::DEFAULT_API_BASE.to_owned()),
        desktop_shortcut: opts.desktop_shortcut,
        register_default_browser: opts.register_default_browser,
        launch_after: opts.launch_after,
        remove_user_data: opts.remove_user_data,
        skip_system_integration: opts.skip_system_integration,
        options_expanded: false,
        hovered: None,
        pressed: None,
        intro_elapsed: if reduce_motion {
            anim::INTRO_DURATION_SECS
        } else {
            0.0
        },
        work_elapsed: 0.0,
        reduce_motion,
    }
}

#[cfg(windows)]
fn build_snapshot_model(
    opts: &CliOptions,
    edition: cli::Edition,
    install_dir: PathBuf,
    embedded: Option<EmbeddedPayload>,
    existing: Option<sys::ExistingInstall>,
) -> Model {
    let state = opts.snap_state.as_deref().unwrap_or("ready");
    let version = opts.version.as_deref().unwrap_or(env!("CARGO_PKG_VERSION"));
    let (screen, expanded, intro_elapsed, work_elapsed) = match state {
        "intro" => (Screen::Ready, false, 0.38, 0.0),
        "options" => (Screen::Ready, true, anim::INTRO_DURATION_SECS, 0.0),
        "installing" => (
            Screen::Installing {
                stage: Stage::Downloading,
                fraction: 0.56,
                detail: "30.6 / 54.7 MB · 14.2 MB/s".to_owned(),
            },
            false,
            anim::INTRO_DURATION_SECS,
            0.28,
        ),
        "done" => (
            Screen::Done {
                version: version.to_owned(),
                edition,
                exe_path: install_dir.join(edition.exe_name(version)),
                registered_default_browser: true,
            },
            false,
            anim::INTRO_DURATION_SECS,
            0.0,
        ),
        "failed" => (
            Screen::Failed {
                message: "HTTP 503 from github.com — connection timed out while downloading release archive.".to_owned(),
            },
            false,
            anim::INTRO_DURATION_SECS,
            0.0,
        ),
        "uninstall" => (Screen::UninstallConfirm, false, anim::INTRO_DURATION_SECS, 0.0),
        _ => (Screen::Ready, false, anim::INTRO_DURATION_SECS, 0.0),
    };
    Model {
        screen,
        edition,
        install_dir,
        version_override: opts
            .version
            .clone()
            .or_else(|| Some(env!("CARGO_PKG_VERSION").to_owned())),
        offline_zip: opts.offline_zip.clone(),
        embedded,
        existing,
        api_base: net::DEFAULT_API_BASE.to_owned(),
        desktop_shortcut: opts.desktop_shortcut,
        register_default_browser: opts.register_default_browser,
        launch_after: opts.launch_after,
        remove_user_data: opts.remove_user_data,
        skip_system_integration: opts.skip_system_integration,
        options_expanded: expanded,
        hovered: None,
        pressed: None,
        intro_elapsed,
        work_elapsed,
        reduce_motion: false,
    }
}

fn run_silent(
    opts: &CliOptions,
    self_exe: PathBuf,
    install_dir: PathBuf,
    edition: cli::Edition,
    embedded: Option<EmbeddedPayload>,
) -> ExitCode {
    if opts.uninstall {
        return match install::run_uninstall(
            &install_dir,
            opts.remove_user_data,
            opts.skip_system_integration,
            |_| {},
        ) {
            Ok(needs_self_delete) => {
                if needs_self_delete {
                    sys::schedule_self_delete(&install_dir);
                }
                println!("Verve Browser uninstalled.");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("verve-setup uninstall failed: {err}");
                ExitCode::FAILURE
            }
        };
    }

    let cfg = InstallConfig {
        install_dir,
        edition,
        version: opts.version.clone(),
        desktop_shortcut: opts.desktop_shortcut,
        register_default_browser: opts.register_default_browser,
        skip_system_integration: opts.skip_system_integration,
        offline_zip: opts.offline_zip.clone(),
        embedded,
        self_exe,
        api_base: opts
            .api_base
            .clone()
            .unwrap_or_else(|| net::DEFAULT_API_BASE.to_owned()),
    };
    let cancel = AtomicBool::new(false);
    match install::run_install(&cfg, &cancel, |_| {}) {
        Ok(res) => {
            println!(
                "Installed Verve Browser v{} ({}) to {}",
                res.version,
                res.edition.id(),
                res.install_dir.display()
            );
            if opts.launch_after && !opts.skip_system_integration {
                let _ = sys::launch_browser(&res.exe_path);
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("verve-setup install failed: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(windows)]
fn attach_console_if_needed() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(dw_process_id: u32) -> i32;
    }
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    // SAFETY: Best-effort attach to parent console so `--silent` / `--help` print output.
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(not(windows))]
fn attach_console_if_needed() {}

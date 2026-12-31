//! Atomic install / upgrade / uninstall pipeline with real-time progress reporting,
//! SHA-256 verification, offline trailer stripping for the installed uninstaller stub,
//! and Windows Default Browser + Apps & Features registration.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::archive;
use crate::cli::Edition;
use crate::net::{self, DEFAULT_API_BASE};
use crate::payload::EmbeddedPayload;
use crate::verify;
use crate::windows_sys_ext as sys;

#[derive(Clone, Debug)]
pub struct InstallConfig {
    pub install_dir: PathBuf,
    pub edition: Edition,
    pub version: Option<String>,
    pub desktop_shortcut: bool,
    pub register_default_browser: bool,
    pub skip_system_integration: bool,
    pub offline_zip: Option<PathBuf>,
    pub embedded: Option<EmbeddedPayload>,
    pub self_exe: PathBuf,
    pub api_base: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Resolving,
    Downloading,
    Verifying,
    Extracting,
    Registering,
    Uninstalling,
}

#[derive(Clone, Debug)]
#[cfg_attr(
    not(windows),
    expect(
        dead_code,
        reason = "The silent installer discards progress events consumed by the Windows GUI"
    )
)]
pub struct Progress {
    pub stage: Stage,
    /// `0.0..=1.0`, or `None` when indeterminate.
    pub fraction: Option<f32>,
    /// Monospace numeric detail line (e.g. `"18.4 / 54.7 MB · 12.6 MB/s"` or `"12 / 18"`).
    pub detail: String,
}

#[derive(Clone, Debug)]
pub struct InstallResult {
    pub version: String,
    pub edition: Edition,
    pub install_dir: PathBuf,
    pub exe_path: PathBuf,
    #[cfg(windows)]
    pub registered_default_browser: bool,
}

pub fn run_install(
    cfg: &InstallConfig,
    cancel: &AtomicBool,
    mut report: impl FnMut(Progress),
) -> Result<InstallResult, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".to_owned());
    }
    let work_dir = std::env::temp_dir().join(format!("verve-setup-{}", std::process::id()));
    let _ = fs::remove_dir_all(&work_dir);
    fs::create_dir_all(&work_dir)
        .map_err(|err| format!("failed to create temporary directory: {err}"))?;
    let outcome = run_install_inner(cfg, &work_dir, cancel, &mut report);
    let _ = fs::remove_dir_all(&work_dir);
    outcome
}

struct AcquiredArchive {
    zip_path: PathBuf,
    version: String,
}

fn acquire_archive(
    cfg: &InstallConfig,
    work_dir: &Path,
    cancel: &AtomicBool,
    report: &mut impl FnMut(Progress),
) -> Result<AcquiredArchive, String> {
    if let Some(local_zip) = &cfg.offline_zip {
        report(Progress {
            stage: Stage::Verifying,
            fraction: Some(0.15),
            detail: local_zip
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        });
        if !local_zip.is_file() {
            return Err(format!(
                "offline archive not found: {}",
                local_zip.display()
            ));
        }
        return Ok(AcquiredArchive {
            zip_path: local_zip.clone(),
            version: cfg
                .version
                .clone()
                .unwrap_or_else(|| infer_version_from_filename(local_zip)),
        });
    }

    if let Some(embedded) = &cfg.embedded {
        let extracted_zip = work_dir.join(&embedded.meta.filename);
        let total = embedded.payload_len;
        embedded
            .extract_verified(&cfg.self_exe, &extracted_zip, |done, _| {
                let frac = if total > 0 {
                    (done as f32 / total as f32).clamp(0., 1.) * 0.35
                } else {
                    0.15
                };
                report(Progress {
                    stage: Stage::Verifying,
                    fraction: Some(frac),
                    detail: format!("{} / {}", fmt_bytes(done), fmt_bytes(total)),
                });
            })
            .map_err(|err| err.to_string())?;
        return Ok(AcquiredArchive {
            zip_path: extracted_zip,
            version: embedded.meta.version.clone(),
        });
    }

    download_and_verify_online(cfg, work_dir, cancel, report)
}

fn download_and_verify_online(
    cfg: &InstallConfig,
    work_dir: &Path,
    cancel: &AtomicBool,
    report: &mut impl FnMut(Progress),
) -> Result<AcquiredArchive, String> {
    report(Progress {
        stage: Stage::Resolving,
        fraction: Some(0.05),
        detail: String::new(),
    });
    let api_base = if cfg.api_base.is_empty() {
        DEFAULT_API_BASE
    } else {
        cfg.api_base.as_str()
    };
    let plan = net::fetch_release_plan(api_base, cfg.edition, cfg.version.as_deref(), cancel)?;
    let downloaded_zip = work_dir.join(&plan.archive_name);
    let started = Instant::now();
    let mut last_tick = Instant::now();
    let expected_size = plan.archive_size;
    net::http_download_file(&plan.archive_url, &downloaded_zip, cancel, |done, total| {
        let denom = if total > 0 { total } else { expected_size };
        if last_tick.elapsed().as_millis() >= 60 || (denom > 0 && done >= denom) {
            last_tick = Instant::now();
            let elapsed = started.elapsed().as_secs_f64().max(0.05);
            let speed = done as f64 / elapsed;
            let frac = if denom > 0 {
                0.08 + 0.57 * (done as f32 / denom as f32).clamp(0., 1.)
            } else {
                0.35
            };
            let detail = if denom > 0 {
                format!(
                    "{} / {} · {}/s",
                    fmt_bytes(done),
                    fmt_bytes(denom),
                    fmt_bytes(speed as u64)
                )
            } else {
                format!("{} · {}/s", fmt_bytes(done), fmt_bytes(speed as u64))
            };
            report(Progress {
                stage: Stage::Downloading,
                fraction: Some(frac),
                detail,
            });
        }
    })?;

    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".to_owned());
    }
    report(Progress {
        stage: Stage::Verifying,
        fraction: Some(0.68),
        detail: "SHA-256".to_owned(),
    });
    if let Some(shasums_url) = &plan.shasums_url {
        let text = net::http_get_text(shasums_url, cancel)?;
        if let Some(expected_hash) = verify::lookup_shasum(&text, &plan.archive_name) {
            let actual = verify::sha256_file(&downloaded_zip)
                .map_err(|err| format!("failed to compute SHA-256: {err}"))?;
            if actual != expected_hash {
                return Err(format!(
                    "SHA-256 checksum mismatch for {} (expected {}, got {})",
                    plan.archive_name,
                    &expected_hash[..12],
                    &actual[..12]
                ));
            }
        }
    }
    Ok(AcquiredArchive {
        zip_path: downloaded_zip,
        version: plan.version,
    })
}

fn run_install_inner(
    cfg: &InstallConfig,
    work_dir: &Path,
    cancel: &AtomicBool,
    report: &mut impl FnMut(Progress),
) -> Result<InstallResult, String> {
    let acquired = acquire_archive(cfg, work_dir, cancel, report)?;
    let resolved_version = acquired.version;

    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".to_owned());
    }
    let stage_dir = work_dir.join("extracted");
    report(Progress {
        stage: Stage::Extracting,
        fraction: Some(0.72),
        detail: String::new(),
    });
    archive::extract_zip(&acquired.zip_path, &stage_dir, |done, total, name| {
        let frac = if total > 0 {
            0.72 + 0.18 * (done as f32 / total as f32).clamp(0., 1.)
        } else {
            0.85
        };
        report(Progress {
            stage: Stage::Extracting,
            fraction: Some(frac),
            detail: format!("{done} / {total} · {name}"),
        });
    })
    .map_err(|err| format!("failed to extract archive: {err}"))?;

    // 只从本次解压的文件判断入口，升级时忽略旧安装目录中的预览版。
    let standard = Edition::standard_for(&resolved_version);
    let (resolved_edition, actual_exe_name) = if stage_dir.join(Edition::STANDARD_EXE).is_file() {
        (standard, Edition::STANDARD_EXE)
    } else if standard == Edition::Gpui && stage_dir.join(Edition::PREVIEW_EXE).is_file() {
        (Edition::Rune, Edition::PREVIEW_EXE)
    } else {
        return Err(format!(
            "archive does not contain '{}'",
            Edition::STANDARD_EXE
        ));
    };

    if cancel.load(Ordering::Relaxed) {
        return Err("cancelled".to_owned());
    }
    report(Progress {
        stage: Stage::Registering,
        fraction: Some(0.92),
        detail: cfg.install_dir.to_string_lossy().into_owned(),
    });

    fs::create_dir_all(&cfg.install_dir).map_err(|err| {
        format!(
            "failed to create install directory '{}': {err}",
            cfg.install_dir.display()
        )
    })?;
    copy_dir_contents(&stage_dir, &cfg.install_dir)?;

    let setup_copy = cfg.install_dir.join("VerveSetup.exe");
    copy_setup_stub(&cfg.self_exe, &setup_copy, cfg.embedded.as_ref())?;

    let installed_exe = cfg.install_dir.join(actual_exe_name);
    let estimated_kb = (dir_size_bytes(&cfg.install_dir) / 1024).min(u64::from(u32::MAX)) as u32;

    if !cfg.skip_system_integration {
        sys::register_installation(&sys::RegisterSpec {
            install_dir: &cfg.install_dir,
            exe_path: &installed_exe,
            setup_copy: &setup_copy,
            version: &resolved_version,
            edition: resolved_edition,
            desktop_shortcut: cfg.desktop_shortcut,
            want_default_browser: cfg.register_default_browser,
            estimated_kb,
        })?;
    }

    report(Progress {
        stage: Stage::Registering,
        fraction: Some(1.0),
        detail: format!("v{resolved_version}"),
    });

    Ok(InstallResult {
        version: resolved_version,
        edition: resolved_edition,
        install_dir: cfg.install_dir.clone(),
        exe_path: installed_exe,
        #[cfg(windows)]
        registered_default_browser: cfg.register_default_browser && !cfg.skip_system_integration,
    })
}

pub fn run_uninstall(
    install_dir: &Path,
    remove_user_data: bool,
    skip_system_integration: bool,
    mut report: impl FnMut(Progress),
) -> Result<bool, String> {
    report(Progress {
        stage: Stage::Uninstalling,
        fraction: Some(0.25),
        detail: String::new(),
    });
    if !skip_system_integration {
        sys::unregister_installation(install_dir);
    }

    report(Progress {
        stage: Stage::Uninstalling,
        fraction: Some(0.65),
        detail: install_dir.to_string_lossy().into_owned(),
    });
    let current_exe = std::env::current_exe().ok();
    let mut needs_deferred_cleanup = false;
    if install_dir.is_dir() {
        for entry in fs::read_dir(install_dir)
            .map_err(|err| format!("failed to inspect install directory: {err}"))?
            .flatten()
        {
            let path = entry.path();
            if current_exe
                .as_ref()
                .is_some_and(|me| paths_equal(me, &path))
            {
                needs_deferred_cleanup = true;
                continue;
            }
            if path.is_dir() {
                if fs::remove_dir_all(&path).is_err() {
                    needs_deferred_cleanup = true;
                }
            } else if fs::remove_file(&path).is_err() {
                needs_deferred_cleanup = true;
            }
        }
        if !needs_deferred_cleanup {
            let _ = fs::remove_dir(install_dir);
        }
    }

    if remove_user_data
        && !skip_system_integration
        && let Some(data_root) = sys::user_data_dir()
    {
        for sub in ["workspaces", "cache", "browser-code-cache", "profiles"] {
            let p = data_root.join(sub);
            if p.exists() {
                let _ = fs::remove_dir_all(p);
            }
        }
    }

    report(Progress {
        stage: Stage::Uninstalling,
        fraction: Some(1.0),
        detail: String::new(),
    });
    Ok(needs_deferred_cleanup)
}

fn copy_setup_stub(
    src_exe: &Path,
    dest: &Path,
    embedded: Option<&EmbeddedPayload>,
) -> Result<(), String> {
    if paths_equal(src_exe, dest) {
        return Ok(());
    }
    let stub_len = embedded.map(|p| p.payload_offset);
    let mut src =
        File::open(src_exe).map_err(|err| format!("failed to open setup executable: {err}"))?;
    let mut out = File::create(dest).map_err(|err| {
        format!(
            "failed to write uninstaller copy '{}': {err}",
            dest.display()
        )
    })?;
    let mut buf = [0u8; 64 * 1024];
    match stub_len {
        Some(mut remaining) => {
            while remaining > 0 {
                let chunk = remaining.min(buf.len() as u64) as usize;
                src.read_exact(&mut buf[..chunk])
                    .map_err(|err| format!("failed to read setup stub: {err}"))?;
                out.write_all(&buf[..chunk])
                    .map_err(|err| format!("failed to write setup stub: {err}"))?;
                remaining -= chunk as u64;
            }
        }
        None => {
            std::io::copy(&mut src, &mut out)
                .map_err(|err| format!("failed to copy setup binary: {err}"))?;
        }
    }
    out.flush()
        .map_err(|err| format!("failed to flush setup binary: {err}"))
}

fn copy_dir_contents(src: &Path, dst: &Path) -> Result<(), String> {
    for entry in fs::read_dir(src)
        .map_err(|err| format!("failed to read staged files: {err}"))?
        .flatten()
    {
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            fs::create_dir_all(&to)
                .map_err(|err| format!("failed to create '{}': {err}", to.display()))?;
            copy_dir_contents(&from, &to)?;
        } else {
            fs::copy(&from, &to).map_err(|err| {
                if err.kind() == std::io::ErrorKind::PermissionDenied {
                    format!(
                        "unable to overwrite '{}' — please close running Verve Browser windows and retry",
                        to.display()
                    )
                } else {
                    format!("failed to copy '{}': {err}", to.display())
                }
            })?;
        }
    }
    Ok(())
}

fn dir_size_bytes(dir: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                total = total.saturating_add(dir_size_bytes(&p));
            } else if let Ok(meta) = p.metadata() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

fn paths_equal(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a == b,
    }
}

fn infer_version_from_filename(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if let Some(after) = name.split("-v").nth(1) {
        let ver: String = after
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        if !ver.is_empty() {
            return ver;
        }
    }
    env!("CARGO_PKG_VERSION").to_owned()
}

pub fn fmt_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::build_test_zip;
    use crate::payload::{EmbeddedMeta, pack_offline};

    #[test]
    fn offline_install_strips_trailer_and_uninstall_cleans_up() {
        let dir = tempfile::tempdir().expect("tempdir");
        let zip_bytes = build_test_zip(&[
            ("verve-browser.exe", b"MZ-verve-binary-v0.2.1", true),
            ("LICENSE-MIT", b"MIT", false),
        ]);
        let meta = EmbeddedMeta {
            version: "0.2.1".to_owned(),
            edition: "gpui".to_owned(),
            filename: "verve-browser-v0.2.1-win32-x64.zip".to_owned(),
        };
        let stub = b"MZ-compact-setup-stub";
        let packed = pack_offline(stub, &zip_bytes, &meta);
        let self_exe = dir.path().join("VerveSetupOffline.exe");
        fs::write(&self_exe, &packed).expect("write packed setup");
        let embedded = EmbeddedPayload::detect(&self_exe)
            .expect("detect")
            .expect("payload");

        let install_dir = dir.path().join("installed");
        let cfg = InstallConfig {
            install_dir: install_dir.clone(),
            edition: Edition::Gpui,
            version: None,
            desktop_shortcut: false,
            register_default_browser: false,
            skip_system_integration: true,
            offline_zip: None,
            embedded: Some(embedded),
            self_exe,
            api_base: String::new(),
        };
        let cancel = AtomicBool::new(false);
        let mut stages = Vec::new();
        let res = run_install(&cfg, &cancel, |p| stages.push(p.stage)).expect("install");
        assert_eq!(res.version, "0.2.1");
        assert_eq!(res.edition, Edition::Gpui);
        assert_eq!(
            fs::read(install_dir.join("verve-browser.exe")).expect("installed exe"),
            b"MZ-verve-binary-v0.2.1"
        );
        // The installed VerveSetup.exe uninstaller must only contain the compact stub, not the zip!
        assert_eq!(
            fs::read(install_dir.join("VerveSetup.exe")).expect("uninstaller stub"),
            stub
        );
        assert!(stages.contains(&Stage::Extracting));

        let deferred = run_uninstall(&install_dir, false, true, |_| {}).expect("uninstall");
        assert!(!deferred);
        assert!(!install_dir.exists());
    }
}

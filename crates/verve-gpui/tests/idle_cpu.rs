//! How much processor time the `electron` binary uses on an app that has drawn once and then
//! waits: the target of P33 is next to nothing. Run in release, hidden by the app's own
//! `show: false`, with its trace and profile under `VERVE_P33_SCRATCH` (`E:\verve-test\p33`):
//!
//! ```text
//! cargo test --release -p verve-gpui --features jit --test idle_cpu -- --ignored --nocapture
//! ```
//!
//! It prints what it measured and asserts nothing about time. Windows only: the counter is the
//! process's own, read with PowerShell.
#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The processor time the process `id` has used so far, in milliseconds.
fn cpu_ms(id: u32) -> f64 {
    let script = format!("(Get-Process -Id {id}).TotalProcessorTime.TotalMilliseconds");
    let out = Command::new("powershell")
        .args(["-NoProfile", "-Command", &script])
        .output()
        .expect("powershell runs");
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .unwrap_or(f64::NAN)
}

#[test]
#[ignore = "runs the electron binary for 15 seconds"]
fn an_idle_page_uses_next_to_no_processor_time() {
    let scratch = PathBuf::from(
        std::env::var("VERVE_P33_SCRATCH").unwrap_or_else(|_| r"E:\verve-test\p33".to_owned()),
    );
    let app = scratch.join("idle-app");
    std::fs::create_dir_all(&app).expect("the app's folder");
    std::fs::write(
        app.join("main.js"),
        "const { app, BrowserWindow } = require('electron');\n\
         app.whenReady().then(() => new BrowserWindow({ show: false }).loadURL('data:text/html,<p>idle</p>'));\n",
    )
    .expect("the app's script");
    std::fs::write(
        app.join("package.json"),
        r#"{"name":"idle","main":"main.js"}"#,
    )
    .expect("the app's manifest");
    let trace = scratch.join("idle-trace.json");
    let mut child = Command::new(env!("CARGO_BIN_EXE_electron"))
        .arg(format!("--trace={}", trace.display()))
        .arg(&app)
        .arg(format!(
            "--user-data-dir={}",
            scratch.join("idle-profile").display()
        ))
        .env("VERVE_NO_SYSTEM_DIALOGS", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the electron binary starts");
    std::thread::sleep(Duration::from_secs(4));
    let (before, began) = (cpu_ms(child.id()), Instant::now());
    std::thread::sleep(Duration::from_secs(10));
    let (after, wall) = (cpu_ms(child.id()), began.elapsed());
    // Stopped by the id this test started, and no other.
    let _ = child.kill();
    let _ = child.wait();
    println!(
        "idle_cpu: {:.0} ms of processor time in {:.1} s of an idle page (trace: {})",
        after - before,
        wall.as_secs_f32(),
        Path::new(&trace).display()
    );
}

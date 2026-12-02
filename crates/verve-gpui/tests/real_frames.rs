//! The host frame clock on a real window: a page's `requestAnimationFrame` loop and a CSS
//! animation run on GPUI's frames, a hidden window gets none, and a window shown again resumes.
//! The step that first sent `Frame` called GPUI's `request_animation_frame` outside a view, which
//! panics (`Window::current_view`) and aborts the process within seconds of a window opening;
//! the headless shell cannot see that, only a window can.
//!
//! It opens a real window on the screen of whoever runs it (shown without taking focus) for
//! about 8 seconds, so it is `#[ignore]`d. Run it with the electron binary of the same profile:
//!
//! ```text
//! cargo test --release -p verve-gpui --features jit --test real_frames -- --ignored --nocapture
//! ```
//!
//! The scratch folder is `VERVE_P33_SCRATCH` (default `E:\verve-test\p33`). Windows only.
#![cfg(windows)]

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The app: a window with a `requestAnimationFrame` loop and an animation, which writes what the
/// page counted to `samples.txt` every 100 ms as `<ms since start> <frames> <animationend> <hidden>`,
/// and a line `<ms> <shown|hide|show>` for each of what the main process does from
/// `ready-to-show` (a cold start takes seconds): `showInactive()`, 2 s on `hide()`, 2 s on
/// `showInactive()`, 2.5 s on it quits. The same script runs on Electron 39.8.10 and gives the
/// numbers the checks below hold Verve to.
const MAIN: &str = r"
const { app, BrowserWindow, ipcMain } = require('electron');
const fs = require('fs');
const path = require('path');
const out = path.join(__dirname, 'samples.txt');
fs.writeFileSync(out, '');
const t0 = Date.now();
ipcMain.on('sample', (event, s) => fs.appendFileSync(out, (Date.now() - t0) + ' ' + s + '\n'));
app.whenReady().then(() => {
  const html = `<style>.go { animation: fade 0.3s } @keyframes fade { from { opacity: 0.5 } to { opacity: 1 } }</style>
<div id=e style='width:50px;height:50px;background:#36c'>x</div>
<script>
const { ipcRenderer } = require('electron');
let n = 0, ended = 0;
const e = document.getElementById('e');
e.addEventListener('animationend', () => { ended = 1; });
(function f() { n++; requestAnimationFrame(f); })();
setTimeout(() => { e.className = 'go'; }, 300);
setInterval(() => ipcRenderer.send('sample', n + ' ' + ended + ' ' + (document.hidden ? 1 : 0)), 100);
</script>`;
  const win = new BrowserWindow({ width: 320, height: 240, show: false, webPreferences: { nodeIntegration: true, contextIsolation: false } });
  win.loadURL('data:text/html,' + encodeURIComponent(html));
  const mark = (what) => fs.appendFileSync(out, (Date.now() - t0) + ' ' + what + '\n');
  win.once('ready-to-show', () => {
    win.showInactive(); mark('shown');
    setTimeout(() => { win.hide(); mark('hide'); }, 2000);
    setTimeout(() => { win.showInactive(); mark('show'); }, 4000);
    setTimeout(() => app.exit(0), 6500);
  });
});
";

/// What the page counted: `(ms, frames, animationend, hidden)`.
fn samples(text: &str) -> Vec<(u64, u64, u64, u64)> {
    text.lines()
        .filter_map(|line| {
            let mut field = line.split(' ').map(|part| part.parse::<u64>().ok());
            Some((
                field.next()??,
                field.next()??,
                field.next()??,
                field.next()??,
            ))
        })
        .collect()
}

/// When the main process marked `what`.
fn marked(text: &str, what: &str) -> u64 {
    text.lines()
        .find_map(|line| {
            let (ms, name) = line.split_once(' ')?;
            (name == what).then(|| ms.parse().ok())?
        })
        .unwrap_or_else(|| panic!("no mark {what} in {text}"))
}

/// Runs the app `main` (in the scratch folder's `name`) on the `electron` binary and answers the
/// samples it wrote.
fn run_app(name: &str, main: &str) -> String {
    let scratch = PathBuf::from(
        std::env::var("VERVE_P33_SCRATCH").unwrap_or_else(|_| r"E:\verve-test\p33".to_owned()),
    );
    let app = scratch.join(name);
    std::fs::create_dir_all(&app).expect("the app's folder");
    std::fs::write(app.join("main.js"), main).expect("the app's script");
    std::fs::write(
        app.join("package.json"),
        r#"{"name":"frames-app","main":"main.js"}"#,
    )
    .expect("the app's manifest");
    let mut child = Command::new(env!("CARGO_BIN_EXE_electron"))
        .arg(&app)
        .arg(format!(
            "--user-data-dir={}",
            scratch.join(format!("{name}-profile")).display()
        ))
        .env("VERVE_NO_SYSTEM_DIALOGS", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the electron binary starts");
    // Read on a thread: a child that writes more than the pipe holds would block until the kill.
    let pipe = child.stderr.take().expect("the piped stderr");
    let reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut stderr = String::new();
        let _ = { pipe }.read_to_string(&mut stderr);
        stderr
    });
    let began = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("the child can be asked") {
            break Some(status);
        }
        if began.elapsed() > Duration::from_secs(20) {
            // Stopped by the id this test started, and no other.
            let _ = child.kill();
            break None;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let _ = child.wait();
    let stderr = reader.join().unwrap_or_default();
    let status = status.expect("the app ended by itself (the page crashed or hung?)");
    assert!(
        status.success(),
        "the app exited with {status} (a panic aborts it): {stderr}"
    );
    std::fs::read_to_string(app.join("samples.txt")).expect("samples")
}

#[test]
#[ignore = "opens a real window for about 8 seconds"]
fn a_real_window_runs_frames_stops_them_when_hidden_and_resumes() {
    let text = run_app("frames-app", MAIN);
    let rows = samples(&text);
    println!("{} samples; the last: {:?}", rows.len(), rows.last());
    let (shown, hide, show) = (
        marked(&text, "shown"),
        marked(&text, "hide"),
        marked(&text, "show"),
    );
    let between = |from: u64, to: u64| -> Vec<(u64, u64, u64, u64)> {
        rows.iter()
            .filter(|row| (from..=to).contains(&row.0))
            .copied()
            .collect()
    };
    // Shown without focus: frames at 60 Hz (Electron: about 6 per 100 ms), over 1.5 s at least 45
    // of them, and the animation ended.
    let on = between(shown + 300, hide - 100);
    let (first, last) = (on.first().expect("samples"), on.last().expect("samples"));
    let seconds = (last.0 - first.0) as f64 / 1000.;
    assert!(
        (last.1 - first.1) as f64 >= 30. * seconds,
        "frames while shown: {first:?} {last:?} in {seconds} s"
    );
    assert_eq!(last.2, 1, "the CSS animation ended: {last:?}");
    // Hidden: the page says so, no frame runs, and its timers still fire about once a second.
    let off = between(hide + 100, show);
    assert!(
        off.iter().all(|row| row.1 <= first_of(&off) + 1),
        "a hidden window ran frames: {off:?}"
    );
    let mut stamps = vec![hide];
    stamps.extend(off.iter().map(|row| row.0));
    stamps.push(show);
    let longest = stamps.windows(2).map(|pair| pair[1] - pair[0]).max();
    assert!(
        longest.is_some_and(|gap| gap <= 1300),
        "timers fired too rarely while hidden: {stamps:?}"
    );
    assert!(
        off.iter().any(|row| row.3 == 1),
        "the page never said it was hidden: {off:?}"
    );
    // Shown again: the timers and the frames are back within 300 ms.
    let back = between(show, show + 400);
    let at_hide = first_of(&off);
    assert!(
        back.iter()
            .any(|row| row.0 <= show + 300 && row.1 >= at_hide + 3 && row.3 == 0),
        "no frames within 300 ms of the show: {back:?} (hidden at {at_hide})"
    );
}

/// The frames counted at the first of `rows`.
fn first_of(rows: &[(u64, u64, u64, u64)]) -> u64 {
    rows.first().map_or(0, |row| row.1)
}

/// The app for the windows GPUI does not draw but whose page is visible to Electron, which runs
/// its frames: `A` is `show: false` (with the default `paintWhenInitiallyHidden`) and is shown
/// 3.5 s after its page loaded; `B` is shown and then hidden, with `backgroundThrottling: false`.
/// Each page writes `<ms> <A|B> <frames> <animationend> <hidden>` every 100 ms, and the main
/// process `<ms> <loadedA|shownA|hideB>` for what it did. A rAF loop and a CSS animation run in
/// each. It is also a plain Electron app (`E:\verve-test\p33\frames-hidden-app\`): what Electron
/// 39.8.10 shows there is what Verve is held to.
const HIDDEN: &str = r"
const { app, BrowserWindow, ipcMain } = require('electron');
const fs = require('fs');
const path = require('path');
const out = path.join(__dirname, 'samples.txt');
fs.writeFileSync(out, '');
const t0 = Date.now();
const mark = (what) => fs.appendFileSync(out, (Date.now() - t0) + ' ' + what + '\n');
ipcMain.on('sample', (event, s) => fs.appendFileSync(out, (Date.now() - t0) + ' ' + s + '\n'));
const page = (label) => `<style>.go { animation: fade 0.3s } @keyframes fade { from { opacity: 0.5 } to { opacity: 1 } }</style>
<div id=e style='width:50px;height:50px;background:#36c'>x</div>
<script>
const { ipcRenderer } = require('electron');
let n = 0, ended = 0;
const e = document.getElementById('e');
e.addEventListener('animationend', () => { ended = 1; });
(function f() { n++; requestAnimationFrame(f); })();
setTimeout(() => { e.className = 'go'; }, 300);
setInterval(() => ipcRenderer.send('sample', '${label} ' + n + ' ' + ended + ' ' + (document.hidden ? 1 : 0)), 100);
</script>`;
const make = (label, extra) => {
  const win = new BrowserWindow({ width: 320, height: 240, show: false, webPreferences: Object.assign({ nodeIntegration: true, contextIsolation: false }, extra) });
  win.loadURL('data:text/html,' + encodeURIComponent(page(label)));
  return win;
};
// The windows are made 600 ms after `whenReady`, when GPUI's DirectX device surely exists. GPUI
// makes it on a thread of its own while the app starts (P44), and a window made before it is
// there waits for it, so its page loads a little before the window can draw and its first frames
// come late (`a_hidden_window_made_at_ready_starts_its_frames_soon_after_the_load` pins that
// bound). This test is about the rates after that, so it does not measure the startup.
app.whenReady().then(() => setTimeout(() => {
  const a = make('A', {});
  const b = make('B', { backgroundThrottling: false });
  a.webContents.once('did-finish-load', () => {
    mark('loadedA');
    setTimeout(() => { a.showInactive(); mark('shownA'); }, 3500);
    setTimeout(() => app.exit(0), 5200);
  });
  b.webContents.once('did-finish-load', () => {
    b.showInactive();
    setTimeout(() => { b.hide(); mark('hideB'); }, 300);
  });
}, 600));
";

/// What a page counted: `(ms, frames, animationend, hidden)` for the lines of `label`.
fn labelled(text: &str, label: &str) -> Vec<(u64, u64, u64, u64)> {
    text.lines()
        .filter_map(|line| {
            let mut field = line.split(' ');
            let ms = field.next()?.parse().ok()?;
            (field.next()? == label).then_some(())?;
            let mut number = || field.next()?.parse::<u64>().ok();
            Some((ms, number()?, number()?, number()?))
        })
        .collect()
}

/// The frames per second a page ran between `from` and `to` (ms), and its last row there.
fn rate(rows: &[(u64, u64, u64, u64)], from: u64, to: u64) -> (f64, (u64, u64, u64, u64)) {
    let in_range: Vec<_> = rows
        .iter()
        .filter(|row| (from..=to).contains(&row.0))
        .copied()
        .collect();
    let (first, last) = (
        in_range.first().expect("samples in the range"),
        *in_range.last().expect("samples in the range"),
    );
    let seconds = (last.0 - first.0).max(1) as f64 / 1000.;
    ((last.1 - first.1) as f64 / seconds, last)
}

#[test]
#[ignore = "opens a real window for about 7 seconds"]
fn windows_that_are_not_drawn_still_run_their_visible_pages_frames() {
    let text = run_app("frames-hidden-app", HIDDEN);
    let (loaded, shown, hide) = (
        marked(&text, "loadedA"),
        marked(&text, "shownA"),
        marked(&text, "hideB"),
    );
    let (a, b) = (labelled(&text, "A"), labelled(&text, "B"));
    println!("A {} samples, B {}", a.len(), b.len());
    // Electron 39.8.10 runs a `show: false` window's page at 60 Hz until its first paint (about
    // 300 ms after the load: frames 8 to 20 in its samples), then once a second until it is
    // shown, then at 60 Hz again at once. `document.hidden` is false throughout.
    let first = a
        .iter()
        .filter(|row| row.0 <= loaded + 450)
        .map(|row| row.1)
        .max()
        .expect("samples soon after the load");
    assert!(
        first >= 15,
        "A ran {first} frames before its first paint: {a:?}"
    );
    let (slow, last) = rate(&a, loaded + 800, shown - 100);
    assert!(
        (0.3..=3.).contains(&slow),
        "A ran {slow} frames a second unshown after the first paint: {a:?}"
    );
    assert_eq!(last.2, 1, "A's animation ended before the show: {last:?}");
    assert!(a.iter().all(|row| row.3 == 0), "A's page is visible: {a:?}");
    let (after, _) = rate(&a, shown + 300, shown + 1200);
    assert!(after >= 30., "A ran {after} frames a second shown: {a:?}");
    // A hidden window that does not throttle runs at 60 Hz and its page is not hidden.
    let (hidden, last) = rate(&b, hide + 300, hide + 2000);
    assert!(
        hidden >= 50.,
        "B ran {hidden} frames a second hidden: {b:?}"
    );
    assert_eq!(last.2, 1, "B's animation ended: {last:?}");
    assert!(
        b.iter().all(|row| row.3 == 0),
        "B's page is not hidden: {b:?}"
    );
}

/// A `show: false` window made at once at `whenReady`: the first window waits for GPUI's DirectX
/// device (made on a thread of its own, P44), so its page loads before the window can ask for
/// frames. Electron runs the page's frames from the load; Verve's start 170 to 186 ms after it
/// on the machine of P44 (warm), and 314 to 372 ms in this test right after a fresh test build,
/// when the driver's shader cache is cold (`docs/electron/compat.md`, gap 18). The bound below is
/// 500 ms: it pins that frames start soon after the device exists, not the exact figure, and it
/// leaves room for a slower machine or driver.
const STARTUP: &str = r"
const { app, BrowserWindow, ipcMain } = require('electron');
const fs = require('fs');
const path = require('path');
const out = path.join(__dirname, 'samples.txt');
fs.writeFileSync(out, '');
const t0 = Date.now();
const mark = (what) => fs.appendFileSync(out, (Date.now() - t0) + ' ' + what + '\n');
ipcMain.on('sample', (event, s) => fs.appendFileSync(out, (Date.now() - t0) + ' ' + s + '\n'));
const page = `<div id=e style='width:50px;height:50px;background:#36c'>x</div>
<script>
const { ipcRenderer } = require('electron');
let n = 0;
(function f() { n++; requestAnimationFrame(f); })();
setInterval(() => ipcRenderer.send('sample', 'A ' + n + ' 0 ' + (document.hidden ? 1 : 0)), 50);
</script>`;
app.whenReady().then(() => {
  const a = new BrowserWindow({ width: 320, height: 240, show: false, webPreferences: { nodeIntegration: true, contextIsolation: false } });
  a.loadURL('data:text/html,' + encodeURIComponent(page));
  a.webContents.once('did-finish-load', () => {
    mark('loadedA');
    setTimeout(() => app.exit(0), 1500);
  });
});
";

#[test]
#[ignore = "opens a real window for about 3 seconds"]
fn a_hidden_window_made_at_ready_starts_its_frames_soon_after_the_load() {
    let text = run_app("frames-startup-app", STARTUP);
    let loaded = marked(&text, "loadedA");
    let a = labelled(&text, "A");
    println!("A {} samples, loaded at {loaded}", a.len());
    // The page counts one frame when it first runs; frames are running once it has counted 3.
    let running = a
        .iter()
        .find(|row| row.1 >= 3)
        .expect("the page's frames run");
    assert!(
        running.0 <= loaded + 500,
        "A's frames were running {} ms after its load, not within 500: {a:?}",
        running.0.saturating_sub(loaded)
    );
    // From there it runs at 60 Hz until its first paint (300 ms after its first frame request).
    let (hz, _) = rate(&a, running.0, running.0 + 250);
    assert!(hz >= 40., "A ran {hz} frames a second at the start: {a:?}");
}

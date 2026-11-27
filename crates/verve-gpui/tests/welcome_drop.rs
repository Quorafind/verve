//! A path dropped on the welcome page starts that app in a new process of the `electron` binary
//! (docs P40, 12.2). The page is the real one, on a headless shell that can drop real paths, and
//! the new process is the real binary: what the page shows is what the launcher said. A bad drop
//! makes the new process end at once, so none of this opens a window or a message box.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use verve_dom::ExternalDrag;
use verve_electron::ids::ContentsId;
use verve_electron::launcher::{self, Start, Target};
use verve_electron::{HeadlessOptions, HeadlessShell, Hub};

const TIMEOUT: Duration = Duration::from_secs(60);

/// Evaluates `js` in page `contents` and answers its result as JSON.
fn eval(hub: &Hub, contents: ContentsId, js: &str) -> String {
    let (answer, wait) = mpsc::channel();
    let code = js.to_owned();
    hub.on_renderer(contents, move |guest| {
        let _ = answer.send(guest.eval(&code));
    });
    match wait.recv_timeout(TIMEOUT) {
        Ok(Ok(json)) => json,
        Ok(Err(error)) => panic!("`{js}` threw: {error}"),
        Err(_) => panic!("`{js}` was not answered"),
    }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while Instant::now() < deadline {
        if done() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for {what}");
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("verve-drop-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a scratch folder");
    dir
}

/// Drops `path` on the page and answers what `#note` says once it says more than it did.
fn drop_and_read(
    hub: &Hub,
    shell: &HeadlessShell,
    window: &verve_electron::HeadlessWindow,
    path: &Path,
) -> String {
    let note = "document.getElementById('note').textContent";
    let before = eval(hub, window.contents, note);
    shell.drag_enter(
        window.id,
        ExternalDrag {
            files: vec![path.to_path_buf()],
            ..Default::default()
        },
        50.,
        50.,
    );
    shell.drop_at(window.id, 50., 50.);
    let mut said = String::new();
    until("the page to say what became of the drop", || {
        said = eval(hub, window.contents, note);
        said != before && !said.contains("Starting")
    });
    unjson(&said)
}

/// The text a JSON string holds, for the escapes a path and a message have.
fn unjson(json: &str) -> String {
    let mut text = String::new();
    let mut chars = json.trim_matches('"').chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            text.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => text.push('\n'),
            Some(other) => text.push(other),
            None => {}
        }
    }
    text
}

#[test]
fn a_folder_that_is_no_app_and_a_package_json_that_does_not_parse_are_answered_on_the_page() {
    let (bare, broken) = (scratch("bare"), scratch("broken"));
    std::fs::write(broken.join("package.json"), "{ \"main\": ").expect("a package.json");
    let mut start = Start::development(std::env::temp_dir());
    start.target = Target::DefaultApp;
    let (hub, program) = launcher::boot(start).expect("the default app boots");
    let shell = HeadlessShell::new(&hub, HeadlessOptions::default());
    hub.start(program);
    until("the welcome window", || !shell.windows().is_empty());
    let window = shell.windows().remove(0);
    // The page's script runs with `require` (`electron`'s `webUtils` and `ipcRenderer`), and the
    // main process starts the app: the started process is this crate's binary, not the test
    // executable.
    until("the welcome page's script", || {
        eval(&hub, window.contents, "typeof require === 'function'") == "true"
    });
    let exe = env!("CARGO_BIN_EXE_electron");
    let (set, done) = mpsc::channel();
    let code = format!("process.execPath = {exe:?}; 1");
    hub.to_main(move |guest| {
        let _ = set.send(guest.eval(&code));
    });
    done.recv_timeout(TIMEOUT)
        .expect("the main process answers")
        .expect("execPath is set");

    let said = drop_and_read(&hub, &shell, &window, &bare);
    assert!(
        said.starts_with(&format!(
            "Unable to find Electron app at {}",
            bare.display()
        )),
        "{said}"
    );
    // A `package.json` stands for its folder, and its error is the launcher's: Electron's words.
    let said = drop_and_read(&hub, &shell, &window, &broken.join("package.json"));
    assert!(
        said.starts_with(&format!(
            "Unable to parse {}",
            broken.join("package.json").display()
        )),
        "{said}"
    );
    hub.shutdown(0);
    for dir in [bare, broken] {
        let _ = std::fs::remove_dir_all(dir);
    }
}

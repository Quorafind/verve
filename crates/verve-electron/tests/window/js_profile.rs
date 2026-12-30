//! The JavaScript profiler in an app (P46, `VERVE_JS_PROFILE`): a page whose script spends its time
//! in a hot function leaves `renderer-1-<pid>.folded`, and the function is its hottest frame.

use std::collections::HashMap;
use std::path::PathBuf;

use crate::support::{App, TIMEOUT};
use verve::js_profile::Settings;

/// An app that makes its window when the test says, so that the page's isolate is made after
/// the test has turned the profiler on.
const MAIN: &str = "const { app, BrowserWindow } = require('electron');
app.whenReady().then(() => { globalThis.ready = true; });
globalThis.open = () => {
  const win = new BrowserWindow({ show: false, title: 't' });
  win.loadFile('index.html');
  return 1;
};";

/// A loop calling `hot()` for 200 ms as the page loads, then the title that says it is done.
const PAGE: &str = "<!doctype html><html><head><title>busy</title></head><body><script>
function hot() {
  let s = 0;
  for (let i = 0; i < 20000; i++) s = (s + i * 31) | 0;
  return s;
}
const start = Date.now();
while (Date.now() - start < 200) hot();
document.title = 'done';
</script></body></html>";

#[test]
fn a_page_with_a_hot_function_writes_a_profile_only_with_diagnostics() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("js-profile-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let app = App::launch_script(MAIN, &[("index.html", PAGE)]);
    assert!(
        app.run_until(
            |app| app.eval_main("globalThis.ready === true") == "true",
            TIMEOUT
        ),
        "the app got ready; console: {:?}",
        app.console()
    );
    app.hub.set_js_profile(Some(Settings::new(&dir, 1000)));
    app.eval_main("open()");
    assert!(
        app.window("done").is_some(),
        "the page's script ran; console: {:?}",
        app.console()
    );
    // The page's isolate lives on: its profile is written now, as the app's exit would write it.
    verve::js_profile::flush();
    let file = dir.join(format!("renderer-1-{}.folded", std::process::id()));
    if !cfg!(feature = "diagnostics") {
        assert!(
            !file.exists(),
            "profiling must be inactive without diagnostics"
        );
        return;
    }
    let folded = std::fs::read_to_string(&file)
        .unwrap_or_else(|error| panic!("{}: {error}", file.display()));
    let mut leaves: HashMap<&str, u64> = HashMap::new();
    for line in folded.lines() {
        let (stack, count) = line.rsplit_once(' ').expect("a line is `stack count`");
        let leaf = stack.rsplit(';').next().unwrap_or(stack);
        *leaves.entry(leaf).or_default() += count.parse::<u64>().expect("a count");
    }
    let hottest = leaves
        .iter()
        .max_by_key(|(_, count)| **count)
        .map(|(leaf, _)| *leaf)
        .expect("the page was sampled");
    assert!(hottest.starts_with("hot ("), "{hottest}:\n{folded}");
}

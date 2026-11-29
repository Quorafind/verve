//! The JavaScript profiler (P46, `VERVE_JS_PROFILE`): a runtime sampled while a hot function runs
//! counts most of its self samples in that function and writes them as folded stacks, the time in
//! a native function is the native's own, `verve run` writes its own profile where the variable
//! says, and nothing is sampled or written unless asked — not even when a sample is requested of a
//! runtime with no profile.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use verve::Runtime;
use verve::js_profile::Settings;

const VERVE: &str = env!("CARGO_BIN_EXE_verve");

/// A loop calling `hot()` for 200 ms; the work is in `hot`'s own loop.
const HOT: &str = "function hot() {
  let s = 0;
  for (let i = 0; i < 20000; i++) s = (s + i * 31) | 0;
  return s;
}
const start = Date.now();
let calls = 0;
while (Date.now() - start < 200) { hot(); calls++; }
";

/// A loop calling `reparse()`, whose time is in the native `JSON.parse`, for 200 ms.
const PARSE: &str = r#"const big = '[' + '{"i":1,"s":"xx"},'.repeat(20000) + '{"i":0}]';
function reparse() { return JSON.parse(big).length; }
const start = Date.now();
while (Date.now() - start < 200) reparse();
"#;

/// An empty folder of the test's own, in the tests' temporary folder.
fn fresh_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("js-profile-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a folder for the test");
    dir
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

/// The self samples of each innermost frame of a folded file, and their sum.
fn self_samples(folded: &str) -> (HashMap<String, u64>, u64) {
    let mut leaves = HashMap::new();
    let mut all = 0;
    for line in folded.lines() {
        let (stack, count) = line.rsplit_once(' ').expect("a line is `stack count`");
        let count: u64 = count.parse().expect("a count");
        let leaf = stack.rsplit(';').next().unwrap_or(stack);
        *leaves.entry(leaf.to_owned()).or_default() += count;
        all += count;
    }
    (leaves, all)
}

/// The innermost frame with the most samples in `folded`, which must hold at least `least`.
fn hottest(folded: &str, least: u64) -> String {
    let (leaves, all) = self_samples(folded);
    assert!(all >= least, "only {all} samples:\n{folded}");
    let (leaf, _) = leaves
        .into_iter()
        .max_by_key(|(_, count)| *count)
        .expect("a sample");
    leaf
}

/// Runs the module `source`, as the file `name` in `dir`, in a runtime profiled as `role` into
/// `dir`; answers the runtime, still alive.
fn profiled_run(
    dir: &Path,
    role: &str,
    (name, source): (&str, &str),
    set_up: impl FnOnce(&mut Runtime),
) -> Runtime {
    let mut runtime = Runtime::new();
    set_up(&mut runtime);
    runtime.start_js_profile(&Settings::new(dir, 1000), role);
    runtime
        .load_module(&dir.join(name), source)
        .expect("the script runs");
    runtime
}

#[test]
fn a_hot_function_has_most_of_the_self_samples() {
    let dir = fresh_dir("hot");
    let runtime = profiled_run(&dir, "kernel-hot", ("hot.js", HOT), |_| {});
    let snapshot = runtime.js_profile().expect("the profile was started");
    assert!(snapshot.samples > 0, "{snapshot:?}");
    // Dropping the runtime writes the files.
    drop(runtime);
    let name = format!("kernel-hot-{}", std::process::id());
    let folded = read(&dir.join(format!("{name}.folded")));
    let leaf = hottest(&folded, 20);
    assert!(leaf.starts_with("hot (hot.js:"), "{leaf}:\n{folded}");
    let top = read(&dir.join(format!("{name}.top.txt")));
    assert!(top.starts_with(&format!("{name}: ")), "{top}");
    assert!(top.contains("the most self samples"), "{top}");
    // The header, the list's title, its columns, then its first frame.
    let first_self = top
        .lines()
        .nth(3)
        .expect("the first frame of the self list");
    assert!(first_self.ends_with(&leaf), "{top}");
}

/// Compiled code reaches the safe points too: its loop's back-edges and its calls.
#[cfg(feature = "jit")]
#[test]
fn compiled_hot_code_is_sampled_as_well() {
    let dir = fresh_dir("hot-jit");
    let runtime = profiled_run(&dir, "kernel-jit", ("hot.js", HOT), |runtime| {
        runtime.set_jit_enabled(true);
        runtime.jit_options_mut().threshold = 0;
    });
    assert!(runtime.jit_stats().entries > 0, "the code ran compiled");
    drop(runtime);
    let folded = read(&dir.join(format!("kernel-jit-{}.folded", std::process::id())));
    let leaf = hottest(&folded, 20);
    assert!(leaf.starts_with("hot (hot.js:"), "{leaf}:\n{folded}");
}

/// A sample asked for while a native function runs is taken as it returns, with the native on top.
#[test]
fn the_time_in_a_native_function_is_its_own() {
    let dir = fresh_dir("native");
    drop(profiled_run(
        &dir,
        "kernel-native",
        ("parse.js", PARSE),
        |_| {},
    ));
    let folded = read(&dir.join(format!("kernel-native-{}.folded", std::process::id())));
    let leaf = hottest(&folded, 20);
    assert_eq!(leaf, "parse (native)", "{folded}");
    assert!(
        folded
            .lines()
            .any(|line| line.contains(";reparse (parse.js:") && line.contains(";parse (native) ")),
        "the native is under the function that called it:\n{folded}"
    );
}

#[test]
fn without_a_profile_a_sample_requested_does_nothing() {
    let mut runtime = Runtime::new();
    assert!(runtime.js_profile().is_none(), "off unless started");
    let handle = runtime.context().sample_handle();
    let stop = Arc::new(AtomicBool::new(false));
    let asking = Arc::clone(&stop);
    let asker = std::thread::spawn(move || {
        while !asking.load(Ordering::Relaxed) {
            handle.request();
            std::thread::sleep(Duration::from_millis(1));
        }
    });
    let value = runtime
        .eval(
            "function f(n) { let s = 0; for (let i = 0; i < n; i++) s += i; return s }
             f(300000)",
        )
        .expect("the script runs");
    stop.store(true, Ordering::Relaxed);
    asker.join().expect("the asking thread ends");
    assert_eq!(verve::print(&value), "44999850000");
    assert!(runtime.js_profile().is_none());
    assert!(runtime.context().stop_js_profile().is_none());
}

#[test]
fn verve_run_writes_its_profile_where_the_variable_says() {
    let dir = fresh_dir("run");
    let script = dir.join("hot.js");
    std::fs::write(&script, HOT).expect("the script is written");
    let profiles = dir.join("profiles");
    let child = Command::new(VERVE)
        .arg("run")
        .arg(&script)
        .env("VERVE_JS_PROFILE", &profiles)
        .env_remove("VERVE_JS_PROFILE_HZ")
        .spawn()
        .expect("verve starts");
    let pid = child.id();
    let output = child.wait_with_output().expect("verve ends");
    assert!(output.status.success(), "{output:?}");
    let folded = read(&profiles.join(format!("run-{pid}.folded")));
    let leaf = hottest(&folded, 20);
    assert!(leaf.starts_with("hot (hot.js:"), "{leaf}:\n{folded}");
    assert!(profiles.join(format!("run-{pid}.top.txt")).is_file());
}

/// Empty is unset: nothing is written, not even into the working folder an empty path names.
#[test]
fn verve_run_writes_nothing_without_the_variable() {
    let dir = fresh_dir("off");
    let script = dir.join("hot.js");
    std::fs::write(&script, HOT).expect("the script is written");
    let output = Command::new(VERVE)
        .arg("run")
        .arg(&script)
        .current_dir(&dir)
        .env("VERVE_JS_PROFILE", "")
        .output()
        .expect("verve runs");
    assert!(output.status.success(), "{output:?}");
    let names: Vec<String> = std::fs::read_dir(&dir)
        .expect("the folder is there")
        .map(|entry| {
            entry
                .expect("an entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.ends_with(".folded") || name.ends_with(".top.txt"))
        .collect();
    assert!(names.is_empty(), "{names:?}");
}

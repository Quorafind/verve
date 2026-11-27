//! `electron <args>`: what Electron 39's command line means, and where a packaged app lives.
//!
//! The rules are those of Electron's `default_app/main.ts` and of the Chromium command line it
//! sits on: a switch (`--name[=value]`) is kept, in `process.argv` and in `app.commandLine`,
//! whether or not anything here knows it; the first argument that is not a switch is the app;
//! and an executable with `resources/app.asar` (or `resources/app/`) beside it is a packaged
//! app, which takes every argument as its own. Nothing here touches a window or a thread, so
//! each rule has a test.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use serde_json::Value;
use verve::vfs::{Kind, Overlay};
use verve_asar::{AsarOptions, AsarOverlay, HeaderCheck};

use crate::ElectronOptions;
use crate::fuses::{Fuse, Fuses};
use crate::hub::{Hub, Program};
use crate::integrity;

/// The environment a launch is decided in: `std::env::vars` for a real one, a list for a test.
#[derive(Clone, Debug, Default)]
pub struct Env(BTreeMap<String, String>);

impl Env {
    /// This process's environment.
    pub fn from_process() -> Self {
        Self(std::env::vars().collect())
    }

    /// This process's environment as the fuses of this executable leave it: no
    /// `ELECTRON_RUN_AS_NODE` when `RunAsNode` is off, and no `NODE_OPTIONS` or
    /// `NODE_EXTRA_CA_CERTS` when `EnableNodeOptionsEnvironmentVariable` is (Electron 39.8.10
    /// ignores them then).
    pub fn from_process_under(fuses: &Fuses) -> Self {
        Self::from_process().under(fuses)
    }

    /// The same, as the fuses leave it.
    pub fn under(mut self, fuses: &Fuses) -> Self {
        if !fuses.is_enabled(Fuse::RunAsNode) {
            self.0.remove("ELECTRON_RUN_AS_NODE");
        }
        for name in fuses.ignored_env() {
            self.0.remove(*name);
        }
        self
    }

    /// The same, with `key` set to `value`.
    pub fn with(mut self, key: &str, value: &str) -> Self {
        self.0.insert(key.into(), value.into());
        self
    }

    /// A variable's value.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    /// Whether `key` is on: Electron's `IsEnvSet` reads any value but the empty one as set, so
    /// `ELECTRON_RUN_AS_NODE=0` runs as Node (observed on 39.8.10).
    pub fn is_on(&self, key: &str) -> bool {
        self.get(key).is_some_and(|value| !value.is_empty())
    }
}

/// A Chromium switch: `--name` has an empty value, `--name=value` has `value`.
pub type Switch = (String, String);

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum Launch {
    /// `-v`: print the version and leave.
    Version,
    /// `-a`: print the module ABI and leave.
    Abi,
    /// `-h`: print the usage and leave.
    Help,
    /// `-i`: there is no REPL to open.
    Interactive,
    /// `ELECTRON_RUN_AS_NODE`: this executable is Node, and these are Node's arguments.
    RunAsNode { args: Vec<OsString> },
    /// An app to run.
    Start(Box<Start>),
}

/// An app to run, and the command line it was started with.
#[derive(Debug, PartialEq, Eq)]
pub struct Start {
    /// What to run.
    pub target: Target,
    /// `process.argv` after the executable: every argument, as it was given.
    pub argv: Vec<String>,
    /// The switches among them, in order, for `app.commandLine`.
    pub switches: Vec<Switch>,
    /// Modules `-r` asked to load before the app's entry.
    pub requires: Vec<String>,
    /// `process.resourcesPath`.
    pub resources_path: PathBuf,
    /// The `package.json` of the app: only a folder or a packaged app has one that counts. An
    /// app given as a script is named "Electron", whatever sits beside it.
    pub manifest: Manifest,
}

impl Start {
    /// A development app in `app_path`: what an app is when nothing said how it was started, as
    /// in a test. Its profile directory is in the temporary one, so an app that is only being
    /// tried never makes a folder among the user's.
    pub fn development(app_path: PathBuf) -> Self {
        Self {
            argv: vec![app_path.display().to_string()],
            target: Target::App {
                app_path,
                entry: PathBuf::new(),
            },
            switches: vec![(
                "user-data-dir".into(),
                scratch_profile().display().to_string(),
            )],
            requires: Vec::new(),
            resources_path: packaged_in(&exe_path()).0,
            manifest: Manifest::default(),
        }
    }
}

/// A profile directory in the temporary one, of this call's own: the profile of an app nobody
/// launched, which its Hub removes as the app ends.
fn scratch_profile() -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::env::temp_dir().join(format!("verve-electron-start-{}-{n}", std::process::id()))
}

impl Start {
    /// The profile directory the command line names with `--user-data-dir`, if it does.
    pub fn user_data_dir(&self) -> Option<PathBuf> {
        let (_, value) = self
            .switches
            .iter()
            .rev()
            .find(|(n, _)| n == "user-data-dir")?;
        Some(std::path::absolute(value).unwrap_or_else(|_| PathBuf::from(value)))
    }
}

/// This executable.
pub fn exe_path() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("electron"))
}

/// The app a launch runs.
#[derive(Debug, PartialEq, Eq)]
pub enum Target {
    /// `electron <dir | file.js>`: development, `app_path` being what `app.getAppPath()` says.
    App { app_path: PathBuf, entry: PathBuf },
    /// An app beside the executable: `app_path` is its `app.asar` or `app` folder.
    Packaged { app_path: PathBuf },
    /// `electron <url | file.html>`: the default app, opening a window on it.
    OpenUrl(String),
    /// `electron` alone: the default app's welcome page.
    DefaultApp,
}

/// The usage `-h` prints, after Electron's default app.
pub const USAGE: &str = "\
Electron v39.2.0 - Build cross platform desktop apps with JavaScript, HTML, and CSS
Usage: electron [options] [path]

A path to an Electron app may be specified. It must be one of the following:
  - index.js file.
  - Folder containing a package.json file.
  - Folder containing an index.js file.
  - .html/.htm file.
  - http://, https://, or file:// URL.

Options:
  -i, --interactive     Open a REPL to the main process.
  -r, --require         Module to preload (option can be repeated).
  -v, --version         Print the version.
  -a, --abi             Print the Node ABI version.";

/// What the command line `args` — without the executable's own name — asks for, from the
/// executable `exe`.
///
/// # Errors
///
/// The message Electron shows when the path given is not an app.
pub fn parse(args: Vec<OsString>, exe: &Path, env: &Env) -> Result<Launch, String> {
    if env.is_on("ELECTRON_RUN_AS_NODE") {
        return Ok(Launch::RunAsNode { args });
    }
    let args: Vec<String> = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let (resources_path, packaged) = packaged_in(exe);
    let mut start = Start {
        target: Target::DefaultApp,
        switches: switches_of(&args),
        argv: args,
        requires: Vec::new(),
        resources_path,
        manifest: Manifest::default(),
    };
    if let Some(app_path) = packaged {
        start.target = Target::Packaged { app_path };
        return Ok(Launch::Start(Box::new(start)));
    }
    let mut path = None;
    let mut rest = start.argv.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "-v" | "--version" => return Ok(Launch::Version),
            "-a" | "--abi" => return Ok(Launch::Abi),
            "-h" | "--help" => return Ok(Launch::Help),
            "-i" | "--interactive" => return Ok(Launch::Interactive),
            "-r" | "--require" => start.requires.extend(rest.next().cloned()),
            // `--` and a lone `-` are no path and no flag the default app knows; the app is the
            // first argument after them that is neither (observed: `electron -- app.js` runs it).
            flag if flag.starts_with('-') => {}
            positional => path = path.or(Some(positional.to_owned())),
        }
        if path.is_some() {
            break;
        }
    }
    if let Some(path) = path {
        (start.target, start.manifest) = target_of(&path)?;
    }
    Ok(Launch::Start(Box::new(start)))
}

/// Where a packaged app's resources are, and its `app.asar` or `app` if it has one.
fn packaged_in(exe: &Path) -> (PathBuf, Option<PathBuf>) {
    let dir = exe.parent().unwrap_or(Path::new("."));
    let resources = if cfg!(target_os = "macos") {
        dir.join("../Resources")
    } else {
        dir.join("resources")
    };
    let app = ["app.asar", "app"]
        .iter()
        .map(|name| resources.join(name))
        .find(|path| path.exists());
    (resources, app)
}

/// The switches of a command line: what starts with `-`, up to a `--`, and is not `-r`'s module.
fn switches_of(args: &[String]) -> Vec<Switch> {
    let mut switches = Vec::new();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        if arg == "--" {
            break;
        }
        if arg == "-r" || arg == "--require" {
            rest.next();
        } else if let Some(switch) = arg.strip_prefix("--").or(arg.strip_prefix('-')) {
            let (name, value) = switch.split_once('=').unwrap_or((switch, ""));
            if !name.is_empty() {
                switches.push((name.to_owned(), value.to_owned()));
            }
        }
    }
    switches
}

/// What the welcome page does with a drop (docs P40, 12.2): an `.asar`, an app folder or a
/// `package.json` dropped on it is started as `electron <path>` would start it, in a new process
/// of this executable. Electron 39.8.10's default app has no drop handling; this is Verve's.
///
/// The new process gets a temporary file for its standard error (`VERVE_STDERR_FILE`, which it
/// opens itself), not a pipe: a pipe's reading end goes with this page's process, and every
/// `console.error` the started app made after that would write into a broken pipe. One that fails within a moment shows what it said, or how it ended, on
/// the page; one that lives on ends the welcome window. Files of earlier starts that are a day old
/// are removed as a drop is handled, because a file an app still writes to cannot be removed
/// before. It is the page's own script, so the page has `nodeIntegration`. The text is a `data:`
/// URL's: no percent sign and no number sign.
const WELCOME_SCRIPT: &str = "const { webUtils } = require('electron');
const { spawn } = require('child_process');
const fs = require('fs');
const os = require('os');
const path = require('path');
const note = document.getElementById('note');
const say = (text) => { note.textContent = text; };
const prefix = 'verve-start-';
const tidy = () => {
  for (const name of fs.readdirSync(os.tmpdir())) {
    const old = path.join(os.tmpdir(), name);
    try { if (name.startsWith(prefix) && Date.now() - fs.statSync(old).mtimeMs > 86400000) fs.unlinkSync(old); } catch (error) { /* in use */ }
  }
};
addEventListener('dragover', (event) => event.preventDefault());
addEventListener('drop', (event) => {
  event.preventDefault();
  const file = event.dataTransfer.files[0];
  let target = file ? webUtils.getPathForFile(file) : '';
  if (!target) return say('The dropped item has no path on disk.');
  if (path.basename(target) === 'package.json') target = path.dirname(target);
  say('Starting ' + target + ' ...');
  tidy();
  const log = path.join(os.tmpdir(), prefix + process.pid + '-' + Date.now() + '.log');
  const env = Object.assign({}, process.env, { VERVE_STDERR_FILE: log });
  const child = spawn(process.execPath, [target], { detached: true, stdio: 'ignore', env });
  const said = () => { try { return fs.readFileSync(log, 'utf8').trim(); } catch (error) { return ''; } };
  child.on('error', (error) => say(error.message));
  child.on('exit', (code, signal) => say(said() || 'The app ended with ' + (signal ? 'signal ' + signal : 'code ' + code) + '.'));
  setTimeout(() => {
    if (child.exitCode !== null || child.signalCode !== null) return;
    child.unref();
    window.close();
  }, 1500);
});";

/// The page the default app shows when it is given nothing to open: the versions this build
/// reports and a place to drop an app, as a `data:` URL.
pub fn welcome_page_url() -> String {
    // One line, because a URL has none: the parser drops newlines.
    let script = WELCOME_SCRIPT.replace('\n', " ");
    let html = format!(
        "<!doctype html><html><head><meta charset=utf-8><title>Electron</title></head>\
         <body style=\"font-family:sans-serif;margin:3em\"><h1>Verve</h1>\
         <p>Electron {} &middot; Chromium {} &middot; Node.js {}</p>\
         <p>Run <code>electron path/to/app</code> to start an app, or drop an <code>.asar</code>, \
         an app folder or a <code>package.json</code> here.</p><pre id=note></pre>\
         <script>{script}</script></body></html>",
        verve::ELECTRON_VERSION,
        verve::CHROME_VERSION,
        verve::NODE_VERSION
    );
    format!("data:text/html;charset=utf-8,{html}")
}

/// What the first argument that is not a switch names.
fn target_of(given: &str) -> Result<(Target, Manifest), String> {
    let lower = given.to_ascii_lowercase();
    if ["http:", "https:", "file:"]
        .iter()
        .any(|scheme| lower.starts_with(scheme))
        || lower.ends_with(".html")
        || lower.ends_with(".htm")
    {
        return Ok((Target::OpenUrl(given.to_owned()), Manifest::default()));
    }
    let path = std::path::absolute(given).map_err(|error| format!("{given}: {error}"))?;
    let files = AppFiles::new();
    match files
        .kind(&path)
        .map_err(|reason| not_an_app(&path, &reason))?
    {
        Some(Kind::Dir) => folder_app(&files, path),
        Some(Kind::File) => {
            let app_path = path.parent().map(Path::to_path_buf).unwrap_or_default();
            let target = Target::App {
                app_path,
                entry: path,
            };
            Ok((target, Manifest::default()))
        }
        _ => Err(not_an_app(&path, "no such file or directory")),
    }
}

/// A folder is an app by its `package.json`, or by an `index.js` Node would load. An `.asar`
/// archive and a folder inside one are folders here as they are to Electron's `fs`
/// (observed on 39.8.10: `electron app.asar` and `electron app.asar\sub` run).
fn folder_app(files: &AppFiles, path: PathBuf) -> Result<(Target, Manifest), String> {
    let manifest = files.manifest(&path)?;
    let main = manifest.as_ref().and_then(|m| m.main.as_deref());
    let is_file = |path: &Path| matches!(files.kind(path), Ok(Some(Kind::File)));
    let entry = resolve_with(&path, main.unwrap_or("index.js"), is_file);
    if manifest.is_none() && !is_file(&entry) {
        return Err(not_an_app(&path, "no package.json and no index.js"));
    }
    let target = Target::App {
        app_path: path,
        entry,
    };
    Ok((target, manifest.unwrap_or_default()))
}

/// What the launcher sees of a path: the archives of `verve-asar` laid over the disk, as the
/// app's own `fs` will see them.
struct AppFiles(AsarOverlay);

impl AppFiles {
    fn new() -> Self {
        Self(AsarOverlay::new(AsarOptions::default()))
    }

    /// What `path` is, `None` when there is nothing there.
    ///
    /// # Errors
    ///
    /// The reason an archive on the way cannot be read.
    fn kind(&self, path: &Path) -> Result<Option<Kind>, String> {
        match self.0.stat(path) {
            Some(Ok(meta)) => Ok(Some(meta.kind)),
            Some(Err(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Some(Err(error)) => Err(error.to_string()),
            None => Ok(std::fs::metadata(path)
                .ok()
                .map(|meta| if meta.is_dir() { Kind::Dir } else { Kind::File })),
        }
    }

    /// The `package.json` in `dir`, if there is one: a file that does not parse is the
    /// message Electron's default app shows.
    fn manifest(&self, dir: &Path) -> Result<Option<Manifest>, String> {
        let json = dir.join("package.json");
        if !matches!(self.kind(&json), Ok(Some(Kind::File))) {
            return Ok(None);
        }
        let text = match self.0.read(&json) {
            Some(bytes) => bytes.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()),
            None => std::fs::read_to_string(&json),
        };
        let unable = |reason: String| {
            format!(
                "Unable to parse {}

{reason}",
                json.display()
            )
        };
        let text = text.map_err(|error| unable(error.to_string()))?;
        Manifest::parse(&text).map(Some).map_err(unable)
    }
}

fn not_an_app(path: &Path, reason: &str) -> String {
    format!(
        "Unable to find Electron app at {}\n\n{reason}",
        path.display()
    )
}

/// The file a package's `main` names, by Node's rules: the file itself, then with `.js`, then
/// the folder's `index.js`. A `main` that names nothing is answered as joined, so loading it
/// reports the missing module.
pub fn resolve_main(dir: &Path, main: &str) -> PathBuf {
    resolve_with(dir, main, |path| path.is_file())
}

fn resolve_with(dir: &Path, main: &str, is_file: impl Fn(&Path) -> bool) -> PathBuf {
    let joined = dir.join(main);
    let found = [
        joined.clone(),
        with_suffix(&joined, ".js"),
        joined.join("index.js"),
    ]
    .into_iter()
    .find(|path| is_file(path));
    found.unwrap_or(joined)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// The fields of an app's `package.json` the app object answers from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Manifest {
    /// `name`.
    pub name: Option<String>,
    /// `productName`, which wins over `name`.
    pub product_name: Option<String>,
    /// `version`.
    pub version: Option<String>,
    /// `main`.
    pub main: Option<String>,
}

impl Manifest {
    /// The `package.json` in `dir`, from the disk.
    ///
    /// # Errors
    ///
    /// Why it could not be read or parsed.
    pub fn read(dir: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(dir.join("package.json")).map_err(|e| e.to_string())?;
        Self::parse(&text)
    }

    /// The fields of `package.json`'s text.
    ///
    /// # Errors
    ///
    /// The JSON's own complaint.
    pub fn parse(text: &str) -> Result<Self, String> {
        let json: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let field = |key: &str| json.get(key).and_then(Value::as_str).map(str::to_owned);
        Ok(Self {
            name: field("name"),
            product_name: field("productName"),
            version: field("version"),
            main: field("main"),
        })
    }
}

/// Takes the variables the fuses say are ignored out of this process's environment, as Electron
/// 39.8.10 does, so that `process.env` does not show them.
///
/// # Safety
///
/// No other thread may exist, or read or write the environment, while this runs: changing the
/// environment is not sound beside a thread that reads it. Call it first thing in `main`.
pub unsafe fn forget_ignored_env(fuses: &Fuses) {
    for name in fuses.ignored_env() {
        // SAFETY: the caller promised that nothing else is touching the environment.
        unsafe { std::env::remove_var(name) };
    }
}

/// The variable a process that starts this executable on purpose, the welcome page, sets to a
/// file that is to receive this process's standard error: a pipe would die with the starter, and a
/// started app's output belongs to nobody then.
pub const STDERR_FILE: &str = "VERVE_STDERR_FILE";

/// The file [`STDERR_FILE`] names, taken out of the environment so that what the app starts
/// does not inherit it. It only says where standard error goes; it loads nothing.
///
/// # Safety
///
/// As [`forget_ignored_env`]: no other thread may be using the environment.
pub unsafe fn take_stderr_file() -> Option<PathBuf> {
    let path = std::env::var_os(STDERR_FILE)?;
    // SAFETY: the caller promised that nothing else is touching the environment.
    unsafe { std::env::remove_var(STDERR_FILE) };
    Some(PathBuf::from(path)).filter(|path| !path.as_os_str().is_empty())
}

/// Whether this start takes the console of the process that started it. Electron 39.2.0's
/// `electron_main_win.cc` does at the start of every run, `run_as_node || !IsEnvSet("ELECTRON_NO_ATTACH_CONSOLE")`,
/// and 39.8.10 prints the main process's `console` output to the terminal it was started from
/// unless the variable is set; standard streams that are redirected are left as they are.
pub fn attaches_console(env: &Env) -> bool {
    env.is_on("ELECTRON_RUN_AS_NODE") || !env.is_on("ELECTRON_NO_ATTACH_CONSOLE")
}

/// What Electron 39.8.10's default app shows when the app it was given cannot be loaded
/// (`dialog.showErrorBox('Error launching app', message)`): a task dialog titled `Error`, with
/// `Error launching app` as its main line over the message. A message box has no such line, so it
/// is the first of the text.
pub fn launch_error_box(message: &str) -> (&'static str, String) {
    ("Error", format!("Error launching app\n\n{message}"))
}

/// Shows [`launch_error_box`] and returns when it is closed. Where there is no system box it does
/// nothing.
pub fn show_launch_error(message: &str) {
    let (title, text) = launch_error_box(message);
    crate::os::error_box(title, &text);
}

/// This executable run as Node (`ELECTRON_RUN_AS_NODE`): `args` are Node's, `argv0` the name
/// the executable was started as.
pub fn run_as_node(argv0: OsString, args: Vec<OsString>) -> ExitCode {
    verve::cli::main_node(std::iter::once(argv0).chain(args), |_| Ok(()))
}

/// What an app needs to start: its Hub, told how it was launched and given its `app.asar`, and
/// the program the main process runs first.
///
/// # Errors
///
/// A page of the default app that is not a URL or a file, and what the fuses of this executable
/// refuse: an app that is not `resources/app.asar` under `OnlyLoadAppFromAsar`, an archive under
/// the executable's folder that does not match the integrity record under
/// `EnableEmbeddedAsarIntegrityValidation`. Nothing on the command line or in the environment
/// turns a fuse off.
pub fn boot(start: Start) -> Result<(Arc<Hub>, Program), String> {
    boot_with(start, &Fuses::embedded())
}

/// [`boot`] under the given fuses.
///
/// # Errors
///
/// As [`boot`].
pub fn boot_with(start: Start, fuses: &Fuses) -> Result<(Arc<Hub>, Program), String> {
    let integrity = fuses.is_enabled(Fuse::EnableEmbeddedAsarIntegrityValidation);
    let check = integrity.then(|| integrity::header_check(&exe_path()));
    boot_checked(start, fuses, check)
}

/// [`boot_with`], with the check of archive headers given: `None` when the fuse is off.
fn boot_checked(
    mut start: Start,
    fuses: &Fuses,
    header_check: Option<HeaderCheck>,
) -> Result<(Arc<Hub>, Program), String> {
    only_asar(&start.target, fuses)?;
    let overlay = Arc::new(AsarOverlay::new(AsarOptions {
        validate_integrity: false,
        header_check,
        on_integrity_failure: Some(Arc::new(|failure| {
            // A write that fails has nowhere left to say so.
            let _ = writeln!(std::io::stderr(), "FATAL: {}", failure.message());
            std::process::exit(1);
        })),
        disabled: false,
    }));
    open_app_archive(&overlay, &start.target)?;
    let packed = matches!(start.target, Target::Packaged { .. });
    let app_path = match &start.target {
        Target::App { app_path, .. } | Target::Packaged { app_path } => app_path.clone(),
        _ => PathBuf::from("."),
    };
    let hub = Hub::new(ElectronOptions {
        app_path,
        dark: false,
    });
    hub.set_overlay(overlay);
    start_logging(&hub, &start.switches, fuses);
    if packed {
        crate::log::diag!(
            hub.log(),
            Asar,
            Info,
            "reading the packed app {}",
            hub.options().app_path.display()
        );
    }
    let program = match &start.target {
        Target::App { entry, .. } => Program::Script(entry.clone()),
        Target::Packaged { app_path } => {
            start.manifest = hub
                .read_text(&app_path.join("package.json"))
                .ok()
                .and_then(|text| Manifest::parse(&text).ok())
                .unwrap_or_default();
            Program::Script(packaged_entry(&hub, app_path, &start.manifest))
        }
        Target::OpenUrl(url) => Program::DefaultApp(Some(page_url(url)?)),
        Target::DefaultApp => Program::DefaultApp(None),
    };
    hub.set_launch(start);
    Ok((hub, program))
}

/// The switches that name a debugger or a Chromium log setting Verve has none of. They are kept in
/// `process.argv` and `app.commandLine` like any switch, and each is told once at the start.
const UNSUPPORTED_SWITCHES: [&str; 10] = [
    "inspect",
    "inspect-brk",
    "inspect-port",
    "inspect-publish-uid",
    "remote-debugging-port",
    "remote-debugging-pipe",
    "js-flags",
    "log-level",
    "v",
    "vmodule",
];

/// The switches `EnableNodeCliInspectArguments` governs: Electron 39.8.10 ignores them in silence
/// when the fuse is off.
const INSPECT_SWITCHES: [&str; 4] = [
    "inspect",
    "inspect-brk",
    "inspect-port",
    "inspect-publish-uid",
];

/// The lines to say at the start about switches Verve accepts and cannot honour: one for each
/// name, in the order they were given. The inspector's are not told when the fuse that turns them
/// off is off, because then they are not to be honoured by any build.
pub fn unsupported_switch_warnings(switches: &[Switch], fuses: &Fuses) -> Vec<String> {
    let inspect_off = !fuses.is_enabled(Fuse::EnableNodeCliInspectArguments);
    let mut told: Vec<&str> = Vec::new();
    for (name, _) in switches {
        let name = name.as_str();
        let silent = inspect_off && INSPECT_SWITCHES.contains(&name);
        if UNSUPPORTED_SWITCHES.contains(&name) && !silent && !told.contains(&name) {
            told.push(name);
        }
    }
    let line = |name: &&str| {
        format!(
            "Verve: --{name} is not supported; see VERVE_ELECTRON_LOG and webContents.openDevTools()"
        )
    };
    told.iter().map(line).collect()
}

/// Turns on what `--enable-logging` and `ELECTRON_ENABLE_LOGGING` ask for (a page's console on
/// the terminal), gets a terminal to write to when anything will go there, and says the
/// unsupported switches. Both write to standard error, where Electron's `=file` forms write to a
/// file instead.
fn start_logging(hub: &Hub, switches: &[Switch], fuses: &Fuses) {
    let log = hub.log();
    if switches.iter().any(|(name, _)| name == "enable-logging") {
        log.set_console(true);
    }
    let warnings = unsupported_switch_warnings(switches, fuses);
    if log.writes_anything() || !warnings.is_empty() {
        crate::log::attach_parent_console();
    }
    for line in warnings {
        log.terminal(&line);
    }
}

/// `OnlyLoadAppFromAsar`: the app is `resources/app.asar`, and nothing else is run. Electron
/// 39.8.10 exits with a failure and shows nothing when there is no such archive, a path on the
/// command line included (the default app, which reads it, is not loaded).
fn only_asar(target: &Target, fuses: &Fuses) -> Result<(), String> {
    if !fuses.is_enabled(Fuse::OnlyLoadAppFromAsar) {
        return Ok(());
    }
    match target {
        Target::Packaged { app_path } if app_path.is_file() => Ok(()),
        _ => Err("OnlyLoadAppFromAsar is on and there is no resources/app.asar to load".into()),
    }
}

/// Opens the app's `app.asar` in the overlay the app will read it through, so that an archive the
/// integrity fuse refuses is a failed start and not a later fatal error. It is the same open that
/// the app's reads use: the header that was checked is the one that is read, and a file replaced
/// after this point is not read as the new one. An app folder has no archive to open.
fn open_app_archive(overlay: &AsarOverlay, target: &Target) -> Result<(), String> {
    let Target::Packaged { app_path } = target else {
        return Ok(());
    };
    if !app_path.is_file() {
        return Ok(());
    }
    overlay.open(app_path).map_err(|error| {
        let words = verve_asar::AsarError::of(&error).map_or_else(
            || format!("{}: {error}", app_path.display()),
            |failure| failure.message().to_owned(),
        );
        format!("FATAL: {words}")
    })
}

/// The entry of a packaged app: the `main` of its `package.json`, found in its `app.asar` or
/// `app` folder as in any folder.
fn packaged_entry(hub: &Hub, app_path: &Path, manifest: &Manifest) -> PathBuf {
    let is_file = |path: &Path| match hub.overlay().and_then(|overlay| overlay.stat(path)) {
        Some(Ok(meta)) => meta.kind == verve::vfs::Kind::File,
        _ => path.is_file(),
    };
    resolve_with(
        app_path,
        manifest.main.as_deref().unwrap_or("index.js"),
        is_file,
    )
}

/// The address the default app opens for `electron <url | file.html>`: a URL as it is, a file as
/// the `file:` URL it names.
fn page_url(given: &str) -> Result<String, String> {
    if given.contains("://") || given.starts_with("file:") {
        return Ok(given.to_owned());
    }
    let path = std::path::absolute(given).map_err(|error| format!("{given}: {error}"))?;
    url::Url::from_file_path(&path)
        .map(String::from)
        .map_err(|()| format!("{given} is not a path"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    fn start(list: &[&str], exe: &Path) -> Start {
        match parse(args(list), exe, &Env::default()).expect("a launch") {
            Launch::Start(start) => *start,
            other => panic!("not an app: {other:?}"),
        }
    }

    /// A scratch folder named for the test.
    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("verve-launcher-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("a scratch folder");
        dir
    }

    fn exe_in(dir: &Path) -> PathBuf {
        dir.join("bin").join("electron.exe")
    }

    /// Electron 39.8.10: `IsEnvSet` reads any value but the empty one as set, so
    /// `ELECTRON_RUN_AS_NODE=0` runs as Node.
    #[test]
    fn run_as_node_takes_every_argument_unless_it_is_empty() {
        let on = Env::default().with("ELECTRON_RUN_AS_NODE", "1");
        let launch = parse(args(&["-e", "1"]), Path::new("e.exe"), &on);
        assert_eq!(
            launch,
            Ok(Launch::RunAsNode {
                args: args(&["-e", "1"])
            })
        );
        let zero = Env::default().with("ELECTRON_RUN_AS_NODE", "0");
        let launch = parse(args(&["-e", "1"]), Path::new("e.exe"), &zero);
        assert!(matches!(launch, Ok(Launch::RunAsNode { .. })));
        let empty = Env::default().with("ELECTRON_RUN_AS_NODE", "");
        let launch = parse(args(&["--version"]), Path::new("e.exe"), &empty);
        assert_eq!(launch, Ok(Launch::Version));
    }

    /// Electron 39.8.10 (observed from a console): the main process's output reaches the terminal
    /// unless `ELECTRON_NO_ATTACH_CONSOLE` is set to something, and Node mode always attaches.
    #[test]
    fn the_console_is_attached_unless_electron_is_told_not_to() {
        let none = Env::default();
        assert!(attaches_console(&none));
        assert!(!attaches_console(
            &none.clone().with("ELECTRON_NO_ATTACH_CONSOLE", "1")
        ));
        assert!(!attaches_console(
            &none.clone().with("ELECTRON_NO_ATTACH_CONSOLE", "0")
        ));
        assert!(attaches_console(
            &none.clone().with("ELECTRON_NO_ATTACH_CONSOLE", "")
        ));
        let node = none
            .with("ELECTRON_NO_ATTACH_CONSOLE", "1")
            .with("ELECTRON_RUN_AS_NODE", "1");
        assert!(attaches_console(&node));
    }

    /// Electron 39.8.10 shows `dialog.showErrorBox('Error launching app', message)`.
    #[test]
    fn a_launch_error_is_the_box_electron_shows() {
        let (title, text) = launch_error_box("Unable to find Electron app at x\n\nbecause");
        assert_eq!(title, "Error");
        assert_eq!(
            text,
            "Error launching app\n\nUnable to find Electron app at x\n\nbecause"
        );
    }

    #[test]
    fn the_flags_of_the_default_app_are_answered() {
        for (flag, want) in [
            ("-v", Launch::Version),
            ("--version", Launch::Version),
            ("-a", Launch::Abi),
            ("--abi", Launch::Abi),
            ("-h", Launch::Help),
            ("--help", Launch::Help),
            ("-i", Launch::Interactive),
            ("--interactive", Launch::Interactive),
        ] {
            let launch = parse(args(&[flag]), Path::new("e.exe"), &Env::default());
            assert_eq!(launch, Ok(want), "{flag}");
        }
    }

    #[test]
    fn no_arguments_is_the_default_app() {
        let start = start(&[], Path::new("nowhere/electron.exe"));
        assert_eq!(start.target, Target::DefaultApp);
        assert!(start.argv.is_empty() && start.switches.is_empty());
    }

    #[test]
    fn a_folder_runs_the_main_of_its_package_json() {
        let dir = scratch("folder");
        std::fs::write(
            dir.join("package.json"),
            r#"{"name":"a","main":"lib/start"}"#,
        )
        .unwrap();
        std::fs::create_dir(dir.join("lib")).unwrap();
        std::fs::write(dir.join("lib/start.js"), "").unwrap();
        let given = dir.to_string_lossy().into_owned();
        let start = start(&[&given, "one"], Path::new("e.exe"));
        assert_eq!(
            start.target,
            Target::App {
                app_path: dir.clone(),
                entry: dir.join("lib/start.js")
            }
        );
        assert_eq!(start.argv, [given, "one".to_owned()]);
    }

    #[test]
    fn a_folder_without_main_runs_its_index() {
        let dir = scratch("index");
        std::fs::write(dir.join("package.json"), "{}").unwrap();
        let given = dir.to_string_lossy().into_owned();
        let Target::App { entry, .. } = start(&[&given], Path::new("e.exe")).target else {
            panic!("an app");
        };
        assert_eq!(entry, dir.join("index.js"));
    }

    /// Electron 39.8.10: a folder with an `index.js` and no `package.json` runs, named "Electron";
    /// a folder with neither is no app.
    #[test]
    fn a_folder_with_only_an_index_runs_and_one_with_nothing_is_no_app() {
        let dir = scratch("only-index");
        std::fs::write(dir.join("index.js"), "").unwrap();
        let given = dir.to_string_lossy().into_owned();
        let started = start(&[&given], Path::new("e.exe"));
        assert_eq!(
            started.target,
            Target::App {
                app_path: dir.clone(),
                entry: dir.join("index.js")
            }
        );
        assert_eq!(started.manifest, Manifest::default());
        let bare = scratch("bare");
        let given = bare.to_string_lossy().into_owned();
        let error = parse(args(&[&given]), Path::new("e.exe"), &Env::default()).unwrap_err();
        assert!(
            error.starts_with("Unable to find Electron app at "),
            "{error}"
        );
    }

    /// Electron 39.8.10: an app given as a script is "Electron" whatever package.json is beside it.
    #[test]
    fn a_script_does_not_take_its_name_from_the_package_json_beside_it() {
        let dir = scratch("beside");
        std::fs::write(dir.join("package.json"), r#"{"name":"beside"}"#).unwrap();
        std::fs::write(dir.join("m.js"), "").unwrap();
        let given = dir.join("m.js").to_string_lossy().into_owned();
        assert_eq!(
            start(&[&given], Path::new("e.exe")).manifest,
            Manifest::default()
        );
        let folder = dir.to_string_lossy().into_owned();
        let named = start(&[&folder], Path::new("e.exe")).manifest;
        assert_eq!(named.name.as_deref(), Some("beside"));
    }

    #[test]
    fn a_script_is_the_entry_and_its_folder_is_the_app() {
        let dir = scratch("script");
        let script = dir.join("main.mjs");
        std::fs::write(&script, "").unwrap();
        let given = script.to_string_lossy().into_owned();
        let start = start(&[&given], Path::new("e.exe"));
        assert_eq!(
            start.target,
            Target::App {
                app_path: dir,
                entry: script
            }
        );
    }

    #[test]
    fn a_missing_path_is_no_app() {
        let error = parse(
            args(&["no-such-app-anywhere"]),
            Path::new("e.exe"),
            &Env::default(),
        );
        assert!(
            error
                .unwrap_err()
                .starts_with("Unable to find Electron app at ")
        );
    }

    /// Electron 39.8.10: `electron app.asar` runs the archive as a folder, with `main` from the
    /// `package.json` inside it, and `app.getAppPath()` is the archive.
    #[test]
    fn an_asar_runs_as_a_folder_with_the_main_of_its_package_json() {
        let dir = scratch("asar-app");
        let asar = dir.join("app.asar");
        let files = [
            (
                "package.json",
                r#"{"name":"packed","version":"2.0.0","main":"lib/start.js"}"#,
            ),
            ("lib/start.js", "1"),
        ];
        pack_asar(&asar, &files);
        let launch = start(&[asar.to_str().expect("a path")], &exe_in(&dir));
        let Target::App { app_path, entry } = &launch.target else {
            panic!("not an app: {:?}", launch.target);
        };
        assert_eq!(app_path, &asar);
        assert_eq!(entry, &asar.join("lib").join("start.js"));
        assert_eq!(launch.manifest.name.as_deref(), Some("packed"));
        assert_eq!(launch.manifest.version.as_deref(), Some("2.0.0"));
    }

    /// Electron 39.8.10: `electron app.asar\sub` runs the folder inside the archive.
    #[test]
    fn a_folder_inside_an_asar_runs_with_its_own_package_json() {
        let dir = scratch("asar-inside");
        let asar = dir.join("app.asar");
        let files = [
            ("package.json", r#"{"main":"top.js"}"#),
            ("top.js", "1"),
            ("sub/package.json", r#"{"main":"x"}"#),
            ("sub/x.js", "1"),
        ];
        pack_asar(&asar, &files);
        let inside = asar.join("sub");
        let launch = start(&[inside.to_str().expect("a path")], &exe_in(&dir));
        let Target::App { app_path, entry } = &launch.target else {
            panic!("not an app: {:?}", launch.target);
        };
        assert_eq!(app_path, &inside);
        assert_eq!(entry, &inside.join("x.js"));
    }

    /// Electron 39.8.10: an archive with no `package.json`, or none with a `main`, runs its
    /// `index.js`.
    #[test]
    fn an_asar_without_a_main_runs_its_index() {
        let dir = scratch("asar-index");
        let (bare, nameless) = (dir.join("bare.asar"), dir.join("nameless.asar"));
        pack_asar(&bare, &[("index.js", "1")]);
        pack_asar(
            &nameless,
            &[("package.json", r#"{"name":"n"}"#), ("index.js", "1")],
        );
        for asar in [bare, nameless] {
            let launch = start(&[asar.to_str().expect("a path")], &exe_in(&dir));
            let Target::App { entry, .. } = &launch.target else {
                panic!("not an app: {:?}", launch.target);
            };
            assert_eq!(entry, &asar.join("index.js"));
        }
    }

    /// Electron's default app: `Unable to parse <package.json>` and an exit with 1, for a folder
    /// and an archive alike.
    #[test]
    fn a_package_json_that_does_not_parse_is_refused() {
        let dir = scratch("bad-package-json");
        let asar = dir.join("bad.asar");
        pack_asar(&asar, &[("package.json", "{bad"), ("index.js", "1")]);
        let folder = dir.join("folder");
        std::fs::create_dir_all(&folder).expect("a folder");
        std::fs::write(folder.join("package.json"), "{bad").expect("a file");
        std::fs::write(folder.join("index.js"), "1").expect("a file");
        for given in [asar, folder] {
            let error = parse(
                args(&[given.to_str().expect("a path")]),
                &exe_in(&dir),
                &Env::default(),
            )
            .expect_err("a refusal");
            let package_json = given.join("package.json");
            assert!(
                error.starts_with(&format!("Unable to parse {}", package_json.display())),
                "{error}"
            );
        }
    }

    /// The welcome page is a `data:` URL, which has no newline and gives `%` and `#` a meaning.
    #[test]
    fn the_welcome_page_carries_its_drop_script_in_a_data_url() {
        let url = welcome_page_url();
        let page = url
            .strip_prefix("data:text/html;charset=utf-8,")
            .expect("a data URL");
        assert!(!page.contains(['%', '#', '\n']), "{page}");
        assert!(page.contains("webUtils.getPathForFile(file)"));
        assert!(page.contains("spawn(process.execPath, [target]"));
        // The started app's standard error is a file, which outlives this page; a pipe does not.
        assert!(page.contains("VERVE_STDERR_FILE: log"), "{page}");
        assert!(!page.contains("'pipe'"), "{page}");
    }

    #[test]
    fn a_missing_asar_is_no_app() {
        let dir = scratch("missing-asar");
        let given = dir.join("missing.asar");
        let error = parse(
            args(&[given.to_str().expect("a path")]),
            &exe_in(&dir),
            &Env::default(),
        )
        .expect_err("a refusal");
        assert!(
            error.starts_with("Unable to find Electron app at "),
            "{error}"
        );
    }

    /// A file called `.asar` that is no archive is a file, as it is to Electron's `fs`: it is the
    /// script.
    #[test]
    fn a_file_called_asar_that_is_no_archive_is_a_script() {
        let dir = scratch("fake-asar");
        let fake = dir.join("fake.asar");
        std::fs::write(&fake, "console.log(1)").expect("a file");
        let launch = start(&[fake.to_str().expect("a path")], &exe_in(&dir));
        assert!(matches!(&launch.target, Target::App { entry, .. } if entry == &fake));
    }

    #[test]
    fn urls_and_html_files_open_in_the_default_app() {
        for given in [
            "https://example.com/",
            "HTTP://a",
            "file:///x/y.html",
            "page.html",
            "p.HTM",
        ] {
            let start = start(&[given], Path::new("e.exe"));
            assert_eq!(start.target, Target::OpenUrl(given.to_owned()), "{given}");
        }
    }

    #[test]
    fn switches_are_kept_and_not_taken_for_the_app() {
        let dir = scratch("switches");
        let script = dir.join("m.js");
        std::fs::write(&script, "").unwrap();
        let given = script.to_string_lossy().into_owned();
        let start = start(
            &[
                "--inspect=9229",
                "--no-sandbox",
                "-r",
                "./pre.js",
                &given,
                "--lang=de",
                "x",
                "--",
                "--y",
            ],
            Path::new("e.exe"),
        );
        assert!(matches!(start.target, Target::App { .. }));
        assert_eq!(start.requires, ["./pre.js"]);
        let switches: Vec<_> = start
            .switches
            .iter()
            .map(|(n, v)| (n.as_str(), v.as_str()))
            .collect();
        assert_eq!(
            switches,
            [("inspect", "9229"), ("no-sandbox", ""), ("lang", "de")]
        );
        assert_eq!(start.argv.last().map(String::as_str), Some("--y"));
        assert_eq!(start.argv.len(), 9);
    }

    #[test]
    fn each_unsupported_debugging_switch_is_told_once() {
        let switch = |name: &str, value: &str| (name.to_owned(), value.to_owned());
        let given = [
            switch("inspect", "9229"),
            switch("no-sandbox", ""),
            switch("js-flags", "--max-old-space-size=100"),
            switch("inspect", "9230"),
            switch("enable-logging", ""),
        ];
        assert_eq!(
            unsupported_switch_warnings(&given, &Fuses::from_wire(b"")),
            [
                "Verve: --inspect is not supported; see VERVE_ELECTRON_LOG and webContents.openDevTools()",
                "Verve: --js-flags is not supported; see VERVE_ELECTRON_LOG and webContents.openDevTools()",
            ]
        );
        let logging = [switch("enable-logging", "")];
        assert!(unsupported_switch_warnings(&logging, &Fuses::from_wire(b"")).is_empty());
    }

    /// Electron 39.8.10 with the fuse off: `--inspect=0` is ignored, with no error and no listener.
    #[test]
    fn the_inspector_switches_are_not_told_when_their_fuse_is_off() {
        let switch = |name: &str| (name.to_owned(), String::new());
        let given = [switch("inspect"), switch("inspect-brk"), switch("js-flags")];
        let off = Fuses::from_wire(b"10100001");
        assert_eq!(
            unsupported_switch_warnings(&given, &off),
            [
                "Verve: --js-flags is not supported; see VERVE_ELECTRON_LOG and webContents.openDevTools()"
            ]
        );
    }

    /// Electron 39.8.10 with `RunAsNode` off: `ELECTRON_RUN_AS_NODE=1` starts the app as usual.
    #[test]
    fn run_as_node_is_ignored_when_its_fuse_is_off() {
        let env = Env::default().with("ELECTRON_RUN_AS_NODE", "1");
        let off = Fuses::from_wire(b"00110001");
        let launch = parse(args(&["-v"]), Path::new("e.exe"), &env.clone().under(&off));
        assert_eq!(launch, Ok(Launch::Version));
        let on = Fuses::from_wire(b"10110001");
        let launch = parse(args(&["-v"]), Path::new("e.exe"), &env.under(&on));
        assert!(matches!(launch, Ok(Launch::RunAsNode { .. })));
    }

    /// Electron 39.8.10 with the fuse off: `NODE_OPTIONS` and `NODE_EXTRA_CA_CERTS` are gone from
    /// `process.env`.
    #[test]
    fn node_options_leave_the_environment_when_their_fuse_is_off() {
        let env = Env::default()
            .with("NODE_OPTIONS", "--require x")
            .with("NODE_EXTRA_CA_CERTS", "x.pem")
            .with("PATH", "p");
        let left = env.clone().under(&Fuses::from_wire(b"10010001"));
        assert_eq!(left.get("NODE_OPTIONS"), None);
        assert_eq!(left.get("NODE_EXTRA_CA_CERTS"), None);
        assert_eq!(left.get("PATH"), Some("p"));
        let kept = env.under(&Fuses::from_wire(b"10110001"));
        assert_eq!(kept.get("NODE_OPTIONS"), Some("--require x"));
    }

    /// Electron 39.8.10 with `OnlyLoadAppFromAsar` on and no `app.asar`: it exits, with `electron.exe`
    /// alone and with a path alike.
    #[test]
    fn only_load_app_from_asar_wants_an_archive_beside_the_executable() {
        let dir = scratch("only-asar");
        let on = Fuses::from_wire(b"10110101");
        let off = Fuses::from_wire(b"10110001");
        let asar = dir.join("app.asar");
        std::fs::write(&asar, b"x").expect("an archive");
        let packed = Target::Packaged { app_path: asar };
        let folder = Target::Packaged {
            app_path: dir.clone(),
        };
        assert!(only_asar(&packed, &on).is_ok());
        assert!(only_asar(&folder, &on).is_err());
        assert!(only_asar(&Target::DefaultApp, &on).is_err());
        let app = Target::App {
            app_path: dir.clone(),
            entry: dir.join("main.js"),
        };
        assert!(only_asar(&app, &on).is_err());
        assert!(only_asar(&folder, &off).is_ok());
        assert!(only_asar(&Target::DefaultApp, &off).is_ok());
    }

    /// An archive of `files` (a `/`-separated name and its text) at `path`: the 8-byte size pickle,
    /// the header's own pickle, then the files. No digests, which the launcher does not check.
    fn pack_asar(path: &Path, files: &[(&str, &str)]) {
        let mut root = serde_json::json!({ "files": {} });
        let mut body: Vec<u8> = Vec::new();
        for (name, text) in files {
            let mut folder = &mut root;
            let parts: Vec<&str> = name.split('/').collect();
            for part in &parts[..parts.len() - 1] {
                folder = &mut folder["files"][*part];
                if folder.get("files").is_none() {
                    folder["files"] = serde_json::json!({});
                }
            }
            let record =
                serde_json::json!({ "size": text.len(), "offset": body.len().to_string() });
            folder["files"][parts[parts.len() - 1]] = record;
            body.extend(text.as_bytes());
        }
        let json = root.to_string();
        let padded = json.len().div_ceil(4) * 4;
        let mut bytes = Vec::new();
        bytes.extend(4_u32.to_le_bytes());
        bytes.extend(((8 + padded) as u32).to_le_bytes());
        bytes.extend(((4 + padded) as u32).to_le_bytes());
        bytes.extend((json.len() as u32).to_le_bytes());
        bytes.extend(json.as_bytes());
        bytes.resize(16 + padded, 0);
        bytes.extend(body);
        std::fs::write(path, bytes).expect("an archive");
    }

    /// The relative path the record of `asar` would have, as a packager writes it.
    fn record_for(file: &str, asar: &Path) -> integrity::Record {
        let hash = verve_asar::Archive::open(asar, &AsarOptions::default())
            .expect("an archive")
            .header_hash()
            .to_owned();
        integrity::Record::new(file, "SHA256", &hash)
    }

    /// A packaged app `resources/app.asar` below a folder, and the start that runs it.
    fn packaged_start(name: &str) -> (Start, PathBuf, PathBuf) {
        let dir = scratch(name);
        let asar = dir.join("resources").join("app.asar");
        std::fs::create_dir_all(asar.parent().expect("a folder")).expect("a folder");
        pack_asar(
            &asar,
            &[("package.json", r#"{"main":"m.js"}"#), ("m.js", "")],
        );
        let mut start = Start::development(dir.clone());
        start.resources_path = dir.join("resources");
        start.target = Target::Packaged {
            app_path: asar.clone(),
        };
        (start, dir.join("electron.exe"), asar)
    }

    const FUSES_ON: &[u8] = b"10111101";

    /// Electron 39.8.10 with the fuse on and no `ELECTRONASAR` resource: `FindResource failed`, a
    /// fatal error.
    #[test]
    #[cfg(any(windows, target_os = "macos"))]
    fn an_executable_without_an_integrity_record_is_refused_under_the_integrity_fuse() {
        let (start, exe, _) = packaged_start("no-record");
        let none = integrity::header_check_with(&exe, || Err("FindResource failed.".to_owned()));
        let Err(error) = boot_checked(start, &Fuses::from_wire(FUSES_ON), Some(none)) else {
            panic!("an app without a record was booted");
        };
        assert_eq!(error, "FATAL: FindResource failed.");
    }

    /// The switch that used to turn the check off is gone: with it on the command line, an
    /// archive whose header does not match its record is still refused.
    #[test]
    #[cfg(any(windows, target_os = "macos"))]
    fn a_tampered_archive_is_refused_with_or_without_the_old_skip_switch() {
        for given in [false, true] {
            let (mut start, exe, _) = packaged_start(&format!("tampered-{given}"));
            if given {
                let switch = ("verve-skip-asar-integrity".to_owned(), String::new());
                start.switches.push(switch);
            }
            let record = integrity::Record::new("resources\\app.asar", "SHA256", &"0".repeat(64));
            let check = integrity::header_check_with(&exe, move || Ok(vec![record.clone()]));
            let Err(error) = boot_checked(start, &Fuses::from_wire(FUSES_ON), Some(check)) else {
                panic!("a tampered archive was booted");
            };
            assert!(
                error.starts_with("FATAL: Integrity check failed for asar archive ("),
                "{error}"
            );
        }
    }

    /// The archive that is opened to be checked is the one the overlay then reads: the overlay
    /// holds one open, and a record that matches it lets it through.
    #[test]
    #[cfg(any(windows, target_os = "macos"))]
    fn an_archive_with_its_record_opens_in_the_overlay_that_reads_it() {
        let (start, exe, asar) = packaged_start("matching");
        let record = record_for("resources\\app.asar", &asar);
        let overlay = AsarOverlay::new(AsarOptions {
            header_check: Some(integrity::header_check_with(&exe, move || {
                Ok(vec![record.clone()])
            })),
            ..AsarOptions::default()
        });
        assert_eq!(open_app_archive(&overlay, &start.target), Ok(()));
        let text = overlay
            .read(&asar.join("package.json"))
            .expect("in the archive");
        assert_eq!(text.expect("read").as_ref(), br#"{"main":"m.js"}"#);
    }

    /// An app folder has no header to hash.
    #[test]
    fn an_app_folder_is_not_opened_as_an_archive() {
        let dir = scratch("app-folder");
        let overlay = AsarOverlay::new(AsarOptions::default());
        let target = Target::Packaged { app_path: dir };
        assert_eq!(open_app_archive(&overlay, &target), Ok(()));
    }

    #[test]
    fn booting_under_only_load_app_from_asar_refuses_an_app_that_is_a_folder() {
        let dir = scratch("boot-only-asar");
        let start = Start::development(dir);
        let on = Fuses::from_wire(b"10110101");
        let Err(error) = boot_with(start, &on) else {
            panic!("a folder app was booted under OnlyLoadAppFromAsar");
        };
        assert!(error.contains("OnlyLoadAppFromAsar"), "{error}");
    }

    /// Electron 39.8.10: `electron -- --version` prints the version and `electron -- app.js` runs
    /// the app: `--` and a lone `-` are skipped, not obeyed.
    #[test]
    fn a_double_dash_and_a_lone_dash_are_skipped() {
        let version = parse(
            args(&["--", "--version"]),
            Path::new("e.exe"),
            &Env::default(),
        );
        assert_eq!(version, Ok(Launch::Version));
        let dir = scratch("dashes");
        std::fs::write(dir.join("m.js"), "").unwrap();
        let given = dir.join("m.js").to_string_lossy().into_owned();
        let started = start(&["-", "--", &given], Path::new("e.exe"));
        assert!(matches!(started.target, Target::App { .. }));
    }

    /// Electron 39.8.10: `-r` with no module starts the default app.
    #[test]
    fn a_require_flag_without_a_module_is_ignored() {
        let started = start(&["-r"], Path::new("e.exe"));
        assert_eq!(started.target, Target::DefaultApp);
        assert!(started.requires.is_empty());
    }

    #[test]
    fn an_app_beside_the_executable_takes_every_argument() {
        let dir = scratch("packaged");
        let exe = exe_in(&dir);
        std::fs::create_dir_all(dir.join("bin/resources/app")).unwrap();
        let start = start(&["--version", "file.txt", "--lang=fr"], &exe);
        assert_eq!(
            start.target,
            Target::Packaged {
                app_path: dir.join("bin/resources/app")
            }
        );
        assert_eq!(start.argv, ["--version", "file.txt", "--lang=fr"]);
        assert_eq!(
            start.switches,
            [
                ("version".to_owned(), String::new()),
                ("lang".to_owned(), "fr".to_owned())
            ]
        );
        assert_eq!(start.resources_path, dir.join("bin/resources"));
    }

    #[test]
    fn app_asar_is_found_before_an_app_folder() {
        let dir = scratch("asar");
        let exe = exe_in(&dir);
        std::fs::create_dir_all(dir.join("bin/resources/app")).unwrap();
        std::fs::write(dir.join("bin/resources/app.asar"), "").unwrap();
        let Target::Packaged { app_path } = start(&[], &exe).target else {
            panic!("packaged");
        };
        assert_eq!(app_path, dir.join("bin/resources/app.asar"));
    }

    #[test]
    fn a_manifest_reads_the_fields_the_app_answers_from() {
        let manifest = Manifest::parse(
            r#"{"name":"n","productName":"P N","version":"1.2.3","main":"m.js","x":1}"#,
        );
        assert_eq!(
            manifest,
            Ok(Manifest {
                name: Some("n".into()),
                product_name: Some("P N".into()),
                version: Some("1.2.3".into()),
                main: Some("m.js".into()),
            })
        );
        assert!(Manifest::parse("{").is_err());
    }

    #[test]
    fn the_abi_the_launcher_prints_is_the_one_process_reports() {
        assert_eq!(verve::MODULES_VERSION, "140");
        assert!(USAGE.starts_with(&format!("Electron v{}", verve::ELECTRON_VERSION)));
    }
}

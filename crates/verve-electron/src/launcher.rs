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
        // `Contents/Resources`, as Electron's `process.resourcesPath` is: a path with `MacOS/..` in
        // it is a second spelling of the same archive.
        dir.parent().unwrap_or(dir).join("Resources")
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
/// `package.json` dropped on it is handed to the main process, which starts it as `electron <path>`
/// would, in a new process of this executable ([`WELCOME_MAIN_SCRIPT`]). Electron 39.8.10's
/// default app has no drop handling; this is Verve's. A page cannot start programs
/// (`child_process` is not there for a page's realm), so the page only asks, over IPC, and shows
/// the answer: what the new process said, or how it ended, if it failed within a moment, and
/// nothing, with the window closed, if it lived on. The page has `nodeIntegration` for `webUtils`
/// and `ipcRenderer`, and only this page does. The text is a `data:` URL's: no percent sign and no
/// number sign.
const WELCOME_SCRIPT: &str = "const { webUtils, ipcRenderer } = require('electron');
const note = document.getElementById('note');
const say = (text) => { note.textContent = text; };
addEventListener('dragover', (event) => event.preventDefault());
addEventListener('drop', (event) => {
  event.preventDefault();
  const file = event.dataTransfer.files[0];
  const target = file ? webUtils.getPathForFile(file) : '';
  if (!target) return say('The dropped item has no path on disk.');
  say('Starting ' + target + ' ...');
  ipcRenderer.invoke('verve:start-app', target).then(
    (answer) => { if (answer && answer.error) say(answer.error); else window.close(); },
    (error) => say(String(error && error.message)));
});";

/// The main process's half of the welcome page's drop: the one handler of `verve:start-app`. Only a
/// page with `nodeIntegration` can send to it, and only the welcome page has that (a page's URL is
/// not told to the main process for a `data:` page, so it cannot be asked). It takes an absolute
/// path that is a string, and
/// starts `process.execPath` on it, as `electron <path>` would (a `package.json` stands for its
/// folder). The new process gets a file for its standard error, which this makes empty and the
/// process opens only if it is this one's child (`VERVE_STDERR_FILE`, docs P40, 12.2), not a pipe:
/// a pipe's reading end goes with this process, and every `console.error` the started app made after
/// that would write into a broken pipe. The answer is `{ error }` with what the new process said, or
/// how it ended, if it ended within a moment, and `{ started: true }` otherwise. Files of earlier
/// starts that are a day old are removed as a drop is handled: a file an app still writes to
/// cannot be removed before.
const WELCOME_MAIN_SCRIPT: &str = "const { ipcMain } = require('electron');
const { spawn } = require('child_process');
const fs = require('fs');
const os = require('os');
const path = require('path');
const prefix = 'verve-start-';
const tidy = () => {
  for (const name of fs.readdirSync(os.tmpdir())) {
    const old = path.join(os.tmpdir(), name);
    try { if (name.startsWith(prefix) && Date.now() - fs.statSync(old).mtimeMs > 86400000) fs.unlinkSync(old); } catch (error) { /* in use */ }
  }
};
ipcMain.handle('verve:start-app', (event, dropped) => new Promise((resolve) => {
  if (typeof dropped !== 'string' || dropped === '' || dropped.includes('\0') || !path.isAbsolute(dropped)) {
    return resolve({ error: 'The dropped item has no path on disk.' });
  }
  const target = path.basename(dropped) === 'package.json' ? path.dirname(dropped) : dropped;
  tidy();
  const log = path.join(os.tmpdir(), prefix + process.pid + '-' + Date.now() + '.log');
  try { fs.writeFileSync(log, '', { flag: 'wx', mode: 384 }); } catch (error) { return resolve({ error: error.message }); }
  const env = Object.assign({}, process.env, { VERVE_STDERR_FILE: log });
  const child = spawn(process.execPath, [target], { detached: true, stdio: 'ignore', env });
  const said = () => { try { return fs.readFileSync(log, 'utf8').trim(); } catch (error) { return ''; } };
  child.on('error', (error) => resolve({ error: error.message }));
  child.on('exit', (code, signal) => resolve({ error: said() || 'The app ended with ' + (signal ? 'signal ' + signal : 'code ' + code) + '.' }));
  setTimeout(() => {
    if (child.exitCode !== null || child.signalCode !== null) return;
    child.unref();
    resolve({ started: true });
  }, 1500);
}));";

/// The script the main process runs for the welcome page, and the name it is run under.
pub fn welcome_main_script() -> (PathBuf, &'static str) {
    let dir = exe_path()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    (dir.join("verve-welcome.cjs"), WELCOME_MAIN_SCRIPT)
}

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

/// The variable the welcome page sets, for the process it starts, to a file it has made for that
/// process's standard error: a pipe would die with the page, and a started app's output belongs to
/// nobody then. Only [`is_page_stderr_file`] files are used.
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

/// Whether `path` is a file the welcome page made for this process: in `temp`, named
/// `verve-start-<pid>-<time>.log` with the `<pid>` of this process's parent, which is the page. The
/// page puts its own pid in the name, so a variable set by anything else (the registry's
/// `Environment` key, a shortcut, a parent that is not the page) is not honoured: it would make an
/// elevated app write into a file of the attacker's choosing. [`crate::log::redirect_stderr`] then
/// takes only an existing, empty, plain file.
pub fn is_page_stderr_file(path: &Path, temp: &Path, parent: Option<u32>) -> bool {
    let canonical = |path: &Path| std::fs::canonicalize(path).ok();
    let in_temp = match (path.parent().and_then(canonical), canonical(temp)) {
        (Some(folder), Some(temp)) => folder == temp,
        _ => false,
    };
    let numbers = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("verve-start-")?.strip_suffix(".log"))
        .and_then(|rest| rest.split_once('-'));
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    match numbers {
        Some((pid, time)) if digits(pid) && digits(time) => {
            in_temp && parent.is_some() && pid.parse::<u32>().ok() == parent
        }
        _ => false,
    }
}

/// The process id of this process's parent, if the system says.
pub fn parent_pid() -> Option<u32> {
    #[cfg(unix)]
    {
        // SAFETY: `getppid` takes nothing and cannot fail.
        u32::try_from(unsafe { libc::getppid() }).ok()
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        };
        let me = std::process::id();
        // SAFETY: the snapshot is this call's own and is closed; the entry is sized as the API asks.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                return None;
            }
            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
            let mut parent = None;
            let mut more = Process32FirstW(snapshot, &mut entry);
            while more != 0 {
                if entry.th32ProcessID == me {
                    parent = Some(entry.th32ParentProcessID);
                    break;
                }
                more = Process32NextW(snapshot, &mut entry);
            }
            CloseHandle(snapshot);
            parent
        }
    }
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
    boot_checked(start, fuses, archive_check(fuses))
}

fn archive_check(fuses: &Fuses) -> Option<HeaderCheck> {
    fuses
        .is_enabled(Fuse::EnableEmbeddedAsarIntegrityValidation)
        .then(|| integrity::header_check(&exe_path()))
}

/// 渲染进程独立检查打包程序的熔丝与 ASAR，不重跑应用入口或主进程日志初始化。
#[cfg(feature = "renderer-process")]
pub(crate) fn renderer_hub(target: &Target, dark: bool) -> Result<Arc<Hub>, String> {
    let fuses = Fuses::embedded();
    app_hub(target, dark, &fuses, archive_check(&fuses))
}

fn app_hub(
    target: &Target,
    dark: bool,
    fuses: &Fuses,
    header_check: Option<HeaderCheck>,
) -> Result<Arc<Hub>, String> {
    only_asar(target, fuses)?;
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
    open_app_archive(&overlay, target, fuses)?;
    let app_path = match target {
        Target::App { app_path, .. } | Target::Packaged { app_path } => app_path.clone(),
        _ => PathBuf::from("."),
    };
    let hub = Hub::new(ElectronOptions { app_path, dark });
    if let Target::Packaged { app_path } = target
        && let Some(hash) = overlay.header_hash(app_path)
    {
        hub.set_code_cache_generation(hash);
    }
    hub.set_overlay(overlay);
    Ok(hub)
}

/// [`boot_with`], with the check of archive headers given: `None` when the fuse is off.
fn boot_checked(
    mut start: Start,
    fuses: &Fuses,
    header_check: Option<HeaderCheck>,
) -> Result<(Arc<Hub>, Program), String> {
    let hub = app_hub(&start.target, false, fuses, header_check)?;
    start_logging(&hub, &start.switches, fuses);
    if matches!(start.target, Target::Packaged { .. }) {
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
/// after this point is not read as the new one. Under either fuse an `app.asar` that does not open
/// as an archive is no app (Electron 39.2.0's `init.ts`: `if (!getOrCreateArchive(path)) continue;`,
/// then `Unable to find a valid app`): a folder or a file nobody can open is not read from the disk
/// instead. An app folder has no archive to open.
fn open_app_archive(overlay: &AsarOverlay, target: &Target, fuses: &Fuses) -> Result<(), String> {
    let Target::Packaged { app_path } = target else {
        return Ok(());
    };
    if !app_path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("asar"))
    {
        return Ok(());
    }
    let strict = fuses.is_enabled(Fuse::OnlyLoadAppFromAsar)
        || fuses.is_enabled(Fuse::EnableEmbeddedAsarIntegrityValidation);
    match overlay.open(app_path) {
        Ok(()) => Ok(()),
        Err(error) => match verve_asar::AsarError::of(&error) {
            Some(failure) if failure.is_integrity() => Err(format!("FATAL: {}", failure.message())),
            _ if strict => Err("Unable to find a valid app".to_owned()),
            _ => Ok(()),
        },
    }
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
mod tests;

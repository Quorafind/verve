//! Opt-in local loopback CLI control channel for `verve-browser`.
//!
//! Activated only when `--control` / `--control-file <path>` / `--console` or
//! `VERVE_CONTROL_FILE=<path>` is specified. Binds strictly to `127.0.0.1:0` with a per-session
//! random 128-bit hex token written to the control file, allowing `verve-console` (interactive
//! shell or scripted CLI) to open, switch, navigate, close, discard, inspect memory, and evaluate
//! JS in tabs without ever touching OS foreground focus, mouse cursor, or synthetic keystrokes.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Parsed control command sent from `verve-console` to the live [`BrowserWindow`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlCommand {
    /// List all tabs (index, id, active, state, title, url) and process memory.
    Tabs,
    /// Open a new tab (`activate = true` for foreground, `false` for background).
    Open { url: String, activate: bool },
    /// Switch to the tab at 0-based `index`.
    Select(usize),
    /// Navigate the active tab to `url`.
    Navigate(String),
    /// Close the tab at `index` (or the active tab when `None`).
    Close(Option<usize>),
    /// Reload the active tab.
    Reload,
    /// Navigate backward in the active tab.
    Back,
    /// Navigate forward in the active tab.
    Forward,
    /// Discard a specific background tab (or sweep eligible background tabs when `None`).
    Discard(Option<usize>),
    /// Queue freezing the tab at the 0-based index; use `tabs` to inspect its actual state.
    Freeze(usize),
    /// Queue resuming the tab at the 0-based index; use `tabs` to inspect its actual state.
    Resume(usize),
    /// Evaluate JavaScript in the active tab and return its stringified result.
    Eval(String),
    /// Report process private memory and live tab memory breakdown.
    Mem,
    /// Toggle or explicitly open/close the embedded `Ctrl+Shift+I` DevTools console panel.
    DevTools(Option<bool>),
    /// Gracefully close the browser window and exit.
    Quit,
}

/// One queued CLI request awaiting execution on the GPUI window thread.
pub struct ControlRequest {
    pub command: ControlCommand,
    reply: std::sync::mpsc::SyncSender<String>,
}

impl ControlRequest {
    /// Sends the text response back to the waiting CLI client.
    pub fn respond(self, text: String) {
        let _ = self.reply.send(text);
    }
}

struct ControlServerState {
    file: PathBuf,
    rx: Mutex<Option<async_channel::Receiver<ControlRequest>>>,
    wake: Mutex<Option<async_channel::Sender<()>>>,
}

static SERVER: OnceLock<ControlServerState> = OnceLock::new();

/// Default control endpoint file path in the OS temporary directory.
pub fn default_control_path() -> PathBuf {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    std::env::temp_dir().join(format!("verve-ctl-{}-{ts}.txt", std::process::id()))
}

/// Starts the loopback CLI control server when `explicit_path` or `VERVE_CONTROL_FILE` is set.
/// Returns the control endpoint file path written as `<ip:port> <token>`.
pub fn init(explicit_path: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(state) = SERVER.get() {
        return Some(state.file.clone());
    }
    let path = explicit_path.or_else(|| {
        std::env::var_os("VERVE_CONTROL_FILE")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    })?;
    let listener = TcpListener::bind("127.0.0.1:0").ok()?;
    let addr = listener.local_addr().ok()?;
    let token = generate_token();
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(&path, format!("{addr} {token}\n")).ok()?;

    let (tx, rx) = async_channel::unbounded::<ControlRequest>();
    let state = ControlServerState {
        file: path.clone(),
        rx: Mutex::new(Some(rx)),
        wake: Mutex::new(None),
    };
    if SERVER.set(state).is_err() {
        let _ = std::fs::remove_file(&path);
        return SERVER.get().map(|s| s.file.clone());
    }

    let _ = std::thread::Builder::new()
        .name("verve-ctl-server".into())
        .spawn(move || serve_loop(listener, token, tx));
    Some(path)
}

/// Attaches the browser window's wake channel and claims the control request receiver.
pub fn attach_window(
    wake_tx: async_channel::Sender<()>,
) -> Option<async_channel::Receiver<ControlRequest>> {
    let state = SERVER.get()?;
    if let Ok(mut w) = state.wake.lock() {
        *w = Some(wake_tx);
    }
    state.rx.lock().ok().and_then(|mut guard| guard.take())
}

/// Removes the session's control file on browser exit so stale endpoints do not linger.
pub fn cleanup() {
    if let Some(state) = SERVER.get() {
        let _ = std::fs::remove_file(&state.file);
    }
}

/// Returns the active control file path if the control server is running.
pub fn active_file() -> Option<&'static Path> {
    SERVER.get().map(|s| s.file.as_path())
}

fn serve_loop(listener: TcpListener, token: String, tx: async_channel::Sender<ControlRequest>) {
    for stream in listener.incoming().flatten() {
        handle_client(stream, &token, &tx);
    }
}

fn handle_client(
    mut stream: TcpStream,
    expected_token: &str,
    tx: &async_channel::Sender<ControlRequest>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let Ok(cloned) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(cloned);
    let mut line = String::new();
    let Ok(n) = reader.read_line(&mut line) else {
        return;
    };
    if n == 0 {
        return;
    }
    let trimmed = line.trim();
    let Some((provided_token, rest)) = trimmed.split_once(' ') else {
        let _ = writeln!(stream, "ERR missing token or command");
        return;
    };
    if !constant_time_eq(provided_token.as_bytes(), expected_token.as_bytes()) {
        let _ = writeln!(stream, "ERR unauthorized");
        return;
    }
    let command = match parse_command(rest) {
        Ok(cmd) => cmd,
        Err(msg) => {
            let _ = writeln!(stream, "ERR {msg}");
            return;
        }
    };
    let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel::<String>(1);
    if tx
        .send_blocking(ControlRequest {
            command,
            reply: reply_tx,
        })
        .is_err()
    {
        let _ = writeln!(stream, "ERR browser window closed");
        return;
    }
    if let Some(state) = SERVER.get()
        && let Ok(guard) = state.wake.lock()
        && let Some(wake) = guard.as_ref()
    {
        let _ = wake.try_send(());
    }
    match reply_rx.recv_timeout(Duration::from_secs(10)) {
        Ok(response) => {
            let _ = stream.write_all(response.as_bytes());
            if !response.ends_with('\n') {
                let _ = stream.write_all(b"\n");
            }
            let _ = stream.flush();
        }
        Err(_) => {
            let _ = writeln!(stream, "ERR timed out waiting for browser window");
        }
    }
}

fn parse_opt_index(arg: &str, usage: &str) -> Result<Option<usize>, String> {
    if arg.is_empty() {
        Ok(None)
    } else {
        arg.parse::<usize>().map(Some).map_err(|_| usage.to_owned())
    }
}

fn require_arg<'a>(arg: &'a str, usage: &str) -> Result<&'a str, String> {
    if arg.is_empty() {
        Err(usage.to_owned())
    } else {
        Ok(arg)
    }
}

/// Parses one human-friendly CLI control command line (without the auth token).
pub fn parse_command(input: &str) -> Result<ControlCommand, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("empty command".into());
    }
    let (verb, arg) = trimmed
        .split_once(char::is_whitespace)
        .map_or((trimmed, ""), |(v, rest)| (v, rest.trim()));
    match verb.to_ascii_lowercase().as_str() {
        "tabs" | "status" | "ls" => Ok(ControlCommand::Tabs),
        "open" => {
            let arg = require_arg(arg, "usage: open <url>")?;
            let (url, activate) = arg
                .strip_prefix("--bg ")
                .map_or((arg, true), |u| (u.trim(), false));
            Ok(ControlCommand::Open {
                url: url.to_owned(),
                activate,
            })
        }
        "open-bg" => Ok(ControlCommand::Open {
            url: require_arg(arg, "usage: open-bg <url>")?.to_owned(),
            activate: false,
        }),
        "select" | "switch" => arg
            .parse::<usize>()
            .map(ControlCommand::Select)
            .map_err(|_| "usage: select <tab-index>".to_owned()),
        "nav" | "navigate" | "goto" => Ok(ControlCommand::Navigate(
            require_arg(arg, "usage: nav <url>")?.to_owned(),
        )),
        "close" => Ok(ControlCommand::Close(parse_opt_index(
            arg,
            "usage: close [tab-index]",
        )?)),
        "reload" => Ok(ControlCommand::Reload),
        "back" => Ok(ControlCommand::Back),
        "forward" => Ok(ControlCommand::Forward),
        "discard" => Ok(ControlCommand::Discard(parse_opt_index(
            arg,
            "usage: discard [tab-index]",
        )?)),
        "freeze" => arg
            .parse::<usize>()
            .map(ControlCommand::Freeze)
            .map_err(|_| "usage: freeze <tab-index>".to_owned()),
        "resume" => arg
            .parse::<usize>()
            .map(ControlCommand::Resume)
            .map_err(|_| "usage: resume <tab-index>".to_owned()),
        "eval" => Ok(ControlCommand::Eval(
            require_arg(arg, "usage: eval <javascript>")?.to_owned(),
        )),
        "mem" | "memory" => Ok(ControlCommand::Mem),
        "devtools" | "console" => match arg.to_ascii_lowercase().as_str() {
            "" | "toggle" => Ok(ControlCommand::DevTools(None)),
            "on" | "open" | "show" => Ok(ControlCommand::DevTools(Some(true))),
            "off" | "close" | "hide" => Ok(ControlCommand::DevTools(Some(false))),
            _ => Err("usage: devtools [on|off|toggle]".into()),
        },
        "quit" | "exit" => Ok(ControlCommand::Quit),
        other => Err(format!(
            "unknown command `{other}` (try: tabs, open, open-bg, select, nav, close, reload, back, forward, discard, freeze, resume, eval, mem, quit)"
        )),
    }
}

fn generate_token() -> String {
    let mut state = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0x9E37_79B9_7F4A_7C15u64, |d| d.as_nanos() as u64);
    state ^= (std::process::id() as u64).rotate_left(17);
    let stack_addr = (&state as *const u64) as usize as u64;
    state ^= stack_addr.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let mut out = String::with_capacity(32);
    for _ in 0..2 {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        out.push_str(&format!("{z:016x}"));
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_all_control_commands_cleanly() {
        assert_eq!(parse_command("tabs"), Ok(ControlCommand::Tabs));
        assert_eq!(
            parse_command("open https://example.com"),
            Ok(ControlCommand::Open {
                url: "https://example.com".into(),
                activate: true,
            })
        );
        assert_eq!(
            parse_command("open --bg https://example.com"),
            Ok(ControlCommand::Open {
                url: "https://example.com".into(),
                activate: false,
            })
        );
        assert_eq!(parse_command("select 3"), Ok(ControlCommand::Select(3)));
        assert_eq!(parse_command("close"), Ok(ControlCommand::Close(None)));
        assert_eq!(parse_command("close 1"), Ok(ControlCommand::Close(Some(1))));
        assert_eq!(
            parse_command("eval document.title"),
            Ok(ControlCommand::Eval("document.title".into()))
        );
        assert_eq!(parse_command("mem"), Ok(ControlCommand::Mem));
        assert_eq!(
            parse_command("devtools"),
            Ok(ControlCommand::DevTools(None))
        );
        assert_eq!(
            parse_command("devtools on"),
            Ok(ControlCommand::DevTools(Some(true)))
        );
        assert_eq!(
            parse_command("devtools off"),
            Ok(ControlCommand::DevTools(Some(false)))
        );
        assert_eq!(parse_command("quit"), Ok(ControlCommand::Quit));
        assert!(parse_command("select nope").is_err());
        assert!(parse_command("unknown").is_err());
    }

    #[test]
    fn freeze_and_resume_require_a_single_tab_index() {
        assert_eq!(parse_command("freeze 0"), Ok(ControlCommand::Freeze(0)));
        assert_eq!(parse_command("RESUME 12"), Ok(ControlCommand::Resume(12)));
        for (verb, usage) in [
            ("freeze", "usage: freeze <tab-index>"),
            ("resume", "usage: resume <tab-index>"),
        ] {
            for suffix in [
                "",
                " nope",
                " -1",
                " 1 2",
                " 999999999999999999999999999999999999999",
            ] {
                assert_eq!(
                    parse_command(&format!("{verb}{suffix}")),
                    Err(usage.to_owned())
                );
            }
        }
    }
}

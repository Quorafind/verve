//! Opt-in local loopback CLI control channel for `verve-browser`.
//!
//! Activated only when `--control` / `--control-file <path>` / `--console` or
//! `VERVE_CONTROL_FILE=<path>` is specified. Binds strictly to `127.0.0.1:0` with a per-session
//! random 128-bit hex token written to the control file, allowing `verve-console` (interactive
//! shell or scripted CLI) to control tabs, inspect rendered geometry and use page-local inputs
//! without moving the OS mouse cursor or generating system keystrokes.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const REPLY_TIMEOUT: Duration = Duration::from_secs(10);

/// Parsed control command sent from `verve-console` to the live [`BrowserWindow`].
#[derive(Clone, Debug, PartialEq)]
pub enum ControlCommand {
    /// List tabs in this space (index, id, active, state, title, url) and process memory.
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
    /// Read the active document's painted elements as JSON.
    Elements,
    /// Press an element in a specific live document. Coordinates are window logical pixels.
    Click {
        tab_id: u64,
        generation: u64,
        node: verve_dom::NodeId,
        window_point: Option<[f32; 2]>,
    },
    /// Save the visible page and its element geometry to local history.
    Snapshot,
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
    pub(crate) deadline: Instant,
    reply: std::sync::mpsc::SyncSender<String>,
}

impl ControlRequest {
    /// GUI 宿主在分发请求前检查截止时间，避免执行已经超时的操作。
    pub fn deadline(&self) -> Instant {
        self.deadline
    }
    pub(crate) fn new(command: ControlCommand) -> (Self, std::sync::mpsc::Receiver<String>) {
        let (reply, rx) = std::sync::mpsc::sync_channel(1);
        (
            Self {
                command,
                deadline: Instant::now() + REPLY_TIMEOUT,
                reply,
            },
            rx,
        )
    }

    /// Sends the text response back to the waiting CLI client.
    pub fn respond(self, text: String) {
        let _ = self.reply.try_send(text);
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

fn write_endpoint(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    if let Err(err) = file.write_all(content.as_bytes()) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(err);
    }
    Ok(())
}

/// Starts the loopback CLI control server when `explicit_path` or `VERVE_CONTROL_FILE` is set.
/// Returns the newly created control file containing `<ip:port> <token>`.
/// Existing paths are never overwritten or followed through a symbolic link.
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
    let token = generate_token()?;
    write_endpoint(&path, &format!("{addr} {token}\n")).ok()?;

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

    if std::thread::Builder::new()
        .name("verve-ctl-server".into())
        .spawn(move || serve_loop(listener, token, tx))
        .is_err()
    {
        cleanup();
        return None;
    }
    Some(path)
}

/// Attaches the browser window's wake channel and claims the control request receiver.
pub fn attach_window(
    wake_tx: async_channel::Sender<()>,
) -> Option<async_channel::Receiver<ControlRequest>> {
    let state = SERVER.get()?;
    let rx = state.rx.lock().ok()?.take()?;
    if let Ok(mut w) = state.wake.lock() {
        // 控制文件可能早于首个窗口就绪，唤醒已排队的首条请求。
        if !rx.is_empty() {
            let _ = wake_tx.try_send(());
        }
        *w = Some(wake_tx);
    }
    Some(rx)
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
    // Windows 上 try_clone 可能产生可继承的套接字。首条请求与渲染器启动
    // 重叠时，子进程会延长连接寿命，让读到 EOF 才返回的控制台一直等待。
    let mut line = String::new();
    let Ok(n) = BufReader::new(&stream).read_line(&mut line) else {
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
    let (request, reply_rx) = ControlRequest::new(command);
    if tx.send_blocking(request).is_err() {
        let _ = writeln!(stream, "ERR browser window closed");
        return;
    }
    if let Some(state) = SERVER.get()
        && let Ok(guard) = state.wake.lock()
        && let Some(wake) = guard.as_ref()
    {
        let _ = wake.try_send(());
    }
    match reply_rx.recv_timeout(REPLY_TIMEOUT) {
        Ok(response) => {
            let _ = stream.write_all(response.as_bytes());
            if !response.ends_with('\n') {
                let _ = stream.write_all(b"\n");
            }
            let _ = stream.flush();
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            let _ = writeln!(stream, "ERR page or browser window closed before reply");
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            let _ = writeln!(stream, "ERR timed out waiting for browser window");
        }
    }
    // 协议是一问一答。显式结束写端，让响应边界与其他句柄的释放时间无关。
    let _ = stream.shutdown(std::net::Shutdown::Write);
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

// 绝对坐标也必须带上节点和文档身份，页面滚动或切换后不允许盲点。
fn parse_click(args: &str, at_point: bool) -> Option<ControlCommand> {
    let mut args = args.split_whitespace();
    let tab_id = args.next()?.parse().ok()?;
    let generation = args.next()?.parse().ok()?;
    let node = args.next()?.parse().ok()?;
    let window_point = if at_point {
        let x = args.next()?.parse::<f32>().ok()?;
        let y = args.next()?.parse::<f32>().ok()?;
        if !x.is_finite() || !y.is_finite() || x < 0. || y < 0. {
            return None;
        }
        Some([x, y])
    } else {
        None
    };
    args.next().is_none().then_some(ControlCommand::Click {
        tab_id,
        generation,
        node,
        window_point,
    })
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
        "elements" if arg.is_empty() => Ok(ControlCommand::Elements),
        "elements" => Err("usage: elements".into()),
        "click" => parse_click(arg, false)
            .ok_or_else(|| "usage: click <tab-id> <generation> <node>".into()),
        "click-at" => parse_click(arg, true).ok_or_else(|| {
            "usage: click-at <tab-id> <generation> <node> <window-x> <window-y>".into()
        }),
        "snapshot" if arg.is_empty() => Ok(ControlCommand::Snapshot),
        "snapshot" => Err("usage: snapshot".into()),
        "mem" | "memory" => Ok(ControlCommand::Mem),
        "devtools" | "console" => match arg.to_ascii_lowercase().as_str() {
            "" | "toggle" => Ok(ControlCommand::DevTools(None)),
            "on" | "open" | "show" => Ok(ControlCommand::DevTools(Some(true))),
            "off" | "close" | "hide" => Ok(ControlCommand::DevTools(Some(false))),
            _ => Err("usage: devtools [on|off|toggle]".into()),
        },
        "quit" | "exit" => Ok(ControlCommand::Quit),
        other => Err(format!(
            "unknown command `{other}` (try: tabs, open, open-bg, select, nav, close, reload, back, forward, discard, freeze, resume, eval, elements, click, click-at, snapshot, mem, devtools, quit)"
        )),
    }
}

fn generate_token() -> Option<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).ok()?;
    Some(format!("{:032x}", u128::from_be_bytes(bytes)))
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
    fn controller_receives_eof_before_a_retained_socket_is_closed() {
        use std::io::Read;

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let (stream, _) = listener.accept().unwrap();
        // 模拟新进程在接收首条查询时持有的套接字副本。
        let retained = stream.try_clone().unwrap();
        let (tx, rx) = async_channel::bounded(1);
        writeln!(client, "test elements").unwrap();
        std::thread::scope(|scope| {
            scope.spawn(move || handle_client(stream, "test", &tx));
            let request = rx.recv_blocking().unwrap();
            assert!(matches!(request.command, ControlCommand::Elements));
            request.respond("{}".into());
        });
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        assert_eq!(reply, "{}\n");
        drop(retained);
    }

    #[test]
    fn endpoint_tokens_are_fixed_width_hex() {
        let token = generate_token().expect("system randomness");
        assert_eq!(token.len(), 32);
        assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn endpoint_is_private_and_never_replaces_an_existing_file() {
        let temp = tempfile::tempdir().expect("scratch directory");
        let path = temp.path().join("session").join("ctl");
        write_endpoint(&path, "original").expect("new control file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = path.metadata().expect("control file").permissions().mode();
            assert_eq!(mode & 0o077, 0);
        }
        assert_eq!(
            write_endpoint(&path, "replacement")
                .expect_err("already owned")
                .kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read_to_string(path).expect("original"), "original");
    }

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
    fn page_commands_require_the_document_identity_and_finite_coordinates() {
        assert_eq!(parse_command("  ELEMENTS "), Ok(ControlCommand::Elements));
        assert_eq!(parse_command("Snapshot"), Ok(ControlCommand::Snapshot));
        let click = |window_point| ControlCommand::Click {
            tab_id: 19,
            generation: 4,
            node: 128,
            window_point,
        };
        assert_eq!(parse_command("click 19 4 128"), Ok(click(None)));
        assert_eq!(
            parse_command("click-at 19   4 128 303.125 81"),
            Ok(click(Some([303.125, 81.])))
        );
        for cmd in [
            "elements 1",
            "snapshot /path",
            "click",
            "click 1 2",
            "click -1 2 3",
            "click 1 -2 3",
            "click 1 2 4294967296",
            "click 1 2 3 4 5",
            "click-at 1 2 3 4",
            "click-at 1 2 3 4 5 6",
            "click-at 1 2 3 -1 5",
            "click-at 1 2 3 4 NaN",
            "click-at 1 2 3 inf 5",
            "click-at 1 2 3 4 1e99",
        ] {
            assert!(parse_command(cmd).is_err(), "{cmd}");
        }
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

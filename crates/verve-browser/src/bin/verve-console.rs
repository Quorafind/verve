//! `verve-console`: standalone, zero-GUI diagnostic & CLI control companion for `verve-browser`.
//!
//! Runs in its own isolated OS process so it stays responsive even if the browser stalls or spikes
//! memory, providing both:
//! 1. Live `[BROWSER]` vs `[PAGE]` call-stack attribution (watchdog stalls, memory spikes, page
//!    console errors, uncaught JS stacks, and tab lifecycle reclamation);
//! 2. Direct loopback CLI & interactive shell control (`tabs`, `open`, `open-bg`, `select`, `nav`,
//!    `close`, `reload`, `back`, `forward`, `discard`, `freeze`, `resume`, `eval`, `elements`,
//!    `click`, `click-at`, `snapshot`, `mem`, `quit`)
//!    without touching OS foreground focus, mouse cursor, or synthetic keyboard events.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const USAGE: &str = "verve-console: Verve Browser diagnostics & CLI control companion

USAGE:
  verve-console --launch [verve-browser args...]
      Launch browser with live [BROWSER]/[PAGE] call-stack tracing and CLI control enabled
  verve-console --ctl <ctl_file> <command...>
      Send one CLI control command to a running browser (no foreground focus stealing)
  verve-console --shell <ctl_file>
      Open an interactive CLI shell (`verve>`) to control a running browser
  verve-console --follow <log.jsonl> [--parent-pid <pid>] [--ctl-info <ctl_file>]
      Stream live diagnostics from an existing browser session
  verve-console --analyze <log.jsonl>
      Summarize [BROWSER] vs [PAGE] blame counts and top call stacks offline

CLI CONTROL COMMANDS:
  tabs | status | ls         List tabs in the current space and process private commit
  open <url>                 Open URL in a new foreground tab
  open-bg <url>              Open URL in a new background tab
  select <idx>               Switch active tab by 0-based index
  nav <url>                  Navigate active tab to URL
  close [idx]                Close tab at index (or active tab)
  reload | back | forward    Navigation controls for active tab
  discard [idx]              Discard background tab (or run sweep)
  freeze <idx>               Queue freezing tab at 0-based index
  resume <idx>               Queue resuming tab at 0-based index
                             Success means queued; use tabs for actual state
  eval <js>                  Evaluate JavaScript in active tab
  elements                   Print the active page's painted elements as JSON
  click <tab_id> <generation> <node>
                             Click a node at its current visible location
  click-at <tab_id> <generation> <node> <x> <y>
                             Click a node at window_click (window logical pixels)
                             Both commands verify the target. Use IDs from elements,
                             not tab indices. Refresh elements if the page changed.
  snapshot                   Queue a local image and element map for this page
                             Start the browser with --data-dir <dir> to persist it
  mem                        Show live memory breakdown across tabs
  devtools [on|off|toggle]   Toggle the embedded Ctrl+Shift+I console panel
  quit                       Close browser cleanly";

#[derive(Default)]
struct Summary {
    browser_issues: usize,
    page_issues: usize,
    info_events: usize,
    by_phase: HashMap<String, usize>,
    top_stacks: HashMap<String, usize>,
}

struct Record {
    ts_ms: u64,
    verdict: String,
    kind: String,
    tab: u64,
    phase: String,
    url: String,
    msg: String,
    elapsed_ms: Option<u64>,
    mem_mb: Option<f64>,
    stack: Vec<String>,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || matches!(args[0].as_str(), "-h" | "--help") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }

    match args[0].as_str() {
        "--launch" => run_launch(&args[1..]),
        "--ctl" => {
            let Some(ctl_path) = args.get(1) else {
                eprintln!("verve-console: --ctl requires <ctl_file> <command...>");
                return ExitCode::FAILURE;
            };
            if args.len() < 3 {
                return run_shell(Path::new(ctl_path));
            }
            if args[2].eq_ignore_ascii_case("shell") {
                return run_shell(Path::new(ctl_path));
            }
            let cmd_line = args[2..].join(" ");
            match send_ctl(Path::new(ctl_path), &cmd_line) {
                Ok(resp) => {
                    print!("{resp}");
                    if !resp.ends_with('\n') {
                        println!();
                    }
                    if resp.starts_with("ERR ") {
                        ExitCode::FAILURE
                    } else {
                        ExitCode::SUCCESS
                    }
                }
                Err(err) => {
                    eprintln!("verve-console: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        "--shell" => {
            let Some(ctl_path) = args.get(1) else {
                eprintln!("verve-console: --shell requires <ctl_file>");
                return ExitCode::FAILURE;
            };
            run_shell(Path::new(ctl_path))
        }
        "--follow" => {
            let Some(path) = args.get(1) else {
                eprintln!("verve-console: --follow requires a log file path");
                return ExitCode::FAILURE;
            };
            let parent_pid = args.windows(2).find_map(|w| {
                (w[0] == "--parent-pid")
                    .then(|| w[1].parse::<u32>().ok())
                    .flatten()
            });
            let ctl_info = args
                .windows(2)
                .find_map(|w| (w[0] == "--ctl-info").then(|| PathBuf::from(&w[1])));
            if let Some(ctl) = &ctl_info {
                println!(
                    "[verve-console] CLI control ready: verve-console --shell \"{}\"",
                    ctl.display()
                );
            }
            run_follow(Path::new(path), None, parent_pid)
        }
        "--analyze" => {
            let Some(path) = args.get(1) else {
                eprintln!("verve-console: --analyze requires a log file path");
                return ExitCode::FAILURE;
            };
            run_analyze(Path::new(path))
        }
        _ => run_launch(&args),
    }
}

fn run_launch(browser_args: &[String]) -> ExitCode {
    let Ok(self_exe) = std::env::current_exe() else {
        eprintln!("verve-console: cannot resolve executable directory");
        return ExitCode::FAILURE;
    };
    let browser_name = if cfg!(windows) {
        "verve-browser.exe"
    } else {
        "verve-browser"
    };
    let browser = self_exe.with_file_name(browser_name);
    if !browser.exists() {
        eprintln!(
            "verve-console: sibling `{}` not found next to {}",
            browser_name,
            self_exe.display()
        );
        return ExitCode::FAILURE;
    }

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let log_path: PathBuf =
        std::env::temp_dir().join(format!("verve-console-{}-{ts}.jsonl", std::process::id()));
    let ctl_path: PathBuf =
        std::env::temp_dir().join(format!("verve-ctl-{}-{ts}.txt", std::process::id()));
    let _ = OpenOptions::new().create(true).append(true).open(&log_path);

    println!("[verve-console] launching {}", browser.display());
    println!("[verve-console] diag log   : {}", log_path.display());
    println!(
        "[verve-console] CLI shell  : verve-console --shell \"{}\"",
        ctl_path.display()
    );
    let mut child = match Command::new(&browser)
        .args(browser_args)
        .env("VERVE_CONSOLE_LOG", &log_path)
        .env("VERVE_CONTROL_FILE", &ctl_path)
        .spawn()
    {
        Ok(child) => child,
        Err(err) => {
            eprintln!("verve-console: failed to start browser: {err}");
            return ExitCode::FAILURE;
        }
    };
    let pid = child.id();
    println!("[verve-console] attached to verve-browser pid={pid}");
    run_follow(&log_path, Some(&mut child), Some(pid))
}

fn run_shell(ctl_path: &Path) -> ExitCode {
    println!(
        "Verve Browser interactive CLI shell (endpoint: {})",
        ctl_path.display()
    );
    println!(
        "Type `help` for commands, `quit` to exit browser, or `detach` / Ctrl-D to leave shell."
    );
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let mut line = String::new();
    loop {
        print!("verve> ");
        let _ = stdout.flush();
        line.clear();
        match stdin.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if matches!(trimmed, "detach" | ":q") {
            break;
        }
        if trimmed == "help" {
            println!("{USAGE}");
            continue;
        }
        match send_ctl(ctl_path, trimmed) {
            Ok(resp) => {
                print!("{resp}");
                if !resp.ends_with('\n') {
                    println!();
                }
                if trimmed.eq_ignore_ascii_case("quit") || trimmed.eq_ignore_ascii_case("exit") {
                    break;
                }
            }
            Err(err) => {
                eprintln!("ERR {err}");
            }
        }
    }
    ExitCode::SUCCESS
}

// 服务只会绑定这一回环地址。即使配置文件被替换，也不把命令发送到其他主机。
fn local_endpoint(raw: &str) -> Option<(SocketAddrV4, &str)> {
    let (addr, token) = raw.trim().split_once(' ')?;
    let addr = addr.parse::<SocketAddrV4>().ok()?;
    (*addr.ip() == Ipv4Addr::LOCALHOST
        && addr.port() != 0
        && token.len() == 32
        && token.bytes().all(|b| b.is_ascii_hexdigit()))
    .then_some((addr, token))
}

fn send_ctl(ctl_path: &Path, command: &str) -> Result<String, String> {
    let raw = std::fs::read_to_string(ctl_path)
        .map_err(|e| format!("cannot read control file {}: {e}", ctl_path.display()))?;
    let (addr, token) =
        local_endpoint(&raw).ok_or_else(|| "invalid local control file".to_owned())?;
    let mut stream =
        TcpStream::connect(addr).map_err(|e| format!("cannot connect to {addr}: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(12)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    writeln!(stream, "{token} {command}").map_err(|e| format!("write failed: {e}"))?;
    let _ = stream.flush();
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .map_err(|e| format!("read failed: {e}"))?;
    Ok(response)
}

#[test]
fn control_endpoint_is_strictly_local_and_well_formed() {
    let token = "a".repeat(32);
    let valid = format!("127.0.0.1:32123 {token}\r\n");
    let (addr, found) = local_endpoint(&valid).expect("local control address");
    assert_eq!(addr.port(), 32123);
    assert_eq!(found, token);
    for invalid in [
        format!("localhost:32123 {token}"),
        format!("192.0.2.1:32123 {token}"),
        format!("127.0.0.1:0 {token}"),
        "127.0.0.1:32123 bad".into(),
        format!("{valid}second line"),
    ] {
        assert!(local_endpoint(&invalid).is_none());
    }
}

fn run_follow(log_path: &Path, mut child: Option<&mut Child>, parent_pid: Option<u32>) -> ExitCode {
    let mut summary = Summary::default();
    let mut pos = 0u64;
    let mut idle_after_exit = 0u8;

    loop {
        if let Ok(mut file) = File::open(log_path)
            && file.seek(SeekFrom::Start(pos)).is_ok()
        {
            let mut reader = BufReader::new(&mut file);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(n) => {
                        if !line.ends_with('\n') {
                            break;
                        }
                        pos += n as u64;
                        if let Some(rec) = parse_record(line.trim_end()) {
                            print_record(&rec);
                            record_summary(&mut summary, &rec);
                        }
                    }
                    Err(_) => break,
                }
            }
        }

        let exited = if let Some(ch) = child.as_deref_mut() {
            ch.try_wait().ok().flatten().is_some()
        } else if let Some(pid) = parent_pid {
            !is_pid_alive(pid)
        } else {
            false
        };

        if exited {
            idle_after_exit += 1;
            if idle_after_exit >= 3 {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(120));
    }

    print_summary(&summary, log_path);
    ExitCode::SUCCESS
}

fn run_analyze(log_path: &Path) -> ExitCode {
    let Ok(file) = File::open(log_path) else {
        eprintln!("verve-console: failed to open {}", log_path.display());
        return ExitCode::FAILURE;
    };
    let mut summary = Summary::default();
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        if let Some(rec) = parse_record(line.trim_end()) {
            if rec.verdict != "INFO" {
                print_record(&rec);
            }
            record_summary(&mut summary, &rec);
        }
    }
    print_summary(&summary, log_path);
    ExitCode::SUCCESS
}

fn print_record(rec: &Record) {
    let secs = rec.ts_ms as f64 / 1000.0;
    let badge = match rec.verdict.as_str() {
        "BROWSER" => "[BROWSER]",
        "PAGE" => "[PAGE   ]",
        _ => "[INFO   ]",
    };
    let mut extras = String::new();
    if let Some(ms) = rec.elapsed_ms {
        extras.push_str(&format!(" elapsed={ms}ms"));
    }
    if let Some(mb) = rec.mem_mb {
        extras.push_str(&format!(" priv={mb:.1}MB"));
    }
    let url_part = if rec.url.is_empty() {
        String::new()
    } else {
        format!(" url={}", rec.url)
    };
    println!(
        "[{secs:7.3}s] {badge} ({}) tab={} phase={}{extras}{url_part}",
        rec.kind, rec.tab, rec.phase
    );
    if !rec.msg.is_empty() {
        println!("           {}", rec.msg);
    }
    for frame in &rec.stack {
        println!("             at {frame}");
    }
}

fn record_summary(summary: &mut Summary, rec: &Record) {
    match rec.verdict.as_str() {
        "BROWSER" => {
            summary.browser_issues += 1;
            *summary
                .by_phase
                .entry(format!("BROWSER:{}", rec.phase))
                .or_insert(0) += 1;
        }
        "PAGE" => {
            summary.page_issues += 1;
            *summary
                .by_phase
                .entry(format!("PAGE:{}", rec.kind))
                .or_insert(0) += 1;
        }
        _ => summary.info_events += 1,
    }
    if let Some(top) = rec.stack.first() {
        *summary
            .top_stacks
            .entry(format!("[{}] {}", rec.verdict, top))
            .or_insert(0) += 1;
    }
}

fn print_summary(summary: &Summary, log_path: &Path) {
    println!();
    println!("================ verve-console attribution summary ================");
    println!("Log file       : {}", log_path.display());
    println!(
        "Verdicts       : BROWSER={} | PAGE={} | INFO={}",
        summary.browser_issues, summary.page_issues, summary.info_events
    );
    if !summary.by_phase.is_empty() {
        let mut phases: Vec<_> = summary.by_phase.iter().collect();
        phases.sort_by(|a, b| b.1.cmp(a.1));
        println!("Breakdown      :");
        for (k, v) in phases.into_iter().take(10) {
            println!("  {v:4}x  {k}");
        }
    }
    if !summary.top_stacks.is_empty() {
        let mut stacks: Vec<_> = summary.top_stacks.iter().collect();
        stacks.sort_by(|a, b| b.1.cmp(a.1));
        println!("Top hot frames :");
        for (frame, count) in stacks.into_iter().take(10) {
            println!("  {count:4}x  {frame}");
        }
    }
    println!("===================================================================");
}

/// Minimal zero-dependency parser for the flat JSONL records produced by `verve_browser::diag`.
fn parse_record(line: &str) -> Option<Record> {
    if !line.starts_with('{') || !line.ends_with('}') {
        return None;
    }
    Some(Record {
        ts_ms: extract_u64(line, "\"ts_ms\":").unwrap_or(0),
        verdict: extract_str(line, "\"verdict\":").unwrap_or_else(|| "INFO".into()),
        kind: extract_str(line, "\"kind\":").unwrap_or_default(),
        tab: extract_u64(line, "\"tab\":").unwrap_or(0),
        phase: extract_str(line, "\"phase\":").unwrap_or_default(),
        url: extract_str(line, "\"url\":").unwrap_or_default(),
        msg: extract_str(line, "\"msg\":").unwrap_or_default(),
        elapsed_ms: extract_u64(line, "\"elapsed_ms\":"),
        mem_mb: extract_f64(line, "\"mem_mb\":"),
        stack: extract_str_array(line, "\"stack\":"),
    })
}

fn extract_u64(s: &str, key: &str) -> Option<u64> {
    let start = s.find(key)? + key.len();
    let rest = s[start..].trim_start();
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

fn extract_f64(s: &str, key: &str) -> Option<f64> {
    let start = s.find(key)? + key.len();
    let rest = s[start..].trim_start();
    let end = rest
        .find(|c: char| !c.is_ascii_digit() && c != '.' && c != '-')
        .unwrap_or(rest.len());
    rest[..end].parse().ok()
}

fn extract_str(s: &str, key: &str) -> Option<String> {
    let start = s.find(key)? + key.len();
    let rest = s[start..].trim_start();
    parse_json_string(rest).map(|(val, _)| val)
}

fn extract_str_array(s: &str, key: &str) -> Vec<String> {
    let Some(pos) = s.find(key) else {
        return Vec::new();
    };
    let mut rest = s[pos + key.len()..].trim_start();
    if !rest.starts_with('[') {
        return Vec::new();
    }
    rest = &rest[1..];
    let mut out = Vec::new();
    loop {
        rest = rest.trim_start();
        if rest.starts_with(']') || rest.is_empty() {
            break;
        }
        if let Some((item, next)) = parse_json_string(rest) {
            out.push(item);
            rest = next.trim_start();
            if let Some(after_comma) = rest.strip_prefix(',') {
                rest = after_comma;
            }
        } else {
            break;
        }
    }
    out
}

fn parse_json_string(s: &str) -> Option<(String, &str)> {
    let bytes = s.as_bytes();
    if bytes.first().copied() != Some(b'"') {
        return None;
    }
    let mut out = String::new();
    let mut chars = s[1..].char_indices();
    while let Some((idx, ch)) = chars.next() {
        match ch {
            '"' => return Some((out, &s[1 + idx + 1..])),
            '\\' => {
                let (_, esc) = chars.next()?;
                match esc {
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        let mut hex = String::with_capacity(4);
                        for _ in 0..4 {
                            hex.push(chars.next()?.1);
                        }
                        if let Ok(code) = u32::from_str_radix(&hex, 16)
                            && let Some(c) = char::from_u32(code)
                        {
                            out.push(c);
                        }
                    }
                    other => out.push(other),
                }
            }
            c => out.push(c),
        }
    }
    None
}

#[cfg(windows)]
fn is_pid_alive(pid: u32) -> bool {
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;

    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut core::ffi::c_void;
        fn GetExitCodeProcess(process: *mut core::ffi::c_void, code: *mut u32) -> i32;
        fn CloseHandle(handle: *mut core::ffi::c_void) -> i32;
    }

    // SAFETY: Win32 handle is closed before returning.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(handle, &mut code);
        CloseHandle(handle);
        ok != 0 && code == STILL_ACTIVE
    }
}

#[cfg(not(windows))]
fn is_pid_alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

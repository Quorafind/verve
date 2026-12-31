//! Forms a page sends and what `loadURL` takes along: what the server gets, and what the app
//! hears of it (`will-navigate`, `setWindowOpenHandler`, `will-download`).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::support::{App, TIMEOUT};

const PAGE: &str = "<!doctype html><title>Form</title>
    <form id=send action=/send method=post><input name=a value='1 2'></form>
    <form id=tab action=/tab method=post target=_blank enctype=multipart/form-data>
    <input name=b value=c></form>
    <form id=save action=/export method=post><input name=all value=1></form>";

/// A request the server got: its first line, the headers a test asks about, and its body.
#[derive(Clone, Debug, PartialEq)]
struct Asked {
    line: String,
    referer: String,
    agent: String,
    mark: String,
    body: String,
}

type Seen = Arc<Mutex<Vec<Asked>>>;

fn serve() -> (String, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback form server");
    let base = format!(
        "http://{}",
        listener.local_addr().expect("form server address")
    );
    let seen = Seen::default();
    let heard = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let heard = Arc::clone(&heard);
            std::thread::spawn(move || answer(stream, &heard));
        }
    });
    (base, seen)
}

fn answer(mut stream: TcpStream, heard: &Seen) -> Option<()> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut first = String::new();
    reader.read_line(&mut first).ok()?;
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let Some((name, value)) = line.trim_end().split_once(": ") else {
            break;
        };
        headers.push((name.to_ascii_lowercase(), value.to_owned()));
    }
    let header = |name: &str| {
        let found = headers.iter().find(|(n, _)| n == name);
        found.map(|(_, value)| value.clone()).unwrap_or_default()
    };
    let mut body = vec![0; header("content-length").parse().unwrap_or(0)];
    reader.read_exact(&mut body).ok()?;
    let line = first.trim_end().trim_end_matches(" HTTP/1.1").to_owned();
    let (kind, text) = if line.ends_with("/export") {
        let file = "text/csv\r\nContent-Disposition: attachment; filename=all.csv";
        (file, "x,y".to_owned())
    } else if line.ends_with("/form") {
        ("text/html", PAGE.to_owned())
    } else {
        ("text/html", format!("<!doctype html><title>{line}</title>"))
    };
    heard.lock().expect("form request log").push(Asked {
        line,
        referer: header("referer"),
        agent: header("user-agent"),
        mark: header("x-mark"),
        body: String::from_utf8(body).ok()?,
    });
    let length = text.len();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{text}"
    )
    .ok()
}

fn open(base: &str, setup: &str) -> App {
    let main = format!(
        "const {{ app, BrowserWindow, session }} = require('electron');
         const base = '{base}'; const heard = globalThis.heard = [];
         app.whenReady().then(() => {{
           const win = globalThis.win = new BrowserWindow({{ show: false }});
           const web = win.webContents;
           {setup}
         }});"
    );
    let app = App::launch_script(&main, &[]);
    titled(&app, "Form");
    app
}

fn titled(app: &App, title: &str) {
    assert!(
        app.run_until(|app| app.window(title).is_some(), TIMEOUT),
        "{title}; console: {:?}",
        app.console()
    );
}

fn asked(seen: &Seen, line: &str) -> Vec<Asked> {
    let all = seen.lock().expect("form request log");
    all.iter().filter(|a| a.line == line).cloned().collect()
}

fn heard(app: &App, count: usize) -> Value {
    let enough = |app: &App| app.eval_main(&format!("heard.length >= {count}")) == "true";
    assert!(app.run_until(enough, TIMEOUT), "{:?}", app.console());
    serde_json::from_str(&app.eval_main("globalThis.heard")).expect("app event log as JSON")
}

#[test]
fn a_posted_form_navigates_the_window_unless_the_app_refuses() {
    let (base, seen) = serve();
    let app = open(
        &base,
        "let refuse = true;
         web.on('will-navigate', (e, url) => { heard.push(url); if (refuse) e.preventDefault(); refuse = false; });
         win.loadURL(base + '/form');",
    );
    let contents = app.window("Form").unwrap().contents;
    app.eval_renderer(contents, "send.requestSubmit(); 1");
    assert_eq!(heard(&app, 1), json!([format!("{base}/send")]));
    assert_eq!(asked(&seen, "POST /send"), []);
    app.eval_renderer(contents, "send.requestSubmit(); 1");
    titled(&app, "POST /send");
    let posts = asked(&seen, "POST /send");
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].body, "a=1+2");
    assert_eq!(posts[0].referer, format!("{base}/form"));
}

#[test]
fn a_form_for_a_new_window_is_shown_to_the_handler_and_sent_by_the_window() {
    let (base, seen) = serve();
    let app = open(
        &base,
        "web.setWindowOpenHandler((details) => {
           const body = details.postBody;
           heard.push([details.url, details.disposition, body.contentType, !!body.boundary,
             body.data.length, body.data[0].type, Buffer.isBuffer(body.data[0].bytes),
             body.data[0].bytes.toString().includes('name=\"b\"')]);
           return { action: 'allow', overrideBrowserWindowOptions: { show: false } };
         });
         win.loadURL(base + '/form');",
    );
    let contents = app.window("Form").unwrap().contents;
    app.eval_renderer(contents, "tab.requestSubmit(); 1");
    titled(&app, "POST /tab");
    assert_eq!(
        heard(&app, 1),
        json!([[
            format!("{base}/tab"),
            "foreground-tab",
            "multipart/form-data",
            true,
            1,
            "rawData",
            true,
            true
        ]])
    );
    assert!(
        asked(&seen, "POST /tab")[0]
            .body
            .contains("name=\"b\"\r\n\r\nc")
    );
}

#[test]
fn a_file_that_answers_a_form_is_saved_without_sending_the_form_again() {
    let (base, seen) = serve();
    let path = App::scratch_dir("form-download").join("saved.csv");
    let target = serde_json::to_string(&path.to_string_lossy()).unwrap();
    let app = open(
        &base,
        &format!(
            "session.defaultSession.on('will-download', (e, item) => {{
               item.setSavePath({target});
               item.on('done', (_, state) => heard.push([item.getFilename(), item.getMimeType(),
                 item.getTotalBytes(), state]));
             }});
             win.loadURL(base + '/form');"
        ),
    );
    let contents = app.window("Form").unwrap().contents;
    app.eval_renderer(contents, "save.requestSubmit(); 1");
    assert_eq!(
        heard(&app, 1),
        json!([["all.csv", "text/csv", 3, "completed"]])
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), "x,y");
    assert_eq!(asked(&seen, "POST /export").len(), 1);
    assert_eq!(asked(&seen, "GET /export"), []);
}

#[test]
fn load_url_sends_its_referrer_headers_and_agent_and_the_agent_stays() {
    let (base, seen) = serve();
    let app = open(
        &base,
        "win.loadURL(base + '/form', { httpReferrer: 'http://from.test/page', userAgent: 'Own/1',
           extraHeaders: 'X-Mark: a: b\\nX-Other: 2\\n' });",
    );
    let first = asked(&seen, "GET /form").remove(0);
    assert_eq!(first.referer, "http://from.test/");
    assert_eq!(first.agent, "Own/1");
    assert_eq!(first.mark, "a: b");
    let contents = app.window("Form").unwrap().contents;
    let said = app.eval_renderer(contents, "[document.referrer, navigator.userAgent]");
    assert!(
        said.contains("http://from.test/") && said.contains("Own/1"),
        "{said}"
    );
    app.eval_main("win.loadURL(new URL('/next', win.webContents.getURL()).href); 1");
    titled(&app, "GET /next");
    let next = asked(&seen, "GET /next").remove(0);
    assert_eq!((next.referer.as_str(), next.mark.as_str()), ("", ""));
    assert_eq!(next.agent, "Own/1");
}

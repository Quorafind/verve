use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::{TabAction, TabSession};

pub(super) fn start_test_server() -> (String, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
    listener.set_nonblocking(true).expect("nonblocking");
    let addr = listener.local_addr().expect("local addr");
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    std::thread::spawn(move || {
        while !flag.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let body = match path {
                        "/profile" => {
                            if req
                                .lines()
                                .any(|line| line.eq_ignore_ascii_case("Cookie: sid=work"))
                            {
                                "<!doctype html><title>Work</title>"
                            } else {
                                "<!doctype html><title>Guest</title>"
                            }
                        }
                        "/page2" => {
                            "<!DOCTYPE html><html><head><title>Page Two</title></head><body><h1>Second</h1></body></html>"
                        }
                        _ => {
                            "<!DOCTYPE html><html><head><title>Page One</title></head><body><a id='go' href='/page2'>Next</a><script>window.__ok = (typeof process === 'undefined' && typeof require === 'undefined' && typeof Buffer === 'undefined'); document.title = window.__ok ? 'Sandbox OK' : 'Sandbox FAIL';</script></body></html>"
                        }
                    };
                    let cache = if path == "/profile" {
                        "Cache-Control: private, max-age=600\r\n"
                    } else {
                        ""
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\n{cache}Content-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (format!("http://127.0.0.1:{}", addr.port()), stop)
}

pub(super) fn wait_until_loaded(tab: &mut TabSession, timeout: Duration) -> Vec<TabAction> {
    let start = Instant::now();
    let mut all_actions = Vec::new();
    while start.elapsed() < timeout {
        let (_view, actions) = tab.poll();
        all_actions.extend(actions);
        if !tab.is_loading() && tab.title() != "127.0.0.1" && !tab.title().is_empty() {
            return all_actions;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    all_actions
}

pub(super) fn start_delayed_css_server() -> (String, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind stylesheet test server");
    listener.set_nonblocking(true).expect("nonblocking");
    let addr = listener.local_addr().expect("local addr");
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    std::thread::spawn(move || {
        while !flag.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (ct, body) = if path == "/news.css" {
                        std::thread::sleep(Duration::from_millis(160));
                        (
                            "text/css; charset=utf-8",
                            "body{font-family:Verdana,sans-serif;font-size:10pt} a:link{color:#000000;text-decoration:none}",
                        )
                    } else {
                        (
                            "text/html; charset=utf-8",
                            "<!doctype html><html><head><link rel=\"stylesheet\" href=\"/news.css\"><title>HN Ready</title></head><body><a id=\"lnk\" href=\"/news\">Hacker News</a><a href=\"/h\"><font id=\"f\" size=\"-2\" color=\"#AFAFAF\">help</font></a></body></html>",
                        )
                    };
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    (format!("http://127.0.0.1:{}", addr.port()), stop)
}

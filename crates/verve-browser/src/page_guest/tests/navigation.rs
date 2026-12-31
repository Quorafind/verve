use std::io::{BufRead, BufReader};

use super::*;

#[test]
fn navigation_events_preserve_activation_at_enqueue_time() {
    let mut guest = headless_guest(true);
    guest.document.load_html(
        &mut guest.runtime,
        "https://source.test/path?q=1",
        "<!doctype html>",
    );
    eval(
        &mut guest,
        "window.open('/popup'); location.assign('/first')",
    );
    guest.document.with_activation(|| ());
    eval(&mut guest, "location.reload()");
    guest.collect_requests();

    let mut requests = guest.pending_events.iter().filter(|event| {
        matches!(
            event,
            TabEvent::OpenTab { .. }
                | TabEvent::NavigateRequest { .. }
                | TabEvent::ReloadRequest { .. }
        )
    });
    assert!(matches!(
        requests.next(),
        Some(TabEvent::OpenTab { opening, .. }) if !opening.source.user_activated
    ));
    assert!(
        matches!(requests.next(), Some(TabEvent::NavigateRequest { opening: Opening { source, .. }, .. })
        if !source.user_activated && source.origin.as_deref() == Some("https://source.test"))
    );
    assert!(
        matches!(requests.next(), Some(TabEvent::ReloadRequest { source })
        if source.user_activated && source.origin.as_deref() == Some("https://source.test"))
    );
    assert!(requests.next().is_none());
}

#[test]
fn address_and_script_navigation_send_distinct_metadata_and_match_navigator() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut tab = TabSession::new(TabInit {
        id: 1,
        url: "about:blank".into(),
        viewport: (800., 600., 1.),
        dark: false,
        visible: true,
        measurer: Arc::new(HeadlessMeasurer),
        cookies: BrowserCookies::new(),
        remote_fonts: false,
        wake: Arc::new(|| {}),
    });

    let receive = |tab: &mut TabSession, path: &str| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline, "waiting for {path}");
            // 页面脚本发起的导航要由宿主轮询后才会启动新文档。
            tab.poll();
            let mut stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(e) => panic!("{e}"),
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let mut lines = BufReader::new(&stream).lines();
            let Some(Ok(request)) = lines.next() else {
                // 预连接可能没有发送请求。
                continue;
            };
            let mut headers = std::collections::HashMap::new();
            for line in lines {
                let line = line.unwrap();
                if line.is_empty() {
                    break;
                }
                let (name, value) = line.split_once(':').unwrap();
                headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
            }
            if request.split_whitespace().nth(1) != Some(path) {
                write!(
                    stream,
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
                continue;
            }
            let body = format!("<!doctype html><title>{path}</title>");
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            ).unwrap();
            drop(stream);
            wait_until_loaded(tab, Duration::from_secs(5));
            assert_eq!(tab.title(), path);
            return headers;
        }
    };

    tab.navigate_with_activation(format!("{base}/address"), false, true);
    let address = receive(&mut tab, "/address");
    assert_eq!(address["sec-fetch-site"], "none");
    assert_eq!(address["sec-fetch-user"], "?1");
    let identity = tab
        .eval_blocking(
            "[navigator.userAgent, navigator.language, navigator.languages.join(',')].join('|')"
                .into(),
            Duration::from_secs(2),
        )
        .unwrap();
    tab.eval_blocking("location.assign('/script')".into(), Duration::from_secs(2))
        .unwrap();
    let script = receive(&mut tab, "/script");
    assert_eq!(script["sec-fetch-site"], "same-origin");
    assert!(!script.contains_key("sec-fetch-user"));

    for headers in [address, script] {
        assert_eq!(headers["sec-fetch-mode"], "navigate");
        assert_eq!(headers["sec-fetch-dest"], "document");
        assert!(headers["accept"].starts_with("text/html"));
        assert_eq!(headers["accept-language"], "en-US,en;q=0.9");
        let agent = &headers["user-agent"];
        assert!(agent.contains(env!("CARGO_PKG_VERSION")));
        assert_eq!(identity, format!("{agent}|en-US|en-US,en"));
    }
}

/// 默认文字是黑色。网页没有声明支持深色时，深色系统里也必须是白底。
#[test]
fn only_pages_that_declare_dark_support_get_a_dark_canvas() {
    let white = [1.; 4];
    let dark = [18. / 255., 18. / 255., 18. / 255., 1.];
    for (style, in_light, in_dark) in [
        ("", white, white),
        ("color-scheme: light", white, white),
        ("color-scheme: light dark", white, dark),
        ("color-scheme: dark", dark, dark),
    ] {
        let mut guest = headless_guest(true);
        guest.document.load_html(
            &mut guest.runtime,
            "https://canvas.test/",
            &format!("<!doctype html><html style='{style}'>text"),
        );
        let snapshot = guest.document.snapshot();
        for (prefers_dark, expected) in [(false, in_light), (true, in_dark)] {
            let canvas = verve_layout::canvas_color(Some(&snapshot), prefers_dark);
            assert_eq!(canvas, expected, "{style:?} {prefers_dark}");
        }
    }
    assert_eq!(verve_layout::canvas_color(None, true), white);
}

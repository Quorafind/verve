use super::{Source, render};

#[test]
fn rejects_host_routes_and_search_terms_without_network() {
    for input in ["", "verve://settings", "file:///private", "not a url"] {
        assert!(render(Source::Address(input)).is_err(), "{input}");
    }
}

#[test]
fn inline_scripts_use_the_web_sandbox_and_current_layout() {
    let frame = render(Source::Html {
        base: "about:blank",
        html: r#"<div style="width:123px">Hello Verve</div><script>
            document.title = [typeof process, typeof require,
                document.querySelector("div").offsetWidth].join(":");
        </script>"#,
    })
    .expect("render inline HTML");
    assert_eq!(frame.title, "undefined:undefined:123");
    assert!(!frame.list.items.is_empty());
    #[cfg(feature = "png-output")]
    {
        assert_eq!(&frame.png[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&frame.png[16..20], &1280u32.to_be_bytes());
        assert_eq!(&frame.png[20..24], &800u32.to_be_bytes());
    }
}

#[test]
#[cfg(any(
    feature = "native-http",
    feature = "net-service",
    feature = "node-host"
))]
fn local_host_loads_css_and_script_before_capturing_layout() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::thread;
    use std::time::{Duration, Instant};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let address = listener.local_addr().expect("loopback address");
    listener.set_nonblocking(true).expect("nonblocking accept");
    let host = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut served = 0;
        while served < 3 {
            assert!(Instant::now() < deadline, "missing page requests");
            let (mut stream, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(2));
                    continue;
                }
                Err(error) => panic!("accept: {error}"),
            };
            stream.set_nonblocking(false).expect("blocking stream");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .expect("read timeout");
            let mut lines = BufReader::new(&stream).lines();
            let request = lines.next().expect("request line").expect("request");
            for header in lines {
                if header.expect("header").is_empty() {
                    break;
                }
            }
            let (mime, body) = match request.split_whitespace().nth(1) {
                Some("/") => (
                    "text/html",
                    r#"<link rel="stylesheet" href="/style.css"><p>Test</p><script src="/app.js"></script>"#,
                ),
                Some("/style.css") => ("text/css", "p { width: 137px }"),
                Some("/app.js") => (
                    "text/javascript",
                    "document.title = 'width:' + document.querySelector('p').offsetWidth",
                ),
                path => panic!("unexpected URL: {path:?}"),
            };
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .expect("send response");
            served += 1;
        }
    });
    let frame = render(Source::Address(&address.to_string())).expect("load page");
    host.join().expect("serve all requests");
    assert_eq!(frame.title, "width:137");
    assert!(!frame.list.items.is_empty());
}

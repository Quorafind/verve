use super::*;

#[test]
fn a_fetch_goes_through_the_transport_and_reads_its_answer() {
    let fake = Fake::new(|request| match request.url.path() {
        "/hello" => Answer::status(201)
            .header("Content-Type", "text/x")
            .header("X-Seen", "1")
            .chunk("hel")
            .chunk("lo"),
        _ => Answer::status(404),
    });
    let mut rt = realm(&fake);
    let result = run(
        &mut rt,
        &fake,
        "const r = await fetch('http://api.test:8080/hello?q=1#frag', { headers: { 'X-Own': 'yes' } });
         result = [r.status, r.statusText, r.headers.get('content-type'), r.headers.get('x-seen'), r.url, await r.text()];",
    );
    assert_eq!(
        result,
        r#"[201,"Created","text/x","1","http://api.test:8080/hello?q=1","hello"]"#
    );
    let requests = fake.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.method, "GET");
    // The address as it goes on the wire: no fragment.
    assert_eq!(request.url.as_str(), "http://api.test:8080/hello?q=1");
    assert_eq!(header(request, "x-own"), Some("yes"));
    // What `fetch` adds, which the transport does not.
    assert_eq!(header(request, "accept"), Some("*/*"));
    assert_eq!(header(request, "accept-language"), Some("*"));
    assert_eq!(header(request, "sec-fetch-mode"), Some("cors"));
    assert_eq!(header(request, "sec-fetch-dest"), None);
    assert_eq!(header(request, "sec-ch-ua"), None);
    assert_eq!(header(request, "user-agent"), Some("Verve"));
    assert_eq!(
        header(request, "accept-encoding"),
        Some("gzip, deflate, br")
    );
    for left_to_the_transport in ["host", "connection", "transfer-encoding"] {
        assert_eq!(header(request, left_to_the_transport), None);
    }
    assert_eq!(request.body, None);
    assert_eq!(request.route, TransportRoute::Direct);
    assert!(!request.lenient);
    assert!(request.credentials);
    assert_eq!(request.cache, CacheMode::Default);
}

#[test]
fn a_request_body_goes_whole_with_its_length() {
    let fake = Fake::new(|_| Answer::ok("posted"));
    let mut rt = realm(&fake);
    let result = run(
        &mut rt,
        &fake,
        "const r = await fetch('http://api.test/post', { method: 'POST', body: 'payload', headers: { 'content-type': 'text/plain' } });
         result = [r.status, await r.text()];",
    );
    assert_eq!(result, r#"[200,"posted"]"#);
    let request = &fake.requests()[0];
    assert_eq!(request.method, "POST");
    assert_eq!(request.body.as_deref(), Some(b"payload".as_slice()));
    assert_eq!(header(request, "content-length"), Some("7"));
    assert_eq!(header(request, "content-type"), Some("text/plain"));
}

#[test]
fn host_request_metadata_and_header_access_are_consumed_once() {
    use verve::browser_net::{RequestSource, ResourceType, as_host_resource_from};
    let fake = Fake::new(|_| Answer::ok("ok"));
    let mut rt = page_realm(&fake);
    rt.set_browser_identity("0.42.1");
    let source = script(
        "let inner;
         const outer = fetch('https://page.test/host', {
           get headers() {
             inner = fetch('https://page.test/script', {
               headers: { 'Sec-Fetch-User': '?1', 'Accept-Encoding': 'identity' }
             });
             return { 'Accept-Encoding': 'identity', 'Range': 'bytes=1-', 'User-Agent': 'Reader/1' };
           }
         });
         result = await Promise.all([outer, inner].map(async r => (await r).text()));",
    );
    as_host_resource_from(
        rt.context(),
        ResourceType::MainFrame,
        RequestSource {
            origin: None,
            user_activated: true,
            ..Default::default()
        },
        false,
        |cx| {
            cx.eval(boa_engine::Source::from_bytes(&source)).unwrap();
        },
    );
    assert_eq!(finish(&mut rt, &fake), r#"["ok","ok"]"#);
    let requests = fake.requests();
    assert_eq!(requests.len(), 2);
    let host = requests.iter().find(|r| r.url.path() == "/host").unwrap();
    assert_eq!(header(host, "sec-fetch-mode"), Some("navigate"));
    assert_eq!(header(host, "sec-fetch-user"), Some("?1"));
    assert_eq!(header(host, "sec-fetch-site"), Some("none"));
    assert_eq!(header(host, "accept-encoding"), Some("identity"));
    assert_eq!(header(host, "range"), Some("bytes=1-"));
    assert_eq!(header(host, "user-agent"), Some("Reader/1"));
    assert_eq!(header(host, "sec-ch-ua"), None);
    let inner = requests.iter().find(|r| r.url.path() == "/script").unwrap();
    assert_eq!(header(inner, "sec-fetch-dest"), Some("empty"));
    assert_eq!(header(inner, "sec-fetch-mode"), Some("cors"));
    assert_eq!(header(inner, "sec-fetch-user"), None);
    assert_eq!(header(inner, "accept-encoding"), Some("gzip, deflate, br"));
}

//! A request as bytes, and what its answer says about the connection.
//!
//! The request's own headers go out exactly as given, in order and spelled as they are. The
//! service writes only what the connection needs: the request line, `Host`, `Connection`, the
//! proxy's `Proxy-Authorization` and the framing of the body.

use url::{Position, Url};

use crate::pool::PoolKey;
use crate::{Request, Route};

/// The request's head and body, ready to write.
pub(crate) fn encode(request: &Request, key: &PoolKey) -> Vec<u8> {
    let headers = &request.headers;
    let absolute = !key.secure && matches!(key.route, Route::Proxy { .. });
    let mut head = format!(
        "{} {} HTTP/1.1\r\n",
        request.method,
        target(&request.url, absolute)
    );
    if !has(headers, "host") {
        add(&mut head, "Host", &authority(&request.url));
    }
    if !has(headers, "connection") {
        add(&mut head, "Connection", "keep-alive");
    }
    for (name, value) in headers {
        add(&mut head, name, value);
    }
    if let Route::Proxy {
        authorization: Some(authorization),
        ..
    } = &key.route
        && absolute
        && !has(headers, "proxy-authorization")
    {
        add(&mut head, "Proxy-Authorization", authorization);
    }
    if let Some(length) = content_length(request) {
        add(&mut head, "Content-Length", &length.to_string());
    }
    head.push_str("\r\n");
    let mut bytes = bytes_of(head);
    bytes.extend_from_slice(request.body.as_deref().unwrap_or_default());
    bytes
}

/// Whether the answer leaves the connection open for the next request (RFC 9112 §9.3): HTTP/1.1
/// unless a `Connection` header has `close`, HTTP/1.0 only when one has `keep-alive`.
pub(crate) fn persists(minor: u8, headers: &[(String, String)]) -> bool {
    if minor >= 1 {
        !connection_has(headers, "close")
    } else {
        connection_has(headers, "keep-alive")
    }
}

/// Whether the request asked for the connection to close after it.
pub(crate) fn closes(headers: &[(String, String)]) -> bool {
    connection_has(headers, "close")
}

fn connection_has(headers: &[(String, String)], option: &str) -> bool {
    headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("connection"))
        .flat_map(|(_, value)| value.split(','))
        .any(|token| token.trim().eq_ignore_ascii_case(option))
}

pub(crate) fn has(headers: &[(String, String)], name: &str) -> bool {
    headers
        .iter()
        .any(|(spelled, _)| spelled.eq_ignore_ascii_case(name))
}

fn add(head: &mut String, name: &str, value: &str) {
    head.push_str(name);
    head.push_str(": ");
    head.push_str(value);
    head.push_str("\r\n");
}

/// The length to send: the body's, or `0` for a `POST` or `PUT` with none, as browsers send it.
pub(crate) fn content_length(request: &Request) -> Option<usize> {
    let framed =
        has(&request.headers, "content-length") || has(&request.headers, "transfer-encoding");
    let empty_send = ["POST", "PUT"]
        .iter()
        .any(|method| request.method.eq_ignore_ascii_case(method));
    match &request.body {
        _ if framed => None,
        Some(body) => Some(body.len()),
        None => empty_send.then_some(0),
    }
}

/// What `Host` says: the host, and the port when it is not the scheme's own.
pub(crate) fn authority(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default();
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    }
}

/// The request-target: the path and query, or the whole URL (without credentials or fragment)
/// to a proxy that forwards it.
fn target(url: &Url, absolute: bool) -> String {
    let path = &url[Position::BeforePath..Position::AfterQuery];
    if absolute {
        format!("{}://{}{path}", url.scheme(), authority(url))
    } else {
        path.to_owned()
    }
}

/// A head's bytes: a header is a byte string, each character a byte, as Node writes it; text
/// beyond Latin-1 goes out as UTF-8.
pub(crate) fn bytes_of(head: String) -> Vec<u8> {
    if head.chars().all(|c| u32::from(c) <= 0xff) {
        head.chars().map(|c| c as u8).collect()
    } else {
        head.into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CacheMode;

    fn request(method: &str, url: &str, headers: &[(&str, &str)], body: Option<&[u8]>) -> Request {
        Request {
            id: 1,
            method: method.to_owned(),
            url: Url::parse(url).unwrap(),
            headers: headers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            body: body.map(<[u8]>::to_vec),
            route: Route::Direct,
            lenient: false,
            credentials: false,
            cache: CacheMode::Default,
            partition: String::new(),
        }
    }

    fn text(request: &Request) -> String {
        let key = PoolKey::of(request).unwrap();
        String::from_utf8(encode(request, &key)).unwrap()
    }

    #[test]
    fn a_request_is_written_with_its_own_headers_as_given() {
        let get = request(
            "GET",
            "http://a.test:8080/p?q=1#frag",
            &[("accept", "*/*"), ("X-Mixed-Case", "kept")],
            None,
        );
        assert_eq!(
            text(&get),
            "GET /p?q=1 HTTP/1.1\r\nHost: a.test:8080\r\nConnection: keep-alive\r\n\
             accept: */*\r\nX-Mixed-Case: kept\r\n\r\n"
        );
    }

    #[test]
    fn host_names_the_port_only_when_it_is_not_the_default_and_brackets_a_v6_address() {
        let secure = request("GET", "https://[::1]:443/", &[], None);
        assert!(text(&secure).contains("\r\nHost: [::1]\r\n"));
        let other = request("GET", "https://[::1]:8443/", &[], None);
        assert!(text(&other).contains("\r\nHost: [::1]:8443\r\n"));
    }

    #[test]
    fn a_body_is_framed_by_its_length_unless_the_request_framed_it() {
        let post = request("POST", "http://a.test/", &[], Some(b"abc"));
        assert!(text(&post).ends_with("Content-Length: 3\r\n\r\nabc"));
        let empty = request("PUT", "http://a.test/", &[], None);
        assert!(text(&empty).ends_with("Content-Length: 0\r\n\r\n"));
        let own = request(
            "POST",
            "http://a.test/",
            &[("content-length", "3")],
            Some(b"abc"),
        );
        assert_eq!(text(&own).matches("ength").count(), 1);
        let get = request("GET", "http://a.test/", &[], None);
        assert!(!text(&get).contains("Content-Length"));
    }

    #[test]
    fn a_proxy_gets_the_whole_url_for_http_and_its_authorization() {
        let mut get = request("GET", "http://user:pw@a.test:81/p?q#f", &[], None);
        get.route = Route::Proxy {
            host: "proxy.test".to_owned(),
            port: 3128,
            authorization: Some("Basic Zm9v".to_owned()),
        };
        let wire = text(&get);
        assert!(wire.starts_with("GET http://a.test:81/p?q HTTP/1.1\r\n"));
        assert!(wire.contains("\r\nProxy-Authorization: Basic Zm9v\r\n"));
        get.url = Url::parse("https://a.test/p").unwrap();
        let wire = text(&get);
        assert!(wire.starts_with("GET /p HTTP/1.1\r\n"));
        assert!(!wire.contains("Proxy-Authorization"));
    }

    #[test]
    fn a_connection_persists_by_its_version_and_connection_header() {
        let connection = |value: &str| vec![("Connection".to_owned(), value.to_owned())];
        assert!(persists(1, &[]));
        assert!(!persists(1, &connection("close")));
        assert!(!persists(1, &connection("Upgrade, Close")));
        assert!(!persists(0, &[]));
        assert!(persists(0, &connection("Keep-Alive")));
        assert!(!persists(0, &connection("close")));
    }
}

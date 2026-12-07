//! Which connections an HTTP client agent keeps for its next request to the same origin.
//!
//! A connection the server closes is not one to send the next request on: it has hung up, or is
//! about to, before the request gets there. A page sends its first stylesheet the moment the
//! document has arrived, so on a server that answers HTTP/1.0 and hangs up (Python's
//! `http.server`) that request failed and the page had no styles.

use boa_engine::{Context, JsResult, JsValue};

use crate::native::get;

/// Whether the server keeps the connection after `response` (the client's incoming message), its
/// `Connection` header `connection`: see [`persists`].
pub(crate) fn kept(response: &JsValue, connection: &JsValue, cx: &mut Context) -> JsResult<bool> {
    let minor = get(response, "httpVersionMinor", cx)?
        .as_number()
        .unwrap_or(1.);
    let connection = if connection.is_string() {
        crate::print(connection)
    } else {
        String::new()
    };
    Ok(persists(minor as u8, &connection))
}

/// Whether a connection persists after a response of HTTP/1.`minor` with this `Connection`
/// header (RFC 9112 §9.3): HTTP/1.1 unless the header has `close`, HTTP/1.0 only when it has
/// `keep-alive`.
fn persists(minor: u8, connection: &str) -> bool {
    let has = |option: &str| {
        connection
            .split(',')
            .any(|token| token.trim().eq_ignore_ascii_case(option))
    };
    if minor >= 1 {
        !has("close")
    } else {
        has("keep-alive")
    }
}

/// Whether an idle pooled socket can take a request. One the server hung up on while it waited
/// has ended its own side too, though it is not closed yet: a request written to it fails.
pub(crate) fn reusable(socket: &JsValue, cx: &mut Context) -> JsResult<bool> {
    Ok(!get(socket, "destroyed", cx)?.to_boolean() && get(socket, "writable", cx)?.to_boolean())
}

#[cfg(test)]
mod tests {
    use super::persists;

    #[test]
    fn a_connection_persists_by_its_version_and_connection_header() {
        assert!(persists(1, ""));
        assert!(!persists(1, "close"));
        assert!(!persists(1, "Upgrade, Close"));
        assert!(!persists(0, ""));
        assert!(persists(0, "keep-alive"));
        assert!(persists(0, "Keep-Alive"));
        assert!(!persists(0, "close"));
    }
}

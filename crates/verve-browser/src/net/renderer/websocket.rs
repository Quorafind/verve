//! Host-authoritative WebSocket proxy for isolated renderer processes.
//!
//! All `ws:` / `wss:` connections from a page (and its workers) cross the host pipe through this
//! module so the browser host enforces:
//! - URL / subprotocol validation and connection/frame budgets
//! - `Protection`, `chrome.declarativeNetRequest` (`ResourceType::WebSocket`), and `chrome.webRequest`
//! - Profile proxy routing (`CONNECT` tunnels without exposing credentials to the renderer)
//! - Authoritative `Origin` stamping and `Cookie` / `Set-Cookie` handling (including `HttpOnly`)
//! - RFC 6455 `101 Switching Protocols` handshake verification over `verve-net`'s `rustls` dialer

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use url::Url;
use verve::browser_net::{CookieJar, ResourceType};
use verve::transport::preconnect_route;
use verve_net::{NetService, UpgradeRequest, UpgradeSink};

use super::intercept::{
    RequestDecision, ResponseIntercept, intercept_request, intercept_response_head,
};
use super::{BODY_PIECE, MAX_HEAD, Response};
use crate::cookies::BrowserCookies;
use crate::net::{next_host_request, route_of};

pub(super) const MAX_WEBSOCKETS: usize = 64;
pub(super) const MAX_WS_PROTOCOLS: usize = 32;
const MAX_PROTOCOL_BYTES: usize = 256;
pub(super) const MAX_WS_WRITE_PIECE: usize = BODY_PIECE;

type SendResponse = Arc<dyn Fn(Response) + Send + Sync>;
type WsJobs = Arc<Mutex<HashMap<u64, u64>>>;

#[derive(Serialize, Deserialize)]
pub(crate) struct WsHop {
    pub id: u64,
    pub url: String,
    #[serde(deserialize_with = "read_protocols")]
    pub protocols: Vec<String>,
}

fn read_protocols<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Vec<String>, D::Error> {
    struct Visitor;
    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = Vec<String>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("bounded WebSocket subprotocols")
        }

        fn visit_seq<S: serde::de::SeqAccess<'de>>(
            self,
            mut seq: S,
        ) -> Result<Vec<String>, S::Error> {
            let count = seq.size_hint().unwrap_or_default();
            if count > MAX_WS_PROTOCOLS {
                return Err(serde::de::Error::invalid_length(count, &self));
            }
            let mut protocols = Vec::with_capacity(count);
            while let Some(item) = seq.next_element()? {
                if protocols.len() == MAX_WS_PROTOCOLS {
                    return Err(serde::de::Error::invalid_length(
                        MAX_WS_PROTOCOLS + 1,
                        &self,
                    ));
                }
                protocols.push(item);
            }
            Ok(protocols)
        }
    }
    de.deserialize_seq(Visitor)
}

#[derive(Default)]
pub(super) struct WsTable {
    jobs: WsJobs,
}

impl WsTable {
    pub(super) fn cancel_all(&self, service: &NetService) {
        let jobs = std::mem::take(&mut *self.jobs.lock().unwrap_or_else(PoisonError::into_inner));
        for remote in jobs.into_values() {
            service.cancel_upgrade(remote);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn open(
        &self,
        service: &Arc<NetService>,
        tab_id: u64,
        committed_url: &str,
        proxy: Option<&verve::ProxyEnv>,
        cookies: &BrowserCookies,
        send: &SendResponse,
        hop: WsHop,
    ) -> io::Result<()> {
        if hop.id == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "zero renderer websocket id",
            ));
        }
        let fail = || {
            (send)(Response::WsFail(hop.id));
            Ok(())
        };
        let Some((ws_url, http_equiv)) = parse_ws_urls(&hop.url) else {
            return fail();
        };
        if !valid_protocols(&hop.protocols) {
            return fail();
        }
        let Some(route) = preconnect_route(&http_equiv, proxy) else {
            return fail();
        };
        let (key, expected_accept) = verve::transport::websocket_key_pair();
        let mut headers =
            build_upgrade_headers(committed_url, &http_equiv, &key, &hop.protocols, cookies);
        let intercept = match intercept_request(
            tab_id,
            committed_url,
            &http_equiv,
            "GET",
            ResourceType::WebSocket,
            &mut headers,
            cookies,
        ) {
            RequestDecision::Continue(resp_intercept) => resp_intercept,
            _ => return fail(),
        };

        let remote = {
            let mut jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
            if jobs.contains_key(&hop.id) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "duplicate renderer websocket id",
                ));
            }
            if jobs.len() >= MAX_WEBSOCKETS {
                return fail();
            }
            let remote = next_host_request();
            jobs.insert(hop.id, remote);
            remote
        };

        let sink = WsRelay {
            id: hop.id,
            remote,
            expected_accept,
            offered: hop.protocols,
            http_equiv,
            cookies: cookies.clone(),
            intercept,
            jobs: Arc::clone(&self.jobs),
            send: Arc::clone(send),
        };
        let request = UpgradeRequest {
            id: remote,
            url: ws_url,
            headers,
            route: route_of(route),
        };
        service.open_upgrade(request, Box::new(sink));
        Ok(())
    }

    pub(super) fn write(
        &self,
        service: &NetService,
        send: &SendResponse,
        id: u64,
        bytes: Vec<u8>,
    ) -> io::Result<()> {
        if id == 0 || bytes.len() > MAX_WS_WRITE_PIECE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid renderer websocket write",
            ));
        }
        let remote = self
            .jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
            .copied();
        if let Some(remote) = remote
            && !service.write_upgrade(remote, bytes)
        {
            self.cancel(service, id)?;
            (send)(Response::WsFail(id));
        }
        Ok(())
    }

    pub(super) fn close(&self, service: &NetService, id: u64) -> io::Result<()> {
        if id == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "zero renderer websocket id",
            ));
        }
        let remote = self
            .jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
            .copied();
        if let Some(remote) = remote {
            service.close_upgrade(remote);
        }
        Ok(())
    }

    pub(super) fn cancel(&self, service: &NetService, id: u64) -> io::Result<()> {
        if id == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "zero renderer websocket id",
            ));
        }
        let remote = self
            .jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        if let Some(remote) = remote {
            service.cancel_upgrade(remote);
        }
        Ok(())
    }
}

struct WsRelay {
    id: u64,
    remote: u64,
    expected_accept: String,
    offered: Vec<String>,
    http_equiv: Url,
    cookies: BrowserCookies,
    intercept: ResponseIntercept,
    jobs: WsJobs,
    send: SendResponse,
}

impl WsRelay {
    fn is_live(&self) -> bool {
        self.jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&self.id)
            == Some(&self.remote)
    }

    fn finish(&self, response: Response) {
        let mut jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        if jobs.get(&self.id) == Some(&self.remote) {
            jobs.remove(&self.id);
            drop(jobs);
            (self.send)(response);
        }
    }
}

impl UpgradeSink for WsRelay {
    fn head(&mut self, status: u16, _reason: String, mut headers: Vec<(String, String)>) -> bool {
        if !self.is_live() {
            return false;
        }
        // Strip and store response cookies on the host; never leak `Set-Cookie` to the renderer.
        headers.retain(|(name, line)| {
            if name.eq_ignore_ascii_case("set-cookie") {
                self.cookies
                    .store(&self.http_equiv, line.trim_matches([' ', '\t', '\r', '\n']));
                return false;
            }
            !name.eq_ignore_ascii_case("set-cookie2")
        });
        if !matches!(
            intercept_response_head(&self.intercept, status, &mut headers),
            Ok(None)
        ) {
            self.finish(Response::WsFail(self.id));
            return false;
        }
        let Some(selected) =
            validate_handshake(status, &headers, &self.expected_accept, &self.offered)
        else {
            self.finish(Response::WsFail(self.id));
            return false;
        };
        if !self.is_live() {
            return false;
        }
        (self.send)(Response::WsOpen(self.id, selected));
        true
    }

    fn data(&mut self, bytes: Vec<u8>) {
        if self.is_live() && !bytes.is_empty() {
            (self.send)(Response::WsData(self.id, bytes));
        }
    }

    fn closed(self: Box<Self>) {
        self.finish(Response::WsClosed(self.id));
    }

    fn fail(self: Box<Self>, _code: &str, _message: String) {
        self.finish(Response::WsFail(self.id));
    }
}

impl Drop for WsRelay {
    fn drop(&mut self) {
        self.finish(Response::WsFail(self.id));
    }
}

fn parse_ws_urls(raw: &str) -> Option<(Url, Url)> {
    if raw.len() > MAX_HEAD {
        return None;
    }
    let ws = Url::parse(raw).ok()?;
    let http_scheme = match ws.scheme() {
        "ws" => "http",
        "wss" => "https",
        _ => return None,
    };
    if ws.host().is_none()
        || !ws.username().is_empty()
        || ws.password().is_some()
        || ws.fragment().is_some()
    {
        return None;
    }
    let mut http_equiv = ws.clone();
    http_equiv.set_scheme(http_scheme).ok()?;
    Some((ws, http_equiv))
}

fn valid_protocols(protocols: &[String]) -> bool {
    let mut seen = HashSet::with_capacity(protocols.len());
    for proto in protocols {
        if proto.is_empty()
            || proto.len() > MAX_PROTOCOL_BYTES
            || !proto
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
            || !seen.insert(proto.as_str())
        {
            return false;
        }
    }
    true
}

fn build_upgrade_headers(
    committed_url: &str,
    http_equiv: &Url,
    key: &str,
    protocols: &[String],
    cookies: &BrowserCookies,
) -> Vec<(String, String)> {
    let mut headers = vec![
        ("Connection".into(), "Upgrade".into()),
        ("Upgrade".into(), "websocket".into()),
        ("Sec-WebSocket-Version".into(), "13".into()),
        ("Sec-WebSocket-Key".into(), key.to_owned()),
    ];
    if !protocols.is_empty() {
        headers.push(("Sec-WebSocket-Protocol".into(), protocols.join(", ")));
    }
    if let Ok(parsed) = Url::parse(committed_url)
        && matches!(parsed.scheme(), "http" | "https" | "chrome-extension")
    {
        headers.push(("Origin".into(), parsed.origin().ascii_serialization()));
    }
    let cookie = cookies.header(http_equiv);
    if !cookie.is_empty() {
        headers.push(("Cookie".into(), cookie));
    }
    headers
}

fn validate_handshake(
    status: u16,
    headers: &[(String, String)],
    expected_accept: &str,
    offered: &[String],
) -> Option<String> {
    if status != 101 {
        return None;
    }
    let find = |needle: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(needle))
            .map(|(_, v)| v.trim())
    };
    if find("sec-websocket-accept") != Some(expected_accept) {
        return None;
    }
    if !find("upgrade").is_some_and(|v| v.eq_ignore_ascii_case("websocket")) {
        return None;
    }
    if !find("connection").is_some_and(|v| {
        v.split(',')
            .any(|token| token.trim().eq_ignore_ascii_case("upgrade"))
    }) {
        return None;
    }
    if find("sec-websocket-extensions").is_some() {
        return None;
    }
    let selected = find("sec-websocket-protocol").unwrap_or("");
    if !selected.is_empty() && !offered.iter().any(|p| p == selected) {
        return None;
    }
    if !offered.is_empty() && selected.is_empty() {
        return None;
    }
    Some(selected.to_owned())
}

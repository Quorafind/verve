//! A hop sent through the realm's [`Transport`] in place of `http.request`: how it goes out, and
//! how what the transport says of it reaches the fetch. The transport's answer comes through the
//! realm's inbox ([`crate::browser_net`]) with the id the hop was sent with, and
//! [`crate::browser_net`]'s `hear` hands it to [`Flight::heard`]: the head is what `on_response`
//! reads off a message, a chunk is a message's `data`, the end its `end`, a failure its `error`.

use std::sync::Arc;

use boa_engine::heap::HeapVal;
use boa_engine::{Context, JsObject, JsResult};

use super::{
    Source, agent, answered, body_end, chosen_route, fail, feed, plain_error, stale, wire_header,
    with,
};
use crate::browser_net::{Inbound, ResponseHead, Route, fresh_id, inbox};
use crate::streams::error_value;
use crate::transport::{Transport, TransportReply, TransportRequest, TransportRoute};

/// A hop out on the transport: the fetch it belongs to, and which of the fetch's hops it is.
#[derive(Clone)]
pub(crate) struct Flight {
    id: u64,
    fetch: JsObject,
    hop: u32,
    /// The head has come: a second one is not heard.
    headed: bool,
    transport: Arc<dyn Transport>,
}

/// The transport this fetch's hop goes through: the realm's, for an `http:` or `https:` address.
pub(super) fn transport_for(fetch: &JsObject, cx: &Context) -> Option<Arc<dyn Transport>> {
    let transport = crate::shared(cx).browser.borrow().transport.clone()?;
    with(fetch, |f| matches!(f.hop.url.scheme(), "http" | "https")).then_some(transport)
}

/// The hop sent as `id`, while it is out.
pub(crate) fn of(id: u64, cx: &Context) -> Option<Flight> {
    crate::shared(cx).browser.borrow().flights.get(&id).cloned()
}

/// Sends the fetch's hop through `transport`; `wire` is its headers as `wire_list` finished them.
pub(super) fn start(
    fetch: &JsObject,
    transport: Arc<dyn Transport>,
    wire: &[(String, String)],
    cx: &mut Context,
) -> JsResult<()> {
    let mut url = with(fetch, |f| f.hop.url.clone());
    let route = route_of(fetch, &url, cx)?;
    url.set_fragment(None);
    let id = fresh_id();
    let lenient = crate::browser_net::web_page(cx);
    let (request, hop) = with(fetch, |f| {
        f.request = HeapVal::undefined();
        f.message = HeapVal::undefined();
        let hop = &mut f.hop;
        hop.ticket = Some(id);
        let (method, body) = hop.outgoing();
        let request = TransportRequest {
            id,
            method,
            url,
            headers: agent::spelled(wire, hop.spelled.as_deref()),
            body,
            route,
            lenient,
            credentials: hop.credentials(),
            cache: hop.cache,
        };
        (request, hop.sends)
    });
    let flight = Flight {
        id,
        fetch: fetch.clone(),
        hop,
        headed: false,
        transport: Arc::clone(&transport),
    };
    crate::shared(cx)
        .browser
        .borrow_mut()
        .flights
        .insert(id, flight);
    transport.start(request, TransportReply::new(id, inbox(cx)));
    Ok(())
}

/// How the hop reaches its server: what the host chose for it, else the realm's own proxy
/// configuration, which `http.request` reads for the realm's `fetch` the same way (`NO_PROXY`,
/// and `HTTP_PROXY` for `https:` when there is no `HTTPS_PROXY`).
fn route_of(fetch: &JsObject, url: &url::Url, cx: &mut Context) -> JsResult<TransportRoute> {
    let refused = |message: &str, cx: &mut Context| {
        crate::native::coded_error(cx, message, "ERR_PROXY_INVALID_CONFIG")
    };
    match chosen_route(fetch, url) {
        Route::Direct => Ok(TransportRoute::Direct),
        Route::Via { host, port } => Ok(TransportRoute::Proxy {
            host,
            port,
            authorization: None,
        }),
        Route::Unsupported(message) => Err(refused(&message, cx)),
        Route::Realm => {
            let Some(config) = crate::network::proxy_config(cx) else {
                return Ok(TransportRoute::Direct);
            };
            let https = url.scheme() == "https";
            let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
            let port = url
                .port_or_known_default()
                .unwrap_or(if https { 443 } else { 80 });
            match config.route(https, true, host, port) {
                None => Ok(TransportRoute::Direct),
                Some(Ok(proxy)) => Ok(TransportRoute::Proxy {
                    host: proxy.host,
                    port: proxy.port,
                    authorization: proxy.authorization,
                }),
                Some(Err(message)) => Err(refused(&message, cx)),
            }
        }
    }
}

/// Asks the transport for one more chunk of the hop sent as `id`, if it is still out.
pub(super) fn pull(id: u64, cx: &Context) {
    if let Some(flight) = of(id, cx) {
        flight.transport.pull(id);
    }
}

/// Tells the transport nobody wants the hop sent as `id` any more, if it is still out.
pub(super) fn cancel(id: u64, cx: &Context) {
    if let Some(flight) = forget(id, cx) {
        flight.transport.cancel(id);
    }
}

/// The hop is over, the transport having said so: it is no longer out, and not told to stop.
fn forget(id: u64, cx: &Context) -> Option<Flight> {
    crate::shared(cx).browser.borrow_mut().flights.remove(&id)
}

impl Flight {
    /// What the transport said of the hop. Anything a hop the fetch has moved past says is
    /// dropped, and the transport is told to stop.
    pub(crate) fn heard(self, what: Inbound, cx: &mut Context) {
        let result = if stale(&self.fetch, self.hop) {
            cancel(self.id, cx);
            Ok(())
        } else {
            self.listen(what, cx)
        };
        if let Err(error) = result {
            let cause = error_value(error, cx);
            fail(&self.fetch, cause, cx);
        }
    }

    fn listen(&self, what: Inbound, cx: &mut Context) -> JsResult<()> {
        match what {
            Inbound::Head(head) => self.head(head, cx),
            Inbound::Chunk(bytes) => self.chunk(&bytes, cx),
            Inbound::End => {
                forget(self.id, cx);
                body_end(&self.fetch, cx)
            }
            Inbound::Broke { code, message } => {
                forget(self.id, cx);
                let cause = plain_error(cx, &message, Some(&code));
                fail(&self.fetch, cause, cx);
                Ok(())
            }
            Inbound::Fail(_) | Inbound::Request(_) | Inbound::Response(_) => Ok(()),
        }
    }

    /// The head, with its names and values as a message's raw headers are read.
    fn head(&self, head: ResponseHead, cx: &mut Context) -> JsResult<()> {
        let first = crate::shared(cx)
            .browser
            .borrow_mut()
            .flights
            .get_mut(&self.id)
            .is_some_and(|flight| !std::mem::replace(&mut flight.headed, true));
        if !first {
            return Ok(());
        }
        let headers = head.headers.iter().map(wire_header).collect();
        let head = ResponseHead { headers, ..head };
        answered(&self.fetch, self.hop, Source::Transport(self.id), head, cx)
    }

    /// A chunk of the body, which answers the pull that asked for it.
    fn chunk(&self, bytes: &[u8], cx: &mut Context) -> JsResult<()> {
        // No pull is out now; the stream's queue may ask for the next one as it takes this.
        with(&self.fetch, |f| f.hop.paused = true);
        if let Some((_, false)) = feed(&self.fetch, bytes, cx)? {
            // It decoded to nothing, a coding's header: the pull that asked is not answered.
            with(&self.fetch, |f| f.hop.paused = false);
            pull(self.id, cx);
        }
        Ok(())
    }
}

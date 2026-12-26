//! What `fetch` takes and gives: a `Request` taken apart into what is sent ([`Outgoing`]), and
//! a `Response` made of what came back ([`Fetched`]). [`crate::network::fetch`] sends the one and
//! answers with the other.

use boa_engine::heap::HeapObj;
use boa_engine::{Context, JsData, JsObject, JsResult, JsValue};
use boa_heap::Trace;

use super::{
    Body, Request, classes, header_spellings, headers_list, is_disturbed_or_locked, new_headers,
    read_all, with_body,
};
use crate::native::type_error;

#[derive(Trace, JsData)]
pub(super) struct Response {
    pub(super) body: Body,
    #[boa_heap(ignore)]
    pub(super) used: bool,
    pub(super) headers: HeapObj,
    #[boa_heap(ignore)]
    pub(super) status: u16,
    #[boa_heap(ignore)]
    pub(super) status_text: String,
    #[boa_heap(ignore)]
    pub(super) kind: &'static str,
    #[boa_heap(ignore)]
    pub(super) url: String,
    #[boa_heap(ignore)]
    pub(super) redirected: bool,
    #[boa_heap(ignore)]
    pub(super) cross_origin_redirect: Option<bool>,
}

/// A `Request`'s `cache` mode, the `RequestCache` enum: how the request may use an HTTP cache.
/// `fetch` carries it to the [`TransportRequest`](crate::transport::TransportRequest) of each
/// hop and heeds it nowhere else.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CacheMode {
    /// `default`: the cache is used as HTTP's rules say, and revalidated when it is stale.
    #[default]
    Default,
    /// `no-store`: the cache is neither read nor written.
    NoStore,
    /// `reload`: the cache is not read, and the response is stored.
    Reload,
    /// `no-cache`: a stored response is revalidated before it is used.
    NoCache,
    /// `force-cache`: a stored response is used, stale or not, and the network only when there
    /// is none.
    ForceCache,
    /// `only-if-cached`: a stored response is used, and the network never is.
    OnlyIfCached,
}

impl CacheMode {
    /// The mode `name` spells; any other name, which a `Request` has refused already, is `default`.
    fn of(name: &str) -> Self {
        match name {
            "no-store" => Self::NoStore,
            "reload" => Self::Reload,
            "no-cache" => Self::NoCache,
            "force-cache" => Self::ForceCache,
            "only-if-cached" => Self::OnlyIfCached,
            _ => Self::Default,
        }
    }
}

/// A request as `fetch` sends it: `new Request(input, init)` made and taken apart, its body
/// taken (the request is used up, as one handed to `fetch` is).
pub(crate) struct Outgoing {
    pub url: String,
    pub method: String,
    pub redirect: String,
    /// The `Request`'s `mode` and `credentials`, which only a page's request heeds.
    pub mode: String,
    pub credentials: String,
    pub cache: CacheMode,
    pub headers: Vec<(String, String)>,
    /// How the headers' names were first given, which a page's request goes out with.
    pub spelled: Vec<String>,
    /// The `Request`'s `referrer` (`about:client`, empty, or an address) and its policy.
    pub referrer: String,
    pub referrer_policy: String,
    pub body: OutgoingBody,
    pub signal: JsValue,
}

/// An outgoing body: bytes already, or a stream still to read.
pub(crate) enum OutgoingBody {
    None,
    Bytes(Vec<u8>),
    Stream(JsObject),
}

/// `fetch(input, init)`'s request, checked as `new Request(input, init)` checks it.
/// `allow_credentials` is true only for `XMLHttpRequest`, whose URL may carry credentials.
pub(crate) fn outgoing(
    input: &JsValue,
    init: &JsValue,
    allow_credentials: bool,
    context: &mut Context,
) -> JsResult<Outgoing> {
    let request = if allow_credentials {
        super::make_request_object(context, input, init, true)?
    } else {
        let class = classes(context)?.request.to_js_object();
        class.construct(&[input.clone(), init.clone()], None, context)?
    };
    let body = with_body(&request, |body, used| {
        if *used || matches!(body, Body::Stream(s) if is_disturbed_or_locked(&s.to_js_object())) {
            return Err(type_error("Body is unusable: Body has already been read"));
        }
        let taken = std::mem::replace(body, Body::Empty);
        *used = !matches!(taken, Body::Empty);
        Ok(match taken {
            Body::Empty => OutgoingBody::None,
            Body::Bytes(bytes) => OutgoingBody::Bytes(bytes.into_vec()),
            Body::Stream(stream) => OutgoingBody::Stream(stream.to_js_object()),
        })
    })
    .expect("a body")?;
    let r = request.downcast_ref::<Request>().expect("a Request");
    Ok(Outgoing {
        url: r.fields.url.clone(),
        method: r.fields.method.clone(),
        redirect: r.fields.redirect.clone(),
        mode: r.fields.mode.clone(),
        credentials: r.fields.credentials.clone(),
        cache: CacheMode::of(&r.fields.cache),
        headers: headers_list(&r.headers.to_js_object()),
        spelled: header_spellings(&r.headers.to_js_object()),
        referrer: r.fields.referrer.clone(),
        referrer_policy: r.fields.referrer_policy.clone(),
        body,
        signal: r.signal.to_js_value(),
    })
}

/// Every chunk of `stream`, read and joined: a promise of a `Uint8Array`.
pub(crate) fn read_stream(stream: &JsObject, context: &mut Context) -> JsResult<JsValue> {
    read_all(context, stream)
}

/// A response that came from somewhere: the network, a `data:` or a `blob:` address. Its
/// headers are immutable, as a fetched response's are; `body` is `None` for a null body.
pub(crate) struct Fetched {
    /// `basic`, `cors`, `opaque` or `opaqueredirect`: what the same-origin policy left of it.
    pub kind: &'static str,
    pub status: u16,
    pub status_text: String,
    pub headers: Vec<(String, String)>,
    pub url: String,
    pub redirected: bool,
    pub cross_origin_redirect: Option<bool>,
    pub body: Option<FetchedBody>,
}

/// Reports whether a followed HTTP(S) redirect crossed the initial URL's origin.
///
/// `None` means the object is not a network response with known provenance.
/// This does not determine whether the response is same-origin with its caller.
pub fn fetch_cross_origin_redirect(response: &JsObject) -> Option<bool> {
    response
        .downcast_ref::<Response>()
        .and_then(|response| response.cross_origin_redirect)
}

pub(crate) enum FetchedBody {
    Bytes(Vec<u8>),
    Stream(JsObject),
}

pub(crate) fn fetched_response(fetched: Fetched, cx: &mut Context) -> JsResult<JsObject> {
    let proto = classes(cx)?.response_proto.to_js_object();
    let headers = new_headers(cx, fetched.headers, super::Guard::Immutable)?;
    let data = Response {
        body: match fetched.body {
            None => Body::Empty,
            Some(FetchedBody::Bytes(bytes)) => Body::Bytes(bytes.into()),
            Some(FetchedBody::Stream(stream)) => Body::Stream(HeapObj::from(stream)),
        },
        used: false,
        headers: HeapObj::from(headers),
        status: fetched.status,
        status_text: fetched.status_text,
        kind: fetched.kind,
        url: fetched.url,
        redirected: fetched.redirected,
        cross_origin_redirect: fetched.cross_origin_redirect,
    };
    Ok(JsObject::from_proto_and_data_in(
        Some(proto),
        data,
        cx.heap_mut(),
    ))
}

//! `HTMLAnchorElement` and `HTMLAreaElement`: the link's parts, read and written as a URL's.

use boa_engine::{Context, JsResult, JsValue};
use verve::native::{arg_text, js_text};

use super::Reflect;
use crate::bind::node::{read_dom, with_dom};
use crate::bind::{Accessor, Method, node_of};
use crate::state::shared;

/// The anchor's `href`, resolved against the document's address; `None` when it has none or it
/// does not parse.
fn anchor_url(this: &JsValue, context: &Context) -> Option<url::Url> {
    let id = node_of(this).ok()?;
    let href = read_dom(context, |dom| dom.get_attr(id, "href"))?;
    shared(context).borrow().base_url().join(href.trim()).ok()
}

/// Changes one part of the anchor's URL, as setting `a.pathname` does.
fn set_anchor_part(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
    part: fn(&mut url::Url, &str),
) -> JsResult<JsValue> {
    let id = node_of(this)?;
    let value = arg_text(args, 0, context)?;
    if let Some(mut url) = anchor_url(this, context) {
        part(&mut url, &value);
        with_dom(context, |dom| dom.set_attr(id, "href", url.as_str()));
    }
    Ok(JsValue::undefined())
}

macro_rules! url_part {
    ($name:literal => $get:expr, $set:expr) => {
        (
            $name,
            Some(|this, _, cx| {
                let part: fn(&url::Url) -> String = $get;
                Ok(js_text(
                    &anchor_url(this, cx).map(|u| part(&u)).unwrap_or_default(),
                ))
            }),
            Some(|this, args, cx| set_anchor_part(this, args, cx, $set)),
        )
    };
}

/// One part of a URL: its property name, and how it reads from the URL.
pub type UrlPart = (&'static str, fn(&url::Url) -> String);

/// The parts of a URL as `location` and an `<a>` answer them.
pub fn url_parts() -> [UrlPart; 9] {
    [
        ("protocol", |u| format!("{}:", u.scheme())),
        ("host", |u| match (u.host_str(), u.port()) {
            (Some(h), Some(p)) => format!("{h}:{p}"),
            (Some(h), None) => h.to_owned(),
            _ => String::new(),
        }),
        ("hostname", |u| u.host_str().unwrap_or("").to_owned()),
        ("port", |u| {
            u.port().map(|p| p.to_string()).unwrap_or_default()
        }),
        ("pathname", |u| u.path().to_owned()),
        ("search", |u| {
            u.query()
                .filter(|q| !q.is_empty())
                .map(|q| format!("?{q}"))
                .unwrap_or_default()
        }),
        ("hash", |u| {
            u.fragment()
                .filter(|f| !f.is_empty())
                .map(|f| format!("#{f}"))
                .unwrap_or_default()
        }),
        ("origin", |u| u.origin().ascii_serialization()),
        ("href", |u| u.to_string()),
    ]
}

pub(super) const ANCHOR_ACCESSORS: &[Accessor] = &[
    (
        "href",
        Some(|this, _, cx| match anchor_url(this, cx) {
            Some(url) => Ok(js_text(url.as_str())),
            None => {
                let id = node_of(this)?;
                Ok(js_text(
                    &read_dom(cx, |dom| dom.get_attr(id, "href")).unwrap_or_default(),
                ))
            }
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let value = arg_text(args, 0, cx)?;
            with_dom(cx, |dom| dom.set_attr(id, "href", &value));
            Ok(JsValue::undefined())
        }),
    ),
    url_part!("protocol" => |u| format!("{}:", u.scheme()), |u, v| { let _ = u.set_scheme(v.trim_end_matches(':')); }),
    url_part!("host" => |u| match (u.host_str(), u.port()) {
        (Some(h), Some(p)) => format!("{h}:{p}"),
        (Some(h), None) => h.to_owned(),
        _ => String::new(),
    }, |u, v| { let (host, port) = v.split_once(':').map_or((v, None), |(h, p)| (h, p.parse().ok())); let _ = u.set_host(Some(host)); let _ = u.set_port(port); }),
    url_part!("hostname" => |u| u.host_str().unwrap_or("").to_owned(), |u, v| { let _ = u.set_host(Some(v)); }),
    url_part!("port" => |u| u.port().map(|p| p.to_string()).unwrap_or_default(), |u, v| { let _ = u.set_port(v.parse().ok()); }),
    url_part!("pathname" => |u| u.path().to_owned(), |u, v| u.set_path(v)),
    url_part!("search" => |u| u.query().filter(|q| !q.is_empty()).map(|q| format!("?{q}")).unwrap_or_default(), |u, v| u.set_query(Some(v.trim_start_matches('?')).filter(|q| !q.is_empty()))),
    url_part!("hash" => |u| u.fragment().filter(|f| !f.is_empty()).map(|f| format!("#{f}")).unwrap_or_default(), |u, v| u.set_fragment(Some(v.trim_start_matches('#')).filter(|f| !f.is_empty()))),
    url_part!("username" => |u| u.username().to_owned(), |u, v| { let _ = u.set_username(v); }),
    url_part!("password" => |u| u.password().unwrap_or("").to_owned(), |u, v| { let _ = u.set_password(Some(v)); }),
    (
        "origin",
        Some(|this, _, cx| {
            Ok(js_text(
                &anchor_url(this, cx)
                    .map(|u| shared(cx).borrow().schemes.origin_of(&u))
                    .unwrap_or_default(),
            ))
        }),
        None,
    ),
    (
        "text",
        Some(|this, _, cx| {
            let id = node_of(this)?;
            Ok(js_text(&read_dom(cx, |dom| dom.text_content(id))))
        }),
        Some(|this, args, cx| {
            let id = node_of(this)?;
            let value = arg_text(args, 0, cx)?;
            with_dom(cx, |dom| dom.set_text(id, &value));
            Ok(JsValue::undefined())
        }),
    ),
];

pub(super) const ANCHOR_METHODS: &[Method] = &[("toString", 0, |this, _, cx| {
    Ok(js_text(
        &anchor_url(this, cx)
            .map(|u| u.to_string())
            .unwrap_or_default(),
    ))
})];

pub(super) const ANCHOR_REFLECTED: &[(&str, &str, Reflect)] = &[
    ("target", "target", Reflect::Text),
    ("rel", "rel", Reflect::Text),
    ("download", "download", Reflect::Text),
    ("hreflang", "hreflang", Reflect::Text),
    ("type", "type", Reflect::Text),
    ("referrerPolicy", "referrerpolicy", Reflect::Text),
    ("ping", "ping", Reflect::Text),
];

// ─── Media, images, dialogs, details ────────────────────────────────────────────────────────

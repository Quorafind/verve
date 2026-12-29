//! 子资源时间线：以实际发出的请求为单位；命中预加载缓存的消费者不重复记账。

use std::collections::{HashMap, HashSet};

use boa_engine::{Context, JsObject, JsResult, JsValue, js_string, property::PropertyDescriptor};
use verve::native::{self, arg, arg_text, js_text};

use super::{Destination, Wait};
use crate::bind::frames::window_document;
use crate::dom::NodeId;
use crate::state::shared;

const BUFFER_SIZE: usize = 250;

struct Start {
    document: NodeId,
    name: String,
    initiator: &'static str,
    time: f64,
}

struct Resource {
    start: Start,
    end: f64,
    status: u16,
    encoded_body_size: u64,
    decoded_body_size: u64,
    transfer_size: u64,
    timing_allow: bool,
    objects: HashMap<verve::WorldId, JsObject>,
}

/// Completed response metadata recorded into a [`PerformanceResourceTiming`] entry.
pub(super) struct FinishInfo<'a> {
    pub end: f64,
    pub status: u16,
    pub decoded_body_size: u64,
    pub headers: &'a [(String, String)],
    pub same_origin: bool,
    pub doc_origin: &'a str,
}

#[derive(Default)]
pub(super) struct Timings {
    pending: HashMap<u64, Start>,
    entries: HashMap<NodeId, Vec<Resource>>,
}

impl Timings {
    pub(super) fn forget(&mut self, gone: &HashSet<NodeId>) {
        self.pending
            .retain(|_, start| !gone.contains(&start.document));
        self.entries.retain(|document, _| !gone.contains(document));
    }

    pub(super) fn pending_document(&self, token: u64) -> Option<NodeId> {
        self.pending.get(&token).map(|start| start.document)
    }

    pub(super) fn finish(&mut self, token: u64, info: FinishInfo<'_>) {
        let Some(start) = self.pending.remove(&token) else {
            return;
        };
        let entries = self.entries.entry(start.document).or_default();
        if entries.len() >= BUFFER_SIZE {
            return;
        }
        let timing_allow =
            info.same_origin || timing_allow_origin_allows(info.headers, info.doc_origin);
        let encoded = info
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.trim().parse::<u64>().ok())
            .unwrap_or(info.decoded_body_size);
        let transfer = if info.status == 0 || info.status == 304 {
            0
        } else {
            encoded.saturating_add(300)
        };
        let at = entries.partition_point(|entry| entry.start.time <= start.time);
        entries.insert(
            at,
            Resource {
                start,
                end: info.end,
                status: info.status,
                encoded_body_size: encoded,
                decoded_body_size: info.decoded_body_size,
                transfer_size: transfer,
                timing_allow,
                objects: HashMap::new(),
            },
        );
    }
}

/// Records a completed [`super::LoadResult`] into the owning document's resource timing buffer.
pub(super) fn finish_load(
    state: &mut crate::state::State,
    token: u64,
    end: f64,
    result: &super::LoadResult,
) {
    let doc = state
        .load
        .timings
        .pending_document(token)
        .unwrap_or(state.dom.document);
    let same_origin = state.shares_origin(&result.url, doc);
    let doc_origin = state.document_origin(doc);
    let decoded_body_size = result.body.as_ref().map_or(0, |b| b.len() as u64);
    state.load.timings.finish(
        token,
        FinishInfo {
            end,
            status: result.status,
            decoded_body_size,
            headers: &result.headers,
            same_origin,
            doc_origin: &doc_origin,
        },
    );
}

/// W3C Resource Timing §4.5: `Timing-Allow-Origin` check for cross-origin resources.
fn timing_allow_origin_allows(headers: &[(String, String)], doc_origin: &str) -> bool {
    headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("timing-allow-origin")
            && v.split(',').any(|item| {
                let item = item.trim();
                item == "*"
                    || (!doc_origin.is_empty() && doc_origin != "null" && item == doc_origin)
            })
    })
}

pub(super) fn begin(
    context: &Context,
    token: u64,
    url: &url::Url,
    destination: Destination,
    client: Option<NodeId>,
) {
    let state = shared(context);
    let mut state = state.borrow_mut();
    let Some(wait) = state.load.waiting.get(&token) else {
        return;
    };
    let initiator = match (wait, destination) {
        (Wait::Import(..), _) => "css",
        (_, Destination::Style) => "link",
        (_, Destination::Script | Destination::Module) => "script",
        (_, Destination::Image) => "img",
        (_, Destination::Font) => "css",
        (_, Destination::Frame) => "iframe",
        (_, Destination::Fetch) => "fetch",
        _ => return,
    };
    let document = client
        .or_else(|| wait.node())
        .map_or(state.dom.document, |node| state.dom.node_document(node));
    let start = Start {
        document,
        name: url.to_string(),
        initiator,
        time: verve::now(context),
    };
    state.load.timings.pending.insert(token, start);
}

impl Resource {
    fn fields(&self) -> [(&'static str, JsValue); 22] {
        let start = self.start.time;
        let end = self.end.max(start);
        let duration = (end - start).max(0.);
        let allowed = self.timing_allow;
        let zero = 0.0_f64;
        let secure_start = if allowed && self.start.name.starts_with("https:") {
            start
        } else {
            zero
        };
        let t = |val: f64| if allowed { val } else { zero };
        let sz = |val: u64| if allowed { val as f64 } else { 0.0 };
        let status = if allowed { u32::from(self.status) } else { 0 };
        [
            ("name", js_text(&self.start.name)),
            ("entryType", js_string!("resource").into()),
            ("initiatorType", js_text(self.start.initiator)),
            ("nextHopProtocol", js_text("")),
            ("startTime", start.into()),
            ("duration", duration.into()),
            ("workerStart", zero.into()),
            ("redirectStart", zero.into()),
            ("redirectEnd", zero.into()),
            ("fetchStart", start.into()),
            ("domainLookupStart", t(start).into()),
            ("domainLookupEnd", t(start).into()),
            ("connectStart", t(start).into()),
            ("secureConnectionStart", secure_start.into()),
            ("connectEnd", t(start).into()),
            ("requestStart", t(start).into()),
            ("responseStart", t(end).into()),
            ("responseEnd", end.into()),
            ("responseStatus", status.into()),
            ("transferSize", sz(self.transfer_size).into()),
            ("encodedBodySize", sz(self.encoded_body_size).into()),
            ("decodedBodySize", sz(self.decoded_body_size).into()),
        ]
    }

    fn object_for(&mut self, context: &mut Context) -> JsResult<JsValue> {
        let world = verve::current_world(context);
        if let Some(object) = self.objects.get(&world) {
            return Ok(object.clone().into());
        }
        let object = native::object(context);
        for (name, value) in self.fields() {
            object.define_property_or_throw(
                js_string!(name),
                PropertyDescriptor::builder().value(value).enumerable(true),
                context,
            )?;
        }
        let to_json = native::function(context, "toJSON", 0, |this, _, cx| {
            let out = native::object(cx);
            if let Some(obj) = this.as_object() {
                for key in obj.own_property_keys(cx)? {
                    let val = obj.get(key.clone(), cx)?;
                    if !val.is_callable() {
                        out.set(key, val, false, cx)?;
                    }
                }
            }
            Ok(out.into())
        });
        object.define_property_or_throw(
            js_string!("toJSON"),
            PropertyDescriptor::builder()
                .value(to_json)
                .writable(true)
                .configurable(true),
            context,
        )?;
        self.objects.insert(world, object.clone());
        Ok(object.into())
    }
}

fn entries(context: &mut Context, name: Option<&str>, kind: Option<&str>) -> JsResult<JsValue> {
    let document = window_document(context);
    let mut objects = Vec::new();
    if kind.is_none_or(|kind| kind == "resource")
        && let Some(resources) = shared(context)
            .borrow_mut()
            .load
            .timings
            .entries
            .get_mut(&document)
    {
        for entry in resources {
            if name.is_none_or(|name| name == entry.start.name) {
                objects.push(entry.object_for(context)?);
            }
        }
    }
    Ok(native::array(context, objects))
}

pub(crate) fn install(context: &mut Context) -> JsResult<()> {
    let Some(performance) = native::global(context, "performance")?.as_object() else {
        return Ok(());
    };
    native::methods(
        context,
        &performance,
        &[
            ("getEntries", 0, |_, _, context| {
                entries(context, None, None)
            }),
            ("getEntriesByType", 1, |_, args, context| {
                let kind = arg_text(args, 0, context)?;
                entries(context, None, Some(&kind))
            }),
            ("getEntriesByName", 1, |_, args, context| {
                let name = arg_text(args, 0, context)?;
                let kind = (!arg(args, 1).is_undefined())
                    .then(|| arg_text(args, 1, context))
                    .transpose()?;
                entries(context, Some(&name), kind.as_deref())
            }),
            ("clearResourceTimings", 0, |_, _, context| {
                let document = window_document(context);
                shared(context)
                    .borrow_mut()
                    .load
                    .timings
                    .entries
                    .remove(&document);
                Ok(JsValue::undefined())
            }),
        ],
    )
}

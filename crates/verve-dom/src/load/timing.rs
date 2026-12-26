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
    objects: HashMap<verve::WorldId, JsObject>,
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

    pub(super) fn finish(&mut self, token: u64, end: f64) {
        let Some(start) = self.pending.remove(&token) else {
            return;
        };
        let entries = self.entries.entry(start.document).or_default();
        if entries.len() >= BUFFER_SIZE {
            return;
        }
        let at = entries.partition_point(|entry| entry.start.time <= start.time);
        entries.insert(
            at,
            Resource {
                start,
                end,
                objects: HashMap::new(),
            },
        );
    }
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
    fn object_for(&mut self, context: &mut Context) -> JsResult<JsValue> {
        let world = verve::current_world(context);
        if let Some(object) = self.objects.get(&world) {
            return Ok(object.clone().into());
        }
        let object = native::object(context);
        // 只暴露原始请求地址和实际观测的时间，不泄露跨源重定向地址或响应细节。
        for (name, value) in [
            ("name", js_text(&self.start.name)),
            ("entryType", js_string!("resource").into()),
            ("initiatorType", js_text(self.start.initiator)),
            ("startTime", self.start.time.into()),
            ("duration", (self.end - self.start.time).max(0.).into()),
            ("responseEnd", self.end.into()),
        ] {
            object.define_property_or_throw(
                js_string!(name),
                PropertyDescriptor::builder().value(value).enumerable(true),
                context,
            )?;
        }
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

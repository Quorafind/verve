//! `MutationObserver`, `ResizeObserver` and `IntersectionObserver`.
//!
//! - A mutation observer hears what changed in what it watches as the DOM records it — child
//!   lists with the nodes added and removed and their siblings, attributes with their old
//!   values, text — in a microtask after the change, as in a browser.
//! - A resize observer hears a target whenever the box the drawer painted it in changes size
//!   (see [`crate::Document::set_layout`]), and once at first unless it has no size.
//! - An intersection observer hears a target once at first and whenever it comes into sight
//!   or leaves it: its painted box against the viewport, or against its `root`'s box.
//!
//! Both of the latter are delivered when the drawer reports where it painted things, and after
//! each animation frame.

use boa_engine::{Context, JsObject, JsResult, JsString, JsValue, js_string};
use verve::native::{
    self, arg, function, get, hidden, illegal_constructor, js_text, list_of, text_of, type_error,
};

use super::node::{node_list, read_dom, wrap, wrap_opt};
use super::{
    Accessor, Kind, Method, WebIdlClass, handle_instance, handle_of, node_of, set, webidl_class,
};
use crate::Rect;
use crate::dom::{Mutation, NodeId, NodeKind};
use crate::state::{MutationOptions, ObservedTarget, ObserverRecord, Watch, shared};

fn construct(
    new_target: &JsValue,
    args: &[JsValue],
    context: &mut Context,
    watch: Watch,
) -> JsResult<JsValue> {
    let callback = arg(args, 0);
    if !callback.is_callable() {
        return Err(type_error(
            "Failed to construct an observer: The callback provided as parameter 1 is not a function.",
        ));
    }
    let id = shared(context).borrow_mut().id();
    let object = handle_instance(new_target, Kind::Plain, id, context)?;
    if watch == Watch::Intersection {
        let options = arg(args, 1);
        let root = get(&options, "root", context)?;
        set(
            &object,
            "root",
            if root.is_undefined() {
                JsValue::null()
            } else {
                root
            },
            context,
        )?;
        let margin = get(&options, "rootMargin", context)?;
        set(
            &object,
            "rootMargin",
            if margin.is_undefined() {
                js_text("0px 0px 0px 0px")
            } else {
                margin
            },
            context,
        )?;
        let threshold = get(&options, "threshold", context)?;
        let thresholds = if threshold.is_undefined() {
            native::array(context, vec![0.into()])
        } else if threshold.is_object() {
            threshold
        } else {
            native::array(context, vec![threshold])
        };
        set(&object, "thresholds", thresholds, context)?;
    }
    // Kept on the observer too: the host lets go of an observer watching nothing, and takes it
    // back from here when it watches again.
    hidden(&object, js_string!("__callback"), callback.clone(), context)?;
    hidden(&object, js_string!("__watch"), watch as u32, context)?;
    Ok(object.into())
}

fn watch_of(code: u32) -> Watch {
    match code {
        0 => Watch::Resize,
        1 => Watch::Mutation,
        _ => Watch::Intersection,
    }
}

/// The observer's record, made again if the host let go of it while it watched nothing.
fn record_id(this: &JsValue, context: &mut Context) -> JsResult<u32> {
    let id = handle_of(this, Kind::Plain)
        .ok_or_else(|| type_error("Illegal invocation: not an observer"))?;
    let known = shared(context)
        .borrow()
        .observers
        .iter()
        .any(|o| o.id == id);
    if !known {
        let watch = watch_of(get(this, "__watch", context)?.to_u32(context)?);
        let object = this.as_object().expect("an observer");
        shared(context).borrow_mut().observers.push(ObserverRecord {
            id,
            watch,
            object: object.downgrade(),
            world: verve::current_world(context),
            kept: Vec::new(),
            transient: Vec::new(),
            targets: Vec::new(),
            records: Vec::new(),
        });
    }
    Ok(id)
}

fn with_record<R>(
    id: u32,
    context: &Context,
    f: impl FnOnce(&mut ObserverRecord) -> R,
) -> Option<R> {
    let state = shared(context);
    let mut state = state.borrow_mut();
    state.observers.iter_mut().find(|o| o.id == id).map(f)
}

/// An observer watching nothing is not the host's to keep: it lives as long as a script holds
/// it, and what its callback holds with it.
fn let_go_if_idle(id: u32, context: &Context) {
    let state = shared(context);
    let mut state = state.borrow_mut();
    state
        .observers
        .retain(|o| o.id != id || !o.targets.is_empty() || !o.records.is_empty());
    let recording = state
        .observers
        .iter()
        .any(|o| o.watch == Watch::Mutation && !o.targets.is_empty());
    state.dom.record_mutations = recording;
}

fn release_target(context: &Context, node: NodeId, observer: &JsValue) {
    if let (Some(target), Some(observer)) = (
        super::node::existing_wrapper(context, node),
        observer.as_object(),
    ) {
        verve::dom_events::hold(&target, |held| {
            held.retain(|object| !object.equals_js_object(&observer));
        });
    }
}

fn flag(options: &JsValue, name: &str, context: &mut Context) -> JsResult<Option<bool>> {
    let value = get(options, name, context)?;
    Ok((!value.is_undefined()).then(|| value.to_boolean()))
}

fn mutation_options(options: &JsValue, context: &mut Context) -> JsResult<MutationOptions> {
    let filter = get(options, "attributeFilter", context)?;
    let filter = if filter.is_undefined() {
        None
    } else {
        Some(
            list_of(&filter, context)?
                .iter()
                .map(|v| text_of(v, context))
                .collect::<JsResult<Vec<_>>>()?,
        )
    };
    let old_attributes = flag(options, "attributeOldValue", context)?;
    let old_data = flag(options, "characterDataOldValue", context)?;
    let attributes = flag(options, "attributes", context)?
        .unwrap_or(filter.is_some() || old_attributes == Some(true));
    let character_data = flag(options, "characterData", context)?.unwrap_or(old_data == Some(true));
    let child_list = flag(options, "childList", context)?.unwrap_or(false);
    if !child_list && !attributes && !character_data {
        return Err(type_error(
            "Failed to execute 'observe' on 'MutationObserver': The options object must set at least one of 'attributes', 'characterData', or 'childList' to true.",
        ));
    }
    Ok(MutationOptions {
        child_list,
        attributes,
        character_data,
        subtree: flag(options, "subtree", context)?.unwrap_or(false),
        attribute_old_value: old_attributes.unwrap_or(false),
        character_data_old_value: old_data.unwrap_or(false),
        attribute_filter: filter,
    })
}

const OBSERVER_METHODS: &[Method] = &[
    ("observe", 2, |this, args, cx| {
        distribute(cx);
        let node = super::node_arg(args, 0, "observe", "Observer")?;
        let id = record_id(this, cx)?;
        let watch = watch_of(get(this, "__watch", cx)?.to_u32(cx)?);
        let options = if watch == Watch::Mutation {
            mutation_options(&arg(args, 1), cx)?
        } else {
            MutationOptions::default()
        };
        with_record(id, cx, |record| {
            record.targets.retain(|t| t.node != node);
            record.targets.push(ObservedTarget {
                node,
                // A box with no size is not heard about at first.
                last: Some([0.; 4]),
                resize_seen: false,
                intersecting: None,
                threshold_band: None,
                options,
            });
        });
        if let (Some(target), Some(observer)) = (wrap(cx, node).as_object(), this.as_object()) {
            verve::dom_events::hold(&target, |held| {
                if !held.iter().any(|held| held.equals_js_object(&observer)) {
                    held.push(observer.into());
                }
            });
        }
        if watch == Watch::Mutation {
            shared(cx).borrow_mut().dom.record_mutations = true;
        } else {
            // Heard at the next frame.
            shared(cx).borrow_mut().requests.push(crate::Request::Frame);
            schedule_layout_delivery(cx);
        }
        Ok(JsValue::undefined())
    }),
    ("unobserve", 1, |this, args, cx| {
        distribute(cx);
        let node = node_of(&arg(args, 0))?;
        let id = record_id(this, cx)?;
        release_target(cx, node, this);
        with_record(id, cx, |record| record.targets.retain(|t| t.node != node));
        let_go_if_idle(id, cx);
        Ok(JsValue::undefined())
    }),
    ("disconnect", 0, |this, _, cx| {
        distribute(cx);
        let id = record_id(this, cx)?;
        let targets = with_record(id, cx, |record| {
            record.targets.iter().map(|t| t.node).collect::<Vec<_>>()
        })
        .unwrap_or_default();
        for node in targets {
            release_target(cx, node, this);
        }
        with_record(id, cx, |record| {
            record.targets.clear();
            record.records.clear();
            record.transient.clear();
            record.kept.clear();
        });
        let_go_if_idle(id, cx);
        Ok(JsValue::undefined())
    }),
    ("takeRecords", 0, |this, _, cx| {
        let id = record_id(this, cx)?;
        // What the document recorded and has not yet handed out is this observer's too.
        distribute(cx);
        let (records, _kept) = with_record(id, cx, |record| {
            (
                std::mem::take(&mut record.records),
                std::mem::take(&mut record.kept),
            )
        })
        .unwrap_or_default();
        let mut out = Vec::new();
        for mutation in records {
            out.push(mutation_record(cx, &mutation)?);
        }
        Ok(native::array(cx, out))
    }),
];

// ─── Mutations ──────────────────────────────────────────────────────────────────────────────

/// Queues the delivery of the mutations recorded, a microtask from now.
pub fn queue_delivery(context: &mut Context) {
    shared(context).borrow_mut().mutation_queued = true;
    super::queue_microtask(context, "deliver", |_, _, cx| {
        deliver_mutations(cx)?;
        Ok(JsValue::undefined())
    });
}

/// Whether `observer` (with `options` on `target`) hears `mutation`.
fn hears(path: &[NodeId], target: NodeId, options: &MutationOptions, mutation: &Mutation) -> bool {
    let at = mutation.target();
    let reaches = at == target || (options.subtree && path.contains(&target));
    if !reaches {
        return false;
    }
    match mutation {
        Mutation::ChildList { .. } => options.child_list,
        Mutation::Attributes { name, .. } => {
            options.attributes
                && options
                    .attribute_filter
                    .as_ref()
                    .is_none_or(|f| f.iter().any(|n| n == name))
        }
        Mutation::CharacterData { .. } => options.character_data,
    }
}

/// Hands the document's recorded mutations to the observers that hear them.
pub(crate) fn distribute(context: &mut Context) {
    let mut keep = Vec::new();
    {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let mutations = state.dom.take_mutation_paths();
        for (mutation, path) in &mutations {
            for observer in state
                .observers
                .iter_mut()
                .filter(|o| o.watch == Watch::Mutation)
            {
                keep.extend(hear(observer, mutation, path));
            }
        }
    }
    // 只有尚未交付的记录由宿主强持有；普通注册的保活边在目标 JS 对象上，可被 GC 一起回收。
    for (id, observer, nodes) in keep {
        let mut objects: Vec<JsObject> = observer.into_iter().collect();
        objects.extend(
            nodes
                .into_iter()
                .filter_map(|node| wrap(context, node).as_object()),
        );
        with_record(id, context, |record| record.kept.extend(objects));
    }
}

/// The options `observer` holds for each node it watches, and for each node it still watches after
/// the node was removed from under a `subtree` registration (its transient registrations).
fn registrations(observer: &ObserverRecord) -> impl Iterator<Item = (NodeId, &MutationOptions)> {
    observer.targets.iter().map(|t| (t.node, &t.options)).chain(
        observer
            .transient
            .iter()
            .map(|(node, options)| (*node, options)),
    )
}

/// What `observer` makes of one mutation, `path` being the ancestry of its target: the record it
/// keeps, if it hears the mutation, and what the record holds alive until it is delivered.
fn hear(
    observer: &mut ObserverRecord,
    mutation: &Mutation,
    path: &[NodeId],
) -> Option<(u32, Option<JsObject>, Vec<NodeId>)> {
    let mut matched = false;
    let mut want_attr_old = false;
    let mut want_char_old = false;
    for (target, options) in registrations(observer) {
        if hears(path, target, options, mutation) {
            matched = true;
            want_attr_old |= options.attribute_old_value;
            want_char_old |= options.character_data_old_value;
        }
    }
    // 移除后的子树在本次交付前仍受原 subtree 注册观察，不要求观察 childList。
    if let Mutation::ChildList { removed, .. } = mutation
        && !removed.is_empty()
    {
        observe_removed(observer, removed, path);
    }
    if !matched {
        return None;
    }
    let kept = record_for(mutation, want_attr_old, want_char_old);
    let nodes = record_nodes(&kept);
    observer.records.push(kept);
    Some((observer.id, observer.object.upgrade(), nodes))
}

/// Registers the `removed` nodes transiently with the `subtree` options that reached `path`.
fn observe_removed(observer: &mut ObserverRecord, removed: &[NodeId], path: &[NodeId]) {
    let inherited: Vec<MutationOptions> = registrations(observer)
        .filter(|(target, options)| options.subtree && path.contains(target))
        .map(|(_, options)| options.clone())
        .collect();
    for removed in removed {
        for options in &inherited {
            if !observer
                .transient
                .iter()
                .any(|(node, known)| node == removed && known == options)
            {
                observer.transient.push((*removed, options.clone()));
            }
        }
    }
}

/// `mutation` as the observer's `options` ask for it: an old value only when one of them wants it.
fn record_for(mutation: &Mutation, want_attr_old: bool, want_char_old: bool) -> Mutation {
    let mut kept = mutation.clone();
    match &mut kept {
        Mutation::Attributes { old, .. } if !want_attr_old => *old = None,
        Mutation::CharacterData { old, .. } if !want_char_old => old.clear(),
        _ => {}
    }
    kept
}

/// The nodes a record refers to.
fn record_nodes(record: &Mutation) -> Vec<NodeId> {
    let mut nodes = vec![record.target()];
    if let Mutation::ChildList {
        added,
        removed,
        previous,
        next,
        ..
    } = record
    {
        nodes.extend(added.iter().chain(removed.iter()).copied());
        nodes.extend(previous.iter().chain(next.iter()).copied());
    }
    nodes
}

fn mutation_record(context: &mut Context, mutation: &Mutation) -> JsResult<JsValue> {
    let record = native::object(context);
    let prototype = crate::state::class_prototype(context, "MutationRecord");
    record.set_prototype_in(Some(prototype), context.heap_mut());
    let target = wrap(context, mutation.target());
    set(&record, "target", target, context)?;
    match mutation {
        Mutation::ChildList {
            added,
            removed,
            previous,
            next,
            ..
        } => {
            set(&record, "type", js_text("childList"), context)?;
            let added = node_list(added.clone(), context);
            set(&record, "addedNodes", added, context)?;
            let removed = node_list(removed.clone(), context);
            set(&record, "removedNodes", removed, context)?;
            let previous = wrap_opt(context, *previous);
            set(&record, "previousSibling", previous, context)?;
            let next = wrap_opt(context, *next);
            set(&record, "nextSibling", next, context)?;
            set(&record, "attributeName", JsValue::null(), context)?;
            set(&record, "oldValue", JsValue::null(), context)?;
        }
        Mutation::Attributes { name, old, .. } => {
            let empty = node_list(Vec::new(), context);
            set(&record, "type", js_text("attributes"), context)?;
            set(&record, "addedNodes", empty.clone(), context)?;
            set(&record, "removedNodes", empty, context)?;
            set(&record, "previousSibling", JsValue::null(), context)?;
            set(&record, "nextSibling", JsValue::null(), context)?;
            set(&record, "attributeName", js_text(name), context)?;
            set(
                &record,
                "oldValue",
                old.as_deref().map_or(JsValue::null(), js_text),
                context,
            )?;
        }
        Mutation::CharacterData { old, .. } => {
            let empty = node_list(Vec::new(), context);
            set(&record, "type", js_text("characterData"), context)?;
            set(&record, "addedNodes", empty.clone(), context)?;
            set(&record, "removedNodes", empty, context)?;
            set(&record, "previousSibling", JsValue::null(), context)?;
            set(&record, "nextSibling", JsValue::null(), context)?;
            set(&record, "attributeName", JsValue::null(), context)?;
            set(
                &record,
                "oldValue",
                if old.is_empty() {
                    JsValue::null()
                } else {
                    js_text(old)
                },
                context,
            )?;
        }
    }
    set(&record, "attributeNamespace", JsValue::null(), context)?;
    Ok(record.into())
}

/// The microtask: every mutation observer with records hears them, in the order they were
/// made.
pub fn deliver_mutations(context: &mut Context) -> JsResult<()> {
    shared(context).borrow_mut().mutation_queued = false;
    distribute(context);
    let due: Vec<u32> = shared(context)
        .borrow()
        .observers
        .iter()
        .filter(|o| o.watch == Watch::Mutation)
        .map(|o| o.id)
        .collect();
    for id in due {
        let world = with_record(id, context, |o| o.world).unwrap_or(verve::MAIN_WORLD);
        verve::in_world(context, world, |cx| deliver_mutations_to(id, cx))?;
    }
    Ok(())
}

/// [`deliver_mutations`] to one observer, in the world it belongs to.
fn deliver_mutations_to(id: u32, context: &mut Context) -> JsResult<()> {
    {
        let record = with_record(id, context, |o| {
            o.transient.clear();
            o.object.upgrade().map(|object| {
                (
                    object,
                    std::mem::take(&mut o.records),
                    std::mem::take(&mut o.kept),
                )
            })
        })
        .flatten();
        let Some((observer, mutations, _kept)) = record else {
            return Ok(());
        };
        let callback = observer.get(js_string!("__callback"), context)?;
        let mut records = Vec::new();
        for mutation in &mutations {
            // A record about a node freed since says nothing.
            if read_dom(context, |dom| dom.exists(mutation.target())) {
                records.push(mutation_record(context, mutation)?);
            }
        }
        if records.is_empty() {
            return Ok(());
        }
        let list = native::array(context, records);
        if let Err(error) = verve::call(
            context,
            &callback,
            &observer.clone().into(),
            &[list, observer.into()],
        ) {
            verve::report(context, &error);
        }
    }
    Ok(())
}

// ─── Resize and intersection ────────────────────────────────────────────────────────────────

/// On a realm nothing draws, the next frame's delivery is a timer's.
fn schedule_layout_delivery(context: &mut Context) {
    if shared(context).borrow().frame_clock != crate::state::FrameClock::Timer {
        return;
    }
    let deliver = function(context, "observe", 0, |_, _, cx| {
        deliver_layout(cx)?;
        Ok(JsValue::undefined())
    });
    verve::set_timeout(context, deliver.into(), 16., false, Vec::new());
}

fn rect_object(context: &mut Context, rect: Rect) -> JsResult<JsValue> {
    super::platform::make_rect(
        context,
        [
            f64::from(rect.x),
            f64::from(rect.y),
            f64::from(rect.width),
            f64::from(rect.height),
        ],
    )
}

fn size_object(context: &mut Context, width: f32, height: f32) -> JsResult<JsValue> {
    let size = native::object(context);
    set(&size, "inlineSize", f64::from(width), context)?;
    set(&size, "blockSize", f64::from(height), context)?;
    Ok(size.into())
}

// 沿用采样时的注册位置，避免每个观察者及每个变更目标都从头扫描。
// 选项 getter 和先前回调可能移除观察者，因此每次都核对 id。
#[derive(Clone, Copy)]
struct LayoutObserver {
    index: usize,
    id: u32,
}

impl LayoutObserver {
    fn with<R>(self, context: &Context, f: impl FnOnce(&mut ObserverRecord) -> R) -> Option<R> {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let records = &mut state.observers;
        if let Some(record) = records.get_mut(self.index)
            && record.id == self.id
        {
            return Some(f(record));
        }
        records.iter_mut().find(|o| o.id == self.id).map(f)
    }
}

/// Every resize and intersection observer with something to say hears it. Samples all observers
/// against a single shared layout pass first, then dispatches their callbacks so one observer's
/// DOM mutations cannot force repeated synchronous layouts for subsequent observers.
pub fn deliver_layout(context: &mut Context) -> JsResult<bool> {
    let pending_doc = crate::Document::at(context).is_some_and(|d| d.has_pending_update());
    let observers = {
        let state = shared(context);
        let state = state.borrow();
        let key = (state.layout_key(), state.observer_layout_gen);
        // 只有可能复用上一次采样时，才需要检查是否有新目标。
        if state.layout_hook.is_some()
            && !state.rects_stale
            && !pending_doc
            && state.observer_delivered == Some(key)
            && state.observers.iter().all(|o| match o.watch {
                Watch::Resize => o.targets.iter().all(|t| t.resize_seen),
                Watch::Intersection => o.targets.iter().all(|t| t.intersecting.is_some()),
                Watch::Mutation => true,
            })
        {
            return Ok(false);
        }
        state
            .observers
            .iter()
            .enumerate()
            .filter(|(_, o)| o.watch != Watch::Mutation && !o.targets.is_empty())
            .map(|(index, o)| (LayoutObserver { index, id: o.id }, o.watch, o.world))
            .collect::<Vec<_>>()
    };
    if observers.is_empty() {
        return Ok(false);
    }
    // Phase 1: sample all resize and intersection entries against one coherent layout snapshot.
    let mut ready = Vec::new();
    // 目标快照只在本次采样内复用容量，不跨帧持有节点或几何。
    let mut sizes = Vec::new();
    let mut intersections = Vec::new();
    for (observer, watch, world) in observers {
        let entries = verve::in_world(context, world, |cx| match watch {
            Watch::Resize => resize_entries(cx, observer, &mut sizes),
            _ => intersection_entries(cx, observer, &mut intersections),
        })?;
        if !entries.is_empty() {
            ready.push((observer, world, entries));
        }
    }
    // 回调可能重入布局或长时间运行，在此之前先释放两组采样缓冲。
    drop((sizes, intersections));
    {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let key = (state.layout_key(), state.observer_layout_gen);
        state.observer_delivered = Some(key);
    }
    // Phase 2: deliver callbacks after sampling completes to avoid inter-observer layout thrash.
    let mut told = false;
    for (observer, world, entries) in ready {
        told |= verve::in_world(context, world, |cx| deliver_entries(observer, entries, cx))?;
    }
    Ok(told)
}

/// Invokes one observer's callback with pre-sampled `entries`.
fn deliver_entries(
    observer: LayoutObserver,
    entries: Vec<JsValue>,
    context: &mut Context,
) -> JsResult<bool> {
    let found = observer.with(context, |o| o.object.upgrade()).flatten();
    let Some(object) = found else {
        return Ok(false);
    };
    let callback = object.get(js_string!("__callback"), context)?;
    let list = native::array(context, entries);
    if let Err(error) = verve::call(
        context,
        &callback,
        &object.clone().into(),
        &[list, object.into()],
    ) {
        verve::report(context, &error);
    }
    Ok(true)
}

// 采样时通常保留注册顺序。读取观察器选项或构造条目时可能重入 JS，
// 导致目标移位或被移除，写回前必须验证索引对应的节点。
fn sampled_target(
    observer: &mut ObserverRecord,
    index: usize,
    node: NodeId,
) -> Option<&mut ObservedTarget> {
    if observer.targets.get(index).is_some_and(|t| t.node == node) {
        observer.targets.get_mut(index)
    } else {
        observer.targets.iter_mut().find(|t| t.node == node)
    }
}

type ResizeSample = (NodeId, Option<[f32; 2]>, bool);

fn resize_entries(
    context: &mut Context,
    observer: LayoutObserver,
    targets: &mut Vec<ResizeSample>,
) -> JsResult<Vec<JsValue>> {
    targets.clear();
    observer.with(context, |o| {
        targets.extend(
            o.targets
                .iter()
                .map(|t| (t.node, t.last.map(|r| [r[2], r[3]]), t.resize_seen)),
        );
    });
    let mut out = Vec::new();
    for (index, &(node, last, seen)) in targets.iter().enumerate() {
        if !read_dom(context, |dom| dom.exists(node)) {
            continue;
        }
        let now = super::element::painted_size(context, node);
        let changed = last != Some([now.width, now.height]);
        if seen && !changed {
            continue;
        }
        observer.with(context, |o| {
            if let Some(t) = sampled_target(o, index, node) {
                if changed {
                    t.last = Some([now.x, now.y, now.width, now.height]);
                }
                t.resize_seen = true;
            }
        });
        // 首次采样为零尺寸也要标记已见，但不发通知。
        if !changed {
            continue;
        }
        let entry = native::object(context);
        let prototype = crate::state::class_prototype(context, "ResizeObserverEntry");
        entry.set_prototype_in(Some(prototype), context.heap_mut());
        let target = wrap(context, node);
        set(&entry, "target", target, context)?;
        let rect = rect_object(
            context,
            Rect {
                x: 0.,
                y: 0.,
                width: now.width,
                height: now.height,
            },
        )?;
        set(&entry, "contentRect", rect, context)?;
        for key in [
            "borderBoxSize",
            "contentBoxSize",
            "devicePixelContentBoxSize",
        ] {
            let size = size_object(context, now.width, now.height)?;
            let sizes = native::array(context, vec![size]);
            set(&entry, key, sizes, context)?;
        }
        out.push(entry.into());
    }
    Ok(out)
}

fn intersection_entries(
    context: &mut Context,
    observer: LayoutObserver,
    targets: &mut Vec<(NodeId, Option<usize>)>,
) -> JsResult<Vec<JsValue>> {
    targets.clear();
    let object = observer
        .with(context, |o| {
            targets.extend(o.targets.iter().map(|t| (t.node, t.threshold_band)));
            o.object.upgrade()
        })
        .flatten();
    let config = intersection_config(context, object.as_ref())?;
    let bounds = config.bounds.unwrap_or_default();
    let mut out = Vec::new();
    for (index, &(node, last_band)) in targets.iter().enumerate() {
        let Some(eligible) = read_dom(context, |dom| {
            dom.exists(node).then(|| {
                config.bounds.is_some()
                    && dom.is_connected(node)
                    && config
                        .document
                        .is_none_or(|doc| dom.node_document(node) == doc)
            })
        }) else {
            continue;
        };
        let (rect, overlap) = if eligible {
            let rect = super::element::painted(context, node);
            (rect, rect.intersection(&bounds))
        } else {
            (Rect::default(), None)
        };
        let intersecting = overlap.is_some();
        let area = rect.width * rect.height;
        let shown = overlap.unwrap_or_default();
        let ratio = if !intersecting {
            0.
        } else if area > 0. {
            (shown.width * shown.height / area).min(1.)
        } else {
            1.
        };
        let band = intersection_band(intersecting, ratio, &config.thresholds);
        if last_band == Some(band) {
            continue;
        }
        observer.with(context, |o| {
            if let Some(t) = sampled_target(o, index, node) {
                t.intersecting = Some(intersecting);
                t.threshold_band = Some(band);
            }
        });
        out.push(make_intersection_entry(
            context,
            node,
            (intersecting, ratio),
            (rect, shown, bounds),
        )?);
    }
    Ok(out)
}

struct IntersectionConfig {
    document: Option<NodeId>,
    bounds: Option<Rect>,
    thresholds: Vec<f32>,
}

// Document 的观察范围是视口。对文档求后代盒子的并集会让屏幕外的
// 分页标记也进入范围，导致列表在没有滚动时继续加载。
fn document_viewport(context: &Context, document: NodeId) -> Option<Rect> {
    let host = {
        let state = shared(context);
        let state = state.borrow();
        if document == state.dom.document {
            return Some(Rect::new(0., 0., state.env.width, state.env.height));
        }
        if !state.fully_active(document) {
            return None;
        }
        state.dom.iframe_host(document)?
    };
    // 子文档与目标的布局都使用顶层视口坐标，取宿主的内容盒。
    crate::Document::at(context)?.content_rect(host)
}

fn intersection_config(
    context: &mut Context,
    object: Option<&JsObject>,
) -> JsResult<IntersectionConfig> {
    let root = match object {
        Some(obj) => super::node_id(&obj.get(js_string!("root"), context)?),
        None => None,
    };
    let document = root.filter(|&id| {
        read_dom(context, |dom| {
            matches!(dom.get(id).map(|n| &n.kind), Some(NodeKind::Document))
        })
    });
    let raw_bounds = match root {
        Some(id) if document.is_none() => Some(super::element::painted(context, id)),
        Some(id) => document_viewport(context, id),
        None => document_viewport(context, read_dom(context, |dom| dom.document)),
    };
    let margin_text = match object {
        Some(obj) => text_of(&obj.get(js_string!("rootMargin"), context)?, context)?,
        None => String::new(),
    };
    let bounds = raw_bounds.map(|rect| apply_root_margin(rect, &margin_text));
    let thresholds = match object {
        Some(obj) => read_thresholds(&obj.get(js_string!("thresholds"), context)?, context)?,
        None => vec![0.],
    };
    Ok(IntersectionConfig {
        document,
        bounds,
        thresholds,
    })
}

fn apply_root_margin(bounds: Rect, margin: &str) -> Rect {
    // 按 CSS 四边简写展开，避免每次观察都为至多四个词分配向量。
    let mut tokens = margin.split_whitespace();
    let Some(t_tok) = tokens.next() else {
        return bounds;
    };
    let r_tok = tokens.next().unwrap_or(t_tok);
    let b_tok = tokens.next().unwrap_or(t_tok);
    let l_tok = tokens.next().unwrap_or(r_tok);
    if tokens.next().is_some() {
        return bounds;
    }
    let parse_edge = |tok: &str, axis_len: f32| -> Option<f32> {
        if matches!(tok, "0px" | "0") {
            Some(0.)
        } else if let Some(pct) = tok.strip_suffix('%') {
            pct.parse::<f32>().ok().map(|p| p * axis_len / 100.)
        } else if let Some(px) = tok.strip_suffix("px") {
            px.parse::<f32>().ok()
        } else {
            None
        }
    };
    let (Some(top), Some(right), Some(bottom), Some(left)) = (
        parse_edge(t_tok, bounds.height),
        parse_edge(r_tok, bounds.width),
        parse_edge(b_tok, bounds.height),
        parse_edge(l_tok, bounds.width),
    ) else {
        return bounds;
    };
    Rect {
        x: bounds.x - left,
        y: bounds.y - top,
        width: (bounds.width + left + right).max(0.),
        height: (bounds.height + top + bottom).max(0.),
    }
}

fn read_thresholds(value: &JsValue, context: &mut Context) -> JsResult<Vec<f32>> {
    let mut out = Vec::new();
    for item in list_of(value, context)? {
        if let Ok(n) = item.to_number(context)
            && n.is_finite()
        {
            out.push((n as f32).clamp(0., 1.));
        }
    }
    if out.is_empty() {
        out.push(0.);
    }
    out.sort_by(f32::total_cmp);
    out.dedup();
    Ok(out)
}

fn intersection_band(intersecting: bool, ratio: f32, thresholds: &[f32]) -> usize {
    if !intersecting {
        return 0;
    }
    // read_thresholds 已排序去重，阈值 0 在恰好接触边缘时也算跨过。
    let crossed = thresholds.partition_point(|&th| th == 0. || ratio >= th);
    1 + crossed
}

fn io_entry_field(this: &JsValue, slot: JsString, context: &mut Context) -> JsResult<JsValue> {
    let Some(obj) = this.as_object() else {
        return Err(type_error("Illegal invocation"));
    };
    if !obj.has_own_property(js_string!("__io_target"), context)? {
        return Err(type_error("Illegal invocation"));
    }
    obj.get(slot, context)
}

const INTERSECTION_ENTRY_ACCESSORS: &[Accessor] = &[
    (
        "time",
        Some(|this, _, cx| io_entry_field(this, js_string!("__io_time"), cx)),
        None,
    ),
    (
        "rootBounds",
        Some(|this, _, cx| io_entry_field(this, js_string!("__io_rootBounds"), cx)),
        None,
    ),
    (
        "boundingClientRect",
        Some(|this, _, cx| io_entry_field(this, js_string!("__io_boundingClientRect"), cx)),
        None,
    ),
    (
        "intersectionRect",
        Some(|this, _, cx| io_entry_field(this, js_string!("__io_intersectionRect"), cx)),
        None,
    ),
    (
        "isIntersecting",
        Some(|this, _, cx| io_entry_field(this, js_string!("__io_isIntersecting"), cx)),
        None,
    ),
    (
        "isVisible",
        Some(|this, _, cx| io_entry_field(this, js_string!("__io_isVisible"), cx)),
        None,
    ),
    (
        "intersectionRatio",
        Some(|this, _, cx| io_entry_field(this, js_string!("__io_intersectionRatio"), cx)),
        None,
    ),
    (
        "target",
        Some(|this, _, cx| io_entry_field(this, js_string!("__io_target"), cx)),
        None,
    ),
];

fn make_intersection_entry(
    context: &mut Context,
    node: NodeId,
    (intersecting, ratio): (bool, f32),
    (rect, shown, bounds): (Rect, Rect, Rect),
) -> JsResult<JsValue> {
    let entry = native::object(context);
    let prototype = crate::state::class_prototype(context, "IntersectionObserverEntry");
    entry.set_prototype_in(Some(prototype), context.heap_mut());
    let target = wrap(context, node);
    hidden(&entry, js_string!("__io_target"), target, context)?;
    hidden(
        &entry,
        js_string!("__io_isIntersecting"),
        intersecting,
        context,
    )?;
    hidden(&entry, js_string!("__io_isVisible"), intersecting, context)?;
    hidden(
        &entry,
        js_string!("__io_intersectionRatio"),
        f64::from(ratio),
        context,
    )?;
    let bounding = rect_object(context, rect)?;
    hidden(
        &entry,
        js_string!("__io_boundingClientRect"),
        bounding,
        context,
    )?;
    let intersection = rect_object(context, shown)?;
    hidden(
        &entry,
        js_string!("__io_intersectionRect"),
        intersection,
        context,
    )?;
    let root_bounds = rect_object(context, bounds)?;
    hidden(&entry, js_string!("__io_rootBounds"), root_bounds, context)?;
    hidden(
        &entry,
        js_string!("__io_time"),
        verve::now(context),
        context,
    )?;
    Ok(entry.into())
}

/// Whether any observer of the layout is watching anything.
pub fn watching_layout(context: &Context) -> bool {
    shared(context)
        .borrow()
        .observers
        .iter()
        .any(|o| o.watch != Watch::Mutation && !o.targets.is_empty())
}

pub fn install(context: &mut Context) -> JsResult<()> {
    for (name, construct_fn) in [
        (
            "ResizeObserver",
            (|t, a, c| construct(t, a, c, Watch::Resize))
                as boa_engine::native_function::NativeFunctionPointer,
        ),
        ("MutationObserver", |t, a, c| {
            construct(t, a, c, Watch::Mutation)
        }),
        ("IntersectionObserver", |t, a, c| {
            construct(t, a, c, Watch::Intersection)
        }),
    ] {
        webidl_class(
            context,
            WebIdlClass {
                name,
                length: 1,
                construct: construct_fn,
                parent: None,
                methods: OBSERVER_METHODS,
                accessors: &[],
                statics: &[],
                global: true,
            },
        )?;
    }
    context.register_global_property(
        js_string!("WebKitMutationObserver"),
        crate::state::class_of(context, "MutationObserver")
            .expect("made")
            .0,
        boa_engine::property::Attribute::WRITABLE | boa_engine::property::Attribute::CONFIGURABLE,
    )?;
    for name in [
        "MutationRecord",
        "ResizeObserverEntry",
        "ResizeObserverSize",
    ] {
        webidl_class(
            context,
            WebIdlClass {
                name,
                length: 0,
                construct: illegal_constructor,
                parent: None,
                methods: &[],
                accessors: &[],
                statics: &[],
                global: true,
            },
        )?;
    }
    webidl_class(
        context,
        WebIdlClass {
            name: "IntersectionObserverEntry",
            length: 0,
            construct: illegal_constructor,
            parent: None,
            methods: &[],
            accessors: INTERSECTION_ENTRY_ACCESSORS,
            statics: &[],
            global: true,
        },
    )?;
    let _ = JsString::from("");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observer_margin_handles_shorthand_and_invalid_values() {
        let root = Rect::new(0., 0., 100., 50.);
        for (margin, expected) in [
            ("10%", Rect::new(-10., -5., 120., 60.)),
            ("1px 2px", Rect::new(-2., -1., 104., 52.)),
            ("1px 2px 3px", Rect::new(-2., -1., 104., 54.)),
            ("1px 2px 3px 4px", Rect::new(-4., -1., 106., 54.)),
            ("1px 2px 3px 4px 0", root),
            ("1px invalid", root),
            ("", root),
        ] {
            assert_eq!(apply_root_margin(root, margin), expected, "{margin}");
        }
    }

    #[test]
    fn observer_threshold_band_includes_equal_values_and_zero() {
        let thresholds: Vec<_> = (0..=256).map(|i| i as f32 / 256.).collect();
        assert_eq!(intersection_band(false, 0., &thresholds), 0);
        for (i, &ratio) in thresholds.iter().enumerate() {
            assert_eq!(intersection_band(true, ratio, &thresholds), i + 2);
        }
    }
}

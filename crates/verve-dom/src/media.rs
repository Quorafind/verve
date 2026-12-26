//! GUI 无关的媒体协议。这里保存状态与命令，不保存解码器、时钟或像素。

use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use boa_engine::{
    Context, JsData, JsObject, JsResult, JsSymbol, JsValue,
    heap::HeapObj,
    object::{WeakJsObject, builtins::JsPromise},
    property::PropertyDescriptor,
};
use boa_heap::Trace;
use verve::native::{self, arg, js_text, type_error};

use crate::bind::{self, Accessor, Method, dom_error, node_of};
use crate::media_select::{
    AutoplayPolicy, CanPlay, MediaTypeCheck, SourceCandidate, SourceSignature, collect_sources,
    source_signature,
};
use crate::state::shared;
use crate::{Document, NodeId};

pub use crate::media_protocol::{
    AppendMode, EndOfStreamError, MediaCommand, MediaCommandKind, MediaError, MediaSettings,
    MediaSourceReadyState, MediaState, MediaUpdate, MseErrorKind,
};

mod feedback;

use feedback::apply;
pub(crate) use feedback::sync_mse_ready_state;

#[derive(Default)]
pub(crate) struct MediaStore {
    pub records: HashMap<NodeId, Record>,
    commands: Vec<MediaCommand>,
    serial: u64,
    pub can_play: Option<MediaTypeCheck>,
    pub autoplay_policy: AutoplayPolicy,
    /// 由用户主动导航（地址栏、前进/后退、点击链接打开新页等）继承的粘性媒体自动播放激活；
    /// 仅作用于自动播放策略，不授予瞬时激活（剪贴板/弹窗/文件选择器仍需页内交互）。
    pub user_activated: bool,
    queued_source_errors: VecDeque<NodeId>,
    source_errors_queued: bool,
    queued_property_events: VecDeque<(NodeId, &'static str)>,
    property_events_queued: bool,
}
#[derive(Default)]
pub(crate) struct Record {
    pub data: MediaState,
    source_sig: SourceSignature,
    from_attr: bool,
    candidates: Vec<SourceCandidate>,
    candidate_index: usize,
    /// HTML 规范 `can autoplay` 的反向标志：默认允许（`false`），`play()`/`pause()` 或首次判定后置 `true`，`load()` 重置为 `false`。
    autoplay_disabled: bool,
    autoplay_pending: bool,
    /// `<source>` 资源选择是否已耗尽全部候选（避免 `play()` 再次调用 `load()` 触发递归）。
    selection_exhausted: bool,
    connected: bool,
    pending: Vec<(u64, WeakJsObject)>,
    transport: Option<(u64, bool)>,
    seek: Option<u64>,
    restart_after_seek: bool,
    pub(crate) terminal: bool,
    pub(crate) muted_override: bool,
    settings_requests: Vec<(u64, MediaCommandKind)>,
    /// 当前通过 `src` (blob URL) 或 `srcObject` 实际附着的 `MediaSource` 编号。
    pub(crate) mse_source: Option<u32>,
    /// 脚本显式赋给 `HTMLMediaElement.srcObject` 的 `MediaSource` 编号（优先级高于 `src`）。
    pub(crate) src_object: Option<u32>,
    /// 保活 `srcObject` 对应的 JS 对象，供 getter 原样返回。
    pub(crate) src_object_ref: Option<JsObject>,
}

impl MediaStore {
    pub(crate) fn is_activated(&self, activation: Option<web_time::Instant>) -> bool {
        self.user_activated || activation.is_some()
    }

    pub(crate) fn can_play_type(&self, mime: &str) -> CanPlay {
        let trimmed = mime.trim();
        if trimmed.is_empty() {
            return CanPlay::No;
        }
        self.can_play
            .as_ref()
            .map_or(CanPlay::No, |checker| checker(trimmed))
    }

    fn next(&mut self) -> u64 {
        self.serial = self.serial.checked_add(1).expect("媒体请求编号已耗尽");
        self.serial
    }

    pub(crate) fn command(&mut self, node: NodeId, kind: MediaCommandKind) -> u64 {
        let request_id = self.next();
        let generation = self.records[&node].data.generation;
        self.commands.push(MediaCommand {
            node,
            generation,
            request_id,
            kind,
        });
        request_id
    }

    pub fn snapshot(&self) -> HashMap<NodeId, MediaState> {
        self.records
            .iter()
            .filter(|(_, record)| record.data.generation != 0)
            .map(|(id, record)| (*id, record.data.clone()))
            .collect()
    }
}

// Promise 只由 JS 图保活。Rust 状态只握弱引用，避免 then 回调闭包把脱离的节点永久钉住。
#[derive(Trace, JsData)]
struct PendingPlay {
    resolve: HeapObj,
    reject: HeapObj,
}

fn promise(context: &mut Context, node: NodeId, request: u64) -> JsResult<JsValue> {
    let (promise, resolvers) = JsPromise::new_pending(context);
    let pending = JsObject::from_proto_and_data_in(
        None,
        PendingPlay {
            resolve: HeapObj::from_js_object(resolvers.resolve.into()),
            reject: HeapObj::from_js_object(resolvers.reject.into()),
        },
        context.heap_mut(),
    );
    JsObject::from(promise.clone()).define_property_or_throw(
        JsSymbol::new(None).expect("媒体 Promise 的 symbol 空间不会耗尽"),
        PropertyDescriptor::builder().value(pending.clone()),
        context,
    )?;
    let wrapper = bind::node::wrap(context, node)
        .as_object()
        .expect("a media node");
    verve::dom_events::hold(&wrapper, |held| held.push(pending.clone().into()));
    shared(context)
        .borrow_mut()
        .media
        .records
        .get_mut(&node)
        .expect("a record")
        .pending
        .push((request, pending.downgrade()));
    Ok(promise.into())
}

fn settle(
    context: &mut Context,
    node: NodeId,
    request: Option<u64>,
    failure: Option<(&str, &str)>,
) -> JsResult<()> {
    let pending = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let Some(record) = state.media.records.get_mut(&node) else {
            return Ok(());
        };
        let mut taken = Vec::new();
        record.pending.retain(|(id, weak)| {
            if request.is_none_or(|wanted| *id == wanted) {
                if let Some(object) = weak.upgrade() {
                    taken.push(object);
                }
                false
            } else {
                true
            }
        });
        taken
    };
    if let Some(wrapper) = bind::node::existing_wrapper(context, node) {
        verve::dom_events::hold(&wrapper, |held| {
            held.retain(|object| !pending.iter().any(|p| object.equals_js_object(p)));
        });
    }
    let reason = failure
        .map(|(name, message)| dom_error(context, message, name).into_opaque(context))
        .transpose()?;
    for object in pending {
        let (resolve, reject) = {
            let data = object.downcast_ref::<PendingPlay>().expect("pending play");
            (data.resolve.to_js_object(), data.reject.to_js_object())
        };
        match &reason {
            Some(reason) => {
                reject.call(&JsValue::undefined(), std::slice::from_ref(reason), context)?
            }
            None => resolve.call(&JsValue::undefined(), &[JsValue::undefined()], context)?,
        };
    }
    Ok(())
}

fn active(context: &Context, node: NodeId, generation: u64) -> bool {
    let state = shared(context);
    let state = state.borrow();
    state.dom.exists(node)
        && generation != 0
        && state
            .media
            .records
            .get(&node)
            .is_some_and(|record| record.data.generation == generation && !record.terminal)
}

pub(crate) fn fire(context: &mut Context, node: NodeId, kind: &str) -> JsResult<()> {
    bind::events::fire_at(
        context,
        node,
        "Event",
        kind,
        &[("bubbles", false.into()), ("cancelable", false.into())],
        true,
    )?;
    Ok(())
}

pub(crate) fn ensure(context: &mut Context, node: NodeId) -> JsResult<()> {
    let state = shared(context);
    let mut state = state.borrow_mut();
    if !state.dom.get(node).is_some_and(|n| {
        n.namespace == crate::Namespace::Html && matches!(n.tag(), Some("video" | "audio"))
    }) {
        return Err(type_error("Illegal invocation: not a live media element"));
    }
    state.media.records.entry(node).or_default();
    Ok(())
}

fn source_change_requires_load(
    record: &Record,
    signature: &SourceSignature,
    connected: bool,
) -> bool {
    if record.src_object.is_some() {
        return false;
    }
    if connected && !record.connected && record.data.generation == 0 && !record.selection_exhausted
    {
        return true;
    }
    if record.source_sig == *signature {
        return false;
    }
    let involves_src_attr = matches!(record.source_sig, SourceSignature::Attr(_))
        || matches!(signature, SourceSignature::Attr(_));
    if involves_src_attr {
        return true;
    }
    // HTML 规范 §4.8.11.5：增删改 `<source>` 子元素仅在 networkState 为 EMPTY(0) 或 NO_SOURCE(3) 时触发选源。
    matches!(record.data.network_state, 0 | 3)
}

/// DOM 自身的变更队列不依赖 MutationObserver，也不消耗绘制层的变化。
pub(crate) fn sync(context: &mut Context) -> JsResult<()> {
    let nodes = shared(context).borrow_mut().dom.take_media_changes();
    for node in nodes {
        let config = {
            let state = shared(context);
            let state = state.borrow();
            state.dom.get(node).map(|n| {
                (
                    source_signature(&state.dom, node),
                    state.dom.is_connected(node),
                    n.attr("loop").is_some(),
                    n.attr("muted").is_some(),
                    n.attr("autoplay").is_some(),
                )
            })
        };
        let Some((signature, connected, looping, muted, autoplay)) = config else {
            forget(context, node)?;
            continue;
        };
        ensure(context, node)?;
        let (removed, changed, loop_changed) = {
            let state = shared(context);
            let mut state = state.borrow_mut();
            let activated = state.media.is_activated(state.activation);
            let policy = state.media.autoplay_policy;
            let record = state.media.records.get_mut(&node).expect("record");
            let removed = record.connected && !connected;
            let changed = source_change_requires_load(record, &signature, connected);
            let loop_changed = record.data.settings.looping != looping;
            record.connected = connected;
            record.source_sig = signature;
            // muted 属性是 defaultMuted；初次创建时采用它，之后 muted 属性和运行时静音独立。
            if record.data.generation == 0 && !record.muted_override {
                record.data.settings.muted = muted;
            }
            record.data.settings.looping = looping;
            if !record.autoplay_disabled && autoplay && record.data.paused && !record.data.ended {
                record.autoplay_pending = true;
            } else if !autoplay {
                record.autoplay_pending = false;
            }
            if !removed
                && !changed
                && !record.autoplay_disabled
                && record.autoplay_pending
                && record.data.ready_state >= 3
                && record.data.paused
                && record.transport.is_none()
            {
                record.autoplay_disabled = true;
                record.autoplay_pending = false;
                if policy.allows(record.data.settings.muted, activated) {
                    let request = state.media.command(node, MediaCommandKind::Play);
                    let rec = state.media.records.get_mut(&node).expect("record");
                    rec.transport = Some((request, false));
                    rec.data.pending_paused = Some(false);
                }
            }
            (removed, changed, loop_changed)
        };
        if removed {
            dispose(context, node)?;
        } else if changed {
            load(context, node)?;
        } else if loop_changed {
            queue_setting(context, node, MediaCommandKind::SetLoop { looping });
        }
    }
    Ok(())
}

fn dispose(context: &mut Context, node: NodeId) -> JsResult<()> {
    crate::mse::detach(context, node)?;
    settle(context, node, None, Some(("AbortError", "媒体节点已移除")))?;
    let state = shared(context);
    let mut state = state.borrow_mut();
    state
        .media
        .commands
        .retain(|c| c.node != node || matches!(c.kind, MediaCommandKind::Dispose));
    let generation = state
        .media
        .records
        .get(&node)
        .map_or(0, |r| r.data.generation);
    if generation != 0 {
        state.media.command(node, MediaCommandKind::Dispose);
    }
    if let Some(record) = state.media.records.get_mut(&node) {
        let settings = record.data.settings;
        record.data = MediaState {
            settings,
            ..MediaState::default()
        };
        record.transport = None;
        record.seek = None;
        record.restart_after_seek = false;
        record.terminal = false;
        record.candidates.clear();
        record.candidate_index = 0;
        record.autoplay_disabled = false;
        record.autoplay_pending = false;
        record.selection_exhausted = false;
        record.settings_requests.clear();
    }
    state.dom.mark(node);
    Ok(())
}

pub(crate) fn forget(context: &mut Context, node: NodeId) -> JsResult<()> {
    if shared(context).borrow().media.records.contains_key(&node) {
        dispose(context, node)?;
        shared(context).borrow_mut().media.records.remove(&node);
    }
    Ok(())
}

pub(crate) fn reload_for_src_object(context: &mut Context, node: NodeId) -> JsResult<()> {
    load(context, node)
}

fn queue_rejected_source_errors(context: &mut Context, rejected: Vec<NodeId>) {
    if rejected.is_empty() {
        return;
    }
    let need_schedule = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        state.media.queued_source_errors.extend(rejected);
        if state.media.source_errors_queued {
            false
        } else {
            state.media.source_errors_queued = true;
            true
        }
    };
    if need_schedule {
        bind::queue_microtask(context, "mediaSourceErrors", flush_source_errors_cb);
    }
}

fn flush_source_errors_cb(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    loop {
        let next = {
            let state = shared(context);
            let mut state = state.borrow_mut();
            match state.media.queued_source_errors.pop_front() {
                Some(node) => Some(node),
                None => {
                    state.media.source_errors_queued = false;
                    None
                }
            }
        };
        let Some(source_node) = next else {
            break;
        };
        if shared(context).borrow().dom.exists(source_node) {
            fire(context, source_node, "error")?;
        }
    }
    Ok(JsValue::undefined())
}

fn queue_property_event(context: &mut Context, node: NodeId, kind: &'static str) {
    let need_schedule = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        state.media.queued_property_events.push_back((node, kind));
        if state.media.property_events_queued {
            false
        } else {
            state.media.property_events_queued = true;
            true
        }
    };
    if need_schedule {
        bind::queue_microtask(context, "mediaPropertyEvents", flush_property_events_cb);
    }
}

fn flush_property_events_cb(
    _: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    loop {
        let next = {
            let state = shared(context);
            let mut state = state.borrow_mut();
            match state.media.queued_property_events.pop_front() {
                Some(entry) => Some(entry),
                None => {
                    state.media.property_events_queued = false;
                    None
                }
            }
        };
        let Some((node, kind)) = next else {
            break;
        };
        if shared(context).borrow().dom.exists(node) {
            fire(context, node, kind)?;
        }
    }
    Ok(JsValue::undefined())
}

fn load(context: &mut Context, node: NodeId) -> JsResult<()> {
    ensure(context, node)?;
    crate::mse::detach(context, node)?;
    settle(
        context,
        node,
        None,
        Some(("AbortError", "媒体源已重新加载")),
    )?;
    let (rejected_sources, pending_mse) = prepare_load(context, node);
    if let Some((generation, source_id, settings)) = pending_mse {
        finish_mse_attach(context, node, generation, source_id, settings)?;
    }
    queue_rejected_source_errors(context, rejected_sources);
    Ok(())
}

fn prepare_load(
    context: &mut Context,
    node: NodeId,
) -> (Vec<NodeId>, Option<(u64, u32, MediaSettings)>) {
    let state = shared(context);
    let mut state = state.borrow_mut();
    let has_autoplay = state.dom.get_attr(node, "autoplay").is_some();
    let src_object = state.media.records[&node].src_object;
    let resolved = collect_sources(&state.dom, &state.url, node, |mime| {
        state.media.can_play_type(mime)
    });
    let first_url = if src_object.is_some() {
        None
    } else {
        resolved.candidates.first().map(|c| c.url.clone())
    };
    let mse_id = src_object.or_else(|| {
        first_url
            .as_deref()
            .and_then(|url| state.mse.lookup_url(url))
    });
    let has_source = mse_id.is_some() || first_url.is_some();
    let generation = state.media.next();
    state
        .media
        .commands
        .retain(|c| c.node != node || (!has_source && matches!(c.kind, MediaCommandKind::Dispose)));
    let record = state.media.records.get_mut(&node).expect("record");
    let previous_generation = record.data.generation;
    let settings = record.data.settings;
    record.source_sig = resolved.signature;
    record.from_attr = resolved.from_attr;
    record.candidates = resolved.candidates;
    record.candidate_index = 0;
    record.autoplay_disabled = false;
    record.autoplay_pending = has_autoplay;
    record.selection_exhausted = !has_source && !resolved.rejected_sources.is_empty();
    record.transport = None;
    record.seek = None;
    record.restart_after_seek = false;
    record.terminal = false;
    record.settings_requests.clear();
    let network_state = if has_source {
        2
    } else if !resolved.rejected_sources.is_empty() {
        3
    } else {
        0
    };
    record.data = MediaState {
        generation,
        src: first_url.clone().unwrap_or_default(),
        settings,
        network_state,
        ..MediaState::default()
    };
    let pending_mse = if let Some(source_id) = mse_id {
        Some((generation, source_id, settings))
    } else if let Some(src) = first_url {
        state
            .media
            .command(node, MediaCommandKind::Load { src, settings });
        None
    } else {
        record.data.generation = 0;
        if previous_generation != 0 {
            let request_id = state.media.next();
            state.media.commands.push(MediaCommand {
                node,
                generation: previous_generation,
                request_id,
                kind: MediaCommandKind::Dispose,
            });
        }
        None
    };
    state.dom.mark(node);
    (resolved.rejected_sources, pending_mse)
}

fn finish_mse_attach(
    context: &mut Context,
    node: NodeId,
    generation: u64,
    source_id: u32,
    settings: MediaSettings,
) -> JsResult<()> {
    if crate::mse::attach(context, node, generation, source_id) {
        let state = shared(context);
        let mut state = state.borrow_mut();
        if let Some(rec) = state.media.records.get_mut(&node) {
            rec.mse_source = Some(source_id);
        }
        state.media.command(
            node,
            MediaCommandKind::LoadMse {
                source_id,
                settings,
            },
        );
        return Ok(());
    }
    {
        let state = shared(context);
        let mut state = state.borrow_mut();
        if let Some(rec) = state.media.records.get_mut(&node) {
            rec.data.network_state = 3;
            rec.data.error = Some(MediaError {
                code: 4,
                message: "MediaSource 已被占用或不可用".to_owned(),
            });
            rec.terminal = true;
        }
        state.dom.mark(node);
    }
    fire(context, node, "error")
}

pub(crate) fn queue_setting(context: &mut Context, node: NodeId, kind: MediaCommandKind) {
    let state = shared(context);
    let mut state = state.borrow_mut();
    if state.media.records[&node].data.generation != 0 && !state.media.records[&node].terminal {
        let request = state.media.command(node, kind.clone());
        let pending = &mut state
            .media
            .records
            .get_mut(&node)
            .expect("record")
            .settings_requests;
        pending.retain(|(_, previous)| {
            std::mem::discriminant(previous) != std::mem::discriminant(&kind)
        });
        pending.push((request, kind));
    }
    state.dom.mark(node);
}

fn prepare_play(context: &mut Context, node: NodeId) -> JsResult<bool> {
    let needs_load = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let rec = state.media.records.get_mut(&node).expect("record");
        rec.autoplay_disabled = true;
        rec.autoplay_pending = false;
        rec.data.generation == 0 && !rec.selection_exhausted
    };
    if needs_load {
        load(context, node)?;
        // 新 load 会重置 autoplay_disabled，脚本显式调用 play() 仍需保持禁用后续隐式 autoplay。
        if let Some(rec) = shared(context).borrow_mut().media.records.get_mut(&node) {
            rec.autoplay_disabled = true;
            rec.autoplay_pending = false;
        }
    }
    let (ended, seeking, generation) = {
        let state = shared(context);
        let state = state.borrow();
        let data = &state.media.records[&node].data;
        (data.ended, data.seeking, data.generation)
    };
    if ended && !seeking {
        seek(context, node, 0.)?;
        if !active(context, node, generation) {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(crate) fn play(context: &mut Context, node: NodeId) -> JsResult<JsValue> {
    ensure(context, node)?;
    if !prepare_play(context, node)? {
        let error = dom_error(context, "媒体源在 seeking 事件中已失效", "AbortError");
        return native::settled(Err(error), context);
    }
    let (generation, terminal, error, ready, paused, existing, allowed_by_policy) = {
        let state = shared(context);
        let state = state.borrow();
        let r = &state.media.records[&node];
        let allowed = state.media.autoplay_policy.allows(
            r.data.settings.muted,
            state.media.is_activated(state.activation),
        );
        (
            r.data.generation,
            r.terminal,
            r.data.error.clone(),
            r.data.ready_state,
            r.data.paused,
            r.transport,
            allowed,
        )
    };
    if generation == 0 || terminal {
        let error = dom_error(
            context,
            error
                .as_ref()
                .map_or("没有可播放的媒体源", |e| e.message.as_str()),
            "NotSupportedError",
        );
        return native::settled(Err(error), context);
    }
    if !allowed_by_policy {
        let error = dom_error(
            context,
            "play() failed because the user didn't interact with the document first.",
            "NotAllowedError",
        );
        return native::settled(Err(error), context);
    }
    if !paused && ready >= 3 && existing.is_none() {
        return native::settled(Ok(JsValue::undefined()), context);
    }
    let request = if let Some((request, false)) = existing {
        request
    } else {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let request = state.media.command(node, MediaCommandKind::Play);
        let rec = state.media.records.get_mut(&node).expect("record");
        rec.transport = Some((request, false));
        rec.data.pending_paused = Some(false);
        state.dom.mark(node);
        request
    };
    promise(context, node, request)
}

pub(crate) fn pause(context: &mut Context, node: NodeId) -> JsResult<()> {
    ensure(context, node)?;
    settle(
        context,
        node,
        None,
        Some(("AbortError", "play() 被 pause() 中断")),
    )?;
    let state = shared(context);
    let mut state = state.borrow_mut();
    let r = state.media.records.get_mut(&node).expect("record");
    r.autoplay_disabled = true;
    r.autoplay_pending = false;
    if r.data.generation != 0 && (!r.data.paused || r.transport.is_some()) {
        let request = state.media.command(node, MediaCommandKind::Pause);
        let r = state.media.records.get_mut(&node).expect("record");
        r.transport = Some((request, true));
        r.data.pending_paused = Some(true);
        r.restart_after_seek = false;
        state.dom.mark(node);
    }
    Ok(())
}

pub(crate) fn seek(context: &mut Context, node: NodeId, position: f64) -> JsResult<()> {
    ensure(context, node)?;
    if !position.is_finite() || position < 0. {
        return Err(type_error("currentTime 必须是有限非负数"));
    }
    let supported = {
        let state = shared(context);
        let state = state.borrow();
        let r = &state.media.records[&node];
        !r.terminal && r.data.ready_state >= 1 && r.data.seekable
    };
    if !supported {
        return Err(dom_error(
            context,
            "宿主尚未确认媒体可 seek",
            "NotSupportedError",
        ));
    }
    {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let duration = state.media.records[&node]
            .data
            .duration
            .unwrap_or(f64::INFINITY);
        let target_time = position.min(duration);
        let request = state.media.command(
            node,
            MediaCommandKind::Seek {
                current_time: target_time,
            },
        );
        let r = state.media.records.get_mut(&node).expect("record");
        r.seek = Some(request);
        r.data.seeking = true;
        r.data.pending_seek_time = Some(target_time);
        state.dom.mark(node);
    }
    fire(context, node, "seeking")
}

impl Document {
    /// Whether a media element of the document is playing with sound, as its backend last
    /// acknowledged: what a host that lets background pages go must keep alive.
    pub fn media_audible(&self) -> bool {
        self.state.borrow().media.records.values().any(|record| {
            let data = &record.data;
            data.generation != 0
                && !data.paused
                && !data.ended
                && !data.settings.muted
                && data.settings.volume > 0.
        })
    }

    /// Whether playback or an unsettled operation still needs the page's media pump. Muted
    /// playback also counts, as does a play request not yet acknowledged by the backend.
    pub fn media_blocks_freeze(&self) -> bool {
        let state = self.state.borrow();
        !state.media.commands.is_empty()
            || state.media.records.values().any(|record| {
                let data = &record.data;
                data.generation != 0
                    && !record.terminal
                    && ((!data.paused && !data.ended)
                        || data.network_state == 2
                        || record.transport.is_some()
                        || record.seek.is_some()
                        || !record.settings_requests.is_empty())
            })
    }

    /// 设置宿主同步媒体能力查询回调（用于 `canPlayType()` 与 `<source>` 选源）。
    pub fn set_media_can_play(&self, checker: Option<MediaTypeCheck>) {
        self.state.borrow_mut().media.can_play = checker;
    }

    /// 设置当前文档的自动播放策略。
    pub fn set_autoplay_policy(&self, policy: AutoplayPolicy) {
        self.state.borrow_mut().media.autoplay_policy = policy;
    }

    /// 授予当前文档粘性媒体自动播放激活（用于用户主动导航或点击链接打开的目标页）。
    /// 不授予瞬时用户激活，剪贴板/弹窗/文件选择器等安全权限不受影响。
    pub fn grant_media_activation(&self) {
        self.state.borrow_mut().media.user_activated = true;
    }

    /// 返回当前文档是否处于最近用户交互的瞬时激活窗口内（用于判断是否继承导航激活）。
    pub fn has_user_activation(&self) -> bool {
        self.state.borrow().has_activation()
    }

    /// 排空媒体命令。Load 隐含释放同 node 的旧代，Dispose 释放指定代。
    /// 宿主必须串行处理命令，且在每次异步操作完成时核对 node/generation/request_id。
    pub fn take_media_commands(&self) -> Vec<MediaCommand> {
        std::mem::take(&mut self.state.borrow_mut().media.commands)
    }

    /// 注入真实宿主反馈并交付事件、Promise 微任务。陈旧回执返回 false，非法回执返回错误。
    /// Context 必须来自安装这个 Document 的 Runtime，不能跨 realm 注入。
    pub fn media_update(
        &self,
        runtime: &mut verve::Runtime,
        node: NodeId,
        generation: u64,
        update: MediaUpdate,
    ) -> JsResult<bool> {
        let context = runtime.context();
        let installed = crate::state::try_shared(context);
        if !installed
            .as_ref()
            .is_some_and(|state| Rc::ptr_eq(&self.state, state))
        {
            return Err(type_error("媒体反馈来自不同的 Runtime"));
        }
        if !active(context, node, generation) {
            return Ok(false);
        }
        if matches!(
            update,
            MediaUpdate::MseBufferUpdated { .. } | MediaUpdate::MseBufferError { .. }
        ) {
            let applied = crate::mse::handle_update(context, node, generation, update)?;
            runtime.run_microtasks();
            return Ok(applied);
        }
        let Some(effects) = apply(context, node, update)? else {
            return Ok(false);
        };
        if let Some(source_node) = effects.source_error
            && shared(context).borrow().dom.exists(source_node)
        {
            fire(context, source_node, "error")?;
        }
        for event in effects.events {
            // 事件处理器可以同步换源、移除节点或改变 transport，后续旧事件不能泄漏。
            if !same_generation(context, node, generation) {
                break;
            }
            if let Some((request, paused)) = effects.transport {
                let current = shared(context).borrow().media.records[&node].transport;
                if current != Some((request, paused)) {
                    break;
                }
            }
            fire(context, node, event)?;
        }
        if same_generation(context, node, generation) {
            if let Some((request, failure)) = effects.settlement {
                settle(
                    context,
                    node,
                    request,
                    failure
                        .as_ref()
                        .map(|(name, message)| (name.as_str(), message.as_str())),
                )?;
            }
            if let Some(transport) = effects.transport {
                let state = shared(context);
                let mut state = state.borrow_mut();
                let r = state.media.records.get_mut(&node).expect("record");
                if r.transport == Some(transport) {
                    r.transport = None;
                }
            }
        }
        runtime.run_microtasks();
        Ok(true)
    }
}

pub(crate) fn same_generation(context: &Context, node: NodeId, generation: u64) -> bool {
    let state = shared(context);
    let state = state.borrow();
    state.dom.exists(node)
        && state
            .media
            .records
            .get(&node)
            .is_some_and(|r| r.data.generation == generation)
}

pub(crate) const METHODS: &[Method] = &[
    ("play", 0, |this, _, cx| {
        let node = node_of(this)?;
        match play(cx, node) {
            Ok(promise) => Ok(promise),
            Err(error) => native::settled(Err(error), cx),
        }
    }),
    ("pause", 0, |this, _, cx| {
        let node = node_of(this)?;
        pause(cx, node)?;
        Ok(JsValue::undefined())
    }),
    ("load", 0, |this, _, cx| {
        let node = node_of(this)?;
        load(cx, node)?;
        Ok(JsValue::undefined())
    }),
    // 解码能力由宿主同步查询回调决定，不能凭 MIME 文本虚报本机解码能力。
    ("canPlayType", 1, |this, args, cx| {
        let node = node_of(this)?;
        ensure(cx, node)?;
        let mime = native::arg_text(args, 0, cx)?;
        let answer = shared(cx).borrow().media.can_play_type(&mime);
        Ok(js_text(answer.as_str()))
    }),
    ("fastSeek", 1, |this, args, cx| {
        let node = node_of(this)?;
        let time = arg(args, 0).to_number(cx)?;
        seek(cx, node, time)?;
        Ok(JsValue::undefined())
    }),
    ("addTextTrack", 3, |_, _, cx| Ok(native::object(cx).into())),
];

fn read(
    this: &JsValue,
    context: &mut Context,
    f: impl FnOnce(&MediaState) -> JsValue,
) -> JsResult<JsValue> {
    let node = node_of(this)?;
    ensure(context, node)?;
    Ok(f(&shared(context).borrow().media.records[&node].data))
}

fn setting(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
    key: &str,
) -> JsResult<JsValue> {
    let node = node_of(this)?;
    ensure(context, node)?;
    let value = arg(args, 0);
    let number = if key == "muted" {
        0.
    } else {
        value.to_number(context)?
    };
    if key == "playbackRate" && (!number.is_finite() || number <= 0. || number > 16.) {
        return Err(dom_error(
            context,
            "只支持大于 0 且不超过 16 的有限播放速率",
            "NotSupportedError",
        ));
    }
    if key == "volume" && (!number.is_finite() || !(0. ..=1.).contains(&number)) {
        return Err(dom_error(
            context,
            "volume 必须在 0 到 1 之间",
            "IndexSizeError",
        ));
    }
    let (command, event) = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let record = state.media.records.get_mut(&node).expect("record");
        if key == "muted" {
            record.muted_override = true;
        }
        let settings = &mut record.data.settings;
        match key {
            "muted" => {
                let next = value.to_boolean();
                let changed = settings.muted != next;
                settings.muted = next;
                (
                    MediaCommandKind::SetMuted { muted: next },
                    changed.then_some("volumechange"),
                )
            }
            "playbackRate" => {
                let changed = settings.playback_rate != number;
                settings.playback_rate = number;
                (
                    MediaCommandKind::SetPlaybackRate { rate: number },
                    changed.then_some("ratechange"),
                )
            }
            _ => {
                let changed = settings.volume != number;
                settings.volume = number;
                (
                    MediaCommandKind::SetVolume { volume: number },
                    changed.then_some("volumechange"),
                )
            }
        }
    };
    queue_setting(context, node, command);
    if let Some(kind) = event {
        queue_property_event(context, node, kind);
    }
    Ok(JsValue::undefined())
}

pub(crate) const ACCESSORS: &[Accessor] = &[
    (
        "paused",
        Some(|this, _, cx| read(this, cx, |s| s.paused.into())),
        None,
    ),
    (
        "ended",
        Some(|this, _, cx| read(this, cx, |s| s.ended.into())),
        None,
    ),
    (
        "duration",
        Some(|this, _, cx| read(this, cx, |s| s.duration.unwrap_or(f64::NAN).into())),
        None,
    ),
    (
        "readyState",
        Some(|this, _, cx| read(this, cx, |s| u32::from(s.ready_state).into())),
        None,
    ),
    (
        "networkState",
        Some(|this, _, cx| read(this, cx, |s| u32::from(s.network_state).into())),
        None,
    ),
    (
        "seeking",
        Some(|this, _, cx| read(this, cx, |s| s.seeking.into())),
        None,
    ),
    (
        "videoWidth",
        Some(|this, _, cx| read(this, cx, |s| s.width.into())),
        None,
    ),
    (
        "videoHeight",
        Some(|this, _, cx| read(this, cx, |s| s.height.into())),
        None,
    ),
    (
        "currentSrc",
        Some(|this, _, cx| read(this, cx, |s| js_text(&s.src))),
        None,
    ),
    (
        "currentTime",
        Some(|this, _, cx| read(this, cx, |s| s.current_time.into())),
        Some(|this, args, cx| {
            let node = node_of(this)?;
            let time = arg(args, 0).to_number(cx)?;
            seek(cx, node, time)?;
            Ok(JsValue::undefined())
        }),
    ),
    (
        "muted",
        Some(|this, _, cx| read(this, cx, |s| s.settings.muted.into())),
        Some(|this, args, cx| setting(this, args, cx, "muted")),
    ),
    (
        "playbackRate",
        Some(|this, _, cx| read(this, cx, |s| s.settings.playback_rate.into())),
        Some(|this, args, cx| setting(this, args, cx, "playbackRate")),
    ),
    (
        "volume",
        Some(|this, _, cx| read(this, cx, |s| s.settings.volume.into())),
        Some(|this, args, cx| setting(this, args, cx, "volume")),
    ),
    (
        "error",
        Some(|this, _, cx| {
            let node = node_of(this)?;
            ensure(cx, node)?;
            let error = shared(cx).borrow().media.records[&node].data.error.clone();
            match error {
                None => Ok(JsValue::null()),
                Some(error) => {
                    let object = native::object(cx);
                    bind::set(&object, "code", u32::from(error.code), cx)?;
                    bind::set(&object, "message", js_text(&error.message), cx)?;
                    Ok(object.into())
                }
            }
        }),
        None,
    ),
    (
        "srcObject",
        Some(bind::mse::src_object_get),
        Some(bind::mse::src_object_set),
    ),
    (
        "buffered",
        Some(|this, _, cx| {
            let node = node_of(this)?;
            ensure(cx, node)?;
            let ranges = {
                let state = shared(cx);
                let state = state.borrow();
                crate::mse::buffered_for_node(&state, node)
                    .unwrap_or_else(|| state.media.records[&node].data.buffered.clone())
            };
            bind::platform::time_ranges(cx, &ranges)
        }),
        None,
    ),
    (
        "played",
        Some(|this, _, cx| {
            let node = node_of(this)?;
            ensure(cx, node)?;
            let ranges = shared(cx).borrow().media.records[&node].data.played.clone();
            bind::platform::time_ranges(cx, &ranges)
        }),
        None,
    ),
    (
        "seekable",
        Some(|this, _, cx| {
            let node = node_of(this)?;
            ensure(cx, node)?;
            let ranges = {
                let state = shared(cx);
                let state = state.borrow();
                if let Some(mse_ranges) = crate::mse::seekable_for_node(&state, node) {
                    mse_ranges
                } else {
                    let data = &state.media.records[&node].data;
                    data.seekable
                        .then_some(data.duration)
                        .flatten()
                        .filter(|d| d.is_finite() && *d > 0.)
                        .map(|d| vec![(0., d)])
                        .unwrap_or_default()
                }
            };
            bind::platform::time_ranges(cx, &ranges)
        }),
        None,
    ),
    (
        "textTracks",
        Some(|_, _, cx| Ok(native::array(cx, Vec::new()))),
        None,
    ),
];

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
    merge_played_span, normalize_ranges, source_signature,
};
use crate::state::{State, shared};
use crate::{Document, NodeId};

pub use crate::media_protocol::{
    AppendMode, EndOfStreamError, MediaCommand, MediaCommandKind, MediaError, MediaSettings,
    MediaSourceReadyState, MediaState, MediaUpdate, MseErrorKind,
};

#[derive(Default)]
pub(crate) struct MediaStore {
    pub records: HashMap<NodeId, Record>,
    commands: Vec<MediaCommand>,
    serial: u64,
    pub can_play: Option<MediaTypeCheck>,
    pub autoplay_policy: AutoplayPolicy,
    queued_source_errors: VecDeque<NodeId>,
    source_errors_queued: bool,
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
            let activated = state.activation.is_some();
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
        let allowed = state
            .media
            .autoplay_policy
            .allows(r.data.settings.muted, state.activation.is_some());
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

    /// 设置宿主同步媒体能力查询回调（用于 `canPlayType()` 与 `<source>` 选源）。
    pub fn set_media_can_play(&self, checker: Option<MediaTypeCheck>) {
        self.state.borrow_mut().media.can_play = checker;
    }

    /// 设置当前文档的自动播放策略。
    pub fn set_autoplay_policy(&self, policy: AutoplayPolicy) {
        self.state.borrow_mut().media.autoplay_policy = policy;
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

fn same_generation(context: &Context, node: NodeId, generation: u64) -> bool {
    let state = shared(context);
    let state = state.borrow();
    state.dom.exists(node)
        && state
            .media
            .records
            .get(&node)
            .is_some_and(|r| r.data.generation == generation)
}

/// A play promise settled: which one (none for all), and the error it was rejected with.
type Settlement = (Option<u64>, Option<(String, String)>);
#[derive(Default)]
struct Effects {
    events: Vec<&'static str>,
    settlement: Option<Settlement>,
    transport: Option<(u64, bool)>,
    /// `<source>` 候选加载失败并自动切往下一候选时，需在失败 `<source>` 节点上派发 `error`。
    source_error: Option<NodeId>,
}

fn position(value: f64) -> JsResult<f64> {
    if value.is_finite() && value >= 0. {
        Ok(value)
    } else {
        Err(type_error("宿主媒体时间必须是有限非负数"))
    }
}

/// The record of an element that has one, and no effects yet. Each `apply_*` below is what one
/// `MediaUpdate` does to that record.
fn open_record(state: &mut State, node: NodeId) -> (&mut Record, Effects) {
    let record = state.media.records.get_mut(&node).expect("active record");
    (record, Effects::default())
}

fn apply(context: &mut Context, node: NodeId, update: MediaUpdate) -> JsResult<Option<Effects>> {
    let state = shared(context);
    let mut state = state.borrow_mut();
    let effects = match update {
        MediaUpdate::Metadata {
            duration,
            width,
            height,
            seekable,
        } => apply_metadata(&mut state, node, duration, width, height, seekable)?,
        MediaUpdate::FrameReady => apply_frame_ready(&mut state, node)?,
        MediaUpdate::Playing { request_id } => apply_playing(&mut state, node, request_id)?,
        MediaUpdate::Paused { request_id } => apply_paused(&mut state, node, request_id)?,
        MediaUpdate::Time { current_time } => apply_time(&mut state, node, current_time)?,
        MediaUpdate::Buffered { ranges } => apply_buffered(&mut state, node, &ranges)?,
        MediaUpdate::Seeked {
            request_id,
            current_time,
        } => apply_seeked(&mut state, node, request_id, current_time)?,
        MediaUpdate::Ended => apply_ended(&mut state, node)?,
        MediaUpdate::Error { code, message } => apply_error(&mut state, node, code, message)?,
        MediaUpdate::CommandFailed {
            request_id,
            message,
        } => apply_command_failed(&mut state, node, request_id, message)?,
        MediaUpdate::MseBufferUpdated { .. } | MediaUpdate::MseBufferError { .. } => None,
    };
    if effects.is_some() {
        state.dom.mark(node);
    }
    Ok(effects)
}

fn apply_metadata(
    state: &mut State,
    node: NodeId,
    duration: f64,
    width: u32,
    height: u32,
    seekable: bool,
) -> JsResult<Option<Effects>> {
    let (r, mut effects) = open_record(state, node);
    if duration.is_nan() || duration < 0. {
        return Err(type_error("宿主 duration 必须非负或为正无穷"));
    }
    if r.data.ready_state == 0 {
        effects.events.push("loadedmetadata");
    } else if r.data.duration != Some(duration) {
        effects.events.push("durationchange");
    }
    r.data.duration = Some(duration);
    r.data.width = width;
    r.data.height = height;
    r.data.seekable = seekable;
    r.data.ready_state = r.data.ready_state.max(1);
    Ok(Some(effects))
}

fn apply_frame_ready(state: &mut State, node: NodeId) -> JsResult<Option<Effects>> {
    let activated = state.activation.is_some();
    let policy = state.media.autoplay_policy;
    let should_autoplay = {
        let (r, _) = open_record(state, node);
        if r.data.ready_state == 0 {
            return Err(type_error("首帧之前必须先交付 Metadata"));
        }
        if r.data.ready_state >= 3 {
            return Ok(None);
        }
        r.data.ready_state = 3;
        r.data.network_state = 1;
        let pending = !r.autoplay_disabled && r.autoplay_pending;
        // 规范：首次到达 canplay 时消费本次自动播放资格，被策略拦截后绝不在后续页面点击时复活。
        if pending {
            r.autoplay_disabled = true;
            r.autoplay_pending = false;
        }
        pending
            && r.data.paused
            && r.transport.is_none()
            && policy.allows(r.data.settings.muted, activated)
    };
    let mut effects = Effects::default();
    effects.events.extend(["loadeddata", "canplay"]);
    if should_autoplay {
        let request = state.media.command(node, MediaCommandKind::Play);
        let rec = state.media.records.get_mut(&node).expect("record");
        rec.transport = Some((request, false));
        rec.data.pending_paused = Some(false);
    }
    Ok(Some(effects))
}

fn apply_playing(state: &mut State, node: NodeId, request_id: u64) -> JsResult<Option<Effects>> {
    let (r, mut effects) = open_record(state, node);
    if r.transport != Some((request_id, false)) {
        return Ok(None);
    }
    if r.data.ready_state < 3 {
        return Err(type_error("真正的首帧之前不能确认 Playing"));
    }
    if r.data.paused {
        effects.events.push("play");
    }
    effects.events.push("playing");
    r.data.paused = false;
    r.data.pending_paused = None;
    r.data.ended = false;
    r.data.error = None;
    effects.transport = r.transport;
    effects.settlement = Some((Some(request_id), None));
    Ok(Some(effects))
}

fn apply_paused(state: &mut State, node: NodeId, request_id: u64) -> JsResult<Option<Effects>> {
    let (r, mut effects) = open_record(state, node);
    if r.transport != Some((request_id, true)) {
        return Ok(None);
    }
    r.data.paused = true;
    r.data.pending_paused = None;
    effects.events.push("pause");
    effects.transport = r.transport;
    Ok(Some(effects))
}

fn apply_time(state: &mut State, node: NodeId, current_time: f64) -> JsResult<Option<Effects>> {
    let (r, mut effects) = open_record(state, node);
    let time = position(current_time)?;
    if r.data.ready_state < 3 || r.data.seeking || r.data.ended {
        return Ok(None);
    }
    let prev = r.data.current_time;
    let next = time.min(r.data.duration.unwrap_or(f64::INFINITY));
    r.data.current_time = next;
    if !r.data.paused && next > prev {
        merge_played_span(&mut r.data.played, prev, next);
    }
    effects.events.push("timeupdate");
    Ok(Some(effects))
}

fn apply_buffered(
    state: &mut State,
    node: NodeId,
    ranges: &[(f64, f64)],
) -> JsResult<Option<Effects>> {
    let Some(normalized) = normalize_ranges(ranges) else {
        return Err(type_error("宿主 buffered 区间必须满足 0 <= start <= end"));
    };
    let (r, mut effects) = open_record(state, node);
    if r.data.buffered == normalized {
        return Ok(None);
    }
    r.data.buffered = normalized;
    effects.events.push("progress");
    Ok(Some(effects))
}

fn apply_seeked(
    state: &mut State,
    node: NodeId,
    request_id: u64,
    current_time: f64,
) -> JsResult<Option<Effects>> {
    let (r, mut effects) = open_record(state, node);
    if r.seek != Some(request_id) {
        return Ok(None);
    }
    r.data.current_time = position(current_time)?.min(r.data.duration.unwrap_or(f64::INFINITY));
    r.data.seeking = false;
    r.data.pending_seek_time = None;
    r.data.ended = false;
    r.seek = None;
    effects.events.extend(["timeupdate", "seeked"]);
    if r.restart_after_seek {
        r.restart_after_seek = false;
        let request = state.media.command(node, MediaCommandKind::Play);
        let rec = state.media.records.get_mut(&node).expect("record");
        rec.transport = Some((request, false));
        rec.data.pending_paused = Some(false);
    }
    Ok(Some(effects))
}

fn apply_ended(state: &mut State, node: NodeId) -> JsResult<Option<Effects>> {
    let (r, mut effects) = open_record(state, node);
    if r.data.ready_state < 3 || r.data.ended || r.data.seeking || r.data.paused {
        return Ok(None);
    }
    if r.data.settings.looping && r.data.seekable {
        r.data.seeking = true;
        r.data.pending_seek_time = Some(0.);
        r.restart_after_seek = true;
        let request = state
            .media
            .command(node, MediaCommandKind::Seek { current_time: 0. });
        state.media.records.get_mut(&node).expect("record").seek = Some(request);
        effects.events.push("seeking");
    } else {
        r.data.paused = true;
        r.data.pending_paused = None;
        r.data.ended = true;
        effects.settlement = r.transport.map(|(request, _)| {
            (
                Some(request),
                Some(("AbortError".into(), "媒体播放已经结束".into())),
            )
        });
        r.transport = None;
        if let Some(duration) = r.data.duration.filter(|d| d.is_finite()) {
            r.data.current_time = duration;
        }
        effects.events.extend(["timeupdate", "ended"]);
    }
    Ok(Some(effects))
}

fn advance_source_candidate(
    state: &mut State,
    node: NodeId,
    failed_source: Option<NodeId>,
    next_idx: usize,
    next_url: String,
    settings: MediaSettings,
    had_play: bool,
) -> Effects {
    let next_gen = state.media.next();
    state.media.commands.retain(|c| c.node != node);
    let r = state.media.records.get_mut(&node).expect("active record");
    r.candidate_index = next_idx;
    r.seek = None;
    r.restart_after_seek = false;
    r.settings_requests.clear();
    r.data = MediaState {
        generation: next_gen,
        src: next_url.clone(),
        settings,
        network_state: 2,
        ..MediaState::default()
    };
    state.media.command(
        node,
        MediaCommandKind::Load {
            src: next_url,
            settings,
        },
    );
    if had_play {
        let play_req = state.media.command(node, MediaCommandKind::Play);
        let r = state.media.records.get_mut(&node).expect("active record");
        r.transport = Some((play_req, false));
        r.data.pending_paused = Some(false);
        for (req, _) in &mut r.pending {
            *req = play_req;
        }
    }
    Effects {
        source_error: failed_source,
        ..Effects::default()
    }
}

fn apply_error(
    state: &mut State,
    node: NodeId,
    code: u16,
    message: String,
) -> JsResult<Option<Effects>> {
    if !(1..=4).contains(&code) {
        return Err(type_error("MediaError code 必须为 1..=4"));
    }
    // 仅在尚未进入 HAVE_METADATA (ready_state == 0) 时允许 `<source>` 候选回退。
    let source_selection = {
        let r = state.media.records.get(&node).expect("active record");
        if !r.from_attr && r.data.ready_state == 0 {
            let failed_source = r
                .candidates
                .get(r.candidate_index)
                .and_then(|c| c.source_node);
            if r.candidate_index + 1 < r.candidates.len() {
                Some(Ok((
                    failed_source,
                    r.candidate_index + 1,
                    r.candidates[r.candidate_index + 1].url.clone(),
                    r.data.settings,
                    r.transport.is_some_and(|(_, paused)| !paused),
                )))
            } else {
                Some(Err(failed_source))
            }
        } else {
            None
        }
    };
    if let Some(Ok((failed, next_idx, next_url, settings, had_play))) = source_selection {
        let effects =
            advance_source_candidate(state, node, failed, next_idx, next_url, settings, had_play);
        return Ok(Some(effects));
    }
    let (r, mut effects) = open_record(state, node);
    r.data.paused = true;
    r.data.pending_paused = None;
    r.data.seeking = false;
    r.data.pending_seek_time = None;
    r.data.ready_state = 0;
    r.data.network_state = 3;
    r.transport = None;
    r.seek = None;
    r.restart_after_seek = false;
    r.terminal = true;
    effects.settlement = Some((None, Some(("NotSupportedError".into(), message.clone()))));
    if let Some(Err(last_source)) = source_selection {
        // HTML 规范：`<source>` 模式耗尽全部候选时错误派发在最后一个 `<source>`，元素自身 `error` 保持 null。
        r.data.error = None;
        r.selection_exhausted = true;
        effects.source_error = last_source;
    } else {
        r.data.error = Some(MediaError { code, message });
        effects.events.push("error");
    }
    state.media.commands.retain(|c| c.node != node);
    Ok(Some(effects))
}

fn apply_command_failed(
    state: &mut State,
    node: NodeId,
    request_id: u64,
    message: String,
) -> JsResult<Option<Effects>> {
    let (r, mut effects) = open_record(state, node);
    let play = r.transport == Some((request_id, false));
    let pause = r.transport == Some((request_id, true));
    let seek = r.seek == Some(request_id);
    let setting = r.settings_requests.iter().any(|(id, _)| *id == request_id);
    if !play && !pause && !seek && !setting {
        return Ok(None);
    }
    r.settings_requests.retain(|(id, _)| *id != request_id);
    if play || pause {
        r.transport = None;
        r.data.pending_paused = None;
    }
    if play {
        r.data.paused = true;
    }
    if seek {
        r.seek = None;
        r.data.seeking = false;
        r.data.pending_seek_time = None;
        r.restart_after_seek = false;
    }
    r.data.error = Some(MediaError {
        code: 4,
        message: message.clone(),
    });
    effects.events.push("error");
    effects.settlement = Some((
        Some(request_id),
        Some(("NotSupportedError".into(), message)),
    ));
    Ok(Some(effects))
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
    let command = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let record = state.media.records.get_mut(&node).expect("record");
        if key == "muted" {
            record.muted_override = true;
        }
        let settings = &mut record.data.settings;
        match key {
            "muted" => {
                settings.muted = value.to_boolean();
                MediaCommandKind::SetMuted {
                    muted: settings.muted,
                }
            }
            "playbackRate" => {
                settings.playback_rate = number;
                MediaCommandKind::SetPlaybackRate { rate: number }
            }
            _ => {
                settings.volume = number;
                MediaCommandKind::SetVolume { volume: number }
            }
        }
    };
    queue_setting(context, node, command);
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

//! `MediaSource`、`SourceBuffer`、`SourceBufferList` 的原生 WebIDL 绑定，
//! 以及 `URL.createObjectURL(MediaSource)` / `URL.revokeObjectURL` 与 `HTMLMediaElement.srcObject` 接入。

use std::sync::Arc;

use boa_engine::property::PropertyDescriptor;
use boa_engine::{Context, JsObject, JsResult, JsSymbol, JsValue, js_string};
use boa_heap::Trace;
use verve::native::{
    self, arg, arg_text, closure, function, get, illegal_constructor, js_text, type_error,
};

use super::{Accessor, Method, WebIdlClass, dom_error, node_of, prototype_of_target, webidl_class};
use crate::media_protocol::{
    AppendMode, EndOfStreamError, MediaCommandKind, MediaSourceReadyState,
};
use crate::mse::{
    self, MS_TAG, MediaSourceRecord, SB_TAG, SBL_ACTIVE_BIT, SBL_TAG, SourceBufferRecord,
};
use crate::state::shared;

const MS_EVENTS: &[&str] = &["sourceopen", "sourceended", "sourceclose"];
const SB_EVENTS: &[&str] = &["updatestart", "update", "updateend", "error", "abort"];
const SBL_EVENTS: &[&str] = &["addsourcebuffer", "removesourcebuffer"];

/// 安装 `MediaSource`、`SourceBuffer`、`SourceBufferList` 并包装 `URL.createObjectURL`。
pub fn install(context: &mut Context) -> JsResult<()> {
    let (ms_ctor, ms_proto) = webidl_class(
        context,
        WebIdlClass {
            name: "MediaSource",
            length: 0,
            construct: construct_media_source,
            parent: Some("EventTarget"),
            methods: MS_METHODS,
            accessors: MS_ACCESSORS,
            statics: MS_STATICS,
            global: true,
        },
    )?;
    verve::dom_events::handler_accessors(context, &ms_proto, MS_EVENTS)?;
    ms_ctor.define_property_or_throw(
        js_string!("canConstructInDedicatedWorker"),
        PropertyDescriptor::builder()
            .value(false)
            .writable(false)
            .enumerable(true)
            .configurable(true),
        context,
    )?;

    let (_, sb_proto) = webidl_class(
        context,
        WebIdlClass {
            name: "SourceBuffer",
            length: 0,
            construct: illegal_constructor,
            parent: Some("EventTarget"),
            methods: SB_METHODS,
            accessors: SB_ACCESSORS,
            statics: &[],
            global: true,
        },
    )?;
    verve::dom_events::handler_accessors(context, &sb_proto, SB_EVENTS)?;

    let (_, sbl_proto) = webidl_class(
        context,
        WebIdlClass {
            name: "SourceBufferList",
            length: 0,
            construct: illegal_constructor,
            parent: Some("EventTarget"),
            methods: &[],
            accessors: SBL_ACCESSORS,
            statics: &[],
            global: true,
        },
    )?;
    verve::dom_events::handler_accessors(context, &sbl_proto, SBL_EVENTS)?;
    sbl_proto.define_property_or_throw(
        JsSymbol::iterator(),
        PropertyDescriptor::builder()
            .value(function(context, "[Symbol.iterator]", 0, sbl_iterator))
            .writable(true)
            .enumerable(false)
            .configurable(true),
        context,
    )?;

    install_url_wrapper(context)
}

pub(crate) fn media_source_id(value: &JsValue) -> Option<u32> {
    let object = value.as_object()?;
    let host = verve::dom_events::host_id(&object)?;
    (host & MS_TAG != 0).then_some((host & !MS_TAG) as u32)
}

fn require_ms(this: &JsValue) -> JsResult<u32> {
    media_source_id(this).ok_or_else(|| type_error("Illegal invocation: not a MediaSource"))
}

fn source_buffer_id(value: &JsValue) -> Option<u32> {
    let object = value.as_object()?;
    let host = verve::dom_events::host_id(&object)?;
    (host & SB_TAG != 0).then_some((host & !SB_TAG) as u32)
}

fn require_sb(this: &JsValue) -> JsResult<u32> {
    source_buffer_id(this).ok_or_else(|| type_error("Illegal invocation: not a SourceBuffer"))
}

fn require_sbl(this: &JsValue) -> JsResult<(u32, bool)> {
    let host = this
        .as_object()
        .and_then(|object| verve::dom_events::host_id(&object))
        .filter(|host| host & SBL_TAG != 0)
        .ok_or_else(|| type_error("Illegal invocation: not a SourceBufferList"))?;
    let active = host & SBL_ACTIVE_BIT != 0;
    let ms_id = (host & !(SBL_TAG | SBL_ACTIVE_BIT)) as u32;
    Ok((ms_id, active))
}

fn make_sbl(context: &mut Context, source_id: u32, active: bool) -> JsResult<JsObject> {
    let prototype = crate::state::class_prototype(context, "SourceBufferList");
    let flag = if active { SBL_ACTIVE_BIT } else { 0 };
    let id = SBL_TAG | flag | u64::from(source_id);
    let object = verve::dom_events::host_target_in(prototype, id, context.heap_mut());
    native::hidden(&object, js_string!("__sbl_len"), 0, context)?;
    Ok(object)
}

/// 同步更新 `SourceBufferList` 对象自身的可枚举数字索引属性 `0..items.len()`。
pub(crate) fn sync_buffer_list(
    context: &mut Context,
    list: &JsObject,
    items: &[JsObject],
) -> JsResult<()> {
    let prev = list
        .get(js_string!("__sbl_len"), context)?
        .to_number(context)
        .unwrap_or(0.) as usize;
    for (idx, item) in items.iter().enumerate() {
        list.define_property_or_throw(
            idx as u32,
            PropertyDescriptor::builder()
                .value(item.clone())
                .writable(false)
                .enumerable(true)
                .configurable(true),
            context,
        )?;
    }
    for idx in items.len()..prev {
        let _ = list.delete_property_or_throw(idx as u32, context);
    }
    native::hidden(list, js_string!("__sbl_len"), items.len() as u32, context)?;
    Ok(())
}

fn construct_media_source(
    new_target: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let prototype = prototype_of_target(new_target, context)?;
    let id = shared(context).borrow_mut().mse.alloc_id();
    let object =
        verve::dom_events::host_target_in(prototype, MS_TAG | u64::from(id), context.heap_mut());
    let sbl = make_sbl(context, id, false)?;
    let active_sbl = make_sbl(context, id, true)?;
    // Anchor both lists directly on the MediaSource JS object so their lifetime matches the
    // MediaSource without creating permanent host-side strong roots.
    native::hidden(
        &object,
        js_string!("__ms_source_buffers"),
        sbl.clone(),
        context,
    )?;
    native::hidden(
        &object,
        js_string!("__ms_active_source_buffers"),
        active_sbl.clone(),
        context,
    )?;
    shared(context).borrow_mut().mse.sources.insert(
        id,
        MediaSourceRecord {
            object: object.downgrade(),
            held_attached: None,
            ready_state: MediaSourceReadyState::Closed,
            duration: f64::NAN,
            live_seekable_range: None,
            source_buffers_obj: Some(sbl.downgrade()),
            active_source_buffers_obj: Some(active_sbl.downgrade()),
            source_buffers: Vec::new(),
            active_source_buffers: Vec::new(),
            attached: None,
        },
    );
    Ok(object.into())
}

// ─── MediaSource 静态方法 / 访问器 / 方法 ────────────────────────────────────────────────────

const MS_STATICS: &[Method] = &[("isTypeSupported", 1, |_, args, cx| {
    let mime = arg_text(args, 0, cx)?;
    let supported = mse::is_type_supported(&shared(cx).borrow(), &mime);
    Ok(supported.into())
})];

const MS_ACCESSORS: &[Accessor] = &[
    ("readyState", Some(ms_ready_state), None),
    ("duration", Some(ms_duration_get), Some(ms_duration_set)),
    ("sourceBuffers", Some(ms_source_buffers), None),
    ("activeSourceBuffers", Some(ms_active_source_buffers), None),
];

const MS_METHODS: &[Method] = &[
    ("addSourceBuffer", 1, ms_add_source_buffer),
    ("removeSourceBuffer", 1, ms_remove_source_buffer),
    ("endOfStream", 0, ms_end_of_stream),
    ("setLiveSeekableRange", 2, ms_set_live_seekable_range),
    ("clearLiveSeekableRange", 0, ms_clear_live_seekable_range),
];

fn ms_ready_state(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let id = require_ms(this)?;
    let state = shared(cx)
        .borrow()
        .mse
        .sources
        .get(&id)
        .map_or(MediaSourceReadyState::Closed, |ms| ms.ready_state);
    Ok(js_text(state.as_str()))
}

fn ms_duration_get(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let id = require_ms(this)?;
    let dur = shared(cx)
        .borrow()
        .mse
        .sources
        .get(&id)
        .map_or(f64::NAN, |ms| ms.duration);
    Ok(dur.into())
}

fn ms_duration_set(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let id = require_ms(this)?;
    let value = arg(args, 0).to_number(cx)?;
    if value.is_nan() || value < 0. {
        return Err(type_error("MediaSource.duration 必须是非负数或正无穷"));
    }
    let changed_node = {
        let state = shared(cx);
        let mut state = state.borrow_mut();
        let attached = {
            let Some(ms) = state.mse.sources.get(&id) else {
                return Err(dom_error(cx, "无效的 MediaSource", "InvalidStateError"));
            };
            if ms.ready_state != MediaSourceReadyState::Open {
                return Err(dom_error(
                    cx,
                    "仅在 MediaSource.readyState 为 open 时允许修改 duration",
                    "InvalidStateError",
                ));
            }
            if state.mse.any_updating(id) {
                return Err(dom_error(
                    cx,
                    "存在正在 updating 的 SourceBuffer 时不能修改 duration",
                    "InvalidStateError",
                ));
            }
            ms.attached
        };
        if let Some(ms) = state.mse.sources.get_mut(&id) {
            ms.duration = value;
        }
        let _ = mse::send_mse_command(
            &mut state,
            id,
            MediaCommandKind::MseSetDuration {
                source_id: id,
                duration: value,
            },
        );
        attached.and_then(|(node, generation)| {
            let rec = state.media.records.get_mut(&node)?;
            if rec.data.generation == generation {
                rec.data.duration = Some(value);
                state.dom.mark(node);
                Some(node)
            } else {
                None
            }
        })
    };
    if let Some(node) = changed_node {
        crate::media::fire(cx, node, "durationchange")?;
    }
    Ok(JsValue::undefined())
}

fn ms_source_buffers(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let id = require_ms(this)?;
    let list = shared(cx)
        .borrow()
        .mse
        .sources
        .get(&id)
        .and_then(|ms| ms.source_buffers_obj.as_ref().and_then(|w| w.upgrade()))
        .ok_or_else(|| dom_error(cx, "无效的 MediaSource", "InvalidStateError"))?;
    Ok(list.into())
}

fn ms_active_source_buffers(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let id = require_ms(this)?;
    let list = shared(cx)
        .borrow()
        .mse
        .sources
        .get(&id)
        .and_then(|ms| {
            ms.active_source_buffers_obj
                .as_ref()
                .and_then(|w| w.upgrade())
        })
        .ok_or_else(|| dom_error(cx, "无效的 MediaSource", "InvalidStateError"))?;
    Ok(list.into())
}

#[allow(clippy::too_many_lines)]
fn ms_add_source_buffer(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let source_id = require_ms(this)?;
    let mime = arg_text(args, 0, cx)?;
    if mime.trim().is_empty() {
        return Err(type_error("addSourceBuffer 的 type 参数不能为空"));
    }
    {
        let state = shared(cx);
        let state = state.borrow();
        let Some(ms) = state.mse.sources.get(&source_id) else {
            return Err(dom_error(cx, "无效的 MediaSource", "InvalidStateError"));
        };
        if ms.ready_state != MediaSourceReadyState::Open {
            return Err(dom_error(
                cx,
                "addSourceBuffer 仅在 readyState 为 open 时可用",
                "InvalidStateError",
            ));
        }
        if !mse::is_type_supported(&state, &mime) {
            return Err(dom_error(
                cx,
                &format!("不支持的 MSE 媒体类型: {mime}"),
                "NotSupportedError",
            ));
        }
    }
    let prototype = crate::state::class_prototype(cx, "SourceBuffer");
    let (sb_obj, list_obj, items) = {
        let state = shared(cx);
        let mut state = state.borrow_mut();
        let buffer_id = state.mse.alloc_id();
        let host = SB_TAG | u64::from(buffer_id);
        let sb_obj = verve::dom_events::host_target_in(prototype, host, cx.heap_mut());
        state.mse.buffers.insert(
            buffer_id,
            SourceBufferRecord {
                source_id,
                object: sb_obj.downgrade(),
                mime: mime.clone(),
                mode: AppendMode::Segments,
                updating: false,
                pending_request_id: None,
                updatestart_dispatched: false,
                buffered: Vec::new(),
                timestamp_offset: 0.,
                append_window_start: 0.,
                append_window_end: f64::INFINITY,
                removed: false,
            },
        );
        let (list_obj, ids) = {
            let ms = state
                .mse
                .sources
                .get_mut(&source_id)
                .expect("checked media source");
            ms.source_buffers.push(buffer_id);
            (
                ms.source_buffers_obj.as_ref().and_then(|w| w.upgrade()),
                ms.source_buffers.clone(),
            )
        };
        let items: Vec<JsObject> = ids
            .iter()
            .filter_map(|id| state.mse.buffers.get(id).and_then(|sb| sb.object.upgrade()))
            .collect();
        let _ = mse::send_mse_command(
            &mut state,
            source_id,
            MediaCommandKind::MseAddSourceBuffer {
                source_id,
                buffer_id,
                mime,
            },
        );
        (sb_obj, list_obj, items)
    };
    if let Some(list) = &list_obj {
        sync_buffer_list(cx, list, &items)?;
    }
    mse::queue_list_changed(cx, source_id, false, true);
    Ok(sb_obj.into())
}

fn collect_buffer_objs(state: &crate::state::State, ids: &[u32]) -> Vec<JsObject> {
    ids.iter()
        .filter_map(|id| state.mse.buffers.get(id).and_then(|sb| sb.object.upgrade()))
        .collect()
}

struct RemovedBufferSync {
    list_obj: Option<JsObject>,
    items: Vec<JsObject>,
    active_obj: Option<JsObject>,
    active_items: Vec<JsObject>,
    was_active: bool,
    was_updating: bool,
    need_start: bool,
}

fn detach_buffer_from_source(
    state: &mut crate::state::State,
    source_id: u32,
    buffer_id: u32,
) -> Result<RemovedBufferSync, &'static str> {
    let (in_list, was_active) = match state.mse.sources.get(&source_id) {
        Some(ms) => (
            ms.source_buffers.contains(&buffer_id),
            ms.active_source_buffers.contains(&buffer_id),
        ),
        None => return Err("InvalidStateError"),
    };
    if !in_list {
        return Err("NotFoundError");
    }
    let (was_updating, need_start) = state
        .mse
        .buffers
        .get_mut(&buffer_id)
        .map(|sb| {
            let was_updating = sb.updating;
            let need_start = was_updating && !sb.updatestart_dispatched;
            sb.updating = false;
            sb.pending_request_id = None;
            sb.removed = true;
            (was_updating, need_start)
        })
        .unwrap_or((false, false));
    let (list_obj, active_obj, ids, active_ids) = {
        let ms = state
            .mse
            .sources
            .get_mut(&source_id)
            .expect("checked media source");
        ms.source_buffers.retain(|id| *id != buffer_id);
        ms.active_source_buffers.retain(|id| *id != buffer_id);
        (
            ms.source_buffers_obj.as_ref().and_then(|w| w.upgrade()),
            ms.active_source_buffers_obj
                .as_ref()
                .and_then(|w| w.upgrade()),
            ms.source_buffers.clone(),
            ms.active_source_buffers.clone(),
        )
    };
    let items = collect_buffer_objs(state, &ids);
    let active_items = collect_buffer_objs(state, &active_ids);
    let _ = mse::send_mse_command(
        state,
        source_id,
        MediaCommandKind::MseRemoveSourceBuffer {
            source_id,
            buffer_id,
        },
    );
    Ok(RemovedBufferSync {
        list_obj,
        items,
        active_obj,
        active_items,
        was_active,
        was_updating,
        need_start,
    })
}

fn ms_remove_source_buffer(
    this: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let source_id = require_ms(this)?;
    let buffer_id = source_buffer_id(&arg(args, 0))
        .ok_or_else(|| type_error("removeSourceBuffer 参数必须是 SourceBuffer"))?;
    let sync = match detach_buffer_from_source(&mut shared(cx).borrow_mut(), source_id, buffer_id) {
        Ok(sync) => sync,
        Err("NotFoundError") => {
            return Err(dom_error(
                cx,
                "该 SourceBuffer 不属于当前 MediaSource",
                "NotFoundError",
            ));
        }
        Err(_) => return Err(dom_error(cx, "无效的 MediaSource", "InvalidStateError")),
    };
    if let Some(list) = &sync.list_obj {
        sync_buffer_list(cx, list, &sync.items)?;
    }
    if sync.was_active {
        if let Some(list) = &sync.active_obj {
            sync_buffer_list(cx, list, &sync.active_items)?;
        }
        mse::queue_list_changed(cx, source_id, true, false);
    }
    if sync.was_updating {
        mse::queue_aborted(cx, buffer_id, sync.need_start);
    }
    mse::queue_list_changed(cx, source_id, false, false);
    Ok(JsValue::undefined())
}

fn ms_end_of_stream(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let source_id = require_ms(this)?;
    let arg0 = arg(args, 0);
    let error = if arg0.is_undefined() {
        None
    } else {
        let text = verve::native::text_of(&arg0, cx)?;
        Some(
            EndOfStreamError::parse(&text)
                .ok_or_else(|| type_error(format!("无效的 EndOfStreamError: {text}")))?,
        )
    };
    mse::end_of_stream(cx, source_id, error)?;
    Ok(JsValue::undefined())
}

fn ms_set_live_seekable_range(
    this: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let source_id = require_ms(this)?;
    let start = arg(args, 0).to_number(cx)?;
    let end = arg(args, 1).to_number(cx)?;
    if !start.is_finite() || !end.is_finite() || start < 0. || start > end {
        return Err(type_error("liveSeekableRange 必须满足 0 <= start <= end"));
    }
    let state = shared(cx);
    let mut state = state.borrow_mut();
    let Some(ms) = state.mse.sources.get_mut(&source_id) else {
        return Err(dom_error(cx, "无效的 MediaSource", "InvalidStateError"));
    };
    if ms.ready_state != MediaSourceReadyState::Open {
        return Err(dom_error(
            cx,
            "setLiveSeekableRange 仅在 readyState 为 open 时可用",
            "InvalidStateError",
        ));
    }
    ms.live_seekable_range = Some((start, end));
    Ok(JsValue::undefined())
}

fn ms_clear_live_seekable_range(
    this: &JsValue,
    _: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let source_id = require_ms(this)?;
    let state = shared(cx);
    let mut state = state.borrow_mut();
    let Some(ms) = state.mse.sources.get_mut(&source_id) else {
        return Err(dom_error(cx, "无效的 MediaSource", "InvalidStateError"));
    };
    if ms.ready_state != MediaSourceReadyState::Open {
        return Err(dom_error(
            cx,
            "clearLiveSeekableRange 仅在 readyState 为 open 时可用",
            "InvalidStateError",
        ));
    }
    ms.live_seekable_range = None;
    Ok(JsValue::undefined())
}

// ─── SourceBuffer 访问器与方法 ───────────────────────────────────────────────────────────────

const SB_ACCESSORS: &[Accessor] = &[
    ("mode", Some(sb_mode_get), Some(sb_mode_set)),
    ("updating", Some(sb_updating_get), None),
    ("buffered", Some(sb_buffered_get), None),
    (
        "timestampOffset",
        Some(sb_timestamp_offset_get),
        Some(sb_timestamp_offset_set),
    ),
    (
        "appendWindowStart",
        Some(sb_window_start_get),
        Some(sb_window_start_set),
    ),
    (
        "appendWindowEnd",
        Some(sb_window_end_get),
        Some(sb_window_end_set),
    ),
];

const SB_METHODS: &[Method] = &[
    ("appendBuffer", 1, sb_append_buffer),
    ("abort", 0, sb_abort),
    ("remove", 2, sb_remove),
    ("changeType", 1, sb_change_type),
];

fn ensure_sb_mutable(cx: &mut Context, buffer_id: u32) -> JsResult<u32> {
    let state = shared(cx);
    let state = state.borrow();
    let Some(sb) = state.mse.buffers.get(&buffer_id) else {
        return Err(dom_error(cx, "无效的 SourceBuffer", "InvalidStateError"));
    };
    if sb.removed {
        return Err(dom_error(cx, "SourceBuffer 已被移除", "InvalidStateError"));
    }
    if sb.updating {
        return Err(dom_error(
            cx,
            "SourceBuffer 正在 updating，无法执行此操作",
            "InvalidStateError",
        ));
    }
    let Some(ms) = state.mse.sources.get(&sb.source_id) else {
        return Err(dom_error(
            cx,
            "所属 MediaSource 已失效",
            "InvalidStateError",
        ));
    };
    if ms.ready_state == MediaSourceReadyState::Closed {
        return Err(dom_error(
            cx,
            "MediaSource 已处于 closed 状态",
            "InvalidStateError",
        ));
    }
    Ok(sb.source_id)
}

fn sb_mode_get(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let id = require_sb(this)?;
    let mode = shared(cx)
        .borrow()
        .mse
        .buffers
        .get(&id)
        .map_or(AppendMode::Segments, |sb| sb.mode);
    Ok(js_text(mode.as_str()))
}

fn sb_mode_set(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let id = require_sb(this)?;
    let text = arg_text(args, 0, cx)?;
    let Some(mode) = AppendMode::parse(&text) else {
        return Err(type_error(format!("无效的 AppendMode: {text}")));
    };
    let source_id = ensure_sb_mutable(cx, id)?;
    mse::reopen_if_ended(cx, source_id);
    if let Some(sb) = shared(cx).borrow_mut().mse.buffers.get_mut(&id) {
        sb.mode = mode;
    }
    Ok(JsValue::undefined())
}

fn sb_updating_get(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let id = require_sb(this)?;
    let updating = shared(cx)
        .borrow()
        .mse
        .buffers
        .get(&id)
        .is_some_and(|sb| sb.updating);
    Ok(updating.into())
}

fn sb_buffered_get(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let id = require_sb(this)?;
    let ranges = {
        let state = shared(cx);
        let state = state.borrow();
        let Some(sb) = state.mse.buffers.get(&id) else {
            return Err(dom_error(cx, "无效的 SourceBuffer", "InvalidStateError"));
        };
        if sb.removed {
            return Err(dom_error(cx, "SourceBuffer 已被移除", "InvalidStateError"));
        }
        sb.buffered.clone()
    };
    super::platform::time_ranges(cx, &ranges)
}

fn sb_timestamp_offset_get(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let id = require_sb(this)?;
    let val = shared(cx)
        .borrow()
        .mse
        .buffers
        .get(&id)
        .map_or(0., |sb| sb.timestamp_offset);
    Ok(val.into())
}

fn sb_timestamp_offset_set(
    this: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let id = require_sb(this)?;
    let value = arg(args, 0).to_number(cx)?;
    if !value.is_finite() {
        return Err(type_error("timestampOffset 必须是有限数字"));
    }
    let source_id = ensure_sb_mutable(cx, id)?;
    mse::reopen_if_ended(cx, source_id);
    if let Some(sb) = shared(cx).borrow_mut().mse.buffers.get_mut(&id) {
        sb.timestamp_offset = value;
    }
    Ok(JsValue::undefined())
}

fn sb_window_start_get(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let id = require_sb(this)?;
    let val = shared(cx)
        .borrow()
        .mse
        .buffers
        .get(&id)
        .map_or(0., |sb| sb.append_window_start);
    Ok(val.into())
}

fn sb_window_start_set(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let id = require_sb(this)?;
    let value = arg(args, 0).to_number(cx)?;
    let _ = ensure_sb_mutable(cx, id)?;
    let state = shared(cx);
    let mut state = state.borrow_mut();
    let sb = state.mse.buffers.get_mut(&id).expect("checked buffer");
    if !value.is_finite() || value < 0. || value >= sb.append_window_end {
        return Err(type_error(
            "appendWindowStart 必须非负且小于 appendWindowEnd",
        ));
    }
    sb.append_window_start = value;
    Ok(JsValue::undefined())
}

fn sb_window_end_get(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let id = require_sb(this)?;
    let val = shared(cx)
        .borrow()
        .mse
        .buffers
        .get(&id)
        .map_or(f64::INFINITY, |sb| sb.append_window_end);
    Ok(val.into())
}

fn sb_window_end_set(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let id = require_sb(this)?;
    let value = arg(args, 0).to_number(cx)?;
    let _ = ensure_sb_mutable(cx, id)?;
    let state = shared(cx);
    let mut state = state.borrow_mut();
    let sb = state.mse.buffers.get_mut(&id).expect("checked buffer");
    if value.is_nan() || value <= sb.append_window_start {
        return Err(type_error("appendWindowEnd 必须大于 appendWindowStart"));
    }
    sb.append_window_end = value;
    Ok(JsValue::undefined())
}

fn sb_append_buffer(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let buffer_id = require_sb(this)?;
    let source_id = ensure_sb_mutable(cx, buffer_id)?;
    let Some(bytes) = verve::encoding::bytes_of(&arg(args, 0), cx)? else {
        return Err(type_error(
            "appendBuffer 参数必须是 ArrayBuffer 或 ArrayBufferView",
        ));
    };
    mse::reopen_if_ended(cx, source_id);
    let request_id = {
        let state = shared(cx);
        let mut state = state.borrow_mut();
        let (mode, timestamp_offset, append_window_start, append_window_end) = {
            let sb = state.mse.buffers.get(&buffer_id).expect("checked buffer");
            (
                sb.mode,
                sb.timestamp_offset,
                sb.append_window_start,
                sb.append_window_end,
            )
        };
        let Some(req) = mse::send_mse_command(
            &mut state,
            source_id,
            MediaCommandKind::MseAppendBuffer {
                source_id,
                buffer_id,
                mode,
                timestamp_offset,
                append_window_start,
                append_window_end,
                data: Arc::from(bytes),
            },
        ) else {
            return Err(dom_error(
                cx,
                "媒体元素未处于可写入状态",
                "InvalidStateError",
            ));
        };
        let sb = state
            .mse
            .buffers
            .get_mut(&buffer_id)
            .expect("checked buffer");
        sb.updating = true;
        sb.pending_request_id = Some(req);
        sb.updatestart_dispatched = false;
        req
    };
    mse::queue_update_start(cx, buffer_id, request_id);
    Ok(JsValue::undefined())
}

fn sb_abort(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let buffer_id = require_sb(this)?;
    let aborted = {
        let state = shared(cx);
        let mut state = state.borrow_mut();
        let source_id = {
            let Some(sb) = state.mse.buffers.get(&buffer_id) else {
                return Err(dom_error(cx, "无效的 SourceBuffer", "InvalidStateError"));
            };
            if sb.removed {
                return Err(dom_error(cx, "SourceBuffer 已被移除", "InvalidStateError"));
            }
            sb.source_id
        };
        let open = state
            .mse
            .sources
            .get(&source_id)
            .is_some_and(|ms| ms.ready_state == MediaSourceReadyState::Open);
        if !open {
            return Err(dom_error(
                cx,
                "abort 仅在 MediaSource.readyState 为 open 时可用",
                "InvalidStateError",
            ));
        }
        let sb = state
            .mse
            .buffers
            .get_mut(&buffer_id)
            .expect("checked buffer");
        let was_updating = sb.updating;
        let need_start = was_updating && !sb.updatestart_dispatched;
        sb.updating = false;
        sb.pending_request_id = None;
        sb.append_window_start = 0.;
        sb.append_window_end = f64::INFINITY;
        let _ = mse::send_mse_command(
            &mut state,
            source_id,
            MediaCommandKind::MseAbort {
                source_id,
                buffer_id,
            },
        );
        (was_updating, need_start)
    };
    if aborted.0 {
        mse::queue_aborted(cx, buffer_id, aborted.1);
    }
    Ok(JsValue::undefined())
}

fn sb_remove(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let buffer_id = require_sb(this)?;
    let start = arg(args, 0).to_number(cx)?;
    let end = arg(args, 1).to_number(cx)?;
    let source_id = ensure_sb_mutable(cx, buffer_id)?;
    let duration = shared(cx)
        .borrow()
        .mse
        .sources
        .get(&source_id)
        .map_or(f64::NAN, |ms| ms.duration);
    if start.is_nan()
        || end.is_nan()
        || start < 0.
        || end <= start
        || (duration.is_finite() && start > duration)
    {
        return Err(type_error("SourceBuffer.remove 区间非法"));
    }
    mse::reopen_if_ended(cx, source_id);
    let request_id = {
        let state = shared(cx);
        let mut state = state.borrow_mut();
        let Some(req) = mse::send_mse_command(
            &mut state,
            source_id,
            MediaCommandKind::MseRemoveRange {
                source_id,
                buffer_id,
                start,
                end,
            },
        ) else {
            return Err(dom_error(
                cx,
                "媒体元素未处于可移除状态",
                "InvalidStateError",
            ));
        };
        let sb = state
            .mse
            .buffers
            .get_mut(&buffer_id)
            .expect("checked buffer");
        sb.updating = true;
        sb.pending_request_id = Some(req);
        sb.updatestart_dispatched = false;
        req
    };
    mse::queue_update_start(cx, buffer_id, request_id);
    Ok(JsValue::undefined())
}

fn sb_change_type(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let buffer_id = require_sb(this)?;
    let mime = arg_text(args, 0, cx)?;
    if mime.trim().is_empty() {
        return Err(type_error("changeType 参数不能为空"));
    }
    let source_id = ensure_sb_mutable(cx, buffer_id)?;
    if !mse::is_type_supported(&shared(cx).borrow(), &mime) {
        return Err(dom_error(
            cx,
            &format!("changeType 不支持的类型: {mime}"),
            "NotSupportedError",
        ));
    }
    mse::reopen_if_ended(cx, source_id);
    let state = shared(cx);
    let mut state = state.borrow_mut();
    if let Some(sb) = state.mse.buffers.get_mut(&buffer_id) {
        sb.mime = mime.clone();
    }
    let _ = mse::send_mse_command(
        &mut state,
        source_id,
        MediaCommandKind::MseChangeType {
            source_id,
            buffer_id,
            mime,
        },
    );
    Ok(JsValue::undefined())
}

// ─── SourceBufferList 访问器与迭代器 ────────────────────────────────────────────────────────

const SBL_ACCESSORS: &[Accessor] = &[("length", Some(sbl_length), None)];

fn sbl_length(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let (source_id, active) = require_sbl(this)?;
    let len = shared(cx)
        .borrow()
        .mse
        .sources
        .get(&source_id)
        .map_or(0, |ms| {
            if active {
                ms.active_source_buffers.len()
            } else {
                ms.source_buffers.len()
            }
        });
    Ok((len as u32).into())
}

fn sbl_iterator(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let (source_id, active) = require_sbl(this)?;
    let items: Vec<JsValue> = {
        let state = shared(cx);
        let state = state.borrow();
        let Some(ms) = state.mse.sources.get(&source_id) else {
            return Ok(native::array(cx, Vec::new()));
        };
        let ids = if active {
            &ms.active_source_buffers
        } else {
            &ms.source_buffers
        };
        ids.iter()
            .filter_map(|id| {
                state
                    .mse
                    .buffers
                    .get(id)
                    .and_then(|sb| sb.object.upgrade().map(Into::into))
            })
            .collect()
    };
    let arr = native::array(cx, items);
    let iter_fn = arr
        .as_object()
        .expect("array")
        .get(JsSymbol::iterator(), cx)?;
    match iter_fn.as_callable() {
        Some(callable) => callable.call(&arr, &[], cx),
        None => Ok(JsValue::undefined()),
    }
}

// ─── URL.createObjectURL / revokeObjectURL 包装 ──────────────────────────────────────────────

#[derive(Clone, Trace)]
struct UrlCaptures {
    original: boa_engine::heap::HeapObj,
}

fn install_url_wrapper(context: &mut Context) -> JsResult<()> {
    let url_ctor = context.global_object().get(js_string!("URL"), context)?;
    let Some(url_obj) = url_ctor.as_object() else {
        return Ok(());
    };
    if let Some(orig_create) = url_obj
        .get(js_string!("createObjectURL"), context)?
        .as_callable()
    {
        let wrapped = closure(
            context,
            "createObjectURL",
            1,
            wrapped_create_object_url,
            UrlCaptures {
                original: orig_create.into(),
            },
        );
        url_obj.define_property_or_throw(
            js_string!("createObjectURL"),
            PropertyDescriptor::builder()
                .value(wrapped)
                .writable(true)
                .enumerable(true)
                .configurable(true),
            context,
        )?;
    }
    if let Some(orig_revoke) = url_obj
        .get(js_string!("revokeObjectURL"), context)?
        .as_callable()
    {
        let wrapped = closure(
            context,
            "revokeObjectURL",
            1,
            wrapped_revoke_object_url,
            UrlCaptures {
                original: orig_revoke.into(),
            },
        );
        url_obj.define_property_or_throw(
            js_string!("revokeObjectURL"),
            PropertyDescriptor::builder()
                .value(wrapped)
                .writable(true)
                .enumerable(true)
                .configurable(true),
            context,
        )?;
    }
    Ok(())
}

fn wrapped_create_object_url(
    this: &JsValue,
    args: &[JsValue],
    captures: &UrlCaptures,
    context: &mut Context,
) -> JsResult<JsValue> {
    let input = arg(args, 0);
    if let Some(source_id) = media_source_id(&input) {
        let obj = input.as_object().expect("checked MediaSource");
        let origin = current_origin(context);
        let url = shared(context)
            .borrow_mut()
            .mse
            .create_object_url(&origin, source_id, obj);
        return Ok(js_text(&url));
    }
    captures.original.to_js_object().call(this, args, context)
}

fn wrapped_revoke_object_url(
    this: &JsValue,
    args: &[JsValue],
    captures: &UrlCaptures,
    context: &mut Context,
) -> JsResult<JsValue> {
    let url = arg_text(args, 0, context)?;
    shared(context).borrow_mut().mse.revoke_object_url(&url);
    captures.original.to_js_object().call(this, args, context)
}

fn current_origin(context: &mut Context) -> String {
    let Ok(location) = context.global_object().get(js_string!("location"), context) else {
        return "null".to_owned();
    };
    let Ok(origin) = get(&location, "origin", context) else {
        return "null".to_owned();
    };
    let Some(text) = origin.as_string() else {
        return "null".to_owned();
    };
    let value = text.to_std_string_escaped();
    if value.is_empty() || value == "null" {
        "null".to_owned()
    } else {
        value
    }
}

// ─── HTMLMediaElement.prototype.srcObject ────────────────────────────────────────────────────

pub(crate) fn src_object_get(this: &JsValue, _: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let node = node_of(this)?;
    crate::media::ensure(cx, node)?;
    let held = shared(cx)
        .borrow()
        .media
        .records
        .get(&node)
        .and_then(|r| r.src_object_ref.clone());
    Ok(held.map_or(JsValue::null(), JsValue::from))
}

pub(crate) fn src_object_set(
    this: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let node = node_of(this)?;
    crate::media::ensure(cx, node)?;
    let value = arg(args, 0);
    if value.is_null_or_undefined() {
        {
            let state = shared(cx);
            let mut state = state.borrow_mut();
            if let Some(rec) = state.media.records.get_mut(&node) {
                rec.src_object = None;
                rec.src_object_ref = None;
            }
        }
        crate::media::reload_for_src_object(cx, node)?;
        return Ok(JsValue::undefined());
    }
    let Some(source_id) = media_source_id(&value) else {
        return Err(type_error(
            "HTMLMediaElement.srcObject 目前仅支持 MediaSource 或 null",
        ));
    };
    let obj = value.as_object().expect("checked MediaSource");
    {
        let state = shared(cx);
        let mut state = state.borrow_mut();
        if let Some(rec) = state.media.records.get_mut(&node) {
            rec.src_object = Some(source_id);
            rec.src_object_ref = Some(obj);
        }
    }
    crate::media::reload_for_src_object(cx, node)?;
    Ok(JsValue::undefined())
}

//! W3C MSE（Media Source Extensions）DOM 状态机、MIME 校验、交集计算与协议联动。
//!
//! 这里维护 `MediaSource` / `SourceBuffer` / `SourceBufferList` 的纯 DOM 状态、
//! `URL.createObjectURL(MediaSource)` 映射表以及严格的异步事件派发顺序，不涉及解码器。

use std::collections::hash_map::RandomState;
use std::collections::{HashMap, VecDeque};
use std::hash::BuildHasher;
use std::sync::atomic::{AtomicU64, Ordering};

use boa_engine::object::WeakJsObject;
use boa_engine::{Context, JsObject, JsResult, JsValue};

use crate::NodeId;
use crate::bind::{self, dom_error};
use crate::media_protocol::{
    AppendMode, EndOfStreamError, MediaCommandKind, MediaError, MediaSourceReadyState, MediaUpdate,
    MseErrorKind,
};
use crate::media_select::{CanPlay, normalize_ranges};
use crate::state::{State, shared};

/// `MediaSource` / `SourceBuffer` / `SourceBufferList` 在 `verve::dom_events` 中的宿主标识高位，
/// 避开 `NODE_TAG`(40)、`animation::TAG`(41)、`NAV_TAG`(42)、`ENTRY_TAG`(43)。
pub(crate) const MS_TAG: u64 = 1 << 44;
pub(crate) const SB_TAG: u64 = 1 << 45;
pub(crate) const SBL_TAG: u64 = 1 << 46;
pub(crate) const SBL_ACTIVE_BIT: u64 = 1 << 32;

/// 文档级 MSE 状态仓库（存放在 `State.mse`）。
#[derive(Default)]
pub(crate) struct MseStore {
    next_id: u32,
    pub sources: HashMap<u32, MediaSourceRecord>,
    pub buffers: HashMap<u32, SourceBufferRecord>,
    /// `URL.createObjectURL(mediaSource)` 注册表：`blob:...` -> `source_id`。
    pub object_urls: HashMap<String, u32>,
    /// URL 未 revoke 前保活对应的 `MediaSource` 对象，防止脚本仅保留 URL 时对象被 GC。
    pub held_by_url: HashMap<String, JsObject>,
    pending_events: VecDeque<PendingMseEvent>,
    events_queued: bool,
}

pub(crate) struct MediaSourceRecord {
    pub object: WeakJsObject,
    /// 附着到媒体节点期间保活 `MediaSource` 对象。
    pub held_attached: Option<JsObject>,
    pub ready_state: MediaSourceReadyState,
    pub duration: f64,
    pub live_seekable_range: Option<(f64, f64)>,
    pub source_buffers_obj: Option<WeakJsObject>,
    pub active_source_buffers_obj: Option<WeakJsObject>,
    pub source_buffers: Vec<u32>,
    pub active_source_buffers: Vec<u32>,
    pub attached: Option<(NodeId, u64)>,
}

pub(crate) struct SourceBufferRecord {
    pub source_id: u32,
    pub object: WeakJsObject,
    pub mime: String,
    pub mode: AppendMode,
    pub updating: bool,
    pub pending_request_id: Option<u64>,
    pub updatestart_dispatched: bool,
    pub buffered: Vec<(f64, f64)>,
    pub timestamp_offset: f64,
    pub append_window_start: f64,
    pub append_window_end: f64,
    pub removed: bool,
}

#[derive(Clone, Debug)]
enum PendingMseEvent {
    Open {
        source_id: u32,
        node: NodeId,
        generation: u64,
    },
    Reopen {
        source_id: u32,
        node: NodeId,
        generation: u64,
    },
    Ended {
        source_id: u32,
        node: NodeId,
        generation: u64,
    },
    Closed {
        source_id: u32,
    },
    UpdateStart {
        buffer_id: u32,
        request_id: u64,
    },
    Aborted {
        buffer_id: u32,
        need_start: bool,
    },
    ListChanged {
        source_id: u32,
        active: bool,
        added: bool,
    },
}

impl MseStore {
    pub(crate) fn alloc_id(&mut self) -> u32 {
        self.next_id = self.next_id.checked_add(1).expect("MSE 对象编号已耗尽");
        self.next_id
    }

    pub(crate) fn lookup_url(&self, url: &str) -> Option<u32> {
        self.object_urls.get(url).copied()
    }

    pub(crate) fn create_object_url(
        &mut self,
        origin: &str,
        source_id: u32,
        object: JsObject,
    ) -> String {
        let url = format!("blob:{origin}/{}", next_uuid());
        self.object_urls.insert(url.clone(), source_id);
        self.held_by_url.insert(url.clone(), object);
        url
    }

    pub(crate) fn revoke_object_url(&mut self, url: &str) -> bool {
        self.held_by_url.remove(url);
        self.object_urls.remove(url).is_some()
    }

    pub(crate) fn any_updating(&self, source_id: u32) -> bool {
        let Some(ms) = self.sources.get(&source_id) else {
            return false;
        };
        ms.source_buffers
            .iter()
            .any(|id| self.buffers.get(id).is_some_and(|sb| sb.updating))
    }

    /// 清理已被 JS GC 回收的 `SourceBuffer` / `MediaSource` 记录，避免切换流造成表膨胀。
    pub(crate) fn prune_dead(&mut self) {
        self.buffers.retain(|_, sb| sb.object.upgrade().is_some());
        self.sources
            .retain(|_, ms| ms.attached.is_some() || ms.object.upgrade().is_some());
    }

    fn queue_event(&mut self, event: PendingMseEvent) -> bool {
        self.pending_events.push_back(event);
        if self.events_queued {
            false
        } else {
            self.events_queued = true;
            true
        }
    }
}

/// 生成标准 UUIDv4 形态字符串（零外部依赖，兼容以正则校验 UUID 的流媒体播放器）。
fn next_uuid() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let hi = RandomState::new().hash_one(seq);
    let lo = RandomState::new().hash_one(seq.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let mut b = [0u8; 16];
    b[..8].copy_from_slice(&hi.to_le_bytes());
    b[8..].copy_from_slice(&lo.to_le_bytes());
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

/// 校验 MIME 字符串是否属于本期 MSE 解析器支持的 ISO BMFF / fMP4 集合。
///
/// WebM / Ogg 及任何未知容器或编解码器一律如实返回 `false`，引导双流站点回退到 fMP4。
pub fn can_parse_mse_mime(mime: &str) -> bool {
    let trimmed = mime.trim();
    if trimmed.is_empty() {
        return false;
    }
    let mut parts = trimmed.split(';');
    let essence = parts.next().unwrap_or("").trim().to_ascii_lowercase();
    let is_audio = match essence.as_str() {
        "video/mp4" => false,
        "audio/mp4" => true,
        _ => return false,
    };
    for param in parts {
        let param = param.trim();
        if param.is_empty() {
            continue;
        }
        let Some((name, raw_val)) = param.split_once('=') else {
            return false;
        };
        let name = name.trim().to_ascii_lowercase();
        let val = unquote(raw_val.trim());
        if name == "codecs" && !validate_fmp4_codecs(val, is_audio) {
            return false;
        }
    }
    true
}

fn unquote(value: &str) -> &str {
    if value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"'))
            || (value.starts_with('\'') && value.ends_with('\'')))
    {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

fn validate_fmp4_codecs(codecs: &str, audio_only: bool) -> bool {
    let mut count = 0usize;
    for raw in codecs.split(',') {
        let codec = raw.trim();
        if codec.is_empty() {
            return false;
        }
        count += 1;
        let lower = codec.to_ascii_lowercase();
        let is_video_codec = matches_codec_prefix(&lower, "avc1")
            || matches_codec_prefix(&lower, "avc3")
            || matches_codec_prefix(&lower, "hvc1")
            || matches_codec_prefix(&lower, "hev1")
            || matches_codec_prefix(&lower, "vp09")
            || matches_codec_prefix(&lower, "av01");
        let is_audio_codec = lower == "mp4a"
            || lower == "mp4a.40"
            || lower.starts_with("mp4a.40.")
            || lower == "opus";
        if audio_only {
            if !is_audio_codec {
                return false;
            }
        } else if !is_video_codec && !is_audio_codec {
            return false;
        }
    }
    count > 0
}

fn matches_codec_prefix(lower: &str, prefix: &str) -> bool {
    lower == prefix || lower.starts_with(&format!("{prefix}."))
}

/// 综合解析器支持度与宿主真实解码能力判断 `MediaSource.isTypeSupported(mime)`。
pub(crate) fn is_type_supported(state: &State, mime: &str) -> bool {
    can_parse_mse_mime(mime) && state.media.can_play_type(mime) != CanPlay::No
}

/// 按 W3C MSE §9.1 计算 `HTMLMediaElement.buffered`（所有活跃 `SourceBuffer` 的区间交集）。
///
/// 当 `ended == true` 时，按规范将所有轨最后一个区间的终点延拓到全局最大终点后再求交集，
/// 避免音视频轨尾帧差几十毫秒导致最后一段从交集中消失。
pub fn intersect_mse_buffered(tracks: &[&[(f64, f64)]], ended: bool) -> Vec<(f64, f64)> {
    if tracks.is_empty() || tracks.iter().any(|t| t.is_empty()) {
        return Vec::new();
    }
    let highest_end = tracks
        .iter()
        .filter_map(|t| t.last().map(|&(_, end)| end))
        .fold(0.0_f64, f64::max);

    let mut current: Vec<(f64, f64)> = extend_track(tracks[0], ended, highest_end);
    for track in &tracks[1..] {
        let next = extend_track(track, ended, highest_end);
        current = intersect_two(&current, &next);
        if current.is_empty() {
            break;
        }
    }
    normalize_ranges(&current).unwrap_or_default()
}

fn extend_track(track: &[(f64, f64)], ended: bool, highest_end: f64) -> Vec<(f64, f64)> {
    let mut out = track.to_vec();
    if ended
        && let Some(last) = out.last_mut()
        && last.1 < highest_end
    {
        last.1 = highest_end;
    }
    out
}

fn intersect_two(a: &[(f64, f64)], b: &[(f64, f64)]) -> Vec<(f64, f64)> {
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        let start = a[i].0.max(b[j].0);
        let end = a[i].1.min(b[j].1);
        if start <= end {
            out.push((start, end));
        }
        if a[i].1 < b[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

/// 若节点当前附着了 `MediaSource`，返回按 MSE 规范计算的 `buffered` 区间。
pub(crate) fn buffered_for_node(state: &State, node: NodeId) -> Option<Vec<(f64, f64)>> {
    let source_id = state.media.records.get(&node)?.mse_source?;
    let ms = state.mse.sources.get(&source_id)?;
    let ended = ms.ready_state == MediaSourceReadyState::Ended;
    let tracks: Vec<&[(f64, f64)]> = ms
        .active_source_buffers
        .iter()
        .filter_map(|id| state.mse.buffers.get(id).map(|sb| sb.buffered.as_slice()))
        .collect();
    Some(intersect_mse_buffered(&tracks, ended))
}

/// 若节点当前附着了 `MediaSource`，返回按 W3C MSE §9.2 计算的 `seekable` 区间。
pub(crate) fn seekable_for_node(state: &State, node: NodeId) -> Option<Vec<(f64, f64)>> {
    let source_id = state.media.records.get(&node)?.mse_source?;
    let ms = state.mse.sources.get(&source_id)?;
    if ms.duration.is_infinite() && ms.duration.is_sign_positive() {
        if let Some((start, end)) = ms.live_seekable_range {
            return Some(vec![(start, end)]);
        }
        let buffered = buffered_for_node(state, node).unwrap_or_default();
        if let (Some(first), Some(last)) = (buffered.first(), buffered.last()) {
            return Some(vec![(first.0, last.1)]);
        }
        return Some(Vec::new());
    }
    if ms.duration.is_finite() && ms.duration > 0. {
        return Some(vec![(0., ms.duration)]);
    }
    Some(Vec::new())
}

/// 调度一次微任务排空待派发的 MSE 事件。
pub(crate) fn schedule_flush(context: &mut Context, need_queue: bool) {
    if need_queue {
        bind::queue_microtask(context, "mseEvents", flush_events_cb);
    }
}

fn flush_events_cb(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    flush_pending_events(context)?;
    Ok(JsValue::undefined())
}

/// 逐条取出并派发挂起的 MSE 事件（绝不在借用 `State` 期间执行 JS 监听器）。
pub(crate) fn flush_pending_events(context: &mut Context) -> JsResult<()> {
    loop {
        let next = {
            let state = shared(context);
            let mut state = state.borrow_mut();
            match state.mse.pending_events.pop_front() {
                Some(event) => Some(event),
                None => {
                    state.mse.events_queued = false;
                    None
                }
            }
        };
        let Some(event) = next else {
            break;
        };
        dispatch_pending_event(context, event)?;
    }
    Ok(())
}

fn dispatch_pending_event(context: &mut Context, event: PendingMseEvent) -> JsResult<()> {
    match event {
        PendingMseEvent::Open {
            source_id,
            node,
            generation,
        } => dispatch_open(context, source_id, node, generation),
        PendingMseEvent::Reopen {
            source_id,
            node,
            generation,
        } => dispatch_ms_if_state(
            context,
            source_id,
            node,
            generation,
            MediaSourceReadyState::Open,
            "sourceopen",
        ),
        PendingMseEvent::Ended {
            source_id,
            node,
            generation,
        } => dispatch_ms_if_state(
            context,
            source_id,
            node,
            generation,
            MediaSourceReadyState::Ended,
            "sourceended",
        ),
        PendingMseEvent::Closed { source_id } => {
            let target = shared(context)
                .borrow()
                .mse
                .sources
                .get(&source_id)
                .and_then(|ms| ms.object.upgrade());
            if let Some(target) = target {
                fire_mse_event(context, &target, "sourceclose")?;
            }
            Ok(())
        }
        PendingMseEvent::UpdateStart {
            buffer_id,
            request_id,
        } => dispatch_update_start(context, buffer_id, request_id),
        PendingMseEvent::Aborted {
            buffer_id,
            need_start,
        } => dispatch_aborted(context, buffer_id, need_start),
        PendingMseEvent::ListChanged {
            source_id,
            active,
            added,
        } => dispatch_list_changed(context, source_id, active, added),
    }
}

fn dispatch_open(
    context: &mut Context,
    source_id: u32,
    node: NodeId,
    generation: u64,
) -> JsResult<()> {
    let target = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let Some(ms) = state.mse.sources.get_mut(&source_id) else {
            return Ok(());
        };
        if ms.attached != Some((node, generation))
            || ms.ready_state != MediaSourceReadyState::Closed
        {
            return Ok(());
        }
        ms.ready_state = MediaSourceReadyState::Open;
        ms.object.upgrade()
    };
    if let Some(target) = target {
        fire_mse_event(context, &target, "sourceopen")?;
    }
    Ok(())
}

fn dispatch_ms_if_state(
    context: &mut Context,
    source_id: u32,
    node: NodeId,
    generation: u64,
    expected: MediaSourceReadyState,
    event_name: &str,
) -> JsResult<()> {
    let target = shared(context)
        .borrow()
        .mse
        .sources
        .get(&source_id)
        .filter(|ms| ms.attached == Some((node, generation)) && ms.ready_state == expected)
        .and_then(|ms| ms.object.upgrade());
    if let Some(target) = target {
        fire_mse_event(context, &target, event_name)?;
    }
    Ok(())
}

fn dispatch_update_start(context: &mut Context, buffer_id: u32, request_id: u64) -> JsResult<()> {
    let target = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let Some(sb) = state.mse.buffers.get_mut(&buffer_id) else {
            return Ok(());
        };
        if sb.removed || sb.pending_request_id != Some(request_id) || sb.updatestart_dispatched {
            return Ok(());
        }
        sb.updatestart_dispatched = true;
        sb.object.upgrade()
    };
    if let Some(target) = target {
        fire_mse_event(context, &target, "updatestart")?;
    }
    Ok(())
}

fn dispatch_aborted(context: &mut Context, buffer_id: u32, need_start: bool) -> JsResult<()> {
    let target = shared(context)
        .borrow()
        .mse
        .buffers
        .get(&buffer_id)
        .and_then(|sb| sb.object.upgrade());
    if let Some(target) = target {
        if need_start {
            fire_mse_event(context, &target, "updatestart")?;
        }
        fire_mse_event(context, &target, "abort")?;
        fire_mse_event(context, &target, "updateend")?;
    }
    Ok(())
}

fn dispatch_list_changed(
    context: &mut Context,
    source_id: u32,
    active: bool,
    added: bool,
) -> JsResult<()> {
    let target = shared(context)
        .borrow()
        .mse
        .sources
        .get(&source_id)
        .and_then(|ms| {
            if active {
                ms.active_source_buffers_obj
                    .as_ref()
                    .and_then(WeakJsObject::upgrade)
            } else {
                ms.source_buffers_obj
                    .as_ref()
                    .and_then(WeakJsObject::upgrade)
            }
        });
    if let Some(target) = target {
        let kind = if added {
            "addsourcebuffer"
        } else {
            "removesourcebuffer"
        };
        fire_mse_event(context, &target, kind)?;
    }
    Ok(())
}

pub(crate) fn fire_mse_event(context: &mut Context, target: &JsObject, kind: &str) -> JsResult<()> {
    bind::events::fire(
        context,
        &target.clone().into(),
        "Event",
        kind,
        &[("bubbles", false.into()), ("cancelable", false.into())],
    )?;
    Ok(())
}

/// 将 `source_id` 附着到媒体节点 `(node, generation)`；若该 `MediaSource` 已被占用返回 `false`。
pub(crate) fn attach(context: &mut Context, node: NodeId, generation: u64, source_id: u32) -> bool {
    let need_queue = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let Some(ms) = state.mse.sources.get_mut(&source_id) else {
            return false;
        };
        if ms.attached.is_some() || ms.ready_state != MediaSourceReadyState::Closed {
            return false;
        }
        let Some(obj) = ms.object.upgrade() else {
            return false;
        };
        ms.attached = Some((node, generation));
        ms.held_attached = Some(obj);
        state.mse.queue_event(PendingMseEvent::Open {
            source_id,
            node,
            generation,
        })
    };
    schedule_flush(context, need_queue);
    true
}

/// 从媒体节点卸载当前附着的 `MediaSource`（若有），触发 `removesourcebuffer` 与 `sourceclose`。
pub(crate) fn detach(context: &mut Context, node: NodeId) -> JsResult<()> {
    let info = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let source_id = state
            .media
            .records
            .get_mut(&node)
            .and_then(|r| r.mse_source.take());
        let Some(source_id) = source_id else {
            return Ok(());
        };
        let (sbl_obj, active_obj, removed_ids, had_active) = {
            let Some(ms) = state.mse.sources.get_mut(&source_id) else {
                return Ok(());
            };
            let was_open = ms.ready_state != MediaSourceReadyState::Closed;
            ms.attached = None;
            ms.held_attached = None;
            ms.ready_state = MediaSourceReadyState::Closed;
            ms.duration = f64::NAN;
            ms.live_seekable_range = None;
            let removed_ids = std::mem::take(&mut ms.source_buffers);
            let had_active = !ms.active_source_buffers.is_empty();
            ms.active_source_buffers.clear();
            let sbl_obj = ms
                .source_buffers_obj
                .as_ref()
                .and_then(WeakJsObject::upgrade);
            let active_obj = ms
                .active_source_buffers_obj
                .as_ref()
                .and_then(WeakJsObject::upgrade);
            if !was_open {
                return Ok(());
            }
            (sbl_obj, active_obj, removed_ids, had_active)
        };
        for id in &removed_ids {
            if let Some(sb) = state.mse.buffers.get_mut(id) {
                sb.removed = true;
                sb.updating = false;
                sb.pending_request_id = None;
            }
        }
        let mut need_queue = false;
        if had_active {
            need_queue |= state.mse.queue_event(PendingMseEvent::ListChanged {
                source_id,
                active: true,
                added: false,
            });
        }
        if !removed_ids.is_empty() {
            need_queue |= state.mse.queue_event(PendingMseEvent::ListChanged {
                source_id,
                active: false,
                added: false,
            });
        }
        need_queue |= state.mse.queue_event(PendingMseEvent::Closed { source_id });
        (sbl_obj, active_obj, need_queue)
    };
    if let Some(list) = &info.0 {
        bind::mse::sync_buffer_list(context, list, &[])?;
    }
    if let Some(list) = &info.1 {
        bind::mse::sync_buffer_list(context, list, &[])?;
    }
    schedule_flush(context, info.2);
    Ok(())
}

/// 若 `MediaSource` 当前处于 `ended`，按 W3C 规范切回 `open` 并排队异步 `sourceopen`。
pub(crate) fn reopen_if_ended(context: &mut Context, source_id: u32) {
    let need_queue = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let attached = match state.mse.sources.get_mut(&source_id) {
            Some(ms) if ms.ready_state == MediaSourceReadyState::Ended => {
                ms.ready_state = MediaSourceReadyState::Open;
                ms.attached
            }
            _ => None,
        };
        match attached {
            Some((node, generation)) => state.mse.queue_event(PendingMseEvent::Reopen {
                source_id,
                node,
                generation,
            }),
            None => false,
        }
    };
    schedule_flush(context, need_queue);
}

/// 向宿主下发一条 MSE 命令（若当前 `MediaSource` 已附着于存活节点且未终止），返回 `request_id`。
pub(crate) fn send_mse_command(
    state: &mut State,
    source_id: u32,
    kind: MediaCommandKind,
) -> Option<u64> {
    let (node, generation) = state.mse.sources.get(&source_id)?.attached?;
    let active = state
        .media
        .records
        .get(&node)
        .is_some_and(|r| r.data.generation == generation && !r.terminal);
    if !active {
        return None;
    }
    Some(state.media.command(node, kind))
}

/// 执行 `MediaSource.endOfStream(error)` 逻辑。
pub(crate) fn end_of_stream(
    context: &mut Context,
    source_id: u32,
    error: Option<EndOfStreamError>,
) -> JsResult<()> {
    let (need_queue, media_error, ready_events) = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let attached = validate_eos_open(context, &state, source_id)?;
        if let Some(ms) = state.mse.sources.get_mut(&source_id) {
            ms.ready_state = MediaSourceReadyState::Ended;
        }
        let _ = send_mse_command(
            &mut state,
            source_id,
            MediaCommandKind::MseEndOfStream { source_id, error },
        );
        finish_eos_attached(&mut state, source_id, attached, error)
    };
    schedule_flush(context, need_queue);
    if let Some(node) = media_error {
        crate::media::fire(context, node, "error")?;
    }
    if let Some((node, generation, evs)) = ready_events {
        for ev in evs {
            if !crate::media::same_generation(context, node, generation) {
                break;
            }
            crate::media::fire(context, node, ev)?;
        }
    }
    Ok(())
}

fn validate_eos_open(
    context: &mut Context,
    state: &State,
    source_id: u32,
) -> JsResult<Option<(NodeId, u64)>> {
    let Some(ms) = state.mse.sources.get(&source_id) else {
        return Err(dom_error(
            context,
            "无效的 MediaSource",
            "InvalidStateError",
        ));
    };
    if ms.ready_state != MediaSourceReadyState::Open {
        return Err(dom_error(
            context,
            "endOfStream 仅在 readyState 为 open 时可用",
            "InvalidStateError",
        ));
    }
    if state.mse.any_updating(source_id) {
        return Err(dom_error(
            context,
            "存在正在 updating 的 SourceBuffer 时不能调用 endOfStream",
            "InvalidStateError",
        ));
    }
    Ok(ms.attached)
}

type EosReadyEvents = Option<(NodeId, u64, Vec<&'static str>)>;

fn finish_eos_attached(
    state: &mut State,
    source_id: u32,
    attached: Option<(NodeId, u64)>,
    error: Option<EndOfStreamError>,
) -> (bool, Option<NodeId>, EosReadyEvents) {
    let Some((node, generation)) = attached else {
        return (false, None, None);
    };
    refresh_node_buffered(state, node);
    let mut media_err = None;
    let mut ready_events = None;
    if let Some(err_kind) = error
        && let Some(rec) = state.media.records.get_mut(&node)
        && rec.data.generation == generation
    {
        let code = match (err_kind, rec.data.ready_state == 0) {
            (_, true) => 4,
            (EndOfStreamError::Network, false) => 2,
            (EndOfStreamError::Decode, false) => 3,
        };
        let msg = match err_kind {
            EndOfStreamError::Network => "MSE endOfStream(network)",
            EndOfStreamError::Decode => "MSE endOfStream(decode)",
        };
        rec.data.error = Some(MediaError {
            code,
            message: msg.to_owned(),
        });
        rec.terminal = true;
        rec.data.paused = true;
        media_err = Some(node);
    } else {
        let evs = crate::media::sync_mse_ready_state(state, node);
        if !evs.is_empty() {
            ready_events = Some((node, generation, evs));
        }
    }
    let queued = state.mse.queue_event(PendingMseEvent::Ended {
        source_id,
        node,
        generation,
    });
    (queued, media_err, ready_events)
}

/// 安排 `SourceBuffer.appendBuffer` / `remove` 的 `updatestart` 微任务。
pub(crate) fn queue_update_start(context: &mut Context, buffer_id: u32, request_id: u64) {
    let need_queue = shared(context)
        .borrow_mut()
        .mse
        .queue_event(PendingMseEvent::UpdateStart {
            buffer_id,
            request_id,
        });
    schedule_flush(context, need_queue);
}

/// 安排 `SourceBuffer.abort()` 中断正在进行的更新操作事件。
pub(crate) fn queue_aborted(context: &mut Context, buffer_id: u32, need_start: bool) {
    let need_queue = shared(context)
        .borrow_mut()
        .mse
        .queue_event(PendingMseEvent::Aborted {
            buffer_id,
            need_start,
        });
    schedule_flush(context, need_queue);
}

/// 安排 `SourceBufferList` 的 `addsourcebuffer` / `removesourcebuffer` 事件。
pub(crate) fn queue_list_changed(context: &mut Context, source_id: u32, active: bool, added: bool) {
    let need_queue = shared(context)
        .borrow_mut()
        .mse
        .queue_event(PendingMseEvent::ListChanged {
            source_id,
            active,
            added,
        });
    schedule_flush(context, need_queue);
}

/// 同步更新媒体节点 `MediaState.buffered` 快照，使绘制层控制栏与 JS 读取完全一致。
fn refresh_node_buffered(state: &mut State, node: NodeId) {
    let Some(ranges) = buffered_for_node(state, node) else {
        return;
    };
    if let Some(record) = state.media.records.get_mut(&node) {
        record.data.buffered = ranges;
    }
    state.dom.mark(node);
}

/// 处理宿主回传的 `MseBufferUpdated` / `MseBufferError`。
pub(crate) fn handle_update(
    context: &mut Context,
    node: NodeId,
    generation: u64,
    update: MediaUpdate,
) -> JsResult<bool> {
    match update {
        MediaUpdate::MseBufferUpdated {
            source_id,
            buffer_id,
            request_id,
            buffered,
            timestamp_offset,
            active,
            duration,
        } => apply_buffer_updated(
            context,
            node,
            generation,
            BufferUpdatePayload {
                source_id,
                buffer_id,
                request_id,
                buffered,
                timestamp_offset,
                active,
                duration,
            },
        ),
        MediaUpdate::MseBufferError {
            source_id,
            buffer_id,
            request_id,
            kind,
            message,
        } => apply_buffer_error(
            context, node, generation, source_id, buffer_id, request_id, kind, &message,
        ),
        _ => Ok(false),
    }
}

struct BufferUpdatePayload {
    source_id: u32,
    buffer_id: u32,
    request_id: u64,
    buffered: Vec<(f64, f64)>,
    timestamp_offset: Option<f64>,
    active: bool,
    duration: Option<f64>,
}

struct AppliedBufferOutcome {
    target: JsObject,
    need_start: bool,
    active_items: Option<(Option<JsObject>, Vec<JsObject>)>,
    duration_changed: bool,
    need_queue: bool,
    ready_events: Vec<&'static str>,
}

fn record_buffer_update(
    state: &mut State,
    node: NodeId,
    generation: u64,
    payload: BufferUpdatePayload,
) -> Option<AppliedBufferOutcome> {
    let matches_source = state
        .mse
        .sources
        .get(&payload.source_id)
        .is_some_and(|ms| ms.attached == Some((node, generation)));
    if !matches_source {
        return None;
    }
    let normalized = normalize_ranges(&payload.buffered).unwrap_or_default();
    let (target, need_start) = {
        let sb = state.mse.buffers.get_mut(&payload.buffer_id)?;
        if sb.removed
            || sb.source_id != payload.source_id
            || sb.pending_request_id != Some(payload.request_id)
        {
            return None;
        }
        sb.buffered = normalized;
        if let Some(offset) = payload.timestamp_offset
            && offset.is_finite()
        {
            sb.timestamp_offset = offset;
        }
        let need_start = !sb.updatestart_dispatched;
        sb.updatestart_dispatched = true;
        sb.updating = false;
        sb.pending_request_id = None;
        (sb.object.upgrade()?, need_start)
    };
    let mut active_sync = None;
    let mut duration_changed = false;
    let mut need_queue = false;
    if let Some(ms) = state.mse.sources.get_mut(&payload.source_id) {
        if payload.active && !ms.active_source_buffers.contains(&payload.buffer_id) {
            ms.active_source_buffers.push(payload.buffer_id);
            active_sync = Some((
                ms.active_source_buffers_obj
                    .as_ref()
                    .and_then(WeakJsObject::upgrade),
                ms.active_source_buffers.clone(),
            ));
            need_queue = true;
        }
        if let Some(dur) = payload.duration
            && dur >= 0.
            && !dur.is_nan()
            && (ms.duration.is_nan() || (ms.duration - dur).abs() > 1e-6)
        {
            ms.duration = dur;
            duration_changed = true;
            if let Some(rec) = state.media.records.get_mut(&node) {
                rec.data.duration = Some(dur);
            }
        }
    }
    let active_items = active_sync.map(|(list_obj, ids)| {
        let objs = ids
            .iter()
            .filter_map(|id| state.mse.buffers.get(id).and_then(|sb| sb.object.upgrade()))
            .collect();
        (list_obj, objs)
    });
    if need_queue {
        need_queue = state.mse.queue_event(PendingMseEvent::ListChanged {
            source_id: payload.source_id,
            active: true,
            added: true,
        });
    }
    refresh_node_buffered(state, node);
    let ready_events = crate::media::sync_mse_ready_state(state, node);
    Some(AppliedBufferOutcome {
        target,
        need_start,
        active_items,
        duration_changed,
        need_queue,
        ready_events,
    })
}

fn apply_buffer_updated(
    context: &mut Context,
    node: NodeId,
    generation: u64,
    payload: BufferUpdatePayload,
) -> JsResult<bool> {
    let Some(outcome) =
        record_buffer_update(&mut shared(context).borrow_mut(), node, generation, payload)
    else {
        return Ok(false);
    };
    if let Some((Some(list_obj), objs)) = outcome.active_items {
        bind::mse::sync_buffer_list(context, &list_obj, &objs)?;
    }
    schedule_flush(context, outcome.need_queue);
    if outcome.need_start {
        fire_mse_event(context, &outcome.target, "updatestart")?;
    }
    if outcome.duration_changed {
        crate::media::fire(context, node, "durationchange")?;
    }
    fire_mse_event(context, &outcome.target, "update")?;
    fire_mse_event(context, &outcome.target, "updateend")?;
    for ev in outcome.ready_events {
        if !crate::media::same_generation(context, node, generation) {
            break;
        }
        crate::media::fire(context, node, ev)?;
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn apply_buffer_error(
    context: &mut Context,
    node: NodeId,
    generation: u64,
    source_id: u32,
    buffer_id: u32,
    request_id: u64,
    kind: MseErrorKind,
    _message: &str,
) -> JsResult<bool> {
    let outcome = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let matches_source = state
            .mse
            .sources
            .get(&source_id)
            .is_some_and(|ms| ms.attached == Some((node, generation)));
        if !matches_source {
            return Ok(false);
        }
        let Some(sb) = state.mse.buffers.get_mut(&buffer_id) else {
            return Ok(false);
        };
        if sb.removed || sb.source_id != source_id || sb.pending_request_id != Some(request_id) {
            return Ok(false);
        }
        let need_start = !sb.updatestart_dispatched;
        sb.updatestart_dispatched = true;
        sb.updating = false;
        sb.pending_request_id = None;
        (sb.object.upgrade(), need_start)
    };
    let (target, need_start) = outcome;
    if let Some(target) = target {
        if need_start {
            fire_mse_event(context, &target, "updatestart")?;
        }
        fire_mse_event(context, &target, "error")?;
        fire_mse_event(context, &target, "updateend")?;
    }
    if kind == MseErrorKind::Decode {
        let still_open = shared(context)
            .borrow()
            .mse
            .sources
            .get(&source_id)
            .is_some_and(|ms| ms.ready_state == MediaSourceReadyState::Open);
        if still_open {
            let _ = end_of_stream(context, source_id, Some(EndOfStreamError::Decode));
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_fmp4_and_rejects_webm_and_unknown_codecs() {
        assert!(can_parse_mse_mime(
            "video/mp4; codecs=\"avc1.42E01E, mp4a.40.2\""
        ));
        assert!(can_parse_mse_mime("video/mp4; codecs=\"hvc1.1.6.L93.B0\""));
        assert!(can_parse_mse_mime("video/mp4; codecs=\"vp09.00.10.08\""));
        assert!(can_parse_mse_mime("video/mp4; codecs=\"av01.0.04M.08\""));
        assert!(can_parse_mse_mime("audio/mp4; codecs=\"mp4a.40.2\""));
        assert!(can_parse_mse_mime("audio/mp4; codecs=\"opus\""));
        assert!(can_parse_mse_mime("video/mp4"));
        assert!(!can_parse_mse_mime("video/webm; codecs=\"vp9, opus\""));
        assert!(!can_parse_mse_mime("audio/webm; codecs=\"opus\""));
        assert!(!can_parse_mse_mime("audio/mp4; codecs=\"avc1.42E01E\""));
        assert!(!can_parse_mse_mime("video/mp4; codecs=\"vp8\""));
        assert!(!can_parse_mse_mime("video/mp4; codecs=\"\""));
        assert!(!can_parse_mse_mime(""));
    }

    #[test]
    fn intersects_buffered_ranges_and_extends_tail_when_ended() {
        let video = [(0.0, 5.0), (10.0, 14.8)];
        let audio = [(0.0, 4.9), (10.0, 15.0)];
        assert_eq!(
            intersect_mse_buffered(&[&video, &audio], false),
            vec![(0.0, 4.9), (10.0, 14.8)]
        );
        assert_eq!(
            intersect_mse_buffered(&[&video, &audio], true),
            vec![(0.0, 4.9), (10.0, 15.0)]
        );
        assert!(intersect_mse_buffered(&[&video, &[]], false).is_empty());
    }
}

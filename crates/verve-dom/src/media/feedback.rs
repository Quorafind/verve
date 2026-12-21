//! 宿主回执：每种 `MediaUpdate` 对元素媒体记录的改动，以及随之要派发的事件、要兑现的 Promise。

use boa_engine::{Context, JsResult};
use verve::native::type_error;

use super::{
    MediaCommandKind, MediaError, MediaSettings, MediaSourceReadyState, MediaState, MediaUpdate,
    Record,
};
use crate::NodeId;
use crate::media_select::{merge_played_span, normalize_ranges};
use crate::state::{State, shared};

/// A play promise settled: which one (none for all), and the error it was rejected with.
type Settlement = (Option<u64>, Option<(String, String)>);
#[derive(Default)]
pub(super) struct Effects {
    pub(super) events: Vec<&'static str>,
    pub(super) settlement: Option<Settlement>,
    pub(super) transport: Option<(u64, bool)>,
    /// `<source>` 候选加载失败并自动切往下一候选时，需在失败 `<source>` 节点上派发 `error`。
    pub(super) source_error: Option<NodeId>,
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

pub(super) fn apply(
    context: &mut Context,
    node: NodeId,
    update: MediaUpdate,
) -> JsResult<Option<Effects>> {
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
    let activated = state.media.is_activated(state.activation);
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

/// 按 W3C MSE §2.4.4 / HTML §4.8.11.8 根据当前播放位置与交集缓冲动态维护 MSE `readyState`。
/// 欠载时从 `HAVE_FUTURE_DATA(3)` 降级到 `HAVE_CURRENT_DATA(2)` 并返回 `waiting`；
/// 补充缓冲或 `endOfStream` 后从 `2` 升回 `3` 并返回 `canplay`（播放中追加 `playing`）。
pub(crate) fn sync_mse_ready_state(state: &mut State, node: NodeId) -> Vec<&'static str> {
    let Some((source_id, ready_state, paused, seeking, ended, terminal, pos)) =
        state.media.records.get(&node).and_then(|r| {
            let sid = r.mse_source?;
            let pos = r.data.pending_seek_time.unwrap_or(r.data.current_time);
            Some((
                sid,
                r.data.ready_state,
                r.data.paused,
                r.data.seeking,
                r.data.ended,
                r.terminal,
                pos,
            ))
        })
    else {
        return Vec::new();
    };
    if terminal || ended || ready_state < 2 {
        return Vec::new();
    }
    let ms_ended = state
        .mse
        .sources
        .get(&source_id)
        .is_some_and(|ms| ms.ready_state == MediaSourceReadyState::Ended);
    let has_future = if ms_ended {
        true
    } else {
        state.media.records.get(&node).is_some_and(|r| {
            r.data
                .buffered
                .iter()
                .any(|&(s, e)| pos + 0.05 >= s && e - pos > 0.01)
        })
    };
    let mut events = Vec::new();
    if ready_state >= 3 && !has_future {
        if let Some(r) = state.media.records.get_mut(&node) {
            r.data.ready_state = 2;
        }
        state.dom.mark(node);
        if !paused && !seeking {
            events.push("waiting");
        }
    } else if ready_state == 2 && has_future {
        if let Some(r) = state.media.records.get_mut(&node) {
            r.data.ready_state = 3;
        }
        state.dom.mark(node);
        events.push("canplay");
        if !paused {
            events.push("playing");
        }
    }
    events
}

fn apply_playing(state: &mut State, node: NodeId, request_id: u64) -> JsResult<Option<Effects>> {
    let (r, mut effects) = open_record(state, node);
    if r.transport != Some((request_id, false)) {
        return Ok(None);
    }
    if r.data.ready_state < 2 {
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
    if r.data.ready_state < 2 || r.data.seeking || r.data.ended {
        return Ok(None);
    }
    let prev = r.data.current_time;
    let next = time.min(r.data.duration.unwrap_or(f64::INFINITY));
    r.data.current_time = next;
    if !r.data.paused && next > prev {
        merge_played_span(&mut r.data.played, prev, next);
    }
    effects.events.push("timeupdate");
    effects.events.extend(sync_mse_ready_state(state, node));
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
    effects.events.extend(sync_mse_ready_state(state, node));
    Ok(Some(effects))
}

fn apply_ended(state: &mut State, node: NodeId) -> JsResult<Option<Effects>> {
    let (r, mut effects) = open_record(state, node);
    if r.data.ready_state < 2 || r.data.ended || r.data.seeking || r.data.paused {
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

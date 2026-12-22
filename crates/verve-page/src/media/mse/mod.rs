//! 跨平台 MSE 核心引擎：多轨协调器（[`MseSession`]）、ISO BMFF / fMP4 流式解封装器
//! 与 W3C Coded Frame GOP 样本缓冲。

pub mod buffer;
mod codec_cfg;
pub mod fmp4;
pub mod types;

#[cfg(test)]
pub(crate) mod test_fmp4;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use verve_dom::{AppendMode, EndOfStreamError, MseErrorKind, intersect_mse_buffered};

use self::buffer::{AppendParams, TrackBuffer};
use self::fmp4::Fmp4Parser;
use self::types::{
    EncodedSample, HNS_PER_SEC, ParsedSegment, SegmentParser, TrackConfig, TrackKind, secs_to_hns,
};

/// 存在活跃视频轨且尚未 `endOfStream` 时，允许音频轨领先视频已缓冲终点的最大容差（500ms）。
/// 防止视频轨欠载时音频主时钟独自狂奔数秒导致画面定格与后续视频帧被当作迟到丢弃。
const AUDIO_LEAD_TOLERANCE_HNS: i64 = HNS_PER_SEC / 2;

/// 播放推进后保留的已播放历史 GOP 时长（4 秒）：满足小幅回拖的同时避免老分片长期滞留内存。
const PLAYED_HISTORY_RETENTION_HNS: i64 = 4 * HNS_PER_SEC;

/// 后台隐藏标签页下仅保留播放点前 1 秒历史 GOP，并将视频轨配额收紧至 4 MiB（保留音频不断流与快速切回）。
const HIDDEN_HISTORY_RETENTION_HNS: i64 = HNS_PER_SEC;
const HIDDEN_VIDEO_QUOTA_BYTES: usize = 4 * 1024 * 1024;

/// 分配给每条已解析轨道的会话内唯一流编号（与下游 `IMFStreamDescriptor` 一一对应）。
pub type StreamId = u32;

/// 轨道摘要，供平台解码后端构建播放拓扑（如 `IMFPresentationDescriptor`）。
#[derive(Clone, Debug)]
pub struct StreamInfo {
    pub stream_id: StreamId,
    pub buffer_id: u32,
    pub config: TrackConfig,
}

/// 从某条轨道顺序拉取一帧样本的返回状态。
#[derive(Debug)]
pub enum SamplePull {
    Sample {
        sample: EncodedSample,
        /// 若本帧触发 ABR 格式变更，附带对应代数的新配置。
        new_config: Option<Box<TrackConfig>>,
    },
    /// 缓冲暂空但尚未 `endOfStream`，调用方应挂起并等待回调唤醒。
    WaitForData,
    /// 已 `endOfStream` 且所有样本消费完毕。
    EndOfStream,
}

/// 一次 `appendBuffer` 执行成功后的汇总结果（用于构造 `MediaUpdate::MseBufferUpdated`）。
#[derive(Clone, Debug)]
pub struct AppendOutcome {
    pub buffered: Vec<(f64, f64)>,
    pub timestamp_offset: Option<f64>,
    pub active: bool,
    pub duration: Option<f64>,
    pub added_samples: usize,
}

/// 一次 `appendBuffer` 失败时的错误信息。
#[derive(Clone, Debug)]
pub struct AppendFailure {
    pub kind: MseErrorKind,
    pub message: String,
}

/// 跨后端共享的 `MseAppendBuffer` 请求参数（消除 mock 与平台后端的逐参重复传递）。
pub(crate) struct MseAppendRequest<'a> {
    pub(crate) request_id: u64,
    pub(crate) source_id: u32,
    pub(crate) buffer_id: u32,
    pub(crate) mode: AppendMode,
    pub(crate) timestamp_offset: f64,
    pub(crate) append_window_start: f64,
    pub(crate) append_window_end: f64,
    pub(crate) data: &'a [u8],
}

/// 跨后端共享的 `MseRemoveRange` 请求参数。
pub(crate) struct MseRemoveRequest {
    pub(crate) request_id: u64,
    pub(crate) source_id: u32,
    pub(crate) buffer_id: u32,
    pub(crate) start: f64,
    pub(crate) end: f64,
}

impl MseSession {
    /// 执行 `append_buffer` 并直接构造返回给 DOM 层的 [`verve_dom::MediaUpdate`]。
    pub(crate) fn apply_append(&self, req: &MseAppendRequest<'_>) -> verve_dom::MediaUpdate {
        match self.append_buffer(
            req.buffer_id,
            req.mode,
            req.timestamp_offset,
            req.append_window_start,
            req.append_window_end,
            req.data,
        ) {
            Ok(out) => verve_dom::MediaUpdate::MseBufferUpdated {
                source_id: req.source_id,
                buffer_id: req.buffer_id,
                request_id: req.request_id,
                buffered: out.buffered,
                timestamp_offset: out.timestamp_offset,
                active: out.active,
                duration: out.duration,
            },
            Err(fail) => verve_dom::MediaUpdate::MseBufferError {
                source_id: req.source_id,
                buffer_id: req.buffer_id,
                request_id: req.request_id,
                kind: fail.kind,
                message: fail.message,
            },
        }
    }

    /// 执行 `remove_range` 并构造 [`verve_dom::MediaUpdate::MseBufferUpdated`]。
    pub(crate) fn apply_remove(&self, req: &MseRemoveRequest) -> Option<verve_dom::MediaUpdate> {
        let out = self.remove_range(req.buffer_id, req.start, req.end)?;
        Some(verve_dom::MediaUpdate::MseBufferUpdated {
            source_id: req.source_id,
            buffer_id: req.buffer_id,
            request_id: req.request_id,
            buffered: out.buffered,
            timestamp_offset: None,
            active: out.active,
            duration: out.duration,
        })
    }
}

type NotifyCallback = Arc<dyn Fn() + Send + Sync>;

struct SourceBufferEntry {
    parser: Box<dyn SegmentParser>,
    /// 容器内 `track_id` -> 本会话分配的 `StreamId`。
    track_map: HashMap<u32, StreamId>,
    has_init: bool,
}

struct MseSessionInner {
    source_id: u32,
    next_stream_id: StreamId,
    buffers: HashMap<u32, SourceBufferEntry>,
    streams: HashMap<StreamId, (u32, TrackBuffer)>,
    /// 保持流按注册顺序输出，保证视频/音频描述符顺序稳定。
    stream_order: Vec<StreamId>,
    explicit_duration: Option<f64>,
    init_duration: Option<f64>,
    ended: bool,
    end_error: Option<EndOfStreamError>,
    shutdown: bool,
    hidden: bool,
    playback_pos_100ns: i64,
    on_change: Option<NotifyCallback>,
}

/// 线程安全的单媒体元素 MSE 会话（可在 DOM 命令线程与平台解码线程间共享）。
pub struct MseSession {
    inner: Mutex<MseSessionInner>,
}

impl MseSession {
    pub fn new(source_id: u32) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(MseSessionInner {
                source_id,
                next_stream_id: 1,
                buffers: HashMap::new(),
                streams: HashMap::new(),
                stream_order: Vec::new(),
                explicit_duration: None,
                init_duration: None,
                ended: false,
                end_error: None,
                shutdown: false,
                hidden: false,
                playback_pos_100ns: 0,
                on_change: None,
            }),
        })
    }

    pub fn source_id(&self) -> u32 {
        self.lock().source_id
    }

    /// 注册状态变更回调（拓扑就绪、新样本入队、`endOfStream` 或 `shutdown` 时触发；总在无锁时调用）。
    pub fn set_on_change(&self, cb: Option<NotifyCallback>) {
        self.lock().on_change = cb;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, MseSessionInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn notify(&self, cb: Option<NotifyCallback>) {
        if let Some(cb) = cb {
            cb();
        }
    }

    /// 注册一条新的 `SourceBuffer`（默认绑定 ISO BMFF / fMP4 解析器）。
    pub fn add_source_buffer(&self, buffer_id: u32, _mime: &str) {
        let mut inner = self.lock();
        inner.buffers.insert(
            buffer_id,
            SourceBufferEntry {
                parser: Box::new(Fmp4Parser::new()),
                track_map: HashMap::new(),
                has_init: false,
            },
        );
    }

    /// 覆盖指定 `SourceBuffer` 下所有现有轨道的内存配额（供单元测试验证配额驱逐）。
    pub fn set_buffer_quota(&self, buffer_id: u32, max_bytes: usize) {
        let mut inner = self.lock();
        for (owner, track) in inner.streams.values_mut() {
            if *owner == buffer_id {
                track.set_quota_bytes(max_bytes);
            }
        }
    }

    /// 移除一条 `SourceBuffer` 及其关联轨道。
    pub fn remove_source_buffer(&self, buffer_id: u32) {
        let cb = {
            let mut inner = self.lock();
            let inner = &mut *inner;
            if let Some(entry) = inner.buffers.remove(&buffer_id) {
                for sid in entry.track_map.values() {
                    inner.streams.remove(sid);
                }
                let streams = &inner.streams;
                inner.stream_order.retain(|sid| streams.contains_key(sid));
            }
            inner.on_change.clone()
        };
        self.notify(cb);
    }

    /// 切换 `SourceBuffer` 的 MIME 类型，重置分段解析器残片状态。
    pub fn change_type(&self, buffer_id: u32, _mime: &str) {
        let mut inner = self.lock();
        let inner = &mut *inner;
        if let Some(entry) = inner.buffers.get_mut(&buffer_id) {
            entry.parser = Box::new(Fmp4Parser::new());
            for &sid in entry.track_map.values() {
                if let Some((_, track)) = inner.streams.get_mut(&sid) {
                    track.reset_append_state();
                }
            }
        }
    }

    /// 对应 `SourceBuffer.abort()`：清空半包残片与未完成 GOP 追加状态。
    pub fn abort(&self, buffer_id: u32) {
        let mut inner = self.lock();
        let inner = &mut *inner;
        if let Some(entry) = inner.buffers.get_mut(&buffer_id) {
            entry.parser.reset();
            for &sid in entry.track_map.values() {
                if let Some((_, track)) = inner.streams.get_mut(&sid) {
                    track.reset_append_state();
                }
            }
        }
    }

    /// 向指定 `SourceBuffer` 追加字节分片，解析并写入 Coded Frame 缓冲。
    pub fn append_buffer(
        &self,
        buffer_id: u32,
        mode: AppendMode,
        timestamp_offset: f64,
        window_start: f64,
        window_end: f64,
        data: &[u8],
    ) -> Result<AppendOutcome, AppendFailure> {
        let (result, cb) = {
            let mut inner = self.lock();
            if inner.ended {
                inner.ended = false;
                inner.end_error = None;
            }
            let res = inner.process_append(
                buffer_id,
                mode,
                timestamp_offset,
                window_start,
                window_end,
                data,
            );
            let cb = res.is_ok().then(|| inner.on_change.clone()).flatten();
            (res, cb)
        };
        self.notify(cb);
        result
    }

    /// 移除指定 `SourceBuffer` 中 `[start, end)` 时间区间的已编码帧，返回更新后的缓冲区间。
    pub fn remove_range(&self, buffer_id: u32, start: f64, end: f64) -> Option<AppendOutcome> {
        let mut inner = self.lock();
        let entry = inner.buffers.get(&buffer_id)?;
        let stream_ids: Vec<StreamId> = entry.track_map.values().copied().collect();
        let active = entry.has_init && !stream_ids.is_empty();
        for sid in &stream_ids {
            if let Some((_, track)) = inner.streams.get_mut(sid) {
                track.remove_range(start, end);
            }
        }
        let buffered = inner.buffer_ranges_for(&stream_ids);
        let duration = inner.effective_duration();
        Some(AppendOutcome {
            buffered,
            timestamp_offset: None,
            active,
            duration,
            added_samples: 0,
        })
    }

    /// 更新显式 `MediaSource.duration`。
    pub fn set_duration(&self, duration: f64) {
        let cb = {
            let mut inner = self.lock();
            inner.explicit_duration = if duration.is_nan() || duration < 0.0 {
                None
            } else {
                Some(duration)
            };
            inner.on_change.clone()
        };
        self.notify(cb);
    }

    /// 标记 `MediaSource.endOfStream(error)`，并唤醒所有挂起的拓扑/样本消费者。
    pub fn end_of_stream(&self, error: Option<EndOfStreamError>) {
        let cb = {
            let mut inner = self.lock();
            inner.ended = true;
            inner.end_error = error;
            inner.on_change.clone()
        };
        self.notify(cb);
    }

    /// 更新当前播放进度（秒），供内存配额驱逐策略避开当前活跃 GOP，并主动回收远早于播放点的已播历史 GOP。
    pub fn set_playback_time(&self, secs: f64) {
        if secs.is_finite() && secs >= 0.0 {
            let pos = secs_to_hns(secs);
            let mut inner = self.lock();
            inner.playback_pos_100ns = pos;
            let retention = if inner.hidden {
                HIDDEN_HISTORY_RETENTION_HNS
            } else {
                PLAYED_HISTORY_RETENTION_HNS
            };
            let cutoff = pos.saturating_sub(retention);
            if cutoff > 0 {
                for (_, track) in inner.streams.values_mut() {
                    track.evict_played_before(cutoff);
                }
            }
        }
    }

    /// 切换页面隐藏态：隐藏时将视频轨配额收紧至 4 MiB 并立即清理播放点 1 秒前的旧 GOP（保留后台音频不断流），
    /// 返回前台后恢复默认 12 MiB 配额。
    pub fn set_hidden(&self, hidden: bool) {
        let mut inner = self.lock();
        if inner.hidden == hidden {
            return;
        }
        inner.hidden = hidden;
        let video_quota = if hidden {
            HIDDEN_VIDEO_QUOTA_BYTES
        } else {
            buffer::DEFAULT_VIDEO_QUOTA_BYTES
        };
        let cutoff = inner
            .playback_pos_100ns
            .saturating_sub(HIDDEN_HISTORY_RETENTION_HNS);
        for (_, track) in inner.streams.values_mut() {
            if track.config().kind == TrackKind::Video {
                track.set_quota_bytes(video_quota);
                if hidden && cutoff > 0 {
                    track.evict_played_before(cutoff);
                }
            }
        }
    }

    /// 返回当前会话所有轨道占用的编码帧缓冲总字节数（用于内存诊断）。
    pub fn total_buffered_bytes(&self) -> usize {
        self.lock()
            .streams
            .values()
            .map(|(_, track)| track.total_bytes())
            .sum()
    }

    /// 彻底关闭会话，释放全部轨道编码缓冲，并唤醒和解除一切等待中的下游阻塞。
    pub fn shutdown(&self) {
        let cb = {
            let mut inner = self.lock();
            inner.shutdown = true;
            inner.streams.clear();
            inner.buffers.clear();
            inner.on_change.take()
        };
        self.notify(cb);
    }

    pub fn is_shutdown(&self) -> bool {
        self.lock().shutdown
    }

    pub fn is_ended(&self) -> bool {
        self.lock().ended
    }

    /// 判断多轨拓扑是否已就绪：至少有一条有效轨，且所有已注册的 `SourceBuffer` 均已解析出
    /// 首份 init segment（或会话已 `endOfStream`）。
    pub fn is_topology_ready(&self) -> bool {
        let inner = self.lock();
        if inner.streams.is_empty() {
            return false;
        }
        inner.ended || inner.buffers.values().all(|b| b.has_init)
    }

    /// 返回当前所有已就绪轨道的有序摘要快照。
    pub fn streams_snapshot(&self) -> Vec<StreamInfo> {
        let inner = self.lock();
        inner
            .stream_order
            .iter()
            .filter_map(|&sid| {
                let (buffer_id, track) = inner.streams.get(&sid)?;
                Some(StreamInfo {
                    stream_id: sid,
                    buffer_id: *buffer_id,
                    config: track.config().clone(),
                })
            })
            .collect()
    }

    /// 返回首个视频轨分辨率（若有），否则 `(0, 0)`。
    pub fn video_dimensions(&self) -> (u32, u32) {
        let inner = self.lock();
        inner
            .stream_order
            .iter()
            .filter_map(|sid| inner.streams.get(sid))
            .find(|(_, t)| t.config().kind == TrackKind::Video)
            .map_or((0, 0), |(_, t)| (t.config().width, t.config().height))
    }

    /// 返回当前有效媒体总时长（优先显式 `duration`，其次 `moov/mehd`，其次已缓冲最大终点）。
    pub fn effective_duration(&self) -> Option<f64> {
        self.lock().effective_duration()
    }

    /// 返回所有活跃 `SourceBuffer` 交集后的整机已缓冲区间。
    pub fn overall_buffered(&self) -> Vec<(f64, f64)> {
        let inner = self.lock();
        inner.overall_buffered_locked()
    }

    /// 判断当前是否已有真实可播放的已缓冲媒体样本（防止仅收到 `moov` 时过早触发 `FrameReady`）。
    pub fn has_playable_buffer(&self) -> bool {
        let inner = self.lock();
        if inner.streams.is_empty() {
            return false;
        }
        if inner.ended {
            return inner
                .streams
                .values()
                .any(|(_, t)| t.max_end_100ns().is_some());
        }
        !inner.overall_buffered_locked().is_empty()
    }

    /// 将全部轨道读游标对齐到 `<= target_100ns` 的最近关键帧 GOP 起点。
    pub fn seek_all(&self, target_100ns: i64) {
        let mut inner = self.lock();
        inner.playback_pos_100ns = target_100ns.max(0);
        for (_, track) in inner.streams.values_mut() {
            track.seek(target_100ns.max(0));
        }
    }

    /// 将单条轨道读游标对齐到 `<= target_100ns` 的最近关键帧 GOP 起点。
    pub fn seek_stream(&self, stream_id: StreamId, target_100ns: i64) {
        let mut inner = self.lock();
        if let Some((_, track)) = inner.streams.get_mut(&stream_id) {
            track.seek(target_100ns.max(0));
        }
    }

    /// 从指定轨道拉取下一帧编码样本。
    pub fn pull_sample(&self, stream_id: StreamId) -> SamplePull {
        let mut inner = self.lock();
        let ended = inner.ended;
        let shutdown = inner.shutdown;
        // 音频主时钟防超前门控：当会话未结束且存在活跃视频轨时，音频样本不得大幅超越视频轨已缓冲终点。
        if !ended
            && !shutdown
            && let Some((_, track)) = inner.streams.get(&stream_id)
            && track.config().kind == TrackKind::Audio
            && let Some(next_pts) = track.peek_next_pts_100ns()
        {
            let mut has_video = false;
            let mut min_video_end = i64::MAX;
            for (&other_sid, (_, other_track)) in &inner.streams {
                if other_sid != stream_id && other_track.config().kind == TrackKind::Video {
                    has_video = true;
                    min_video_end = min_video_end.min(other_track.max_end_100ns().unwrap_or(0));
                }
            }
            if has_video && next_pts > min_video_end.saturating_add(AUDIO_LEAD_TOLERANCE_HNS) {
                return SamplePull::WaitForData;
            }
        }
        let Some((_, track)) = inner.streams.get_mut(&stream_id) else {
            return SamplePull::EndOfStream;
        };
        match track.pull_next() {
            Some((sample, new_config)) => SamplePull::Sample {
                sample,
                new_config: new_config.map(Box::new),
            },
            None if ended || shutdown => SamplePull::EndOfStream,
            None => SamplePull::WaitForData,
        }
    }
}

impl MseSessionInner {
    fn process_append(
        &mut self,
        buffer_id: u32,
        mode: AppendMode,
        timestamp_offset: f64,
        window_start: f64,
        window_end: f64,
        data: &[u8],
    ) -> Result<AppendOutcome, AppendFailure> {
        let segments = {
            let entry = self
                .buffers
                .get_mut(&buffer_id)
                .ok_or_else(|| AppendFailure {
                    kind: MseErrorKind::InvalidState,
                    message: format!("未知的 SourceBuffer: {buffer_id}"),
                })?;
            entry.parser.push(data).map_err(|e| AppendFailure {
                kind: MseErrorKind::Decode,
                message: e.0,
            })?
        };
        let mut added_samples = 0usize;
        let mut updated_offset = None;
        let params = AppendParams {
            mode,
            timestamp_offset,
            window_start,
            window_end,
            playback_pos_100ns: self.playback_pos_100ns,
        };
        for seg in segments {
            match seg {
                ParsedSegment::Init {
                    duration_secs,
                    tracks,
                } => self.apply_init_segment(buffer_id, duration_secs, tracks),
                ParsedSegment::Media { samples_by_track } => {
                    let (count, off) =
                        self.apply_media_segment(buffer_id, samples_by_track, params)?;
                    added_samples += count;
                    if off.is_some() {
                        updated_offset = off;
                    }
                }
            }
        }
        let (stream_ids, active) = self
            .buffers
            .get(&buffer_id)
            .map(|b| {
                let ids: Vec<StreamId> = b.track_map.values().copied().collect();
                let active = b.has_init && !ids.is_empty();
                (ids, active)
            })
            .unwrap_or_default();
        let buffered = self.buffer_ranges_for(&stream_ids);
        let duration = self.effective_duration();
        Ok(AppendOutcome {
            buffered,
            timestamp_offset: updated_offset,
            active,
            duration,
            added_samples,
        })
    }

    fn apply_init_segment(
        &mut self,
        buffer_id: u32,
        duration_secs: Option<f64>,
        tracks: Vec<TrackConfig>,
    ) {
        if let Some(dur) = duration_secs.filter(|d| d.is_finite() && *d > 0.0) {
            self.init_duration = Some(self.init_duration.map_or(dur, |prev| prev.max(dur)));
        }
        let mut new_mappings = Vec::new();
        {
            let Some(entry) = self.buffers.get_mut(&buffer_id) else {
                return;
            };
            entry.has_init = true;
            for cfg in tracks {
                if let Some(&existing_sid) = entry.track_map.get(&cfg.track_id) {
                    new_mappings.push((existing_sid, cfg, false));
                } else {
                    let sid = self.next_stream_id;
                    self.next_stream_id += 1;
                    entry.track_map.insert(cfg.track_id, sid);
                    new_mappings.push((sid, cfg, true));
                }
            }
        }
        for (sid, cfg, is_new) in new_mappings {
            if is_new {
                self.streams.insert(sid, (buffer_id, TrackBuffer::new(cfg)));
                self.stream_order.push(sid);
            } else if let Some((_, track)) = self.streams.get_mut(&sid) {
                track.update_config(cfg);
            }
        }
    }

    fn apply_media_segment(
        &mut self,
        buffer_id: u32,
        samples_by_track: Vec<(u32, Vec<types::RawSample>)>,
        params: AppendParams,
    ) -> Result<(usize, Option<f64>), AppendFailure> {
        let mut total_added = 0usize;
        let mut last_offset = None;
        for (track_id, samples) in samples_by_track {
            let sid = self
                .buffers
                .get(&buffer_id)
                .and_then(|e| e.track_map.get(&track_id).copied());
            let Some(sid) = sid else {
                continue;
            };
            let count = samples.len();
            let Some((_, track)) = self.streams.get_mut(&sid) else {
                continue;
            };
            let off = track
                .append_samples(samples, params)
                .map_err(|kind| AppendFailure {
                    kind,
                    message: "SourceBuffer 缓冲区已满（QuotaExceededError）".into(),
                })?;
            total_added += count;
            if off.is_some() {
                last_offset = off;
            }
        }
        Ok((total_added, last_offset))
    }

    fn overall_buffered_locked(&self) -> Vec<(f64, f64)> {
        let per_buf: Vec<Vec<(f64, f64)>> = self
            .buffers
            .values()
            .filter(|b| b.has_init && !b.track_map.is_empty())
            .map(|b| {
                let ids: Vec<StreamId> = b.track_map.values().copied().collect();
                self.buffer_ranges_for(&ids)
            })
            .collect();
        let refs: Vec<&[(f64, f64)]> = per_buf.iter().map(Vec::as_slice).collect();
        intersect_mse_buffered(&refs, self.ended)
    }

    fn buffer_ranges_for(&self, stream_ids: &[StreamId]) -> Vec<(f64, f64)> {
        if stream_ids.is_empty() {
            return Vec::new();
        }
        let per_track: Vec<Vec<(f64, f64)>> = stream_ids
            .iter()
            .filter_map(|sid| self.streams.get(sid).map(|(_, t)| t.buffered_ranges()))
            .collect();
        if per_track.len() == 1 {
            return per_track.into_iter().next().unwrap_or_default();
        }
        let refs: Vec<&[(f64, f64)]> = per_track.iter().map(Vec::as_slice).collect();
        intersect_mse_buffered(&refs, self.ended)
    }

    fn effective_duration(&self) -> Option<f64> {
        if let Some(d) = self.explicit_duration {
            return Some(d);
        }
        let max_sample_end = self
            .streams
            .values()
            .filter_map(|(_, t)| t.max_end_secs())
            .reduce(f64::max);
        match (self.init_duration, max_sample_end) {
            (Some(init), Some(end)) => Some(init.max(end)),
            (Some(init), None) => Some(init),
            (None, Some(end)) => Some(end),
            (None, None) => None,
        }
    }
}

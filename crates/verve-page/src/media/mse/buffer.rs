//! W3C MSE Coded Frame Processing、按 GOP 组织的轨道样本缓冲、Seek 定位与内存配额驱逐。

use std::collections::{BTreeMap, HashMap};
use std::ops::Bound;
use std::sync::Arc;

use verve_dom::{AppendMode, MseErrorKind};

use super::types::{
    EncodedSample, HNS_PER_SEC, RawSample, TrackConfig, TrackKind, hns_to_secs, secs_to_hns,
};

/// 单条视频轨默认内存缓冲上限（12 MiB，足以容纳 ~20–30 秒高码率 1080p 码流同时控制峰值内存）。
pub const DEFAULT_VIDEO_QUOTA_BYTES: usize = 12 * 1024 * 1024;
/// 单条音频轨默认内存缓冲上限（2 MiB，足以容纳 ~80 秒以上 AAC 音频）。
pub const DEFAULT_AUDIO_QUOTA_BYTES: usize = 2 * 1024 * 1024;
/// 合并相邻帧进同一连续 `buffered` 区间的最大空隙容差（150ms）。
const RANGE_MERGE_TOLERANCE_HNS: i64 = HNS_PER_SEC * 150 / 1000;

/// 一次 `appendBuffer` 调用携带的时间加工参数。
#[derive(Clone, Copy, Debug)]
pub struct AppendParams {
    pub mode: AppendMode,
    pub timestamp_offset: f64,
    pub window_start: f64,
    pub window_end: f64,
    /// 当前播放器进度（100ns），供内存驱逐优先淘汰远离播放点的旧 GOP。
    pub playback_pos_100ns: i64,
}

/// 一组以关键帧打头的连续编码帧（GOP）。
#[derive(Clone, Debug)]
struct GopGroup {
    start_dts: i64,
    start_pts: i64,
    end_pts: i64,
    bytes: usize,
    samples: Vec<EncodedSample>,
}

impl GopGroup {
    fn from_first(sample: EncodedSample) -> Self {
        let start_dts = sample.dts_100ns;
        let start_pts = sample.pts_100ns;
        let end_pts = sample
            .pts_100ns
            .saturating_add(sample.duration_100ns.max(1));
        let bytes = sample.data.len();
        Self {
            start_dts,
            start_pts,
            end_pts,
            bytes,
            samples: vec![sample],
        }
    }

    fn push(&mut self, sample: EncodedSample) {
        self.start_pts = self.start_pts.min(sample.pts_100ns);
        self.end_pts = self.end_pts.max(
            sample
                .pts_100ns
                .saturating_add(sample.duration_100ns.max(1)),
        );
        self.bytes = self.bytes.saturating_add(sample.data.len());
        self.samples.push(sample);
    }

    fn recompute_bounds(&mut self) {
        self.bytes = self.samples.iter().map(|s| s.data.len()).sum();
        self.start_pts = self
            .samples
            .iter()
            .map(|s| s.pts_100ns)
            .min()
            .unwrap_or(self.start_dts);
        self.end_pts = self
            .samples
            .iter()
            .map(|s| s.pts_100ns.saturating_add(s.duration_100ns.max(1)))
            .max()
            .unwrap_or(self.start_pts);
    }
}

/// 轨道读游标（供解码消费者顺序拉取帧或 Seek 后重新对齐）。
#[derive(Clone, Copy, Debug, Default)]
pub struct TrackCursor {
    gop_key: Option<i64>,
    sample_idx: usize,
    last_dts: Option<i64>,
    last_config_gen: u32,
}

/// 单条音/视频轨的 Coded Frame 缓冲区。
pub struct TrackBuffer {
    latest_config: TrackConfig,
    /// 按 `config_generation` 保存历史配置，用于 ABR 切换时精准按帧通知下游格式变更。
    configs: HashMap<u32, TrackConfig>,
    gops: BTreeMap<i64, GopGroup>,
    total_bytes: usize,
    max_bytes: usize,
    need_keyframe: bool,
    current_append_gop: Option<i64>,
    highest_end_secs: Option<f64>,
    cursor: TrackCursor,
}

impl TrackBuffer {
    pub fn new(config: TrackConfig) -> Self {
        let max_bytes = match config.kind {
            TrackKind::Video => DEFAULT_VIDEO_QUOTA_BYTES,
            TrackKind::Audio => DEFAULT_AUDIO_QUOTA_BYTES,
        };
        let mut configs = HashMap::new();
        let cfg_gen = config.config_generation;
        configs.insert(cfg_gen, config.clone());
        Self {
            latest_config: config,
            configs,
            gops: BTreeMap::new(),
            total_bytes: 0,
            max_bytes,
            need_keyframe: true,
            current_append_gop: None,
            highest_end_secs: None,
            cursor: TrackCursor {
                last_config_gen: cfg_gen,
                ..TrackCursor::default()
            },
        }
    }

    /// 覆盖内存配额上限（主要用于单元测试验证驱逐与 `QuotaExceededError`）。
    pub fn set_quota_bytes(&mut self, max_bytes: usize) {
        self.max_bytes = max_bytes;
    }

    pub fn config(&self) -> &TrackConfig {
        &self.latest_config
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// 收到新的 init segment 时更新轨道配置并保留历史代数以支持 ABR 精准切换。
    pub fn update_config(&mut self, config: TrackConfig) {
        self.configs
            .insert(config.config_generation, config.clone());
        self.latest_config = config;
        self.need_keyframe = true;
        self.current_append_gop = None;
    }

    /// 重置追加解析状态（对应 `SourceBuffer.abort()`）。
    pub fn reset_append_state(&mut self) {
        self.need_keyframe = true;
        self.current_append_gop = None;
    }

    /// 追加一批解码前样本；返回 `sequence` 模式下更新后的新 `timestampOffset`（若变化）。
    pub fn append_samples(
        &mut self,
        samples: Vec<RawSample>,
        params: AppendParams,
    ) -> Result<Option<f64>, MseErrorKind> {
        if samples.is_empty() {
            return Ok(None);
        }
        let mut offset = params.timestamp_offset;
        let mut offset_updated = None;
        if params.mode == AppendMode::Sequence
            && let Some(first) = samples.first()
        {
            let target_start = self.highest_end_secs.unwrap_or(0.0);
            let computed = target_start - first.pts_secs;
            if (computed - offset).abs() > 1e-6 {
                offset = computed;
                offset_updated = Some(offset);
            }
        }
        let win_start = secs_to_hns(params.window_start.max(0.0));
        let win_end = if params.window_end.is_finite() {
            secs_to_hns(params.window_end)
        } else {
            i64::MAX
        };
        let cfg_gen = self.latest_config.config_generation;
        for raw in samples {
            let pts_secs = raw.pts_secs + offset;
            let dts_secs = raw.dts_secs + offset;
            let dur_secs = raw.duration_secs.max(0.0);
            if pts_secs < 0.0 {
                self.need_keyframe = true;
                continue;
            }
            let pts = secs_to_hns(pts_secs);
            let dts = secs_to_hns(dts_secs);
            let dur = secs_to_hns(dur_secs).max(1);
            if pts < win_start || pts >= win_end {
                self.need_keyframe = true;
                continue;
            }
            if !raw.is_keyframe && self.need_keyframe {
                continue;
            }
            self.ensure_quota(raw.data.len(), params.playback_pos_100ns)?;
            let encoded = EncodedSample {
                pts_100ns: pts,
                dts_100ns: dts,
                duration_100ns: dur,
                is_keyframe: raw.is_keyframe,
                config_generation: cfg_gen,
                data: Arc::from(raw.data),
            };
            self.insert_sample(encoded);
            let end_secs = hns_to_secs(pts.saturating_add(dur));
            self.highest_end_secs = Some(
                self.highest_end_secs
                    .map_or(end_secs, |prev| prev.max(end_secs)),
            );
        }
        Ok(offset_updated)
    }

    fn insert_sample(&mut self, sample: EncodedSample) {
        if sample.is_keyframe {
            let key = sample.dts_100ns;
            if let Some(old) = self.gops.remove(&key) {
                self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
            }
            let end = sample.pts_100ns.saturating_add(sample.duration_100ns);
            self.remove_overlapping_range(sample.pts_100ns, end);
            let group = GopGroup::from_first(sample);
            self.total_bytes = self.total_bytes.saturating_add(group.bytes);
            self.gops.insert(key, group);
            self.current_append_gop = Some(key);
            self.need_keyframe = false;
            return;
        }
        if let Some(key) = self.current_append_gop
            && let Some(group) = self.gops.get_mut(&key)
        {
            self.total_bytes = self.total_bytes.saturating_add(sample.data.len());
            group.push(sample);
        }
    }

    /// 移除 `[start_secs, end_secs)` 时间区间内所有已编码帧及其同 GOP 后续依赖帧。
    pub fn remove_range(&mut self, start_secs: f64, end_secs: f64) {
        let start = secs_to_hns(start_secs.max(0.0));
        let end = if end_secs.is_finite() {
            secs_to_hns(end_secs)
        } else {
            i64::MAX
        };
        if end <= start {
            return;
        }
        self.remove_overlapping_range(start, end);
    }

    fn remove_overlapping_range(&mut self, start: i64, end: i64) {
        let affected_keys: Vec<i64> = self
            .gops
            .iter()
            .filter_map(|(&k, g)| (g.end_pts > start && g.start_pts < end).then_some(k))
            .collect();
        for key in affected_keys {
            let Some(mut group) = self.gops.remove(&key) else {
                continue;
            };
            self.total_bytes = self.total_bytes.saturating_sub(group.bytes);
            let cut_idx = group
                .samples
                .iter()
                .position(|s| s.pts_100ns >= start && s.pts_100ns < end);
            if let Some(idx) = cut_idx {
                if idx == 0 {
                    continue;
                }
                group.samples.truncate(idx);
                group.recompute_bounds();
            }
            if !group.samples.is_empty() {
                self.total_bytes = self.total_bytes.saturating_add(group.bytes);
                self.gops.insert(key, group);
            }
        }
    }

    /// 内存配额控制：超限时优先驱逐播放点之前最早的 GOP，其次驱逐播放点之后最晚的 GOP。
    fn ensure_quota(&mut self, incoming: usize, playback_pos: i64) -> Result<(), MseErrorKind> {
        if incoming > self.max_bytes {
            return Err(MseErrorKind::QuotaExceeded);
        }
        while self.total_bytes.saturating_add(incoming) > self.max_bytes {
            let victim = self.pick_eviction_victim(playback_pos);
            let Some(key) = victim else {
                return Err(MseErrorKind::QuotaExceeded);
            };
            if let Some(removed) = self.gops.remove(&key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
                if self.current_append_gop == Some(key) {
                    self.current_append_gop = None;
                }
            }
        }
        Ok(())
    }

    /// 主动淘汰已播放完毕且早于 `cutoff_100ns` 的历史 GOP，同时严格保护当前读游标及其后续
    /// 与正在追加的 GOP，避免已播视频分片长期占满轨道配额。返回本次释放的字节数。
    pub fn evict_played_before(&mut self, cutoff_100ns: i64) -> usize {
        if cutoff_100ns <= 0 || self.gops.len() <= 1 {
            return 0;
        }
        let cursor_key = self.cursor.gop_key;
        let append_key = self.current_append_gop;
        let victims: Vec<i64> = self
            .gops
            .iter()
            .filter_map(|(&key, g)| {
                if g.end_pts > cutoff_100ns {
                    return None;
                }
                if Some(key) == append_key {
                    return None;
                }
                if let Some(ck) = cursor_key
                    && key >= ck
                {
                    return None;
                }
                Some(key)
            })
            .collect();
        let mut freed = 0usize;
        for key in victims {
            if let Some(removed) = self.gops.remove(&key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
                freed = freed.saturating_add(removed.bytes);
            }
        }
        freed
    }

    fn pick_eviction_victim(&self, playback_pos: i64) -> Option<i64> {
        // 1. 优先驱逐严格位于播放点之前的最早 GOP。
        if let Some((&key, _)) = self.gops.iter().find(|(_, g)| g.end_pts <= playback_pos) {
            return Some(key);
        }
        // 2. 其次驱逐严格位于播放点之后的最晚 GOP（保护当前正在播放的 GOP）。
        self.gops
            .iter()
            .rev()
            .find(|(_, g)| g.start_pts > playback_pos)
            .map(|(&key, _)| key)
    }

    /// 计算当前轨精确合并后的已缓冲时间区间（秒）。
    pub fn buffered_ranges(&self) -> Vec<(f64, f64)> {
        let mut spans: Vec<(i64, i64)> = self
            .gops
            .values()
            .flat_map(|g| g.samples.iter())
            .map(|s| (s.pts_100ns, s.pts_100ns.saturating_add(s.duration_100ns)))
            .collect();
        if spans.is_empty() {
            return Vec::new();
        }
        spans.sort_by_key(|&(start, _)| start);
        let mut merged: Vec<(i64, i64)> = Vec::new();
        for (start, end) in spans {
            if let Some(last) = merged.last_mut()
                && start <= last.1.saturating_add(RANGE_MERGE_TOLERANCE_HNS)
            {
                last.1 = last.1.max(end);
            } else {
                merged.push((start, end));
            }
        }
        merged
            .into_iter()
            .map(|(s, e)| (hns_to_secs(s), hns_to_secs(e)))
            .collect()
    }

    /// 将读游标定位到 `<= target_100ns` 的最近关键帧 GOP 起点。
    pub fn seek(&mut self, target_100ns: i64) {
        let chosen = self
            .gops
            .iter()
            .rev()
            .find(|(_, g)| g.start_pts <= target_100ns)
            .or_else(|| self.gops.iter().next())
            .map(|(&k, _)| k);
        self.cursor.gop_key = chosen;
        self.cursor.sample_idx = 0;
        self.cursor.last_dts = None;
    }

    /// 顺序拉取下一帧样本；若该帧所属的 `config_generation` 较上次发生变化，一并返回新配置。
    pub fn pull_next(&mut self) -> Option<(EncodedSample, Option<TrackConfig>)> {
        let sample = self.take_next_sample()?;
        let new_cfg = if sample.config_generation != self.cursor.last_config_gen {
            self.cursor.last_config_gen = sample.config_generation;
            self.configs.get(&sample.config_generation).cloned()
        } else {
            None
        };
        Some((sample, new_cfg))
    }

    fn take_next_sample(&mut self) -> Option<EncodedSample> {
        if let Some(key) = self.cursor.gop_key
            && let Some(group) = self.gops.get(&key)
            && let Some(sample) = group.samples.get(self.cursor.sample_idx).cloned()
        {
            self.cursor.sample_idx += 1;
            self.cursor.last_dts = Some(sample.dts_100ns);
            return Some(sample);
        }
        let next_key = match self.cursor.last_dts {
            Some(dts) => self
                .gops
                .range((Bound::Excluded(dts), Bound::Unbounded))
                .next()
                .map(|(&k, _)| k),
            None => self.gops.keys().next().copied(),
        }?;
        self.cursor.gop_key = Some(next_key);
        self.cursor.sample_idx = 1;
        let sample = self.gops.get(&next_key)?.samples.first()?.clone();
        self.cursor.last_dts = Some(sample.dts_100ns);
        Some(sample)
    }

    /// 预览下一帧将要被拉取样本的 PTS（100ns），不推进读游标。
    pub fn peek_next_pts_100ns(&self) -> Option<i64> {
        if let Some(key) = self.cursor.gop_key
            && let Some(group) = self.gops.get(&key)
            && let Some(sample) = group.samples.get(self.cursor.sample_idx)
        {
            return Some(sample.pts_100ns);
        }
        let next_key = match self.cursor.last_dts {
            Some(dts) => self
                .gops
                .range((Bound::Excluded(dts), Bound::Unbounded))
                .next()
                .map(|(&k, _)| k),
            None => self.gops.keys().next().copied(),
        }?;
        self.gops
            .get(&next_key)?
            .samples
            .first()
            .map(|s| s.pts_100ns)
    }

    /// 返回当前缓冲中所有样本的最大结束时间（100ns），无样本返回 `None`。
    pub fn max_end_100ns(&self) -> Option<i64> {
        self.gops.values().map(|g| g.end_pts).max()
    }

    /// 返回当前缓冲中所有样本的最大结束时间（秒），无样本返回 `None`。
    pub fn max_end_secs(&self) -> Option<f64> {
        self.max_end_100ns().map(hns_to_secs)
    }
}

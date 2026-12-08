//! 跨平台 MSE 媒体流公共数据结构与分段解析器抽象。
//!
//! 本模块独立于任何 OS 解码库，供纯 Rust fMP4 解封装器、Coded Frame 缓冲引擎、
//! `MockMediaBackend` 以及各平台解码桥接（Windows Media Foundation 等）共同使用。

use std::sync::Arc;

/// 1 秒对应的 100 纳秒（HNS）刻度数（与 Windows Media Foundation `MFTIME` 单位一致）。
pub const HNS_PER_SEC: i64 = 10_000_000;

/// 将秒转换为 100 纳秒整数时间戳（四舍五入）。
#[inline]
pub fn secs_to_hns(secs: f64) -> i64 {
    if !secs.is_finite() {
        return 0;
    }
    (secs * HNS_PER_SEC as f64).round() as i64
}

/// 将 100 纳秒整数时间戳转换为秒。
#[inline]
pub fn hns_to_secs(hns: i64) -> f64 {
    hns as f64 / HNS_PER_SEC as f64
}

/// 轨道媒体类别。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TrackKind {
    Video,
    Audio,
}

/// 视频编解码配置（从 ISO BMFF `stsd` 提取并已整理好平台所需头信息）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum VideoCodec {
    H264 {
        nal_length_size: u8,
        sps: Vec<Vec<u8>>,
        pps: Vec<Vec<u8>>,
        /// 预先拼接好 `00 00 00 01` 起始码的 SPS+PPS Annex-B 序列头。
        annex_b_header: Arc<[u8]>,
    },
    Hevc {
        nal_length_size: u8,
        vps: Vec<Vec<u8>>,
        sps: Vec<Vec<u8>>,
        pps: Vec<Vec<u8>>,
        /// 预先拼接好 `00 00 00 01` 起始码的 VPS+SPS+PPS Annex-B 序列头。
        annex_b_header: Arc<[u8]>,
    },
    Vp9 {
        codec_private: Arc<[u8]>,
    },
    Av1 {
        codec_private: Arc<[u8]>,
    },
}

/// 音频编解码配置（从 ISO BMFF `stsd` 提取并已整理好解码器私有头）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AudioCodec {
    Aac {
        /// 从 `esds` 解出的原始 `AudioSpecificConfig` 字节。
        audio_specific_config: Arc<[u8]>,
        /// 12 字节 `HEAACWAVEINFO` 头 + `AudioSpecificConfig`（供 MF `MF_MT_USER_DATA` 直接使用）。
        heaac_waveinfo_user_data: Arc<[u8]>,
    },
    Opus {
        /// 按 RFC 7845 构造的标准小端 `OpusHead` 字节。
        opus_head: Arc<[u8]>,
    },
}

/// 轨道编解码类型联合。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TrackCodec {
    Video(VideoCodec),
    Audio(AudioCodec),
}

impl TrackCodec {
    pub fn kind(&self) -> TrackKind {
        match self {
            TrackCodec::Video(_) => TrackKind::Video,
            TrackCodec::Audio(_) => TrackKind::Audio,
        }
    }
}

/// 单条媒体轨的完整解码描述（每次 init segment 变更参数时递增 `config_generation`）。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrackConfig {
    /// 容器内原始 `track_id`（`tkhd.track_id`）。
    pub track_id: u32,
    pub kind: TrackKind,
    /// 媒体时间刻度（`mdhd.timescale`，单位 ticks/s）。
    pub timescale: u32,
    pub codec: TrackCodec,
    pub width: u32,
    pub height: u32,
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    /// 来自 `mvex/trex` 的默认样本参数。
    pub default_sample_duration: u32,
    pub default_sample_size: u32,
    pub default_sample_flags: u32,
    /// 来自 `trak/edts/elst` 的轨道起始媒体偏移（单位：`timescale` ticks，>=0 时向左对齐演示时间轴）。
    pub edit_media_time: i64,
    /// 来自 `trak/edts/elst` 前导空编辑（`media_time == -1`）的演示延迟（100ns 单位）。
    pub edit_delay_100ns: i64,
    /// 配置代数（ABR 清晰度/采样率变更时自增，用于触发下游动态格式切换）。
    pub config_generation: u32,
}

impl TrackConfig {
    /// 判断两条轨道配置在编码/分辨率/音频参数上是否发生需要重配解码器的变化。
    pub fn format_changed(&self, other: &Self) -> bool {
        self.kind != other.kind
            || self.codec != other.codec
            || self.width != other.width
            || self.height != other.height
            || self.sample_rate != other.sample_rate
            || self.channels != other.channels
    }
}

/// 解析器直接产出的一帧未做 `timestampOffset` 调整的原始样本。
#[derive(Clone, Debug)]
pub struct RawSample {
    pub pts_secs: f64,
    pub dts_secs: f64,
    pub duration_secs: f64,
    pub is_keyframe: bool,
    pub data: Vec<u8>,
}

/// 经过 Coded Frame Processing 加工、可直接送入解码器的已编码样本。
#[derive(Clone, Debug)]
pub struct EncodedSample {
    pub pts_100ns: i64,
    pub dts_100ns: i64,
    pub duration_100ns: i64,
    pub is_keyframe: bool,
    pub config_generation: u32,
    pub data: Arc<[u8]>,
}

/// 分段解析器产出的一段逻辑事件。
#[derive(Clone, Debug)]
pub enum ParsedSegment {
    /// 初始化段（如 fMP4 的 `moov`），描述时长与轨道配置。
    Init {
        duration_secs: Option<f64>,
        tracks: Vec<TrackConfig>,
    },
    /// 媒体分片（如 fMP4 的 `moof` + `mdat`），按容器 `track_id` 分组输出样本。
    Media {
        samples_by_track: Vec<(u32, Vec<RawSample>)>,
    },
}

/// 容器解析错误。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParseError(pub String);

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// 跨容器 MSE 分段解析器扩展口（本期实现 fMP4，后续可扩展 WebM / EBML 解析器）。
pub trait SegmentParser: Send {
    /// 喂入增量字节，返回本次完整解出的初始化段与媒体分片列表；残余半包留待下次。
    fn push(&mut self, bytes: &[u8]) -> Result<Vec<ParsedSegment>, ParseError>;

    /// 清除未完成的半包与分片状态（对应 `SourceBuffer.abort()`），保留已建立的初始化段上下文。
    fn reset(&mut self);
}

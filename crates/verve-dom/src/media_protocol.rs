//! GUI 无关的 HTML5 媒体与 MSE（Media Source Extensions）异步协议数据结构。
//!
//! 这里仅定义命令、回执、状态快照与枚举，不涉及解码器、时钟或像素。

use std::sync::Arc;

use crate::NodeId;

/// `SourceBuffer.mode` 枚举（W3C MSE AppendMode）。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AppendMode {
    #[default]
    Segments,
    Sequence,
}

impl AppendMode {
    pub fn as_str(self) -> &'static str {
        match self {
            AppendMode::Segments => "segments",
            AppendMode::Sequence => "sequence",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "segments" => Some(AppendMode::Segments),
            "sequence" => Some(AppendMode::Sequence),
            _ => None,
        }
    }
}

/// `MediaSource.endOfStream(error)` 的可选终止错误原因。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EndOfStreamError {
    Network,
    Decode,
}

impl EndOfStreamError {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "network" => Some(EndOfStreamError::Network),
            "decode" => Some(EndOfStreamError::Decode),
            _ => None,
        }
    }
}

/// `MediaSource.readyState` 三态。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MediaSourceReadyState {
    #[default]
    Closed,
    Open,
    Ended,
}

impl MediaSourceReadyState {
    pub fn as_str(self) -> &'static str {
        match self {
            MediaSourceReadyState::Closed => "closed",
            MediaSourceReadyState::Open => "open",
            MediaSourceReadyState::Ended => "ended",
        }
    }
}

/// `SourceBuffer` 异步操作失败的规范化错误种类。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MseErrorKind {
    /// 缓冲区配额溢出（超过上限且自动驱逐后仍不足）。
    QuotaExceeded,
    /// 分片解析或媒体流解码格式错误。
    Decode,
    /// 不支持的容器或编码格式。
    NotSupported,
    /// 状态非法。
    InvalidState,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MediaSettings {
    pub muted: bool,
    /// 循环由 DOM 在真实 Ended 后发出 Seek/Play；宿主仍须报告每次实际到达结尾。
    pub looping: bool,
    pub playback_rate: f64,
    pub volume: f64,
}

impl Default for MediaSettings {
    fn default() -> Self {
        Self {
            muted: false,
            looping: false,
            playback_rate: 1.,
            volume: 1.,
        }
    }
}

/// 所有命令按队列顺序执行；宿主不能把 URL 当网络授权，也不能自行联网。
#[derive(Clone, Debug, PartialEq)]
pub struct MediaCommand {
    pub node: NodeId,
    pub generation: u64,
    pub request_id: u64,
    pub kind: MediaCommandKind,
}

#[derive(Clone, Debug, PartialEq)]
pub enum MediaCommandKind {
    /// blob 地址从 Runtime::object_url_bytes 读取；其他地址由宿主权限策略处理。
    Load {
        src: String,
        settings: MediaSettings,
    },
    /// 挂载一个 MSE 会话作为当前媒体节点的源（替代直链 `Load`）。
    LoadMse {
        source_id: u32,
        settings: MediaSettings,
    },
    /// 向当前 MSE 会话新增一条 `SourceBuffer`。
    MseAddSourceBuffer {
        source_id: u32,
        buffer_id: u32,
        mime: String,
    },
    /// 从当前 MSE 会话移除一条 `SourceBuffer`。
    MseRemoveSourceBuffer {
        source_id: u32,
        buffer_id: u32,
    },
    /// 向指定 `SourceBuffer` 追加媒体分片数据（零拷贝共享切片）。
    MseAppendBuffer {
        source_id: u32,
        buffer_id: u32,
        mode: AppendMode,
        timestamp_offset: f64,
        append_window_start: f64,
        append_window_end: f64,
        data: Arc<[u8]>,
    },
    /// 中止指定 `SourceBuffer` 的当前解析器状态。
    MseAbort {
        source_id: u32,
        buffer_id: u32,
    },
    /// 从指定 `SourceBuffer` 移除 `[start, end)` 时间区间。
    MseRemoveRange {
        source_id: u32,
        buffer_id: u32,
        start: f64,
        end: f64,
    },
    /// 动态切换指定 `SourceBuffer` 的容器/编解码 MIME（`changeType`）。
    MseChangeType {
        source_id: u32,
        buffer_id: u32,
        mime: String,
    },
    /// 更新 `MediaSource.duration`。
    MseSetDuration {
        source_id: u32,
        duration: f64,
    },
    /// 通知后端 `MediaSource.endOfStream(error)`。
    MseEndOfStream {
        source_id: u32,
        error: Option<EndOfStreamError>,
    },
    Play,
    Pause,
    Seek {
        current_time: f64,
    },
    SetMuted {
        muted: bool,
    },
    SetLoop {
        looping: bool,
    },
    SetPlaybackRate {
        rate: f64,
    },
    SetVolume {
        volume: f64,
    },
    /// 释放该代的所有后端资源，即使节点已被回收也必须执行。
    Dispose,
}

/// 宿主按同代的实际发生顺序交付反馈；首帧必须在 Metadata 后交付。
#[derive(Clone, Debug, PartialEq)]
pub enum MediaUpdate {
    Metadata {
        duration: f64,
        width: u32,
        height: u32,
        seekable: bool,
    },
    /// 已真正解码并可呈现的首帧，而不是收到字节或启动了解码进程。
    FrameReady,
    Playing {
        request_id: u64,
    },
    Paused {
        request_id: u64,
    },
    Seeked {
        request_id: u64,
        current_time: f64,
    },
    Time {
        current_time: f64,
    },
    /// 宿主报告的已缓冲时间区间（秒），每项满足 `0 <= start <= end`。
    Buffered {
        ranges: Vec<(f64, f64)>,
    },
    /// 指定 `SourceBuffer` 的一次 `appendBuffer` 或 `remove` 完成。
    MseBufferUpdated {
        source_id: u32,
        buffer_id: u32,
        request_id: u64,
        /// 该 `SourceBuffer` 最新的规范化已缓冲时间区间。
        buffered: Vec<(f64, f64)>,
        /// `sequence` 模式下解析推进后的最新 `timestampOffset`（若变化）。
        timestamp_offset: Option<f64>,
        /// 该缓冲是否包含已就绪的有效音/视频轨（决定是否列入 `activeSourceBuffers`）。
        active: bool,
        /// 本次分片更新确定的媒体总时长（若有且有限非负）。
        duration: Option<f64>,
    },
    /// 指定 `SourceBuffer` 的一次 `appendBuffer` 或 `remove` 失败。
    MseBufferError {
        source_id: u32,
        buffer_id: u32,
        request_id: u64,
        kind: MseErrorKind,
        message: String,
    },
    Ended,
    /// 本代不可恢复的源/解码错误；code 为 HTML MediaError 的 1..=4。
    Error {
        code: u16,
        message: String,
    },
    /// 命令不受支持或执行失败。Seek 失败不会修改 currentTime。
    CommandFailed {
        request_id: u64,
        message: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaError {
    pub code: u16,
    pub message: String,
}

/// 可跨线程读取的当前元数据，没有 GUI 句柄和像素。
#[derive(Clone, Debug, PartialEq)]
pub struct MediaState {
    pub generation: u64,
    pub src: String,
    pub duration: Option<f64>,
    pub width: u32,
    pub height: u32,
    pub current_time: f64,
    pub ready_state: u8,
    pub network_state: u8,
    pub paused: bool,
    pub ended: bool,
    pub seeking: bool,
    pub seekable: bool,
    /// 请求的输出策略；不支持的命令必须收到 CommandFailed。
    /// 暂停和时间以宿主回执为准，settings 保留脚本请求的策略值。
    pub settings: MediaSettings,
    pub buffered: Vec<(f64, f64)>,
    pub played: Vec<(f64, f64)>,
    pub error: Option<MediaError>,
    /// 内置控制条乐观展示用的挂起播放/暂停请求态（不改变 JS 读取的已确认 `paused`）。
    pub pending_paused: Option<bool>,
    /// 内置控制条乐观展示用的挂起 Seek 目标时间（不改变 JS 读取的已确认 `current_time`）。
    pub pending_seek_time: Option<f64>,
}

impl Default for MediaState {
    fn default() -> Self {
        Self {
            generation: 0,
            src: String::new(),
            duration: None,
            width: 0,
            height: 0,
            current_time: 0.,
            ready_state: 0,
            network_state: 0,
            paused: true,
            ended: false,
            seeking: false,
            seekable: false,
            settings: MediaSettings::default(),
            buffered: Vec::new(),
            played: Vec::new(),
            error: None,
            pending_paused: None,
            pending_seek_time: None,
        }
    }
}

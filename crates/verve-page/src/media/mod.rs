//! 跨平台异步 HTML5 媒体后端抽象（`<video>` / `<audio>`）。
//!
//! 公共协议层定义在此，真实解码后端（Windows Media Foundation / macOS AVFoundation / Linux GStreamer）
//! 与跨平台测试后端（[`MockMediaBackend`]）均实现 [`MediaBackend`]。

mod mock;
pub mod mse;
pub mod stream;
mod unsupported;
#[cfg(all(windows, feature = "media"))]
pub mod windows;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use verve_dom::{Document, NodeId};

pub use mock::{MockMediaBackend, MockSource};
pub use stream::{CHUNK_SIZE, MediaByteSource, MediaFetchBroker, StreamMeta};
pub use unsupported::UnsupportedMedia;
pub use verve_dom::{
    AutoplayPolicy, CanPlay, MediaCommand, MediaCommandKind, MediaTypeCheck, MediaUpdate,
};

/// 构造当前平台默认的原生媒体后端；若系统缺少媒体库（例如未装 Media Feature Pack 的
/// Windows N/KN）或未启用 `media` feature，则优雅退回 [`UnsupportedMedia`]。
pub fn default_media_backend() -> Box<dyn MediaBackend> {
    #[cfg(all(windows, feature = "media"))]
    if let Some(backend) = windows::WindowsMediaBackend::try_new() {
        return Box::new(backend);
    }
    Box::new(UnsupportedMedia::new())
}

/// 一帧已解码、可直接提交呈现的 straight-alpha BGRA 视频帧。
#[derive(Clone, Debug)]
pub struct VideoFrame {
    /// 单调递增帧序号（用于渲染侧 O(1) 判断纹理是否需要换代，不触发 `DisplayList` 重建）。
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    /// 行主序 straight-alpha BGRA 像素（长度 `width * height * 4`）。
    ///
    /// 使用 `Arc<Vec<u8>>` 而非 `Arc<[u8]>`，既避免抓帧产出 `Vec<u8>` 装箱为 `Arc<[u8]>` 时的
    /// 整帧二次拷贝，又允许渲染侧在独占持有时经 `Arc::try_unwrap` 零拷贝移交像素所有权。
    pub pixels: Arc<Vec<u8>>,
}

/// 按 DOM `NodeId` 索引的当前视频帧快照表（独立于 `DisplayList` 与 `ImageTable`）。
#[derive(Clone, Debug, Default)]
pub struct VideoFrameTable {
    frames: HashMap<NodeId, Arc<VideoFrame>>,
}

impl VideoFrameTable {
    pub fn new(frames: HashMap<NodeId, Arc<VideoFrame>>) -> Self {
        Self { frames }
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn get(&self, node: NodeId) -> Option<&Arc<VideoFrame>> {
        self.frames.get(&node)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&NodeId, &Arc<VideoFrame>)> {
        self.frames.iter()
    }

    /// 比较两份视频帧表是否指向完全相同的节点集合与帧序号（无需逐像素比较）。
    pub fn same_seqs(&self, other: &Self) -> bool {
        self.frames.len() == other.frames.len()
            && self
                .frames
                .iter()
                .all(|(node, frame)| other.frames.get(node).is_some_and(|o| o.seq == frame.seq))
    }
}

/// 跨端异步媒体后端接口。
///
/// 约定：
/// - 所有命令经 [`MediaBackend::submit`] 非阻塞提交，真实回执经内部通道与 [`verve::Waker`] 异步送回页面线程；
/// - 页面线程在 `drain()`/`tick()` 期间调用 [`MediaBackend::poll_updates`] 注入 [`Document::media_update`]；
/// - [`MediaBackend::can_play_type`] 必须为同步、低开销调用，直接服务 JS `canPlayType()` 与 `<source>` 预筛；
/// - 视频帧通过 [`MediaBackend::video_frame`] / [`MediaBackend::snapshot_frames`] 独立拉取，不改写 `DisplayList`。
pub trait MediaBackend: Send {
    /// 绑定页面 isolate 唤醒器，供后台解码/回调线程有新回执或新视频帧时立即唤醒页面线程。
    fn set_waker(&mut self, _waker: Option<verve::Waker>) {}

    /// 同步查询后端对 `mime`（如 `video/mp4; codecs="avc1.42E01E"`）的解码支持级别。
    fn can_play_type(&self, mime: &str) -> CanPlay;

    /// 返回线程安全的同步能力查询闭包，供 `verve-dom` 在 `Options` 中注册。
    fn capability_checker(&self) -> MediaTypeCheck;

    /// 非阻塞提交一条来自 DOM 的媒体命令；当 `command.kind` 为 `Load` 时，由页面线程经 Verve
    /// 加载器构造对应的 [`MediaByteSource`] 一并传入，确保后端绝不自行越权联网。
    fn submit(&mut self, command: MediaCommand, source: Option<MediaByteSource>);

    /// 非阻塞排空待注入 DOM 的异步媒体回执：`(node, generation, update)`。
    fn poll_updates(&mut self) -> Vec<(NodeId, u64, MediaUpdate)>;

    /// 获取指定视频节点当前最新已解码视频帧（若无则返回 `None`）。
    fn video_frame(&self, _node: NodeId) -> Option<Arc<VideoFrame>> {
        None
    }

    /// 获取当前所有活跃视频节点的帧快照表。
    fn snapshot_frames(&self) -> VideoFrameTable {
        VideoFrameTable::default()
    }

    /// 推进后端内部时钟或帧拉取，并返回距下一次定时唤醒的建议间隔（空闲时返回 `None`）。
    fn tick(&mut self, _now: Instant) -> Option<Duration> {
        None
    }

    /// 通知后端所属页面进入或退出隐藏状态。
    fn set_hidden(&mut self, _hidden: bool) {}
}

/// 页面线程媒体泵送上限：允许 `<source>` 失败回退、`autoplay` 触发 `Play`、`loop` 触发 `Seek(0)`
/// 等级联命令在单次排空中收敛，同时防止异常脚本导致无限循环。
const MAX_PUMP_ROUNDS: usize = 8;

/// 单轮 `pump_media` 软时间预算：防止 MSE 连续分片追加与 JS `updateend` 级联回调在同一 turn
/// 内长时间冻结渲染帧和用户输入（超时后立刻让出，下个 turn 无缝续跑）。
const MAX_PUMP_BUDGET: Duration = Duration::from_millis(12);

/// 排空文档发出的媒体命令交给 `backend`，泵送后台字节流拉取请求，并把 `backend` 产出的异步回执注入文档。
/// 返回本次是否至少应用了一条有效回执（或提交了命令/拉取了字节块）。
pub fn pump_media(
    document: &Document,
    runtime: &mut verve::Runtime,
    broker: &MediaFetchBroker,
    backend: &mut dyn MediaBackend,
) -> (bool, Option<String>) {
    let started = Instant::now();
    let mut activity = false;
    let mut last_error = None;
    for round in 0..MAX_PUMP_ROUNDS {
        let commands = document.take_media_commands();
        let had_commands = !commands.is_empty();
        for command in commands {
            let source = match &command.kind {
                MediaCommandKind::Load { src, .. } => Some(broker.open(runtime, src)),
                _ => None,
            };
            backend.submit(command, source);
            activity = true;
        }
        let fetched = broker.pump(document, runtime);
        activity |= fetched;
        let updates = coalesce_updates(backend.poll_updates());
        let had_updates = !updates.is_empty();
        for (node, generation, update) in updates {
            match document.media_update(runtime, node, generation, update) {
                Ok(applied) => activity |= applied,
                Err(error) => {
                    last_error = Some(error.to_string());
                }
            }
        }
        if !had_commands && !had_updates && !fetched {
            break;
        }
        if round + 1 < MAX_PUMP_ROUNDS && started.elapsed() >= MAX_PUMP_BUDGET {
            break;
        }
    }
    (activity, last_error)
}

/// 合并同一 `(node, generation)` 积压的 `TimeUpdate` / `Buffered` 通知，仅保留最新值。
fn coalesce_updates(updates: Vec<(NodeId, u64, MediaUpdate)>) -> Vec<(NodeId, u64, MediaUpdate)> {
    if updates.len() <= 1 {
        return updates;
    }
    let mut out: Vec<(NodeId, u64, MediaUpdate)> = Vec::with_capacity(updates.len());
    for (node, generation, update) in updates {
        let collapsible = matches!(
            update,
            MediaUpdate::Time { .. } | MediaUpdate::Buffered { .. }
        );
        if collapsible
            && let Some(slot) = out.iter_mut().rev().find(|(n, g, u)| {
                *n == node
                    && *g == generation
                    && std::mem::discriminant(u) == std::mem::discriminant(&update)
            })
        {
            slot.2 = update;
            continue;
        }
        out.push((node, generation, update));
    }
    out
}

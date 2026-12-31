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
#[cfg(all(windows, feature = "media"))]
pub use windows::{SharedVideoFrame, VideoOutput};

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;
use web_time::Instant;

const MAX_RECYCLED_VIDEO_BUFS: usize = 2;

fn video_buf_pool() -> &'static Mutex<Vec<Vec<u8>>> {
    static POOL: OnceLock<Mutex<Vec<Vec<u8>>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(Vec::with_capacity(MAX_RECYCLED_VIDEO_BUFS)))
}

/// Acquires a recycled video frame pixel buffer of capacity `>= len` (preferring an exact match)
/// so 60 fps hardware frame readbacks reuse memory instead of churning mimalloc segments.
#[cfg(all(windows, feature = "media"))]
pub(crate) fn take_video_pixel_buf(len: usize) -> Vec<u8> {
    if let Ok(mut pool) = video_buf_pool().lock() {
        if let Some(pos) = pool.iter().position(|b| b.capacity() == len) {
            let mut buf = pool.swap_remove(pos);
            buf.clear();
            return buf;
        }
        if let Some(pos) = pool
            .iter()
            .position(|b| b.capacity() >= len && b.capacity() <= len.saturating_add(len / 4))
        {
            let mut buf = pool.swap_remove(pos);
            buf.clear();
            return buf;
        }
    }
    Vec::with_capacity(len)
}

/// Returns an exclusively owned video frame pixel buffer back to the bounded reuse pool.
pub(crate) fn recycle_video_pixel_buf(mut buf: Vec<u8>) {
    if buf.capacity() == 0 || buf.capacity() > 16 * 1024 * 1024 {
        return;
    }
    buf.clear();
    if let Ok(mut pool) = video_buf_pool().lock() {
        if pool.len() >= MAX_RECYCLED_VIDEO_BUFS {
            pool.remove(0);
        }
        pool.push(buf);
    }
}

/// Clears any recycled video frame buffers (called when a media tab hides or retires).
#[cfg(all(windows, feature = "media"))]
pub(crate) fn clear_video_pixel_buf_pool() {
    if let Ok(mut pool) = video_buf_pool().lock() {
        pool.clear();
    }
}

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

impl VideoFrame {
    /// 校验紧密排列的 BGRA 帧。两层引用均独占时直接移交解码缓冲区。
    pub fn into_bgra(self: Arc<Self>) -> Option<Vec<u8>> {
        let len = (self.width as usize)
            .checked_mul(self.height as usize)?
            .checked_mul(4)?;
        if len == 0 || self.pixels.len() != len {
            return None;
        }
        Some(Arc::unwrap_or_clone(Arc::unwrap_or_clone(self).pixels))
    }
}

/// Cross-process macOS `IOSurface`-backed zero-copy video or GPU `<canvas>` frame.
#[cfg(target_os = "macos")]
pub struct SharedIoSurfaceFrame {
    pub seq: u64,
    pub width: u32,
    pub height: u32,
    pub bt601: bool,
    surface: verve_sandbox::surface::macos::OwnedIoSurface,
    on_disable: Option<Arc<dyn Fn() + Send + Sync>>,
    on_drop: Mutex<Option<Box<dyn FnOnce() + Send + Sync>>>,
    snapshot: OnceLock<Option<Arc<VideoFrame>>>,
}

#[cfg(target_os = "macos")]
impl std::fmt::Debug for SharedIoSurfaceFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedIoSurfaceFrame")
            .field("seq", &self.seq)
            .field("size", &(self.width, self.height))
            .field("surface_id", &self.surface.id())
            .finish_non_exhaustive()
    }
}

#[cfg(target_os = "macos")]
impl Drop for SharedIoSurfaceFrame {
    fn drop(&mut self) {
        if let Some(cb) = self
            .on_drop
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            cb();
        }
    }
}

#[cfg(target_os = "macos")]
impl SharedIoSurfaceFrame {
    pub fn new(
        seq: u64,
        bt601: bool,
        surface: verve_sandbox::surface::macos::OwnedIoSurface,
        on_disable: Option<Arc<dyn Fn() + Send + Sync>>,
        on_drop: Option<Box<dyn FnOnce() + Send + Sync>>,
    ) -> Arc<Self> {
        let (width, height) = (surface.width(), surface.height());
        Arc::new(Self {
            seq,
            width,
            height,
            bt601,
            surface,
            on_disable,
            on_drop: Mutex::new(on_drop),
            snapshot: OnceLock::new(),
        })
    }

    pub fn raw_ptr(&self) -> *mut std::ffi::c_void {
        self.surface.raw_ptr()
    }

    pub fn surface_id(&self) -> u32 {
        self.surface.id()
    }

    pub fn disable(&self) {
        if let Some(cb) = &self.on_disable {
            cb();
        }
    }

    /// Lazily reads tightly-packed BGRA8 pixels out of the IOSurface for software screenshots or
    /// CPU fallback paths without ever touching the GPU path during normal presentation.
    pub fn cpu(&self) -> Option<&Arc<VideoFrame>> {
        self.snapshot
            .get_or_init(|| {
                let pixels = self.surface.read_packed_bgra().ok()?;
                Some(Arc::new(VideoFrame {
                    seq: self.seq,
                    width: self.width,
                    height: self.height,
                    pixels: Arc::new(pixels),
                }))
            })
            .as_ref()
    }
}

/// 同一份增量表可以携带像素或纹理。仅软件绘制、导出等像素消费者触发回读。
#[derive(Clone, Debug)]
pub enum VideoSample {
    Bgra(Arc<VideoFrame>),
    #[cfg(all(windows, feature = "media"))]
    Texture(Arc<SharedVideoFrame>),
    #[cfg(target_os = "macos")]
    IoSurface(Arc<SharedIoSurfaceFrame>),
}

impl VideoSample {
    pub fn seq(&self) -> u64 {
        match self {
            Self::Bgra(frame) => frame.seq,
            #[cfg(all(windows, feature = "media"))]
            Self::Texture(frame) => frame.seq,
            #[cfg(target_os = "macos")]
            Self::IoSurface(frame) => frame.seq,
        }
    }

    pub fn cpu(&self) -> Option<&Arc<VideoFrame>> {
        match self {
            Self::Bgra(frame) => Some(frame),
            #[cfg(all(windows, feature = "media"))]
            Self::Texture(frame) => frame.cpu(),
            #[cfg(target_os = "macos")]
            Self::IoSurface(frame) => frame.cpu(),
        }
    }

    pub fn into_cpu(self) -> Option<Arc<VideoFrame>> {
        match self {
            Self::Bgra(frame) => Some(frame),
            #[cfg(all(windows, feature = "media"))]
            Self::Texture(frame) => frame.cpu().cloned(),
            #[cfg(target_os = "macos")]
            Self::IoSurface(frame) => frame.cpu().cloned(),
        }
    }
}

/// 按 DOM `NodeId` 索引的当前视频帧快照表（独立于 `DisplayList` 与 `ImageTable`）。
#[derive(Clone, Debug, Default)]
pub struct VideoFrameTable {
    frames: HashMap<NodeId, VideoSample>,
}

impl VideoFrameTable {
    pub fn new(frames: HashMap<NodeId, Arc<VideoFrame>>) -> Self {
        Self::from_samples(
            frames
                .into_iter()
                .map(|(node, f)| (node, VideoSample::Bgra(f)))
                .collect(),
        )
    }

    pub fn from_samples(frames: HashMap<NodeId, VideoSample>) -> Self {
        Self { frames }
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn get(&self, node: NodeId) -> Option<&Arc<VideoFrame>> {
        self.sample(node)?.cpu()
    }

    pub fn sample(&self, node: NodeId) -> Option<&VideoSample> {
        self.frames.get(&node)
    }

    /// Removes and returns the video frame for `node`, transferring unique ownership when possible.
    pub fn take(&mut self, node: NodeId) -> Option<Arc<VideoFrame>> {
        self.frames.remove(&node)?.into_cpu()
    }

    /// Iterates raw [`VideoSample`] entries (including hardware textures / IOSurfaces) without
    /// triggering CPU pixel readback.
    pub fn samples_iter(&self) -> impl Iterator<Item = (&NodeId, &VideoSample)> {
        self.frames.iter()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&NodeId, &Arc<VideoFrame>)> {
        self.frames
            .iter()
            .filter_map(|(node, sample)| Some((node, sample.cpu()?)))
    }

    /// 将直通增量应用到当前文档的纹理表，未提及的节点保持不变。
    /// 回调接收节点、新帧及可复用的旧纹理。移除时新帧为空，回调仅负责回收。
    /// 若上传失败，返回 None 清除旧纹理。返回值表示是否需要重绘。
    pub fn apply_delta<T>(
        self,
        removed: &[NodeId],
        current: &mut HashMap<NodeId, (u64, T)>,
        mut update: impl FnMut(NodeId, Option<VideoSample>, Option<T>) -> Option<T>,
    ) -> bool {
        let mut changed = false;
        for &node in removed {
            if let Some((_, old)) = current.remove(&node) {
                let _ = update(node, None, Some(old));
                changed = true;
            }
        }
        for (node, frame) in self.frames {
            let seq = frame.seq();
            if current.get(&node).is_some_and(|(seen, _)| *seen == seq) {
                continue;
            }
            let old = current.remove(&node).map(|(_, value)| value);
            changed |= old.is_some();
            if let Some(value) = update(node, Some(frame), old) {
                current.insert(node, (seq, value));
                changed = true;
            }
        }
        changed
    }

    /// 比较两份视频帧表是否指向完全相同的节点集合与帧序号（无需逐像素比较）。
    pub fn same_seqs(&self, other: &Self) -> bool {
        self.frames.len() == other.frames.len()
            && self.frames.iter().all(|(node, frame)| {
                other
                    .frames
                    .get(node)
                    .is_some_and(|o| o.seq() == frame.seq())
            })
    }
}

type DisplaySizeObserver = Arc<dyn Fn(NodeId, u32, u32) + Send + Sync>;

/// 跨线程实时视频帧直通通道：解码线程写入最新帧并直接唤醒宿主 UI 线程拉取上屏，
/// 彻底绕过页面 Isolate 的 JS/Layout 主循环阻塞。
pub struct LiveVideoFrames {
    frames: RwLock<HashMap<NodeId, VideoSample>>,
    #[cfg(all(windows, feature = "media"))]
    output: OnceLock<VideoOutput>,
    /// 当前仍有视频帧存活（含已被直通消费走但尚未移除）的节点集合。
    live_nodes: Mutex<std::collections::HashSet<NodeId>>,
    /// 自上次直通消费以来被移除的视频节点集合，供单消费者增量同步精准卸载旧纹理。
    removed: Mutex<Vec<NodeId>>,
    /// UI 渲染侧上报的 `<video>` 目标显示物理像素尺寸，供硬件视频处理器按需输出、避免无意义超采样回读。
    display_sizes: RwLock<HashMap<NodeId, (u32, u32)>>,
    display_size_observer: Mutex<Option<DisplaySizeObserver>>,
    revision: AtomicU64,
    frame_waker: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl Default for LiveVideoFrames {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveVideoFrames {
    /// 创建一个空的实时视频帧直通通道。
    pub fn new() -> Self {
        Self {
            frames: RwLock::new(HashMap::new()),
            #[cfg(all(windows, feature = "media"))]
            output: OnceLock::new(),
            live_nodes: Mutex::new(std::collections::HashSet::new()),
            removed: Mutex::new(Vec::new()),
            display_sizes: RwLock::new(HashMap::new()),
            display_size_observer: Mutex::new(None),
            revision: AtomicU64::new(0),
            frame_waker: Mutex::new(None),
        }
    }

    /// 返回当前帧表版本号（无变化时宿主 UI 线程可 O(1) 无锁跳过快照）。
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// 按完整显示框上报物理尺寸，局部裁剪或滚动不应改变解码分辨率。
    pub fn report_bounds(&self, node: NodeId, bounds: verve_dom::Rect, scale: f32) {
        if ![bounds.width, bounds.height, scale]
            .iter()
            .all(|v| v.is_finite() && *v > 0.)
        {
            return;
        }
        let physical = |side: f32| (side * scale.max(1.)).ceil() as u32;
        self.set_display_size(node, physical(bounds.width), physical(bounds.height));
    }

    /// Registers an optional observer notified whenever `set_display_size` records a changed
    /// quantized display size (used in multi-process mode to forward bounds to the renderer).
    pub fn set_display_size_observer(&self, observer: Option<DisplaySizeObserver>) {
        *self
            .display_size_observer
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = observer;
    }

    /// 上报 `node` 当前在屏幕上实际绘制的物理像素尺寸（按 16px 量化防抖，无变化不取写锁）。
    pub fn set_display_size(&self, node: NodeId, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        let qw = width.saturating_add(15) & !15;
        let qh = height.saturating_add(15) & !15;
        if let Ok(guard) = self.display_sizes.read()
            && guard.get(&node).copied() == Some((qw, qh))
        {
            return;
        }
        self.display_sizes
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(node, (qw, qh));
        let observer = self
            .display_size_observer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(observer) = observer {
            observer(node, qw, qh);
        }
    }

    /// 读取 `node` 最近一次上报的屏幕绘制物理像素尺寸。
    pub fn display_size(&self, node: NodeId) -> Option<(u32, u32)> {
        self.display_sizes
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&node)
            .copied()
    }

    /// 注册或清除宿主 UI 线程的视频帧直通唤醒回调。
    pub fn set_waker(&self, waker: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.frame_waker.lock().unwrap_or_else(|e| e.into_inner()) = waker;
    }

    /// 写入指定节点的最新解码帧并递增版本号；若已注册直通唤醒器则立即唤醒并返回 `true`。
    pub fn set_frame(&self, node: NodeId, frame: Arc<VideoFrame>) -> bool {
        self.set_sample(node, VideoSample::Bgra(frame))
    }

    /// 由活动窗口在创建播放器之前选择输出格式。无窗口的消费者默认使用像素。
    #[cfg(all(windows, feature = "media"))]
    pub fn request_textures(&self, output: VideoOutput) {
        let _ = self.output.set(output);
    }

    /// 写入指定节点的最新解码帧或跨进程共享 GPU 表面并递增版本号；若已注册直通唤醒器则立即唤醒。
    pub fn set_sample(&self, node: NodeId, frame: VideoSample) -> bool {
        let displaced = {
            let mut guard = self.frames.write().unwrap_or_else(|e| e.into_inner());
            let prev = guard.insert(node, frame);
            self.live_nodes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(node);
            let mut removed = self.removed.lock().unwrap_or_else(|e| e.into_inner());
            removed.retain(|&n| n != node);
            self.revision.fetch_add(1, Ordering::Release);
            prev
        };
        if let Some(VideoSample::Bgra(prev)) = displaced
            && let Ok(owned) = Arc::try_unwrap(prev)
            && let Ok(pixels) = Arc::try_unwrap(owned.pixels)
        {
            recycle_video_pixel_buf(pixels);
        }
        self.notify_waker()
    }

    /// 移除指定节点的视频帧；返回 `(是否实际移除, 是否已通过直通唤醒器唤醒 UI)`。
    pub fn remove_frame(&self, node: NodeId) -> (bool, bool) {
        let removed = {
            let mut guard = self.frames.write().unwrap_or_else(|e| e.into_inner());
            let had_frame = guard.remove(&node).is_some();
            let was_live = self
                .live_nodes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&node);
            if had_frame || was_live {
                let mut rem = self.removed.lock().unwrap_or_else(|e| e.into_inner());
                if !rem.contains(&node) {
                    rem.push(node);
                }
                self.revision.fetch_add(1, Ordering::Release);
                true
            } else {
                false
            }
        };
        let woke_direct = removed && self.notify_waker();
        (removed, woke_direct)
    }

    /// 读取指定节点当前最新解码帧。
    pub fn frame_of(&self, node: NodeId) -> Option<Arc<VideoFrame>> {
        let frame = self
            .frames
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&node)
            .cloned()?;
        frame.into_cpu()
    }

    /// 获取当前完整视频帧快照表。
    pub fn snapshot(&self) -> VideoFrameTable {
        let guard = self.frames.read().unwrap_or_else(|e| e.into_inner());
        VideoFrameTable::from_samples(guard.clone())
    }

    /// 若自 `last_rev` 以来帧表发生过更新，则拍摄最新快照并推进 `last_rev`；否则无锁返回 `None`。
    pub fn snapshot_if_changed(&self, last_rev: &mut u64) -> Option<VideoFrameTable> {
        let rev = self.revision.load(Ordering::Acquire);
        if rev == *last_rev {
            return None;
        }
        let guard = self.frames.read().unwrap_or_else(|e| e.into_inner());
        *last_rev = self.revision.load(Ordering::Acquire);
        Some(VideoFrameTable::from_samples(guard.clone()))
    }

    /// 若自 `last_rev` 以来帧表发生过更新，则取出当前所有新到达帧与被移除节点列表并移交唯一所有权
    ///（单消费者直通模式），避免通道与渲染侧同时长期持有同一份多兆字节帧缓冲导致二次克隆。
    pub fn take_if_changed(&self, last_rev: &mut u64) -> Option<(VideoFrameTable, Vec<NodeId>)> {
        let rev = self.revision.load(Ordering::Acquire);
        if rev == *last_rev {
            return None;
        }
        let mut guard = self.frames.write().unwrap_or_else(|e| e.into_inner());
        let removed = {
            let mut rem = self.removed.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *rem)
        };
        *last_rev = self.revision.load(Ordering::Acquire);
        Some((
            VideoFrameTable::from_samples(std::mem::take(&mut *guard)),
            removed,
        ))
    }

    /// 后台标签释放直通表面前，归还尚无后续帧的画面，暂停时也能再次取出。
    /// 仅供同一文档的单消费者调用。复制纹理时不阻塞解码线程，写回时再确认节点状态。
    pub fn restore_taken(&self, capture: impl FnOnce() -> Arc<VideoFrameTable>) {
        {
            let frames = self.frames.read().unwrap_or_else(|e| e.into_inner());
            let live = self.live_nodes.lock().unwrap_or_else(|e| e.into_inner());
            if frames.len() == live.len() {
                return;
            }
        }
        let saved = capture();
        let mut frames = self.frames.write().unwrap_or_else(|e| e.into_inner());
        let live = self.live_nodes.lock().unwrap_or_else(|e| e.into_inner());
        let before = frames.len();
        for (&node, frame) in &saved.frames {
            if live.contains(&node) {
                frames.entry(node).or_insert_with(|| frame.clone());
            }
        }
        if frames.len() != before {
            self.revision.fetch_add(1, Ordering::Release);
        }
    }

    fn notify_waker(&self) -> bool {
        let waker = self
            .frame_waker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(waker) = waker {
            waker();
            true
        } else {
            false
        }
    }
}

/// 根据源视频原生尺寸与屏幕绘制物理尺寸计算硬件视频处理器输出分辨率：
/// 保持源宽高比、永不放大超过原生尺寸、偶数对齐且保留清晰度下限（320×180）。
#[must_use]
pub fn target_video_grab_size(
    src_w: u32,
    src_h: u32,
    display_size: Option<(u32, u32)>,
) -> (u32, u32) {
    let Some((disp_w, disp_h)) = display_size else {
        return (src_w, src_h);
    };
    if src_w == 0 || src_h == 0 || disp_w == 0 || disp_h == 0 {
        return (src_w, src_h);
    }
    if disp_w >= src_w && disp_h >= src_h {
        return (src_w, src_h);
    }
    // 按显示盒长宽比例等比贴合（取 max 以完整覆盖 `object-fit: cover` / 清晰度需求）。
    let sx = f64::from(disp_w) / f64::from(src_w);
    let sy = f64::from(disp_h) / f64::from(src_h);
    let scale = sx.max(sy).min(1.0);
    let min_w = src_w.min(320);
    let min_h = src_h.min(180);
    let align_even = |v: u32, lo: u32, hi: u32| -> u32 {
        let clamped = v.clamp(lo, hi);
        if clamped < hi && !clamped.is_multiple_of(2) {
            (clamped + 1).min(hi)
        } else {
            clamped
        }
    };
    let w = align_even((f64::from(src_w) * scale).ceil() as u32, min_w, src_w);
    let h = align_even((f64::from(src_h) * scale).ceil() as u32, min_h, src_h);
    (w, h)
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

    /// 返回可供宿主 UI 线程直接拉取最新视频帧的共享通道（支持帧直通上屏的后端返回 `Some`）。
    fn live_video_frames(&self) -> Option<Arc<LiveVideoFrames>> {
        None
    }

    /// 绑定宿主 UI 线程的视频帧直通唤醒器（与页面 isolate 的 [`Self::set_waker`] 解耦）。
    fn set_frame_waker(&mut self, _waker: Option<Arc<dyn Fn() + Send + Sync>>) {}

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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn sample_frame(seq: u64) -> Arc<VideoFrame> {
        Arc::new(VideoFrame {
            seq,
            width: 1,
            height: 1,
            pixels: Arc::new(vec![1, 2, 3, 255]),
        })
    }

    #[test]
    fn video_bgra_moves_unique_pixels_and_checks_size() {
        let frame = sample_frame(1);
        let original = frame.pixels.as_ptr();
        let mut copy = Arc::clone(&frame).into_bgra().unwrap();
        copy[0] = 0;
        assert_eq!(frame.pixels[0], 1);
        let moved = frame.into_bgra().unwrap();
        assert_eq!(moved.as_ptr(), original);

        for (width, height) in [(0, 1), (2, 1), (u32::MAX, u32::MAX)] {
            let invalid = Arc::new(VideoFrame {
                width,
                height,
                ..(*sample_frame(1)).clone()
            });
            assert!(invalid.into_bgra().is_none());
        }
    }

    #[test]
    fn video_delta_updates_only_changed_nodes_and_retires_stale_images() {
        let delta = |seq| VideoFrameTable::new(HashMap::from([(7, sample_frame(seq))]));
        let mut current = HashMap::from([(7, (1, 10)), (8, (2, 20)), (9, (3, 30))]);
        assert!(!delta(1).apply_delta(&[], &mut current, |_, _, _| unreachable!()));
        let mut retired = Vec::new();
        assert!(
            delta(2).apply_delta(&[8, 8], &mut current, |node, frame, old| {
                retired.push((node, old.unwrap()));
                frame.map(|_| 40)
            })
        );
        assert_eq!(retired, [(8, 20), (7, 10)]);
        assert_eq!(current, HashMap::from([(7, (2, 40)), (9, (3, 30))]));
        assert!(delta(3).apply_delta(&[], &mut current, |_, _, _| None));
        assert!(!current.contains_key(&7));
        assert!(!delta(4).apply_delta(&[], &mut current, |_, _, _| None));
    }

    #[test]
    fn releasing_surfaces_restores_only_unreplaced_live_frames() {
        let live = LiveVideoFrames::new();
        live.restore_taken(|| unreachable!("没有直通帧时不读取表面"));
        for node in 1..=3 {
            live.set_frame(node, sample_frame(1));
        }
        let mut revision = 0;
        let (taken, _) = live.take_if_changed(&mut revision).unwrap();
        live.restore_taken(|| {
            live.set_frame(2, sample_frame(2));
            live.remove_frame(3);
            Arc::new(taken)
        });
        live.restore_taken(|| unreachable!("已有完整画面"));
        let (next, removed) = live.take_if_changed(&mut revision).unwrap();
        assert_eq!(next.get(1).unwrap().seq, 1);
        assert_eq!(next.get(2).unwrap().seq, 2);
        assert!(next.get(3).is_none());
        assert_eq!(removed, [3]);
        live.restore_taken(|| Arc::new(next));
        assert!(live.take_if_changed(&mut revision).is_some());
    }

    #[test]
    fn video_bounds_scale_round_and_saturate() {
        use verve_dom::Rect;
        let live = LiveVideoFrames::new();
        let bounds = Rect::new(-100., -200., 32.25, 16.);
        live.report_bounds(7, bounds, 1.5);
        assert_eq!(live.display_size(7), Some((64, 32)));
        live.report_bounds(7, bounds, f32::NAN);
        live.report_bounds(7, Rect::new(0., 0., 0., 20.), 1.);
        assert_eq!(live.display_size(7), Some((64, 32)));
        live.report_bounds(7, Rect::new(0., 0., f32::MAX, 1.), 2.);
        assert_eq!(live.display_size(7), Some((u32::MAX - 15, 16)));
    }

    #[test]
    fn live_video_frames_tracks_revisions_and_invokes_direct_waker() {
        let live = LiveVideoFrames::new();
        let wakes = Arc::new(AtomicUsize::new(0));
        let w = Arc::clone(&wakes);
        live.set_waker(Some(Arc::new(move || {
            w.fetch_add(1, Ordering::Relaxed);
        })));

        let mut cursor = 0u64;
        assert!(live.snapshot_if_changed(&mut cursor).is_none());

        let frame1 = Arc::new(VideoFrame {
            seq: 1,
            width: 2,
            height: 2,
            pixels: Arc::new(vec![255; 16]),
        });
        assert!(live.set_frame(7, Arc::clone(&frame1)));
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        assert_eq!(live.revision(), 1);

        let snap1 = live
            .snapshot_if_changed(&mut cursor)
            .expect("first snapshot");
        assert_eq!(cursor, 1);
        assert_eq!(snap1.get(7).expect("frame 7").seq, 1);
        assert!(
            live.snapshot_if_changed(&mut cursor).is_none(),
            "unchanged revision must skip snapshot"
        );

        let (removed, woke) = live.remove_frame(7);
        assert!(removed && woke);
        assert_eq!(wakes.load(Ordering::Relaxed), 2);
        let snap2 = live
            .snapshot_if_changed(&mut cursor)
            .expect("removal snapshot");
        assert!(snap2.is_empty());
        assert_eq!(cursor, 2);

        // Removing a non-existent node is a no-op and does not wake UI.
        assert_eq!(live.remove_frame(7), (false, false));
        assert_eq!(wakes.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn live_video_frames_take_transfers_unique_ownership_and_tracks_removal() {
        let live = LiveVideoFrames::new();
        let mut cursor = 0u64;
        let frame = Arc::new(VideoFrame {
            seq: 10,
            width: 4,
            height: 4,
            pixels: Arc::new(vec![42; 64]),
        });
        live.set_frame(3, frame);
        let (mut taken, removed) = live.take_if_changed(&mut cursor).expect("first delta");
        assert!(removed.is_empty());
        let owned = taken.take(3).expect("frame 3 transferred");
        assert_eq!(Arc::strong_count(&owned), 1);
        assert_eq!(Arc::strong_count(&owned.pixels), 1);
        assert!(live.take_if_changed(&mut cursor).is_none());

        // Removing a previously consumed live node must report it in `removed`.
        assert_eq!(live.remove_frame(3), (true, false));
        let (empty, removed) = live.take_if_changed(&mut cursor).expect("removal delta");
        assert!(empty.is_empty());
        assert_eq!(removed, vec![3]);
        assert_eq!(live.remove_frame(3), (false, false));
    }

    #[test]
    fn target_video_grab_size_scales_down_proportionally_without_upscaling() {
        assert_eq!(target_video_grab_size(1920, 1080, None), (1920, 1080));
        assert_eq!(
            target_video_grab_size(1920, 1080, Some((2560, 1440))),
            (1920, 1080)
        );
        assert_eq!(
            target_video_grab_size(1920, 1080, Some((960, 540))),
            (960, 540)
        );
        assert_eq!(
            target_video_grab_size(1920, 1080, Some((100, 50))),
            (320, 180)
        );
    }

    #[test]
    fn display_size_observer_receives_quantized_updates_and_samples_iter_lists_frames() {
        let live = LiveVideoFrames::new();
        let observed = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&observed);
        live.set_display_size_observer(Some(Arc::new(move |node, w, h| {
            sink.lock().unwrap().push((node, w, h));
        })));
        live.set_display_size(9, 630, 355);
        // Same 16px quantized bucket (640x368) must not trigger a duplicate IPC notification.
        live.set_display_size(9, 639, 360);
        live.set_display_size(9, 1280, 720);
        assert_eq!(
            *observed.lock().unwrap(),
            vec![(9, 640, 368), (9, 1280, 720)]
        );
        live.set_frame(
            9,
            Arc::new(VideoFrame {
                seq: 3,
                width: 2,
                height: 2,
                pixels: Arc::new(vec![0; 16]),
            }),
        );
        let snap = live.snapshot();
        let items: Vec<(NodeId, u64)> = snap.samples_iter().map(|(&n, s)| (n, s.seq())).collect();
        assert_eq!(items, vec![(9, 3)]);
    }
}

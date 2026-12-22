//! Media Foundation 单管理线程与 `IMFMediaEngineEx` 生命周期驱动。
//!
//! 所有 COM 对象（`IMFMediaEngineEx`、`IMFDXGIDeviceManager`、`ID3D11Device`）均在专属 MTA 线程
//! 创建与销毁；`IMFMediaEngineNotify::EventNotify` 回调仅做无锁 channel 投递，杜绝与 MF
//! 内部工作线程死锁。

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use verve_dom::{MediaCommand, MediaCommandKind, MediaSettings, MediaUpdate, NodeId};
use windows::Win32::Foundation::S_OK;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Media::MediaFoundation::{
    CLSID_MFMediaEngineClassFactory, IMFMediaEngine, IMFMediaEngineClassFactory, IMFMediaEngineEx,
    IMFMediaEngineNotify, IMFMediaEngineNotify_Impl, MF_MEDIA_ENGINE_CALLBACK,
    MF_MEDIA_ENGINE_DXGI_MANAGER, MF_MEDIA_ENGINE_ERR, MF_MEDIA_ENGINE_ERR_ABORTED,
    MF_MEDIA_ENGINE_ERR_DECODE, MF_MEDIA_ENGINE_ERR_NETWORK, MF_MEDIA_ENGINE_ERR_SRC_NOT_SUPPORTED,
    MF_MEDIA_ENGINE_EVENT, MF_MEDIA_ENGINE_EVENT_CANPLAY, MF_MEDIA_ENGINE_EVENT_CANPLAYTHROUGH,
    MF_MEDIA_ENGINE_EVENT_DOWNLOADCOMPLETE, MF_MEDIA_ENGINE_EVENT_DURATIONCHANGE,
    MF_MEDIA_ENGINE_EVENT_ENDED, MF_MEDIA_ENGINE_EVENT_ERROR,
    MF_MEDIA_ENGINE_EVENT_FIRSTFRAMEREADY, MF_MEDIA_ENGINE_EVENT_FORMATCHANGE,
    MF_MEDIA_ENGINE_EVENT_LOADEDDATA, MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA,
    MF_MEDIA_ENGINE_EVENT_PAUSE, MF_MEDIA_ENGINE_EVENT_PLAYING, MF_MEDIA_ENGINE_EVENT_PROGRESS,
    MF_MEDIA_ENGINE_EVENT_SEEKED, MF_MEDIA_ENGINE_EVENT_TIMEUPDATE, MF_MEDIA_ENGINE_EXTENSION,
    MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, MF_VERSION, MFSTARTUP_NOSOCKET,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::core::{BSTR, Interface, Result as WinResult, implement};

use super::byte_stream::ManagedByteStream;
use super::frame::FrameGrabber;
use super::loader::MfLibrary;
use super::mse_source::{MSE_URL_PREFIX, MseMediaEngineExtension};
use super::shared_gpu::{SharedD3d11Media, acquire_shared_d3d11, release_shared_d3d11};
use crate::media::mse::MseSession;
use crate::media::{LiveVideoFrames, MediaByteSource, VideoFrame, VideoFrameTable};

// 8ms 轮询克服 Windows 默认 15.6ms 时钟粒度把 16ms 拉长至 31.25ms 的掉帧问题；
// 无新解码帧时 `OnVideoStreamTick` 仅耗时数微秒返回 `S_FALSE`，零 GPU 回读开销。
const VIDEO_TICK_INTERVAL: Duration = Duration::from_millis(8);
const AUDIO_TICK_INTERVAL: Duration = Duration::from_millis(100);
const TIME_PUSH_INTERVAL: Duration = Duration::from_millis(200);
/// 全部播放器卸载后，后台 MF/D3D11 管理线程自动退出释放 GPU 与线程资源的默认宽限时间。
pub(crate) const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(5);

/// 发送到后台 Media Foundation 管理线程的消息。
pub(crate) enum WorkerMsg {
    Command(MediaCommand, Option<MediaByteSource>),
    MfEvent {
        node: NodeId,
        generation: u64,
        event: u32,
        param1: usize,
        param2: u32,
    },
    SetHidden(bool),
    Shutdown,
}

/// 跨线程共享状态（页面线程轮询更新、宿主 UI 直通拉取视频帧，后台引擎线程写入并唤醒对应线程）。
pub(crate) struct SharedBridge {
    pub(crate) updates: Mutex<Vec<(NodeId, u64, MediaUpdate)>>,
    pub(crate) live_frames: Arc<LiveVideoFrames>,
    pub(crate) waker: Mutex<Option<verve::Waker>>,
    /// 当前存活 worker 的命令发送端；与 worker 空闲退出加同一把锁协调，杜绝“刚发命令线程正好退出”的竞态。
    pub(crate) active_tx: Mutex<Option<Sender<WorkerMsg>>>,
}

impl SharedBridge {
    pub(crate) fn new() -> Self {
        Self {
            updates: Mutex::new(Vec::new()),
            live_frames: Arc::new(LiveVideoFrames::new()),
            waker: Mutex::new(None),
            active_tx: Mutex::new(None),
        }
    }

    pub(crate) fn push_update(&self, node: NodeId, generation: u64, update: MediaUpdate) {
        let mut guard = self.updates.lock().unwrap_or_else(|e| e.into_inner());
        // 合并同节点积压的高频进度/缓冲通知，避免主线程忙碌后一次性补发多次 `timeupdate` 引发连环重排雪崩。
        let coalesce = matches!(
            update,
            MediaUpdate::Time { .. } | MediaUpdate::Buffered { .. }
        );
        if coalesce
            && let Some(slot) = guard.iter_mut().rev().find(|(n, g, u)| {
                *n == node
                    && *g == generation
                    && std::mem::discriminant(u) == std::mem::discriminant(&update)
            })
        {
            slot.2 = update;
            drop(guard);
            self.wake();
            return;
        }
        guard.push((node, generation, update));
        drop(guard);
        self.wake();
    }

    pub(crate) fn set_frame(&self, node: NodeId, frame: Arc<VideoFrame>) {
        if !self.live_frames.set_frame(node, frame) {
            self.wake();
        }
    }

    pub(crate) fn remove_frame(&self, node: NodeId) {
        let (removed, woke_direct) = self.live_frames.remove_frame(node);
        if removed && !woke_direct {
            self.wake();
        }
    }

    pub(crate) fn snapshot_frames(&self) -> VideoFrameTable {
        self.live_frames.snapshot()
    }

    pub(crate) fn frame_of(&self, node: NodeId) -> Option<Arc<VideoFrame>> {
        self.live_frames.frame_of(node)
    }

    fn wake(&self) {
        if let Some(waker) = self
            .waker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            waker();
        }
    }
}

/// 实现 `IMFMediaEngineNotify`：回调运行在 MF 内部线程，只做非阻塞通道转发。
#[implement(IMFMediaEngineNotify)]
struct EngineNotify {
    node: NodeId,
    generation: u64,
    tx: Sender<WorkerMsg>,
}

impl IMFMediaEngineNotify_Impl for EngineNotify_Impl {
    fn EventNotify(&self, event: u32, param1: usize, param2: u32) -> WinResult<()> {
        let _ = self.tx.send(WorkerMsg::MfEvent {
            node: self.node,
            generation: self.generation,
            event,
            param1,
            param2,
        });
        Ok(())
    }
}

struct PlayerEntry {
    generation: u64,
    engine: IMFMediaEngine,
    _engine_ex: IMFMediaEngineEx,
    source: Option<MediaByteSource>,
    mse: Option<Arc<MseSession>>,
    grabber: FrameGrabber,
    width: u32,
    height: u32,
    has_video: bool,
    playing: bool,
    /// 因标签页隐藏而自动暂停的静音视频（恢复前台时无缝续播；若期间脚本显式 pause 则清零）。
    paused_for_hidden: bool,
    metadata_sent: bool,
    mf_ready: bool,
    frame_ready_sent: bool,
    last_pts: Option<i64>,
    last_pushed_time: Option<f64>,
    last_time_push: Instant,
    pending_play: Option<u64>,
    pending_pause: Option<u64>,
    pending_seek: Option<u64>,
}

impl PlayerEntry {
    fn shutdown(self) {
        if let Some(source) = self.source {
            source.cancel();
        }
        if let Some(mse) = self.mse {
            mse.shutdown();
        }
        // SAFETY: `self.engine` 为有效 `IMFMediaEngine`，释放前显式关闭以停止音频输出与回调。
        unsafe {
            let _ = self.engine.Shutdown();
        }
    }
}

/// 后台 Media Foundation 管理线程主体。
pub(crate) fn run_worker(
    mf: Arc<MfLibrary>,
    tx_self: Sender<WorkerMsg>,
    rx: Receiver<WorkerMsg>,
    bridge: Arc<SharedBridge>,
    idle_timeout: Duration,
) {
    // SAFETY: 在专属后台线程初始化 COM MTA；退出前成对调用 `CoUninitialize`。
    let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let com_inited = com_hr.is_ok();
    if mf.startup(MF_VERSION, MFSTARTUP_NOSOCKET).is_err() {
        drain_with_error(&rx, &bridge, "Media Foundation startup failed");
        *bridge.active_tx.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if com_inited {
            // SAFETY: 与上面的 `CoInitializeEx` 成对释放。
            unsafe { CoUninitialize() };
        }
        return;
    }

    match EngineWorker::new(Arc::clone(&mf), tx_self, Arc::clone(&bridge), idle_timeout) {
        Ok(mut worker) => worker.run_loop(&rx),
        Err(err) => {
            drain_with_error(
                &rx,
                &bridge,
                &format!("Media Foundation init failed: {err}"),
            );
            *bridge.active_tx.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }

    let _ = mf.shutdown();
    if com_inited {
        // SAFETY: 与上面的 `CoInitializeEx` 成对释放。
        unsafe { CoUninitialize() };
    }
}

fn drain_with_error(rx: &Receiver<WorkerMsg>, bridge: &SharedBridge, msg: &str) {
    while let Ok(item) = rx.recv() {
        match item {
            WorkerMsg::Command(cmd, source) => {
                if let Some(src) = source {
                    src.cancel();
                }
                match cmd.kind {
                    MediaCommandKind::Load { .. } | MediaCommandKind::LoadMse { .. } => {
                        bridge.push_update(
                            cmd.node,
                            cmd.generation,
                            MediaUpdate::Error {
                                code: 4,
                                message: msg.to_owned(),
                            },
                        );
                    }
                    MediaCommandKind::MseAppendBuffer {
                        source_id,
                        buffer_id,
                        ..
                    }
                    | MediaCommandKind::MseRemoveRange {
                        source_id,
                        buffer_id,
                        ..
                    } => {
                        bridge.push_update(
                            cmd.node,
                            cmd.generation,
                            MediaUpdate::MseBufferError {
                                source_id,
                                buffer_id,
                                request_id: cmd.request_id,
                                kind: verve_dom::MseErrorKind::NotSupported,
                                message: msg.to_owned(),
                            },
                        );
                    }
                    _ => {}
                }
            }
            WorkerMsg::Shutdown => break,
            _ => {}
        }
    }
}

struct EngineWorker {
    mf: Arc<MfLibrary>,
    shared_gpu: Option<Arc<SharedD3d11Media>>,
    factory: IMFMediaEngineClassFactory,
    tx_self: Sender<WorkerMsg>,
    bridge: Arc<SharedBridge>,
    players: HashMap<NodeId, PlayerEntry>,
    hidden: bool,
    frame_seq: u64,
    idle_timeout: Duration,
    idle_since: Option<Instant>,
    last_purge: Instant,
}

impl EngineWorker {
    fn new(
        mf: Arc<MfLibrary>,
        tx_self: Sender<WorkerMsg>,
        bridge: Arc<SharedBridge>,
        idle_timeout: Duration,
    ) -> WinResult<Self> {
        let shared_gpu = acquire_shared_d3d11(&mf)?;
        // SAFETY: COM 已在本线程以 MTA 模式初始化。
        let factory: IMFMediaEngineClassFactory = unsafe {
            CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)
        }?;
        Ok(Self {
            mf,
            shared_gpu: Some(shared_gpu),
            factory,
            tx_self,
            bridge,
            players: HashMap::new(),
            hidden: false,
            frame_seq: 0,
            idle_timeout,
            idle_since: None,
            last_purge: Instant::now(),
        })
    }

    fn gpu(&self) -> &SharedD3d11Media {
        self.shared_gpu
            .as_ref()
            .expect("SharedD3d11Media alive while EngineWorker runs")
    }

    fn run_loop(&mut self, rx: &Receiver<WorkerMsg>) {
        loop {
            let msg = match self.poll_interval() {
                Some(wait) => match rx.recv_timeout(wait) {
                    Ok(msg) => Some(msg),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                },
                None => match rx.recv() {
                    Ok(msg) => Some(msg),
                    Err(_) => break,
                },
            };
            if let Some(msg) = msg {
                if !self.handle_msg(msg) {
                    break;
                }
                while let Ok(queued) = rx.try_recv() {
                    if !self.handle_msg(queued) {
                        self.finish_loop();
                        return;
                    }
                }
            }
            self.pump_playback();
            if self.last_purge.elapsed() >= Duration::from_secs(5) {
                crate::allocator::purge();
                self.last_purge = Instant::now();
            }
            if self.try_idle_exit(rx) {
                break;
            }
        }
        self.finish_loop();
    }

    fn finish_loop(&mut self) {
        self.shutdown_all();
        if let Some(shared) = self.shared_gpu.take() {
            release_shared_d3d11(shared);
        }
        *self
            .bridge
            .active_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// 播放器全部清空且持续空闲满 `idle_timeout` 时，在 `active_tx` 互斥保护下原子注销通道并退出线程。
    fn try_idle_exit(&mut self, rx: &Receiver<WorkerMsg>) -> bool {
        if !self.players.is_empty() {
            self.idle_since = None;
            return false;
        }
        let since = *self.idle_since.get_or_insert_with(Instant::now);
        if since.elapsed() < self.idle_timeout {
            return false;
        }
        let mut slot = self
            .bridge
            .active_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Ok(msg) = rx.try_recv() {
            drop(slot);
            self.idle_since = None;
            return !self.handle_msg(msg);
        }
        *slot = None;
        true
    }

    fn poll_interval(&self) -> Option<Duration> {
        if self.players.is_empty() {
            let wait = self.idle_since.map_or(self.idle_timeout, |since| {
                self.idle_timeout
                    .saturating_sub(since.elapsed())
                    .max(Duration::from_millis(20))
            });
            return Some(wait);
        }
        let mut any_audio_playing = false;
        for player in self.players.values() {
            if should_poll_video_tick(
                player.playing,
                player.pending_play.is_some(),
                player.pending_seek.is_some(),
                player.metadata_sent,
                player.frame_ready_sent,
                player.has_video,
                self.hidden,
            ) {
                return Some(VIDEO_TICK_INTERVAL);
            }
            if player.playing {
                any_audio_playing = true;
            }
        }
        any_audio_playing.then_some(AUDIO_TICK_INTERVAL)
    }

    fn handle_msg(&mut self, msg: WorkerMsg) -> bool {
        match msg {
            WorkerMsg::Command(cmd, source) => self.handle_command(cmd, source),
            WorkerMsg::MfEvent {
                node,
                generation,
                event,
                param1,
                param2,
            } => self.handle_mf_event(node, generation, event, param1, param2),
            WorkerMsg::SetHidden(hidden) => {
                let was_hidden = self.hidden;
                self.hidden = hidden;
                if hidden && !was_hidden {
                    for (&node, entry) in &mut self.players {
                        entry.grabber = FrameGrabber::default();
                        self.bridge.remove_frame(node);
                        if let Some(mse) = &entry.mse {
                            mse.set_hidden(true);
                        }
                        // 无声/静音后台视频无需继续硬解：自动暂停释放解码压力，恢复可见时无缝续播。
                        if entry.playing && entry.has_video {
                            // SAFETY: 在所属 MTA 线程查询静音与音量状态并在静音时暂停。
                            let muted = unsafe {
                                entry.engine.GetMuted().as_bool()
                                    || entry.engine.GetVolume() <= 0.001
                            };
                            if muted {
                                // SAFETY: 在所属 MTA 线程自动暂停隐藏态静音视频以释放解码压力。
                                unsafe {
                                    let _ = entry.engine.Pause();
                                }
                                entry.playing = false;
                                entry.paused_for_hidden = true;
                            }
                        }
                    }
                    crate::media::clear_video_pixel_buf_pool();
                    crate::allocator::purge();
                } else if was_hidden && !hidden {
                    for entry in self.players.values_mut() {
                        entry.last_pts = None;
                        if let Some(mse) = &entry.mse {
                            mse.set_hidden(false);
                        }
                        if entry.paused_for_hidden {
                            entry.paused_for_hidden = false;
                            // SAFETY: 恢复之前因隐藏自动暂停的静音视频。
                            unsafe {
                                let _ = entry.engine.Play();
                            }
                        }
                    }
                    self.pump_playback();
                }
            }
            WorkerMsg::Shutdown => return false,
        }
        true
    }

    fn shutdown_all(&mut self) {
        for (node, entry) in self.players.drain() {
            entry.shutdown();
            self.bridge.remove_frame(node);
        }
        crate::allocator::purge();
    }

    fn handle_command(&mut self, cmd: MediaCommand, source: Option<MediaByteSource>) {
        let (node, generation, req) = (cmd.node, cmd.generation, cmd.request_id);
        match cmd.kind {
            MediaCommandKind::Load { src, settings } => {
                self.handle_load(node, generation, &src, settings, source);
            }
            MediaCommandKind::Play => self.handle_play(node, generation, req),
            MediaCommandKind::Pause => self.handle_pause(node, generation, req),
            MediaCommandKind::Seek { current_time } => {
                self.handle_seek(node, generation, req, current_time);
            }
            MediaCommandKind::SetVolume { volume } => {
                if let Some(p) = self.player_mut(node, generation) {
                    // SAFETY: 在所属 MTA 线程调用 `SetVolume`。
                    unsafe {
                        let _ = p.engine.SetVolume(volume.clamp(0., 1.));
                    }
                }
            }
            MediaCommandKind::SetMuted { muted } => {
                if let Some(p) = self.player_mut(node, generation) {
                    // SAFETY: 在所属 MTA 线程调用 `SetMuted`。
                    unsafe {
                        let _ = p.engine.SetMuted(muted);
                    }
                }
            }
            MediaCommandKind::SetPlaybackRate { rate } => {
                if rate.is_finite()
                    && rate > 0.
                    && let Some(p) = self.player_mut(node, generation)
                {
                    // SAFETY: 在所属 MTA 线程调用 `SetPlaybackRate`。
                    unsafe {
                        let _ = p.engine.SetPlaybackRate(rate);
                    }
                }
            }
            MediaCommandKind::SetLoop { .. } => {
                // `loop` 由 `verve-dom` 在收到 `MediaUpdate::Ended` 时统一驱动 `Seek(0) + Play`。
            }
            MediaCommandKind::Dispose => {
                if let Some(old) = self.players.remove(&node) {
                    old.shutdown();
                }
                self.bridge.remove_frame(node);
                crate::allocator::purge();
            }
            other => self.handle_mse_command(node, generation, req, other),
        }
    }

    fn player_mut(&mut self, node: NodeId, generation: u64) -> Option<&mut PlayerEntry> {
        self.players
            .get_mut(&node)
            .filter(|p| p.generation == generation)
    }

    fn handle_load(
        &mut self,
        node: NodeId,
        generation: u64,
        src: &str,
        settings: MediaSettings,
        source: Option<MediaByteSource>,
    ) {
        if let Some(old) = self.players.remove(&node) {
            old.shutdown();
        }
        self.bridge.remove_frame(node);
        let Some(source) = source else {
            self.bridge.push_update(
                node,
                generation,
                MediaUpdate::Error {
                    code: 4,
                    message: "missing media byte source".into(),
                },
            );
            return;
        };
        let url_hint = virtual_url_hint(src, source.meta().content_type.as_deref());
        match self.create_player(node, generation, &url_hint, settings, source) {
            Ok(entry) => {
                self.players.insert(node, entry);
            }
            Err(err) => {
                self.bridge.push_update(
                    node,
                    generation,
                    MediaUpdate::Error {
                        code: 4,
                        message: format!("Media Foundation load failed: {err}"),
                    },
                );
            }
        }
    }

    fn create_player(
        &self,
        node: NodeId,
        generation: u64,
        url_hint: &str,
        settings: MediaSettings,
        source: MediaByteSource,
    ) -> WinResult<PlayerEntry> {
        let attrs = self.mf.create_attributes(4)?;
        let notify: IMFMediaEngineNotify = EngineNotify {
            node,
            generation,
            tx: self.tx_self.clone(),
        }
        .into();
        // SAFETY: 为 `IMFMediaEngineClassFactory::CreateInstance` 配置回调、DXGI 管理器与 BGRA 输出格式。
        unsafe {
            attrs.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
            attrs.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &self.gpu().dxgi_manager)?;
            attrs.SetUINT32(
                &MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT,
                DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32,
            )?;
        }
        // SAFETY: `dwflags = 0` 创建 Frame-Server 模式的 `IMFMediaEngine`。
        let engine = unsafe { self.factory.CreateInstance(0, &attrs)? };
        let setup = (|| -> WinResult<IMFMediaEngineEx> {
            let engine_ex: IMFMediaEngineEx = engine.cast()?;
            apply_settings(&engine, settings);
            let stream = ManagedByteStream::create(Arc::clone(&self.mf), source.clone(), url_hint)?;
            let bstr_url = BSTR::from(url_hint);
            // SAFETY: 仅通过自定义 `IMFByteStream` 供源，严禁使用 `SetSource` 让 MF 自行联网。
            unsafe {
                engine_ex.SetSourceFromByteStream(&stream, &bstr_url)?;
            }
            Ok(engine_ex)
        })();
        let engine_ex = match setup {
            Ok(ex) => ex,
            Err(err) => {
                source.cancel();
                // SAFETY: `CreateInstance` 成功后若后续配置或供源失败，显式关闭释放引擎与回调。
                unsafe {
                    let _ = engine.Shutdown();
                }
                return Err(err);
            }
        };
        Ok(PlayerEntry {
            generation,
            engine,
            _engine_ex: engine_ex,
            source: Some(source),
            mse: None,
            grabber: FrameGrabber::default(),
            width: 0,
            height: 0,
            has_video: false,
            playing: false,
            paused_for_hidden: false,
            metadata_sent: false,
            mf_ready: false,
            frame_ready_sent: false,
            last_pts: None,
            last_pushed_time: None,
            last_time_push: Instant::now(),
            pending_play: None,
            pending_pause: None,
            pending_seek: None,
        })
    }

    fn handle_load_mse(
        &mut self,
        node: NodeId,
        generation: u64,
        source_id: u32,
        settings: MediaSettings,
    ) {
        if let Some(old) = self.players.remove(&node) {
            old.shutdown();
        }
        self.bridge.remove_frame(node);
        match self.create_mse_player(node, generation, source_id, settings) {
            Ok(entry) => {
                self.players.insert(node, entry);
            }
            Err(err) => {
                self.bridge.push_update(
                    node,
                    generation,
                    MediaUpdate::Error {
                        code: 4,
                        message: format!("Media Foundation MSE load failed: {err}"),
                    },
                );
            }
        }
    }

    fn create_mse_player(
        &self,
        node: NodeId,
        generation: u64,
        source_id: u32,
        settings: MediaSettings,
    ) -> WinResult<PlayerEntry> {
        let session = MseSession::new(source_id);
        let extension = MseMediaEngineExtension::create(Arc::clone(&self.mf), Arc::clone(&session));
        let attrs = self.mf.create_attributes(5)?;
        let notify: IMFMediaEngineNotify = EngineNotify {
            node,
            generation,
            tx: self.tx_self.clone(),
        }
        .into();
        // SAFETY: 为 MSE 播放器注册自定义 `MF_MEDIA_ENGINE_EXTENSION` 与 DXGI / BGRA 渲染参数。
        unsafe {
            attrs.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
            attrs.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &self.gpu().dxgi_manager)?;
            attrs.SetUnknown(&MF_MEDIA_ENGINE_EXTENSION, &extension)?;
            attrs.SetUINT32(
                &MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT,
                DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32,
            )?;
        }
        // SAFETY: 创建 Frame-Server 模式 `IMFMediaEngine` 并以虚拟 `verve-mse://` 协议触发扩展拦截。
        let engine = unsafe { self.factory.CreateInstance(0, &attrs)? };
        let setup = (|| -> WinResult<IMFMediaEngineEx> {
            let engine_ex: IMFMediaEngineEx = engine.cast()?;
            apply_settings(&engine, settings);
            let mse_url = BSTR::from(format!("{MSE_URL_PREFIX}{source_id}"));
            // SAFETY: 该虚拟协议仅被 `MseMediaEngineExtension::BeginCreateObject` 拦截，绝不触网。
            unsafe {
                engine.SetSource(&mse_url)?;
            }
            Ok(engine_ex)
        })();
        let engine_ex = match setup {
            Ok(ex) => ex,
            Err(err) => {
                session.shutdown();
                // SAFETY: `CreateInstance` 成功后若 MSE 供源失败，显式关闭释放引擎与扩展回调。
                unsafe {
                    let _ = engine.Shutdown();
                }
                return Err(err);
            }
        };
        Ok(PlayerEntry {
            generation,
            engine,
            _engine_ex: engine_ex,
            source: None,
            mse: Some(session),
            grabber: FrameGrabber::default(),
            width: 0,
            height: 0,
            has_video: false,
            playing: false,
            paused_for_hidden: false,
            metadata_sent: false,
            mf_ready: false,
            frame_ready_sent: false,
            last_pts: None,
            last_pushed_time: None,
            last_time_push: Instant::now(),
            pending_play: None,
            pending_pause: None,
            pending_seek: None,
        })
    }

    fn mse_session(&self, node: NodeId, generation: u64) -> Option<Arc<MseSession>> {
        self.players
            .get(&node)
            .filter(|p| p.generation == generation)
            .and_then(|p| p.mse.clone())
    }

    fn handle_mse_command(
        &mut self,
        node: NodeId,
        generation: u64,
        request_id: u64,
        kind: MediaCommandKind,
    ) {
        match kind {
            MediaCommandKind::LoadMse {
                source_id,
                settings,
            } => self.handle_load_mse(node, generation, source_id, settings),
            MediaCommandKind::MseAddSourceBuffer {
                buffer_id, mime, ..
            } => {
                if let Some(session) = self.mse_session(node, generation) {
                    session.add_source_buffer(buffer_id, &mime);
                }
            }
            MediaCommandKind::MseRemoveSourceBuffer { buffer_id, .. } => {
                if let Some(session) = self.mse_session(node, generation) {
                    session.remove_source_buffer(buffer_id);
                }
            }
            MediaCommandKind::MseAbort { buffer_id, .. } => {
                if let Some(session) = self.mse_session(node, generation) {
                    session.abort(buffer_id);
                }
            }
            MediaCommandKind::MseChangeType {
                buffer_id, mime, ..
            } => {
                if let Some(session) = self.mse_session(node, generation) {
                    session.change_type(buffer_id, &mime);
                }
            }
            MediaCommandKind::MseSetDuration { duration, .. } => {
                if let Some(session) = self.mse_session(node, generation) {
                    session.set_duration(duration);
                }
            }
            MediaCommandKind::MseEndOfStream { error, .. } => {
                if let Some(session) = self.mse_session(node, generation) {
                    session.end_of_stream(error);
                    self.maybe_emit_mse_frame_ready(node, generation);
                }
            }
            MediaCommandKind::MseAppendBuffer {
                source_id,
                buffer_id,
                mode,
                timestamp_offset,
                append_window_start,
                append_window_end,
                data,
            } => self.handle_mse_append(
                node,
                generation,
                &crate::media::mse::MseAppendRequest {
                    request_id,
                    source_id,
                    buffer_id,
                    mode,
                    timestamp_offset,
                    append_window_start,
                    append_window_end,
                    data: &data,
                },
            ),
            MediaCommandKind::MseRemoveRange {
                source_id,
                buffer_id,
                start,
                end,
            } => self.handle_mse_remove(
                node,
                generation,
                &crate::media::mse::MseRemoveRequest {
                    request_id,
                    source_id,
                    buffer_id,
                    start,
                    end,
                },
            ),
            _ => {}
        }
    }

    fn handle_mse_append(
        &mut self,
        node: NodeId,
        generation: u64,
        req: &crate::media::mse::MseAppendRequest<'_>,
    ) {
        let Some(session) = self.mse_session(node, generation) else {
            return;
        };
        let update = session.apply_append(req);
        self.bridge.push_update(node, generation, update);
        self.maybe_emit_mse_frame_ready(node, generation);
    }

    fn maybe_emit_mse_frame_ready(&mut self, node: NodeId, generation: u64) {
        let Some(player) = self
            .players
            .get_mut(&node)
            .filter(|p| p.generation == generation)
        else {
            return;
        };
        if !player.metadata_sent || !player.mf_ready || player.frame_ready_sent {
            return;
        }
        let playable = player.mse.as_ref().is_none_or(|s| s.has_playable_buffer());
        if !playable {
            return;
        }
        if player.has_video && !self.hidden {
            self.frame_seq += 1;
            let seq = self.frame_seq;
            let gpu = self
                .shared_gpu
                .as_ref()
                .expect("SharedD3d11Media alive while EngineWorker runs");
            try_grab_frame(node, player, gpu, seq, &self.bridge, true);
        }
        player.frame_ready_sent = true;
        self.bridge
            .push_update(node, generation, MediaUpdate::FrameReady);
    }

    fn handle_mse_remove(
        &mut self,
        node: NodeId,
        generation: u64,
        req: &crate::media::mse::MseRemoveRequest,
    ) {
        if let Some(session) = self.mse_session(node, generation)
            && let Some(update) = session.apply_remove(req)
        {
            self.bridge.push_update(node, generation, update);
        }
    }

    fn handle_play(&mut self, node: NodeId, generation: u64, request_id: u64) {
        let Some(player) = self
            .players
            .get_mut(&node)
            .filter(|p| p.generation == generation)
        else {
            return;
        };
        player.paused_for_hidden = false;
        player.pending_play = Some(request_id);
        // SAFETY: 在所属 MTA 线程调用 `Play`。
        if let Err(err) = unsafe { player.engine.Play() } {
            player.pending_play = None;
            self.bridge.push_update(
                node,
                generation,
                MediaUpdate::CommandFailed {
                    request_id,
                    message: format!("Play failed: {err}"),
                },
            );
        }
    }

    fn handle_pause(&mut self, node: NodeId, generation: u64, request_id: u64) {
        let Some(player) = self.player_mut(node, generation) else {
            return;
        };
        player.playing = false;
        player.paused_for_hidden = false;
        player.pending_play = None;
        player.pending_pause = Some(request_id);
        // SAFETY: 在所属 MTA 线程调用 `Pause`。
        unsafe {
            let _ = player.engine.Pause();
        }
    }

    fn handle_seek(&mut self, node: NodeId, generation: u64, request_id: u64, time: f64) {
        let Some(player) = self.player_mut(node, generation) else {
            return;
        };
        player.pending_seek = Some(request_id);
        // SAFETY: 在所属 MTA 线程调用 `SetCurrentTime`。
        if let Err(err) = unsafe { player.engine.SetCurrentTime(time) } {
            player.pending_seek = None;
            self.bridge.push_update(
                node,
                generation,
                MediaUpdate::CommandFailed {
                    request_id,
                    message: format!("Seek failed: {err}"),
                },
            );
        }
    }

    fn handle_mf_event(
        &mut self,
        node: NodeId,
        generation: u64,
        event: u32,
        param1: usize,
        _param2: u32,
    ) {
        let ev = MF_MEDIA_ENGINE_EVENT(event as i32);
        let Some(player) = self
            .players
            .get_mut(&node)
            .filter(|p| p.generation == generation)
        else {
            return;
        };
        match ev {
            MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA
            | MF_MEDIA_ENGINE_EVENT_FORMATCHANGE
            | MF_MEDIA_ENGINE_EVENT_DURATIONCHANGE => {
                emit_metadata(node, generation, player, &self.bridge);
                if player.mse.is_none() {
                    emit_buffered(node, generation, &player.engine, &self.bridge);
                }
            }
            MF_MEDIA_ENGINE_EVENT_LOADEDDATA
            | MF_MEDIA_ENGINE_EVENT_FIRSTFRAMEREADY
            | MF_MEDIA_ENGINE_EVENT_CANPLAY
            | MF_MEDIA_ENGINE_EVENT_CANPLAYTHROUGH => {
                self.handle_ready_event(node, generation);
            }
            MF_MEDIA_ENGINE_EVENT_PLAYING => {
                player.playing = true;
                player.last_time_push = Instant::now();
                let req = player.pending_play.take().unwrap_or(0);
                self.bridge
                    .push_update(node, generation, MediaUpdate::Playing { request_id: req });
            }
            MF_MEDIA_ENGINE_EVENT_PAUSE => {
                player.playing = false;
                if !player.paused_for_hidden {
                    let req = player.pending_pause.take().unwrap_or(0);
                    self.bridge.push_update(
                        node,
                        generation,
                        MediaUpdate::Paused { request_id: req },
                    );
                }
            }
            MF_MEDIA_ENGINE_EVENT_TIMEUPDATE => emit_time(node, generation, player, &self.bridge),
            MF_MEDIA_ENGINE_EVENT_SEEKED => self.handle_seeked_event(node, generation),
            MF_MEDIA_ENGINE_EVENT_ENDED => {
                player.playing = false;
                self.bridge
                    .push_update(node, generation, MediaUpdate::Ended);
            }
            MF_MEDIA_ENGINE_EVENT_PROGRESS | MF_MEDIA_ENGINE_EVENT_DOWNLOADCOMPLETE
                if player.mse.is_none() =>
            {
                emit_buffered(node, generation, &player.engine, &self.bridge);
            }
            MF_MEDIA_ENGINE_EVENT_ERROR => {
                player.playing = false;
                player.pending_play = None;
                let code = map_mf_error(param1 as i32, &player.engine);
                self.bridge.push_update(
                    node,
                    generation,
                    MediaUpdate::Error {
                        code,
                        message: format!("Media Foundation error code {code}"),
                    },
                );
            }
            _ => {}
        }
    }

    fn handle_ready_event(&mut self, node: NodeId, generation: u64) {
        let Some(player) = self
            .players
            .get_mut(&node)
            .filter(|p| p.generation == generation)
        else {
            return;
        };
        player.mf_ready = true;
        if !player.metadata_sent {
            emit_metadata(node, generation, player, &self.bridge);
        }
        if player.mse.is_none() {
            emit_buffered(node, generation, &player.engine, &self.bridge);
        }
        // MSE 模式下仅当真正存在可播放媒体样本时才进入 readyState >= 2/3，
        // 避免仅追加 init segment (moov) 时 MF 过早触发 CANPLAY 导致播放器空缓冲起播黑屏。
        let playable = player.mse.as_ref().is_none_or(|s| s.has_playable_buffer());
        if !playable {
            return;
        }
        if player.has_video && !self.hidden {
            self.frame_seq += 1;
            let seq = self.frame_seq;
            let gpu = self
                .shared_gpu
                .as_ref()
                .expect("SharedD3d11Media alive while EngineWorker runs");
            try_grab_frame(node, player, gpu, seq, &self.bridge, true);
        }
        if !player.frame_ready_sent {
            player.frame_ready_sent = true;
            self.bridge
                .push_update(node, generation, MediaUpdate::FrameReady);
        }
    }

    fn handle_seeked_event(&mut self, node: NodeId, generation: u64) {
        let Some(player) = self
            .players
            .get_mut(&node)
            .filter(|p| p.generation == generation)
        else {
            return;
        };
        // SAFETY: `GetCurrentTime` 在本线程有效 `IMFMediaEngine` 上调用。
        let current_time = unsafe { player.engine.GetCurrentTime() };
        if player.has_video && !self.hidden {
            self.frame_seq += 1;
            let seq = self.frame_seq;
            let gpu = self
                .shared_gpu
                .as_ref()
                .expect("SharedD3d11Media alive while EngineWorker runs");
            try_grab_frame(node, player, gpu, seq, &self.bridge, true);
        }
        let req = player.pending_seek.take().unwrap_or(0);
        player.last_pushed_time = Some(current_time);
        self.bridge.push_update(
            node,
            generation,
            MediaUpdate::Seeked {
                request_id: req,
                current_time,
            },
        );
    }

    fn pump_playback(&mut self) {
        let now = Instant::now();
        let gpu = self
            .shared_gpu
            .as_ref()
            .expect("SharedD3d11Media alive while EngineWorker runs");
        for (&node, player) in &mut self.players {
            if player.has_video && !self.hidden && player.width > 0 && player.height > 0 {
                self.frame_seq += 1;
                let seq = self.frame_seq;
                let grabbed = try_grab_frame(node, player, gpu, seq, &self.bridge, false);
                if grabbed && player.metadata_sent && !player.frame_ready_sent {
                    let playable = player.mse.as_ref().is_none_or(|s| s.has_playable_buffer());
                    if playable {
                        player.frame_ready_sent = true;
                        self.bridge
                            .push_update(node, player.generation, MediaUpdate::FrameReady);
                    }
                }
            }
            if player.playing && now.duration_since(player.last_time_push) >= TIME_PUSH_INTERVAL {
                // SAFETY: 读取当前播放进度。
                let current_time = unsafe { player.engine.GetCurrentTime() };
                if current_time.is_finite() {
                    player.last_time_push = now;
                    if let Some(session) = &player.mse {
                        session.set_playback_time(current_time);
                    }
                    let moved = player
                        .last_pushed_time
                        .is_none_or(|prev| (current_time - prev).abs() >= 1e-4);
                    if moved {
                        player.last_pushed_time = Some(current_time);
                        self.bridge.push_update(
                            node,
                            player.generation,
                            MediaUpdate::Time { current_time },
                        );
                    }
                }
            }
        }
    }
}

fn emit_time(node: NodeId, generation: u64, player: &mut PlayerEntry, bridge: &SharedBridge) {
    // SAFETY: `GetCurrentTime` 在本线程有效 `IMFMediaEngine` 上调用。
    let current_time = unsafe { player.engine.GetCurrentTime() };
    if current_time.is_finite() {
        player.last_time_push = Instant::now();
        if let Some(session) = &player.mse {
            session.set_playback_time(current_time);
        }
        let moved = player
            .last_pushed_time
            .is_none_or(|prev| (current_time - prev).abs() >= 1e-4);
        if moved {
            player.last_pushed_time = Some(current_time);
            bridge.push_update(node, generation, MediaUpdate::Time { current_time });
        }
    }
}

fn apply_settings(engine: &IMFMediaEngine, settings: MediaSettings) {
    // SAFETY: 在创建该 `IMFMediaEngine` 的 MTA 线程调用常规播放参数 setter。
    unsafe {
        let _ = engine.SetVolume(settings.volume.clamp(0., 1.));
        let _ = engine.SetMuted(settings.muted);
        if settings.playback_rate.is_finite() && settings.playback_rate > 0. {
            let _ = engine.SetPlaybackRate(settings.playback_rate);
        }
    }
}

fn emit_metadata(node: NodeId, generation: u64, player: &mut PlayerEntry, bridge: &SharedBridge) {
    // SAFETY: 在所属 MTA 线程查询元数据属性。
    let (mf_duration, has_video, width, height, mf_seekable) = unsafe {
        let duration = player.engine.GetDuration();
        let has_video = player.engine.HasVideo().as_bool();
        let (mut w, mut h) = (0u32, 0u32);
        if has_video {
            let _ = player.engine.GetNativeVideoSize(Some(&mut w), Some(&mut h));
        }
        let seekable = player.engine.GetSeekable().is_ok_and(|r| r.GetLength() > 0);
        (duration, has_video, w, h, seekable)
    };
    let duration = player
        .mse
        .as_ref()
        .and_then(|s| s.effective_duration())
        .filter(|d| d.is_finite() && *d > 0.0)
        .unwrap_or(if mf_duration.is_nan() {
            0.
        } else {
            mf_duration
        });
    let seekable = mf_seekable || player.mse.is_some();
    player.has_video = has_video && width > 0 && height > 0;
    player.width = width;
    player.height = height;
    player.metadata_sent = true;
    bridge.push_update(
        node,
        generation,
        MediaUpdate::Metadata {
            duration,
            width,
            height,
            seekable,
        },
    );
}

fn emit_buffered(node: NodeId, generation: u64, engine: &IMFMediaEngine, bridge: &SharedBridge) {
    // SAFETY: 查询 `GetBuffered()` 并读取区间端点。
    let ranges = unsafe {
        let Ok(tr) = engine.GetBuffered() else {
            return;
        };
        let len = tr.GetLength();
        let mut out = Vec::with_capacity(len as usize);
        for i in 0..len {
            if let (Ok(s), Ok(e)) = (tr.GetStart(i), tr.GetEnd(i))
                && s.is_finite()
                && e.is_finite()
                && e >= s
            {
                out.push((s, e));
            }
        }
        out
    };
    if !ranges.is_empty() {
        bridge.push_update(node, generation, MediaUpdate::Buffered { ranges });
    }
}

fn try_grab_frame(
    node: NodeId,
    player: &mut PlayerEntry,
    gpu: &SharedD3d11Media,
    seq: u64,
    bridge: &SharedBridge,
    force: bool,
) -> bool {
    if player.width == 0 || player.height == 0 {
        return false;
    }
    let mut pts = -1i64;
    // SAFETY: 直接调用 `IMFMediaEngine::OnVideoStreamTick` 虚表方法，严格区分 `S_OK` 与 `S_FALSE`。
    // `windows` crate 的高层封装会将 `S_FALSE` 也映射为 `Ok`，但 MF Frame-Server 约定仅当
    // 返回 `S_OK` 且 `pts >= 0` 时才有可转出的真实解码帧；`S_FALSE` 期间转出只会涂出黑帧。
    let hr = unsafe {
        (Interface::vtable(&player.engine).OnVideoStreamTick)(player.engine.as_raw(), &mut pts)
    };
    let should_grab = if hr == S_OK && pts >= 0 && (force || player.last_pts != Some(pts)) {
        player.last_pts = Some(pts);
        true
    } else {
        false
    };
    if !should_grab {
        return false;
    }
    let (grab_w, grab_h) = crate::media::target_video_grab_size(
        player.width,
        player.height,
        bridge.live_frames.display_size(node),
    );
    if let Some(frame) = player.grabber.grab(
        &gpu.device,
        &gpu.ctx,
        &gpu.ctx_lock,
        &player.engine,
        grab_w,
        grab_h,
        seq,
    ) {
        bridge.set_frame(node, frame);
        return true;
    }
    false
}

fn map_mf_error(param1: i32, engine: &IMFMediaEngine) -> u16 {
    let raw = if param1 > 0 {
        MF_MEDIA_ENGINE_ERR(param1)
    } else {
        // SAFETY: 读取 `IMFMediaError::GetErrorCode`。
        unsafe {
            engine
                .GetError()
                .map_or(MF_MEDIA_ENGINE_ERR_SRC_NOT_SUPPORTED, |e| {
                    MF_MEDIA_ENGINE_ERR(i32::from(e.GetErrorCode()))
                })
        }
    };
    match raw {
        MF_MEDIA_ENGINE_ERR_ABORTED => 1,
        MF_MEDIA_ENGINE_ERR_NETWORK => 2,
        MF_MEDIA_ENGINE_ERR_DECODE => 3,
        _ => 4,
    }
}

/// 判断当前播放器状态是否需要维持 8ms 视频帧轮询（覆盖开播 `pending_play`、寻址
/// `pending_seek` 及首帧尚未就绪阶段，避免起播后前两帧睡死等待外部事件）。
pub(super) fn should_poll_video_tick(
    playing: bool,
    pending_play: bool,
    pending_seek: bool,
    metadata_sent: bool,
    frame_ready_sent: bool,
    has_video: bool,
    hidden: bool,
) -> bool {
    let need_video_tick =
        playing || pending_play || pending_seek || (metadata_sent && !frame_ready_sent);
    need_video_tick && has_video && !hidden
}

/// 构造绝不可联网的虚拟 URL 提示（仅保留容器扩展名供 Media Foundation 辅助识别）。
pub(crate) fn virtual_url_hint(src: &str, content_type: Option<&str>) -> String {
    let ext = ext_from_url(src).or_else(|| content_type.and_then(ext_from_mime));
    match ext {
        Some(ext) => format!("verve-stream://local/media.{ext}"),
        None => "verve-stream://local/media.bin".to_owned(),
    }
}

fn ext_from_url(url: &str) -> Option<&'static str> {
    if url.starts_with("data:") || url.starts_with("blob:") {
        return None;
    }
    let clean = url.split(['?', '#']).next().unwrap_or(url);
    let (_, ext) = clean.rsplit_once('.')?;
    match ext.to_ascii_lowercase().as_str() {
        "mp4" | "m4v" => Some("mp4"),
        "m4a" => Some("m4a"),
        "mp3" => Some("mp3"),
        "wav" => Some("wav"),
        "webm" => Some("webm"),
        "ogg" | "oga" | "ogv" => Some("ogg"),
        "aac" => Some("aac"),
        "flac" => Some("flac"),
        "mov" => Some("mov"),
        "mkv" => Some("mkv"),
        _ => None,
    }
}

fn ext_from_mime(mime: &str) -> Option<&'static str> {
    let essence = mime.split(';').next().unwrap_or(mime).trim();
    match essence.to_ascii_lowercase().as_str() {
        "video/mp4" => Some("mp4"),
        "audio/mp4" | "audio/x-m4a" => Some("m4a"),
        "audio/mpeg" | "audio/mp3" => Some("mp3"),
        "audio/wav" | "audio/x-wav" | "audio/wave" => Some("wav"),
        "video/webm" | "audio/webm" => Some("webm"),
        "audio/ogg" | "video/ogg" => Some("ogg"),
        "audio/aac" => Some("aac"),
        "audio/flac" => Some("flac"),
        "video/quicktime" => Some("mov"),
        _ => None,
    }
}

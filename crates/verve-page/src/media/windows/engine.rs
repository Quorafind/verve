//! Media Foundation 单管理线程与 `IMFMediaEngineEx` 生命周期驱动。
//!
//! 所有 COM 对象（`IMFMediaEngineEx`、`IMFDXGIDeviceManager`、`ID3D11Device`）均在专属 MTA 线程
//! 创建与销毁；`IMFMediaEngineNotify::EventNotify` 回调仅做无锁 channel 投递，杜绝与 MF
//! 内部工作线程死锁。

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use verve_dom::{MediaCommand, MediaCommandKind, MediaSettings, MediaUpdate, NodeId};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Multithread};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Media::MediaFoundation::{
    CLSID_MFMediaEngineClassFactory, IMFDXGIDeviceManager, IMFMediaEngine,
    IMFMediaEngineClassFactory, IMFMediaEngineEx, IMFMediaEngineNotify, IMFMediaEngineNotify_Impl,
    MF_MEDIA_ENGINE_CALLBACK, MF_MEDIA_ENGINE_DXGI_MANAGER, MF_MEDIA_ENGINE_ERR,
    MF_MEDIA_ENGINE_ERR_ABORTED, MF_MEDIA_ENGINE_ERR_DECODE, MF_MEDIA_ENGINE_ERR_NETWORK,
    MF_MEDIA_ENGINE_ERR_SRC_NOT_SUPPORTED, MF_MEDIA_ENGINE_EVENT, MF_MEDIA_ENGINE_EVENT_CANPLAY,
    MF_MEDIA_ENGINE_EVENT_CANPLAYTHROUGH, MF_MEDIA_ENGINE_EVENT_DOWNLOADCOMPLETE,
    MF_MEDIA_ENGINE_EVENT_ENDED, MF_MEDIA_ENGINE_EVENT_ERROR,
    MF_MEDIA_ENGINE_EVENT_FIRSTFRAMEREADY, MF_MEDIA_ENGINE_EVENT_LOADEDDATA,
    MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA, MF_MEDIA_ENGINE_EVENT_PAUSE,
    MF_MEDIA_ENGINE_EVENT_PLAYING, MF_MEDIA_ENGINE_EVENT_PROGRESS, MF_MEDIA_ENGINE_EVENT_SEEKED,
    MF_MEDIA_ENGINE_EVENT_TIMEUPDATE, MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT, MF_VERSION,
    MFSTARTUP_NOSOCKET,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::core::{BSTR, Interface, Result as WinResult, implement};

use super::byte_stream::ManagedByteStream;
use super::frame::FrameGrabber;
use super::loader::MfLibrary;
use crate::media::{MediaByteSource, VideoFrame, VideoFrameTable};

const VIDEO_TICK_INTERVAL: Duration = Duration::from_millis(16);
const AUDIO_TICK_INTERVAL: Duration = Duration::from_millis(100);
const TIME_PUSH_INTERVAL: Duration = Duration::from_millis(200);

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

/// 跨线程共享状态（页面线程轮询更新/读取视频帧，后台引擎线程写入并唤醒页面线程）。
pub(crate) struct SharedBridge {
    pub(crate) updates: Mutex<Vec<(NodeId, u64, MediaUpdate)>>,
    pub(crate) frames: RwLock<HashMap<NodeId, Arc<VideoFrame>>>,
    pub(crate) waker: Mutex<Option<verve::Waker>>,
}

impl SharedBridge {
    pub(crate) fn new() -> Self {
        Self {
            updates: Mutex::new(Vec::new()),
            frames: RwLock::new(HashMap::new()),
            waker: Mutex::new(None),
        }
    }

    pub(crate) fn push_update(&self, node: NodeId, generation: u64, update: MediaUpdate) {
        self.updates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((node, generation, update));
        self.wake();
    }

    pub(crate) fn set_frame(&self, node: NodeId, frame: Arc<VideoFrame>) {
        self.frames
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(node, frame);
        self.wake();
    }

    pub(crate) fn remove_frame(&self, node: NodeId) {
        if self
            .frames
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&node)
            .is_some()
        {
            self.wake();
        }
    }

    pub(crate) fn snapshot_frames(&self) -> VideoFrameTable {
        let guard = self.frames.read().unwrap_or_else(|e| e.into_inner());
        VideoFrameTable::new(guard.clone())
    }

    pub(crate) fn frame_of(&self, node: NodeId) -> Option<Arc<VideoFrame>> {
        self.frames
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&node)
            .cloned()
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
    source: MediaByteSource,
    grabber: FrameGrabber,
    width: u32,
    height: u32,
    has_video: bool,
    playing: bool,
    metadata_sent: bool,
    frame_ready_sent: bool,
    last_pts: Option<i64>,
    last_time_push: Instant,
    pending_play: Option<u64>,
    pending_pause: Option<u64>,
    pending_seek: Option<u64>,
}

impl PlayerEntry {
    fn shutdown(self) {
        self.source.cancel();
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
) {
    // SAFETY: 在专属后台线程初始化 COM MTA；退出前成对调用 `CoUninitialize`。
    let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let com_inited = com_hr.is_ok();
    if mf.startup(MF_VERSION, MFSTARTUP_NOSOCKET).is_err() {
        drain_with_error(&rx, &bridge, "Media Foundation startup failed");
        if com_inited {
            // SAFETY: 与上面的 `CoInitializeEx` 成对释放。
            unsafe { CoUninitialize() };
        }
        return;
    }

    match EngineWorker::new(Arc::clone(&mf), tx_self, Arc::clone(&bridge)) {
        Ok(mut worker) => worker.run_loop(&rx),
        Err(err) => drain_with_error(
            &rx,
            &bridge,
            &format!("Media Foundation init failed: {err}"),
        ),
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
                if matches!(cmd.kind, MediaCommandKind::Load { .. }) {
                    bridge.push_update(
                        cmd.node,
                        cmd.generation,
                        MediaUpdate::Error {
                            code: 4,
                            message: msg.to_owned(),
                        },
                    );
                }
            }
            WorkerMsg::Shutdown => break,
            _ => {}
        }
    }
}

struct EngineWorker {
    mf: Arc<MfLibrary>,
    device: ID3D11Device,
    ctx: ID3D11DeviceContext,
    dxgi_manager: IMFDXGIDeviceManager,
    factory: IMFMediaEngineClassFactory,
    tx_self: Sender<WorkerMsg>,
    bridge: Arc<SharedBridge>,
    players: HashMap<NodeId, PlayerEntry>,
    hidden: bool,
    frame_seq: u64,
}

impl EngineWorker {
    fn new(
        mf: Arc<MfLibrary>,
        tx_self: Sender<WorkerMsg>,
        bridge: Arc<SharedBridge>,
    ) -> WinResult<Self> {
        let (device, ctx) = mf.create_d3d11_device()?;
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            // SAFETY: 开启 D3D11 多线程保护，供 MF 内部硬件解码线程并发安全访问设备。
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }
        let (reset_token, dxgi_manager) = mf.create_dxgi_device_manager()?;
        // SAFETY: 将本线程创建的 D3D11 设备绑定到 `IMFDXGIDeviceManager`。
        unsafe {
            dxgi_manager.ResetDevice(&device, reset_token)?;
        }
        // SAFETY: COM 已在本线程以 MTA 模式初始化。
        let factory: IMFMediaEngineClassFactory = unsafe {
            CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)
        }?;
        Ok(Self {
            mf,
            device,
            ctx,
            dxgi_manager,
            factory,
            tx_self,
            bridge,
            players: HashMap::new(),
            hidden: false,
            frame_seq: 0,
        })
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
                        self.shutdown_all();
                        return;
                    }
                }
            }
            self.pump_playback();
        }
        self.shutdown_all();
    }

    fn poll_interval(&self) -> Option<Duration> {
        let mut any_audio_playing = false;
        for player in self.players.values() {
            if player.playing {
                if player.has_video && !self.hidden {
                    return Some(VIDEO_TICK_INTERVAL);
                }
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
                if was_hidden && !hidden {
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
            }
            MediaCommandKind::LoadMse { .. }
            | MediaCommandKind::MseAddSourceBuffer { .. }
            | MediaCommandKind::MseRemoveSourceBuffer { .. }
            | MediaCommandKind::MseAppendBuffer { .. }
            | MediaCommandKind::MseAbort { .. }
            | MediaCommandKind::MseRemoveRange { .. }
            | MediaCommandKind::MseChangeType { .. }
            | MediaCommandKind::MseSetDuration { .. }
            | MediaCommandKind::MseEndOfStream { .. } => {}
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
            attrs.SetUnknown(&MF_MEDIA_ENGINE_DXGI_MANAGER, &self.dxgi_manager)?;
            attrs.SetUINT32(
                &MF_MEDIA_ENGINE_VIDEO_OUTPUT_FORMAT,
                DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32,
            )?;
        }
        // SAFETY: `dwflags = 0` 创建 Frame-Server 模式的 `IMFMediaEngine`。
        let engine = unsafe { self.factory.CreateInstance(0, &attrs)? };
        let engine_ex: IMFMediaEngineEx = engine.cast()?;
        apply_settings(&engine, settings);
        let stream = ManagedByteStream::create(Arc::clone(&self.mf), source.clone(), url_hint)?;
        let bstr_url = BSTR::from(url_hint);
        // SAFETY: 仅通过自定义 `IMFByteStream` 供源，严禁使用 `SetSource` 让 MF 自行联网。
        unsafe {
            engine_ex.SetSourceFromByteStream(&stream, &bstr_url)?;
        }
        Ok(PlayerEntry {
            generation,
            engine,
            _engine_ex: engine_ex,
            source,
            grabber: FrameGrabber::default(),
            width: 0,
            height: 0,
            has_video: false,
            playing: false,
            metadata_sent: false,
            frame_ready_sent: false,
            last_pts: None,
            last_time_push: Instant::now(),
            pending_play: None,
            pending_pause: None,
            pending_seek: None,
        })
    }

    fn handle_play(&mut self, node: NodeId, generation: u64, request_id: u64) {
        let Some(player) = self
            .players
            .get_mut(&node)
            .filter(|p| p.generation == generation)
        else {
            return;
        };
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
            MF_MEDIA_ENGINE_EVENT_LOADEDMETADATA => {
                emit_metadata(node, generation, player, &self.bridge);
                emit_buffered(node, generation, &player.engine, &self.bridge);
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
                let req = player.pending_pause.take().unwrap_or(0);
                self.bridge
                    .push_update(node, generation, MediaUpdate::Paused { request_id: req });
            }
            MF_MEDIA_ENGINE_EVENT_TIMEUPDATE => emit_time(node, generation, player, &self.bridge),
            MF_MEDIA_ENGINE_EVENT_SEEKED => self.handle_seeked_event(node, generation),
            MF_MEDIA_ENGINE_EVENT_ENDED => {
                player.playing = false;
                self.bridge
                    .push_update(node, generation, MediaUpdate::Ended);
            }
            MF_MEDIA_ENGINE_EVENT_PROGRESS | MF_MEDIA_ENGINE_EVENT_DOWNLOADCOMPLETE => {
                emit_buffered(node, generation, &player.engine, &self.bridge);
            }
            MF_MEDIA_ENGINE_EVENT_ERROR => {
                player.playing = false;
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
        if !player.metadata_sent {
            emit_metadata(node, generation, player, &self.bridge);
        }
        emit_buffered(node, generation, &player.engine, &self.bridge);
        if player.has_video && !self.hidden {
            self.frame_seq += 1;
            let seq = self.frame_seq;
            try_grab_frame(
                node,
                player,
                &self.device,
                &self.ctx,
                seq,
                &self.bridge,
                true,
            );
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
            try_grab_frame(
                node,
                player,
                &self.device,
                &self.ctx,
                seq,
                &self.bridge,
                true,
            );
        }
        let req = player.pending_seek.take().unwrap_or(0);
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
        for (&node, player) in &mut self.players {
            if player.has_video && !self.hidden && player.width > 0 && player.height > 0 {
                self.frame_seq += 1;
                let seq = self.frame_seq;
                try_grab_frame(
                    node,
                    player,
                    &self.device,
                    &self.ctx,
                    seq,
                    &self.bridge,
                    false,
                );
            }
            if player.playing && now.duration_since(player.last_time_push) >= TIME_PUSH_INTERVAL {
                // SAFETY: 读取当前播放进度。
                let current_time = unsafe { player.engine.GetCurrentTime() };
                if current_time.is_finite() {
                    player.last_time_push = now;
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

fn emit_time(node: NodeId, generation: u64, player: &mut PlayerEntry, bridge: &SharedBridge) {
    // SAFETY: `GetCurrentTime` 在本线程有效 `IMFMediaEngine` 上调用。
    let current_time = unsafe { player.engine.GetCurrentTime() };
    if current_time.is_finite() {
        player.last_time_push = Instant::now();
        bridge.push_update(node, generation, MediaUpdate::Time { current_time });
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
    let (duration, has_video, width, height, seekable) = unsafe {
        let duration = player.engine.GetDuration();
        let has_video = player.engine.HasVideo().as_bool();
        let (mut w, mut h) = (0u32, 0u32);
        if has_video {
            let _ = player.engine.GetNativeVideoSize(Some(&mut w), Some(&mut h));
        }
        let seekable = player.engine.GetSeekable().is_ok_and(|r| r.GetLength() > 0);
        (duration, has_video, w, h, seekable)
    };
    player.has_video = has_video && width > 0 && height > 0;
    player.width = width;
    player.height = height;
    player.metadata_sent = true;
    bridge.push_update(
        node,
        generation,
        MediaUpdate::Metadata {
            duration: if duration.is_nan() { 0. } else { duration },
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
    device: &ID3D11Device,
    ctx: &ID3D11DeviceContext,
    seq: u64,
    bridge: &SharedBridge,
    force: bool,
) {
    if player.width == 0 || player.height == 0 {
        return;
    }
    // SAFETY: 询问 `IMFMediaEngine` 是否有待呈现的新视频帧 PTS。
    let tick_pts = unsafe { player.engine.OnVideoStreamTick() }.ok();
    let should_grab = match tick_pts {
        Some(pts) if pts >= 0 && (force || player.last_pts != Some(pts)) => {
            player.last_pts = Some(pts);
            true
        }
        _ => force,
    };
    if !should_grab {
        return;
    }
    if let Some(frame) = player.grabber.grab(
        device,
        ctx,
        &player.engine,
        player.width,
        player.height,
        seq,
    ) {
        bridge.set_frame(node, frame);
    }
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

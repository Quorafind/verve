//! Windows Media Foundation 自定义 MSE 媒体源三件套：
//! - [`MseMediaEngineExtension`] (`IMFMediaEngineExtension`)：拦截 `verve-mse://` 虚拟源并做双轨拓扑同步；
//! - [`MseMediaSource`] (`IMFMediaSource` + `IMFMediaEventGenerator`)：驱动多轨生命周期、Seek 与结束事件；
//! - [`MseMediaStream`] (`IMFMediaStream` + `IMFMediaEventGenerator`)：按需拉帧、欠载挂起唤醒与 ABR 格式切换。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, Weak};

use windows::Win32::Foundation::{E_INVALIDARG, E_NOTIMPL, E_POINTER, S_OK};
use windows::Win32::Media::MediaFoundation::{
    IMFAsyncCallback, IMFAsyncResult, IMFByteStream, IMFMediaEngineExtension,
    IMFMediaEngineExtension_Impl, IMFMediaEvent, IMFMediaEventGenerator,
    IMFMediaEventGenerator_Impl, IMFMediaEventQueue, IMFMediaSource, IMFMediaSource_Impl,
    IMFMediaStream, IMFMediaStream_Impl, IMFPresentationDescriptor, IMFStreamDescriptor,
    MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, MEEndOfPresentation, MEEndOfStream, MEMediaSample,
    MENewStream, MESourcePaused, MESourceSeeked, MESourceStarted, MESourceStopped,
    MEStreamFormatChanged, MEStreamPaused, MEStreamSeeked, MEStreamStarted, MEStreamStopped,
    MEUpdatedStream, MF_E_INVALIDREQUEST, MF_E_SHUTDOWN, MF_MEDIA_ENGINE_CANPLAY,
    MF_MEDIA_ENGINE_CANPLAY_NOT_SUPPORTED, MF_OBJECT_MEDIASOURCE, MF_OBJECT_TYPE, MF_PD_DURATION,
    MFMEDIASOURCE_CAN_PAUSE, MFMEDIASOURCE_CAN_SEEK,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
};
use windows::Win32::System::Variant::{VT_EMPTY, VT_I8};
use windows::core::{
    BOOL, BSTR, Error as WinError, GUID, HRESULT, IUnknown, OutRef, Ref, Result as WinResult,
    implement,
};

use super::loader::MfLibrary;
use super::mse_types::{build_media_type, build_mf_sample};
use crate::media::mse::types::secs_to_hns;
use crate::media::mse::{MseSession, SamplePull, StreamId};

/// MSE 虚拟 URL 前缀（仅由 [`MseMediaEngineExtension`] 内存拦截，绝不触碰网络栈）。
pub(crate) const MSE_URL_PREFIX: &str = "verve-mse://session/";

/// 将 Media Foundation MTA COM 对象包装为可跨线程传递的句柄。
struct SendCom<T>(T);

// SAFETY: 本模块所有 Media Foundation COM 对象均运行在 COM MTA 公寓下且支持自由线程调用。
unsafe impl<T> Send for SendCom<T> {}
// SAFETY: 同上，且所有内部状态访问均由 `Mutex` 串行保护。
unsafe impl<T> Sync for SendCom<T> {}

impl<T: Clone> Clone for SendCom<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

/// 构造 `VT_I8` 栈上 `PROPVARIANT`（用于 `MESourceStarted` / `MESourceSeeked` 等 100ns 时间戳事件）。
fn propvar_i64(val: i64) -> PROPVARIANT {
    PROPVARIANT {
        Anonymous: PROPVARIANT_0 {
            Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                vt: VT_I8,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: PROPVARIANT_0_0_0 { hVal: val },
            }),
        },
    }
}

/// 从 `IMFMediaSource::Start` 传入的 `PROPVARIANT` 中读取 100ns 起始时间（`VT_EMPTY` 返回 `None`）。
fn read_start_position(pv: *const PROPVARIANT) -> Option<i64> {
    if pv.is_null() {
        return None;
    }
    // SAFETY: `pv` 为 MF `Start` 传入的有效 `PROPVARIANT` 指针；仅在 `vt == VT_I8` 时读 `hVal`。
    unsafe {
        let inner = &(*pv).Anonymous.Anonymous;
        if inner.vt == VT_I8 {
            Some(inner.Anonymous.hVal)
        } else {
            None
        }
    }
}

// ─── 1. IMFMediaEngineExtension：双轨拓扑同步拦截器 ────────────────────────────────────────

struct PendingCreate {
    callback: SendCom<IMFAsyncCallback>,
    state: Option<SendCom<IUnknown>>,
}

struct ExtensionHub {
    mf: Arc<MfLibrary>,
    session: Arc<MseSession>,
    pending: Mutex<Option<PendingCreate>>,
    active_source: Mutex<Option<Weak<SourceCore>>>,
}

impl ExtensionHub {
    /// 每次 `MseSession` 状态变化（init 就绪、新样本到达、`endOfStream`、`shutdown`）时触发。
    fn on_session_change(self: &Arc<Self>) {
        self.try_complete_pending();
        let source = self
            .active_source
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(Weak::upgrade);
        if let Some(source) = source {
            source.pump_all_streams();
        }
    }

    fn try_complete_pending(&self) {
        let ready = self.session.is_topology_ready();
        let shutdown = self.session.is_shutdown();
        if !ready && !shutdown {
            return;
        }
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let Some(pending) = pending else {
            return;
        };
        let state_unk = pending.state.as_ref().map(|s| &s.0);
        if shutdown || !ready {
            if let Ok(res) = self
                .mf
                .create_async_result(None, Some(&pending.callback.0), state_unk)
            {
                // SAFETY: 通知 MF 对象创建因会话关闭而终止，防止 MediaEngine 永久挂起。
                unsafe {
                    let _ = res.SetStatus(MF_E_SHUTDOWN);
                }
                let _ = self.mf.invoke_callback(&res);
            }
            return;
        }
        match create_mse_media_source(Arc::clone(&self.mf), Arc::clone(&self.session)) {
            Ok((source_com, core)) => {
                *self.active_source.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(Arc::downgrade(&core));
                let source_unk: IUnknown = source_com.into();
                if let Ok(res) = self.mf.create_async_result(
                    Some(&source_unk),
                    Some(&pending.callback.0),
                    state_unk,
                ) {
                    // SAFETY: 写入成功状态并回调 `MFInvokeCallback` 交付自定义 `IMFMediaSource`。
                    unsafe {
                        let _ = res.SetStatus(S_OK);
                    }
                    let _ = self.mf.invoke_callback(&res);
                }
            }
            Err(err) => {
                if let Ok(res) =
                    self.mf
                        .create_async_result(None, Some(&pending.callback.0), state_unk)
                {
                    // SAFETY: 将媒体源构造错误状态透传给 MediaEngine。
                    unsafe {
                        let _ = res.SetStatus(err.code());
                    }
                    let _ = self.mf.invoke_callback(&res);
                }
            }
        }
    }
}

/// 挂接到 `MF_MEDIA_ENGINE_EXTENSION` 的 COM 扩展对象。
#[implement(IMFMediaEngineExtension)]
pub(crate) struct MseMediaEngineExtension {
    hub: Arc<ExtensionHub>,
}

impl MseMediaEngineExtension {
    /// 创建绑定到指定 [`MseSession`] 的扩展，并注册会话变更唤醒回调。
    pub(crate) fn create(mf: Arc<MfLibrary>, session: Arc<MseSession>) -> IMFMediaEngineExtension {
        let hub = Arc::new(ExtensionHub {
            mf,
            session: Arc::clone(&session),
            pending: Mutex::new(None),
            active_source: Mutex::new(None),
        });
        let weak_hub = Arc::downgrade(&hub);
        session.set_on_change(Some(Arc::new(move || {
            if let Some(hub) = weak_hub.upgrade() {
                hub.on_session_change();
            }
        })));
        Self { hub }.into()
    }
}

impl IMFMediaEngineExtension_Impl for MseMediaEngineExtension_Impl {
    fn CanPlayType(
        &self,
        _audioonly: BOOL,
        _mimetype: &BSTR,
    ) -> WinResult<MF_MEDIA_ENGINE_CANPLAY> {
        Ok(MF_MEDIA_ENGINE_CANPLAY_NOT_SUPPORTED)
    }

    fn BeginCreateObject(
        &self,
        bstrurl: &BSTR,
        _pbytestream: Ref<IMFByteStream>,
        r#type: MF_OBJECT_TYPE,
        ppiunknowncancelcookie: OutRef<IUnknown>,
        pcallback: Ref<IMFAsyncCallback>,
        punkstate: Ref<IUnknown>,
    ) -> WinResult<()> {
        let url = bstrurl.to_string();
        if r#type != MF_OBJECT_MEDIASOURCE || !url.starts_with(MSE_URL_PREFIX) {
            return Err(WinError::from(E_NOTIMPL));
        }
        let callback = pcallback.ok()?.clone();
        let state = punkstate.cloned().map(SendCom);
        let _ = ppiunknowncancelcookie.write(None);
        {
            let mut guard = self.hub.pending.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(PendingCreate {
                callback: SendCom(callback),
                state,
            });
        }
        self.hub.try_complete_pending();
        Ok(())
    }

    fn CancelObjectCreation(&self, _piunknowncancelcookie: Ref<IUnknown>) -> WinResult<()> {
        let _ = self
            .hub
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        Ok(())
    }

    fn EndCreateObject(&self, presult: Ref<IMFAsyncResult>) -> WinResult<IUnknown> {
        let result = presult.ok()?;
        // SAFETY: 按 MF 异步协议先校验 `GetStatus()` 再取回在 `BeginCreateObject` 绑定的对象。
        unsafe {
            result.GetStatus()?;
            result.GetObject()
        }
    }
}

// ─── 2. IMFMediaSource：多轨协调与事件分发 ──────────────────────────────────────────────────

#[derive(Clone, Copy, Eq, PartialEq)]
enum SourceRunState {
    Stopped,
    Started,
    Paused,
}

struct SourceState {
    shutdown: bool,
    run_state: SourceRunState,
    pres_desc: SendCom<IMFPresentationDescriptor>,
    streams: HashMap<StreamId, (Arc<StreamCore>, SendCom<IMFMediaStream>)>,
    selected: HashMap<StreamId, bool>,
    ever_selected: HashMap<StreamId, bool>,
    presentation_eos_sent: bool,
}

struct SourceCore {
    session: Arc<MseSession>,
    event_queue: SendCom<IMFMediaEventQueue>,
    state: Mutex<SourceState>,
}

impl SourceCore {
    fn pump_all_streams(&self) {
        let streams: Vec<Arc<StreamCore>> = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.shutdown || guard.run_state == SourceRunState::Stopped {
                return;
            }
            guard
                .streams
                .iter()
                .filter(|(sid, _)| guard.selected.get(sid).copied().unwrap_or(false))
                .map(|(_, (core, _))| Arc::clone(core))
                .collect()
        };
        for stream in streams {
            stream.pump_pending();
        }
    }

    fn on_stream_eos(&self) {
        let send_eop = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.shutdown || guard.presentation_eos_sent {
                return;
            }
            let all_selected_ended = guard.streams.iter().all(|(sid, (stream, _))| {
                !guard.selected.get(sid).copied().unwrap_or(false) || stream.is_eos_sent()
            });
            if all_selected_ended {
                guard.presentation_eos_sent = true;
                true
            } else {
                false
            }
        };
        if send_eop {
            let empty = PROPVARIANT::default();
            // SAFETY: 所有活跃流均已发出 `MEEndOfStream`，向源事件队列派发 `MEEndOfPresentation`。
            unsafe {
                let _ = self.event_queue.0.QueueEventParamVar(
                    MEEndOfPresentation.0 as u32,
                    &GUID::zeroed(),
                    S_OK,
                    &empty,
                );
            }
        }
    }
}

#[implement(IMFMediaSource, IMFMediaEventGenerator)]
struct MseMediaSource {
    core: Arc<SourceCore>,
}

fn create_mse_media_source(
    mf: Arc<MfLibrary>,
    session: Arc<MseSession>,
) -> WinResult<(IMFMediaSource, Arc<SourceCore>)> {
    let infos = session.streams_snapshot();
    if infos.is_empty() {
        return Err(WinError::from(MF_E_INVALIDREQUEST));
    }
    let mut descs: Vec<IMFStreamDescriptor> = Vec::with_capacity(infos.len());
    let mut stream_meta: Vec<(StreamId, IMFStreamDescriptor)> = Vec::with_capacity(infos.len());
    for info in &infos {
        let mt = build_media_type(&mf, &info.config)?;
        let sd = mf.create_stream_descriptor(info.stream_id, std::slice::from_ref(&mt))?;
        // SAFETY: 为新建的 `IMFStreamDescriptor` 设定当前媒体类型，供拓扑解析器匹配解码器。
        unsafe {
            sd.GetMediaTypeHandler()?.SetCurrentMediaType(&mt)?;
        }
        descs.push(sd.clone());
        stream_meta.push((info.stream_id, sd));
    }
    let pd = mf.create_presentation_descriptor(&descs)?;
    // SAFETY: 选中全部音视频轨并在已知有效时长时写入 `MF_PD_DURATION`。
    unsafe {
        for idx in 0..descs.len() {
            pd.SelectStream(idx as u32)?;
        }
        if let Some(dur) = session
            .effective_duration()
            .filter(|d| d.is_finite() && *d > 0.0)
        {
            let _ = pd.SetUINT64(&MF_PD_DURATION, secs_to_hns(dur).max(0) as u64);
        }
    }
    let event_queue = mf.create_event_queue()?;
    let core = Arc::new(SourceCore {
        session: Arc::clone(&session),
        event_queue: SendCom(event_queue),
        state: Mutex::new(SourceState {
            shutdown: false,
            run_state: SourceRunState::Stopped,
            pres_desc: SendCom(pd),
            streams: HashMap::new(),
            selected: HashMap::new(),
            ever_selected: HashMap::new(),
            presentation_eos_sent: false,
        }),
    });
    let source_com: IMFMediaSource = MseMediaSource {
        core: Arc::clone(&core),
    }
    .into();

    let mut streams_map = HashMap::with_capacity(stream_meta.len());
    for (stream_id, sd) in stream_meta {
        let stream_eq = mf.create_event_queue()?;
        let stream_core = Arc::new(StreamCore {
            mf: Arc::clone(&mf),
            session: Arc::clone(&session),
            stream_id,
            descriptor: SendCom(sd),
            event_queue: SendCom(stream_eq),
            parent_source: Mutex::new(Some(SendCom(source_com.clone()))),
            parent_core: Arc::downgrade(&core),
            pending_tokens: Mutex::new(VecDeque::new()),
            state: Mutex::new(StreamState::default()),
        });
        let stream_com: IMFMediaStream = MseMediaStream {
            core: Arc::clone(&stream_core),
        }
        .into();
        streams_map.insert(stream_id, (stream_core, SendCom(stream_com)));
    }
    core.state.lock().unwrap_or_else(|e| e.into_inner()).streams = streams_map;
    Ok((source_com, core))
}

impl IMFMediaEventGenerator_Impl for MseMediaSource_Impl {
    fn GetEvent(&self, dwflags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> WinResult<IMFMediaEvent> {
        // SAFETY: 委托给系统 `IMFMediaEventQueue`。
        unsafe { self.core.event_queue.0.GetEvent(dwflags.0) }
    }

    fn BeginGetEvent(
        &self,
        pcallback: Ref<IMFAsyncCallback>,
        punkstate: Ref<IUnknown>,
    ) -> WinResult<()> {
        // SAFETY: 委托给系统 `IMFMediaEventQueue`。
        unsafe {
            self.core
                .event_queue
                .0
                .BeginGetEvent(pcallback.as_ref(), punkstate.as_ref())
        }
    }

    fn EndGetEvent(&self, presult: Ref<IMFAsyncResult>) -> WinResult<IMFMediaEvent> {
        // SAFETY: 委托给系统 `IMFMediaEventQueue`。
        unsafe { self.core.event_queue.0.EndGetEvent(presult.as_ref()) }
    }

    fn QueueEvent(
        &self,
        met: u32,
        guidextendedtype: *const GUID,
        hrstatus: HRESULT,
        pvvalue: *const PROPVARIANT,
    ) -> WinResult<()> {
        // SAFETY: 委托给系统 `IMFMediaEventQueue`。
        unsafe {
            self.core
                .event_queue
                .0
                .QueueEventParamVar(met, guidextendedtype, hrstatus, pvvalue)
        }
    }
}

struct StartDispatch {
    is_seek: bool,
    start_var: PROPVARIANT,
    announce_streams: Vec<(u32, SendCom<IMFMediaStream>)>,
    active_streams: Vec<Arc<StreamCore>>,
}

impl IMFMediaSource_Impl for MseMediaSource_Impl {
    fn GetCharacteristics(&self) -> WinResult<u32> {
        if self
            .core
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .shutdown
        {
            return Err(WinError::from(MF_E_SHUTDOWN));
        }
        Ok((MFMEDIASOURCE_CAN_SEEK.0 | MFMEDIASOURCE_CAN_PAUSE.0) as u32)
    }

    fn CreatePresentationDescriptor(&self) -> WinResult<IMFPresentationDescriptor> {
        let pd = {
            let guard = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.shutdown {
                return Err(WinError::from(MF_E_SHUTDOWN));
            }
            guard.pres_desc.0.clone()
        };
        // SAFETY: 克隆内部展示描述符并在有新时长时刷新 `MF_PD_DURATION`。
        unsafe {
            let cloned = pd.Clone()?;
            if let Some(dur) = self
                .core
                .session
                .effective_duration()
                .filter(|d| d.is_finite() && *d > 0.0)
            {
                let _ = cloned.SetUINT64(&MF_PD_DURATION, secs_to_hns(dur).max(0) as u64);
            }
            Ok(cloned)
        }
    }

    fn Start(
        &self,
        ppresentationdescriptor: Ref<IMFPresentationDescriptor>,
        pguidtimeformat: *const GUID,
        pvarstartposition: *const PROPVARIANT,
    ) -> WinResult<()> {
        let pd = ppresentationdescriptor.ok()?;
        if !pguidtimeformat.is_null() {
            // SAFETY: 校验调用方传入的时间格式 GUID 必须为 `GUID_NULL`（100ns）。
            let fmt = unsafe { *pguidtimeformat };
            if fmt != GUID::zeroed() {
                return Err(WinError::from(E_INVALIDARG));
            }
        }
        let explicit_pos = read_start_position(pvarstartposition);
        let dispatch = self.prepare_start(pd, explicit_pos)?;
        let (src_met, strm_met) = if dispatch.is_seek {
            (MESourceSeeked.0 as u32, MEStreamSeeked.0 as u32)
        } else {
            (MESourceStarted.0 as u32, MEStreamStarted.0 as u32)
        };
        for (new_or_updated, stream_com) in &dispatch.announce_streams {
            let unk: IUnknown = stream_com.0.clone().into();
            // SAFETY: 按 MF 规范在 `MESourceStarted` 前通知新选中或重新激活的流。
            unsafe {
                self.core.event_queue.0.QueueEventParamUnk(
                    *new_or_updated,
                    &GUID::zeroed(),
                    S_OK,
                    &unk,
                )?;
            }
        }
        // SAFETY: 通知源级 Start/Seek 完成。
        unsafe {
            self.core.event_queue.0.QueueEventParamVar(
                src_met,
                &GUID::zeroed(),
                S_OK,
                &dispatch.start_var,
            )?;
        }
        for stream_core in &dispatch.active_streams {
            stream_core.queue_var_event(strm_met, &dispatch.start_var);
            if stream_core.is_eos_sent() {
                // 按 MF 规范：若该流在 Pause 前已到流尾，恢复 Start(VT_EMPTY) 时立即补发 MEEndOfStream。
                let empty = PROPVARIANT::default();
                stream_core.queue_var_event(MEEndOfStream.0 as u32, &empty);
            } else {
                stream_core.pump_pending();
            }
        }
        self.core.on_stream_eos();
        Ok(())
    }

    fn Stop(&self) -> WinResult<()> {
        let active_streams = {
            let mut guard = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.shutdown {
                return Err(WinError::from(MF_E_SHUTDOWN));
            }
            guard.run_state = SourceRunState::Stopped;
            guard.presentation_eos_sent = false;
            let active = guard
                .streams
                .iter()
                .filter(|(sid, _)| guard.selected.get(sid).copied().unwrap_or(false))
                .map(|(_, (core, _))| Arc::clone(core))
                .collect::<Vec<_>>();
            // 按 MF 规范：`Stop()` 解除当前活跃选择状态，但已创建并宣告过的 `IMFMediaStream`
            // 保留在 `ever_selected` 中，下次 `Start()` 复用时必须发送 `MEUpdatedStream` 而非 `MENewStream`。
            guard.selected.clear();
            active
        };
        let empty = PROPVARIANT::default();
        // SAFETY: 向源事件队列发送 `MESourceStopped`。
        unsafe {
            self.core.event_queue.0.QueueEventParamVar(
                MESourceStopped.0 as u32,
                &GUID::zeroed(),
                S_OK,
                &empty,
            )?;
        }
        for stream in active_streams {
            stream.stop();
        }
        Ok(())
    }

    fn Pause(&self) -> WinResult<()> {
        let active_streams = {
            let mut guard = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.shutdown {
                return Err(WinError::from(MF_E_SHUTDOWN));
            }
            if guard.run_state == SourceRunState::Stopped {
                return Err(WinError::from(MF_E_INVALIDREQUEST));
            }
            guard.run_state = SourceRunState::Paused;
            guard
                .streams
                .iter()
                .filter(|(sid, _)| guard.selected.get(sid).copied().unwrap_or(false))
                .map(|(_, (core, _))| Arc::clone(core))
                .collect::<Vec<_>>()
        };
        let empty = PROPVARIANT::default();
        // SAFETY: 向源事件队列发送 `MESourcePaused`。
        unsafe {
            self.core.event_queue.0.QueueEventParamVar(
                MESourcePaused.0 as u32,
                &GUID::zeroed(),
                S_OK,
                &empty,
            )?;
        }
        for stream in active_streams {
            stream.pause();
        }
        Ok(())
    }

    fn Shutdown(&self) -> WinResult<()> {
        let streams = {
            let mut guard = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.shutdown {
                return Ok(());
            }
            guard.shutdown = true;
            guard.run_state = SourceRunState::Stopped;
            guard
                .streams
                .drain()
                .map(|(_, (core, _))| core)
                .collect::<Vec<_>>()
        };
        for stream in streams {
            stream.shutdown();
        }
        // SAFETY: 关闭源事件队列，释放待处理异步事件回调。
        unsafe {
            let _ = self.core.event_queue.0.Shutdown();
        }
        Ok(())
    }
}

impl MseMediaSource_Impl {
    fn prepare_start(
        &self,
        pd: &IMFPresentationDescriptor,
        explicit_pos: Option<i64>,
    ) -> WinResult<StartDispatch> {
        let selections = read_pd_selections(pd)?;
        let mut guard = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.shutdown {
            return Err(WinError::from(MF_E_SHUTDOWN));
        }
        let is_seek = guard.run_state != SourceRunState::Stopped && explicit_pos.is_some();
        if let Some(pos) = explicit_pos {
            self.core.session.seek_all(pos.max(0));
        }
        // 每次 `Start()`（含恢复播放或 Seek）都重置本轮演示结束标志，确保后续耗尽样本必发 EOS。
        guard.presentation_eos_sent = false;
        // 按 MF 规范：Start（包含从 Paused 发起的 Seek）完成后源处于 Started 状态。
        guard.run_state = SourceRunState::Started;
        let mut announce_streams = Vec::new();
        let mut active_streams = Vec::new();
        for (sid, is_selected) in selections {
            let was_selected = guard.selected.insert(sid, is_selected).unwrap_or(false);
            let Some((stream_core, stream_com)) = guard.streams.get(&sid).cloned() else {
                continue;
            };
            if is_selected {
                let first_time = !guard.ever_selected.get(&sid).copied().unwrap_or(false);
                guard.ever_selected.insert(sid, true);
                stream_core.activate(explicit_pos.is_some());
                if !is_seek || !was_selected {
                    let met = if first_time {
                        MENewStream.0 as u32
                    } else {
                        MEUpdatedStream.0 as u32
                    };
                    announce_streams.push((met, stream_com));
                }
                active_streams.push(stream_core);
            } else {
                stream_core.deactivate();
            }
        }
        let start_var = match explicit_pos {
            Some(pos) => propvar_i64(pos.max(0)),
            None => PROPVARIANT {
                Anonymous: PROPVARIANT_0 {
                    Anonymous: std::mem::ManuallyDrop::new(PROPVARIANT_0_0 {
                        vt: VT_EMPTY,
                        ..PROPVARIANT_0_0::default()
                    }),
                },
            },
        };
        Ok(StartDispatch {
            is_seek,
            start_var,
            announce_streams,
            active_streams,
        })
    }
}

fn read_pd_selections(pd: &IMFPresentationDescriptor) -> WinResult<Vec<(StreamId, bool)>> {
    // SAFETY: 遍历展示描述符中的所有流，读取各流的选中标志与 `stream_id`。
    unsafe {
        let count = pd.GetStreamDescriptorCount()?;
        let mut out = Vec::with_capacity(count as usize);
        for idx in 0..count {
            let mut selected = BOOL::default();
            let mut sd: Option<IMFStreamDescriptor> = None;
            pd.GetStreamDescriptorByIndex(idx, &mut selected, &mut sd)?;
            if let Some(sd) = sd {
                let sid = sd.GetStreamIdentifier()?;
                out.push((sid, selected.as_bool()));
            }
        }
        Ok(out)
    }
}

// ─── 3. IMFMediaStream：按需喂帧、欠载挂起与 ABR 格式切换 ─────────────────────────────────

#[derive(Default)]
struct StreamState {
    active: bool,
    shutdown: bool,
    eos_sent: bool,
    discontinuity: bool,
}

struct StreamCore {
    mf: Arc<MfLibrary>,
    session: Arc<MseSession>,
    stream_id: StreamId,
    descriptor: SendCom<IMFStreamDescriptor>,
    event_queue: SendCom<IMFMediaEventQueue>,
    parent_source: Mutex<Option<SendCom<IMFMediaSource>>>,
    parent_core: Weak<SourceCore>,
    pending_tokens: Mutex<VecDeque<Option<SendCom<IUnknown>>>>,
    state: Mutex<StreamState>,
}

impl StreamCore {
    fn activate(&self, reset_position: bool) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.active = true;
        if reset_position {
            st.eos_sent = false;
            st.discontinuity = true;
        }
    }

    fn deactivate(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).active = false;
        self.pending_tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    fn is_eos_sent(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .eos_sent
    }

    fn pause(&self) {
        let empty = PROPVARIANT::default();
        self.queue_var_event(MEStreamPaused.0 as u32, &empty);
    }

    fn stop(&self) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.active = false;
            st.eos_sent = false;
        }
        self.pending_tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let empty = PROPVARIANT::default();
        self.queue_var_event(MEStreamStopped.0 as u32, &empty);
    }

    fn shutdown(&self) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.shutdown = true;
            st.active = false;
        }
        self.pending_tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        // 主动断开 `Stream -> Source` 强引用，杜绝 COM 引用计数循环泄漏。
        let _ = self
            .parent_source
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        // SAFETY: 关闭流事件队列。
        unsafe {
            let _ = self.event_queue.0.Shutdown();
        }
    }

    fn queue_var_event(&self, met: u32, pv: &PROPVARIANT) {
        // SAFETY: 向流事件队列派发变体事件。
        unsafe {
            let _ = self
                .event_queue
                .0
                .QueueEventParamVar(met, &GUID::zeroed(), S_OK, pv);
        }
    }

    /// 排空挂起的 `RequestSample` tokens：有帧即发 `MEMediaSample`，遇 ABR 发 `MEStreamFormatChanged`，
    /// 欠载则留待下次唤醒，耗尽且已 `endOfStream` 则发 `MEEndOfStream`。
    fn pump_pending(&self) {
        loop {
            let discontinuity = {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.eos_sent && !self.session.is_ended() {
                    st.eos_sent = false;
                }
                if st.shutdown || !st.active || st.eos_sent {
                    return;
                }
                st.discontinuity
            };
            let has_token = !self
                .pending_tokens
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty();
            if !has_token {
                return;
            }
            match self.session.pull_sample(self.stream_id) {
                SamplePull::WaitForData => return,
                SamplePull::EndOfStream => {
                    self.pending_tokens
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clear();
                    self.state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .eos_sent = true;
                    let empty = PROPVARIANT::default();
                    self.queue_var_event(MEEndOfStream.0 as u32, &empty);
                    if let Some(parent) = self.parent_core.upgrade() {
                        parent.on_stream_eos();
                    }
                    return;
                }
                SamplePull::Sample { sample, new_config } => {
                    self.deliver_sample(&sample, new_config.as_deref(), discontinuity);
                }
            }
        }
    }

    fn deliver_sample(
        &self,
        sample: &crate::media::mse::types::EncodedSample,
        new_config: Option<&crate::media::mse::types::TrackConfig>,
        discontinuity: bool,
    ) {
        let token = self
            .pending_tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
            .flatten();
        if discontinuity {
            self.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .discontinuity = false;
        }
        if let Some(cfg) = new_config
            && let Ok(new_mt) = build_media_type(&self.mf, cfg)
        {
            // SAFETY: ABR 清晰度/音频格式变化时先更新描述符媒体类型并派发 `MEStreamFormatChanged`。
            unsafe {
                if let Ok(handler) = self.descriptor.0.GetMediaTypeHandler() {
                    let _ = handler.SetCurrentMediaType(&new_mt);
                }
                let unk: IUnknown = new_mt.into();
                let _ = self.event_queue.0.QueueEventParamUnk(
                    MEStreamFormatChanged.0 as u32,
                    &GUID::zeroed(),
                    S_OK,
                    &unk,
                );
            }
        }
        if let Ok(mf_sample) = build_mf_sample(
            &self.mf,
            sample,
            token.as_ref().map(|t| &t.0),
            discontinuity,
        ) {
            let unk: IUnknown = mf_sample.into();
            // SAFETY: 将已构造并绑定原始 token 的 `IMFSample` 送交 Media Foundation 管线。
            unsafe {
                let _ = self.event_queue.0.QueueEventParamUnk(
                    MEMediaSample.0 as u32,
                    &GUID::zeroed(),
                    S_OK,
                    &unk,
                );
            }
        }
    }
}

#[implement(IMFMediaStream, IMFMediaEventGenerator)]
struct MseMediaStream {
    core: Arc<StreamCore>,
}

impl IMFMediaEventGenerator_Impl for MseMediaStream_Impl {
    fn GetEvent(&self, dwflags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS) -> WinResult<IMFMediaEvent> {
        // SAFETY: 委托给流事件队列。
        unsafe { self.core.event_queue.0.GetEvent(dwflags.0) }
    }

    fn BeginGetEvent(
        &self,
        pcallback: Ref<IMFAsyncCallback>,
        punkstate: Ref<IUnknown>,
    ) -> WinResult<()> {
        // SAFETY: 委托给流事件队列。
        unsafe {
            self.core
                .event_queue
                .0
                .BeginGetEvent(pcallback.as_ref(), punkstate.as_ref())
        }
    }

    fn EndGetEvent(&self, presult: Ref<IMFAsyncResult>) -> WinResult<IMFMediaEvent> {
        // SAFETY: 委托给流事件队列。
        unsafe { self.core.event_queue.0.EndGetEvent(presult.as_ref()) }
    }

    fn QueueEvent(
        &self,
        met: u32,
        guidextendedtype: *const GUID,
        hrstatus: HRESULT,
        pvvalue: *const PROPVARIANT,
    ) -> WinResult<()> {
        // SAFETY: 委托给流事件队列。
        unsafe {
            self.core
                .event_queue
                .0
                .QueueEventParamVar(met, guidextendedtype, hrstatus, pvvalue)
        }
    }
}

impl IMFMediaStream_Impl for MseMediaStream_Impl {
    fn GetMediaSource(&self) -> WinResult<IMFMediaSource> {
        self.core
            .parent_source
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|s| s.0.clone())
            .ok_or_else(|| WinError::from(MF_E_SHUTDOWN))
    }

    fn GetStreamDescriptor(&self) -> WinResult<IMFStreamDescriptor> {
        if self
            .core
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .shutdown
        {
            return Err(WinError::from(MF_E_SHUTDOWN));
        }
        Ok(self.core.descriptor.0.clone())
    }

    fn RequestSample(&self, ptoken: Ref<IUnknown>) -> WinResult<()> {
        {
            let st = self.core.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.shutdown {
                return Err(WinError::from(MF_E_SHUTDOWN));
            }
            if !st.active {
                return Err(WinError::from(MF_E_INVALIDREQUEST));
            }
        }
        self.core
            .pending_tokens
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(ptoken.cloned().map(SendCom));
        self.core.pump_pending();
        Ok(())
    }
}

/// 防止编译期遗漏 E_POINTER 导入（供后续扩展校验）。
const _: HRESULT = E_POINTER;

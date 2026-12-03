//! Windows 原生 Media Foundation 媒体后端。
//!
//! 架构要点：
//! - 通过 [`loader::MfLibrary`] 运行时动态加载 `mfplat.dll` / `d3d11.dll`，零静态导入；
//! - 通过 [`byte_stream::ManagedByteStream`] 将全部字节读取路由回 Verve 加载器；
//! - 通过 [`engine`] 懒启动单 MTA 后台管理线程，无媒体元素时零线程、零 GPU 开销；
//! - `canPlayType()` 经共享只读探针线程同步查询真实系统编解码器并按 MIME 缓存。

mod byte_stream;
mod engine;
mod frame;
mod loader;

use std::collections::HashMap;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use verve_dom::{CanPlay, MediaCommand, MediaTypeCheck, MediaUpdate, NodeId};
use windows::Win32::Media::MediaFoundation::{
    CLSID_MFMediaEngineClassFactory, IMFMediaEngineClassFactory, IMFMediaEngineNotify,
    IMFMediaEngineNotify_Impl, MF_MEDIA_ENGINE_CALLBACK, MF_MEDIA_ENGINE_CANPLAY_MAYBE,
    MF_MEDIA_ENGINE_CANPLAY_PROBABLY, MF_VERSION, MFSTARTUP_NOSOCKET,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::core::{BSTR, Result as WinResult, implement};

use engine::{SharedBridge, WorkerMsg, run_worker};
use loader::MfLibrary;

use crate::media::{MediaBackend, MediaByteSource, VideoFrame, VideoFrameTable};

/// Windows Media Foundation 异步媒体后端实现。
pub struct WindowsMediaBackend {
    mf: Arc<MfLibrary>,
    bridge: Arc<SharedBridge>,
    worker_tx: Option<Sender<WorkerMsg>>,
    worker_thread: Option<JoinHandle<()>>,
    hidden: bool,
}

impl WindowsMediaBackend {
    /// 尝试初始化 Windows Media Foundation 后端；若系统缺少 `mfplat.dll` / `d3d11.dll`
    ///（例如未安装 Media Feature Pack 的 Windows N/KN），返回 `None`。
    pub fn try_new() -> Option<Self> {
        let mf = MfLibrary::load()?;
        Some(Self {
            mf,
            bridge: Arc::new(SharedBridge::new()),
            worker_tx: None,
            worker_thread: None,
            hidden: false,
        })
    }

    fn ensure_worker(&mut self) -> Option<&Sender<WorkerMsg>> {
        if self.worker_tx.is_none() {
            let (tx, rx) = mpsc::channel::<WorkerMsg>();
            let tx_self = tx.clone();
            let mf = Arc::clone(&self.mf);
            let bridge = Arc::clone(&self.bridge);
            let handle = std::thread::Builder::new()
                .name("verve-mf-engine".into())
                .spawn(move || run_worker(mf, tx_self, rx, bridge))
                .ok()?;
            if self.hidden {
                let _ = tx.send(WorkerMsg::SetHidden(true));
            }
            self.worker_tx = Some(tx);
            self.worker_thread = Some(handle);
        }
        self.worker_tx.as_ref()
    }
}

impl Drop for WindowsMediaBackend {
    fn drop(&mut self) {
        if let Some(tx) = self.worker_tx.take() {
            let _ = tx.send(WorkerMsg::Shutdown);
        }
        if let Some(handle) = self.worker_thread.take() {
            let _ = handle.join();
        }
    }
}

impl MediaBackend for WindowsMediaBackend {
    fn set_waker(&mut self, waker: Option<verve::Waker>) {
        *self.bridge.waker.lock().unwrap_or_else(|e| e.into_inner()) = waker;
    }

    fn can_play_type(&self, mime: &str) -> CanPlay {
        probe_can_play_type(&self.mf, mime)
    }

    fn capability_checker(&self) -> MediaTypeCheck {
        let mf = Arc::clone(&self.mf);
        Arc::new(move |mime: &str| probe_can_play_type(&mf, mime))
    }

    fn submit(&mut self, command: MediaCommand, source: Option<MediaByteSource>) {
        if matches!(command.kind, verve_dom::MediaCommandKind::Dispose) && self.worker_tx.is_none()
        {
            return;
        }
        if let Some(tx) = self.ensure_worker() {
            let _ = tx.send(WorkerMsg::Command(command, source));
        } else if let Some(src) = source {
            src.cancel();
        }
    }

    fn poll_updates(&mut self) -> Vec<(NodeId, u64, MediaUpdate)> {
        let mut guard = self
            .bridge
            .updates
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    }

    fn video_frame(&self, node: NodeId) -> Option<Arc<VideoFrame>> {
        self.bridge.frame_of(node)
    }

    fn snapshot_frames(&self) -> VideoFrameTable {
        self.bridge.snapshot_frames()
    }

    fn tick(&mut self, _now: Instant) -> Option<Duration> {
        None
    }

    fn set_hidden(&mut self, hidden: bool) {
        self.hidden = hidden;
        if let Some(tx) = &self.worker_tx {
            let _ = tx.send(WorkerMsg::SetHidden(hidden));
        }
    }
}

/// 进程级 `canPlayType` 只读探针与缓存（按规范化 MIME 记忆，避免重复跨线程调用 COM）。
struct ProbeChannel {
    tx: Sender<(String, Sender<CanPlay>)>,
    cache: Mutex<HashMap<String, CanPlay>>,
}

static PROBE: OnceLock<Option<ProbeChannel>> = OnceLock::new();

/// The longest type string the probe is asked about; a longer one is answered `""` (real MIME
/// types with their codecs are far shorter, and the string is the page's to choose).
const MAX_PROBE_TYPE_LEN: usize = 256;

/// How many answers the process-wide probe cache keeps before it starts afresh.
const MAX_PROBE_CACHE: usize = 256;

#[implement(IMFMediaEngineNotify)]
struct NoopNotify;

impl IMFMediaEngineNotify_Impl for NoopNotify_Impl {
    fn EventNotify(&self, _event: u32, _param1: usize, _param2: u32) -> WinResult<()> {
        Ok(())
    }
}

fn probe_can_play_type(mf: &Arc<MfLibrary>, mime: &str) -> CanPlay {
    let key = mime.trim().to_ascii_lowercase();
    if key.is_empty() || key.len() > MAX_PROBE_TYPE_LEN {
        return CanPlay::No;
    }
    let Some(probe) = PROBE.get_or_init(|| spawn_probe_thread(Arc::clone(mf))) else {
        return CanPlay::No;
    };
    if let Some(&cached) = probe
        .cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
    {
        return cached;
    }
    let (reply_tx, reply_rx) = mpsc::channel();
    if probe.tx.send((key.clone(), reply_tx)).is_err() {
        return CanPlay::No;
    }
    // A probe that did not answer in time (Media Foundation still starting, say) is not an
    // answer to keep: the next call asks again.
    let Ok(ans) = reply_rx.recv_timeout(Duration::from_secs(2)) else {
        return CanPlay::No;
    };
    let mut cache = probe.cache.lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() >= MAX_PROBE_CACHE {
        cache.clear();
    }
    cache.insert(key, ans);
    ans
}

fn spawn_probe_thread(mf: Arc<MfLibrary>) -> Option<ProbeChannel> {
    let (tx, rx) = mpsc::channel::<(String, Sender<CanPlay>)>();
    std::thread::Builder::new()
        .name("verve-mf-probe".into())
        .spawn(move || {
            // SAFETY: 探针线程单独初始化 COM MTA 与 Media Foundation（不启用 socket）。
            let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
            let engine = if mf.startup(MF_VERSION, MFSTARTUP_NOSOCKET).is_ok() {
                create_probe_engine(&mf).ok()
            } else {
                None
            };
            while let Ok((mime, reply)) = rx.recv() {
                let res = engine.as_ref().map_or(CanPlay::No, |eng| {
                    let bstr = BSTR::from(mime.as_str());
                    // SAFETY: 在所属 MTA 线程调用只读 `CanPlayType`。
                    match unsafe { eng.CanPlayType(&bstr) } {
                        Ok(MF_MEDIA_ENGINE_CANPLAY_PROBABLY) => CanPlay::Probably,
                        Ok(MF_MEDIA_ENGINE_CANPLAY_MAYBE) => CanPlay::Maybe,
                        _ => CanPlay::No,
                    }
                });
                let _ = reply.send(res);
            }
            if let Some(eng) = engine {
                // SAFETY: 退出前清理探针引擎。
                unsafe {
                    let _ = eng.Shutdown();
                }
            }
            let _ = mf.shutdown();
            if com_ok {
                // SAFETY: 与上方 `CoInitializeEx` 成对释放。
                unsafe { CoUninitialize() };
            }
        })
        .ok()?;
    Some(ProbeChannel {
        tx,
        cache: Mutex::new(HashMap::new()),
    })
}

fn create_probe_engine(
    mf: &MfLibrary,
) -> WinResult<windows::Win32::Media::MediaFoundation::IMFMediaEngine> {
    let attrs = mf.create_attributes(1)?;
    let notify: IMFMediaEngineNotify = NoopNotify.into();
    // SAFETY: 配置探针引擎回调并经类工厂创建音频/通用只读探针。
    unsafe {
        attrs.SetUnknown(&MF_MEDIA_ENGINE_CALLBACK, &notify)?;
        let factory: IMFMediaEngineClassFactory =
            CoCreateInstance(&CLSID_MFMediaEngineClassFactory, None, CLSCTX_INPROC_SERVER)?;
        factory.CreateInstance(0, &attrs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use verve_dom::{MediaCommandKind, MediaSettings};

    /// 生成一段合法 PCM 16-bit 单声道 WAV 字节流（完全纯 Rust 生成，零外部资源依赖）。
    fn make_silent_wav(sample_rate: u32, duration_ms: u32) -> Vec<u8> {
        let num_samples = (sample_rate * duration_ms / 1000) as usize;
        let data_bytes = (num_samples * 2) as u32;
        let riff_size = 36 + data_bytes;
        let mut out = Vec::with_capacity(44 + data_bytes as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&riff_size.to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&1u16.to_le_bytes()); // mono
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&(sample_rate * 2).to_le_bytes()); // byte rate
        out.extend_from_slice(&2u16.to_le_bytes()); // block align
        out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_bytes.to_le_bytes());
        out.resize(44 + data_bytes as usize, 0);
        out
    }

    #[test]
    fn can_play_type_reports_real_windows_mf_capabilities() {
        let Some(backend) = WindowsMediaBackend::try_new() else {
            return;
        };
        assert_ne!(backend.can_play_type("video/mp4"), CanPlay::No);
        assert_ne!(backend.can_play_type("audio/wav"), CanPlay::No);
        assert_eq!(
            backend.can_play_type("video/x-definitely-unknown-codec"),
            CanPlay::No
        );
    }

    #[test]
    fn decodes_and_plays_wav_via_custom_bytestream_without_network() {
        let Some(mut backend) = WindowsMediaBackend::try_new() else {
            return;
        };
        let wav = make_silent_wav(16_000, 300);
        let source = MediaByteSource::from_memory(Arc::from(wav), Some("audio/wav".into()));
        let settings = MediaSettings {
            volume: 0.0,
            muted: true,
            playback_rate: 1.0,
            looping: false,
        };
        backend.submit(
            MediaCommand {
                node: 101,
                generation: 1,
                request_id: 1,
                kind: MediaCommandKind::Load {
                    src: "blob:verve-test/tone.wav".into(),
                    settings,
                },
            },
            Some(source),
        );
        let (mut meta, mut ready, mut seeked, mut playing) = (false, false, false, false);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !(meta && ready && seeked && playing) {
            for (_, _, update) in backend.poll_updates() {
                match update {
                    MediaUpdate::Metadata { duration, .. } => {
                        assert!(duration > 0.1 && duration < 1.0, "duration={duration}");
                        meta = true;
                    }
                    MediaUpdate::FrameReady if !ready => {
                        ready = true;
                        let kind = MediaCommandKind::Seek { current_time: 0.1 };
                        backend.submit(
                            MediaCommand {
                                node: 101,
                                generation: 1,
                                request_id: 2,
                                kind,
                            },
                            None,
                        );
                    }
                    MediaUpdate::Seeked { current_time, .. } if !seeked => {
                        assert!(current_time >= 0.05, "seeked={current_time}");
                        seeked = true;
                        backend.submit(
                            MediaCommand {
                                node: 101,
                                generation: 1,
                                request_id: 3,
                                kind: MediaCommandKind::Play,
                            },
                            None,
                        );
                    }
                    MediaUpdate::Playing { .. } => playing = true,
                    MediaUpdate::Error { code, message } => {
                        panic!("unexpected MF error {code}: {message}");
                    }
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            meta && ready && seeked && playing,
            "meta={meta} ready={ready} seeked={seeked} playing={playing}"
        );
        backend.submit(
            MediaCommand {
                node: 101,
                generation: 1,
                request_id: 4,
                kind: MediaCommandKind::Dispose,
            },
            None,
        );
    }
}

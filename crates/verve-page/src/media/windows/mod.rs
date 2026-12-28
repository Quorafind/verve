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
mod mse_source;
mod mse_types;
mod shared_gpu;
mod texture;
pub use texture::{SharedVideoFrame, VideoOutput};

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

use engine::{DEFAULT_IDLE_TIMEOUT, SharedBridge, WorkerMsg, run_worker};
use loader::MfLibrary;

use crate::media::{LiveVideoFrames, MediaBackend, MediaByteSource, VideoFrame, VideoFrameTable};

/// Windows Media Foundation 异步媒体后端实现。
pub struct WindowsMediaBackend {
    mf: Arc<MfLibrary>,
    bridge: Arc<SharedBridge>,
    worker_thread: Option<JoinHandle<()>>,
    hidden: bool,
    idle_timeout: Duration,
}

impl WindowsMediaBackend {
    /// 尝试初始化 Windows Media Foundation 后端；若系统缺少 `mfplat.dll` / `d3d11.dll`
    ///（例如未安装 Media Feature Pack 的 Windows N/KN），返回 `None`。
    pub fn try_new() -> Option<Self> {
        let mf = MfLibrary::load()?;
        // 后台异步预热进程级只读 `canPlayType` 探针线程（零阻塞），避免首次 `MediaSource.isTypeSupported`
        // 同步等待 `MFStartup` + `IMFMediaEngine` 初始化（~15 ms）。
        prewarm_can_play_probe(&mf);
        Some(Self {
            mf,
            bridge: Arc::new(SharedBridge::new()),
            worker_thread: None,
            hidden: false,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
        })
    }

    fn has_active_worker(&self) -> bool {
        self.bridge
            .active_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    fn send_or_spawn(&mut self, msg: WorkerMsg) -> Result<(), WorkerMsg> {
        let msg = {
            let mut slot = self
                .bridge
                .active_tx
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(tx) = slot.as_ref() {
                match tx.send(msg) {
                    Ok(()) => return Ok(()),
                    Err(mpsc::SendError(unsent)) => {
                        *slot = None;
                        unsent
                    }
                }
            } else {
                msg
            }
        };
        if let Some(old) = self.worker_thread.take() {
            let _ = old.join();
        }
        let (tx, rx) = mpsc::channel::<WorkerMsg>();
        let tx_self = tx.clone();
        let mf = Arc::clone(&self.mf);
        let bridge = Arc::clone(&self.bridge);
        let idle_timeout = self.idle_timeout;
        let Ok(handle) = std::thread::Builder::new()
            .name("verve-mf-engine".into())
            .spawn(move || run_worker(mf, tx_self, rx, bridge, idle_timeout))
        else {
            return Err(msg);
        };
        let mut slot = self
            .bridge
            .active_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.hidden {
            let _ = tx.send(WorkerMsg::SetHidden(true));
        }
        let sent = tx.send(msg);
        *slot = Some(tx);
        drop(slot);
        self.worker_thread = Some(handle);
        sent.map_err(|err| err.0)
    }
}

impl Drop for WindowsMediaBackend {
    fn drop(&mut self) {
        let tx = self
            .bridge
            .active_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(tx) = tx {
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

    fn live_video_frames(&self) -> Option<Arc<LiveVideoFrames>> {
        Some(Arc::clone(&self.bridge.live_frames))
    }

    fn set_frame_waker(&mut self, waker: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.bridge.live_frames.set_waker(waker);
    }

    fn can_play_type(&self, mime: &str) -> CanPlay {
        probe_can_play_type(&self.mf, mime)
    }

    fn capability_checker(&self) -> MediaTypeCheck {
        let mf = Arc::clone(&self.mf);
        Arc::new(move |mime: &str| probe_can_play_type(&mf, mime))
    }

    fn submit(&mut self, command: MediaCommand, source: Option<MediaByteSource>) {
        if matches!(command.kind, verve_dom::MediaCommandKind::Dispose) && !self.has_active_worker()
        {
            return;
        }
        if let Err(WorkerMsg::Command(_, Some(src))) =
            self.send_or_spawn(WorkerMsg::Command(command, source))
        {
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
        let slot = self
            .bridge
            .active_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = slot.as_ref() {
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

fn prewarm_can_play_probe(mf: &Arc<MfLibrary>) {
    let _ = PROBE.get_or_init(|| spawn_probe_thread(Arc::clone(mf)));
}

/// 规范化 `canPlayType` / `MediaSource.isTypeSupported` 缓存键：
/// - 统一小写并折叠 `codecs` 逗号后的多余空白；
/// - 剥离 Windows `IMFMediaEngine::CanPlayType` 不敏感的纯分辨率/码率建议参数
///   （`width`、`height`、`framerate`、`bitrate`、`channels`、`spatialrendering`），
///   让播放器遍历多档清晰度时直接命中进程缓存，避免重复跨线程 COM 探测。
fn normalize_probe_mime(mime: &str) -> String {
    let mut parts = mime.split(';');
    let Some(essence) = parts.next().map(str::trim).filter(|s| !s.is_empty()) else {
        return String::new();
    };
    let mut out = essence.to_ascii_lowercase();
    for raw_param in parts {
        let param = raw_param.trim();
        if param.is_empty() {
            continue;
        }
        if let Some((k, v)) = param.split_once('=') {
            let key = k.trim().to_ascii_lowercase();
            if matches!(
                key.as_str(),
                "width" | "height" | "framerate" | "bitrate" | "channels" | "spatialrendering"
            ) {
                continue;
            }
            out.push_str("; ");
            out.push_str(&key);
            out.push('=');
            if key == "codecs" {
                let mut first = true;
                for piece in v.trim().split(',') {
                    if !first {
                        out.push(',');
                    }
                    first = false;
                    out.push_str(&piece.trim().to_ascii_lowercase());
                }
            } else {
                out.push_str(&v.trim().to_ascii_lowercase());
            }
        } else {
            out.push_str("; ");
            out.push_str(&param.to_ascii_lowercase());
        }
    }
    out
}

fn probe_can_play_type(mf: &Arc<MfLibrary>, mime: &str) -> CanPlay {
    let raw = mime.trim();
    if raw.is_empty() || raw.len() > MAX_PROBE_TYPE_LEN {
        return CanPlay::No;
    }
    let key = normalize_probe_mime(raw);
    if key.is_empty() {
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

    fn eval_text(runtime: &mut verve::Runtime, code: &str) -> String {
        let val = runtime.eval(code).expect("eval");
        val.to_string(runtime.context())
            .expect("to_string")
            .to_std_string_escaped()
    }

    fn pump_until(
        document: &verve_dom::Document,
        runtime: &mut verve::Runtime,
        broker: &crate::media::MediaFetchBroker,
        backend: &mut WindowsMediaBackend,
        timeout: Duration,
        mut pred: impl FnMut(&mut verve::Runtime, &WindowsMediaBackend) -> bool,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let _ = crate::media::pump_media(document, runtime, broker, backend);
            runtime.run_microtasks();
            if pred(runtime, backend) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        false
    }

    fn make_real_h264_and_aac_fmp4(frames: usize, y: u8, cb: u8, cr: u8) -> (Vec<u8>, Vec<u8>) {
        use crate::media::mse::test_fmp4::{
            AAC_LC_48K_STEREO_SILENCE, TestSample, audio_init_segment, h264_avcc_idr_frame,
            media_segment, video_init_segment,
        };
        let v_init = video_init_segment(1, 30_000, 64, 64, (frames as u32) * 1_000);
        let idr = h264_avcc_idr_frame(64, 64, y, cb, cr, 0);
        let v_samples: Vec<TestSample<'_>> = (0..frames)
            .map(|_| TestSample {
                duration: 1_000,
                is_keyframe: true,
                cto: 0,
                data: &idr,
            })
            .collect();
        let v_seg = media_segment(1, 1, 0, &v_samples);

        let audio_frames = ((frames as u64 * 48_000) / (30 * 1024)).max(4) as usize;
        let a_init = audio_init_segment(1, 48_000, 2, (audio_frames as u32) * 1024);
        let a_samples: Vec<TestSample<'_>> = (0..audio_frames)
            .map(|_| TestSample {
                duration: 1024,
                is_keyframe: true,
                cto: 0,
                data: AAC_LC_48K_STEREO_SILENCE,
            })
            .collect();
        let a_seg = media_segment(1, 1, 0, &a_samples);
        ([v_init, v_seg].concat(), [a_init, a_seg].concat())
    }

    fn assert_decoded_blue_64x64(backend: &WindowsMediaBackend) {
        let frames = backend.snapshot_frames();
        let (_, frame) = frames.iter().next().expect("decoded frame");
        assert_eq!((frame.width, frame.height), (64, 64));
        let mid = (32 * 64 + 32) * 4;
        let (b, g, r, a) = (
            frame.pixels[mid],
            frame.pixels[mid + 1],
            frame.pixels[mid + 2],
            frame.pixels[mid + 3],
        );
        assert_eq!(a, 255, "alpha must be opaque");
        assert!(
            b > r.saturating_add(40),
            "expected blue pixel, got BGRA=({b},{g},{r},{a})"
        );
    }

    #[test]
    fn windows_mf_mse_decodes_real_h264_and_aac_end_to_end() {
        let Some(mut backend) = WindowsMediaBackend::try_new() else {
            return;
        };
        let mut runtime = verve::Runtime::new();
        let document = verve_dom::install(
            &mut runtime,
            verve_dom::Options {
                url: "https://win-mse.test/player".into(),
                media_can_play: Some(backend.capability_checker()),
                ..verve_dom::Options::default()
            },
        )
        .expect("install");
        let broker = crate::media::MediaFetchBroker::new();
        let (v_bytes, a_bytes) = make_real_h264_and_aac_fmp4(12, 41, 240, 110);
        let script = format!(
            r#"
            globalThis.v = document.createElement('video');
            v.muted = true;
            document.body.append(v);
            globalThis.ms = new MediaSource();
            globalThis.done = 0;
            globalThis.seekedCount = 0;
            v.addEventListener('seeked', () => globalThis.seekedCount++);
            ms.addEventListener('sourceopen', () => {{
                const vsb = ms.addSourceBuffer('video/mp4; codecs="avc1.42E01E"');
                const asb = ms.addSourceBuffer('audio/mp4; codecs="mp4a.40.2"');
                const onEnd = () => {{ if (++globalThis.done === 2) ms.endOfStream(); }};
                vsb.addEventListener('updateend', onEnd);
                asb.addEventListener('updateend', onEnd);
                vsb.appendBuffer(new Uint8Array({v_bytes:?}));
                asb.appendBuffer(new Uint8Array({a_bytes:?}));
            }});
            v.src = URL.createObjectURL(ms);
            "#
        );
        runtime.eval(&script).expect("eval");
        runtime.run_microtasks();

        let ready = pump_until(
            &document,
            &mut runtime,
            &broker,
            &mut backend,
            Duration::from_secs(8),
            |rt, be| {
                eval_text(rt, "String(v.readyState >= 3 && !v.error)") == "true"
                    && !be.snapshot_frames().is_empty()
            },
        );
        assert!(ready, "MF MSE 未就绪");
        assert_eq!(
            eval_text(&mut runtime, "[v.videoWidth,v.videoHeight].join('x')"),
            "64x64"
        );
        assert_decoded_blue_64x64(&backend);

        runtime.eval("v.currentTime = 0.1;").expect("seek");
        assert!(pump_until(
            &document,
            &mut runtime,
            &broker,
            &mut backend,
            Duration::from_secs(5),
            |rt, _| eval_text(rt, "String(seekedCount >= 1)") == "true",
        ));
        runtime.eval("v.play();").expect("play");
        assert!(pump_until(
            &document,
            &mut runtime,
            &broker,
            &mut backend,
            Duration::from_secs(6),
            |rt, _| eval_text(rt, "String(v.ended)") == "true",
        ));
    }

    #[test]
    fn windows_mf_mse_underrun_resumes_after_second_append() {
        use crate::media::mse::test_fmp4::{
            TestSample, h264_avcc_idr_frame, media_segment, video_init_segment,
        };
        let Some(mut backend) = WindowsMediaBackend::try_new() else {
            return;
        };
        let mut runtime = verve::Runtime::new();
        let document = verve_dom::install(
            &mut runtime,
            verve_dom::Options {
                url: "https://win-mse.test/underrun".into(),
                media_can_play: Some(backend.capability_checker()),
                ..verve_dom::Options::default()
            },
        )
        .expect("install");
        let broker = crate::media::MediaFetchBroker::new();
        let v_init = video_init_segment(1, 30_000, 64, 64, 0);
        let idr = h264_avcc_idr_frame(64, 64, 149, 43, 21, 0); // 绿色
        let samples: Vec<TestSample<'_>> = (0..6)
            .map(|_| TestSample {
                duration: 1_000,
                is_keyframe: true,
                cto: 0,
                data: &idr,
            })
            .collect();
        let seg1 = [v_init, media_segment(1, 1, 0, &samples)].concat();
        let seg2 = media_segment(2, 1, 6_000, &samples);
        let script = format!(
            r#"
            globalThis.v = document.createElement('video');
            v.muted = true;
            document.body.append(v);
            globalThis.ms = new MediaSource();
            ms.addEventListener('sourceopen', () => {{
                globalThis.sb = ms.addSourceBuffer('video/mp4; codecs="avc1.42E01E"');
                sb.appendBuffer(new Uint8Array({seg1:?}));
            }});
            v.srcObject = ms;
            "#
        );
        runtime.eval(&script).expect("eval");
        runtime.run_microtasks();
        assert!(pump_until(
            &document,
            &mut runtime,
            &broker,
            &mut backend,
            Duration::from_secs(6),
            |rt, _| eval_text(rt, "String(v.readyState >= 3 && !sb.updating)") == "true",
        ));
        runtime.eval("v.play();").expect("play");
        // 未 endOfStream 前欠载挂起，绝不能误报 ended
        let _ = pump_until(
            &document,
            &mut runtime,
            &broker,
            &mut backend,
            Duration::from_millis(350),
            |_, _| false,
        );
        assert_eq!(eval_text(&mut runtime, "String(v.ended)"), "false");

        // 追加第二段并 endOfStream，唤醒挂起的 RequestSample 并正常播完触发 ended
        let append2 = format!(
            "sb.addEventListener('updateend', () => ms.endOfStream(), {{ once: true }}); sb.appendBuffer(new Uint8Array({seg2:?}));"
        );
        runtime.eval(&append2).expect("append2");
        let ended2 = pump_until(
            &document,
            &mut runtime,
            &broker,
            &mut backend,
            Duration::from_secs(6),
            |rt, _| eval_text(rt, "String(v.ended)") == "true",
        );
        let diag2 = eval_text(
            &mut runtime,
            "[ms.readyState,v.readyState,v.paused,v.ended,v.currentTime,v.duration,v.error && v.error.message].join('|')",
        );
        assert!(ended2, "underrun 恢复未触发 ended: {diag2}");
    }

    #[test]
    fn idle_worker_exits_after_dispose_and_respawns_on_next_load() {
        let Some(mut backend) = WindowsMediaBackend::try_new() else {
            return;
        };
        backend.idle_timeout = Duration::from_millis(80);
        let settings = MediaSettings {
            volume: 0.0,
            muted: true,
            playback_rate: 1.0,
            looping: false,
        };
        let load_once =
            |be: &mut WindowsMediaBackend, generation: u64| {
                let wav = make_silent_wav(16_000, 200);
                let source = MediaByteSource::from_memory(Arc::from(wav), Some("audio/wav".into()));
                be.submit(
                    MediaCommand {
                        node: 202,
                        generation,
                        request_id: generation,
                        kind: MediaCommandKind::Load {
                            src: "blob:verve-test/idle.wav".into(),
                            settings,
                        },
                    },
                    Some(source),
                );
                let deadline = Instant::now() + Duration::from_secs(4);
                while Instant::now() < deadline {
                    if be.poll_updates().into_iter().any(|(_, g, u)| {
                        g == generation && matches!(u, MediaUpdate::Metadata { .. })
                    }) {
                        return true;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                false
            };

        assert!(load_once(&mut backend, 1), "首次加载应就绪");
        assert!(backend.has_active_worker());
        backend.submit(
            MediaCommand {
                node: 202,
                generation: 1,
                request_id: 99,
                kind: MediaCommandKind::Dispose,
            },
            None,
        );
        let wait_idle = Instant::now() + Duration::from_secs(2);
        while Instant::now() < wait_idle && backend.has_active_worker() {
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(!backend.has_active_worker(), "空闲超时后后台线程应自动回收");
        assert!(load_once(&mut backend, 2), "空闲回收后再加载应自动重建");
    }

    #[test]
    fn should_poll_video_tick_keeps_polling_while_play_is_pending() {
        // 首帧已发出且 MF 尚未回调 PLAYING 期间，只要处于 pending_play 就必须维持 8ms 轮询，
        // 避免视频前两帧睡死在 rx.recv()。
        assert!(engine::should_poll_video_tick(
            false, true, false, true, true, true, false
        ));
        // 后台隐藏标签页停止视频帧轮询。
        assert!(!engine::should_poll_video_tick(
            true, true, false, true, true, true, true
        ));
        // 纯音频或静止已暂停且无 pending 命令时停止视频帧轮询。
        assert!(!engine::should_poll_video_tick(
            false, false, false, true, true, true, false
        ));
        assert!(!engine::should_poll_video_tick(
            true, false, false, true, true, false, false
        ));
        // 首帧尚未就绪（metadata 已发、frame_ready 未发）或正在 seek 时维持轮询。
        assert!(engine::should_poll_video_tick(
            false, false, false, true, false, true, false
        ));
        assert!(engine::should_poll_video_tick(
            false, false, true, true, true, true, false
        ));
    }
}

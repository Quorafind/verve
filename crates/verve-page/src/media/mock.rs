//! 跨平台可控假时钟媒体后端：用于 CI 无头端到端验证 DOM 协议、`<source>` 回退、
//! `autoplay`、`TimeRanges`、独立视频帧槽位与播放控制栏交互，无需 OS 编解码器。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use verve_dom::{MediaSettings, NodeId};

use super::mse::MseSession;
use super::mse::types::secs_to_hns;
use super::{
    CanPlay, MediaBackend, MediaByteSource, MediaCommand, MediaCommandKind, MediaTypeCheck,
    MediaUpdate, VideoFrame, VideoFrameTable,
};

/// 为特定 URL（或默认回退）配置的模拟媒体源行为。
#[derive(Clone, Debug)]
pub enum MockSource {
    /// 可成功加载并播放的媒体流。
    Ready {
        duration: f64,
        width: u32,
        height: u32,
        seekable: bool,
        /// 合成测试帧的纯色 BGRA（若 `width > 0 && height > 0` 则按当前播放时间变化亮度/颜色）。
        bgra: [u8; 4],
    },
    /// 加载失败，返回指定 `MediaError.code` (1..=4) 与消息。
    Error { code: u16, message: String },
}

struct MockPlayer {
    generation: u64,
    duration: f64,
    width: u32,
    height: u32,
    seekable: bool,
    bgra: [u8; 4],
    settings: MediaSettings,
    current_time: f64,
    playing: bool,
    ended: bool,
    last_tick: Option<Instant>,
    frame: Option<Arc<VideoFrame>>,
    mse: Option<Arc<MseSession>>,
    metadata_sent: bool,
    frame_ready_sent: bool,
}

/// 跨平台内存模拟媒体后端（支持脚本化媒体源配置、可控假时钟 `advance()` 与合成视频帧）。
pub struct MockMediaBackend {
    sources: HashMap<String, MockSource>,
    default_source: Option<MockSource>,
    supported_mimes: Arc<Vec<(String, CanPlay)>>,
    players: HashMap<NodeId, MockPlayer>,
    pending: Vec<(NodeId, u64, MediaUpdate)>,
    frame_seq: u64,
    waker: Option<verve::Waker>,
    hidden: bool,
}

impl Default for MockMediaBackend {
    fn default() -> Self {
        Self {
            sources: HashMap::new(),
            default_source: None,
            supported_mimes: Arc::new(vec![
                ("video/mp4".into(), CanPlay::Probably),
                ("audio/mp4".into(), CanPlay::Probably),
                ("audio/mpeg".into(), CanPlay::Probably),
                ("audio/wav".into(), CanPlay::Maybe),
            ]),
            players: HashMap::new(),
            pending: Vec::new(),
            frame_seq: 0,
            waker: None,
            hidden: false,
        }
    }
}

impl MockMediaBackend {
    pub fn new() -> Self {
        Self::default()
    }

    /// 配置特定 URL 的模拟响应。
    pub fn with_source(mut self, url: impl Into<String>, source: MockSource) -> Self {
        self.sources.insert(url.into(), source);
        self
    }

    /// 配置未命中精确 URL 时的默认模拟响应。
    pub fn with_default_source(mut self, source: MockSource) -> Self {
        self.default_source = Some(source);
        self
    }

    /// 覆盖支持的 MIME 列表（按前缀匹配基础类型，如 `"video/mp4"`）。
    pub fn with_supported_mimes(mut self, mimes: Vec<(String, CanPlay)>) -> Self {
        self.supported_mimes = Arc::new(mimes);
        self
    }

    /// 显式按假时钟推进 `delta` 时长，产出 `Time` / 新视频帧 / `Ended` 回执，适合确定性单元测试。
    pub fn advance(&mut self, delta: Duration) {
        let secs = delta.as_secs_f64();
        if secs <= 0. {
            return;
        }
        let mut produced = false;
        let nodes: Vec<NodeId> = self.players.keys().copied().collect();
        for node in nodes {
            let Some(player) = self.players.get_mut(&node) else {
                continue;
            };
            if !player.playing || player.ended {
                continue;
            }
            let next = (player.current_time + secs * player.settings.playback_rate).max(0.);
            if let Some(session) = &player.mse {
                session.set_playback_time(next);
            }
            if player.duration.is_finite() && next >= player.duration {
                player.current_time = player.duration;
                player.playing = false;
                player.ended = true;
                self.pending
                    .push((node, player.generation, MediaUpdate::Ended));
                produced = true;
            } else {
                player.current_time = next;
                self.pending.push((
                    node,
                    player.generation,
                    MediaUpdate::Time { current_time: next },
                ));
                if player.width > 0 && player.height > 0 {
                    self.frame_seq += 1;
                    player.frame = Some(make_solid_frame(
                        self.frame_seq,
                        player.width,
                        player.height,
                        tint_bgra(player.bgra, self.frame_seq),
                    ));
                }
                produced = true;
            }
        }
        if produced && let Some(waker) = &self.waker {
            waker();
        }
    }

    fn resolve_source(&self, url: &str) -> MockSource {
        if let Some(exact) = self.sources.get(url) {
            return exact.clone();
        }
        if let Some(default) = &self.default_source {
            return default.clone();
        }
        MockSource::Error {
            code: 4,
            message: format!("MockMediaBackend: unknown source {url}"),
        }
    }
    fn handle_load(&mut self, node: NodeId, generation: u64, src: &str, settings: MediaSettings) {
        self.players.remove(&node);
        match self.resolve_source(src) {
            MockSource::Ready {
                duration,
                width,
                height,
                seekable,
                bgra,
            } => {
                let frame = if width > 0 && height > 0 {
                    self.frame_seq += 1;
                    Some(make_solid_frame(self.frame_seq, width, height, bgra))
                } else {
                    None
                };
                self.players.insert(
                    node,
                    MockPlayer {
                        generation,
                        duration,
                        width,
                        height,
                        seekable,
                        bgra,
                        settings,
                        current_time: 0.,
                        playing: false,
                        ended: false,
                        last_tick: None,
                        frame,
                        mse: None,
                        metadata_sent: true,
                        frame_ready_sent: true,
                    },
                );
                self.pending.push((
                    node,
                    generation,
                    MediaUpdate::Metadata {
                        duration,
                        width,
                        height,
                        seekable,
                    },
                ));
                if duration.is_finite() && duration > 0. {
                    self.pending.push((
                        node,
                        generation,
                        MediaUpdate::Buffered {
                            ranges: vec![(0., duration)],
                        },
                    ));
                }
                self.pending
                    .push((node, generation, MediaUpdate::FrameReady));
            }
            MockSource::Error { code, message } => {
                self.pending
                    .push((node, generation, MediaUpdate::Error { code, message }));
            }
        }
    }

    fn handle_seek(&mut self, node: NodeId, generation: u64, request_id: u64, current_time: f64) {
        let Some(player) = self
            .players
            .get_mut(&node)
            .filter(|p| p.generation == generation)
        else {
            return;
        };
        if !player.seekable {
            self.pending.push((
                node,
                generation,
                MediaUpdate::CommandFailed {
                    request_id,
                    message: "source not seekable".into(),
                },
            ));
            return;
        }
        let clamped = current_time.clamp(0., player.duration);
        player.current_time = clamped;
        player.ended = false;
        if let Some(session) = &player.mse {
            session.seek_all(secs_to_hns(clamped));
        }
        if player.width > 0 && player.height > 0 {
            self.frame_seq += 1;
            player.frame = Some(make_solid_frame(
                self.frame_seq,
                player.width,
                player.height,
                tint_bgra(player.bgra, self.frame_seq),
            ));
        }
        self.pending.push((
            node,
            generation,
            MediaUpdate::Seeked {
                request_id,
                current_time: clamped,
            },
        ));
    }
    fn handle_play(&mut self, node: NodeId, generation: u64, request_id: u64) {
        if let Some(player) = self
            .players
            .get_mut(&node)
            .filter(|p| p.generation == generation)
        {
            player.playing = true;
            player.ended = false;
            player.last_tick = Some(Instant::now());
            self.pending
                .push((node, generation, MediaUpdate::Playing { request_id }));
        } else {
            self.pending.push((
                node,
                generation,
                MediaUpdate::CommandFailed {
                    request_id,
                    message: "mock player not loaded".into(),
                },
            ));
        }
    }

    fn handle_pause(&mut self, node: NodeId, generation: u64, request_id: u64) {
        if let Some(player) = self
            .players
            .get_mut(&node)
            .filter(|p| p.generation == generation)
        {
            player.playing = false;
            player.last_tick = None;
            self.pending
                .push((node, generation, MediaUpdate::Paused { request_id }));
        }
    }

    fn handle_load_mse(
        &mut self,
        node: NodeId,
        generation: u64,
        source_id: u32,
        settings: MediaSettings,
    ) {
        if let Some(old) = self.players.remove(&node)
            && let Some(session) = old.mse
        {
            session.shutdown();
        }
        self.players.insert(
            node,
            MockPlayer {
                generation,
                duration: f64::INFINITY,
                width: 0,
                height: 0,
                seekable: true,
                bgra: [0x20, 0xA0, 0xE0, 0xFF],
                settings,
                current_time: 0.,
                playing: false,
                ended: false,
                last_tick: None,
                frame: None,
                mse: Some(MseSession::new(source_id)),
                metadata_sent: false,
                frame_ready_sent: false,
            },
        );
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
                if let Some(session) = self.mse_of(node, generation) {
                    session.add_source_buffer(buffer_id, &mime);
                }
            }
            MediaCommandKind::MseRemoveSourceBuffer { buffer_id, .. } => {
                if let Some(session) = self.mse_of(node, generation) {
                    session.remove_source_buffer(buffer_id);
                }
            }
            MediaCommandKind::MseAbort { buffer_id, .. } => {
                if let Some(session) = self.mse_of(node, generation) {
                    session.abort(buffer_id);
                }
            }
            MediaCommandKind::MseChangeType {
                buffer_id, mime, ..
            } => {
                if let Some(session) = self.mse_of(node, generation) {
                    session.change_type(buffer_id, &mime);
                }
            }
            MediaCommandKind::MseSetDuration { duration, .. } => {
                if let Some(session) = self.mse_of(node, generation) {
                    session.set_duration(duration);
                }
                if let Some(p) = self
                    .players
                    .get_mut(&node)
                    .filter(|p| p.generation == generation)
                {
                    p.duration = duration;
                }
            }
            MediaCommandKind::MseEndOfStream { error, .. } => {
                if let Some(session) = self.mse_of(node, generation) {
                    session.end_of_stream(error);
                    self.sync_mse_readiness(node, generation, &session);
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
                request_id,
                source_id,
                buffer_id,
                mode,
                timestamp_offset,
                append_window_start,
                append_window_end,
                &data,
            ),
            MediaCommandKind::MseRemoveRange {
                source_id,
                buffer_id,
                start,
                end,
            } => self.handle_mse_remove(
                node, generation, request_id, source_id, buffer_id, start, end,
            ),
            _ => {}
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_mse_append(
        &mut self,
        node: NodeId,
        generation: u64,
        request_id: u64,
        source_id: u32,
        buffer_id: u32,
        mode: verve_dom::AppendMode,
        timestamp_offset: f64,
        append_window_start: f64,
        append_window_end: f64,
        data: &[u8],
    ) {
        let Some(session) = self.mse_of(node, generation) else {
            return;
        };
        let update = match session.append_buffer(
            buffer_id,
            mode,
            timestamp_offset,
            append_window_start,
            append_window_end,
            data,
        ) {
            Ok(out) => MediaUpdate::MseBufferUpdated {
                source_id,
                buffer_id,
                request_id,
                buffered: out.buffered,
                timestamp_offset: out.timestamp_offset,
                active: out.active,
                duration: out.duration,
            },
            Err(fail) => MediaUpdate::MseBufferError {
                source_id,
                buffer_id,
                request_id,
                kind: fail.kind,
                message: fail.message,
            },
        };
        self.pending.push((node, generation, update));
        self.sync_mse_readiness(node, generation, &session);
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_mse_remove(
        &mut self,
        node: NodeId,
        generation: u64,
        request_id: u64,
        source_id: u32,
        buffer_id: u32,
        start: f64,
        end: f64,
    ) {
        if let Some(session) = self.mse_of(node, generation)
            && let Some(out) = session.remove_range(buffer_id, start, end)
        {
            self.pending.push((
                node,
                generation,
                MediaUpdate::MseBufferUpdated {
                    source_id,
                    buffer_id,
                    request_id,
                    buffered: out.buffered,
                    timestamp_offset: None,
                    active: out.active,
                    duration: out.duration,
                },
            ));
        }
    }

    fn mse_of(&self, node: NodeId, generation: u64) -> Option<Arc<MseSession>> {
        self.players
            .get(&node)
            .filter(|p| p.generation == generation)
            .and_then(|p| p.mse.clone())
    }

    fn sync_mse_readiness(&mut self, node: NodeId, generation: u64, session: &Arc<MseSession>) {
        let Some(player) = self
            .players
            .get_mut(&node)
            .filter(|p| p.generation == generation)
        else {
            return;
        };
        if session.is_topology_ready() {
            let (w, h) = session.video_dimensions();
            let dur = session.effective_duration().unwrap_or(f64::INFINITY);
            let dims_changed = player.width != w || player.height != h;
            let dur_changed = (player.duration - dur).abs() > 1e-6 && dur.is_finite();
            player.width = w;
            player.height = h;
            if dur.is_finite() {
                player.duration = dur;
            }
            if !player.metadata_sent || dims_changed || dur_changed {
                player.metadata_sent = true;
                self.pending.push((
                    node,
                    generation,
                    MediaUpdate::Metadata {
                        duration: player.duration,
                        width: w,
                        height: h,
                        seekable: true,
                    },
                ));
            }
        }
        if player.metadata_sent
            && !player.frame_ready_sent
            && !session.overall_buffered().is_empty()
        {
            player.frame_ready_sent = true;
            if player.width > 0 && player.height > 0 {
                self.frame_seq += 1;
                player.frame = Some(make_solid_frame(
                    self.frame_seq,
                    player.width,
                    player.height,
                    player.bgra,
                ));
            }
            self.pending
                .push((node, generation, MediaUpdate::FrameReady));
        }
    }
}

impl MediaBackend for MockMediaBackend {
    fn set_waker(&mut self, waker: Option<verve::Waker>) {
        self.waker = waker;
    }

    fn can_play_type(&self, mime: &str) -> CanPlay {
        match_mime(&self.supported_mimes, mime)
    }

    fn capability_checker(&self) -> MediaTypeCheck {
        let table = Arc::clone(&self.supported_mimes);
        Arc::new(move |mime| match_mime(&table, mime))
    }

    fn submit(&mut self, command: MediaCommand, _source: Option<MediaByteSource>) {
        let (node, generation, req) = (command.node, command.generation, command.request_id);
        match command.kind {
            MediaCommandKind::Load { src, settings } => {
                self.handle_load(node, generation, &src, settings);
            }
            MediaCommandKind::Play => self.handle_play(node, generation, req),
            MediaCommandKind::Pause => self.handle_pause(node, generation, req),
            MediaCommandKind::Seek { current_time } => {
                self.handle_seek(node, generation, req, current_time);
            }
            MediaCommandKind::SetMuted { muted } => {
                if let Some(p) = self
                    .players
                    .get_mut(&node)
                    .filter(|p| p.generation == generation)
                {
                    p.settings.muted = muted;
                }
            }
            MediaCommandKind::SetLoop { looping } => {
                if let Some(p) = self
                    .players
                    .get_mut(&node)
                    .filter(|p| p.generation == generation)
                {
                    p.settings.looping = looping;
                }
            }
            MediaCommandKind::SetPlaybackRate { rate } => {
                if let Some(p) = self
                    .players
                    .get_mut(&node)
                    .filter(|p| p.generation == generation)
                {
                    p.settings.playback_rate = rate;
                }
            }
            MediaCommandKind::SetVolume { volume } => {
                if let Some(p) = self
                    .players
                    .get_mut(&node)
                    .filter(|p| p.generation == generation)
                {
                    p.settings.volume = volume;
                }
            }
            MediaCommandKind::Dispose => {
                if self
                    .players
                    .get(&node)
                    .is_some_and(|p| p.generation == generation)
                    && let Some(old) = self.players.remove(&node)
                    && let Some(session) = old.mse
                {
                    session.shutdown();
                }
            }
            other => self.handle_mse_command(node, generation, req, other),
        }
    }

    fn poll_updates(&mut self) -> Vec<(NodeId, u64, MediaUpdate)> {
        std::mem::take(&mut self.pending)
    }

    fn video_frame(&self, node: NodeId) -> Option<Arc<VideoFrame>> {
        self.players.get(&node)?.frame.clone()
    }

    fn snapshot_frames(&self) -> VideoFrameTable {
        let frames = self
            .players
            .iter()
            .filter_map(|(&node, player)| Some((node, Arc::clone(player.frame.as_ref()?))))
            .collect();
        VideoFrameTable::new(frames)
    }

    fn tick(&mut self, now: Instant) -> Option<Duration> {
        let mut any_playing = false;
        let nodes: Vec<NodeId> = self.players.keys().copied().collect();
        for node in nodes {
            let Some(player) = self.players.get_mut(&node) else {
                continue;
            };
            if !player.playing || player.ended {
                continue;
            }
            any_playing = true;
            let elapsed = player
                .last_tick
                .map_or(Duration::ZERO, |prev| now.saturating_duration_since(prev));
            if elapsed >= Duration::from_millis(33) {
                player.last_tick = Some(now);
                let next =
                    player.current_time + elapsed.as_secs_f64() * player.settings.playback_rate;
                if player.duration.is_finite() && next >= player.duration {
                    player.current_time = player.duration;
                    player.playing = false;
                    player.ended = true;
                    self.pending
                        .push((node, player.generation, MediaUpdate::Ended));
                } else {
                    player.current_time = next;
                    self.pending.push((
                        node,
                        player.generation,
                        MediaUpdate::Time { current_time: next },
                    ));
                    if !self.hidden && player.width > 0 && player.height > 0 {
                        self.frame_seq += 1;
                        player.frame = Some(make_solid_frame(
                            self.frame_seq,
                            player.width,
                            player.height,
                            tint_bgra(player.bgra, self.frame_seq),
                        ));
                    }
                }
            }
        }
        any_playing.then_some(Duration::from_millis(33))
    }

    fn set_hidden(&mut self, hidden: bool) {
        self.hidden = hidden;
    }
}

fn match_mime(table: &[(String, CanPlay)], mime: &str) -> CanPlay {
    let base = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let has_codecs = mime.to_ascii_lowercase().contains("codecs=");
    for (entry, level) in table {
        if entry.eq_ignore_ascii_case(&base) {
            return match (*level, has_codecs) {
                (CanPlay::Probably, true) => CanPlay::Probably,
                (CanPlay::Probably, false) => CanPlay::Maybe,
                (other, _) => other,
            };
        }
    }
    CanPlay::No
}

fn make_solid_frame(seq: u64, width: u32, height: u32, bgra: [u8; 4]) -> Arc<VideoFrame> {
    let count = (width as usize).saturating_mul(height as usize);
    let mut pixels = Vec::with_capacity(count * 4);
    for _ in 0..count {
        pixels.extend_from_slice(&bgra);
    }
    Arc::new(VideoFrame {
        seq,
        width,
        height,
        pixels: Arc::from(pixels),
    })
}

fn tint_bgra(base: [u8; 4], seq: u64) -> [u8; 4] {
    let delta = ((seq % 64) * 2) as u8;
    [base[0].wrapping_add(delta), base[1], base[2], base[3]]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{MediaFetchBroker, UnsupportedMedia, pump_media};
    use verve::Runtime;
    use verve_dom::{AutoplayPolicy, Options};

    fn eval_str(runtime: &mut Runtime, code: &str) -> String {
        let value = runtime.eval(code).expect("evals");
        verve::native::text_of(&value, runtime.context()).expect("text")
    }

    #[test]
    fn mock_backend_drives_source_fallback_playback_clock_and_video_frames() {
        let mut backend = MockMediaBackend::new()
            .with_source(
                "https://demo.test/bad.mp4",
                MockSource::Error {
                    code: 3,
                    message: "decode failed".into(),
                },
            )
            .with_source(
                "https://demo.test/ok.mp4",
                MockSource::Ready {
                    duration: 3.0,
                    width: 16,
                    height: 8,
                    seekable: true,
                    bgra: [0, 255, 0, 255],
                },
            );
        let mut runtime = Runtime::new();
        let doc = verve_dom::install(
            &mut runtime,
            Options {
                url: "https://demo.test/index.html".into(),
                autoplay_policy: AutoplayPolicy::AllowMuted,
                media_can_play: Some(backend.capability_checker()),
                ..Options::default()
            },
        )
        .expect("installs");
        eval_str(
            &mut runtime,
            r#"
            globalThis.v = document.createElement('video');
            v.muted = true; v.autoplay = true;
            const s1 = document.createElement('source'); s1.src = 'bad.mp4'; s1.type = 'video/mp4';
            const s2 = document.createElement('source'); s2.src = 'ok.mp4'; s2.type = 'video/mp4';
            v.append(s1, s2); document.body.append(v);
            "#,
        );
        let broker = MediaFetchBroker::new();
        let (active, err) = pump_media(&doc, &mut runtime, &broker, &mut backend);
        assert!(active && err.is_none());
        assert_eq!(
            eval_str(
                &mut runtime,
                "[v.paused, v.readyState, v.videoWidth, v.videoHeight, v.currentSrc].join('|')",
            ),
            "false|3|16|8|https://demo.test/ok.mp4"
        );
        let first_seq = backend
            .snapshot_frames()
            .iter()
            .next()
            .expect("frame")
            .1
            .seq;

        backend.advance(Duration::from_secs(1));
        pump_media(&doc, &mut runtime, &broker, &mut backend);
        let second_seq = backend
            .snapshot_frames()
            .iter()
            .next()
            .expect("frame")
            .1
            .seq;
        assert!(second_seq > first_seq);
        assert_eq!(eval_str(&mut runtime, "v.currentTime"), "1");

        backend.advance(Duration::from_secs(5));
        pump_media(&doc, &mut runtime, &broker, &mut backend);
        assert_eq!(
            eval_str(&mut runtime, "[v.ended, v.paused].join('|')"),
            "true|true"
        );
    }

    #[test]
    fn unsupported_backend_settles_play_promise_instead_of_hanging() {
        let mut backend = UnsupportedMedia::new();
        let broker = MediaFetchBroker::new();
        let mut runtime = Runtime::new();
        let doc = verve_dom::install(
            &mut runtime,
            Options {
                url: "https://demo.test/index.html".into(),
                media_can_play: Some(backend.capability_checker()),
                ..Options::default()
            },
        )
        .expect("installs");
        runtime
            .eval(
                r#"
                globalThis.outcome = 'pending';
                globalThis.v = document.createElement('video');
                v.muted = true;
                v.src = 'clip.mp4';
                document.body.append(v);
                v.play().then(() => outcome = 'ok', e => outcome = e.name);
                "#,
            )
            .expect("evals");
        pump_media(&doc, &mut runtime, &broker, &mut backend);
        runtime.run_microtasks();
        let status = runtime
            .eval("[outcome, v.networkState, v.error ? v.error.code : 0].join('|')")
            .expect("reads");
        assert_eq!(
            verve::native::text_of(&status, runtime.context()).expect("text"),
            "NotSupportedError|3|4"
        );
    }
}

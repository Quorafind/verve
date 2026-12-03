//! 阶段 M2 单元测试：fMP4 增量解封装、AVCC/HVCC→Annex-B、esds/dOps、双轨同步、
//! GOP Seek、ABR 格式切换、配额驱逐与 `MockMediaBackend` 无头全链路测试。

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use verve_dom::{AppendMode, MseErrorKind, Options};

use super::codec_cfg::{parse_dops, parse_hvcc};
use super::fmp4::Fmp4Parser;
use super::test_fmp4::{
    AAC_LC_48K_STEREO_SILENCE, TestSample, audio_init_segment, h264_avcc_idr_frame, media_segment,
    video_init_segment,
};
use super::types::{
    AudioCodec, HNS_PER_SEC, ParsedSegment, SegmentParser, TrackCodec, TrackKind, VideoCodec,
};
use super::{MseSession, SamplePull};
use crate::media::{MediaBackend, MediaFetchBroker, MockMediaBackend, pump_media};

fn fake_non_idr_avcc(payload_byte: u8, size: usize) -> Vec<u8> {
    let mut nal = vec![0x41u8]; // H.264 non-IDR slice (type=1)
    nal.resize(size.max(2), payload_byte);
    let mut out = Vec::with_capacity(4 + nal.len());
    out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
    out.extend_from_slice(&nal);
    out
}

#[test]
fn fmp4_incremental_chunked_parse_and_annex_b_conversion() {
    let init = video_init_segment(1, 90_000, 64, 64, 90_000);
    let idr = h264_avcc_idr_frame(64, 64, 128, 128, 128, 0);
    let p_frame = fake_non_idr_avcc(0xAA, 16);
    let seg = media_segment(
        1,
        1,
        0,
        &[
            TestSample {
                duration: 3_000,
                is_keyframe: true,
                cto: 3_000,
                data: &idr,
            },
            TestSample {
                duration: 3_000,
                is_keyframe: false,
                cto: -1_500, // 验证 trun v1 带符号负 CTO
                data: &p_frame,
            },
        ],
    );
    let full = [init, seg].concat();
    let mut parser = Fmp4Parser::new();
    let mut outputs = Vec::new();
    // 故意按 7 字节跨 Box 边界切碎喂入
    for chunk in full.chunks(7) {
        outputs.extend(parser.push(chunk).expect("incremental parse"));
    }
    assert_eq!(outputs.len(), 2);
    let ParsedSegment::Init {
        duration_secs,
        tracks,
    } = &outputs[0]
    else {
        panic!("expected init segment");
    };
    assert!((duration_secs.expect("duration") - 1.0).abs() < 1e-6);
    assert_eq!(tracks.len(), 1);
    assert_eq!((tracks[0].width, tracks[0].height), (64, 64));
    let TrackCodec::Video(VideoCodec::H264 { annex_b_header, .. }) = &tracks[0].codec else {
        panic!("expected H264");
    };
    assert!(annex_b_header.starts_with(&[0, 0, 0, 1, 0x67]));

    let ParsedSegment::Media { samples_by_track } = &outputs[1] else {
        panic!("expected media segment");
    };
    let samples = &samples_by_track[0].1;
    assert_eq!(samples.len(), 2);
    // 关键帧必须自动前置 Annex-B SPS+PPS
    assert!(samples[0].is_keyframe);
    assert!(samples[0].data.starts_with(annex_b_header));
    assert!((samples[0].pts_secs - (3_000.0 / 90_000.0)).abs() < 1e-6);
    // 非关键帧转为 Annex-B 起始码但不重复前置 SPS+PPS，且负 CTO 生效
    assert!(!samples[1].is_keyframe);
    assert!(samples[1].data.starts_with(&[0, 0, 0, 1, 0x41]));
    assert!((samples[1].pts_secs - (1_500.0 / 90_000.0)).abs() < 1e-6);
}

#[test]
fn parses_aac_heaac_waveinfo_opus_head_and_hevc_hvcc() {
    let init = audio_init_segment(2, 48_000, 2, 48_000);
    let mut parser = Fmp4Parser::new();
    let segs = parser.push(&init).expect("parse audio init");
    let ParsedSegment::Init { tracks, .. } = &segs[0] else {
        panic!("expected init");
    };
    assert_eq!(tracks[0].kind, TrackKind::Audio);
    assert_eq!((tracks[0].sample_rate, tracks[0].channels), (48_000, 2));
    let TrackCodec::Audio(AudioCodec::Aac {
        audio_specific_config,
        heaac_waveinfo_user_data,
    }) = &tracks[0].codec
    else {
        panic!("expected AAC");
    };
    assert_eq!(audio_specific_config.as_ref(), &[0x11, 0x90]);
    // 12 字节 HEAACWAVEINFO (wPayloadType=0, profile=0xFE) + 2 字节 ASC
    assert_eq!(heaac_waveinfo_user_data.len(), 14);
    assert_eq!(&heaac_waveinfo_user_data[0..4], &[0x00, 0x00, 0xFE, 0x00]);
    assert_eq!(&heaac_waveinfo_user_data[12..14], &[0x11, 0x90]);

    // 验证 dOps -> RFC 7845 OpusHead
    let dops = [0u8, 2, 0x01, 0x38, 0, 0, 0xBB, 0x80, 0, 0, 0];
    let (AudioCodec::Opus { opus_head }, ch) = parse_dops(&dops).expect("parse dOps") else {
        panic!("expected Opus");
    };
    assert_eq!(ch, 2);
    assert_eq!(&opus_head[0..8], b"OpusHead");
    assert_eq!(opus_head[8], 1);
    assert_eq!(opus_head[9], 2);

    // 验证最小 hvcC -> VPS/SPS/PPS Annex-B 头
    let mut hvcc = vec![0u8; 23];
    hvcc[21] = 0xFF; // 4-byte NAL len
    hvcc[22] = 1; // 1 array (SPS, type=33)
    hvcc.push(33);
    hvcc.extend_from_slice(&1u16.to_be_bytes());
    hvcc.extend_from_slice(&3u16.to_be_bytes());
    hvcc.extend_from_slice(&[0x42, 0x01, 0x01]);
    let VideoCodec::Hevc {
        annex_b_header,
        sps,
        ..
    } = parse_hvcc(&hvcc).expect("parse hvcC")
    else {
        panic!("expected Hevc");
    };
    assert_eq!(sps.len(), 1);
    assert_eq!(annex_b_header.as_ref(), &[0, 0, 0, 1, 0x42, 0x01, 0x01]);
}

fn append_two_quality_segments(session: &MseSession, buffer_id: u32) {
    let idr_360 = h264_avcc_idr_frame(64, 48, 100, 128, 128, 0);
    let p_360 = fake_non_idr_avcc(0x11, 20);
    let seg1 = media_segment(
        1,
        1,
        0,
        &[
            TestSample {
                duration: 500,
                is_keyframe: true,
                cto: 0,
                data: &idr_360,
            },
            TestSample {
                duration: 500,
                is_keyframe: false,
                cto: 0,
                data: &p_360,
            },
        ],
    );
    session
        .append_buffer(
            buffer_id,
            AppendMode::Segments,
            0.,
            0.,
            f64::INFINITY,
            &seg1,
        )
        .expect("seg1");

    let v_init_720 = video_init_segment(1, 1_000, 128, 96, 2_000);
    let idr_720 = h264_avcc_idr_frame(128, 96, 200, 128, 128, 1);
    let seg2 = media_segment(
        2,
        1,
        1_000,
        &[TestSample {
            duration: 1_000,
            is_keyframe: true,
            cto: 0,
            data: &idr_720,
        }],
    );
    session
        .append_buffer(
            buffer_id,
            AppendMode::Segments,
            0.,
            0.,
            f64::INFINITY,
            &[v_init_720, seg2].concat(),
        )
        .expect("abr seg2");
}

#[test]
fn dual_track_topology_sync_seek_underrun_and_abr_switch() {
    let session = MseSession::new(1);
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = Arc::clone(&wakes);
    session.set_on_change(Some(Arc::new(move || {
        wakes_cb.fetch_add(1, Ordering::Relaxed);
    })));
    session.add_source_buffer(10, "video/mp4");
    session.add_source_buffer(11, "audio/mp4");

    let v_init_360 = video_init_segment(1, 1_000, 64, 48, 2_000);
    session
        .append_buffer(10, AppendMode::Segments, 0., 0., f64::INFINITY, &v_init_360)
        .expect("v init");
    assert!(!session.is_topology_ready());

    let a_init = audio_init_segment(1, 48_000, 2, 96_000);
    session
        .append_buffer(11, AppendMode::Segments, 0., 0., f64::INFINITY, &a_init)
        .expect("a init");
    assert!(session.is_topology_ready());
    let streams = session.streams_snapshot();
    assert_eq!(streams.len(), 2);
    let v_sid = streams[0].stream_id;

    assert!(matches!(
        session.pull_sample(v_sid),
        SamplePull::WaitForData
    ));
    append_two_quality_segments(&session, 10);

    for _ in 0..2 {
        assert!(matches!(
            session.pull_sample(v_sid),
            SamplePull::Sample {
                new_config: None,
                ..
            }
        ));
    }
    match session.pull_sample(v_sid) {
        SamplePull::Sample {
            sample,
            new_config: Some(cfg),
        } => {
            assert_eq!(sample.pts_100ns, HNS_PER_SEC);
            assert_eq!((cfg.width, cfg.height, cfg.config_generation), (128, 96, 2));
        }
        other => panic!("expected ABR format change sample, got {other:?}"),
    }

    session.seek_all(HNS_PER_SEC * 7 / 10);
    match session.pull_sample(v_sid) {
        SamplePull::Sample { sample, .. } => {
            assert!(sample.is_keyframe);
            assert_eq!(sample.pts_100ns, 0);
        }
        other => panic!("expected keyframe at 0, got {other:?}"),
    }

    session.end_of_stream(None);
    let _ = session.pull_sample(v_sid);
    let _ = session.pull_sample(v_sid);
    assert!(matches!(
        session.pull_sample(v_sid),
        SamplePull::EndOfStream
    ));
    assert!(wakes.load(Ordering::Relaxed) >= 4);
}

#[test]
fn sequence_mode_remove_and_quota_eviction() {
    let session = MseSession::new(2);
    session.add_source_buffer(1, "audio/mp4");
    let a_init = audio_init_segment(1, 1_000, 2, 0);
    session
        .append_buffer(1, AppendMode::Sequence, 0., 0., f64::INFINITY, &a_init)
        .expect("init");

    // Sequence 模式：连续两段都从内部 dts=0 开始，应自动拼成 [0, 1) 与 [1, 2)
    let payload_a = vec![0x55u8; 64];
    let seg = media_segment(
        1,
        1,
        0,
        &[TestSample {
            duration: 1_000,
            is_keyframe: true,
            cto: 0,
            data: &payload_a,
        }],
    );
    let out1 = session
        .append_buffer(1, AppendMode::Sequence, 0., 0., f64::INFINITY, &seg)
        .expect("seq 1");
    assert_eq!(out1.buffered, vec![(0.0, 1.0)]);
    let out2 = session
        .append_buffer(1, AppendMode::Sequence, 0., 0., f64::INFINITY, &seg)
        .expect("seq 2");
    assert_eq!(out2.timestamp_offset, Some(1.0));
    assert_eq!(out2.buffered, vec![(0.0, 2.0)]);

    // 限制配额为 128 字节（正好装 2 帧 64B），播放点设在 1.5s，再追加 1 帧 64B 应自动驱逐 0s 旧 GOP
    session.set_buffer_quota(1, 128);
    session.set_playback_time(1.5);
    let out3 = session
        .append_buffer(1, AppendMode::Sequence, 1.0, 0., f64::INFINITY, &seg)
        .expect("evict old gop");
    assert_eq!(out3.buffered, vec![(1.0, 3.0)]);

    // 播放点在中间且单帧超过配额时必须回报 QuotaExceeded
    let huge = vec![0x77u8; 200];
    let huge_seg = media_segment(
        2,
        1,
        3_000,
        &[TestSample {
            duration: 1_000,
            is_keyframe: true,
            cto: 0,
            data: &huge,
        }],
    );
    let err = session
        .append_buffer(1, AppendMode::Segments, 0., 0., f64::INFINITY, &huge_seg)
        .expect_err("must exceed quota");
    assert_eq!(err.kind, MseErrorKind::QuotaExceeded);

    // remove(1.0, 2.0) 仅留下 [2.0, 3.0]
    let after_rm = session.remove_range(1, 1.0, 2.0).expect("remove");
    assert_eq!(after_rm.buffered, vec![(2.0, 3.0)]);
}

fn eval_str(runtime: &mut verve::Runtime, code: &str) -> String {
    let val = runtime.eval(code).expect("eval");
    val.to_string(runtime.context())
        .expect("to_string")
        .to_std_string_escaped()
}

fn build_e2e_fmp4_pair() -> (Vec<u8>, Vec<u8>) {
    let v_init = video_init_segment(1, 1_000, 64, 64, 2_000);
    let idr = h264_avcc_idr_frame(64, 64, 120, 128, 128, 0);
    let v_seg = media_segment(
        1,
        1,
        0,
        &[
            TestSample {
                duration: 1_000,
                is_keyframe: true,
                cto: 0,
                data: &idr,
            },
            TestSample {
                duration: 1_000,
                is_keyframe: true,
                cto: 0,
                data: &idr,
            },
        ],
    );
    let a_init = audio_init_segment(1, 48_000, 2, 96_000);
    let a_seg = media_segment(
        1,
        1,
        0,
        &[
            TestSample {
                duration: 48_000,
                is_keyframe: true,
                cto: 0,
                data: AAC_LC_48K_STEREO_SILENCE,
            },
            TestSample {
                duration: 48_000,
                is_keyframe: true,
                cto: 0,
                data: AAC_LC_48K_STEREO_SILENCE,
            },
        ],
    );
    ([v_init, v_seg].concat(), [a_init, a_seg].concat())
}

#[test]
fn headless_mock_backend_plays_real_fmp4_end_to_end() {
    let mut backend = MockMediaBackend::new();
    let mut runtime = verve::Runtime::new();
    let document = verve_dom::install(
        &mut runtime,
        Options {
            url: "https://mse.test/player".into(),
            media_can_play: Some(backend.capability_checker()),
            ..Options::default()
        },
    )
    .expect("install");
    let broker = MediaFetchBroker::new();
    let (v_bytes, a_bytes) = build_e2e_fmp4_pair();

    let script = format!(
        r#"
        globalThis.v = document.createElement('video');
        document.body.append(v);
        globalThis.ms = new MediaSource();
        globalThis.done = 0;
        ms.addEventListener('sourceopen', () => {{
            const vsb = ms.addSourceBuffer('video/mp4; codecs="avc1.42E01E"');
            const asb = ms.addSourceBuffer('audio/mp4; codecs="mp4a.40.2"');
            const finish = () => {{ if (++globalThis.done === 2) ms.endOfStream(); }};
            vsb.addEventListener('updateend', finish);
            asb.addEventListener('updateend', finish);
            vsb.appendBuffer(new Uint8Array({v_bytes:?}));
            asb.appendBuffer(new Uint8Array({a_bytes:?}));
        }});
        v.src = URL.createObjectURL(ms);
        "#
    );
    runtime.eval(&script).expect("eval");
    runtime.run_microtasks();
    let (_, err) = pump_media(&document, &mut runtime, &broker, &mut backend);
    assert!(err.is_none(), "pump error: {err:?}");

    assert_eq!(
        eval_str(
            &mut runtime,
            "[ms.readyState,v.readyState,v.videoWidth,v.videoHeight,v.buffered.end(0)].join(',')"
        ),
        "ended,3,64,64,2"
    );

    runtime.eval("v.muted = true; v.play();").expect("play");
    runtime.run_microtasks();
    let _ = pump_media(&document, &mut runtime, &broker, &mut backend);
    assert_eq!(eval_str(&mut runtime, "String(v.paused)"), "false");

    backend.advance(Duration::from_secs(3));
    let _ = pump_media(&document, &mut runtime, &broker, &mut backend);
    assert_eq!(eval_str(&mut runtime, "String(v.ended)"), "true");
    assert!(!backend.snapshot_frames().is_empty());
}

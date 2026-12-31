//! Windows 专项。Media Foundation 从内存解码无声 H.264，GPUI 用窗口的 D3D11
//! 管线合成到离屏目标。正常绘制只读取合成结果，另测显式快照和设备降级。
#![cfg(all(windows, feature = "gpui"))]

use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{AppContext, HeadlessAppContext, px, size};
use verve_dom::{MediaCommand, MediaCommandKind, MediaSettings, MediaUpdate, NodeId, Rect};
use verve_layout::{BoxItem, DisplayList, ObjectFit, PaintItem};
use verve_page::media::windows::WindowsMediaBackend;
use verve_page::media::{MediaBackend, MediaByteSource, VideoFrameTable, VideoOutput, VideoSample};
use verve_webview::DomView;

const VIDEO: NodeId = 42;

fn clip() -> MediaByteSource {
    let dir = tempfile::tempdir().expect("temporary MP4 directory");
    let path = dir.path().join("colors.mp4");
    let out = Command::new("ffmpeg")
        .args(["-nostdin", "-loglevel", "error", "-f", "lavfi", "-i"])
        .arg("color=blue:s=128x96:r=12:d=3,drawbox=x=64:y=0:w=64:h=96:color=red:t=fill")
        .args([
            "-an",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "+faststart",
        ])
        .arg(&path)
        .output()
        .expect("ffmpeg with libx264");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let bytes = std::fs::read(path).expect("read test MP4");
    MediaByteSource::from_memory(Arc::from(bytes), Some("video/mp4".into()))
}

fn start(backend: &mut WindowsMediaBackend, format: VideoOutput) {
    let live = backend.live_video_frames().expect("live video channel");
    live.request_textures(format);
    let command = |request_id, kind| MediaCommand {
        node: VIDEO,
        generation: 1,
        request_id,
        kind,
    };
    let load = MediaCommandKind::Load {
        src: "blob:verve-test/colors.mp4".into(),
        settings: MediaSettings {
            muted: true,
            ..Default::default()
        },
    };
    backend.submit(command(1, load), Some(clip()));
    backend.submit(command(2, MediaCommandKind::Play), None);
}

fn decode(backend: &mut WindowsMediaBackend, revision: &mut u64) -> VideoFrameTable {
    let live = backend.live_video_frames().expect("live video channel");
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        for (_, _, update) in backend.poll_updates() {
            if let MediaUpdate::Error { code, message } = update {
                panic!("Media Foundation error {code}: {message}");
            }
        }
        if let Some((frames, _)) = live.take_if_changed(revision)
            && frames.sample(VIDEO).is_some()
        {
            return frames;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("Media Foundation produced no frame within 10 seconds");
}

fn page() -> Arc<DisplayList> {
    Arc::new(DisplayList {
        revision: 1,
        items: vec![
            PaintItem::Video {
                node: VIDEO,
                bounds: Rect::new(16., 16., 128., 96.),
                clip: Rect::new(32., 16., 112., 96.),
                fit: ObjectFit::Fill,
            },
            PaintItem::Box(Box::new(BoxItem::solid(
                VIDEO + 1,
                Rect::new(64., 48., 32., 32.),
                [0.; 4],
                [0., 1., 0., 1.],
            ))),
        ]
        .into(),
        ..Default::default()
    })
}

#[test]
#[ignore = "需要 Windows Media Foundation、D3D11 共享纹理和本地 ffmpeg/libx264"]
fn gpui_draws_mf_texture_without_video_readback() {
    draw_video(VideoOutput::Nv12, false);
    draw_video(VideoOutput::Bgra, false);
}

#[test]
#[ignore = "需要 Windows Media Foundation、D3D11 共享纹理和本地 ffmpeg/libx264"]
fn gpui_replays_imported_mf_textures_and_returns_release_values() {
    draw_video(VideoOutput::Nv12, true);
    draw_video(VideoOutput::Bgra, true);
}

fn import_frame(
    frames: VideoFrameTable,
    returned: &Arc<std::sync::atomic::AtomicU64>,
) -> VideoFrameTable {
    let Some(VideoSample::Texture(frame)) = frames.sample(VIDEO) else {
        panic!("missing shared texture");
    };
    let source = frame.clone();
    let count = returned.clone();
    let imported = verve_page::media::SharedVideoFrame::from_imported_handles(
        frame.seq,
        frame.width,
        frame.height,
        frame.bt601,
        if frame.is_nv12() {
            VideoOutput::Nv12
        } else {
            VideoOutput::Bgra
        },
        frame
            .texture_handle()
            .try_clone_to_owned()
            .expect("duplicate the video texture handle for GPU import"),
        frame
            .ready_handle()
            .try_clone_to_owned()
            .expect("duplicate the video ready handle for GPU import"),
        frame
            .release_handle()
            .try_clone_to_owned()
            .expect("duplicate the video release handle for GPU import"),
        frame.ready_value(),
        frame.release_value(),
        Some(Arc::new(|| panic!("GPUI rejected the imported texture"))),
        Some(Box::new(move |value| {
            if value > source.release_value() && value != u64::MAX {
                count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            source.record_release(value);
        })),
    );
    VideoFrameTable::from_samples([(VIDEO, VideoSample::Texture(imported))].into())
}

fn open_video_window(
    app: &mut HeadlessAppContext,
    frames: VideoFrameTable,
) -> gpui::WindowHandle<DomView> {
    let window = app
        .open_window(size(px(160.), px(128.)), |_, cx| {
            cx.new(|_| {
                let mut view = DomView::new(Some(verve_webview::white()));
                view.show(page());
                assert!(view.show_live_videos(frames, &[]));
                view
            })
        })
        .expect("open GPUI D3D11 window");
    app.update_window(window.into(), |_, window, cx| {
        window.refresh();
        window.draw(cx).clear(cx);
    })
    .expect("draw video");
    app.run_until_parked();
    window
}

fn draw_video(format: VideoOutput, imported: bool) {
    let returned = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let receive = |frames| {
        if imported {
            import_frame(frames, &returned)
        } else {
            frames
        }
    };
    let mut backend = WindowsMediaBackend::try_new().expect("Windows Media Foundation");
    start(&mut backend, format);
    let mut revision = 0;
    let frames = receive(decode(&mut backend, &mut revision));
    let Some(VideoSample::Texture(texture)) = frames.sample(VIDEO) else {
        panic!("the decoder fell back to CPU pixels");
    };
    let texture = Arc::clone(texture);
    assert_eq!(texture.is_nv12(), format == VideoOutput::Nv12);
    assert!(!texture.was_read_back());

    let mut app = HeadlessAppContext::with_platform(
        gpui_platform::current_text_system(),
        Arc::new(()),
        gpui_platform::current_headless_renderer,
    );
    let window = open_video_window(&mut app, frames);
    let image = app.capture_screenshot(window.into()).expect("D3D11 output");
    assert!(
        !texture.was_read_back(),
        "GPUI read back the source texture"
    );

    let mut seq = texture.seq;
    drop(texture);
    // 连续切换超过池容量的帧，验证图集淘汰、栅栏与租约不会让播放器停在第四帧。
    for _ in 0..6 {
        let frames = receive(decode(&mut backend, &mut revision));
        let Some(VideoSample::Texture(texture)) = frames.sample(VIDEO) else {
            panic!("the decoder fell back to CPU during playback");
        };
        let texture = Arc::clone(texture);
        assert_eq!(texture.is_nv12(), format == VideoOutput::Nv12);
        assert!(texture.seq > seq);
        seq = texture.seq;
        window
            .update(&mut app, |view, window, _| {
                assert!(view.show_live_videos(frames, &[]));
                window.refresh();
            })
            .expect("advance video");
        app.run_until_parked();
        let _ = app
            .capture_screenshot(window.into())
            .expect("draw next video frame");
        assert!(!texture.was_read_back(), "GPUI read back frame {seq}");
    }
    if imported {
        assert!(
            returned.load(std::sync::atomic::Ordering::Relaxed) > 0,
            "missing GPU release"
        );
    }
    // 颜色顺序为 BGRA。取远离边缘的色块，以容纳 YUV 转换的舍入误差。
    let width = image.size().width.0 as usize;
    let height = image.size().height.0 as usize;
    assert!(width > 0 && width * 128 == height * 160);
    for (x, expected) in [
        (24, [255, 255, 255, 255]), // 视频左侧被裁剪，透出白底
        (48, [255, 0, 0, 255]),     // 蓝
        (80, [0, 255, 0, 255]),     // 绿色遮挡层
        (112, [0, 0, 255, 255]),    // 红
    ] {
        let pixel = image.pixels()[(height / 2) * width + x * width / 160];
        assert!(
            pixel
                .into_iter()
                .zip(expected)
                .all(|(v, e)| v.abs_diff(e) <= 24),
            "BGRA at ({x}, 64): {pixel:?}, expected {expected:?}"
        );
    }
}

#[test]
#[ignore = "需要 Windows Media Foundation、NV12 共享纹理和本地 ffmpeg/libx264"]
fn nv12_snapshot_is_lazy_and_reuses_the_first_readback() {
    let mut backend = WindowsMediaBackend::try_new().expect("Windows Media Foundation");
    start(&mut backend, VideoOutput::Nv12);
    let mut revision = 0;
    let frames = decode(&mut backend, &mut revision);
    let Some(VideoSample::Texture(texture)) = frames.sample(VIDEO) else {
        panic!("missing shared texture");
    };
    assert!(texture.is_nv12() && !texture.was_read_back());
    let remote = import_frame(frames.clone(), &Arc::default());
    let snapshot = remote.get(VIDEO).expect("imported NV12 snapshot");
    assert!(Arc::ptr_eq(snapshot, remote.get(VIDEO).unwrap()));
    assert!(!texture.was_read_back());
    let cpu = frames.get(VIDEO).expect("snapshot");
    assert_eq!(snapshot.pixels.as_slice(), cpu.pixels.as_slice());
    assert!(texture.was_read_back());
    assert!(Arc::ptr_eq(cpu, frames.get(VIDEO).unwrap()));
    assert_eq!(cpu.seq, texture.seq);
    let (blue, red) = (&cpu.pixels[..4], &cpu.pixels[96 * 4..97 * 4]);
    assert!(blue[0] > 230 && blue[2] < 15 && blue[3] == 255, "{blue:?}");
    assert!(red[2] > 230 && red[0] < 15 && red[3] == 255, "{red:?}");
}

#[test]
#[ignore = "需要 Windows Media Foundation、共享纹理和本地 ffmpeg/libx264"]
fn rejected_import_resumes_with_software_frames() {
    let mut backend = WindowsMediaBackend::try_new().expect("Windows Media Foundation");
    start(&mut backend, VideoOutput::Nv12);
    let mut revision = 0;
    let frames = decode(&mut backend, &mut revision);
    let Some(VideoSample::Texture(texture)) = frames.sample(VIDEO) else {
        panic!("missing shared texture");
    };
    texture.disable();
    // 允许禁用前已经发布的帧先交付，随后必须在原播放器上继续出帧。
    for _ in 0..3 {
        let next = decode(&mut backend, &mut revision);
        if let Some(VideoSample::Bgra(cpu)) = next.sample(VIDEO) {
            assert!(cpu.seq > texture.seq);
            assert_eq!(cpu.pixels.len(), 128 * 96 * 4);
            assert!(cpu.pixels[0] > 230 && cpu.pixels[2] < 15 && cpu.pixels[3] == 255);
            assert!(!texture.was_read_back());
            return;
        }
    }
    panic!("a rejected import did not disable sharing");
}

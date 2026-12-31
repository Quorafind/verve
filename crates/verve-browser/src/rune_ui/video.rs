//! 每个视频节点持有一个稳定的原生表面，解码帧只替换表面内容。

use std::collections::HashMap;
use std::sync::Arc;

use rune::native_surface::{ByteFrame, ColorInfo, Format, NativeSurface};
use verve_dom::NodeId;
use verve_page::media::{VideoFrame, VideoFrameTable, VideoSample};

#[cfg(all(windows, feature = "media"))]
mod windows;

// Rune 只公布实际窗口的 D3D12 设备。整窗截图也要使用相同的 NV12 采样路径。
#[cfg(windows)]
pub(super) struct CaptureDevice(Option<rune::compose::DeviceKey>);

#[cfg(all(windows, feature = "media"))]
static WAITING_FOR_CAPTURE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(windows)]
impl CaptureDevice {
    pub(super) fn new() -> Self {
        #[cfg(feature = "media")]
        WAITING_FOR_CAPTURE.store(true, std::sync::atomic::Ordering::Release);
        Self(None)
    }
}

#[cfg(windows)]
impl rune::Compositor<super::browser::Browser> for CaptureDevice {
    fn render(&mut self, f: &mut rune::compose::Frame<'_, super::browser::Browser>) {
        if self.0 != Some(f.device_key()) {
            rune::native_surface::note_device(f.device, true);
            self.0 = Some(f.device_key());
            #[cfg(feature = "media")]
            {
                WAITING_FOR_CAPTURE.store(false, std::sync::atomic::Ordering::Release);
                // 脚本可以在第 0 帧前等待页面，此时仅保留每个节点最新的租约。
                // 在 draw_ui 前补交，暂停在第一帧的视频也能直接采样。
                for videos in
                    f.rt.state
                        .tabs
                        .iter_mut()
                        .filter_map(|tab| tab.live.as_mut())
                {
                    for (_, video) in videos.surfaces.values_mut() {
                        if let Some(frame) = video.texture.frame.take() {
                            *video =
                                upload(VideoSample::Texture(frame), Some(std::mem::take(video)))
                                    .unwrap_or_default();
                        }
                    }
                }
            }
        }
        f.draw_ui();
    }

    fn supports_cpu(&self) -> bool {
        true
    }
}

fn trace() -> bool {
    static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TRACE.get_or_init(|| std::env::var_os("VERVE_VIDEO_TRACE").is_some())
}

#[derive(Default)]
struct VideoSurface {
    surface: NativeSurface,
    #[cfg(all(windows, feature = "media"))]
    texture: windows::Texture,
    #[cfg(target_os = "macos")]
    iosurface: Option<Arc<verve_page::media::SharedIoSurfaceFrame>>,
}

#[derive(Default)]
pub(super) struct Videos {
    surfaces: HashMap<NodeId, (u64, VideoSurface)>,
    generation: u64,
}

impl Videos {
    #[cfg(all(windows, feature = "media"))]
    pub(super) fn check_presentation(&mut self, gpu: bool) {
        for (_, video) in self.surfaces.values_mut() {
            video.texture.check_presentation(&video.surface, gpu);
        }
    }

    pub(super) fn update(&mut self, table: VideoFrameTable, removed: &[NodeId]) -> bool {
        table.apply_delta(removed, &mut self.surfaces, |_, frame, previous| {
            let had_surface = previous.is_some();
            let next = frame.and_then(|frame| upload(frame, previous));
            if had_surface != next.is_some() {
                self.generation = self.generation.wrapping_add(1);
            }
            next
        })
    }

    /// 同一表面的连续帧由 Rune 直接采样，无需重新构造网页元素树。
    pub(super) fn generation(&self) -> u64 {
        self.generation
    }

    pub(super) fn get(&self, node: NodeId) -> Option<&NativeSurface> {
        self.surfaces.get(&node).map(|(_, video)| &video.surface)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.surfaces.is_empty()
    }

    /// 快照延长共享纹理的寿命，实际用到该节点时才回读像素。
    pub(super) fn capture(&self) -> Arc<VideoFrameTable> {
        let frames = self.surfaces.iter().filter_map(|(&node, (_, video))| {
            #[cfg(all(windows, feature = "media"))]
            if let Some(frame) = &video.texture.frame {
                return Some((node, VideoSample::Texture(frame.clone())));
            }
            #[cfg(target_os = "macos")]
            if let Some(frame) = &video.iosurface {
                return Some((node, VideoSample::IoSurface(Arc::clone(frame))));
            }
            let latest = video.surface.latest_video_frame()?;
            let bytes = latest.as_bytes()?;
            let frame = VideoFrame {
                seq: latest.id(),
                width: bytes.width,
                height: bytes.height,
                pixels: Arc::new(bytes.planes[0].clone()),
            };
            Some((node, VideoSample::Bgra(Arc::new(frame))))
        });
        Arc::new(VideoFrameTable::from_samples(frames.collect()))
    }
}

fn upload(sample: VideoSample, previous: Option<VideoSurface>) -> Option<VideoSurface> {
    let previous = previous.unwrap_or_default();
    let video = VideoSurface {
        surface: previous.surface,
        #[cfg(all(windows, feature = "media"))]
        texture: windows::Texture::default(),
        #[cfg(target_os = "macos")]
        iosurface: None,
    };
    #[cfg(any(all(windows, feature = "media"), target_os = "macos"))]
    let mut video = video;
    #[cfg(all(windows, feature = "media"))]
    if let VideoSample::Texture(frame) = &sample {
        if WAITING_FOR_CAPTURE.load(std::sync::atomic::Ordering::Acquire) {
            video.texture.frame = Some(frame.clone());
            return Some(video);
        }
        // push_shared 在绘制时才执行导入，上一帧的异步错误也要触发回退。
        let result = match video.surface.last_error() {
            Some(error) => Err(error),
            None => video.texture.replace(&video.surface, frame.clone()),
        };
        match result {
            Ok(()) => return Some(video),
            Err(error) => {
                frame.disable();
                if trace() {
                    eprintln!("[rune-video] fallback seq={} error={error}", frame.seq);
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    if let VideoSample::IoSurface(frame) = &sample {
        let seq = frame.seq;
        let result = match video.surface.last_error() {
            Some(error) => Err(error),
            None => verve_browser::rune_video_interop::open_iosurface(
                frame,
                ColorInfo::default(),
                move || {
                    if trace() {
                        eprintln!("[rune-video] iosurface-release seq={seq}");
                    }
                },
            )
            .and_then(|pb| video.surface.push(pb, seq)),
        };
        match result {
            Ok(()) => {
                video.iosurface = Some(Arc::clone(frame));
                if trace() {
                    eprintln!("[rune-video] iosurface seq={seq}");
                }
                return Some(video);
            }
            Err(error) => {
                frame.disable();
                if trace() {
                    eprintln!("[rune-video] iosurface fallback seq={seq} error={error}");
                }
            }
        }
    }
    let frame = sample.into_cpu()?;
    let seq = frame.seq;
    let bytes = ByteFrame::new(
        frame.width,
        frame.height,
        Format::Bgra,
        ColorInfo::default(),
        [frame.into_bgra()?, Vec::new()],
    );
    video.surface.push_bytes(bytes, seq).ok()?;
    if trace() {
        eprintln!("[rune-video] bytes seq={seq}");
    }
    Some(video)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(node: NodeId, seq: u64, pixels: Vec<u8>) -> VideoFrameTable {
        let frame = VideoFrame {
            seq,
            width: 1,
            height: 1,
            pixels: Arc::new(pixels),
        };
        VideoFrameTable::new(HashMap::from([(node, Arc::new(frame))]))
    }

    #[test]
    fn updates_reuse_the_surface_and_capture_preserves_bgra() {
        let mut videos = Videos::default();
        let pixels = vec![10, 30, 50, 255];
        let ptr = pixels.as_ptr();
        assert!(videos.update(table(1, 7, pixels), &[]));
        let generation = videos.generation();
        let surface = videos.get(1).unwrap().clone();
        let first = surface.latest_video_frame().unwrap();
        assert_eq!(first.as_bytes().unwrap().planes[0].as_ptr(), ptr);
        assert!(!videos.update(table(1, 7, vec![0; 4]), &[]));
        assert!(first.ptr_eq(&surface.latest_video_frame().unwrap()));
        let snapshot = videos.capture();
        assert!(videos.update(table(1, 8, vec![255; 4]), &[]));
        assert_eq!(videos.generation(), generation);
        assert_eq!(videos.get(1).unwrap().id(), surface.id());
        assert_eq!(surface.latest_video_frame().unwrap().id(), 8);
        let saved = snapshot.get(1).unwrap();
        assert_eq!((saved.width, saved.height, saved.seq), (1, 1, 7));
        assert_eq!(saved.pixels.as_slice(), &[10, 30, 50, 255]);
        assert!(videos.update(VideoFrameTable::default(), &[1]));
        assert_ne!(videos.generation(), generation);
    }

    #[test]
    fn invalid_frames_and_removals_retire_only_the_affected_node() {
        let mut videos = Videos::default();
        assert!(videos.update(table(1, 1, vec![255; 4]), &[]));
        assert!(videos.update(table(2, 1, vec![255; 4]), &[]));
        assert!(videos.update(table(1, 2, vec![0; 3]), &[]));
        assert!(videos.get(1).is_none());
        assert!(videos.get(2).is_some());
        assert!(videos.update(VideoFrameTable::default(), &[2]));
        assert!(videos.is_empty());
        assert!(videos.capture().is_empty());
    }
}

//! 每个视频节点持有一个稳定的原生表面，解码帧只替换表面内容。

use std::collections::HashMap;
use std::sync::Arc;

use rune::native_surface::{ByteFrame, ColorInfo, Format, NativeSurface};
use verve_dom::NodeId;
use verve_page::media::{VideoFrame, VideoFrameTable};

#[derive(Default)]
pub(super) struct Videos {
    surfaces: HashMap<NodeId, (u64, NativeSurface)>,
    generation: u64,
}

impl Videos {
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
        self.surfaces.get(&node).map(|(_, surface)| surface)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.surfaces.is_empty()
    }

    /// 只在需要软件快照时复制表面中的 BGRA，播放期间不保留第二份像素。
    pub(super) fn capture(&self) -> Arc<VideoFrameTable> {
        let frames = self.surfaces.iter().filter_map(|(&node, (_, surface))| {
            let latest = surface.latest_video_frame()?;
            let bytes = latest.as_bytes()?;
            let frame = VideoFrame {
                seq: latest.id(),
                width: bytes.width,
                height: bytes.height,
                pixels: Arc::new(bytes.planes[0].clone()),
            };
            Some((node, Arc::new(frame)))
        });
        Arc::new(VideoFrameTable::new(frames.collect()))
    }
}

fn upload(frame: Arc<VideoFrame>, previous: Option<NativeSurface>) -> Option<NativeSurface> {
    let seq = frame.seq;
    let bytes = ByteFrame::new(
        frame.width,
        frame.height,
        Format::Bgra,
        ColorInfo::default(),
        [frame.into_bgra()?, Vec::new()],
    );
    let surface = previous.unwrap_or_default();
    surface.push_bytes(bytes, seq).ok()?;
    Some(surface)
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

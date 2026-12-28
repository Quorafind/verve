//! --check 只观察清单和帧节奏，和进程内模式一样，仅在实际请求截图时栅格化。
//! 支持宿主刚消费一帧，下一帧已经在管道中的情况，始终截取宿主选中的那一帧。
use serde::{Deserialize, Serialize};
use std::io;
use verve_dom::Rect;
use verve_page::PageView;
use verve_webview::screenshot::GlyphRaster;

use super::invalid;
use crate::shell::frame::{Capture, paint_stats};

#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct Observation {
    pub(super) token: u64,
    pub applied: u64,
    pub wants_frame: bool,
    pub revision: u64,
    pub items: usize,
    /// 仅供首次文字里程碑使用。大字达到 95% 后的新清单不再扫描字形。
    pub text: bool,
    pub heading: f32,
}

pub(super) struct Inspector {
    last: Option<Observation>,
    opaque: bool,
    size: (u32, u32),
    // 没有截图请求的访问在统计后立即释放清单和媒体资源。
    frames: Option<[Capture; 2]>,
}

impl Inspector {
    pub(super) fn new(size: (u32, u32), capture: bool) -> Self {
        Self {
            last: None,
            opaque: false,
            size,
            frames: capture.then(Default::default),
        }
    }

    pub(super) fn observe(&mut self, view: PageView, timings: bool) -> io::Result<Observation> {
        let size = self.size;
        let list = view
            .display_list
            .ok_or_else(|| invalid("missing inspected display list"))?;
        let (items, text, heading) =
            if let Some(last) = self.last.filter(|last| last.revision == list.revision) {
                (last.items, last.text, last.heading)
            } else if timings && !self.opaque && !list.items.is_empty() {
                paint_stats(&list, Rect::new(0., 0., size.0 as f32, size.1 as f32))
            } else {
                (list.items.len(), false, 0.)
            };
        // Inspector 随文档创建。达到与宿主相同的阈值后，继续发布回执并保留精确截图。
        self.opaque |= heading >= 0.95;
        let seen = Observation {
            token: self.last.map_or(1, |last| last.token + 1),
            applied: view.applied,
            wants_frame: view.wants_frame,
            revision: list.revision,
            items,
            text,
            heading,
        };
        if let Some([current, previous]) = &mut self.frames {
            *previous = std::mem::replace(
                current,
                Capture {
                    list: Some(list),
                    images: view.images,
                    videos: view.videos,
                },
            );
        }
        self.last = Some(seen);
        Ok(seen)
    }

    pub(super) fn capture(
        &self,
        token: u64,
        glyphs: Option<&dyn GlyphRaster>,
    ) -> io::Result<Vec<u8>> {
        let [current, previous] = self
            .frames
            .as_ref()
            .ok_or_else(|| invalid("capture not requested for this visit"))?;
        let last = self
            .last
            .ok_or_else(|| invalid("missing inspected frame"))?;
        let frame = match last.token.checked_sub(token) {
            Some(0) => current,
            Some(1) if token > 0 => previous,
            _ => return Err(invalid("expired inspected frame")),
        };
        frame.png(glyphs, self.size).map_err(io::Error::other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use verve_layout::{DisplayList, FontKey, GlyphOrientation, PaintItem, PlacedGlyph};

    fn heading(revision: u64, alpha: f32) -> PageView {
        let list = DisplayList {
            revision,
            items: vec![PaintItem::Glyphs {
                node: 1,
                origin: [0., 60.],
                font: FontKey(1),
                size: 48.,
                color: [0., 0., 0., alpha],
                glyphs: vec![PlacedGlyph {
                    id: 1,
                    x: 0.,
                    byte: 0,
                    is_emoji: false,
                    font: FontKey(1),
                }]
                .into(),
                orientation: GlyphOrientation::Horizontal,
            }]
            .into(),
            ..Default::default()
        };
        PageView {
            applied: revision,
            update: None,
            wants_frame: true,
            gliding: vec![],
            ime_rect: None,
            drop_effect: None,
            open_select: None,
            display_list: Some(list.into()),
            images: Default::default(),
            videos: Default::default(),
        }
    }

    #[test]
    fn metrics_only_visit_does_not_retain_lists_or_media() {
        let mut inspector = Inspector::new((320, 240), false);
        let page = heading(1, 1.);
        let list = std::sync::Arc::downgrade(page.display_list.as_ref().unwrap());
        let images = std::sync::Arc::downgrade(&page.images);
        let videos = std::sync::Arc::downgrade(&page.videos);
        let seen = inspector.observe(page, true).unwrap();
        assert!(seen.text && seen.heading == 1.);
        assert!(
            list.upgrade().is_none() && images.upgrade().is_none() && videos.upgrade().is_none()
        );
        assert!(inspector.capture(seen.token, None).is_err());
    }

    #[test]
    fn opaque_heading_stops_scanning_but_keeps_the_capture_pair_per_document() {
        let size = (320, 240);
        let mut inspector = Inspector::new(size, true);
        let dim = inspector.observe(heading(1, 0.94), true).unwrap();
        assert_eq!(dim.heading, 0.94);
        let opaque = inspector.observe(heading(2, 0.95), true).unwrap();
        assert_eq!(opaque.heading, 0.95);
        let next = inspector.observe(heading(3, 1.), true).unwrap();
        assert_eq!((next.items, next.text, next.heading), (1, false, 0.));
        assert_eq!((next.revision, next.applied, next.token), (3, 3, 3));
        assert!(next.wants_frame);
        assert_eq!(
            inspector.frames.as_ref().unwrap()[1]
                .list
                .as_ref()
                .unwrap()
                .revision,
            2
        );
        assert_eq!(
            inspector.frames.as_ref().unwrap()[0]
                .list
                .as_ref()
                .unwrap()
                .revision,
            3
        );

        let fresh = Inspector::new(size, true)
            .observe(heading(3, 1.), true)
            .unwrap();
        assert_eq!((fresh.token, fresh.text, fresh.heading), (1, true, 1.));
    }
}

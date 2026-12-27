use rune::Pixels;
use verve_layout::{DisplayList, ImageTable};
use verve_page::media::VideoFrameTable;
use verve_webview::screenshot::{self, GlyphRaster};

#[derive(Default)]
pub(super) struct PagePixels {
    image: Pixels,
    viewport: Option<(f32, f32, f32)>,
}

// 新旧帧可能同时驻留。每帧最多 64 MiB，单边不超过 Rune 的纹理尺寸上限。
const MAX_PIXELS: u64 = 16 * 1024 * 1024;
const MAX_SIDE: u32 = 8192;

fn raster_target((w, h, scale): (f32, f32, f32)) -> Option<(u32, u32, f32)> {
    if ![w, h, scale].iter().all(|v| v.is_finite() && *v > 0.) {
        return None;
    }
    let fits = |x: u32, y: u32| {
        x <= MAX_SIDE && y <= MAX_SIDE && u64::from(x) * u64::from(y) <= MAX_PIXELS
    };
    let width = (w * scale).round().max(1.) as u32;
    let height = (h * scale).round().max(1.) as u32;
    if fits(width, height) {
        return Some((width, height, scale));
    }
    // 仅设备比例导致超限时降低采样率，保留完整 CSS 视口，不裁切页面。
    if !fits(w.ceil() as u32, h.ceil() as u32) {
        return None;
    }
    let bounded = (MAX_SIDE as f32 / w.max(h)).min((MAX_PIXELS as f32 / (w * h)).sqrt());
    let width = (w * bounded).floor().max(1.) as u32;
    let height = (h * bounded).floor().max(1.) as u32;
    fits(width, height).then_some((width, height, bounded))
}

impl PagePixels {
    pub(super) fn image(&self) -> &Pixels {
        &self.image
    }

    pub(super) fn ready(&self) -> bool {
        self.viewport.is_some()
    }

    pub(super) fn matches(&self, viewport: (f32, f32, f32)) -> bool {
        self.viewport == Some(viewport)
    }

    pub(super) fn paint(
        &mut self,
        list: &DisplayList,
        images: &ImageTable,
        videos: &VideoFrameTable,
        glyphs: &dyn GlyphRaster,
        viewport: (f32, f32, f32),
        dark: bool,
    ) -> bool {
        let Some(target) = raster_target(viewport) else {
            return false;
        };
        let background = if dark { [0.1, 0.1, 0.1, 1.] } else { [1.; 4] };
        let Some(frame) = screenshot::render_viewport_with_text(
            list,
            images,
            videos,
            target,
            Some(background),
            &|_| None,
            glyphs,
        ) else {
            return false;
        };
        // 不透明底色下预乘与直通 RGBA 相同，直接转移缓冲区并唤醒引用此句柄的视图。
        self.image.set(frame.width(), frame.height(), frame.take());
        self.viewport = Some(viewport);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use verve_layout::FontKey;
    use verve_webview::screenshot::GlyphMask;

    struct NoText;

    impl GlyphRaster for NoText {
        fn glyph(&self, _: FontKey, _: u32, _: f32) -> Option<Arc<GlyphMask>> {
            unreachable!("空页面没有文字")
        }
    }

    fn paint(page: &mut PagePixels, viewport: (f32, f32, f32), dark: bool) -> bool {
        page.paint(
            &DisplayList::default(),
            &ImageTable::default(),
            &VideoFrameTable::default(),
            &NoText,
            viewport,
            dark,
        )
    }

    #[test]
    fn theme_changes_repaint_the_same_handle() {
        let mut page = PagePixels::default();
        assert!(!page.ready());
        let handle = page.image().clone();
        assert!(paint(&mut page, (2., 1., 1.), false));
        assert!(page.ready());
        assert_eq!(handle.to_rgba(), Some((2, 1, vec![255; 8])));
        assert!(paint(&mut page, (2., 1., 1.), true));
        let (_, _, rgba) = handle.to_rgba().unwrap();
        assert!(
            rgba.chunks_exact(4)
                .all(|p| p[3] == 255 && p[..3].iter().all(|&c| c < 32))
        );
    }

    #[test]
    fn invalid_sizes_keep_the_last_frame() {
        let mut page = PagePixels::default();
        assert!(paint(&mut page, (1., 1., 1.), false));
        for size in [
            (0., 1., 1.),
            (1., 0., 1.),
            (8192., 8192., 1.),
            (f32::MAX, f32::MAX, 2.),
            (1., 1., f32::NAN),
        ] {
            assert!(!paint(&mut page, size, true));
        }
        assert!(page.matches((1., 1., 1.)));
        assert_eq!(page.image().to_rgba(), Some((1, 1, vec![255; 4])));
    }

    #[test]
    fn scale_changes_repaint_the_full_fractional_viewport() {
        let mut page = PagePixels::default();
        let viewport = (10.5, 4.5, 2.);
        assert!(paint(&mut page, viewport, false));
        assert_eq!(page.image().size(), (21, 9));
        assert!(page.matches(viewport));
        assert!(!page.matches((10.5, 4.5, 1.)));
        assert_eq!(raster_target((10., 8., 1.25)), Some((13, 10, 1.25)));
        assert_eq!(
            raster_target((3072., 3072., 2.)),
            Some((4096, 4096, 4. / 3.))
        );
    }
}

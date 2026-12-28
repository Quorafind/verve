//! 页面发布时生成场景，普通视频换帧只更新场景引用的原生表面。

use rune::{El, ImageFilter, Pixels};
use verve_dom::Rect;
use verve_layout::{DisplayList, ImageTable};
use verve_page::{LiveVideoFrames, VideoFrameTable};
use verve_webview::plan::{Shape, plan_within};
use verve_webview::screenshot::{GlyphRaster, LayerRaster};

use super::video::Videos;
mod scene;
use scene::Scene;

pub(super) struct Frame<'a> {
    pub list: &'a DisplayList,
    pub images: &'a ImageTable,
    pub videos: &'a VideoFrameTable,
    pub direct: Option<&'a Videos>,
    pub sink: Option<&'a LiveVideoFrames>,
    pub glyphs: &'a dyn GlyphRaster,
    pub viewport: (f32, f32, f32),
    pub dark: bool,
    pub gpu: bool,
}

#[derive(Default)]
pub(super) struct PagePixels {
    image: Pixels,
    viewport: Option<(f32, f32, f32)>,
    scene: Option<Scene>,
    gpu_requested: bool,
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
    pub(super) fn gpu_requested(&self) -> bool {
        self.gpu_requested
    }

    pub(super) fn composited(&self) -> bool {
        self.scene.is_some()
    }

    pub(super) fn present(&self, content: El, tab: u64, videos: Option<&Videos>, gpu: bool) -> El {
        match &self.scene {
            Some(scene) if gpu => content.child(scene.view(tab, videos)),
            // 设备切回 CPU 的这一帧不能向它提交 NativeSurface。
            Some(_) => content,
            None => content
                .pixels(&self.image)
                .image_filter(ImageFilter::Linear),
        }
    }

    pub(super) fn ready(&self) -> bool {
        self.viewport.is_some()
    }

    pub(super) fn matches(&self, viewport: (f32, f32, f32)) -> bool {
        self.viewport == Some(viewport)
    }

    pub(super) fn paint(&mut self, frame: Frame<'_>) -> bool {
        self.gpu_requested = frame.gpu;
        let Some((width, height, scale)) = raster_target(frame.viewport) else {
            return false;
        };
        let background = if frame.dark {
            [0.1, 0.1, 0.1, 1.]
        } else {
            [1.; 4]
        };
        let window = Rect::new(0., 0., width as f32 / scale, height as f32 / scale);
        let commands = plan_within(frame.list, &|_| None, window).commands;
        if let Some(sink) = frame.sink {
            for command in &commands {
                if let Shape::Video { node, bounds, .. } = command.shape {
                    sink.report_bounds(node, bounds, frame.viewport.2);
                }
            }
        }
        let raster = LayerRaster {
            list: frame.list,
            images: frame.images,
            videos: frame.videos,
            glyphs: frame.glyphs,
            scale,
        };
        if frame.gpu
            && let Some(scene) = Scene::build(
                &commands,
                &raster,
                window,
                background,
                frame.direct.is_some(),
                self.scene.as_ref(),
            )
        {
            if self.scene.is_none() {
                self.image = Pixels::default();
            }
            self.scene = Some(scene);
            self.viewport = Some(frame.viewport);
            return true;
        }
        // 需要读回背景的效果组或超出纹理预算时，用同一份计划完成软件绘制。
        let snapshot = frame.direct.filter(|v| !v.is_empty()).map(Videos::capture);
        let raster = LayerRaster {
            videos: snapshot.as_deref().unwrap_or(frame.videos),
            ..raster
        };
        let Some(picture) = raster.render(&commands, (0, 0), (width, height), Some(background))
        else {
            return false;
        };
        // 不透明底色下预乘与直通 RGBA 相同，直接转移缓冲区并唤醒引用此句柄的视图。
        self.scene = None;
        self.image.set(width, height, picture.take());
        self.viewport = Some(frame.viewport);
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
        page.paint(Frame {
            list: &DisplayList::default(),
            images: &ImageTable::default(),
            videos: &VideoFrameTable::default(),
            glyphs: &NoText,
            direct: None,
            sink: None,
            viewport,
            dark,
            gpu: false,
        })
    }

    #[test]
    fn theme_changes_repaint_the_same_handle() {
        let mut page = PagePixels::default();
        assert!(!page.ready());
        let handle = page.image.clone();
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
        assert_eq!(page.image.to_rgba(), Some((1, 1, vec![255; 4])));
    }

    #[test]
    fn scale_changes_repaint_the_full_fractional_viewport() {
        let mut page = PagePixels::default();
        let viewport = (10.5, 4.5, 2.);
        assert!(paint(&mut page, viewport, false));
        assert_eq!(page.image.size(), (21, 9));
        assert!(page.matches(viewport));
        assert!(!page.matches((10.5, 4.5, 1.)));
        assert_eq!(raster_target((10., 8., 1.25)), Some((13, 10, 1.25)));
        assert_eq!(
            raster_target((3072., 3072., 2.)),
            Some((4096, 4096, 4. / 3.))
        );
    }

    #[test]
    fn direct_video_reports_uncropped_size_and_survives_cpu_handover() {
        let list = DisplayList {
            items: vec![verve_layout::PaintItem::Video {
                node: 7,
                bounds: Rect::new(-12., 0., 33., 16.),
                clip: Rect::new(0., 0., 16., 16.),
                fit: verve_layout::ObjectFit::Cover,
            }]
            .into(),
            ..Default::default()
        };
        let sink = LiveVideoFrames::new();
        let mut videos = Videos::default();
        let mut page = PagePixels::default();
        let render = |page: &mut PagePixels, videos: &Videos, gpu| {
            page.paint(Frame {
                list: &list,
                images: &ImageTable::default(),
                videos: &VideoFrameTable::default(),
                direct: Some(videos),
                sink: Some(&sink),
                glyphs: &NoText,
                viewport: (20., 16., 2.),
                dark: false,
                gpu,
            })
        };
        assert!(render(&mut page, &videos, true));
        assert!(page.composited());
        assert_eq!(sink.display_size(7), Some((80, 32)));
        let mut revision = 0;
        sink.set_frame(
            7,
            Arc::new(verve_page::VideoFrame {
                width: 2,
                height: 2,
                seq: 1,
                pixels: Arc::new([0, 0, 255, 255].repeat(4)),
            }),
        );
        let (frames, removed) = sink.take_if_changed(&mut revision).unwrap();
        assert!(videos.update(frames, &removed));
        assert!(sink.snapshot().is_empty());
        assert!(render(&mut page, &videos, false));
        assert!(!page.composited());
        let (_, _, rgba) = page.image.to_rgba().unwrap();
        assert_eq!(&rgba[16..20], &[255, 0, 0, 255]);
        assert_eq!(&rgba[144..148], &[255; 4]);
        assert!(render(&mut page, &videos, true));
        assert!(page.composited());
        assert!(sink.remove_frame(7).0);
        let (frames, removed) = sink.take_if_changed(&mut revision).unwrap();
        assert!(videos.update(frames, &removed));
        assert!(render(&mut page, &videos, false));
        assert!(page.image.to_rgba().unwrap().2.iter().all(|&v| v == 255));
    }
}

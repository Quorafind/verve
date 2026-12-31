//! 页面发布时生成场景，普通视频换帧只更新场景引用的原生表面。

use rune::{El, ImageFilter, Pixels};
use verve_browser::shell::frame::{MAX_PIXELS, MAX_SIDE};
use verve_dom::Rect;
use verve_layout::{DisplayList, ImageTable};
use verve_page::{LiveVideoFrames, VideoFrameTable};
use verve_webview::plan::{Command, Shape, paint_plan_within};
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
    /// 网页下方的底色，见 [`verve_layout::canvas_color`]。
    pub background: [f32; 4],
    pub gpu: bool,
}

impl Frame<'_> {
    fn report_video_bounds(&self, commands: &[Command]) {
        if let Some(sink) = self.sink {
            for command in commands {
                if let Shape::Video { node, bounds, .. } = command.shape {
                    sink.report_bounds(node, bounds, self.viewport.2);
                }
            }
        }
    }
}

#[cfg(feature = "renderer-process")]
struct Projection {
    segments: Vec<(std::sync::Weak<[verve_layout::PaintItem]>, bool)>,
    background: [f32; 4],
}

#[cfg(feature = "renderer-process")]
impl Projection {
    // 投影协议把命中和滚动信息放在独立段。仅这些段变化时，无需重建窗口图层。
    fn draws(items: &[verve_layout::PaintItem]) -> bool {
        use verve_layout::PaintItem::*;
        items.iter().any(|item| {
            !matches!(
                item,
                Hitbox { .. }
                    | Scroller {
                        scrollbar: false,
                        ..
                    }
                    | PushScroll { .. }
                    | PopScroll
                    | PushClip { .. }
                    | PopClip
            )
        })
    }

    fn capture(frame: &Frame<'_>) -> Self {
        let segments = frame
            .list
            .items
            .segments()
            .iter()
            .map(|items| (std::sync::Arc::downgrade(items), Self::draws(items)))
            .collect();
        Self {
            segments,
            background: frame.background,
        }
    }

    fn matches(&mut self, frame: &Frame<'_>) -> bool {
        if self.background != frame.background {
            return false;
        }
        let current = frame.list.items.segments();
        for (i, items) in current.iter().enumerate() {
            if let Some((old, draws)) = self.segments.get_mut(i) {
                if std::ptr::eq(old.as_ptr(), std::sync::Arc::as_ptr(items)) {
                    continue;
                }
                if *draws || Self::draws(items) {
                    return false;
                }
                *old = std::sync::Arc::downgrade(items);
            } else if Self::draws(items) {
                return false;
            } else {
                self.segments
                    .push((std::sync::Arc::downgrade(items), false));
            }
        }
        if self.segments[current.len()..]
            .iter()
            .any(|(_, draws)| *draws)
        {
            return false;
        }
        self.segments.truncate(current.len());
        true
    }
}

#[derive(Default)]
pub(super) struct PagePixels {
    image: Pixels,
    viewport: Option<(f32, f32, f32)>,
    scene: Option<Scene>,
    #[cfg(feature = "renderer-process")]
    projection: Option<Projection>,
    #[cfg(feature = "renderer-process")]
    scene_direct: bool,
    scene_on_cpu: bool,
    gpu_requested: bool,
}

fn raster_target((w, h, scale): (f32, f32, f32)) -> Option<(u32, u32, f32)> {
    let target = verve_webview::screenshot::raster_target((w, h, scale), MAX_SIDE, MAX_PIXELS)?;
    // Rune 只在 1 倍逻辑视口可容纳时自动降采样。主动指定的缩略比例仍可用。
    // 极限比例可能恰好与请求值相等，但向下取整后会少一列或一行，此处按像素判断。
    if (w.max(h) > MAX_SIDE as f32
        || u64::from(w.ceil() as u32) * u64::from(h.ceil() as u32) > MAX_PIXELS)
        && ((w * scale).round() > target.0 as f32 || (h * scale).round() > target.1 as f32)
    {
        return None;
    }
    Some(target)
}

impl PagePixels {
    // 新文档或已隐藏页面不再显示这批像素。Rune 上帧仍可能持有句柄，
    // 导航交接时提前归还 CPU 字节，避免它们与下一页的整张位图重叠。
    #[cfg(feature = "renderer-process")]
    pub(super) fn retire_cpu_images(&mut self) {
        if self.gpu_requested {
            return;
        }
        if self.image.size() != (0, 0) {
            self.image.set(0, 0, Vec::new());
        }
        if self.projection.is_some()
            && let Some(scene) = &mut self.scene
        {
            scene.retire_tiles();
        }
    }

    pub(super) fn gpu_requested(&self) -> bool {
        self.gpu_requested
    }

    pub(super) fn composited(&self) -> bool {
        self.scene.is_some()
    }

    pub(super) fn present(&self, content: El, tab: u64, videos: Option<&Videos>, gpu: bool) -> El {
        match &self.scene {
            Some(scene) if gpu || self.scene_on_cpu => content.child(scene.view(tab, videos)),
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

    // 子帧图层可以出现在主文档之前或之后。逐段核对，Weak 防止旧地址被重用。
    #[cfg(feature = "renderer-process")]
    fn refresh_projection(&mut self, frame: &Frame<'_>) -> bool {
        let Some(projection) = &mut self.projection else {
            return false;
        };
        projection.matches(frame)
            && self.viewport == Some(frame.viewport)
            && self.scene_on_cpu != frame.gpu
            && self.scene_direct == frame.direct.is_some()
            && self
                .scene
                .as_mut()
                .is_some_and(|scene| scene.refresh_tiles(frame.images))
    }

    pub(super) fn paint(&mut self, frame: Frame<'_>) -> bool {
        self.gpu_requested = frame.gpu;
        let Some((width, height, scale)) = raster_target(frame.viewport) else {
            return false;
        };
        #[cfg(feature = "renderer-process")]
        let projected = verve_browser::page_guest::is_projected_frame(frame.list);
        #[cfg(feature = "renderer-process")]
        let reusable = projected && frame.videos.is_empty();
        #[cfg(feature = "renderer-process")]
        if reusable && self.refresh_projection(&frame) {
            return true;
        }
        let window = Rect::new(0., 0., width as f32 / scale, height as f32 / scale);
        let commands = paint_plan_within(frame.list, &|_| None, window, false).commands;
        frame.report_video_bounds(&commands);
        let raster = LayerRaster {
            list: frame.list,
            images: frame.images,
            videos: frame.videos,
            glyphs: frame.glyphs,
            scale,
        };
        let has_video = commands
            .iter()
            .any(|c| matches!(c.shape, Shape::Video { .. }));
        // 独立渲染进程已完成栅格化。纯图块场景不含 NativeSurface，
        // CPU 窗口也能直接复用未变化的 Pixels，避免再绘制一张整页位图。
        #[cfg(feature = "renderer-process")]
        let use_scene = frame.gpu
            // 空白页切换无需临时分配整屏 RGBA 和额外的纹理图集页。
            // 很小的离屏目标继续使用单个位图句柄。
            || (commands.is_empty() && u64::from(width) * u64::from(height) >= 256 * 256)
            // GPU 降级时，投影里的直通表面仍可能由窗口持有。先用保留的帧
            // 绘制软件快照，等网页重新发布普通图块后再复用场景。
            || (projected && !(has_video && frame.direct.is_some()));
        #[cfg(not(feature = "renderer-process"))]
        let use_scene = frame.gpu;
        if use_scene
            && let Some(scene) = Scene::build(
                &commands,
                &raster,
                window,
                // CPU 场景的非空投影已带整页底色。再铺一层会在圆角边缘重复混合；
                // 但存在直通视频/GPU 画布挖孔时需保留底色兜底，防止首帧到达前透出窗口底色。
                (frame.gpu || commands.is_empty() || has_video).then_some(frame.background),
                frame.direct.is_some(),
                self.scene.as_ref(),
            )
        {
            if self.scene.is_none() {
                self.image = Pixels::default();
            }
            self.scene = Some(scene);
            #[cfg(feature = "renderer-process")]
            {
                self.projection = reusable.then(|| Projection::capture(&frame));
                self.scene_direct = frame.direct.is_some();
            }
            self.scene_on_cpu = !frame.gpu;
            self.viewport = Some(frame.viewport);
            return true;
        }
        // 需要读回背景的效果组或超出纹理预算时，用同一份计划完成软件绘制。
        let snapshot = frame.direct.filter(|v| !v.is_empty()).map(Videos::capture);
        let raster = LayerRaster {
            videos: snapshot.as_deref().unwrap_or(frame.videos),
            ..raster
        };
        let Some(picture) =
            raster.render(&commands, (0, 0), (width, height), Some(frame.background))
        else {
            return false;
        };
        // 不透明底色下预乘与直通 RGBA 相同，直接转移缓冲区并唤醒引用此句柄的视图。
        self.scene = None;
        #[cfg(feature = "renderer-process")]
        {
            self.projection = None;
        }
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

    const WHITE: [f32; 4] = [1.; 4];

    fn paint(page: &mut PagePixels, viewport: (f32, f32, f32), background: [f32; 4]) -> bool {
        page.paint(Frame {
            list: &DisplayList::default(),
            images: &ImageTable::default(),
            videos: &VideoFrameTable::default(),
            glyphs: &NoText,
            direct: None,
            sink: None,
            viewport,
            background,
            gpu: false,
        })
    }

    #[test]
    fn theme_changes_repaint_the_same_handle() {
        let mut page = PagePixels::default();
        assert!(!page.ready());
        let handle = page.image.clone();
        assert!(paint(&mut page, (2., 1., 1.), WHITE));
        assert!(page.ready());
        assert_eq!(handle.to_rgba(), Some((2, 1, vec![255; 8])));
        assert!(paint(&mut page, (2., 1., 1.), [0.1, 0.1, 0.1, 1.]));
        let (_, _, rgba) = handle.to_rgba().unwrap();
        assert!(
            rgba.as_chunks::<4>()
                .0
                .iter()
                .all(|p| p[3] == 255 && p[..3].iter().all(|&c| c < 32))
        );
    }

    #[cfg(feature = "renderer-process")]
    #[test]
    fn projection_checks_child_segments_even_when_the_root_is_unchanged() {
        use verve_layout::{BoxItem, PaintItem, PaintItems};
        let solid = |x| -> Arc<[PaintItem]> {
            Arc::from([PaintItem::Box(Box::new(BoxItem::solid(
                0,
                Rect::new(x, 0., 2., 2.),
                [0.; 4],
                WHITE,
            )))])
        };
        let root = solid(0.);
        let list = |segments| DisplayList {
            revision: u64::MAX,
            items: PaintItems::from_segments(segments),
            ..Default::default()
        };
        let first = list(vec![root.clone(), solid(2.)]);
        let moved = list(vec![root.clone(), solid(1.)]);
        let removed = list(vec![root]);
        let mut page = PagePixels::default();
        let mut frame = Frame {
            list: &first,
            images: &ImageTable::default(),
            videos: &VideoFrameTable::default(),
            glyphs: &NoText,
            direct: None,
            sink: None,
            viewport: (4., 4., 1.),
            background: WHITE,
            gpu: false,
        };
        assert!(page.paint(Frame { ..frame }));
        assert!(page.refresh_projection(&frame));
        frame.list = &moved;
        assert!(!page.refresh_projection(&frame));
        frame.list = &removed;
        assert!(!page.refresh_projection(&frame));
    }

    #[cfg(feature = "renderer-process")]
    #[test]
    fn projected_tiles_reuse_scene_layers_even_on_cpu() {
        let mut page = PagePixels::default();
        let list = DisplayList {
            revision: u64::MAX,
            items: vec![verve_layout::PaintItem::Box(Box::new(
                verve_layout::BoxItem::solid(0, Rect::new(0., 0., 4., 4.), [0.; 4], [1.; 4]),
            ))]
            .into(),
            ..Default::default()
        };
        assert!(page.paint(Frame {
            list: &list,
            images: &ImageTable::default(),
            videos: &VideoFrameTable::default(),
            glyphs: &NoText,
            direct: None,
            sink: None,
            viewport: (4., 4., 1.),
            background: WHITE,
            gpu: false,
        }));
        assert!(page.composited() && page.scene_on_cpu && !page.gpu_requested());
        assert!(paint(&mut page, (4., 4., 1.), WHITE));
        assert!(!page.composited());
    }

    #[cfg(feature = "renderer-process")]
    #[test]
    fn retired_document_releases_pixels_still_held_by_the_window() {
        let mut page = PagePixels::default();
        assert!(paint(&mut page, (4., 4., 1.), WHITE));
        let previous = page.image.clone();
        assert_eq!(previous.size(), (4, 4));
        page.retire_cpu_images();
        assert_eq!(previous.size(), (0, 0));
    }

    #[cfg(feature = "renderer-process")]
    #[test]
    fn empty_viewport_uses_background_without_a_full_image() {
        let mut page = PagePixels::default();
        for background in [[1.; 4], [0.1, 0.1, 0.1, 1.]] {
            assert!(paint(&mut page, (938., 754., 1.), background));
            assert!(page.composited() && page.scene_on_cpu);
            assert!(page.image.to_rgba().is_none());
            assert!(page.matches((938., 754., 1.)));
        }
    }

    #[test]
    fn invalid_sizes_keep_the_last_frame() {
        let mut page = PagePixels::default();
        assert!(paint(&mut page, (1., 1., 1.), WHITE));
        for size in [
            (0., 1., 1.),
            (1., 0., 1.),
            (8192., 8192., 1.),
            (f32::MAX, f32::MAX, 2.),
            (1., 1., f32::NAN),
        ] {
            assert!(!paint(&mut page, size, WHITE));
        }
        assert!(page.matches((1., 1., 1.)));
        assert_eq!(page.image.to_rgba(), Some((1, 1, vec![255; 4])));
    }

    #[test]
    fn scale_changes_repaint_the_full_fractional_viewport() {
        let mut page = PagePixels::default();
        let viewport = (10.5, 4.5, 2.);
        assert!(paint(&mut page, viewport, WHITE));
        assert_eq!(page.image.size(), (21, 9));
        assert!(page.matches(viewport));
        assert!(!page.matches((10.5, 4.5, 1.)));
        assert_eq!(raster_target((10., 8., 1.25)), Some((13, 10, 1.25)));
        assert_eq!(raster_target((16_384., 100., 0.5)), Some((8192, 50, 0.5)));
        assert_eq!(raster_target((16_384., 100., 1.)), None);
        let limit = (MAX_PIXELS as f32 / (3072. * 5468.2)).sqrt();
        assert_eq!(raster_target((3072., 5468.2, limit)), None);
        assert_eq!(
            raster_target((3072., 3072., 2.)),
            Some((4096, 4096, 4. / 3.))
        );
    }

    #[test]
    fn direct_video_reports_uncropped_size_and_survives_cpu_handover() {
        check_video_handover(0);
        #[cfg(feature = "renderer-process")]
        check_video_handover(u64::MAX);
    }

    fn check_video_handover(revision: u64) {
        let list = DisplayList {
            revision,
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
                background: WHITE,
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

//! 用 tiny-skia 将网页绘制到图像，无需创建窗口。使用与交互视图相同的
//! [绘制计划](crate::plan)，抗锯齿与阴影模糊等效果可能因后端而异。
//!
//! 截图模块没有内置字体。若要绘制文字，请向 [`render_with_text`] 提供与布局
//! 测量系统匹配的 [`GlyphRaster`]。GPUI 窗口绘制离屏效果时使用自己的字形栅格器。

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder};
use tiny_skia::{
    BlendMode as SkiaBlendMode, Color, FillRule, FilterQuality, Mask, Paint, Path as SkiaPath,
    PathBuilder, Pattern, Pixmap, PixmapPaint, PremultipliedColorU8, SpreadMode, Transform,
};
use verve_dom::canvas::{blur_pixels, unpremultiply};
use verve_dom::{NodeId, Rect};
use verve_layout::{
    BorderLine, DecorationStyle, DisplayList, FilterOp, FontKey, Glyphs, ImageKey, ImageTable, Rgba,
};
use verve_page::VideoFrameTable;

mod borders;
mod filters;
mod skia;

pub(crate) use filters::{apply_filters, filter_backdrop, filter_group_len, filter_margin};
pub(crate) use skia::rounded;
use skia::{bgra_to_pixmap, linear, ring, rounded_elliptical, skia_blend, solid};

#[cfg(feature = "gpui")]
use crate::glyph_raster::GlyphRasterizer;
use crate::plan::{self, Command, Paint as Fill, Shape, TextClipPlan};
use crate::{masked, raster};

/// Bounded thread-local cache of rasterized SVG pixmaps shared across offscreen effect bakes
/// (`bake_rounded_clip`, `bake_transform`, `bake_filter`, `bake_mask`) so scrolling or animating
/// transforms over large inline SVGs does not re-run `resvg::render` every frame.
const VECTOR_CACHE_MAX_BYTES: usize = 32 << 20;
const VECTOR_CACHE_MAX_SIDE: u32 = 4096;
const VECTOR_CACHE_MAX_PIXELS: u64 = 16 << 20;

type VectorPixmapKey = (ImageKey, u32, u32, Option<u64>);

#[derive(Default)]
struct VectorPixmapCache {
    entries: HashMap<VectorPixmapKey, (Arc<Pixmap>, u64)>,
    bytes: usize,
    clock: u64,
}

impl VectorPixmapCache {
    fn get(&mut self, key: VectorPixmapKey) -> Option<Arc<Pixmap>> {
        self.clock = self.clock.wrapping_add(1);
        let entry = self.entries.get_mut(&key)?;
        entry.1 = self.clock;
        Some(Arc::clone(&entry.0))
    }

    fn insert(&mut self, key: VectorPixmapKey, pixmap: Arc<Pixmap>) {
        let size = pixmap.data().len();
        if size > VECTOR_CACHE_MAX_BYTES {
            return;
        }
        self.clock = self.clock.wrapping_add(1);
        if let Some((old, _)) = self.entries.insert(key, (pixmap, self.clock)) {
            self.bytes = self.bytes.saturating_sub(old.data().len());
        }
        self.bytes += size;
        while self.bytes > VECTOR_CACHE_MAX_BYTES && self.entries.len() > 1 {
            let Some((&oldest_key, _)) = self.entries.iter().min_by_key(|(_, (_, tick))| *tick)
            else {
                break;
            };
            if let Some((evicted, _)) = self.entries.remove(&oldest_key) {
                self.bytes = self.bytes.saturating_sub(evicted.data().len());
            }
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }
}

thread_local! {
    static SHARED_VECTOR_PIXMAPS: RefCell<VectorPixmapCache> =
        RefCell::new(VectorPixmapCache::default());
}

/// 释放当前线程的 SVG 栅格图缓存。宿主应在执行绘制或截图的线程上调用，
/// 其他线程的缓存不会受到影响。
pub fn clear_vector_cache() {
    SHARED_VECTOR_PIXMAPS.with(|cache| cache.borrow_mut().clear());
}

/// Clamps an SVG rasterization target `(w, h)` proportionally within safe side & pixel budgets
/// so large scaled vectors render downsampled instead of failing to blank.
pub(crate) fn clamp_svg_raster_size(w: f32, h: f32) -> (u32, u32) {
    let mut fw = w.max(1.);
    let mut fh = h.max(1.);
    let max_side = VECTOR_CACHE_MAX_SIDE as f32;
    if fw > max_side || fh > max_side {
        let s = max_side / fw.max(fh);
        fw *= s;
        fh *= s;
    }
    let pixels = f64::from(fw) * f64::from(fh);
    if pixels > VECTOR_CACHE_MAX_PIXELS as f64 {
        let s = ((VECTOR_CACHE_MAX_PIXELS as f64) / pixels).sqrt() as f32;
        fw *= s;
        fh *= s;
    }
    (fw.round().max(1.) as u32, fh.round().max(1.) as u32)
}

/// Draws `list` into a `width` x `height` picture over `background` (`None` is transparent), with
/// the containers scrolled to the offsets the list holds except where `offset_of` says otherwise.
pub fn render(
    list: &DisplayList,
    size: (u32, u32),
    background: Option<Rgba>,
    offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
) -> Option<Pixmap> {
    render_with(list, &ImageTable::default(), size, background, offset_of)
}

/// [`render`] with the pictures the page has decoded.
pub fn render_with(
    list: &DisplayList,
    images: &ImageTable,
    size: (u32, u32),
    background: Option<Rgba>,
    offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
) -> Option<Pixmap> {
    render_with_videos(
        list,
        images,
        &VideoFrameTable::default(),
        size,
        background,
        offset_of,
    )
}

/// [`render_with`] with live video frames from [`VideoFrameTable`].
pub fn render_with_videos(
    list: &DisplayList,
    images: &ImageTable,
    videos: &VideoFrameTable,
    size: (u32, u32),
    background: Option<Rgba>,
    offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
) -> Option<Pixmap> {
    render_inner(
        list,
        images,
        videos,
        size,
        background,
        || plan::plan(list, offset_of).commands,
        None,
    )
}

/// A glyph made into coverage for a screenshot: `width` x `height` bytes, one a pixel, row by
/// row, with the top left corner `left`, `top` pixels from the pen position on the baseline.
pub struct GlyphMask {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    pub coverage: Vec<u8>,
}

/// What draws the text of a screenshot: the text system that shaped the page, which knows the
/// fonts its [`FontKey`]s name.
pub trait GlyphRaster {
    /// Glyph `glyph` of `font` at `size` pixels; `None` when it has nothing to draw.
    fn glyph(&self, font: FontKey, glyph: u32, size: f32) -> Option<Arc<GlyphMask>>;
}

/// [`render_with_videos`] with the page's text, made into coverage by `glyphs`.
pub fn render_with_text(
    list: &DisplayList,
    images: &ImageTable,
    videos: &VideoFrameTable,
    size: (u32, u32),
    background: Option<Rgba>,
    offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
    glyphs: &dyn GlyphRaster,
) -> Option<Pixmap> {
    render_inner(
        list,
        images,
        videos,
        size,
        background,
        || plan::plan(list, offset_of).commands,
        Some((glyphs, 1.)),
    )
}

/// 仅栅格化可见视口。目标是设备像素宽、高及每 CSS 像素对应的设备像素数。
/// 滚动偏移和显示清单保留 CSS 坐标，字形栅格器接收设备像素字号。
pub fn render_viewport_with_text(
    list: &DisplayList,
    images: &ImageTable,
    videos: &VideoFrameTable,
    (width, height, scale): (u32, u32, f32),
    background: Option<Rgba>,
    offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
    glyphs: &dyn GlyphRaster,
) -> Option<Pixmap> {
    if width == 0 || height == 0 || !scale.is_finite() || scale <= 0. {
        return None;
    }
    render_inner(
        list,
        images,
        videos,
        (width, height),
        background,
        || {
            let window = Rect::new(0., 0., width as f32 / scale, height as f32 / scale);
            let commands = plan::plan_within(list, offset_of, window).commands;
            if scale == 1. {
                commands
            } else {
                masked::moved_all(&commands, (0, 0), scale)
            }
        },
        Some((glyphs, scale)),
    )
}

fn render_inner(
    list: &DisplayList,
    images: &ImageTable,
    videos: &VideoFrameTable,
    (width, height): (u32, u32),
    background: Option<Rgba>,
    commands: impl FnOnce() -> Vec<Command>,
    glyphs: Option<(&dyn GlyphRaster, f32)>,
) -> Option<Pixmap> {
    let mut picture = Pixmap::new(width.max(1), height.max(1))?;
    if let Some([r, g, b, a]) = background {
        picture.fill(Color::from_rgba(r, g, b, a)?);
    }
    let mut painter = Painter::over(picture, list, images, videos);
    painter.glyphs = glyphs;
    painter.run(&commands());
    Some(painter.picture)
}

/// [`render`] as PNG bytes, with the list's own scroll offsets.
pub fn png(
    list: &DisplayList,
    images: &ImageTable,
    size: (u32, u32),
    background: Option<Rgba>,
) -> Result<Vec<u8>, String> {
    png_with_videos(list, images, &VideoFrameTable::default(), size, background)
}

/// [`png`] with the frames `videos` holds drawn where the list shows its videos (without
/// them a ready `<video>` is an empty box).
pub fn png_with_videos(
    list: &DisplayList,
    images: &ImageTable,
    videos: &VideoFrameTable,
    size: (u32, u32),
    background: Option<Rgba>,
) -> Result<Vec<u8>, String> {
    let picture = render_with_videos(list, images, videos, size, background, &|_| None)
        .ok_or("the picture has no size")?;
    encode_png(picture)
}

/// A rendered picture as PNG bytes.
pub fn encode_png(picture: Pixmap) -> Result<Vec<u8>, String> {
    let (width, height) = (picture.width(), picture.height());
    // The picture is premultiplied; a PNG is straight.
    let mut pixels = picture.take();
    unpremultiply(&mut pixels);
    let mut bytes = Vec::new();
    PngEncoder::new(&mut bytes)
        .write_image(&pixels, width, height, ExtendedColorType::Rgba8)
        .map_err(|error| error.to_string())?;
    Ok(bytes)
}

/// Writes [`png`] to `path`.
pub fn write(
    path: &Path,
    list: &DisplayList,
    images: &ImageTable,
    size: (u32, u32),
    background: Option<Rgba>,
) -> Result<(), String> {
    write_with_videos(
        path,
        list,
        images,
        &VideoFrameTable::default(),
        size,
        background,
    )
}

/// Writes [`png_with_videos`] to `path`.
pub fn write_with_videos(
    path: &Path,
    list: &DisplayList,
    images: &ImageTable,
    videos: &VideoFrameTable,
    size: (u32, u32),
    background: Option<Rgba>,
) -> Result<(), String> {
    let bytes = png_with_videos(list, images, videos, size, background)?;
    std::fs::write(path, bytes).map_err(|error| format!("{}: {error}", path.display()))
}

/// Optional glyph rasterization context threaded into [`Painter`] for offscreen text effects.
#[cfg(feature = "gpui")]
pub(crate) struct GlyphCtx<'a> {
    pub rasterizer: &'a mut GlyphRasterizer,
    pub text_system: Option<&'a Arc<gpui::TextSystem>>,
    pub scale: f32,
}

#[cfg(feature = "gpui")]
impl GlyphCtx<'_> {
    pub(crate) fn reborrow(&mut self) -> GlyphCtx<'_> {
        GlyphCtx {
            rasterizer: self.rasterizer,
            text_system: self.text_system,
            scale: self.scale,
        }
    }
}

/// Zero-sized placeholder when compiled without GPUI (software `GlyphRaster` path only).
#[cfg(not(feature = "gpui"))]
pub(crate) struct GlyphCtx<'a>(core::marker::PhantomData<&'a ()>);

#[cfg(not(feature = "gpui"))]
impl GlyphCtx<'_> {
    pub(crate) fn reborrow(&mut self) -> GlyphCtx<'_> {
        GlyphCtx(core::marker::PhantomData)
    }
}

pub(crate) struct Painter<'a> {
    pub(crate) picture: Pixmap,
    list: &'a DisplayList,
    images: &'a ImageTable,
    videos: &'a VideoFrameTable,
    glyph_ctx: Option<GlyphCtx<'a>>,
    /// The page's pictures made into pixmaps so far, by key and frame.
    pages: Vec<((ImageKey, u32), Arc<Pixmap>)>,
    /// The SVG pictures drawn so far, by key and size.
    vectors: Vec<((ImageKey, u32, u32), Arc<Pixmap>)>,
    /// Live video frames converted to premultiplied RGBA pixmaps so far, by DOM node.
    video_pixmaps: Vec<(NodeId, Arc<Pixmap>)>,
    /// The gradients rasterised so far.
    rasters: Vec<(ImageKey, Pixmap)>,
    /// The mask of the clip the last shape was drawn under.
    mask: Option<(Rect, Mask)>,
    /// Active 2D affine transforms stack (`Shape::TransformBegin` / `TransformEnd`).
    transforms: Vec<Transform>,
    /// Active `mix-blend-mode` stack (`Shape::BlendBegin` / `BlendEnd`).
    blends: Vec<SkiaBlendMode>,
    /// 离屏子组也应沿用同一个字体系统与字形笔位比例。
    glyphs: Option<(&'a dyn GlyphRaster, f32)>,
}

impl<'a> Painter<'a> {
    /// A painter drawing onto `picture`.
    pub(crate) fn over(
        picture: Pixmap,
        list: &'a DisplayList,
        images: &'a ImageTable,
        videos: &'a VideoFrameTable,
    ) -> Self {
        Self::over_with_glyphs(picture, list, images, videos, None)
    }

    /// A painter drawing onto `picture` with optional software glyph rasterization.
    pub(crate) fn over_with_glyphs(
        picture: Pixmap,
        list: &'a DisplayList,
        images: &'a ImageTable,
        videos: &'a VideoFrameTable,
        glyph_ctx: Option<GlyphCtx<'a>>,
    ) -> Self {
        Painter {
            picture,
            list,
            images,
            videos,
            glyph_ctx,
            pages: Vec::new(),
            vectors: Default::default(),
            video_pixmaps: Vec::new(),
            rasters: Default::default(),
            mask: None,
            transforms: Vec::new(),
            blends: Vec::new(),
            glyphs: None,
        }
    }

    fn current_transform(&self) -> Transform {
        self.transforms
            .last()
            .copied()
            .unwrap_or_else(Transform::identity)
    }

    fn current_blend(&self) -> SkiaBlendMode {
        self.blends
            .last()
            .copied()
            .unwrap_or(SkiaBlendMode::SourceOver)
    }

    /// Draws `commands` in order; a mask, filter or text-clip group is made into a picture and laid on.
    pub(crate) fn run(&mut self, commands: &[Command]) {
        let mut at = 0;
        while at < commands.len() {
            if let Shape::MaskBegin(mask) = &commands[at].shape {
                let len = masked::group_len(&commands[at..]);
                let glyph_ctx = self.glyph_ctx.as_mut().map(GlyphCtx::reborrow);
                let surface = masked::BakeSurface {
                    list: self.list,
                    images: self.images,
                    videos: self.videos,
                    scale: 1.,
                };
                if let Some(baked) =
                    masked::bake(surface, &commands[at + 1..at + len], mask, glyph_ctx)
                {
                    let paint = PixmapPaint {
                        blend_mode: self.current_blend(),
                        ..PixmapPaint::default()
                    };
                    self.picture.draw_pixmap(
                        baked.x,
                        baked.y,
                        baked.pixmap.as_ref(),
                        &paint,
                        self.current_transform(),
                        None,
                    );
                }
                at += len + 1;
                continue;
            }
            if let Shape::FilterBegin { bounds, filters } = &commands[at].shape {
                let len = filter_group_len(&commands[at..]);
                let group = &commands[at + 1..at + len];
                self.draw_filtered(*bounds, filters, group);
                at += len + 1;
                continue;
            }
            if let Shape::TextClipBegin(plan) = &commands[at].shape {
                let len = masked::text_clip_group_len(&commands[at..]);
                let group = &commands[at + 1..at + len];
                self.draw_text_clip(plan, group);
                at += len + 1;
                continue;
            }
            if let Shape::RoundedClipBegin { bounds, radii } = &commands[at].shape {
                let len = masked::rounded_clip_group_len(&commands[at..]);
                let group = &commands[at + 1..at + len];
                self.draw_rounded_clip(*bounds, *radii, group);
                at += len + 1;
                continue;
            }
            if let Shape::OpacityBegin(alpha) = &commands[at].shape {
                let len = masked::opacity_group_len(&commands[at..]);
                let group = &commands[at + 1..at + len];
                self.draw_opacity_group(*alpha, group);
                at += len + 1;
                continue;
            }
            self.draw(&commands[at]);
            at += 1;
        }
    }

    fn draw_rounded_clip(&mut self, bounds: Rect, radii: [f32; 4], group: &[Command]) {
        let Some((left, top, width, height)) = masked::device_rect(bounds, 1.) else {
            return;
        };
        let Some(content) = Pixmap::new(width, height) else {
            return;
        };
        let inner = {
            let glyph_ctx = self.glyph_ctx.as_mut().map(GlyphCtx::reborrow);
            let mut sub =
                Painter::over_with_glyphs(content, self.list, self.images, self.videos, glyph_ctx);
            sub.glyphs = self.glyphs;
            sub.run(&masked::moved_all(group, (left, top), 1.));
            sub.picture
        };
        let local = Rect::new(
            bounds.x - left as f32,
            bounds.y - top as f32,
            bounds.width,
            bounds.height,
        );
        let (Some(mut out), Some(path)) = (Pixmap::new(width, height), rounded(local, radii))
        else {
            return;
        };
        let clip_paint = Paint {
            shader: Pattern::new(
                inner.as_ref(),
                SpreadMode::Pad,
                FilterQuality::Nearest,
                1.,
                Transform::identity(),
            ),
            anti_alias: true,
            ..Paint::default()
        };
        out.fill_path(
            &path,
            &clip_paint,
            FillRule::Winding,
            Transform::identity(),
            None,
        );
        let paint = PixmapPaint {
            blend_mode: self.current_blend(),
            ..PixmapPaint::default()
        };
        self.picture.draw_pixmap(
            left,
            top,
            out.as_ref(),
            &paint,
            self.current_transform(),
            None,
        );
    }

    fn draw_opacity_group(&mut self, alpha: f32, group: &[Command]) {
        let Some(bounds) = plan::commands_bounds(group) else {
            return;
        };
        let Some((left, top, width, height)) = masked::device_rect(bounds, 1.) else {
            return;
        };
        let Some(pixmap) = Pixmap::new(width, height) else {
            return;
        };
        let mut inner = {
            let glyph_ctx = self.glyph_ctx.as_mut().map(GlyphCtx::reborrow);
            let mut sub =
                Painter::over_with_glyphs(pixmap, self.list, self.images, self.videos, glyph_ctx);
            sub.glyphs = self.glyphs;
            sub.run(&masked::moved_all(group, (left, top), 1.));
            sub.picture
        };
        let factor = alpha.clamp(0., 1.);
        if factor < 0.999 {
            for byte in inner.data_mut() {
                *byte = (f32::from(*byte) * factor).round() as u8;
            }
        }
        let paint = PixmapPaint {
            blend_mode: self.current_blend(),
            ..PixmapPaint::default()
        };
        self.picture.draw_pixmap(
            left,
            top,
            inner.as_ref(),
            &paint,
            self.current_transform(),
            None,
        );
    }

    fn draw_filtered(&mut self, bounds: Rect, filters: &[FilterOp], group: &[Command]) {
        let margin = filter_margin(filters);
        let left = (bounds.x - margin).floor() as i32;
        let top = (bounds.y - margin).floor() as i32;
        let width = (bounds.width + 2. * margin).ceil().clamp(1., 4096.) as u32;
        let height = (bounds.height + 2. * margin).ceil().clamp(1., 4096.) as u32;
        let Some(pixmap) = Pixmap::new(width, height) else {
            return;
        };
        let filtered = {
            let glyph_ctx = self.glyph_ctx.as_mut().map(GlyphCtx::reborrow);
            let mut sub =
                Painter::over_with_glyphs(pixmap, self.list, self.images, self.videos, glyph_ctx);
            sub.glyphs = self.glyphs;
            sub.run(&masked::moved_all(group, (left, top), 1.));
            apply_filters(&mut sub.picture, filters);
            sub.picture
        };
        let paint = PixmapPaint {
            blend_mode: self.current_blend(),
            ..PixmapPaint::default()
        };
        self.picture.draw_pixmap(
            left,
            top,
            filtered.as_ref(),
            &paint,
            self.current_transform(),
            None,
        );
    }

    #[allow(clippy::too_many_lines)]
    fn draw_text_clip(&mut self, plan: &TextClipPlan, group: &[Command]) {
        let Some((left, top, width, height)) = masked::device_rect(plan.bounds, 1.) else {
            return;
        };
        let (Some(fill_pix), Some(mask_pix)) =
            (Pixmap::new(width, height), Pixmap::new(width, height))
        else {
            return;
        };
        let mut mask_painter = Painter::over_with_glyphs(
            mask_pix,
            self.list,
            self.images,
            self.videos,
            self.glyph_ctx.as_mut().map(GlyphCtx::reborrow),
        );
        mask_painter.glyphs = self.glyphs;
        for cmd in group {
            if let Shape::Glyphs {
                origin,
                size,
                glyphs,
                orientation,
                ..
            } = &cmd.shape
            {
                let local_origin = [origin[0] - left as f32, origin[1] - top as f32];
                let clip_mask = cmd.clip.and_then(|c| {
                    mask_painter.mask_of(Rect::new(
                        c.x - left as f32,
                        c.y - top as f32,
                        c.width,
                        c.height,
                    ))
                });
                mask_painter.draw_glyphs(
                    local_origin,
                    *size,
                    [1., 1., 1., 1.],
                    glyphs,
                    *orientation,
                    clip_mask.as_ref(),
                );
            }
        }
        let mut fill_painter = Painter::over(fill_pix, self.list, self.images, self.videos);
        fill_painter.run(&masked::moved_all(&plan.fills, (left, top), 1.));
        for (dst, m) in fill_painter
            .picture
            .data_mut()
            .chunks_exact_mut(4)
            .zip(mask_painter.picture.data().chunks_exact(4))
        {
            let cov = u16::from(m[3]);
            for c in dst {
                *c = ((u16::from(*c) * cov + 127) / 255) as u8;
            }
        }
        // Semi-transparent or opaque glyph color paints over the clipped background fills.
        if group
            .iter()
            .any(|cmd| matches!(cmd.shape, Shape::Glyphs { color, .. } if color[3] > 0.004))
        {
            let mut over = Painter::over_with_glyphs(
                fill_painter.picture,
                self.list,
                self.images,
                self.videos,
                self.glyph_ctx.as_mut().map(GlyphCtx::reborrow),
            );
            over.glyphs = self.glyphs;
            over.run(&masked::moved_all(group, (left, top), 1.));
            fill_painter.picture = over.picture;
        }
        let paint = PixmapPaint {
            blend_mode: self.current_blend(),
            ..PixmapPaint::default()
        };
        self.picture.draw_pixmap(
            left,
            top,
            fill_painter.picture.as_ref(),
            &paint,
            self.current_transform(),
            None,
        );
    }

    fn draw(&mut self, command: &Command) {
        let mask = command.clip.and_then(|clip| self.mask_of(clip));
        match &command.shape {
            Shape::TransformBegin(m) => {
                self.transforms
                    .push(Transform::from_row(m[0], m[1], m[2], m[3], m[4], m[5]));
            }
            Shape::TransformEnd => {
                self.transforms.pop();
            }
            Shape::BlendBegin(mode) => self.blends.push(skia_blend(*mode)),
            Shape::BlendEnd => {
                self.blends.pop();
            }
            Shape::Fill { .. }
            | Shape::EllipticalFill { .. }
            | Shape::BorderImage { .. }
            | Shape::Border { .. }
            | Shape::StyledBorder { .. }
            | Shape::Shadow { inset: false, .. }
            | Shape::Caret { .. } => self.draw_box_shape(&command.shape, mask.as_ref()),
            Shape::BackdropFilter {
                bounds,
                radii,
                filters,
            } => self.backdrop_filter(*bounds, *radii, filters, mask.as_ref()),
            Shape::Decoration {
                bounds,
                color,
                style,
                ..
            } => self.decoration(*bounds, *color, *style, mask.as_ref()),
            Shape::Picture {
                bounds,
                visible,
                radii,
                image,
                frame,
                alpha,
            } => self.page_picture(
                *bounds,
                *visible,
                *radii,
                (*image, *frame, *alpha),
                mask.as_ref(),
            ),
            Shape::Video {
                bounds,
                visible,
                radii,
                node,
                alpha,
            } => self.video_picture(*bounds, *visible, *radii, (*node, *alpha), mask.as_ref()),
            Shape::Glyphs {
                origin,
                size,
                color,
                glyphs,
                orientation,
                ..
            } => self.draw_glyphs(*origin, *size, *color, glyphs, *orientation, mask.as_ref()),
            Shape::FilterBegin { .. }
            | Shape::FilterEnd
            | Shape::Shadow { .. }
            | Shape::MaskBegin(_)
            | Shape::MaskEnd
            | Shape::TextClipBegin(_)
            | Shape::TextClipEnd
            | Shape::RoundedClipBegin { .. }
            | Shape::RoundedClipEnd
            | Shape::OpacityBegin(_)
            | Shape::OpacityEnd => {}
        }
    }

    fn draw_glyphs(
        &mut self,
        origin: [f32; 2],
        size: f32,
        color: Rgba,
        glyphs: &Glyphs,
        orientation: verve_layout::GlyphOrientation,
        mask: Option<&Mask>,
    ) {
        // A raster the caller lent (`render_with_text`) draws the text; else the painter's own
        // glyph rasterizer does, when it has one.
        if let Some(raster) = self.glyphs {
            self.draw_lent_glyphs(raster, origin, size, color, glyphs, orientation, mask);
            return;
        }
        #[cfg(not(feature = "gpui"))]
        {
            let _ = (origin, size, color, glyphs, orientation, mask);
        }
        #[cfg(feature = "gpui")]
        {
            if color[3] <= 0.004 || self.glyph_ctx.is_none() {
                return;
            }
            let xf = self.current_transform();
            let blend = self.current_blend();
            let [cr, cg, cb, ca] = color;
            let paint = PixmapPaint {
                blend_mode: blend,
                quality: FilterQuality::Bilinear,
                ..PixmapPaint::default()
            };
            for glyph in glyphs.iter() {
                let Some(ctx) = self.glyph_ctx.as_mut() else {
                    return;
                };
                let scale = ctx.scale;
                let Some(bmp) =
                    ctx.rasterizer
                        .rasterize(ctx.text_system, glyph.font, glyph.id, size)
                else {
                    continue;
                };
                let Some(int_size) = tiny_skia::IntSize::from_wh(bmp.width, bmp.height) else {
                    continue;
                };
                let mut rgba = Vec::with_capacity((bmp.width as usize) * (bmp.height as usize) * 4);
                for &cov in &bmp.alpha {
                    let a = (f32::from(cov) / 255.) * ca;
                    rgba.push((cr * a * 255.).round().clamp(0., 255.) as u8);
                    rgba.push((cg * a * 255.).round().clamp(0., 255.) as u8);
                    rgba.push((cb * a * 255.).round().clamp(0., 255.) as u8);
                    rgba.push((a * 255.).round().clamp(0., 255.) as u8);
                }
                let Some(gpix) = Pixmap::from_vec(rgba, int_size) else {
                    continue;
                };
                match orientation {
                    verve_layout::GlyphOrientation::Horizontal => {
                        let gx = origin[0] + glyph.x * scale + bmp.left as f32;
                        let gy = origin[1] + bmp.top as f32;
                        if xf.is_identity() {
                            self.picture.draw_pixmap(
                                gx.round() as i32,
                                gy.round() as i32,
                                gpix.as_ref(),
                                &paint,
                                Transform::identity(),
                                mask,
                            );
                        } else {
                            let placed_xf = xf.pre_translate(gx, gy);
                            self.picture
                                .draw_pixmap(0, 0, gpix.as_ref(), &paint, placed_xf, mask);
                        }
                    }
                    verve_layout::GlyphOrientation::VerticalUpright => {
                        let gx = origin[0] - size * 0.5 + bmp.left as f32;
                        let gy = origin[1] + glyph.x * scale + size * 0.85 + bmp.top as f32;
                        if xf.is_identity() {
                            self.picture.draw_pixmap(
                                gx.round() as i32,
                                gy.round() as i32,
                                gpix.as_ref(),
                                &paint,
                                Transform::identity(),
                                mask,
                            );
                        } else {
                            let placed_xf = xf.pre_translate(gx, gy);
                            self.picture
                                .draw_pixmap(0, 0, gpix.as_ref(), &paint, placed_xf, mask);
                        }
                    }
                    verve_layout::GlyphOrientation::VerticalSideways
                    | verve_layout::GlyphOrientation::SidewaysLr => {
                        let angle = if orientation == verve_layout::GlyphOrientation::SidewaysLr {
                            -90.0
                        } else {
                            90.0
                        };
                        let placed_xf = xf
                            .pre_translate(origin[0], origin[1])
                            .pre_rotate(angle)
                            .pre_translate(glyph.x * scale + bmp.left as f32, bmp.top as f32);
                        self.picture
                            .draw_pixmap(0, 0, gpix.as_ref(), &paint, placed_xf, mask);
                    }
                }
            }
        }
    }

    /// Lays each glyph's coverage from `raster`, in `color`, with its pen position on the
    /// baseline at `origin` moved by the glyph's `x`, snapped to the pixel as the coverage was
    /// made for.
    #[allow(clippy::too_many_arguments)]
    fn draw_lent_glyphs(
        &mut self,
        (raster, scale): (&dyn GlyphRaster, f32),
        origin: [f32; 2],
        size: f32,
        [r, g, b, a]: Rgba,
        glyphs: &Glyphs,
        orientation: verve_layout::GlyphOrientation,
        mask: Option<&Mask>,
    ) {
        let paint = PixmapPaint {
            blend_mode: self.current_blend(),
            ..PixmapPaint::default()
        };
        let transform = self.current_transform();
        let channel = |value: f32, coverage: f32| (value * coverage * 255.).round() as u8;
        for glyph in glyphs.iter() {
            // moved_all 已变换基线原点和字号，只有共享 Glyphs 内的笔位仍是 CSS 像素。
            let advance = glyph.x * scale;
            let Some(coverage) = raster.glyph(glyph.font, glyph.id, size) else {
                continue;
            };
            let Some(mut tinted) = Pixmap::new(coverage.width, coverage.height) else {
                continue;
            };
            for (pixel, &cover) in tinted.pixels_mut().iter_mut().zip(&coverage.coverage) {
                let alpha = a * f32::from(cover) / 255.;
                *pixel = PremultipliedColorU8::from_rgba(
                    channel(r, alpha),
                    channel(g, alpha),
                    channel(b, alpha),
                    channel(1., alpha),
                )
                .unwrap_or(PremultipliedColorU8::TRANSPARENT);
            }
            match orientation {
                verve_layout::GlyphOrientation::Horizontal => {
                    let x = (origin[0] + advance).round() as i32 + coverage.left;
                    let y = origin[1].round() as i32 + coverage.top;
                    self.picture
                        .draw_pixmap(x, y, tinted.as_ref(), &paint, transform, mask);
                }
                verve_layout::GlyphOrientation::VerticalUpright => {
                    let x = (origin[0] - size * 0.5).round() as i32 + coverage.left;
                    let y = (origin[1] + advance + size * 0.85).round() as i32 + coverage.top;
                    self.picture
                        .draw_pixmap(x, y, tinted.as_ref(), &paint, transform, mask);
                }
                verve_layout::GlyphOrientation::VerticalSideways
                | verve_layout::GlyphOrientation::SidewaysLr => {
                    let angle = if orientation == verve_layout::GlyphOrientation::SidewaysLr {
                        -90.0
                    } else {
                        90.0
                    };
                    let placed_xf = transform
                        .pre_translate(origin[0], origin[1])
                        .pre_rotate(angle)
                        .pre_translate(advance + coverage.left as f32, coverage.top as f32);
                    self.picture
                        .draw_pixmap(0, 0, tinted.as_ref(), &paint, placed_xf, mask);
                }
            }
        }
    }

    fn draw_box_shape(&mut self, shape: &Shape, mask: Option<&Mask>) {
        match shape {
            Shape::Fill {
                bounds,
                radii,
                paint,
            } => {
                if let Some(path) = rounded(*bounds, *radii) {
                    self.fill(&path, *bounds, paint, mask);
                }
            }
            Shape::EllipticalFill {
                bounds,
                radii_x,
                radii_y,
                paint,
            } => {
                if let Some(path) = rounded_elliptical(*bounds, *radii_x, *radii_y) {
                    self.fill(&path, *bounds, paint, mask);
                }
            }
            Shape::BorderImage {
                bounds,
                widths,
                paint,
                slice,
                fill_center,
                repeat,
            } => {
                self.draw_border_image(*bounds, *widths, paint, *slice, *fill_center, *repeat, mask)
            }
            Shape::Border {
                bounds,
                radii,
                widths,
                color,
                dashed,
            } => {
                if *dashed {
                    self.draw_styled_border(
                        *bounds,
                        *radii,
                        *widths,
                        [*color; 4],
                        [BorderLine::Dashed; 4],
                        mask,
                    );
                } else if let Some(ring) = ring(*bounds, *radii, *widths) {
                    let mut paint = solid(*color);
                    paint.blend_mode = self.current_blend();
                    let xf = self.current_transform();
                    self.picture
                        .fill_path(&ring, &paint, FillRule::EvenOdd, xf, mask);
                }
            }
            Shape::StyledBorder {
                bounds,
                radii,
                widths,
                colors,
                styles,
            } => self.draw_styled_border(*bounds, *radii, *widths, *colors, *styles, mask),
            Shape::Shadow {
                inset: false,
                bounds,
                radii,
                offset,
                blur,
                spread,
                color,
                ..
            } => self.shadow(*bounds, *radii, [*offset, [*blur, *spread]], *color, mask),
            Shape::Caret { bounds, color } => {
                if let Some(path) = rounded(*bounds, [0.; 4]) {
                    self.fill(&path, *bounds, &Fill::Solid(*color), mask);
                }
            }
            _ => {}
        }
    }

    fn decoration(
        &mut self,
        bounds: Rect,
        color: Rgba,
        style: DecorationStyle,
        mask: Option<&Mask>,
    ) {
        let mut draw_bar = |rect: Rect| {
            if let Some(path) = rounded(rect, [0.; 4]) {
                self.fill(&path, rect, &Fill::Solid(color), mask);
            }
        };
        match style {
            DecorationStyle::Double => {
                let gap = (bounds.height * 1.5).max(1.5);
                draw_bar(Rect::new(
                    bounds.x,
                    bounds.y - gap * 0.5,
                    bounds.width,
                    bounds.height,
                ));
                draw_bar(Rect::new(
                    bounds.x,
                    bounds.y + gap * 0.5,
                    bounds.width,
                    bounds.height,
                ));
            }
            DecorationStyle::Dashed | DecorationStyle::Dotted => {
                let thick = bounds.height.max(1.);
                let (dash, gap) = if style == DecorationStyle::Dotted {
                    (thick, thick)
                } else {
                    (thick * 3., thick * 2.)
                };
                let mut x = bounds.x;
                let end = bounds.x + bounds.width;
                while x < end {
                    let w = dash.min(end - x);
                    draw_bar(Rect::new(x, bounds.y, w, bounds.height));
                    x += dash + gap;
                }
            }
            DecorationStyle::Solid => draw_bar(bounds),
            DecorationStyle::Wavy => {
                let thick = bounds.height.max(1.);
                let amp = (thick * 1.1).max(1.5);
                let step = (amp * 2.5).max(3.);
                let mid_y = bounds.y + bounds.height * 0.5;
                let mut pb = tiny_skia::PathBuilder::new();
                pb.move_to(bounds.x, mid_y);
                let mut x = bounds.x;
                let end = bounds.x + bounds.width;
                let mut dir = -1.0_f32;
                while x < end {
                    let nx = (x + step).min(end);
                    let cx = (x + nx) * 0.5;
                    pb.quad_to(cx, mid_y + dir * amp, nx, mid_y);
                    dir = -dir;
                    x = nx;
                }
                if let Some(path) = pb.finish() {
                    let mut p = solid(color);
                    p.blend_mode = self.current_blend();
                    let stroke = tiny_skia::Stroke {
                        width: thick,
                        ..tiny_skia::Stroke::default()
                    };
                    self.picture
                        .stroke_path(&path, &p, &stroke, self.current_transform(), mask);
                }
            }
        }
    }

    /// A picture the page loaded, the whole of it stretched over `bounds` and cut to `visible`.
    fn page_picture(
        &mut self,
        bounds: Rect,
        visible: Rect,
        radii: [f32; 4],
        (key, frame, alpha): (ImageKey, u32, f32),
        mask: Option<&Mask>,
    ) {
        let Some(pixmap) = self
            .page_pixmap(key, frame)
            .or_else(|| self.vector_pixmap(key, bounds))
        else {
            return;
        };
        self.draw_pixmap(&pixmap, bounds, visible, radii, alpha, mask);
    }

    /// A live video frame stretched over `bounds` and cut to `visible`.
    fn video_picture(
        &mut self,
        bounds: Rect,
        visible: Rect,
        radii: [f32; 4],
        (node, alpha): (NodeId, f32),
        mask: Option<&Mask>,
    ) {
        let Some(pixmap) = self.video_pixmap(node) else {
            return;
        };
        self.draw_pixmap(&pixmap, bounds, visible, radii, alpha, mask);
    }

    fn draw_pixmap(
        &mut self,
        pixmap: &Pixmap,
        bounds: Rect,
        visible: Rect,
        radii: [f32; 4],
        alpha: f32,
        mask: Option<&Mask>,
    ) {
        // Only where the picture is: GPUI draws the part of `visible` inside `bounds`, and the
        // pad of the pattern must not stretch the picture's edge pixels into the rest.
        let Some(shown) = visible.intersection(&bounds) else {
            return;
        };
        let (Some(path), true) = (rounded(shown, radii), pixmap.width() > 0) else {
            return;
        };
        let paint = Paint {
            shader: Pattern::new(
                Pixmap::as_ref(pixmap),
                SpreadMode::Pad,
                FilterQuality::Bilinear,
                alpha,
                Transform::from_row(
                    bounds.width / pixmap.width() as f32,
                    0.,
                    0.,
                    bounds.height / pixmap.height() as f32,
                    bounds.x,
                    bounds.y,
                ),
            ),
            blend_mode: self.current_blend(),
            anti_alias: true,
            ..Paint::default()
        };
        let xf = self.current_transform();
        self.picture
            .fill_path(&path, &paint, FillRule::Winding, xf, mask);
    }

    fn video_pixmap(&mut self, node: NodeId) -> Option<Arc<Pixmap>> {
        if let Some((_, pixmap)) = self.video_pixmaps.iter().find(|(seen, _)| *seen == node) {
            return Some(Arc::clone(pixmap));
        }
        let frame = self.videos.get(node)?;
        let pixmap = Arc::new(bgra_to_pixmap(&frame.pixels, frame.width, frame.height)?);
        self.video_pixmaps.push((node, Arc::clone(&pixmap)));
        Some(pixmap)
    }

    /// The SVG under `key` rasterised to fill `bounds` (one pixel to a CSS pixel), made once.
    fn vector_pixmap(&mut self, key: ImageKey, bounds: Rect) -> Option<Arc<Pixmap>> {
        let (width, height) = clamp_svg_raster_size(bounds.width, bounds.height);
        if let Some((_, pixmap)) = self
            .vectors
            .iter()
            .find(|(seen, _)| *seen == (key, width, height))
        {
            return Some(Arc::clone(pixmap));
        }
        let shared_key = (key, width, height, self.images.vector_revision(key));
        if let Some(cached) = SHARED_VECTOR_PIXMAPS.with(|cache| cache.borrow_mut().get(shared_key))
        {
            self.vectors
                .push(((key, width, height), Arc::clone(&cached)));
            return Some(cached);
        }
        let source = self
            .list
            .vectors
            .iter()
            .find(|spec| spec.key == key)
            .map(|spec| &spec.source)
            .or_else(|| self.images.vector(key))?;
        let mut rgba = verve_layout::rasterize_svg(source, width, height)?;
        for pixel in rgba.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
        verve_dom::canvas::premultiply(&mut rgba);
        let size = tiny_skia::IntSize::from_wh(width, height)?;
        let pixmap = Arc::new(Pixmap::from_vec(rgba, size)?);
        SHARED_VECTOR_PIXMAPS.with(|cache| {
            cache.borrow_mut().insert(shared_key, Arc::clone(&pixmap));
        });
        self.vectors
            .push(((key, width, height), Arc::clone(&pixmap)));
        Some(pixmap)
    }

    /// The frame of a page picture as a premultiplied pixmap, made once.
    fn page_pixmap(&mut self, key: ImageKey, frame: u32) -> Option<Arc<Pixmap>> {
        if let Some((_, pixmap)) = self.pages.iter().find(|(seen, _)| *seen == (key, frame)) {
            return Some(Arc::clone(pixmap));
        }
        let frames = self.images.get(key)?;
        let (bytes, _) = frames.frames.get(frame as usize)?;
        let pixmap = Arc::new(bgra_to_pixmap(bytes, frames.width, frames.height)?);
        self.pages.push(((key, frame), Arc::clone(&pixmap)));
        Some(pixmap)
    }

    fn mask_of(&mut self, clip: Rect) -> Option<Mask> {
        if let Some((seen, mask)) = &self.mask
            && *seen == clip
        {
            return Some(mask.clone());
        }
        let mut mask = Mask::new(self.picture.width(), self.picture.height())?;
        let path = PathBuilder::from_rect(tiny_skia::Rect::from_xywh(
            clip.x,
            clip.y,
            clip.width.max(0.),
            clip.height.max(0.),
        )?);
        mask.fill_path(&path, FillRule::Winding, false, Transform::identity());
        self.mask = Some((clip, mask.clone()));
        Some(mask)
    }

    fn fill(&mut self, path: &SkiaPath, bounds: Rect, with: &Fill, mask: Option<&Mask>) {
        self.fill_rule(path, bounds, with, FillRule::Winding, mask);
    }

    fn fill_rule(
        &mut self,
        path: &SkiaPath,
        bounds: Rect,
        with: &Fill,
        rule: FillRule,
        mask: Option<&Mask>,
    ) {
        let xf = self.current_transform();
        let blend = self.current_blend();
        match with {
            Fill::Solid(color) => {
                let mut paint = solid(*color);
                paint.blend_mode = blend;
                self.picture.fill_path(path, &paint, rule, xf, mask);
            }
            Fill::Linear { angle, from, to } => {
                let Some(shader) = linear(bounds, *angle, *from, *to) else {
                    return;
                };
                let paint = Paint {
                    shader,
                    blend_mode: blend,
                    anti_alias: true,
                    ..Paint::default()
                };
                self.picture.fill_path(path, &paint, rule, xf, mask);
            }
            Fill::Raster { key, alpha } => {
                let Some(picture) = self.raster(*key) else {
                    return;
                };
                let paint = Paint {
                    shader: Pattern::new(
                        picture.as_ref(),
                        SpreadMode::Pad,
                        FilterQuality::Bilinear,
                        *alpha,
                        // The picture is capped in size: it is stretched over the box.
                        Transform::from_row(
                            bounds.width / picture.width() as f32,
                            0.,
                            0.,
                            bounds.height / picture.height() as f32,
                            bounds.x,
                            bounds.y,
                        ),
                    ),
                    blend_mode: blend,
                    anti_alias: true,
                    ..Paint::default()
                };
                self.picture.fill_path(path, &paint, rule, xf, mask);
            }
        }
    }

    fn backdrop_filter(
        &mut self,
        bounds: Rect,
        radii: [f32; 4],
        filters: &[FilterOp],
        clip_mask: Option<&Mask>,
    ) {
        let pw = self.picture.width() as i32;
        let ph = self.picture.height() as i32;
        let x0 = (bounds.x.floor() as i32).clamp(0, pw);
        let y0 = (bounds.y.floor() as i32).clamp(0, ph);
        let x1 = ((bounds.x + bounds.width).ceil() as i32).clamp(0, pw);
        let y1 = ((bounds.y + bounds.height).ceil() as i32).clamp(0, ph);
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let (w, h) = ((x1 - x0) as u32, (y1 - y0) as u32);
        let Some(mut crop) = Pixmap::new(w, h) else {
            return;
        };
        let src = self.picture.data();
        let dst = crop.data_mut();
        let src_stride = (pw as usize) * 4;
        let dst_stride = (w as usize) * 4;
        for row in 0..h as usize {
            let sy = (y0 as usize + row) * src_stride + (x0 as usize) * 4;
            let dy = row * dst_stride;
            dst[dy..dy + dst_stride].copy_from_slice(&src[sy..sy + dst_stride]);
        }
        let (Some(crop), Some(path)) = (filter_backdrop(&crop, filters), rounded(bounds, radii))
        else {
            return;
        };
        let paint = Paint {
            shader: Pattern::new(
                crop.as_ref(),
                SpreadMode::Pad,
                FilterQuality::Nearest,
                1.,
                Transform::from_translate(x0 as f32, y0 as f32),
            ),
            blend_mode: SkiaBlendMode::Source,
            anti_alias: true,
            ..Paint::default()
        };
        let xf = self.current_transform();
        self.picture
            .fill_path(&path, &paint, FillRule::Winding, xf, clip_mask);
    }

    /// The gradient `key` names, rasterised once.
    fn raster(&mut self, key: ImageKey) -> Option<Pixmap> {
        if let Some((_, picture)) = self.rasters.iter().find(|(seen, _)| *seen == key) {
            return Some(picture.clone());
        }
        let spec = self.list.rasters.iter().find(|spec| spec.key == key)?;
        let drawn = raster::rasterize(spec, 1.);
        let size = tiny_skia::IntSize::from_wh(drawn.width, drawn.height)?;
        let picture = Pixmap::from_vec(drawn.rgba, size)?;
        self.rasters.push((key, picture.clone()));
        Some(picture)
    }

    /// A blurred shadow: the box's shape grown by the spread and moved by the offset, drawn on a
    /// layer of its own, blurred, and laid on the picture.
    fn shadow(
        &mut self,
        bounds: Rect,
        radii: [f32; 4],
        [offset, [blur, spread]]: [[f32; 2]; 2],
        color: Rgba,
        mask: Option<&Mask>,
    ) {
        if color[3] <= 0. {
            return;
        }
        // Three box-blur passes approximate Gaussian `sigma = blur / 2` with `3 * sigma = 1.5 * blur` reach.
        let reach = (blur.max(0.) * 1.5).ceil() as i32 + 2;
        let shape = Rect::new(
            bounds.x + offset[0] - spread,
            bounds.y + offset[1] - spread,
            bounds.width + 2. * spread,
            bounds.height + 2. * spread,
        );
        if shape.width <= 0. || shape.height <= 0. {
            return;
        }
        let orig_radii = radii;
        let shadow_radii = outer_shadow_radii(radii, spread, [shape.width, shape.height]);
        let left = shape.x.floor() as i32 - reach;
        let top = shape.y.floor() as i32 - reach;
        let width = (shape.width.ceil() as i32 + 2 * reach + 1).max(1) as u32;
        let height = (shape.height.ceil() as i32 + 2 * reach + 1).max(1) as u32;
        let (Some(mut layer), Some(path)) = (
            Pixmap::new(width, height),
            rounded(
                Rect::new(
                    shape.x - left as f32,
                    shape.y - top as f32,
                    shape.width,
                    shape.height,
                ),
                shadow_radii,
            ),
        ) else {
            return;
        };
        layer.fill_path(
            &path,
            &solid(color),
            FillRule::Winding,
            Transform::identity(),
            None,
        );
        blur_pixels(&mut layer, blur / 2.);
        // CSS Backgrounds 3 §7.1.3: outer drop shadows are clipped outside the border box so they
        // never show through a transparent or semi-transparent box interior.
        if let Some(cut) = rounded(
            Rect::new(
                bounds.x - left as f32,
                bounds.y - top as f32,
                bounds.width,
                bounds.height,
            ),
            orig_radii,
        ) {
            let mut punch = solid([1., 1., 1., 1.]);
            punch.blend_mode = SkiaBlendMode::DestinationOut;
            layer.fill_path(&cut, &punch, FillRule::Winding, Transform::identity(), None);
        }
        let paint = PixmapPaint {
            blend_mode: self.current_blend(),
            ..PixmapPaint::default()
        };
        self.picture.draw_pixmap(
            left,
            top,
            layer.as_ref(),
            &paint,
            self.current_transform(),
            mask,
        );
    }
}

/// CSS Backgrounds 3 §7.1.1: outer shadow corner radii grow by `spread` only for non-zero corners,
/// shrink smoothly for negative `spread`, and clamp to `shadow_size` to avoid corner overlap.
pub(crate) fn outer_shadow_radii(radii: [f32; 4], spread: f32, shadow_size: [f32; 2]) -> [f32; 4] {
    let mut out = radii.map(|r| {
        let r = r.max(0.);
        if r == 0. {
            0.
        } else if spread >= 0. || r >= -spread {
            r + spread
        } else {
            let ratio = r / -spread;
            (r + spread * (1. + (ratio - 1.).powi(3))).max(0.)
        }
    });
    let [w, h] = shadow_size;
    let scale = [
        w / (out[0] + out[1]),
        h / (out[1] + out[2]),
        w / (out[2] + out[3]),
        h / (out[3] + out[0]),
    ]
    .into_iter()
    .filter(|ratio| ratio.is_finite())
    .fold(1_f32, f32::min);
    if scale < 1. {
        out = out.map(|r| r * scale);
    }
    out
}

#[cfg(test)]
mod tests;

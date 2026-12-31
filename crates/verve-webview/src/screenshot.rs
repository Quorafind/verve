//! 用 tiny-skia 将网页绘制到图像，无需创建窗口。使用与交互视图相同的
//! [绘制计划](crate::plan)，抗锯齿与阴影模糊等效果可能因后端而异。
//!
//! 截图模块没有内置字体。若要绘制文字，请向 [`render_with_text`] 提供与布局
//! 测量系统匹配的 [`GlyphRaster`]。GPUI 窗口绘制离屏效果时使用自己的字形栅格器。

use std::cell::RefCell;
use std::collections::HashMap;
#[cfg(feature = "png")]
use std::path::Path;
use std::sync::Arc;

#[cfg(feature = "png")]
use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};
use tiny_skia::{
    BlendMode as SkiaBlendMode, Color, FillRule, FilterQuality, Mask, Paint, Path as SkiaPath,
    PathBuilder, Pattern, Pixmap, PixmapPaint, SpreadMode, Transform,
};
use verve_dom::canvas::blur_pixels;
#[cfg(feature = "png")]
use verve_dom::canvas::unpremultiply;
use verve_dom::{NodeId, Rect};
use verve_layout::{
    BorderLine, DecorationStyle, DisplayList, FilterOp, FontKey, Glyphs, ImageKey, ImageTable, Rgba,
};
use verve_page::VideoFrameTable;

mod borders;
mod filters;
pub mod glyph;
mod glyph_mask;
mod layers;
mod skia;
mod viewport;

pub use crate::masked::layer_rect;
pub use glyph_mask::GlyphMask;
pub use viewport::{LayerRaster, raster_target, render_viewport_with_text};

pub(crate) use filters::{apply_filters, filter_backdrop, filter_group_len, filter_margin};
use glyph_mask::GlyphTint;
use layers::scale_opacity;
pub(crate) use skia::rounded;
use skia::{bgra_to_pixmap, linear, ring, rounded_elliptical, skia_blend, solid};

#[cfg(feature = "gpui")]
use crate::glyph_raster::GlyphRasterizer;
use crate::plan::{self, Command, Paint as Fill, Shape};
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
        Pixmap::new(size.0.max(1), size.1.max(1))?,
        background,
        || plan::plan(list, offset_of).commands,
        None,
    )
}

/// What draws the text of a screenshot: the text system that shaped the page, which knows the
/// fonts its [`FontKey`]s name.
pub trait GlyphRaster {
    /// Glyph `glyph` of `font` at `size` pixels; `None` when it has nothing to draw.
    fn glyph(&self, font: FontKey, glyph: u32, size: f32) -> Option<Arc<GlyphMask>>;

    /// 释放可重建的字形缓存，保留已发布清单引用的字体和字形编号。
    fn release_cached_glyphs(&self) {}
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
        Pixmap::new(size.0.max(1), size.1.max(1))?,
        background,
        || plan::plan(list, offset_of).commands,
        Some((glyphs, 1.)),
    )
}

fn render_inner<C: AsRef<[Command]>>(
    list: &DisplayList,
    images: &ImageTable,
    videos: &VideoFrameTable,
    mut picture: Pixmap,
    background: Option<Rgba>,
    commands: impl FnOnce() -> C,
    glyphs: Option<(&dyn GlyphRaster, f32)>,
) -> Option<Pixmap> {
    if let Some([r, g, b, a]) = background {
        picture.fill(Color::from_rgba(r, g, b, a)?);
    }
    let mut painter = Painter::over(picture, list, images, videos);
    painter.glyphs = glyphs;
    painter.run(commands().as_ref());
    Some(painter.picture)
}

/// [`render`] as PNG bytes, with the list's own scroll offsets.
#[cfg(feature = "png")]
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
#[cfg(feature = "png")]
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
#[cfg(feature = "png")]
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
#[cfg(feature = "png")]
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
#[cfg(feature = "png")]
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
    rasters: Vec<(ImageKey, Arc<Pixmap>)>,
    /// The mask of the clip the last shape was drawn under.
    mask: Option<(Rect, Arc<Mask>)>,
    /// Active 2D affine transforms stack (`Shape::TransformBegin` / `TransformEnd`).
    transforms: Vec<Transform>,
    /// Active `mix-blend-mode` stack (`Shape::BlendBegin` / `BlendEnd`).
    blends: Vec<SkiaBlendMode>,
    /// 离屏子组也应沿用同一个字体系统与字形笔位比例。
    pub(crate) glyphs: Option<(&'a dyn GlyphRaster, f32)>,
    // 局部刷新时顶层字形和圆角组按整帧计算，在贴回画布时才平移。
    #[cfg(feature = "renderer-process")]
    patch_origin: (i32, i32),
    /// 跨进程直通且被上层 HTML 遮挡的视频/GPU 画布节点集合：绘制时在对应区域清除为透明挖孔。
    #[cfg(feature = "renderer-process")]
    pub(super) video_holes: Option<&'a std::collections::HashSet<NodeId>>,
}

#[cfg(feature = "gpui")]
fn tint_glyph(bmp: &crate::glyph_raster::GlyphBitmap, [cr, cg, cb, ca]: Rgba) -> Option<Pixmap> {
    let int_size = tiny_skia::IntSize::from_wh(bmp.width, bmp.height)?;
    let mut rgba = Vec::with_capacity((bmp.width as usize) * (bmp.height as usize) * 4);
    for &cov in &bmp.alpha {
        let a = (f32::from(cov) / 255.) * ca;
        rgba.push((cr * a * 255.).round().clamp(0., 255.) as u8);
        rgba.push((cg * a * 255.).round().clamp(0., 255.) as u8);
        rgba.push((cb * a * 255.).round().clamp(0., 255.) as u8);
        rgba.push((a * 255.).round().clamp(0., 255.) as u8);
    }
    Pixmap::from_vec(rgba, int_size)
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
            #[cfg(feature = "renderer-process")]
            patch_origin: (0, 0),
            #[cfg(feature = "renderer-process")]
            video_holes: None,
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
                if self.outside(mask.bounds) {
                    at += len + 1;
                    continue;
                }
                let glyph_ctx = self.glyph_ctx.as_mut().map(GlyphCtx::reborrow);
                let surface = masked::BakeSurface {
                    list: self.list,
                    images: self.images,
                    videos: self.videos,
                    scale: 1.,
                };
                if let Some(baked) = masked::bake(
                    surface,
                    &commands[at + 1..at + len],
                    mask,
                    glyph_ctx,
                    self.glyphs,
                ) {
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

    // 局部栅格沿用全页命令。坐标已按 DPR 缩放并扣除绘制原点。
    // 只对覆盖范围已知的形状剔除，给边缘取整和抗锯齿留一个设备像素。
    fn outside(&self, shown: Rect) -> bool {
        let xf = self.current_transform();
        if !xf.is_finite()
            || !(xf.is_identity() || xf.is_translate())
            || shown.width < 0.
            || shown.height < 0.
        {
            return false;
        }
        let left = shown.x + xf.tx;
        let top = shown.y + xf.ty;
        let right = (shown.x + shown.width) + xf.tx;
        let bottom = (shown.y + shown.height) + xf.ty;
        [left, top, right, bottom].into_iter().all(f32::is_finite)
            && (right < -1.
                || bottom < -1.
                || left > self.picture.width() as f32 + 1.
                || top > self.picture.height() as f32 + 1.)
    }

    fn command_outside(&self, command: &Command) -> bool {
        let outside = match &command.shape {
            Shape::Picture {
                bounds, visible, ..
            } => visible
                .intersection(bounds)
                .is_none_or(|shown| self.outside(shown)),
            Shape::Fill { bounds, .. }
            | Shape::EllipticalFill { bounds, .. }
            | Shape::Caret { bounds, .. } => self.outside(*bounds),
            _ => false,
        };
        if outside {
            return true;
        }
        // mask_of 在设备坐标中绘制裁剪框，不跟随图元的当前变换。
        // 仅跳过确定被完全遮掉的叶节点，保留所有成组命令和退化裁剪。
        if let Some(clip) = command.clip
            && matches!(
                command.shape,
                Shape::Picture { .. }
                    | Shape::Glyphs { .. }
                    | Shape::Fill { .. }
                    | Shape::EllipticalFill { .. }
                    | Shape::Caret { .. }
            )
            && (clip.x > self.picture.width() as f32 + 1.
                || clip.y > self.picture.height() as f32 + 1.
                || clip.x + clip.width < -1.
                || clip.y + clip.height < -1.)
            && tiny_skia::Rect::from_xywh(clip.x, clip.y, clip.width, clip.height).is_some()
            && clip.width > 0.
            && clip.height > 0.
        {
            return true;
        }
        false
    }

    fn draw(&mut self, command: &Command) {
        if self.command_outside(command) {
            return;
        }
        let clip_mask = command.clip.and_then(|clip| self.mask_of(clip));
        let mask = clip_mask.as_deref();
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
            | Shape::Caret { .. } => self.draw_box_shape(&command.shape, mask),
            Shape::BackdropFilter {
                bounds,
                radii,
                filters,
            } => self.backdrop_filter(*bounds, *radii, filters, mask),
            Shape::Decoration {
                bounds,
                color,
                style,
                ..
            } => self.decoration(*bounds, *color, *style, mask),
            Shape::Picture {
                bounds,
                visible,
                radii,
                image,
                frame,
                alpha,
            } => self.page_picture(*bounds, *visible, *radii, (*image, *frame, *alpha), mask),
            Shape::Video {
                bounds,
                visible,
                radii,
                node,
                alpha,
            } => self.video_picture(*bounds, *visible, *radii, (*node, *alpha), mask),
            Shape::Glyphs {
                origin,
                size,
                color,
                glyphs,
                orientation,
                ..
            } => self.draw_glyphs(*origin, *size, *color, glyphs, *orientation, mask),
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
                let Some(gpix) = tint_glyph(&bmp, color) else {
                    continue;
                };
                let (gx, gy) = match orientation {
                    verve_layout::GlyphOrientation::Horizontal => {
                        let gx = origin[0] + glyph.x * scale + bmp.left as f32;
                        let gy = origin[1] + bmp.top as f32;
                        (gx, gy)
                    }
                    verve_layout::GlyphOrientation::VerticalUpright => {
                        let gx = origin[0] - size * 0.5 + bmp.left as f32;
                        let gy = origin[1] + glyph.x * scale + size * 0.85 + bmp.top as f32;
                        (gx, gy)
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
                        continue;
                    }
                };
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
        color: Rgba,
        glyphs: &Glyphs,
        orientation: verve_layout::GlyphOrientation,
        mask: Option<&Mask>,
    ) {
        use verve_layout::GlyphOrientation::{
            Horizontal, SidewaysLr, VerticalSideways, VerticalUpright,
        };
        let paint = PixmapPaint {
            blend_mode: self.current_blend(),
            ..PixmapPaint::default()
        };
        let transform = self.current_transform();
        let clip = transform
            .is_identity()
            .then_some((self.picture.width(), self.picture.height()));
        let mut tint = GlyphTint::new(color);
        for glyph in glyphs.iter() {
            // moved_all 已变换基线原点和字号，只有共享 Glyphs 内的笔位仍是 CSS 像素。
            let advance = glyph.x * scale;
            let Some(coverage) = raster.glyph(glyph.font, glyph.id, size) else {
                continue;
            };
            let pen = match orientation {
                Horizontal => Some((origin[0] + advance, origin[1])),
                VerticalUpright => {
                    Some((origin[0] - size * 0.5, origin[1] + advance + size * 0.85))
                }
                VerticalSideways | SidewaysLr => None,
            };
            let (x, y, placed) = if let Some((px, py)) = pen {
                let (x, y) = coverage.top_left(px, py);
                #[cfg(feature = "renderer-process")]
                let (x, y) = (
                    x.saturating_sub(self.patch_origin.0),
                    y.saturating_sub(self.patch_origin.1),
                );
                (x, y, transform)
            } else {
                let angle = if orientation == SidewaysLr {
                    -90.0
                } else {
                    90.0
                };
                let placed = transform
                    .pre_translate(origin[0], origin[1])
                    .pre_rotate(angle)
                    .pre_translate(advance + coverage.left as f32, coverage.top as f32);
                (0, 0, placed)
            };
            let clip = if pen.is_some() { clip } else { None };
            if let Some((x, y, tinted)) = coverage.tinted((x, y), clip, &mut tint) {
                self.picture
                    .draw_pixmap(x, y, tinted.as_ref(), &paint, placed, mask);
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
        if mask.is_none()
            && alpha == 1.
            && radii == [0.; 4]
            && self.current_blend() == SkiaBlendMode::SourceOver
            && self.current_transform().is_identity()
            && visible.intersection(&bounds) == Some(bounds)
            && self.copy_opaque_picture(key, frame, bounds)
        {
            return;
        }
        let Some(pixmap) = self
            .page_pixmap(key, frame)
            .or_else(|| self.vector_pixmap(key, bounds))
        else {
            return;
        };
        self.draw_pixmap(&pixmap, bounds, visible, radii, alpha, mask);
    }

    /// 整数平移的原尺寸图在 tiny-skia 中按最近邻采样。完全不透明时，
    /// SourceOver 等价于覆盖，直接换通道写入可省掉每张图的临时位图。
    fn copy_opaque_picture(&mut self, key: ImageKey, frame: u32, bounds: Rect) -> bool {
        let Some(frames) = self.images.get(key) else {
            return false;
        };
        let (w, h) = (frames.width, frames.height);
        let (x, y) = (bounds.x as u32, bounds.y as u32);
        if w == 0
            || h == 0
            || bounds != Rect::new(x as f32, y as f32, w as f32, h as f32)
            || w > self.picture.width().saturating_sub(x)
            || h > self.picture.height().saturating_sub(y)
        {
            return false;
        }
        let Some((bytes, _)) = frames.frames.get(frame as usize) else {
            return false;
        };
        // 写入前检查整帧。即使最后一个像素有透明度，回退时也要保留原底色。
        let row_len = w as usize * 4;
        if bytes.len() != row_len * h as usize
            || bytes.as_chunks::<4>().0.iter().any(|p| p[3] != 255)
        {
            return false;
        }
        let stride = self.picture.width() as usize * 4;
        let start = y as usize * stride + x as usize * 4;
        let target = &mut self.picture.data_mut()[start..];
        for (src, dst) in bytes.chunks_exact(row_len).zip(target.chunks_mut(stride)) {
            let pixels = dst[..row_len].as_chunks_mut::<4>().0;
            for (out, &[b, g, r, a]) in pixels.iter_mut().zip(src.as_chunks::<4>().0) {
                *out = [r, g, b, a];
            }
        }
        true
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
        #[cfg(feature = "renderer-process")]
        if self.video_holes.is_some_and(|holes| holes.contains(&node)) {
            if let Some(shown) = visible.intersection(&bounds)
                && let Some(path) = rounded(shown, radii)
            {
                let mut paint = Paint {
                    blend_mode: SkiaBlendMode::Clear,
                    anti_alias: true,
                    ..Paint::default()
                };
                paint.set_color_rgba8(0, 0, 0, 0);
                let xf = self.current_transform();
                self.picture
                    .fill_path(&path, &paint, FillRule::Winding, xf, mask);
            }
            return;
        }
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
    #[cfg(feature = "svg")]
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
        for pixel in rgba.as_chunks_mut::<4>().0 {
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

    #[cfg(not(feature = "svg"))]
    fn vector_pixmap(&mut self, _key: ImageKey, _bounds: Rect) -> Option<Arc<Pixmap>> {
        None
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

    fn mask_of(&mut self, clip: Rect) -> Option<Arc<Mask>> {
        // 裁剪在设备坐标中进行。覆盖整个目标时无需分配逐像素的遮罩。
        if clip.x <= 0.
            && clip.y <= 0.
            && clip.x + clip.width >= self.picture.width() as f32
            && clip.y + clip.height >= self.picture.height() as f32
        {
            return None;
        }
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
        // 画笔只借用遮罩。相邻命令同一裁剪框可共享底层缓冲区。
        let mask = Arc::new(mask);
        self.mask = Some((clip, Arc::clone(&mask)));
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
                        Pixmap::as_ref(&picture),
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
    fn raster(&mut self, key: ImageKey) -> Option<Arc<Pixmap>> {
        if let Some((_, picture)) = self.rasters.iter().find(|(seen, _)| *seen == key) {
            return Some(Arc::clone(picture));
        }
        let spec = self.list.rasters.iter().find(|spec| spec.key == key)?;
        let drawn = raster::rasterize(spec, 1.);
        let size = tiny_skia::IntSize::from_wh(drawn.width, drawn.height)?;
        let picture = Arc::new(Pixmap::from_vec(drawn.rgba, size)?);
        self.rasters.push((key, Arc::clone(&picture)));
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
        if self.outside(Rect::new(
            left as f32,
            top as f32,
            width as f32,
            height as f32,
        )) {
            return;
        }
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
mod glyph_bounds;
#[cfg(test)]
mod tests;

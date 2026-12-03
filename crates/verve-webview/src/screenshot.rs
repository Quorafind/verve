//! A page drawn into a picture without a window: `--screenshot <path>`, and the tests that compare
//! what the layout makes of a page with what Chromium drew.
//!
//! It replays the same [plan](crate::plan) the GPUI element does, with tiny-skia. Its edges are its
//! own (anti-aliasing, the blur of a shadow), so a comparison with another renderer allows a
//! little difference. Inset shadows and dashed borders are not drawn as such: an inset shadow is
//! left out and a dashed border is solid.

use std::path::Path;
use std::sync::Arc;

use image::codecs::png::PngEncoder;
use image::{ExtendedColorType, ImageEncoder};
use tiny_skia::{
    BlendMode as SkiaBlendMode, Color, FillRule, FilterQuality, GradientStop, LinearGradient, Mask,
    Paint, Path as SkiaPath, PathBuilder, Pattern, Pixmap, PixmapPaint, Point, SpreadMode,
    Transform,
};
use verve_dom::canvas::{blur_pixels, premultiply, unpremultiply};
use verve_dom::{NodeId, Rect};
use verve_layout::{
    BlendMode, DecorationStyle, DisplayList, FilterOp, ImageKey, ImageTable, Rgba, gradient_line,
};
use verve_page::VideoFrameTable;

use crate::plan::{self, Command, Paint as Fill, Shape};
use crate::{masked, raster};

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
    (width, height): (u32, u32),
    background: Option<Rgba>,
    offset_of: &dyn Fn(NodeId) -> Option<[f32; 2]>,
) -> Option<Pixmap> {
    let mut picture = Pixmap::new(width.max(1), height.max(1))?;
    if let Some([r, g, b, a]) = background {
        picture.fill(Color::from_rgba(r, g, b, a)?);
    }
    let mut painter = Painter::over(picture, list, images, videos);
    painter.run(&plan::plan(list, offset_of).commands);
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

pub(crate) struct Painter<'a> {
    pub(crate) picture: Pixmap,
    list: &'a DisplayList,
    images: &'a ImageTable,
    videos: &'a VideoFrameTable,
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
}

impl<'a> Painter<'a> {
    /// A painter drawing onto `picture`.
    pub(crate) fn over(
        picture: Pixmap,
        list: &'a DisplayList,
        images: &'a ImageTable,
        videos: &'a VideoFrameTable,
    ) -> Self {
        Painter {
            picture,
            list,
            images,
            videos,
            pages: Vec::new(),
            vectors: Default::default(),
            video_pixmaps: Vec::new(),
            rasters: Default::default(),
            mask: None,
            transforms: Vec::new(),
            blends: Vec::new(),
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

    /// Draws `commands` in order; a mask or filter group is made into a picture and laid on.
    pub(crate) fn run(&mut self, commands: &[Command]) {
        let mut at = 0;
        while at < commands.len() {
            if let Shape::MaskBegin(mask) = &commands[at].shape {
                let len = masked::group_len(&commands[at..]);
                if let Some(baked) = masked::bake(
                    self.list,
                    self.images,
                    self.videos,
                    &commands[at + 1..at + len],
                    mask,
                    1.,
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
            self.draw(&commands[at]);
            at += 1;
        }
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
        let mut sub = Painter::over(pixmap, self.list, self.images, self.videos);
        sub.run(&masked::moved_all(group, (left, top), 1.));
        apply_filters(&mut sub.picture, filters);
        let paint = PixmapPaint {
            blend_mode: self.current_blend(),
            ..PixmapPaint::default()
        };
        self.picture.draw_pixmap(
            left,
            top,
            sub.picture.as_ref(),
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
            | Shape::Caret { .. } => self.draw_box_shape(&command.shape, mask.as_ref()),
            Shape::BackdropFilter {
                bounds,
                radii,
                filters,
            } => self.backdrop_filter(*bounds, *radii, filters, mask.as_ref()),
            Shape::Shadow {
                inset: false,
                bounds,
                radii,
                offset,
                blur,
                spread,
                color,
            } => self.shadow(
                *bounds,
                *radii,
                [*offset, [*blur, *spread]],
                *color,
                mask.as_ref(),
            ),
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
            Shape::FilterBegin { .. }
            | Shape::FilterEnd
            | Shape::Shadow { .. }
            | Shape::MaskBegin(_)
            | Shape::MaskEnd
            | Shape::Glyphs { .. } => {}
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
                fill_center,
                ..
            } => {
                let path = if *fill_center {
                    rounded(*bounds, [0.; 4])
                } else {
                    ring(*bounds, [0.; 4], *widths)
                };
                if let Some(path) = path {
                    self.fill_rule(&path, *bounds, paint, FillRule::EvenOdd, mask);
                }
            }
            Shape::Border {
                bounds,
                radii,
                widths,
                color,
                ..
            } => {
                if let Some(ring) = ring(*bounds, *radii, *widths) {
                    let mut paint = solid(*color);
                    paint.blend_mode = self.current_blend();
                    let xf = self.current_transform();
                    self.picture
                        .fill_path(&ring, &paint, FillRule::EvenOdd, xf, mask);
                }
            }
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
            DecorationStyle::Solid | DecorationStyle::Wavy => draw_bar(bounds),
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
        let width = bounds.width.round().clamp(1., 8192.) as u32;
        let height = bounds.height.round().clamp(1., 8192.) as u32;
        if let Some((_, pixmap)) = self
            .vectors
            .iter()
            .find(|(seen, _)| *seen == (key, width, height))
        {
            return Some(Arc::clone(pixmap));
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
        apply_filters(&mut crop, filters);
        let Some(path) = rounded(bounds, radii) else {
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
        let reach = blur.max(0.).ceil() as i32 + 1;
        let shape = Rect::new(
            bounds.x + offset[0] - spread,
            bounds.y + offset[1] - spread,
            bounds.width + 2. * spread,
            bounds.height + 2. * spread,
        );
        let radii = radii.map(|radius| (radius + spread).max(0.));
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
                radii,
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
        self.picture.draw_pixmap(
            left,
            top,
            layer.as_ref(),
            &PixmapPaint::default(),
            Transform::identity(),
            mask,
        );
    }
}

fn solid([r, g, b, a]: Rgba) -> Paint<'static> {
    let mut paint = Paint {
        anti_alias: true,
        ..Paint::default()
    };
    paint.set_color(Color::from_rgba(r, g, b, a).unwrap_or(Color::TRANSPARENT));
    paint
}

/// The shader of a two-stop linear gradient over `bounds`: CSS's gradient line, centred in the
/// box, as long as the box is along it.
fn linear(
    bounds: Rect,
    angle: f32,
    (from, at): (Rgba, f32),
    (to, then): (Rgba, f32),
) -> Option<tiny_skia::Shader<'static>> {
    let ([dx, dy], length) = gradient_line(angle, [bounds.width, bounds.height]);
    let (cx, cy) = (bounds.x + bounds.width / 2., bounds.y + bounds.height / 2.);
    let start = Point::from_xy(cx - dx * length / 2., cy - dy * length / 2.);
    let end = Point::from_xy(cx + dx * length / 2., cy + dy * length / 2.);
    let color = |[r, g, b, a]: Rgba| Color::from_rgba(r, g, b, a);
    LinearGradient::new(
        start,
        end,
        vec![
            GradientStop::new(at.clamp(0., 1.), color(from)?),
            GradientStop::new(then.clamp(0., 1.), color(to)?),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    )
}

/// A rectangle with rounded corners (top left, top right, bottom right, bottom left). Radii that
/// would overlap along an edge are scaled down together (CSS Backgrounds 3, "Corner Overlap");
/// one corner may be as big as the box is high or wide, as in `border-start-start-radius: 24px`
/// on a 50 by 30 box.
fn rounded(rect: Rect, radii: [f32; 4]) -> Option<SkiaPath> {
    rounded_elliptical(rect, radii, radii)
}

/// A rectangle with distinct horizontal (`rx`) and vertical (`ry`) corner radii.
fn rounded_elliptical(rect: Rect, radii_x: [f32; 4], radii_y: [f32; 4]) -> Option<SkiaPath> {
    let rx = radii_x.map(|r| r.max(0.));
    let ry = radii_y.map(|r| r.max(0.));
    let scale = [
        rect.width / (rx[0] + rx[1]),
        rect.height / (ry[1] + ry[2]),
        rect.width / (rx[2] + rx[3]),
        rect.height / (ry[3] + ry[0]),
    ]
    .into_iter()
    .filter(|ratio| ratio.is_finite())
    .fold(1_f32, f32::min);
    let [tlx, trx, brx, blx] = rx.map(|r| r * scale);
    let [tly, try_, bry, bly] = ry.map(|r| r * scale);
    let k = 0.552_284_8;
    let (x, y, right, bottom) = (rect.x, rect.y, rect.x + rect.width, rect.y + rect.height);
    let mut path = PathBuilder::new();
    path.move_to(x + tlx, y);
    path.line_to(right - trx, y);
    path.cubic_to(
        right - trx * (1. - k),
        y,
        right,
        y + try_ * (1. - k),
        right,
        y + try_,
    );
    path.line_to(right, bottom - bry);
    path.cubic_to(
        right,
        bottom - bry * (1. - k),
        right - brx * (1. - k),
        bottom,
        right - brx,
        bottom,
    );
    path.line_to(x + blx, bottom);
    path.cubic_to(
        x + blx * (1. - k),
        bottom,
        x,
        bottom - bly * (1. - k),
        x,
        bottom - bly,
    );
    path.line_to(x, y + tly);
    path.cubic_to(x, y + tly * (1. - k), x + tlx * (1. - k), y, x + tlx, y);
    path.close();
    path.finish()
}

fn skia_blend(mode: BlendMode) -> SkiaBlendMode {
    match mode {
        BlendMode::Normal => SkiaBlendMode::SourceOver,
        BlendMode::Multiply => SkiaBlendMode::Multiply,
        BlendMode::Screen => SkiaBlendMode::Screen,
        BlendMode::Overlay => SkiaBlendMode::Overlay,
        BlendMode::Darken => SkiaBlendMode::Darken,
        BlendMode::Lighten => SkiaBlendMode::Lighten,
        BlendMode::ColorDodge => SkiaBlendMode::ColorDodge,
        BlendMode::ColorBurn => SkiaBlendMode::ColorBurn,
        BlendMode::HardLight => SkiaBlendMode::HardLight,
        BlendMode::SoftLight => SkiaBlendMode::SoftLight,
        BlendMode::Difference => SkiaBlendMode::Difference,
        BlendMode::Exclusion => SkiaBlendMode::Exclusion,
        BlendMode::Hue => SkiaBlendMode::Hue,
        BlendMode::Saturation => SkiaBlendMode::Saturation,
        BlendMode::Color => SkiaBlendMode::Color,
        BlendMode::Luminosity => SkiaBlendMode::Luminosity,
    }
}

fn filter_group_len(commands: &[Command]) -> usize {
    let mut depth = 0_usize;
    for (at, command) in commands.iter().enumerate() {
        match command.shape {
            Shape::FilterBegin { .. } => depth += 1,
            Shape::FilterEnd => {
                depth -= 1;
                if depth == 0 {
                    return at;
                }
            }
            _ => {}
        }
    }
    commands.len()
}

fn filter_margin(filters: &[FilterOp]) -> f32 {
    let mut m = 0.0_f32;
    for op in filters {
        match op {
            FilterOp::Blur(r) => m += (r * 3.).ceil(),
            FilterOp::DropShadow { offset, blur, .. } => {
                m += (blur * 3.).ceil() + offset[0].abs().max(offset[1].abs());
            }
            _ => {}
        }
    }
    m.min(128.)
}

/// Applies CSS `filter` / `backdrop-filter` operations to a premultiplied RGBA pixmap in place.
fn apply_filters(pixmap: &mut Pixmap, filters: &[FilterOp]) {
    for op in filters {
        match *op {
            FilterOp::Blur(radius) if radius > 0. => blur_pixels(pixmap, radius),
            FilterOp::DropShadow {
                offset,
                blur,
                color,
            } => {
                apply_drop_shadow(pixmap, offset, blur, color);
            }
            FilterOp::Brightness(_)
            | FilterOp::Contrast(_)
            | FilterOp::Grayscale(_)
            | FilterOp::Saturate(_)
            | FilterOp::Sepia(_)
            | FilterOp::Invert(_)
            | FilterOp::HueRotate(_)
            | FilterOp::Opacity(_) => apply_color_filter(pixmap, op),
            _ => {}
        }
    }
}

fn apply_drop_shadow(pixmap: &mut Pixmap, offset: [f32; 2], blur: f32, color: [f32; 4]) {
    let (w, h) = (pixmap.width(), pixmap.height());
    let Some(mut shadow) = Pixmap::new(w, h) else {
        return;
    };
    let [sr, sg, sb, sa] = color;
    for (dst, src) in shadow
        .data_mut()
        .chunks_exact_mut(4)
        .zip(pixmap.data().chunks_exact(4))
    {
        let a = (f32::from(src[3]) / 255.) * sa;
        dst[0] = (sr * a * 255.).round().clamp(0., 255.) as u8;
        dst[1] = (sg * a * 255.).round().clamp(0., 255.) as u8;
        dst[2] = (sb * a * 255.).round().clamp(0., 255.) as u8;
        dst[3] = (a * 255.).round().clamp(0., 255.) as u8;
    }
    if blur > 0. {
        blur_pixels(&mut shadow, blur);
    }
    let Some(mut out) = Pixmap::new(w, h) else {
        return;
    };
    out.draw_pixmap(
        offset[0].round() as i32,
        offset[1].round() as i32,
        shadow.as_ref(),
        &PixmapPaint::default(),
        Transform::identity(),
        None,
    );
    out.draw_pixmap(
        0,
        0,
        pixmap.as_ref(),
        &PixmapPaint::default(),
        Transform::identity(),
        None,
    );
    *pixmap = out;
}

fn apply_color_filter(pixmap: &mut Pixmap, op: &FilterOp) {
    let data = pixmap.data_mut();
    unpremultiply(data);
    for px in data.chunks_exact_mut(4) {
        let mut r = f32::from(px[0]) / 255.;
        let mut g = f32::from(px[1]) / 255.;
        let mut b = f32::from(px[2]) / 255.;
        let mut a = f32::from(px[3]) / 255.;
        match *op {
            FilterOp::Brightness(v) => (r, g, b) = (r * v, g * v, b * v),
            FilterOp::Contrast(v) => {
                (r, g, b) = (
                    (r - 0.5) * v + 0.5,
                    (g - 0.5) * v + 0.5,
                    (b - 0.5) * v + 0.5,
                );
            }
            FilterOp::Grayscale(v) => {
                let lum = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                (r, g, b) = (
                    r * (1. - v) + lum * v,
                    g * (1. - v) + lum * v,
                    b * (1. - v) + lum * v,
                );
            }
            FilterOp::Saturate(v) => {
                let lum = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                (r, g, b) = (
                    lum + (r - lum) * v,
                    lum + (g - lum) * v,
                    lum + (b - lum) * v,
                );
            }
            FilterOp::Sepia(v) => {
                let nr = (0.393 * r + 0.769 * g + 0.189 * b).min(1.);
                let ng = (0.349 * r + 0.686 * g + 0.168 * b).min(1.);
                let nb = (0.272 * r + 0.534 * g + 0.131 * b).min(1.);
                (r, g, b) = (
                    r * (1. - v) + nr * v,
                    g * (1. - v) + ng * v,
                    b * (1. - v) + nb * v,
                );
            }
            FilterOp::Invert(v) => {
                (r, g, b) = (
                    r * (1. - v) + (1. - r) * v,
                    g * (1. - v) + (1. - g) * v,
                    b * (1. - v) + (1. - b) * v,
                );
            }
            FilterOp::HueRotate(rad) => {
                let (c, s) = (rad.cos(), rad.sin());
                let nr = r * (0.213 + c * 0.787 - s * 0.213)
                    + g * (0.715 - c * 0.715 - s * 0.715)
                    + b * (0.072 - c * 0.072 + s * 0.928);
                let ng = r * (0.213 - c * 0.213 + s * 0.143)
                    + g * (0.715 + c * 0.285 + s * 0.140)
                    + b * (0.072 - c * 0.072 - s * 0.283);
                let nb = r * (0.213 - c * 0.213 - s * 0.787)
                    + g * (0.715 - c * 0.715 + s * 0.715)
                    + b * (0.072 + c * 0.928 + s * 0.072);
                (r, g, b) = (nr, ng, nb);
            }
            FilterOp::Opacity(v) => a *= v,
            _ => {}
        }
        px[0] = (r.clamp(0., 1.) * 255.).round() as u8;
        px[1] = (g.clamp(0., 1.) * 255.).round() as u8;
        px[2] = (b.clamp(0., 1.) * 255.).round() as u8;
        px[3] = (a.clamp(0., 1.) * 255.).round() as u8;
    }
    premultiply(data);
}

/// The border: the box less its padding box, whose corners are rounded less by the widths.
fn ring(bounds: Rect, radii: [f32; 4], [top, right, bottom, left]: [f32; 4]) -> Option<SkiaPath> {
    let inner = Rect::new(
        bounds.x + left,
        bounds.y + top,
        (bounds.width - left - right).max(0.),
        (bounds.height - top - bottom).max(0.),
    );
    let [tl, tr, br, bl] = radii;
    let inside = [
        (tl - left.max(top)).max(0.),
        (tr - right.max(top)).max(0.),
        (br - right.max(bottom)).max(0.),
        (bl - left.max(bottom)).max(0.),
    ];
    let mut path = PathBuilder::new();
    path.push_path(&rounded(bounds, radii)?);
    path.push_path(&rounded(inner, inside)?);
    path.finish()
}

/// Converts straight-alpha BGRA pixels into a tiny-skia premultiplied RGBA pixmap.
fn bgra_to_pixmap(bytes: &[u8], width: u32, height: u32) -> Option<Pixmap> {
    let mut rgba = bytes.to_vec();
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    verve_dom::canvas::premultiply(&mut rgba);
    let size = tiny_skia::IntSize::from_wh(width, height)?;
    Pixmap::from_vec(rgba, size)
}

#[cfg(test)]
mod tests {
    use super::*;
    use verve_layout::{Border, BorderLine, Fill as ListFill, PaintItem};

    fn list(items: Vec<PaintItem>) -> DisplayList {
        DisplayList {
            revision: 1,
            items: items.into(),
            rasters: Default::default(),
            vectors: Default::default(),
            root: None,
            ..DisplayList::default()
        }
    }

    fn pixel(picture: &Pixmap, x: u32, y: u32) -> [u8; 4] {
        let pixel = picture.pixel(x, y).expect("a pixel");
        [pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()]
    }

    fn mask_page(layers: Vec<verve_layout::MaskLayer>) -> DisplayList {
        list(vec![
            PaintItem::PushMask(std::sync::Arc::new(verve_layout::MaskItem {
                bounds: Rect::new(0., 0., 40., 10.),
                scrolls: Vec::new(),
                layers,
                clip_shape: None,
            })),
            PaintItem::Box {
                node: 1,
                bounds: Rect::new(0., 0., 40., 10.),
                radii: [0.; 4],
                radii_y: None,
                background: vec![ListFill::Color([0., 0., 0., 1.])],
                border: Border::NONE,
                shadows: Vec::new(),
            },
            PaintItem::PopMask,
        ])
    }

    fn fade_out(composite: verve_layout::Composite, luminance: bool) -> verve_layout::MaskLayer {
        let opaque = if luminance { [1.; 4] } else { [0., 0., 0., 1.] };
        verve_layout::MaskLayer {
            fills: vec![ListFill::Linear {
                angle: 90.,
                stops: vec![(opaque, 0.), ([0.; 4], 1.)],
            }],
            composite,
            luminance,
        }
    }

    fn shown(page: &DisplayList, x: u32) -> u8 {
        let picture = render(page, (40, 10), Some([1.; 4]), &|_| None).unwrap();
        255 - pixel(&picture, x, 5)[0]
    }

    #[test]
    fn a_mask_lets_the_box_show_where_it_covers_and_a_layer_less_mask_shows_nothing() {
        use verve_layout::Composite::{Add, DestinationOut, Exclude, Intersect, Subtract};
        // A black box on white, masked by a fade from opaque on the left to clear on the right.
        let fade = mask_page(vec![fade_out(Add, false)]);
        assert!(shown(&fade, 2) > 225, "{}", shown(&fade, 2));
        assert!(shown(&fade, 37) < 20, "{}", shown(&fade, 37));
        // The same fade as luminance (white to transparent white): the box shows as much.
        let lum = mask_page(vec![fade_out(Add, true)]);
        assert!(shown(&lum, 2) > 200 && shown(&lum, 37) < 20);
        assert_eq!(shown(&mask_page(Vec::new()), 20), 0);
        // The fade over a solid layer: add shows everything, subtract nothing, intersect the fade,
        // and exclude and destination-out the opposite fade.
        let solid = verve_layout::MaskLayer {
            fills: vec![ListFill::Color([0., 0., 0., 1.])],
            composite: Add,
            luminance: false,
        };
        let with = |composite| mask_page(vec![fade_out(composite, false), solid.clone()]);
        let at = |composite, x| shown(&with(composite), x);
        assert!(at(Add, 2) > 225 && at(Add, 37) > 225);
        assert!(at(Subtract, 2) < 20 && at(Subtract, 37) < 20);
        assert!(at(Intersect, 2) > 225 && at(Intersect, 37) < 20);
        assert!(at(Exclude, 2) < 20 && at(Exclude, 37) > 225);
        assert!(at(DestinationOut, 2) < 20 && at(DestinationOut, 37) > 225);
    }

    #[test]
    fn a_mask_made_of_a_picture_shows_the_box_where_the_picture_is() {
        // A 1x1 opaque picture as a 20x10 tile, once: the left half of a 40x10 box shows.
        let key = ImageKey(8);
        let table = table_of(key, 1, &[0, 0, 0, 255]);
        let layer = verve_layout::MaskLayer {
            fills: vec![ListFill::Picture {
                image: key,
                area: Rect::new(0., 0., 40., 10.),
                tile: Rect::new(0., 0., 20., 10.),
                step: [20., 10.],
                count: [1, 1],
                frame: 0,
            }],
            composite: verve_layout::Composite::Add,
            luminance: false,
        };
        let page = mask_page(vec![layer]);
        let picture = render_with(&page, &table, (40, 10), Some([1.; 4]), &|_| None).unwrap();
        assert_eq!(pixel(&picture, 5, 5), [0, 0, 0, 255]);
        assert_eq!(pixel(&picture, 35, 5), [255, 255, 255, 255]);
        // Without the picture in the table the layer shows nothing, and so does the box.
        let missing = render_with(
            &page,
            &ImageTable::default(),
            (40, 10),
            Some([1.; 4]),
            &|_| None,
        )
        .unwrap();
        assert_eq!(pixel(&missing, 5, 5), [255, 255, 255, 255]);
    }

    #[test]
    fn a_picture_is_stretched_over_its_rectangle_and_cut_to_its_clip() {
        // Two pixels side by side, straight-alpha BGRA: red, then blue.
        let bytes: std::sync::Arc<[u8]> =
            std::sync::Arc::from(vec![0, 0, 255, 255, 255, 0, 0, 255]);
        let frames = verve_layout::ImageFrames {
            width: 2,
            height: 1,
            frames: vec![(bytes, std::time::Duration::ZERO)],
            loops: 1,
        };
        let key = ImageKey(5);
        let table = ImageTable::new([(key, std::sync::Arc::new(frames))].into());
        let page = list(vec![PaintItem::Image {
            node: 1,
            bounds: Rect::new(0., 0., 40., 10.),
            clip: Rect::new(0., 0., 35., 10.),
            image: key,
            fit: verve_layout::ObjectFit::Fill,
            frame: 0,
        }]);
        let picture = render_with(&page, &table, (40, 10), Some([1.; 4]), &|_| None).unwrap();
        // The texels' centers are at 10 and 30: the sampling blends between them, and is the
        // texel's color on either side.
        assert_eq!(pixel(&picture, 5, 5), [255, 0, 0, 255]);
        assert_eq!(pixel(&picture, 33, 5), [0, 0, 255, 255]);
        // Past the clip the page shows through.
        assert_eq!(pixel(&picture, 37, 5), [255, 255, 255, 255]);
    }

    fn table_of(key: ImageKey, width: u32, bgra: &[u8]) -> ImageTable {
        let frames = verve_layout::ImageFrames {
            width,
            height: (bgra.len() / 4) as u32 / width,
            frames: vec![(std::sync::Arc::from(bgra), std::time::Duration::ZERO)],
            loops: 1,
        };
        ImageTable::new([(key, std::sync::Arc::new(frames))].into())
    }

    #[test]
    fn a_picture_smaller_than_its_clip_leaves_the_rest_to_the_page() {
        // `object-fit: contain` of a 2:1 picture in a 40x10 box: it fills the middle only.
        let key = ImageKey(6);
        let table = table_of(key, 2, &[0, 0, 255, 255, 255, 0, 0, 255]);
        let page = list(vec![PaintItem::Image {
            node: 1,
            bounds: Rect::new(10., 0., 20., 10.),
            clip: Rect::new(0., 0., 40., 10.),
            image: key,
            fit: verve_layout::ObjectFit::Contain,
            frame: 0,
        }]);
        let picture = render_with(&page, &table, (40, 10), Some([1.; 4]), &|_| None).unwrap();
        assert_eq!(pixel(&picture, 5, 5), [255, 255, 255, 255]);
        assert_eq!(pixel(&picture, 12, 5), [255, 0, 0, 255]);
        assert_eq!(pixel(&picture, 28, 5), [0, 0, 255, 255]);
        assert_eq!(pixel(&picture, 35, 5), [255, 255, 255, 255]);
    }

    #[test]
    fn background_tiles_are_painted_where_they_are_and_not_over_the_gaps() {
        // A 1x1 green picture as 5x5 tiles every 10px, 2x2 of them, in a 20x20 area.
        let key = ImageKey(7);
        let table = table_of(key, 1, &[0, 255, 0, 255]);
        let page = list(vec![PaintItem::Box {
            node: 1,
            bounds: Rect::new(0., 0., 20., 20.),
            radii: [0.; 4],
            radii_y: None,
            background: vec![ListFill::Picture {
                image: key,
                area: Rect::new(0., 0., 20., 20.),
                tile: Rect::new(0., 0., 5., 5.),
                step: [10., 10.],
                count: [2, 2],
                frame: 0,
            }],
            border: Border::NONE,
            shadows: Vec::new(),
        }]);
        let picture = render_with(&page, &table, (20, 20), Some([1.; 4]), &|_| None).unwrap();
        for (x, y) in [(2, 2), (12, 2), (2, 12), (12, 12)] {
            assert_eq!(pixel(&picture, x, y), [0, 255, 0, 255], "tile at {x},{y}");
        }
        for (x, y) in [(7, 7), (17, 7), (7, 17), (17, 17), (7, 2)] {
            assert_eq!(
                pixel(&picture, x, y),
                [255, 255, 255, 255],
                "gap at {x},{y}"
            );
        }
    }

    #[test]
    fn a_box_with_a_border_is_drawn_where_the_list_says() {
        let mut border = Border::NONE;
        border.widths = [2.; 4];
        border.colors = [[0., 0., 1., 1.]; 4];
        border.styles = [BorderLine::Solid; 4];
        let page = list(vec![PaintItem::Box {
            node: 1,
            bounds: Rect::new(10., 10., 30., 20.),
            radii: [0.; 4],
            radii_y: None,
            background: vec![ListFill::Color([1., 0., 0., 1.])],
            border,
            shadows: Vec::new(),
        }]);
        let picture = render(&page, (60, 40), Some([1.; 4]), &|_| None).unwrap();
        assert_eq!(pixel(&picture, 5, 5), [255, 255, 255, 255]);
        assert_eq!(pixel(&picture, 11, 20), [0, 0, 255, 255]);
        assert_eq!(pixel(&picture, 25, 20), [255, 0, 0, 255]);
        assert_eq!(pixel(&picture, 45, 20), [255, 255, 255, 255]);
    }

    #[test]
    fn a_clip_keeps_a_scrolled_box_inside_its_container() {
        let port = Rect::new(0., 0., 20., 20.);
        let mut page = list(vec![
            PaintItem::PushClip {
                bounds: port,
                radii: [0.; 4],
            },
            PaintItem::PushScroll { node: 9 },
            PaintItem::Box {
                node: 2,
                bounds: Rect::new(0., 30., 40., 40.),
                radii: [0.; 4],
                radii_y: None,
                background: vec![ListFill::Color([0., 0., 0., 1.])],
                border: Border::NONE,
                shadows: Vec::new(),
            },
            PaintItem::PopScroll,
            PaintItem::PopClip,
            PaintItem::Scroller {
                node: 9,
                viewport: port,
                content: [40., 100.],
                scrollbar: false,
            },
        ]);
        page.scrolls.insert(9, [0., 20.]);
        // Scrolled 20: the box is at 10..50, clipped to the first 20 rows.
        let picture = render(&page, (40, 40), None, &|_| None).unwrap();
        assert_eq!(pixel(&picture, 5, 15), [0, 0, 0, 255]);
        assert_eq!(pixel(&picture, 5, 25)[3], 0);
        assert_eq!(pixel(&picture, 30, 15)[3], 0);
        // The shell has scrolled on to 30: the box starts at 0.
        let picture = render(&page, (40, 40), None, &|node| {
            (node == 9).then_some([0., 30.])
        })
        .unwrap();
        assert_eq!(pixel(&picture, 5, 1), [0, 0, 0, 255]);
    }

    #[test]
    fn an_svg_is_drawn_at_the_size_it_is_shown_at() {
        let key = ImageKey(8);
        let source = br#"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="1"><rect width="1" height="1" fill="red"/><rect x="1" width="1" height="1" fill="blue"/></svg>"#;
        let mut page = list(vec![PaintItem::Image {
            node: 1,
            bounds: Rect::new(0., 0., 40., 20.),
            clip: Rect::new(0., 0., 40., 20.),
            image: key,
            fit: verve_layout::ObjectFit::Fill,
            frame: 0,
        }]);
        std::sync::Arc::make_mut(&mut page.vectors).push(verve_layout::VectorSpec {
            key,
            source: std::sync::Arc::from(&source[..]),
        });
        let picture = render_with(
            &page,
            &ImageTable::default(),
            (40, 20),
            Some([1.; 4]),
            &|_| None,
        )
        .unwrap();
        // Two halves, with the edge between them where it falls at 40 pixels, not blurred from 2.
        assert_eq!(pixel(&picture, 5, 5), [255, 0, 0, 255]);
        assert_eq!(pixel(&picture, 19, 5), [255, 0, 0, 255]);
        assert_eq!(pixel(&picture, 21, 5), [0, 0, 255, 255]);
    }

    #[test]
    fn a_video_frame_is_drawn_from_video_table_without_changing_the_list() {
        let page = list(vec![PaintItem::Video {
            node: 42,
            bounds: Rect::new(0., 0., 20., 10.),
            clip: Rect::new(0., 0., 20., 10.),
            fit: verve_layout::ObjectFit::Fill,
        }]);
        let table_of = |seq: u64, bgra: [u8; 4]| {
            let frame = Arc::new(verve_page::VideoFrame {
                seq,
                width: 2,
                height: 2,
                pixels: Arc::from(bgra.repeat(4)),
            });
            VideoFrameTable::new([(42, frame)].into())
        };
        let first = render_with_videos(
            &page,
            &ImageTable::default(),
            &table_of(1, [255, 0, 0, 255]),
            (20, 10),
            Some([1.; 4]),
            &|_| None,
        )
        .expect("first frame");
        assert_eq!(pixel(&first, 10, 5), [0, 0, 255, 255]);
        let second = render_with_videos(
            &page,
            &ImageTable::default(),
            &table_of(2, [0, 255, 0, 255]),
            (20, 10),
            Some([1.; 4]),
            &|_| None,
        )
        .expect("second frame");
        assert_eq!(pixel(&second, 10, 5), [0, 255, 0, 255]);
    }
}

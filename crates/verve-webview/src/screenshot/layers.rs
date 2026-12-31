use tiny_skia::{
    BlendMode as SkiaBlendMode, FillRule, Mask, Path as SkiaPath, Pixmap, PixmapPaint, Transform,
};
use verve_dom::Rect;
use verve_layout::FilterOp;

use super::{GlyphCtx, Painter, apply_filters, filter_margin, rounded};
use crate::masked;
use crate::plan::{self, Command, Shape, TextClipPlan};

impl Painter<'_> {
    // 子画布的坐标始终从原设备画布求得。局部更新的偏移只作用于可见性
    // 检查和最终贴回，避免把嵌套变换、裁剪与文字的坐标平移两次。
    fn isolated_layer(&mut self, bounds: Rect, group: &[Command]) -> Option<(i32, i32, Pixmap)> {
        #[cfg(feature = "renderer-process")]
        let (dx, dy) = self.patch_origin;
        #[cfg(not(feature = "renderer-process"))]
        let (dx, dy) = (0, 0);
        let visible = Rect::new(
            bounds.x - dx as f32,
            bounds.y - dy as f32,
            bounds.width,
            bounds.height,
        );
        if self.outside(visible) {
            return None;
        }
        let (left, top, width, height) = masked::device_rect(bounds, 1.)?;
        let content = Pixmap::new(width, height)?;
        let glyph_ctx = self.glyph_ctx.as_mut().map(GlyphCtx::reborrow);
        let mut sub =
            Painter::over_with_glyphs(content, self.list, self.images, self.videos, glyph_ctx);
        sub.glyphs = self.glyphs;
        sub.run(&masked::moved_all(group, (left, top), 1.));
        Some((left, top, sub.picture))
    }

    pub(super) fn composite_layer(&mut self, left: i32, top: i32, inner: &Pixmap) {
        // tiny-skia 对负设备原点的矩形取整会在末端延展边缘像素。
        // 仅补丁平移造成的负坐标应直接裁切，保持与完整画布一致。
        let nonnegative_origin = left >= 0 && top >= 0;
        #[cfg(feature = "renderer-process")]
        let (left, top) = (
            left.saturating_sub(self.patch_origin.0),
            top.saturating_sub(self.patch_origin.1),
        );
        let blend_mode = self.current_blend();
        let transform = self.current_transform();
        if nonnegative_origin && blend_mode == SkiaBlendMode::SourceOver && transform.is_identity()
        {
            source_over_at(&mut self.picture, inner, left, top);
            return;
        }
        let paint = PixmapPaint {
            blend_mode,
            ..PixmapPaint::default()
        };
        self.picture
            .draw_pixmap(left, top, inner.as_ref(), &paint, transform, None);
    }

    pub(super) fn draw_rounded_clip(&mut self, bounds: Rect, radii: [f32; 4], group: &[Command]) {
        let Some((left, top, mut inner)) = self.isolated_layer(bounds, group) else {
            return;
        };
        let local = Rect::new(
            bounds.x - left as f32,
            bounds.y - top as f32,
            bounds.width,
            bounds.height,
        );
        if rounded(local, radii)
            .and_then(|path| clip_layer(&mut inner, &path))
            .is_some()
        {
            self.composite_layer(left, top, &inner);
        }
    }

    pub(super) fn draw_opacity_group(&mut self, alpha: f32, group: &[Command]) {
        if alpha <= 0. && self.current_blend() == SkiaBlendMode::SourceOver {
            return;
        }
        let Some(bounds) = plan::commands_bounds(group) else {
            return;
        };
        let Some((left, top, mut inner)) = self.isolated_layer(bounds, group) else {
            return;
        };
        let factor = alpha.clamp(0., 1.);
        if factor < 0.999 {
            scale_opacity(inner.data_mut(), factor);
        }
        self.composite_layer(left, top, &inner);
    }

    pub(super) fn draw_filtered(&mut self, bounds: Rect, filters: &[FilterOp], group: &[Command]) {
        let margin = filter_margin(filters);
        let left = (bounds.x - margin).floor() as i32;
        let top = (bounds.y - margin).floor() as i32;
        let width = (bounds.width + 2. * margin).ceil().clamp(1., 4096.) as u32;
        let height = (bounds.height + 2. * margin).ceil().clamp(1., 4096.) as u32;
        // 只检查最终要贴回的临时层，保留可能进入画布的模糊和阴影。
        if self.outside(Rect::new(
            left as f32,
            top as f32,
            width as f32,
            height as f32,
        )) {
            return;
        }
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
    pub(super) fn draw_text_clip(&mut self, plan: &TextClipPlan, group: &[Command]) {
        if self.outside(plan.bounds) {
            return;
        }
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
                    clip_mask.as_deref(),
                );
            }
        }
        let mut fill_painter = Painter::over(fill_pix, self.list, self.images, self.videos);
        fill_painter.run(&masked::moved_all(&plan.fills, (left, top), 1.));
        for (dst, m) in fill_painter
            .picture
            .data_mut()
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(mask_painter.picture.data().as_chunks::<4>().0)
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
}

/// 覆盖率是 8 位整数。与高精度纹理采样相同，按最近整数取整。
/// 分母是奇数，整数乘积不会恰好落在两个字节值的正中。
fn scaled_byte(value: u8, coverage: u8) -> u8 {
    ((u16::from(value) * u16::from(coverage) + 127) / 255) as u8
}

/// 原图层已预乘透明度。仅生成一字节的覆盖图，省去第二张 RGBA 画布与整层纹理取样。
pub(super) fn clip_layer(inner: &mut Pixmap, path: &SkiaPath) -> Option<()> {
    let mut mask = Mask::new(inner.width(), inner.height())?;
    mask.fill_path(path, FillRule::Winding, true, Transform::identity());
    for (px, &coverage) in inner
        .data_mut()
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(mask.data())
    {
        if coverage != 255 {
            for c in px {
                *c = scaled_byte(*c, coverage);
            }
        }
    }
    Some(())
}

/// 整数平移的同尺寸 SourceOver 不需要逐像素反查源坐标。
/// 先求交集，局部画布两边可能同时裁掉图层。
fn source_over_at(dst: &mut Pixmap, src: &Pixmap, x: i32, y: i32) {
    let sx = x.saturating_neg().max(0) as u32;
    let sy = y.saturating_neg().max(0) as u32;
    let dx = x.max(0) as u32;
    let dy = y.max(0) as u32;
    let w = src
        .width()
        .saturating_sub(sx)
        .min(dst.width().saturating_sub(dx));
    let h = src
        .height()
        .saturating_sub(sy)
        .min(dst.height().saturating_sub(dy));
    if w == 0 || h == 0 {
        return;
    }
    let stride = dst.width() as usize * 4;
    let bytes = w as usize * 4;
    for row in 0..h {
        let i = ((sy + row) as usize * src.width() as usize + sx as usize) * 4;
        let j = (dy + row) as usize * stride + dx as usize * 4;
        let source = src.data()[i..i + bytes].as_chunks::<4>().0.iter();
        let target = dst.data_mut()[j..j + bytes]
            .as_chunks_mut::<4>()
            .0
            .iter_mut();
        for (s, d) in source.zip(target) {
            match s[3] {
                255 => d.copy_from_slice(s),
                0 => (),
                alpha => {
                    for (channel, &value) in d.iter_mut().zip(s) {
                        *channel = value.saturating_add(scaled_byte(*channel, 255 - alpha));
                    }
                }
            }
        }
    }
}

/// 大图层里的覆盖值只有 256 种。沿用原有逐通道取整，避免更改半透明像素。
pub(super) fn scale_opacity(bytes: &mut [u8], factor: f32) {
    let scale = |byte: u8| (f32::from(byte) * factor).round() as u8;
    if bytes.len() < 1024 {
        for byte in bytes {
            *byte = scale(*byte);
        }
        return;
    }
    let table: [u8; 256] = std::array::from_fn(|i| scale(i as u8));
    for byte in bytes {
        *byte = table[*byte as usize];
    }
}

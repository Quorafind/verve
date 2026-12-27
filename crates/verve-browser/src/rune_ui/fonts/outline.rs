//! 网页字体的无提示轮廓绘制，与 verve-wasm 使用同一套坐标约定。
use super::{Face, GlyphMask};
use skrifa::instance::Size;
use skrifa::outline::{DrawSettings, OutlinePen};
use skrifa::{FontRef, GlyphId, MetadataProvider};
use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, Transform};

struct SkiaPen {
    builder: PathBuilder,
}

impl OutlinePen for SkiaPen {
    fn move_to(&mut self, x: f32, y: f32) {
        self.builder.move_to(x, -y);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.builder.line_to(x, -y);
    }

    fn quad_to(&mut self, cx0: f32, cy0: f32, x: f32, y: f32) {
        self.builder.quad_to(cx0, -cy0, x, -y);
    }

    fn curve_to(&mut self, cx0: f32, cy0: f32, cx1: f32, cy1: f32, x: f32, y: f32) {
        self.builder.cubic_to(cx0, -cy0, cx1, -cy1, x, -y);
    }

    fn close(&mut self) {
        self.builder.close();
    }
}

impl Face {
    pub(in super::super) fn rasterize(&self, glyph: u16, size: f32) -> Option<GlyphMask> {
        if !size.is_finite() || size <= 0. || size > 4096. {
            return None;
        }
        let bytes = &self.bytes;
        let font = FontRef::from_index(bytes, 0).ok()?;
        let outline = font.outline_glyphs().get(GlyphId::new(u32::from(glyph)))?;
        let mut pen = SkiaPen {
            builder: PathBuilder::new(),
        };
        let settings = DrawSettings::unhinted(Size::new(size), &self.location);
        outline.draw(settings, &mut pen).ok()?;
        let path = pen.builder.finish()?;
        let bounds = path.bounds();
        // 限制单字形的栅格内存，同时避免不可信轮廓的坐标转为整数时溢出。
        if bounds.width() > 2046.
            || bounds.height() > 2046.
            || bounds.left().abs() > 8192.
            || bounds.top().abs() > 8192.
        {
            return None;
        }
        let left = bounds.left().floor() as i32 - 1;
        let top = bounds.top().floor() as i32 - 1;
        let right = bounds.right().ceil() as i32 + 1;
        let bottom = bounds.bottom().ceil() as i32 + 1;
        let width = u32::try_from(right - left).ok()?;
        let height = u32::try_from(bottom - top).ok()?;
        if width == 0 || height == 0 {
            return None;
        }
        let mut pixmap = Pixmap::new(width, height)?;
        let mut paint = Paint::default();
        paint.set_color(Color::WHITE);
        paint.anti_alias = true;
        pixmap.fill_path(
            &path,
            &paint,
            FillRule::Winding,
            Transform::from_translate(-left as f32, -top as f32),
            None,
        );
        let coverage: Vec<u8> = pixmap.pixels().iter().map(|p| p.alpha()).collect();
        Some(GlyphMask {
            left,
            top,
            width,
            height,
            coverage,
        })
    }
}

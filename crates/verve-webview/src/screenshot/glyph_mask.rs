//! 截图和离屏渲染使用的字形覆盖图，以及按文字颜色着色。

use tiny_skia::{Pixmap, PremultipliedColorU8};
#[cfg(feature = "renderer-process")]
use verve_dom::Rect;
use verve_layout::Rgba;

/// A glyph made into coverage for a screenshot: `width` x `height` bytes, one a pixel, row by
/// row, with the top left corner `left`, `top` pixels from the pen position on the baseline.
///
/// 彩色字形（如 emoji）的 `coverage` 每像素四字节，存预乘的 RGBA。绘制时保留原色，只采用文字颜色的透明度。
pub struct GlyphMask {
    pub left: i32,
    pub top: i32,
    pub width: u32,
    pub height: u32,
    pub coverage: Vec<u8>,
}

/// 同一段文字共用颜色。只为实际出现过的覆盖值计算一次浮点预乘和取整。
pub(super) struct GlyphTint {
    color: Rgba,
    pixels: [Option<PremultipliedColorU8>; 256],
}

impl GlyphTint {
    pub(super) fn new(color: Rgba) -> Self {
        Self {
            color,
            pixels: [None; 256],
        }
    }

    pub(super) fn pixel(&mut self, coverage: u8) -> PremultipliedColorU8 {
        *self.pixels[coverage as usize].get_or_insert_with(|| {
            let [r, g, b, a] = self.color;
            let alpha = a * f32::from(coverage) / 255.;
            let channel = |value: f32| (value * alpha * 255.).round() as u8;
            PremultipliedColorU8::from_rgba(channel(r), channel(g), channel(b), channel(1.))
                .unwrap_or(PremultipliedColorU8::TRANSPARENT)
        })
    }

    /// 彩色像素本身已预乘，四个通道乘以同一个透明度即可。
    fn faded(&self, pixel: [u8; 4]) -> PremultipliedColorU8 {
        let alpha = self.color[3].clamp(0., 1.);
        let [r, g, b, a] = pixel.map(|value| (f32::from(value) * alpha).round() as u8);
        PremultipliedColorU8::from_rgba(r, g, b, a).unwrap_or(PremultipliedColorU8::TRANSPARENT)
    }
}

impl GlyphMask {
    fn is_color(&self) -> bool {
        self.coverage.len() == self.width as usize * self.height as usize * 4
    }

    /// 设备像素笔位先取整，再加字形偏移。损伤计算与实际绘制共用落点。
    pub(super) fn top_left(&self, px: f32, py: f32) -> (i32, i32) {
        (
            (px.round() as i32).saturating_add(self.left),
            (py.round() as i32).saturating_add(self.top),
        )
    }

    fn clipped_size(&self, (x, y): (i32, i32), (w, h): (u32, u32)) -> Option<(u32, u32)> {
        let width = self
            .width
            .checked_sub(x.min(0).unsigned_abs())?
            .min(w.saturating_sub(x.max(0) as u32));
        let height = self
            .height
            .checked_sub(y.min(0).unsigned_abs())?
            .min(h.saturating_sub(y.max(0) as u32));
        (width > 0 && height > 0).then_some((width, height))
    }

    /// 未旋转字形在设备画布上可能覆盖的像素，不包含外部裁剪或变换。
    #[cfg(feature = "renderer-process")]
    pub fn visible_ink(&self, px: f32, py: f32, viewport: (u32, u32)) -> Option<Rect> {
        let (x, y) = self.top_left(px, py);
        let (width, height) = self.clipped_size((x, y), viewport)?;
        Some(Rect::new(
            x.max(0) as f32,
            y.max(0) as f32,
            width as f32,
            height as f32,
        ))
    }

    /// 按设备像素裁剪后再着色。把负原点直接传给图像采样会在局部画布边缘
    /// 重复最外侧的笔画。旋转、缩放或平移的字形交由原变换路径处理。
    pub(super) fn tinted(
        &self,
        position: (i32, i32),
        clip: Option<(u32, u32)>,
        tint: &mut GlyphTint,
    ) -> Option<(i32, i32, Pixmap)> {
        let (mut x, mut y) = position;
        let (mut width, mut height) = (self.width, self.height);
        let (mut left, mut top) = (0, 0);
        if let Some(viewport) = clip {
            (width, height) = self.clipped_size(position, viewport)?;
            left = x.min(0).unsigned_abs();
            top = y.min(0).unsigned_abs();
            x = x.max(0);
            y = y.max(0);
        }
        let mut tinted = Pixmap::new(width, height)?;
        let bytes = if self.is_color() { 4 } else { 1 };
        let rows = self
            .coverage
            .chunks_exact(self.width as usize * bytes)
            .skip(top as usize);
        for (row, target) in rows.zip(tinted.pixels_mut().chunks_exact_mut(width as usize)) {
            let row = &row[left as usize * bytes..];
            if bytes == 4 {
                for (pixel, source) in target.iter_mut().zip(row.as_chunks().0) {
                    *pixel = tint.faded(*source);
                }
            } else {
                for (pixel, &cover) in target.iter_mut().zip(row) {
                    *pixel = tint.pixel(cover);
                }
            }
        }
        Some((x, y, tinted))
    }
}

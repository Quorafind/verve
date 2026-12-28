//! 网页字体与 WASM 共用灰度绘制器，保留当前可变字体的真实轴坐标。
use super::{Face, GlyphMask};

impl Face {
    pub(in super::super) fn rasterize(&self, glyph: u16, size: f32) -> Option<GlyphMask> {
        self.root.upgrade()?.outlines.rasterize(
            self.key,
            &self.bytes,
            (&self.location).into(),
            u32::from(glyph),
            size,
            2048,
        )
    }
}

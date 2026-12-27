//! 浏览器快照与 WPT 参考图测试共用的文字栅格器。

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use gpui::{App, GlyphId, PlatformTextSystem, Point, RenderGlyphParams, px};
use verve_layout::FontKey;
use verve_webview::screenshot::{GlyphMask, GlyphRaster};
use verve_webview::{DomView, GpuiMeasurer};

use super::SnapshotFrame;
use crate::geometry::Frame;

/// 启动时注册一次，与窗口共用同一个平台字体系统。
pub struct SnapshotFonts(pub Arc<dyn PlatformTextSystem>);

impl gpui::Global for SnapshotFonts {}

impl SnapshotFrame {
    /// 从同一视图取得现有资源的共享引用，构造过程中不会重绘或写盘。
    pub fn capture(view: &DomView, cx: &App, frame: Frame) -> io::Result<Self> {
        let fonts = cx.try_global::<SnapshotFonts>().ok_or_else(|| {
            io::Error::new(io::ErrorKind::Unsupported, "Snapshot fonts are unavailable")
        })?;
        Ok(Self::new(
            frame,
            view.images(),
            view.videos(),
            SystemGlyphs::new(fonts.0.clone()),
        ))
    }
}

/// Glyphs made into coverage by the platform text system the measurer shapes with, so the font
/// a [`FontKey`] names is the one drawn.
pub struct SystemGlyphs {
    system: Arc<dyn PlatformTextSystem>,
    cache: Mutex<GlyphCache>,
}

/// Each glyph drawn so far, by font, glyph and size (its bits): `None` for one with no outline.
type GlyphCache = HashMap<(FontKey, u32, u32), Option<Arc<GlyphMask>>>;

impl GlyphRaster for SystemGlyphs {
    fn glyph(&self, font: FontKey, glyph: u32, size: f32) -> Option<Arc<GlyphMask>> {
        let key = (font, glyph, size.to_bits());
        if let Some(found) = self
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
        {
            return found.clone();
        }
        let made = self.make(font, glyph, size).map(Arc::new);
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, made.clone());
        made
    }
}

impl SystemGlyphs {
    /// 使用布局测量文字时绑定的同一个字体系统，避免平台内的字体编号错配。
    pub fn new(system: Arc<dyn PlatformTextSystem>) -> Self {
        Self {
            system,
            cache: Mutex::default(),
        }
    }

    fn make(&self, font: FontKey, glyph: u32, size: f32) -> Option<GlyphMask> {
        let params = RenderGlyphParams {
            font_id: GpuiMeasurer::font_id(font),
            glyph_id: GlyphId(glyph),
            font_size: px(size),
            subpixel_variant: Point::default(),
            scale_factor: 1.,
            is_emoji: false,
            subpixel_rendering: false,
            dilation: 0,
        };
        let bounds = self.system.glyph_raster_bounds(&params).ok()?;
        if bounds.size.width.0 <= 0 || bounds.size.height.0 <= 0 {
            return None;
        }
        let (size, coverage) = self.system.rasterize_glyph(&params, bounds).ok()?;
        let (width, height) = (size.width.0 as u32, size.height.0 as u32);
        (coverage.len() == width.checked_mul(height)? as usize).then_some(GlyphMask {
            left: bounds.origin.x.0,
            top: bounds.origin.y.0,
            width,
            height,
            coverage,
        })
    }
}

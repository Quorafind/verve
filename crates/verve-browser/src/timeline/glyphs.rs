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

type GlyphKey = (gpui::FontId, u32, u32);

fn glyph_key(font: FontKey, glyph: u32, size: f32) -> GlyphKey {
    // FontKey 高位区分排版回退链。栅格器只读取最终选中的平台字体。
    (GpuiMeasurer::font_id(font), glyph, size.to_bits())
}

#[derive(Default)]
struct GlyphCache {
    masks: HashMap<GlyphKey, Option<Arc<GlyphMask>>>,
    // 常驻渲染进程才需要预算。普通快照在编码结束后整体释放。
    #[cfg(feature = "renderer-process")]
    renderer_bytes: Option<usize>,
}

impl GlyphCache {
    #[cfg(feature = "renderer-process")]
    const MAX_BYTES: usize = 4 << 20;
    #[cfg(feature = "renderer-process")]
    const MAX_ENTRIES: usize = 8192;

    fn insert(&mut self, key: GlyphKey, mask: Option<Arc<GlyphMask>>) {
        #[cfg(feature = "renderer-process")]
        if let Some(used) = &mut self.renderer_bytes {
            let bytes = mask.as_ref().map_or(0, |m| m.coverage.capacity());
            // 栅格化在锁外进行。并发得到相同字形时仅记账一次。
            if bytes > Self::MAX_BYTES || self.masks.contains_key(&key) {
                return;
            }
            // 空白字形没有像素，仍需限制表项。超大字形照常绘制但不常驻。
            if *used + bytes > Self::MAX_BYTES || self.masks.len() >= Self::MAX_ENTRIES {
                self.masks.clear();
                *used = 0;
            }
            *used += bytes;
        }
        self.masks.insert(key, mask);
    }
}

impl GlyphRaster for SystemGlyphs {
    #[cfg(feature = "renderer-process")]
    fn release_cached_glyphs(&self) {
        // 保留平台字体系统及 FontKey 映射，仅在锁外释放可从清单重建的覆盖图。
        let _released = {
            let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(bytes) = &mut cache.renderer_bytes else {
                return;
            };
            *bytes = 0;
            std::mem::take(&mut cache.masks)
        };
    }

    fn glyph(&self, font: FontKey, glyph: u32, size: f32) -> Option<Arc<GlyphMask>> {
        let key = glyph_key(font, glyph, size);
        if let Some(found) = self
            .cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .masks
            .get(&key)
        {
            return found.clone();
        }
        let made = self.make(key.0, glyph, size).map(Arc::new);
        self.cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key, made.clone());
        made
    }
}

impl SystemGlyphs {
    /// 与普通快照使用同一栅格化路径，另为独立渲染器限制跨帧保留的像素。
    #[cfg(feature = "renderer-process")]
    pub fn for_renderer(system: Arc<dyn PlatformTextSystem>) -> Self {
        Self {
            system,
            cache: Mutex::new(GlyphCache {
                renderer_bytes: Some(0),
                ..Default::default()
            }),
        }
    }

    /// 使用布局测量文字时绑定的同一个字体系统，避免平台内的字体编号错配。
    pub fn new(system: Arc<dyn PlatformTextSystem>) -> Self {
        Self {
            system,
            cache: Mutex::default(),
        }
    }

    fn make(&self, font_id: gpui::FontId, glyph: u32, size: f32) -> Option<GlyphMask> {
        let params = RenderGlyphParams {
            font_id,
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

#[cfg(all(test, feature = "renderer-process"))]
mod tests {
    use super::*;

    #[test]
    fn renderer_masks_share_only_matching_platform_font_glyph_and_size() {
        let mut cache = GlyphCache::default();
        let mask = Arc::new(GlyphMask {
            left: 0,
            top: 0,
            width: 1,
            height: 1,
            coverage: vec![255],
        });
        cache.insert(glyph_key(FontKey(7), 12, 16.), Some(mask.clone()));
        let variant = FontKey((3 << 32) | 7);
        let hit = cache.masks[&glyph_key(variant, 12, 16.)].as_ref().unwrap();
        assert!(Arc::ptr_eq(hit, &mask));
        for other in [
            glyph_key(FontKey(8), 12, 16.),
            glyph_key(variant, 13, 16.),
            glyph_key(variant, 12, 16.25),
        ] {
            assert!(!cache.masks.contains_key(&other));
        }
    }

    #[test]
    fn renderer_glyph_cache_bounds_pixels_and_missing_outlines() {
        let mut cache = GlyphCache {
            renderer_bytes: Some(0),
            ..Default::default()
        };
        let key = |glyph| glyph_key(FontKey(1), glyph, 24.);
        let pixel = |capacity| {
            let mut coverage = Vec::with_capacity(capacity);
            coverage.push(255);
            Arc::new(GlyphMask {
                left: 0,
                top: 0,
                width: 1,
                height: 1,
                coverage,
            })
        };
        let mask = pixel(1);
        cache.insert(key(0), Some(mask.clone()));
        cache.insert(key(0), Some(mask.clone()));
        assert_eq!(cache.renderer_bytes, Some(1));
        for glyph in 1..=GlyphCache::MAX_ENTRIES as u32 {
            cache.insert(key(glyph), None);
        }
        assert_eq!(cache.masks.len(), 1);
        assert_eq!(cache.renderer_bytes, Some(0));
        assert_eq!(Arc::strong_count(&mask), 1);
        cache.insert(key(2), Some(pixel(GlyphCache::MAX_BYTES + 1)));
        assert!(!cache.masks.contains_key(&key(2)));
        cache.insert(key(2), Some(pixel(GlyphCache::MAX_BYTES)));
        assert_eq!(cache.renderer_bytes, Some(GlyphCache::MAX_BYTES));
        cache.insert(key(1), Some(mask));
        assert_eq!(cache.masks.len(), 1);
        assert_eq!(cache.renderer_bytes, Some(1));
    }

    #[cfg(windows)]
    #[test]
    fn renderer_glyph_cache_releases_capacity_and_reuses_original_font_id() {
        let system = gpui_platform::current_text_system();
        let id = system.font_id(&gpui::font("Segoe UI")).unwrap();
        let font = FontKey(id.0 as u64);
        let glyph = system.glyph_for_char(id, 'A').unwrap().0;
        let plain = SystemGlyphs::new(system.clone());
        let renderer = SystemGlyphs::for_renderer(system);
        let draw = |source: &SystemGlyphs| source.glyph(font, glyph, 24.).unwrap();
        let first = draw(&renderer);
        assert!(Arc::ptr_eq(&first, &draw(&renderer)));
        assert_eq!(first.coverage, draw(&plain).coverage);
        renderer.release_cached_glyphs();
        renderer.release_cached_glyphs();
        {
            let cache = renderer.cache.lock().unwrap();
            assert_eq!(cache.renderer_bytes, Some(0));
            assert_eq!(cache.masks.capacity(), 0);
        }
        assert_eq!(Arc::strong_count(&first), 1);
        let restored = draw(&renderer);
        assert_eq!(first.coverage, restored.coverage);
        assert_eq!((first.left, first.top), (restored.left, restored.top));
        assert!(!Arc::ptr_eq(&first, &restored));
    }
}

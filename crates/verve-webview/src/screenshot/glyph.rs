//! Rune 网页字体和 WASM 共用的灰度字形绘制器。仅绘制阶段使用物理字号，
//! 排版、字距和换行仍使用原始整形结果。
use super::GlyphMask;
use skrifa::instance::{LocationRef, Size};
use skrifa::outline::{
    DrawSettings, Engine, HintingInstance, HintingOptions, OutlineGlyphCollection, OutlinePen,
    SmoothMode, Target,
};
use skrifa::raw::TableProvider;
use skrifa::{FontRef, GlyphId, MetadataProvider};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, Transform};
use verve_layout::FontKey;

const HINT_SLOTS: usize = 16;
const MAX_HINT_SIZE: f32 = 24.;

struct Hint {
    font: FontKey,
    size: f32,
    instance: Option<Arc<HintingInstance>>,
}

/// 每个字体系统单独持有。FontKey 必须唯一标识字库和可变字体坐标。
#[derive(Default)]
pub struct OutlineRaster {
    hints: Mutex<VecDeque<Hint>>,
}

impl OutlineRaster {
    /// 在外部字形缓存未命中时调用。size 为物理像素，side_limit 限制单字形内存。
    pub fn rasterize(
        &self,
        key: FontKey,
        bytes: &[u8],
        location: LocationRef<'_>,
        glyph: u32,
        size: f32,
        side_limit: u32,
    ) -> Option<GlyphMask> {
        if !size.is_finite() || size <= 0. || size > 4096. {
            return None;
        }
        let font = FontRef::from_index(bytes, 0).ok()?;
        let outlines = font.outline_glyphs();
        let outline = outlines.get(GlyphId::new(glyph))?;
        let mut pen = SkiaPen::default();
        if size <= MAX_HINT_SIZE
            && outline.has_hinting() == Some(true)
            && (size.fract() == 0. || outlines.fractional_size_hinting())
            && let Some(instance) = self.hint(key, &font, &outlines, location, size)
        {
            if outline
                .draw(DrawSettings::hinted(&instance, false), &mut pen)
                .is_ok()
            {
                return rasterize_path(pen.builder.finish()?, side_limit);
            }
            // 指令无效时用原始轮廓，不沿用失败路径的部分笔画。
            pen = SkiaPen::default();
        }
        outline
            .draw(DrawSettings::unhinted(Size::new(size), location), &mut pen)
            .ok()?;
        rasterize_path(pen.builder.finish()?, side_limit)
    }

    fn hint(
        &self,
        key: FontKey,
        font: &FontRef<'_>,
        outlines: &OutlineGlyphCollection<'_>,
        location: LocationRef<'_>,
        size: f32,
    ) -> Option<Arc<HintingInstance>> {
        {
            let hints = self.hints.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(hit) = hints.iter().find(|h| h.font == key && h.size == size) {
                return hit.instance.clone();
            }
        }
        // 在锁外准备该字号的 TrueType 表，不阻塞其他页面绘制。
        let instance = make_hint(font, outlines, location, size).map(Arc::new);
        let mut hints = self.hints.lock().unwrap_or_else(|e| e.into_inner());
        if hints.len() == HINT_SLOTS {
            hints.pop_front();
        }
        hints.push_back(Hint {
            font: key,
            size,
            instance: instance.clone(),
        });
        instance
    }
}

fn make_hint(
    font: &FontRef<'_>,
    outlines: &OutlineGlyphCollection<'_>,
    location: LocationRef<'_>,
    size: f32,
) -> Option<HintingInstance> {
    // 限制网页字体可以为每个实例申请的解释器存储。没有指令的字体不做自动分析。
    let limits = font.maxp().ok()?;
    if !outlines.prefer_interpreter()
        || limits.max_twilight_points()? > 1024
        || limits.max_storage()? > 4096
        || limits.max_function_defs()? > 1024
        || limits.max_instruction_defs()? > 256
        || limits.max_stack_elements()? > 4096
        || font.cvt().is_ok_and(|cvt| cvt.len() > 4096)
    {
        return None;
    }
    let options = HintingOptions {
        engine: Engine::Interpreter,
        target: Target::Smooth {
            mode: SmoothMode::Light,
            symmetric_rendering: false,
            preserve_linear_metrics: true,
        },
    };
    HintingInstance::new(outlines, Size::new(size), location, options)
        .ok()
        .filter(HintingInstance::is_enabled)
}

#[derive(Default)]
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

fn rasterize_path(path: tiny_skia::Path, side_limit: u32) -> Option<GlyphMask> {
    let limit = side_limit.min(2048);
    let bounds = path.bounds();
    // 先验证浮点范围，再转整数，避免异常轮廓在求差时溢出。
    if bounds.width() > limit as f32
        || bounds.height() > limit as f32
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
    if width > limit || height > limit {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sans() -> Arc<[u8]> {
        const BYTES: &[u8] = include_bytes!("../../../verve-wasm/fonts/ibm-plex-sans-400.woff2");
        verve_dom::woff::unpack(Arc::from(BYTES)).expect("bundled WOFF2")
    }

    #[test]
    fn small_text_fits_stems_and_shares_one_hint_per_face_and_size() {
        let bytes = sans();
        let face = FontRef::from_index(&bytes, 0).expect("font");
        let raster = OutlineRaster::default();
        let draw = |ch, key, size| {
            let id = face.charmap().map(ch).expect("glyph").to_u32();
            raster
                .rasterize(FontKey(key), &bytes, LocationRef::default(), id, size, 512)
                .expect("mask")
        };
        let mask = draw('E', 1, 14.);
        // E 的三条横笔画各自对齐一行实心像素，避免中横分散到相邻两行。
        let bars = mask
            .coverage
            .chunks_exact(mask.width as usize)
            .filter(|row| row.iter().filter(|&&v| v >= 240).count() >= 3)
            .count();
        assert_eq!(bars, 3);
        draw('H', 1, 14.);
        let big = draw('E', 1, 28.);
        assert!(big.height > mask.height);
        assert_eq!(raster.hints.lock().expect("cache").len(), 1);
        draw('E', 1, 16.);
        draw('E', 2, 14.);
        assert_eq!(raster.hints.lock().expect("cache").len(), 3);
        for key in 3..32 {
            draw('E', key, 14.);
        }
        assert_eq!(raster.hints.lock().expect("cache").len(), HINT_SLOTS);
    }

    #[test]
    fn bad_size_and_oversize_masks_never_allocate_a_pixmap() {
        let bytes = sans();
        let raster = OutlineRaster::default();
        let face = FontRef::from_index(&bytes, 0).expect("font");
        let glyph = face.charmap().map('W').expect("glyph").to_u32();
        for size in [f32::NAN, f32::INFINITY, -1., 0., 1024.] {
            assert!(
                raster
                    .rasterize(FontKey(0), &bytes, LocationRef::default(), glyph, size, 512)
                    .is_none()
            );
        }
        assert!(raster.hints.lock().expect("cache").is_empty());
    }
}

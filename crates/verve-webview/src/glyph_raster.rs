//! Software glyph alpha rasterization for offscreen CSS effects (`background-clip: text`,
//! `filter`, `transform`, `mix-blend-mode`, and `mask`) when GPUI's `TextSystem` does not expose
//! glyph bitmaps directly.
//!
//! On Windows this uses an isolated DirectWrite factory (`IDWriteFontSet` +
//! `IDWriteGlyphRunAnalysis`) matching GPUI's font resolution and caches rasterized 8-bit
//! grayscale alpha bitmaps per `(FontId, glyph_id, quantized_px_size)`. Non-Windows targets
//! compile cleanly as a no-op fallback.

use std::sync::Arc;

use gpui::TextSystem;
use verve_layout::FontKey;

use crate::text_measurer::GpuiMeasurer;

/// A single rasterized glyph as 8-bit coverage alpha, positioned relative to the baseline origin.
pub(crate) struct GlyphBitmap {
    /// Horizontal offset from the glyph origin in device pixels.
    pub left: i32,
    /// Vertical offset from the glyph baseline in device pixels (usually negative above baseline).
    pub top: i32,
    pub width: u32,
    pub height: u32,
    /// Row-major `width * height` alpha coverage bytes (`0..=255`).
    pub alpha: Vec<u8>,
}

/// Cached software glyph rasterizer backed by the platform text engine.
#[derive(Default)]
pub(crate) struct GlyphRasterizer {
    #[cfg(windows)]
    inner: win::WinRasterizer,
}

impl GlyphRasterizer {
    /// Whether this platform can rasterize glyphs into software pixmaps.
    pub(crate) fn is_available(&mut self) -> bool {
        #[cfg(windows)]
        {
            self.inner.ensure_ready()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    /// Rasterizes `glyph_id` in `font` at `size_px` (already multiplied by device scale factor).
    /// Returns `None` for empty glyphs (spaces), missing fonts, or unsupported platforms.
    pub(crate) fn rasterize(
        &mut self,
        text_system: Option<&Arc<TextSystem>>,
        font: FontKey,
        glyph_id: u32,
        size_px: f32,
    ) -> Option<Arc<GlyphBitmap>> {
        let font_id = GpuiMeasurer::font_id(font);
        #[cfg(windows)]
        {
            self.inner
                .rasterize(text_system, font_id, glyph_id, size_px)
        }
        #[cfg(not(windows))]
        {
            let _ = (text_system, font_id, glyph_id, size_px);
            None
        }
    }
}

#[cfg(windows)]
mod win {
    use std::collections::HashMap;
    use std::mem::ManuallyDrop;
    use std::sync::Arc;

    use gpui::{Font, FontId, FontStyle, TextSystem};
    use windows::Win32::Graphics::DirectWrite::{
        DWRITE_FACTORY_TYPE_ISOLATED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_ITALIC,
        DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STYLE_OBLIQUE, DWRITE_FONT_WEIGHT,
        DWRITE_GLYPH_OFFSET, DWRITE_GLYPH_RUN, DWRITE_MEASURING_MODE_NATURAL,
        DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC, DWRITE_TEXTURE_ALIASED_1x1,
        DWRITE_TEXTURE_CLEARTYPE_3x1, DWriteCreateFactory, IDWriteFactory, IDWriteFontCollection1,
        IDWriteFontFace, IDWriteFontSet,
    };
    use windows_core::{Interface, PCWSTR};

    use super::GlyphBitmap;

    const MAX_CACHED_GLYPHS: usize = 4096;

    struct DWriteState {
        factory: IDWriteFactory,
        font_set: IDWriteFontSet,
    }

    #[derive(Default)]
    pub(super) struct WinRasterizer {
        state: Option<Option<DWriteState>>,
        faces: HashMap<FontId, Option<IDWriteFontFace>>,
        fallback_face: Option<Option<IDWriteFontFace>>,
        glyphs: HashMap<(FontId, u16, u32), Option<Arc<GlyphBitmap>>>,
    }

    impl WinRasterizer {
        pub(super) fn ensure_ready(&mut self) -> bool {
            self.state.get_or_insert_with(init_dwrite).is_some()
        }

        pub(super) fn rasterize(
            &mut self,
            text_system: Option<&Arc<TextSystem>>,
            font_id: FontId,
            glyph_id: u32,
            size_px: f32,
        ) -> Option<Arc<GlyphBitmap>> {
            if !size_px.is_finite() || size_px <= 0.5 || size_px > 1024. {
                return None;
            }
            let glyph_index = u16::try_from(glyph_id).ok()?;
            let size_q = (size_px * 4.).round() as u32;
            let key = (font_id, glyph_index, size_q);
            if let Some(cached) = self.glyphs.get(&key) {
                return cached.clone();
            }
            if !self.ensure_ready() {
                return None;
            }
            let face = self.face_for(text_system, font_id)?;
            let factory = &self.state.as_ref()?.as_ref()?.factory;
            let made = rasterize_one(factory, &face, glyph_index, size_q as f32 / 4.).map(Arc::new);
            if self.glyphs.len() >= MAX_CACHED_GLYPHS {
                self.glyphs.clear();
            }
            self.glyphs.insert(key, made.clone());
            made
        }

        fn face_for(
            &mut self,
            text_system: Option<&Arc<TextSystem>>,
            font_id: FontId,
        ) -> Option<IDWriteFontFace> {
            if let Some(found) = self.faces.get(&font_id) {
                return found.clone();
            }
            let font_set = &self.state.as_ref()?.as_ref()?.font_set;
            let resolved = text_system
                .and_then(|ts| ts.get_font_for_id(font_id))
                .and_then(|font| match_font_face(font_set, &font))
                .or_else(|| {
                    self.fallback_face
                        .get_or_insert_with(|| fallback_face(font_set))
                        .clone()
                });
            self.faces.insert(font_id, resolved.clone());
            resolved
        }
    }

    fn init_dwrite() -> Option<DWriteState> {
        // SAFETY: `DWriteCreateFactory` and COM queries are standard Windows DirectWrite APIs;
        // every COM interface is reference-counted and owned by `windows` smart pointers.
        unsafe {
            let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_ISOLATED).ok()?;
            let mut collection = None;
            factory
                .GetSystemFontCollection(&mut collection, false)
                .ok()?;
            let coll1: IDWriteFontCollection1 = collection?.cast().ok()?;
            let font_set = coll1.GetFontSet().ok()?;
            Some(DWriteState { factory, font_set })
        }
    }

    fn match_font_face(font_set: &IDWriteFontSet, font: &Font) -> Option<IDWriteFontFace> {
        let mapped = gpui::font_name_with_fallbacks(&font.family, "");
        if mapped.is_empty() {
            return None;
        }
        let weight = DWRITE_FONT_WEIGHT(font.weight.0.round().clamp(1., 999.) as i32);
        let style = match font.style {
            FontStyle::Normal => DWRITE_FONT_STYLE_NORMAL,
            FontStyle::Italic => DWRITE_FONT_STYLE_ITALIC,
            FontStyle::Oblique => DWRITE_FONT_STYLE_OBLIQUE,
        };
        query_face(font_set, mapped, weight, style)
    }

    fn fallback_face(font_set: &IDWriteFontSet) -> Option<IDWriteFontFace> {
        for name in ["Segoe UI", "Arial", "Tahoma"] {
            if let Some(face) = query_face(
                font_set,
                name,
                DWRITE_FONT_WEIGHT(400),
                DWRITE_FONT_STYLE_NORMAL,
            ) {
                return Some(face);
            }
        }
        None
    }

    fn query_face(
        font_set: &IDWriteFontSet,
        family: &str,
        weight: DWRITE_FONT_WEIGHT,
        style: windows::Win32::Graphics::DirectWrite::DWRITE_FONT_STYLE,
    ) -> Option<IDWriteFontFace> {
        let wide: Vec<u16> = family.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` is null-terminated UTF-16 valid across `GetMatchingFonts`.
        unsafe {
            let matched = font_set
                .GetMatchingFonts(
                    PCWSTR(wide.as_ptr()),
                    weight,
                    DWRITE_FONT_STRETCH_NORMAL,
                    style,
                )
                .ok()?;
            if matched.GetFontCount() == 0 {
                return None;
            }
            let face_ref = matched.GetFontFaceReference(0).ok()?;
            let face3 = face_ref.CreateFontFace().ok()?;
            face3.cast().ok()
        }
    }

    fn rasterize_one(
        factory: &IDWriteFactory,
        face: &IDWriteFontFace,
        glyph_index: u16,
        size_px: f32,
    ) -> Option<GlyphBitmap> {
        let advance = 0.0_f32;
        let offset = DWRITE_GLYPH_OFFSET::default();
        let mut run = DWRITE_GLYPH_RUN {
            fontFace: ManuallyDrop::new(Some(face.clone())),
            fontEmSize: size_px,
            glyphCount: 1,
            glyphIndices: &glyph_index,
            glyphAdvances: &advance,
            glyphOffsets: &offset,
            isSideways: false.into(),
            bidiLevel: 0,
        };
        // SAFETY: All pointers in `run` live on this stack frame for the duration of
        // `CreateGlyphRunAnalysis`, and `run.fontFace` is explicitly dropped immediately after.
        let analysis = unsafe {
            let res = factory.CreateGlyphRunAnalysis(
                &run,
                1.0,
                None,
                DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC,
                DWRITE_MEASURING_MODE_NATURAL,
                0.0,
                0.0,
            );
            ManuallyDrop::drop(&mut run.fontFace);
            res.ok()?
        };
        // SAFETY: `analysis` is a valid `IDWriteGlyphRunAnalysis` COM interface; buffer sizes
        // match `width * height * channels` for the queried texture type.
        unsafe {
            if let Ok(rect) = analysis.GetAlphaTextureBounds(DWRITE_TEXTURE_CLEARTYPE_3x1)
                && rect.right > rect.left
                && rect.bottom > rect.top
            {
                let width = (rect.right - rect.left) as u32;
                let height = (rect.bottom - rect.top) as u32;
                let mut rgb = vec![0u8; (width as usize) * (height as usize) * 3];
                if analysis
                    .CreateAlphaTexture(DWRITE_TEXTURE_CLEARTYPE_3x1, &rect, &mut rgb)
                    .is_ok()
                {
                    let alpha = rgb
                        .chunks_exact(3)
                        .map(|c| {
                            ((u16::from(c[0]) + u16::from(c[1]) + u16::from(c[2]) + 1) / 3) as u8
                        })
                        .collect();
                    return Some(GlyphBitmap {
                        left: rect.left,
                        top: rect.top,
                        width,
                        height,
                        alpha,
                    });
                }
            }
            let rect = analysis
                .GetAlphaTextureBounds(DWRITE_TEXTURE_ALIASED_1x1)
                .ok()?;
            if rect.right <= rect.left || rect.bottom <= rect.top {
                return None;
            }
            let width = (rect.right - rect.left) as u32;
            let height = (rect.bottom - rect.top) as u32;
            let mut alpha = vec![0u8; (width as usize) * (height as usize)];
            analysis
                .CreateAlphaTexture(DWRITE_TEXTURE_ALIASED_1x1, &rect, &mut alpha)
                .ok()?;
            Some(GlyphBitmap {
                left: rect.left,
                top: rect.top,
                width,
                height,
                alpha,
            })
        }
    }
}

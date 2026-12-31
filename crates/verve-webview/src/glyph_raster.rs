//! Software glyph alpha rasterization for offscreen CSS effects (`background-clip: text`,
//! `filter`, `transform`, `mix-blend-mode`, and `mask`) when GPUI's `TextSystem` does not expose
//! glyph bitmaps directly.
//!
//! On Windows this uses an isolated DirectWrite factory (`IDWriteFontSet` +
//! `IDWriteGlyphRunAnalysis`) matching GPUI's font resolution and caches rasterized 8-bit
//! grayscale alpha bitmaps per `(FontId, glyph_id, quantized_px_size)`. Non-Windows targets
//! compile cleanly as a no-op fallback.

use std::sync::Arc;

use gpui::{FontId, FontStyle, TextSystem};
use verve_layout::FontKey;

use crate::text_measurer::GpuiMeasurer;

/// Hints captured when GPUI shapes a fallback font run whose `FontId` is not present in
/// `TextSystem::get_font_for_id` (e.g. DirectWrite dynamic CJK/symbol fallback on Windows).
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Clone, Debug)]
pub(crate) struct FallbackFontHint {
    pub weight: f32,
    pub style: FontStyle,
    pub fallbacks: Vec<String>,
    /// Distinct non-whitespace `(char, glyph_id)` samples from the shaped run for exact matching.
    pub samples: Vec<(char, u16)>,
}

/// Records shaping hints for a fallback `FontId` so offscreen software glyph rasterization can
/// resolve the exact platform font face instead of mis-indexing glyphs in a wrong fallback font.
pub(crate) fn register_fallback_hint(font_id: FontId, hint: FallbackFontHint) {
    #[cfg(windows)]
    win::register_fallback_hint(font_id, hint);
    #[cfg(not(windows))]
    let _ = (font_id, hint);
}

/// Drops cached fallback shaping hints for unloaded [`FontId`]s.
pub(crate) fn unregister_fallback_hints(font_ids: &[FontId]) {
    #[cfg(windows)]
    win::unregister_fallback_hints(font_ids);
    #[cfg(not(windows))]
    let _ = font_ids;
}

/// Reads OpenType `halt`/`vhal` tables from the platform font face backing `font_id`.
pub(crate) fn load_platform_halt_table(
    text_system: Option<&Arc<TextSystem>>,
    font_id: FontId,
) -> Option<Arc<crate::ot_halt::HaltTable>> {
    #[cfg(windows)]
    {
        win::load_halt_table(text_system, font_id)
    }
    #[cfg(not(windows))]
    {
        let _ = (text_system, font_id);
        None
    }
}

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

    /// Releases all cached glyph bitmaps and platform DirectWrite handles.
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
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
    use std::sync::{Arc, Mutex, OnceLock};

    use gpui::{Font, FontId, FontStyle, TextSystem};
    use windows::Win32::Graphics::DirectWrite::{
        DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE,
        DWRITE_FONT_STYLE_ITALIC, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STYLE_OBLIQUE,
        DWRITE_FONT_WEIGHT, DWRITE_GLYPH_OFFSET, DWRITE_GLYPH_RUN, DWRITE_MEASURING_MODE_NATURAL,
        DWRITE_RENDERING_MODE_NATURAL_SYMMETRIC, DWRITE_TEXTURE_ALIASED_1x1,
        DWRITE_TEXTURE_CLEARTYPE_3x1, DWriteCreateFactory, IDWriteFactory, IDWriteFontCollection1,
        IDWriteFontFace, IDWriteFontFace3, IDWriteFontSet,
    };
    use windows_core::{Interface, PCWSTR};

    use super::{FallbackFontHint, GlyphBitmap};

    const MAX_CACHED_GLYPHS: usize = 4096;

    /// Common Windows system fallback families probed before scanning the full `IDWriteFontSet`.
    const COMMON_FALLBACK_FAMILIES: &[&str] = &[
        "Microsoft YaHei UI",
        "Microsoft YaHei",
        "SimSun",
        "NSimSun",
        "DengXian",
        "Yu Gothic UI",
        "Yu Gothic",
        "Meiryo",
        "Malgun Gothic",
        "Segoe UI Symbol",
        "Segoe UI Emoji",
        "Segoe UI Historic",
        "Cambria Math",
        "Arial",
        "Segoe UI",
    ];

    fn fallback_hints() -> &'static Mutex<HashMap<FontId, FallbackFontHint>> {
        static HINTS: OnceLock<Mutex<HashMap<FontId, FallbackFontHint>>> = OnceLock::new();
        HINTS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    pub(super) fn register_fallback_hint(font_id: FontId, hint: FallbackFontHint) {
        let mut map = fallback_hints()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.entry(font_id).or_insert(hint);
    }

    pub(super) fn unregister_fallback_hints(font_ids: &[FontId]) {
        if font_ids.is_empty() {
            return;
        }
        let mut map = fallback_hints()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for font_id in font_ids {
            map.remove(font_id);
        }
    }

    fn lookup_fallback_hint(font_id: FontId) -> Option<FallbackFontHint> {
        let map = fallback_hints()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.get(&font_id).cloned()
    }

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
            let resolved =
                if let Some(font) = text_system.and_then(|ts| ts.get_font_for_id(font_id)) {
                    match_font_face(font_set, &font).or_else(|| {
                        self.fallback_face
                            .get_or_insert_with(|| fallback_face(font_set))
                            .clone()
                    })
                } else if let Some(hint) = lookup_fallback_hint(font_id) {
                    // DirectWrite dynamic fallback `FontId`s are absent from GPUI's `get_font_for_id`
                    // map; match the exact face by verifying shaped `(char, glyph_id)` samples so we
                    // never render another font's glyph indices with `Segoe UI`.
                    resolve_fallback_face(font_set, &hint)
                } else {
                    self.fallback_face
                        .get_or_insert_with(|| fallback_face(font_set))
                        .clone()
                };
            self.faces.insert(font_id, resolved.clone());
            resolved
        }
    }

    fn init_dwrite() -> Option<DWriteState> {
        // SAFETY: `DWriteCreateFactory` and COM queries are standard Windows DirectWrite APIs;
        // every COM interface is reference-counted and owned by `windows` smart pointers.
        unsafe {
            let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok()?;
            let mut collection = None;
            factory
                .GetSystemFontCollection(&mut collection, false)
                .ok()?;
            let coll1: IDWriteFontCollection1 = collection?.cast().ok()?;
            let font_set = coll1.GetFontSet().ok()?;
            Some(DWriteState { factory, font_set })
        }
    }

    fn dwrite_weight_style(
        weight: f32,
        style: FontStyle,
    ) -> (DWRITE_FONT_WEIGHT, DWRITE_FONT_STYLE) {
        let w = DWRITE_FONT_WEIGHT(weight.round().clamp(1., 999.) as i32);
        let s = match style {
            FontStyle::Normal => DWRITE_FONT_STYLE_NORMAL,
            FontStyle::Italic => DWRITE_FONT_STYLE_ITALIC,
            FontStyle::Oblique => DWRITE_FONT_STYLE_OBLIQUE,
        };
        (w, s)
    }

    fn match_font_face(font_set: &IDWriteFontSet, font: &Font) -> Option<IDWriteFontFace> {
        let mapped = gpui::font_name_with_fallbacks(&font.family, "");
        if mapped.is_empty() {
            return None;
        }
        let (weight, style) = dwrite_weight_style(font.weight.0, font.style);
        query_face(font_set, mapped, weight, style)
    }

    /// Returns whether every `(char, glyph_id)` sample maps to the exact same glyph index in `face`.
    fn face_matches_samples(face: &IDWriteFontFace, samples: &[(char, u16)]) -> bool {
        if samples.is_empty() {
            return false;
        }
        let codepoints: Vec<u32> = samples.iter().map(|&(ch, _)| ch as u32).collect();
        let mut indices = vec![0u16; codepoints.len()];
        // SAFETY: `codepoints` and `indices` have equal length `codepoints.len()` and are valid
        // for the duration of `GetGlyphIndices`.
        let ok = unsafe {
            face.GetGlyphIndices(
                codepoints.as_ptr(),
                codepoints.len() as u32,
                indices.as_mut_ptr(),
            )
            .is_ok()
        };
        ok && indices
            .iter()
            .zip(samples)
            .all(|(&actual, &(_, expected))| actual != 0 && actual == expected)
    }

    fn resolve_fallback_face(
        font_set: &IDWriteFontSet,
        hint: &FallbackFontHint,
    ) -> Option<IDWriteFontFace> {
        let (weight, style) = dwrite_weight_style(hint.weight, hint.style);
        let candidates = hint
            .fallbacks
            .iter()
            .map(String::as_str)
            .chain(COMMON_FALLBACK_FAMILIES.iter().copied());
        for family in candidates {
            let mapped = gpui::font_name_with_fallbacks(family, "");
            if mapped.is_empty() {
                continue;
            }
            if let Some(face) = query_face(font_set, mapped, weight, style)
                && face_matches_samples(&face, &hint.samples)
            {
                return Some(face);
            }
        }
        // Fallback scan over the system font set, filtered quickly by `HasCharacter` on the first
        // sample before verifying every `(char, glyph_id)` pair.
        scan_font_set_for_samples(font_set, &hint.samples)
    }

    fn scan_font_set_for_samples(
        font_set: &IDWriteFontSet,
        samples: &[(char, u16)],
    ) -> Option<IDWriteFontFace> {
        let first_cp = samples.first()?.0 as u32;
        // SAFETY: `font_set` is a valid immutable `IDWriteFontSet` and `i < count`.
        let count = unsafe { font_set.GetFontCount() };
        for i in 0..count {
            // SAFETY: `i < count` bounds-checked against `GetFontCount()`.
            let face3: IDWriteFontFace3 = match unsafe {
                font_set
                    .GetFontFaceReference(i)
                    .and_then(|r| r.CreateFontFace())
            } {
                Ok(face) => face,
                Err(_) => continue,
            };
            // SAFETY: `HasCharacter` is a pure read-only COM query on a live `IDWriteFontFace3`.
            if !unsafe { face3.HasCharacter(first_cp) }.as_bool() {
                continue;
            }
            if let Ok(face) = face3.cast::<IDWriteFontFace>()
                && face_matches_samples(&face, samples)
            {
                return Some(face);
            }
        }
        None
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
                        .as_chunks::<3>()
                        .0
                        .iter()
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

    /// RAII guard for a font table pointer obtained via `IDWriteFontFace::TryGetFontTable`.
    struct DWriteTable<'a> {
        face: &'a IDWriteFontFace,
        data: *const u8,
        size: usize,
        context: *mut std::ffi::c_void,
    }

    impl<'a> DWriteTable<'a> {
        fn get(face: &'a IDWriteFontFace, tag: &[u8; 4]) -> Option<Self> {
            let dwrite_tag = u32::from_le_bytes(*tag);
            let mut ptr = std::ptr::null_mut();
            let mut size = 0u32;
            let mut ctx = std::ptr::null_mut();
            let mut exists = windows_core::BOOL(0);
            // SAFETY: `TryGetFontTable` returns a read-only pointer valid until `ReleaseFontTable`
            // is called with `ctx` on Drop.
            let ok = unsafe {
                face.TryGetFontTable(dwrite_tag, &mut ptr, &mut size, &mut ctx, &mut exists)
                    .is_ok()
            };
            if !ok || !exists.as_bool() || ptr.is_null() || size == 0 {
                if !ctx.is_null() {
                    // SAFETY: `ctx` came from `TryGetFontTable` on `face`.
                    unsafe { face.ReleaseFontTable(ctx) };
                }
                return None;
            }
            Some(Self {
                face,
                data: ptr.cast::<u8>(),
                size: size as usize,
                context: ctx,
            })
        }

        fn as_slice(&self) -> &[u8] {
            // SAFETY: `self.data` points to `self.size` read-only bytes owned by DirectWrite until Drop.
            unsafe { std::slice::from_raw_parts(self.data, self.size) }
        }
    }

    impl Drop for DWriteTable<'_> {
        fn drop(&mut self) {
            if !self.context.is_null() {
                // SAFETY: `self.context` was returned by `TryGetFontTable` on `self.face`.
                unsafe { self.face.ReleaseFontTable(self.context) };
            }
        }
    }

    pub(super) fn load_halt_table(
        text_system: Option<&Arc<TextSystem>>,
        font_id: FontId,
    ) -> Option<Arc<crate::ot_halt::HaltTable>> {
        let state = init_dwrite()?;
        let face = if let Some(font) = text_system.and_then(|ts| ts.get_font_for_id(font_id)) {
            match_font_face(&state.font_set, &font)?
        } else {
            let hint = lookup_fallback_hint(font_id)?;
            resolve_fallback_face(&state.font_set, &hint)?
        };
        let head = DWriteTable::get(&face, b"head")?;
        let gpos = DWriteTable::get(&face, b"GPOS");
        let gsub = DWriteTable::get(&face, b"GSUB");
        if gpos.is_none() && gsub.is_none() {
            return None;
        }
        let hhea = DWriteTable::get(&face, b"hhea");
        let hmtx = DWriteTable::get(&face, b"hmtx");
        let vhea = DWriteTable::get(&face, b"vhea");
        let vmtx = DWriteTable::get(&face, b"vmtx");
        let table = crate::ot_halt::HaltTable::from_tables(crate::ot_halt::RawHaltTables {
            head: head.as_slice(),
            hhea: hhea.as_ref().map(DWriteTable::as_slice),
            hmtx: hmtx.as_ref().map(DWriteTable::as_slice),
            vhea: vhea.as_ref().map(DWriteTable::as_slice),
            vmtx: vmtx.as_ref().map(DWriteTable::as_slice),
            gpos: gpos.as_ref().map(DWriteTable::as_slice),
            gsub: gsub.as_ref().map(DWriteTable::as_slice),
        })?;
        Some(Arc::new(table))
    }
}

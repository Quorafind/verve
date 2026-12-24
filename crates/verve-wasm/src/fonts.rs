//! Pure-Rust font shaping (`rustybuzz`) and glyph outline rasterization (`skrifa` + `tiny-skia`)
//! for running Verve's layout and software painter inside WebAssembly without OS system fonts.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use skrifa::instance::{LocationRef, Size};
use skrifa::metrics::Metrics as SkrifaMetrics;
use skrifa::outline::{DrawSettings, OutlinePen};
use skrifa::{FontRef, GlyphId, MetadataProvider};
use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, Transform};
use verve_dom::canvas::init_bundled_font_database;
use verve_dom::woff;
use verve_layout::{
    FaceDescriptors, FontKey, FontMetrics, FontRequest, GlyphBuf, PlacedGlyph, ShapedRun,
    TextMeasurer,
};
use verve_webview::screenshot::{GlyphMask, GlyphRaster};

const SANS_400_WOFF2: &[u8] = include_bytes!("../fonts/ibm-plex-sans-400.woff2");
const SANS_600_WOFF2: &[u8] = include_bytes!("../fonts/ibm-plex-sans-600.woff2");
const MONO_400_WOFF2: &[u8] = include_bytes!("../fonts/ibm-plex-mono-400.woff2");
const SERIF_400_WOFF2: &[u8] = include_bytes!("../fonts/newsreader-400.woff2");

const KEY_SANS_400: FontKey = FontKey(0);
const KEY_SANS_600: FontKey = FontKey(1);
const KEY_MONO_400: FontKey = FontKey(2);
const KEY_SERIF_400: FontKey = FontKey(3);

const MAX_SHAPED_CACHE: usize = 2048;
const MAX_GLYPH_CACHE: usize = 4096;

struct Inner {
    faces: Vec<Arc<[u8]>>,
    web_families: HashMap<String, Vec<(u16, FontKey)>>,
    shaped: HashMap<(FontKey, u32, String), Arc<ShapedRun>>,
    glyphs: HashMap<(FontKey, u32, u32), Option<Arc<GlyphMask>>>,
}

/// Pure-Rust bundled font system implementing both [`TextMeasurer`] (for `verve-layout`)
/// and [`GlyphRaster`] (for `verve-webview`'s `tiny-skia` software painter).
pub struct WasmFontSystem {
    inner: Mutex<Inner>,
}

impl WasmFontSystem {
    pub fn new() -> Self {
        let unpack = |raw: &[u8]| -> Arc<[u8]> {
            woff::unpack(Arc::from(raw)).unwrap_or_else(|_| Arc::from(raw))
        };
        let sans_400 = unpack(SANS_400_WOFF2);
        let sans_600 = unpack(SANS_600_WOFF2);
        let mono_400 = unpack(MONO_400_WOFF2);
        let serif_400 = unpack(SERIF_400_WOFF2);

        // Seed verve-dom's shared `fontdb::Database` so Canvas 2D `fillText` and inline SVG
        // `<text>` render with the exact same bundled fonts.
        init_bundled_font_database(&[
            sans_400.as_ref(),
            sans_600.as_ref(),
            mono_400.as_ref(),
            serif_400.as_ref(),
        ]);

        Self {
            inner: Mutex::new(Inner {
                faces: vec![sans_400, sans_600, mono_400, serif_400],
                web_families: HashMap::new(),
                shaped: HashMap::new(),
                glyphs: HashMap::new(),
            }),
        }
    }

    fn face_bytes(&self, font: FontKey) -> Arc<[u8]> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .faces
            .get(font.0 as usize)
            .cloned()
            .unwrap_or_else(|| Arc::clone(&guard.faces[0]))
    }
}

impl TextMeasurer for WasmFontSystem {
    fn resolve(&self, families: &[String], request: FontRequest) -> FontKey {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let bold = request.weight >= 550.;
        for family in families {
            let lower = family
                .trim()
                .trim_matches(|c| c == '"' || c == '\'')
                .to_ascii_lowercase();
            if let Some(entries) = guard.web_families.get(&lower)
                && let Some((_, key)) = entries
                    .iter()
                    .min_by_key(|(w, _)| (*w as i32 - request.weight.round() as i32).abs())
            {
                return *key;
            }
            if lower.contains("mono")
                || lower.contains("code")
                || lower.contains("consolas")
                || lower.contains("menlo")
                || lower.contains("courier")
            {
                return KEY_MONO_400;
            }
            if (lower.contains("serif") && !lower.contains("sans"))
                || lower.contains("georgia")
                || lower.contains("times")
                || lower.contains("newsreader")
            {
                return KEY_SERIF_400;
            }
            if lower.contains("sans")
                || lower.contains("system-ui")
                || lower.contains("inter")
                || lower.contains("arial")
                || lower.contains("helvetica")
                || lower.contains("segoe")
            {
                return if bold { KEY_SANS_600 } else { KEY_SANS_400 };
            }
        }
        if bold { KEY_SANS_600 } else { KEY_SANS_400 }
    }

    fn metrics(&self, font: FontKey, size: f32) -> FontMetrics {
        let bytes = self.face_bytes(font);
        if let Ok(face) = FontRef::from_index(&bytes, 0) {
            let m = SkrifaMetrics::new(&face, Size::new(size), LocationRef::default());
            return FontMetrics {
                ascent: m.ascent.round(),
                descent: m.descent.abs().round(),
                line_gap: m.leading.max(0.).round(),
                x_height: m.x_height.unwrap_or(size * 0.5),
                cap_height: m.cap_height.unwrap_or(size * 0.7),
            };
        }
        FontMetrics {
            ascent: (size * 0.8).round(),
            descent: (size * 0.2).round(),
            line_gap: 0.,
            x_height: size * 0.5,
            cap_height: size * 0.7,
        }
    }

    fn shape(&self, text: &str, font: FontKey, size: f32) -> Arc<ShapedRun> {
        let size_key = (size * 16.).round() as u32;
        {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(hit) = guard.shaped.get(&(font, size_key, text.to_owned())) {
                return Arc::clone(hit);
            }
        }

        let bytes = self.face_bytes(font);
        let run = if let Some(buzz) = rustybuzz::Face::from_slice(&bytes, 0) {
            let scale = size / buzz.units_per_em().max(1) as f32;
            let mut buffer = rustybuzz::UnicodeBuffer::new();
            buffer.push_str(text);
            let output = rustybuzz::shape(&buzz, &[], buffer);
            let mut pen = 0.0_f32;
            let mut glyphs = Vec::with_capacity(output.len());
            for (info, pos) in output.glyph_infos().iter().zip(output.glyph_positions()) {
                glyphs.push(PlacedGlyph {
                    id: info.glyph_id,
                    x: pen + pos.x_offset as f32 * scale,
                    byte: info.cluster,
                    is_emoji: false,
                    font,
                });
                pen += pos.x_advance as f32 * scale;
            }
            Arc::new(ShapedRun {
                font,
                size,
                glyphs: GlyphBuf::from_placed(&glyphs),
                width: pen,
            })
        } else {
            let advance = size * 0.55;
            let glyphs: Vec<PlacedGlyph> = text
                .char_indices()
                .enumerate()
                .map(|(i, (byte, ch))| PlacedGlyph {
                    id: u32::from(ch),
                    x: i as f32 * advance,
                    byte: byte as u32,
                    is_emoji: false,
                    font,
                })
                .collect();
            let width = glyphs.len() as f32 * advance;
            Arc::new(ShapedRun {
                font,
                size,
                glyphs: GlyphBuf::from_placed(&glyphs),
                width,
            })
        };

        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.shaped.len() >= MAX_SHAPED_CACHE {
            guard.shaped.clear();
        }
        guard
            .shaped
            .insert((font, size_key, text.to_owned()), Arc::clone(&run));
        run
    }

    fn add_face(&self, family: &str, face: &FaceDescriptors, bytes: Arc<[u8]>) -> bool {
        let Ok(unpacked) = woff::unpack(bytes) else {
            return false;
        };
        if FontRef::from_index(&unpacked, 0).is_err() {
            return false;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let key = FontKey(guard.faces.len() as u64);
        guard.faces.push(unpacked);
        let weight = face.weight[0].round().clamp(100., 900.) as u16;
        guard
            .web_families
            .entry(family.trim().to_ascii_lowercase())
            .or_default()
            .push((weight, key));
        true
    }

    fn for_page(self: Arc<Self>) -> Arc<dyn TextMeasurer> {
        self
    }
}

impl GlyphRaster for WasmFontSystem {
    fn glyph(&self, font: FontKey, glyph: u32, size: f32) -> Option<Arc<GlyphMask>> {
        if size <= 0.5 || !size.is_finite() {
            return None;
        }
        let size_q = (size * 4.).round().max(1.) as u32;
        let cache_key = (font, glyph, size_q);
        {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(cached) = guard.glyphs.get(&cache_key) {
                return cached.clone();
            }
        }

        let bytes = self.face_bytes(font);
        let mask = rasterize_glyph(&bytes, glyph, size_q as f32 / 4.).map(Arc::new);

        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.glyphs.len() >= MAX_GLYPH_CACHE {
            guard.glyphs.clear();
        }
        guard.glyphs.insert(cache_key, mask.clone());
        mask
    }
}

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

fn rasterize_glyph(bytes: &[u8], glyph: u32, size: f32) -> Option<GlyphMask> {
    let font = FontRef::from_index(bytes, 0).ok()?;
    let outline = font.outline_glyphs().get(GlyphId::new(glyph))?;
    let mut pen = SkiaPen {
        builder: PathBuilder::new(),
    };
    let settings = DrawSettings::unhinted(Size::new(size), LocationRef::default());
    outline.draw(settings, &mut pen).ok()?;
    let path = pen.builder.finish()?;
    let bounds = path.bounds();
    let left = bounds.left().floor() as i32 - 1;
    let top = bounds.top().floor() as i32 - 1;
    let right = bounds.right().ceil() as i32 + 1;
    let bottom = bounds.bottom().ceil() as i32 + 1;
    let width = u32::try_from(right - left).ok()?.min(512);
    let height = u32::try_from(bottom - top).ok()?.min(512);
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

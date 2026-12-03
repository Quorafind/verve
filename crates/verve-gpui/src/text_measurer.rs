//! The text measurer of the renderer threads: layout's [`TextMeasurer`] on GPUI's own text system.
//!
//! The app's `Arc<TextSystem>` is shared (`cx.text_system()`), so a `FontId` a renderer thread gets
//! from shaping is the one the paint thread draws with, and a glyph shaped here paints with
//! `Window::paint_glyph` as it is. Nothing in here needs the main thread. Resolving a family list
//! and shaping a run are cached, because layout asks again for the same ones after every change.
//!
//! `WindowTextSystem` keeps a cache of the lines it laid out that its owner clears once a frame
//! (`finish_frame`, which is `pub(crate)` in GPUI). Nobody does that for the one kept here, so it
//! is made anew, when a layout ends, once it has shaped [`SHAPED_BUDGET`] bytes: the runs layout keeps are in the
//! measurer's own cache and are not lost. Once GPUI makes `WindowTextSystem::finish_frame`
//! public, call it from `TextMeasurer::finish_layout` instead of replacing the system.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, MutexGuard};

use gpui::{
    Font, FontFallbacks, FontId, FontStyle, FontWeight, Hsla, TextRun, TextSystem,
    WindowTextSystem, px,
};
use verve_layout::{FontKey, FontMetrics, PlacedGlyph, ShapedRun, TextMeasurer};

use crate::font_name;

/// How many bytes of text and glyphs the shaping system shapes before it is replaced.
const SHAPED_BUDGET: usize = 4 << 20;
/// How many bytes of text and glyphs the kept runs hold before the cache starts over.
const RUNS_BUDGET: usize = 32 << 20;
/// How many font sizes are kept measured before the cache starts over.
const KEPT_METRICS: usize = 8192;

/// What a font family asks for on top of ascent and descent, in ems, for the fonts that have it
/// (the font's hhea line gap, less what its Windows ascent and descent add beyond hhea's). GPUI
/// reads this as `FontMetrics::line_gap` but gives no way to ask for it: once `TextSystem` shows
/// its font metrics, read it there and drop this table. Electron 39.8.10 (Chromium 142) rounds it
/// into the line's height (Arial at 16px: 14 + 3 + 1 = 18). The rows for Yu Gothic and SimSun
/// were worked out from the fonts' tables and not probed in Electron.
const LINE_GAPS: &[(&str, f32)] = &[
    ("arial", 67. / 2048.),
    ("times new roman", 87. / 2048.),
    ("yu gothic ui", 645. / 2048.),
    ("yu gothic", 645. / 2048.),
    ("simsun", 36. / 256.),
    ("nsimsun", 36. / 256.),
];

/// The measurer layout asks: one per page, over a core of caches the pages share.
///
/// A page's `@font-face` names are its own: they are kept here, and a name the page did not
/// declare is not one it sees. What is shared is the text system and what is derived from it
/// (which names resolve to which font, shaped runs), keyed by names the system itself has. The
/// fonts' bytes are another matter: `TextSystem::add_fonts` is global and cannot be undone, so a
/// face stays in the app's collection once any page has declared it, and shadows an installed
/// family of the same internal name for every page.
pub struct GpuiMeasurer {
    core: Arc<Core>,
    page: Mutex<Page>,
}

/// What the pages share.
struct Core {
    system: Arc<TextSystem>,
    inner: Mutex<Inner>,
}

/// A face the page registered: which GPUI family draws it.
struct Face {
    weight: f32,
    italic: bool,
    family: String,
}

/// What one page declared.
#[derive(Default)]
struct Page {
    /// The faces of `@font-face`/`FontFace`, by the family the page calls them, in lower case.
    faces: HashMap<String, Vec<Face>>,
    /// What this page's family lists resolved to, as of `generation`.
    resolved: HashMap<ResolveKey, FontKey>,
    generation: u64,
}

/// Owned cache key for `(families, weight_bits, italic)` supporting zero-allocation slice lookup.
#[derive(Clone)]
struct ResolveKey {
    families: Vec<String>,
    weight: u32,
    italic: bool,
}

/// Borrowed view for probing `HashMap<ResolveKey, FontKey>` without cloning `families`.
struct ResolveLookup<'a> {
    families: &'a [String],
    weight: u32,
    italic: bool,
}

trait ResolveKeyRef {
    fn key_parts(&self) -> (&[String], u32, bool);
}

impl ResolveKeyRef for ResolveKey {
    fn key_parts(&self) -> (&[String], u32, bool) {
        (&self.families, self.weight, self.italic)
    }
}

impl ResolveKeyRef for ResolveLookup<'_> {
    fn key_parts(&self) -> (&[String], u32, bool) {
        (self.families, self.weight, self.italic)
    }
}

impl PartialEq for dyn ResolveKeyRef + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.key_parts() == other.key_parts()
    }
}

impl Eq for dyn ResolveKeyRef + '_ {}

impl Hash for dyn ResolveKeyRef + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let (families, weight, italic) = self.key_parts();
        families.hash(state);
        weight.hash(state);
        italic.hash(state);
    }
}

impl PartialEq for ResolveKey {
    fn eq(&self, other: &Self) -> bool {
        self.key_parts() == other.key_parts()
    }
}

impl Eq for ResolveKey {}

impl Hash for ResolveKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let (families, weight, italic) = self.key_parts();
        families.hash(state);
        weight.hash(state);
        italic.hash(state);
    }
}

impl<'a> std::borrow::Borrow<dyn ResolveKeyRef + 'a> for ResolveKey {
    fn borrow(&self) -> &(dyn ResolveKeyRef + 'a) {
        self
    }
}

/// A resolved CSS font stack: `base` has no `FontFallbacks` so GPUI/DirectWrite skips building
/// multi-family fallback tables until a shaped run actually misses `primary_id`.
struct ResolvedFont {
    primary_id: FontId,
    base: Font,
    fallbacks: Vec<String>,
    with_fallbacks: Option<Font>,
    /// GPUI's id for `with_fallbacks`: a font with fallbacks is a font of its own to GPUI, so a
    /// run it shapes in the primary face carries this id, not `primary_id`.
    fallbacks_id: Option<FontId>,
}

impl ResolvedFont {
    /// Whether GPUI shaped a run in this font's primary face, with or without its fallbacks.
    fn is_own(&self, id: FontId) -> bool {
        id == self.primary_id || Some(id) == self.fallbacks_id
    }
}

struct Inner {
    shaper: WindowTextSystem,
    /// How many bytes `shaper` has shaped since it was made.
    shaped_bytes: usize,
    /// Bumped whenever fonts are added to the system, which can change what a name resolves to.
    generation: u64,
    /// Whether the system has a family of the name (lower case), in whatever language the name
    /// is; negative entries are forgotten when a font is added.
    installed: HashMap<String, bool>,
    /// Lower-case family names of fonts added via `add_fonts` that GPUI resolved.
    added_names: HashSet<String>,
    /// Cached sentinel font id for an unknown family name, cleared when `add_fonts` runs.
    missing_font: Option<FontId>,
    /// Read-only handle to DirectWrite's system font set, opened lazily on Windows so missing CSS
    /// families never trigger `GetSystemFontCollection(checkForUpdates = true)`.
    #[cfg(windows)]
    system_fonts: Option<Option<crate::dwrite_fonts::SystemFontSet>>,
    /// The fonts added to the system, by a hash of their bytes: the names they may go by.
    added: HashMap<u64, Vec<String>>,
    /// What lists of names the system was asked for resolved to.
    resolved: HashMap<ResolveKey, FontKey>,
    /// Next high-32-bit variant tag for a `primary_id` when multiple fallback chains share it.
    primary_variants: HashMap<FontId, u32>,
    fonts: HashMap<FontKey, ResolvedFont>,
    metrics: HashMap<(FontKey, u32), FontMetrics>,
    /// The shaped runs, by font and size, then by text.
    runs: HashMap<(FontKey, u32), HashMap<String, Arc<ShapedRun>>>,
    run_bytes: usize,
}

/// About what a shaped run costs to keep.
fn weight_of(text: &str, glyphs: usize) -> usize {
    text.len() + glyphs * std::mem::size_of::<PlacedGlyph>()
}

impl Inner {
    /// Whether the system has a family of this name. Its own answer decides: a name it does not
    /// know resolves to its fallback, and a family it knows resolves to a font of that name, in
    /// any language the family has names in ("Microsoft YaHei" and "微软雅黑" alike).
    fn is_installed(&mut self, system: &TextSystem, name: &str) -> bool {
        let lower = name.to_lowercase();
        if let Some(known) = self.installed.get(&lower) {
            return *known;
        }
        if self.added_names.contains(&lower) {
            self.installed.insert(lower, true);
            return true;
        }
        #[cfg(windows)]
        {
            let set = self
                .system_fonts
                .get_or_insert_with(crate::dwrite_fonts::SystemFontSet::open);
            if let Some(set) = set.as_ref() {
                let known = set.has_family(name);
                self.installed.insert(lower, known);
                return known;
            }
        }
        self.is_installed_in_gpui(system, name)
    }

    /// Probes `system` directly (including custom `add_fonts` collections) for `name`, caching the
    /// missing-family sentinel id across probes.
    fn is_installed_in_gpui(&mut self, system: &TextSystem, name: &str) -> bool {
        let lower = name.to_lowercase();
        if let Some(known) = self.installed.get(&lower) {
            return *known;
        }
        let missing = *self
            .missing_font
            .get_or_insert_with(|| system.resolve_font(&gpui::font("\u{1}verve-missing-family")));
        let id = system.resolve_font(&gpui::font(name.to_owned()));
        let known = id != missing
            || system
                .get_font_for_id(id)
                .is_some_and(|font| font.family.eq_ignore_ascii_case(name));
        self.installed.insert(lower, known);
        known
    }
}

impl GpuiMeasurer {
    /// A measurer over `system`, which has to be the app's own (`cx.text_system().clone()`): font
    /// ids are those of one instance.
    pub fn new(system: Arc<TextSystem>) -> Self {
        let shaper = WindowTextSystem::new(Arc::clone(&system));
        let core = Core {
            system,
            inner: Mutex::new(Inner {
                shaper,
                shaped_bytes: 0,
                generation: 0,
                installed: HashMap::new(),
                added_names: HashSet::new(),
                missing_font: None,
                #[cfg(windows)]
                system_fonts: None,
                added: HashMap::new(),
                resolved: HashMap::new(),
                primary_variants: HashMap::new(),
                fonts: HashMap::new(),
                metrics: HashMap::new(),
                runs: HashMap::new(),
                run_bytes: 0,
            }),
        };
        Self::over(Arc::new(core))
    }

    fn over(core: Arc<Core>) -> Self {
        Self {
            core,
            page: Mutex::new(Page::default()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.core
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// What the shell's text system has been asked to keep, for the memory trace: the fonts and
    /// metrics resolved, and the shaped runs (counted as layout counts them). GPUI's own caches
    /// (line layouts, glyph rasters) cannot be read from here.
    pub fn memory(&self) -> Vec<(&'static str, u64)> {
        let inner = self.lock();
        vec![
            ("fonts", inner.fonts.len() as u64),
            ("metrics", inner.metrics.len() as u64),
            ("resolved", inner.resolved.len() as u64),
            ("runs", inner.runs.values().map(|r| r.len() as u64).sum()),
            ("run_bytes", inner.run_bytes as u64),
            ("shaped_bytes", inner.shaped_bytes as u64),
            ("added_fonts", inner.added.len() as u64),
        ]
    }

    /// The page's own state. Always taken before [`Self::lock`].
    fn page(&self) -> MutexGuard<'_, Page> {
        self.page
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The GPUI font a key stands for (low 32 bits; high 32 bits distinguish fallback variants
    /// sharing the same primary face).
    pub fn font_id(key: FontKey) -> FontId {
        FontId((key.0 & 0xFFFF_FFFF) as usize)
    }

    /// The names GPUI should try for the families a page listed: a registered face under the name
    /// of its own, an installed family as it is, and what is neither left out.
    fn names(
        &self,
        page: &Page,
        inner: &mut Inner,
        families: &[String],
        weight: f32,
        italic: bool,
    ) -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for family in families {
            let lower = family.to_lowercase();
            let registered = page
                .faces
                .get(&lower)
                .and_then(|faces| best_face(faces, weight, italic));
            let chosen = match registered {
                Some(name) => Some(name),
                None if lower.starts_with('.') || inner.is_installed(&self.core.system, family) => {
                    Some(family.clone())
                }
                None => None,
            };
            if let Some(name) = chosen
                && !names.contains(&name)
            {
                names.push(name);
            }
        }
        names
    }

    /// Registers the bytes of a face the page declared, as the page's `family`. The face's own
    /// family name is what GPUI knows it by, read from the font's name table; the first of its
    /// names the system resolves is the one taken. Bytes the system already has are not added
    /// again.
    fn register(&self, family: &str, weight: f32, italic: bool, bytes: &[u8]) -> bool {
        let mut page = self.page();
        let mut inner = self.lock();
        let system = &self.core.system;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        bytes.hash(&mut hasher);
        let hash = hasher.finish();
        if let std::collections::hash_map::Entry::Vacant(slot) = inner.added.entry(hash) {
            let names = font_name::family_names(bytes);
            if names.is_empty() || system.add_fonts(vec![Cow::Owned(bytes.to_vec())]).is_err() {
                return false;
            }
            slot.insert(names);
            // Names that did not resolve may now, and what resolved to a fallback may not.
            // Already-installed system families remain installed; only drop negative probes.
            inner.generation += 1;
            inner.installed.retain(|_, &mut known| known);
            inner.missing_font = None;
            inner.resolved.clear();
            inner.metrics.clear();
        }
        let candidates = inner.added.get(&hash).cloned().unwrap_or_default();
        let Some(own) = candidates
            .iter()
            .find(|name| inner.added_names.contains(&name.to_lowercase()))
            .cloned()
            .or_else(|| {
                candidates
                    .into_iter()
                    .find(|name| inner.is_installed_in_gpui(system, name))
            })
        else {
            // The face stays as it was: a working face is not replaced by a name nothing has.
            return false;
        };
        inner.added_names.insert(own.to_lowercase());
        inner.installed.insert(own.to_lowercase(), true);
        let entry = page.faces.entry(family.to_lowercase()).or_default();
        entry.retain(|face| face.weight != weight || face.italic != italic);
        entry.push(Face {
            weight,
            italic,
            family: own,
        });
        page.resolved.clear();
        true
    }
}

/// The face of a family that a weight and a slant ask for: the nearest weight of the right slant.
fn best_face(faces: &[Face], weight: f32, italic: bool) -> Option<String> {
    faces
        .iter()
        .min_by(|a, b| {
            let cost = |face: &Face| {
                let slant = if face.italic == italic { 0. } else { 1000. };
                slant + (face.weight - weight).abs()
            };
            cost(a)
                .partial_cmp(&cost(b))
                .unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|face| face.family.clone())
}

fn line_gap_em(family: &str) -> f32 {
    let lower = family.to_lowercase();
    LINE_GAPS
        .iter()
        .find(|(name, _)| *name == lower)
        .map_or(0., |(_, gap)| *gap)
}

/// The primary font a list of names, a weight and a slant ask GPUI for, without fallbacks.
/// Fallbacks are attached lazily on the first shaped run that misses the primary face so GPUI's
/// platform text system does not build multi-family fallback tables for faces that never need them.
fn base_font_for(names: &[String], weight: f32, italic: bool) -> Font {
    let mut font = match names.first() {
        Some(first) => gpui::font(first.clone()),
        None => Font::default(),
    };
    font.weight = FontWeight(weight);
    font.style = if italic {
        FontStyle::Italic
    } else {
        FontStyle::Normal
    };
    font
}

fn font_with_fallbacks(base: &Font, fallbacks: &[String]) -> Font {
    let mut font = base.clone();
    if !fallbacks.is_empty() {
        font.fallbacks = Some(FontFallbacks::from_fonts(fallbacks.to_vec()));
    }
    font
}

/// Allocates a unique `FontKey` whose low 32 bits carry `primary_id` and whose high 32 bits
/// distinguish distinct fallback chains sharing the same primary face.
fn alloc_font_key(primary_variants: &mut HashMap<FontId, u32>, primary_id: FontId) -> FontKey {
    let tag = primary_variants.entry(primary_id).or_insert(0);
    let current = *tag;
    *tag = current.wrapping_add(1);
    FontKey((u64::from(current) << 32) | (primary_id.0 as u64 & 0xFFFF_FFFF))
}

fn layout_with_font(
    shaper: &mut WindowTextSystem,
    text: &str,
    size: f32,
    font: Font,
) -> Arc<gpui::LineLayout> {
    let run = TextRun {
        len: text.len(),
        font,
        color: Hsla::default(),
        background_color: None,
        background_radius: None,
        underline: None,
        strikethrough: None,
    };
    shaper.layout_line(text, px(size), std::slice::from_ref(&run), None)
}

/// Whether `layout` fell back off `primary_id` or produced a `.notdef` glyph (id 0).
fn needs_fallback(layout: &gpui::LineLayout, primary_id: FontId) -> bool {
    layout
        .runs
        .iter()
        .any(|run| run.font_id != primary_id || run.glyphs.iter().any(|glyph| glyph.id.0 == 0))
}

fn shape_line(
    inner: &mut Inner,
    system: &TextSystem,
    text: &str,
    font: FontKey,
    size: f32,
) -> Arc<gpui::LineLayout> {
    let entry = inner.fonts.get(&font).map(|resolved| {
        (
            resolved.primary_id,
            resolved.with_fallbacks.clone(),
            resolved.base.clone(),
            !resolved.fallbacks.is_empty(),
        )
    });
    let Some((primary_id, existing_fb, base, has_fallbacks)) = entry else {
        let font_ref = system
            .get_font_for_id(GpuiMeasurer::font_id(font))
            .unwrap_or_default();
        return layout_with_font(&mut inner.shaper, text, size, font_ref);
    };
    if let Some(font_ref) = existing_fb {
        return layout_with_font(&mut inner.shaper, text, size, font_ref);
    }
    let layout = layout_with_font(&mut inner.shaper, text, size, base);
    if !has_fallbacks || !needs_fallback(&layout, primary_id) {
        return layout;
    }
    let with_fb = {
        let resolved = inner
            .fonts
            .get_mut(&font)
            .expect("resolved font entry present");
        let built = font_with_fallbacks(&resolved.base, &resolved.fallbacks);
        resolved.fallbacks_id = Some(system.resolve_font(&built));
        resolved.with_fallbacks = Some(built.clone());
        built
    };
    layout_with_font(&mut inner.shaper, text, size, with_fb)
}

impl TextMeasurer for GpuiMeasurer {
    fn for_page(self: Arc<Self>) -> Arc<dyn TextMeasurer> {
        Arc::new(Self::over(Arc::clone(&self.core)))
    }

    fn resolve(&self, families: &[String], weight: f32, italic: bool) -> FontKey {
        verve_electron::trace::mark(verve_electron::trace::Point::FirstResolve);
        let mut page = self.page();
        let mut inner = self.lock();
        if page.generation != inner.generation {
            page.resolved.clear();
            page.generation = inner.generation;
        }
        let weight_bits = weight.to_bits();
        let lookup = ResolveLookup {
            families,
            weight: weight_bits,
            italic,
        };
        if let Some(key) = page.resolved.get(&lookup as &dyn ResolveKeyRef) {
            return *key;
        }
        let names = self.names(&page, &mut inner, families, weight, italic);
        let by_names = ResolveKey {
            families: names,
            weight: weight_bits,
            italic,
        };
        let key = match inner.resolved.get(&by_names) {
            Some(key) => *key,
            None => {
                let base = base_font_for(&by_names.families, weight, italic);
                let primary_id = self.core.system.resolve_font(&base);
                let key = alloc_font_key(&mut inner.primary_variants, primary_id);
                let fallbacks = by_names.families.get(1..).unwrap_or(&[]).to_vec();
                inner.fonts.insert(
                    key,
                    ResolvedFont {
                        primary_id,
                        base,
                        fallbacks,
                        with_fallbacks: None,
                        fallbacks_id: None,
                    },
                );
                inner.resolved.insert(by_names, key);
                key
            }
        };
        page.resolved.insert(
            ResolveKey {
                families: families.to_vec(),
                weight: weight_bits,
                italic,
            },
            key,
        );
        verve_electron::trace::mark(verve_electron::trace::Point::ResolveDone);
        key
    }

    fn metrics(&self, font: FontKey, size: f32) -> FontMetrics {
        let system = &self.core.system;
        let mut inner = self.lock();
        let at = (font, size.to_bits());
        if let Some(known) = inner.metrics.get(&at) {
            return *known;
        }
        let id = Self::font_id(font);
        let family = inner
            .fonts
            .get(&font)
            .map(|resolved| resolved.base.family.to_string())
            .unwrap_or_default();
        // Chromium rounds the ascent, the descent and the gap of a font separately.
        let metrics = FontMetrics {
            ascent: f32::from(system.ascent(id, px(size))).round(),
            descent: f32::from(system.descent(id, px(size))).abs().round(),
            line_gap: (line_gap_em(&family) * size).round(),
            x_height: f32::from(system.x_height(id, px(size))),
            cap_height: f32::from(system.cap_height(id, px(size))),
        };
        if inner.metrics.len() >= KEPT_METRICS {
            inner.metrics.clear();
        }
        inner.metrics.insert(at, metrics);
        verve_electron::trace::mark(verve_electron::trace::Point::MetricsDone);
        metrics
    }

    fn shape(&self, text: &str, font: FontKey, size: f32) -> Arc<ShapedRun> {
        let mut inner = self.lock();
        let at = (font, size.to_bits());
        if let Some(run) = inner.runs.get(&at).and_then(|runs| runs.get(text)) {
            return Arc::clone(run);
        }
        verve_electron::trace::mark(verve_electron::trace::Point::ShapeStart);
        let layout = shape_line(&mut inner, &self.core.system, text, font, size);
        let resolved = inner.fonts.get(&font);
        let glyphs: Vec<PlacedGlyph> = layout
            .runs
            .iter()
            .flat_map(|shaped| {
                // A run in the page's own face is drawn with the key it resolved to; only a
                // fallback face gets a key of its own.
                let drawn = if resolved.is_some_and(|resolved| resolved.is_own(shaped.font_id)) {
                    font
                } else {
                    FontKey(shaped.font_id.0 as u64)
                };
                shaped.glyphs.iter().map(move |glyph| PlacedGlyph {
                    id: glyph.id.0,
                    x: f32::from(glyph.position.x),
                    byte: glyph.index as u32,
                    is_emoji: glyph.is_emoji,
                    font: drawn,
                })
            })
            .collect();
        let cost = weight_of(text, glyphs.len());
        let shaped = Arc::new(ShapedRun {
            font,
            size,
            glyphs: glyphs.into(),
            width: f32::from(layout.width),
        });
        inner.shaped_bytes += cost;
        if inner.run_bytes + cost >= RUNS_BUDGET {
            inner.runs.clear();
            inner.run_bytes = 0;
        }
        inner.run_bytes += cost;
        inner
            .runs
            .entry(at)
            .or_default()
            .insert(text.to_owned(), Arc::clone(&shaped));
        verve_electron::trace::mark(verve_electron::trace::Point::FirstShaped);
        shaped
    }

    fn finish_layout(&self) {
        verve_electron::trace::mark(verve_electron::trace::Point::LayoutFinished);
        let mut inner = self.lock();
        if inner.shaped_bytes >= SHAPED_BUDGET {
            inner.shaper = WindowTextSystem::new(Arc::clone(&self.core.system));
            inner.shaped_bytes = 0;
        }
    }

    fn add_face(&self, family: &str, weight: f32, italic: bool, bytes: Arc<[u8]>) -> bool {
        self.register(family, weight, italic, &bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alloc_font_key_separates_fallback_variants_while_preserving_font_id() {
        let mut variants = HashMap::new();
        let primary = FontId(42);
        let first = alloc_font_key(&mut variants, primary);
        let second = alloc_font_key(&mut variants, primary);
        assert_eq!(first, FontKey(42));
        assert_ne!(first, second);
        assert_eq!(GpuiMeasurer::font_id(first), primary);
        assert_eq!(GpuiMeasurer::font_id(second), primary);
    }

    #[test]
    fn resolve_lookup_matches_owned_key_without_cloning() {
        let mut map = HashMap::new();
        let families = vec!["Segoe UI".to_owned(), "Microsoft YaHei UI".to_owned()];
        map.insert(
            ResolveKey {
                families: families.clone(),
                weight: 400.0f32.to_bits(),
                italic: false,
            },
            FontKey(7),
        );
        let probe = ResolveLookup {
            families: &families,
            weight: 400.0f32.to_bits(),
            italic: false,
        };
        assert_eq!(map.get(&probe as &dyn ResolveKeyRef), Some(&FontKey(7)));
        let miss = ResolveLookup {
            families: &families,
            weight: 700.0f32.to_bits(),
            italic: false,
        };
        assert_eq!(map.get(&miss as &dyn ResolveKeyRef), None);
    }

    #[test]
    fn needs_fallback_detects_foreign_font_and_notdef_only() {
        let primary = FontId(3);
        let make = |runs: Vec<gpui::ShapedRun>| gpui::LineLayout {
            runs,
            ..Default::default()
        };
        let ok = make(vec![gpui::ShapedRun {
            font_id: primary,
            glyphs: vec![gpui::ShapedGlyph {
                id: gpui::GlyphId(10),
                position: gpui::Point::default(),
                index: 0,
                is_emoji: false,
            }],
        }]);
        assert!(!needs_fallback(&ok, primary));
        assert!(!needs_fallback(&make(vec![]), primary));

        let foreign = make(vec![gpui::ShapedRun {
            font_id: FontId(9),
            glyphs: vec![gpui::ShapedGlyph {
                id: gpui::GlyphId(10),
                position: gpui::Point::default(),
                index: 0,
                is_emoji: false,
            }],
        }]);
        assert!(needs_fallback(&foreign, primary));

        let notdef = make(vec![gpui::ShapedRun {
            font_id: primary,
            glyphs: vec![gpui::ShapedGlyph {
                id: gpui::GlyphId(0),
                position: gpui::Point::default(),
                index: 0,
                is_emoji: false,
            }],
        }]);
        assert!(needs_fallback(&notdef, primary));
    }
}

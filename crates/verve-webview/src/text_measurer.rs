//! The text measurer of the renderer threads: layout's [`TextMeasurer`] on GPUI's own text system.
//!
//! The app's `Arc<TextSystem>` is shared (`cx.text_system()`), so a `FontId` a renderer thread gets
//! from shaping is the one the paint thread draws with, and a glyph shaped here paints with
//! `Window::paint_glyph` as it is. Nothing in here needs the main thread. Resolving a family list
//! and shaping a run are cached, because layout asks again for the same ones after every change.
//!
//! `WindowTextSystem` keeps a cache of the lines it laid out; `TextMeasurer::finish_layout` calls
//! `WindowTextSystem::finish_frame` after each layout pass so unused entries are evicted promptly
//! without rebuilding the shaper.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use gpui::{
    CustomFontBatch, Font, FontFallbacks, FontFeatureTag, FontFeatures, FontId, FontStyle,
    FontWeight, Hsla, TextRun, TextSystem, WindowTextSystem, px,
};
use verve_layout::{
    FaceDescriptors, FontKey, FontMetrics, FontRequest, GlyphBuf, GlyphHalt, PlacedGlyph,
    ShapedRun, TextMeasurer, fonts,
};

use crate::font_name;

/// How many bytes of text and glyphs the kept runs hold before the cache starts over.
const RUNS_BUDGET: usize = 4 << 20;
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
/// declare is not one it sees. Which of a family's faces text takes is CSS's font matching
/// ([`verve_layout::fonts::matching`]) over what the faces' descriptors say, and a face with a
/// `unicode-range` draws only those characters. What is shared is the text system and what is
/// derived from it (which fonts a stack resolves to, shaped runs). Page-scoped faces go into the
/// text system via [`TextSystem::add_fonts_scoped`] under a family name of their own
/// (`verve-face-…`, see [`font_name::renamed`]) and are reference-counted across live pages: when
/// the last page referencing a face is dropped (or replaces it), [`TextSystem::remove_fonts`]
/// unloads its backing font data and evicts the derived caches.
pub struct GpuiMeasurer {
    core: Arc<Core>,
    page: Mutex<Page>,
}

/// What the pages share.
struct Core {
    system: Arc<TextSystem>,
    /// Bumped whenever fonts are added to or removed from the system, checked lock-free on
    /// `resolve` hits.
    generation: AtomicU64,
    inner: Mutex<Inner>,
}

/// A face the page registered: its content hash, CSS descriptors, and the GPUI font that draws it.
struct Face {
    hash: u64,
    descriptors: FaceDescriptors,
    font: Added,
}

/// A font added to the system: the family, weight and slant that pick it out there.
#[derive(Clone)]
struct Added {
    family: String,
    weight: f32,
    italic: bool,
    /// Whether the family is the font's alone (renamed): then the system is asked for the weight
    /// text wants, which picks a variable font's instance and finds no other font.
    alone: bool,
}

/// Reference-counted entry in [`Inner::added`].
struct AddedEntry {
    font: Added,
    /// `Some` for page-scoped `@font-face` fonts unloadable when `refcount` reaches 0;
    /// `None` for permanent fonts installed via [`GpuiMeasurer::install_font`].
    batch: Option<CustomFontBatch>,
    refcount: usize,
    /// Parsed OpenType `halt`/`vhal` table for CSS Text 4 `text-spacing-trim`.
    halt: Option<Arc<crate::ot_halt::HaltTable>>,
}

/// One font of a resolved stack, in the order they are tried.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Candidate {
    family: String,
    /// The weight asked of the system, as bits.
    weight: u32,
    italic: bool,
    /// Resolved 4-byte OpenType language system tag (`[0; 4]` when default).
    lang: [u8; 4],
    /// The characters it draws, from its face's `unicode-range`: empty for every one.
    range: Vec<RangeInclusive<u32>>,
}

/// Builds OpenType font features selecting `locl` (and localized CJK variant forms where the
/// underlying platform shaper does not expose a separate BCP-47 locale attribute on `gpui::Font`).
fn lang_features(lang: [u8; 4]) -> FontFeatures {
    if lang == [0; 4] {
        return FontFeatures::default();
    }
    let mut tags: Vec<(FontFeatureTag, u32)> = Vec::with_capacity(2);
    if let Some(locl) = FontFeatureTag::new(*b"locl") {
        tags.push((locl, 1));
    }
    let variant = match &lang {
        b"ZHS " => Some(*b"smpl"),
        b"ZHT " => Some(*b"trad"),
        b"ZHH " => Some(*b"hkna"),
        b"JAN " => Some(*b"jp04"),
        _ => None,
    };
    if let Some(raw) = variant
        && let Some(tag) = FontFeatureTag::new(raw)
    {
        tags.push((tag, 1));
    }
    FontFeatures::new(tags)
}

impl Candidate {
    fn covers(&self, c: char) -> bool {
        self.range.is_empty() || self.range.iter().any(|r| r.contains(&u32::from(c)))
    }

    /// The GPUI font, with the families GPUI falls back on for glyphs it lacks.
    fn font(&self, fallbacks: &[String]) -> Font {
        let mut font = gpui::font(self.family.clone());
        font.weight = FontWeight(f32::from_bits(self.weight));
        font.style = if self.italic {
            FontStyle::Italic
        } else {
            FontStyle::Normal
        };
        if self.lang != [0; 4] {
            font.features = lang_features(self.lang);
        }
        font_with_fallbacks(&font, fallbacks)
    }
}

/// What one page declared.
#[derive(Default)]
struct Page {
    /// The faces of `@font-face`/`FontFace`, by the family the page calls them, in lower case,
    /// in the order they came.
    faces: HashMap<String, Vec<Face>>,
    /// Content hashes of scoped custom fonts currently referenced by this page.
    owned_hashes: HashSet<u64>,
    /// What this page's family lists resolved to, as of `generation`.
    resolved: HashMap<ResolveKey, FontKey>,
    generation: u64,
}

/// Owned cache key for `(families, request bits)` supporting zero-allocation slice lookup.
#[derive(Clone)]
struct ResolveKey {
    families: Vec<String>,
    request: [u32; 5],
}

/// Borrowed view for probing `HashMap<ResolveKey, FontKey>` without cloning `families`.
struct ResolveLookup<'a> {
    families: &'a [String],
    request: [u32; 5],
}

trait ResolveKeyRef {
    fn key_parts(&self) -> (&[String], [u32; 5]);
}

impl ResolveKeyRef for ResolveKey {
    fn key_parts(&self) -> (&[String], [u32; 5]) {
        (&self.families, self.request)
    }
}

impl ResolveKeyRef for ResolveLookup<'_> {
    fn key_parts(&self) -> (&[String], [u32; 5]) {
        (self.families, self.request)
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
        let (families, request) = self.key_parts();
        families.hash(state);
        request.hash(state);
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
        let (families, request) = self.key_parts();
        families.hash(state);
        request.hash(state);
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
    lang: [u8; 4],
    fallbacks: Vec<String>,
    with_fallbacks: Option<Font>,
    /// When a font of the stack draws only some characters: the whole stack, which each
    /// character is drawn from by [`shape_ranged`], and the request (for the default font).
    ranged: Option<(Arc<[Candidate]>, FontRequest)>,
    /// GPUI's id for `with_fallbacks`: a font with fallbacks is a font of its own to GPUI, so a
    /// run it shapes in the primary face carries this id, not `primary_id`.
    fallbacks_id: Option<FontId>,
}

struct Inner {
    shaper: WindowTextSystem,
    /// How many bytes `shaper` has shaped since it was made.
    shaped_bytes: usize,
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
    /// The fonts added to the system, by a hash of their bytes.
    added: HashMap<u64, AddedEntry>,
    /// What stacks of fonts the system was asked for resolved to.
    resolved: HashMap<Vec<Candidate>, FontKey>,
    /// Next high-32-bit variant tag for a `primary_id` when multiple fallback chains share it.
    primary_variants: HashMap<FontId, u32>,
    fonts: HashMap<FontKey, ResolvedFont>,
    metrics: HashMap<(FontKey, u32), FontMetrics>,
    metrics_order: VecDeque<(FontKey, u32)>,
    /// The shaped runs, by font and size, then by text.
    runs: HashMap<(FontKey, u32), HashMap<String, Arc<ShapedRun>>>,
    run_order: VecDeque<((FontKey, u32), String, usize)>,
    run_bytes: usize,
    /// Fallback `FontId`s already reported to `glyph_raster` for offscreen rasterization.
    recorded_fallbacks: HashSet<FontId>,
    /// Lazily cached OpenType `halt`/`vhal` tables per GPUI `FontId`.
    halt_by_id: HashMap<FontId, Option<Arc<crate::ot_halt::HaltTable>>>,
}

/// About what a shaped run costs to keep.
fn weight_of(text: &str, glyph_bytes: usize) -> usize {
    text.len() + glyph_bytes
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
            generation: AtomicU64::new(0),
            inner: Mutex::new(Inner {
                shaper,
                shaped_bytes: 0,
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
                metrics_order: VecDeque::new(),
                runs: HashMap::new(),
                run_order: VecDeque::new(),
                run_bytes: 0,
                recorded_fallbacks: HashSet::new(),
                halt_by_id: HashMap::new(),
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

    fn glyph_table<'a>(
        &self,
        inner: &'a mut Inner,
        font_id: FontId,
    ) -> Option<&'a crate::ot_halt::HaltTable> {
        inner
            .halt_by_id
            .entry(font_id)
            .or_insert_with(|| {
                let system = &self.core.system;
                let custom = system.get_font_for_id(font_id).and_then(|gpui_font| {
                    inner
                        .added
                        .values()
                        .find(|entry| entry.font.family.eq_ignore_ascii_case(&gpui_font.family))
                });
                match custom {
                    Some(entry) => entry.halt.clone(),
                    None => crate::glyph_raster::load_platform_halt_table(Some(system), font_id),
                }
            })
            .as_deref()
    }

    /// The fonts GPUI should try for the families a page listed, in order: for a family the page
    /// declared faces of, the faces CSS's matching takes for `request` (several when they differ
    /// only in their characters); an installed family as it is; what is neither left out.
    fn candidates(
        &self,
        page: &Page,
        inner: &mut Inner,
        families: &[String],
        request: FontRequest,
    ) -> Vec<Candidate> {
        let mut stack: Vec<Candidate> = Vec::new();
        let mut push = |candidate: Candidate| {
            if !stack.contains(&candidate) {
                stack.push(candidate);
            }
        };
        for family in families {
            let lower = family.to_lowercase();
            if let Some(faces) = page.faces.get(&lower) {
                let descriptors: Vec<&FaceDescriptors> =
                    faces.iter().map(|face| &face.descriptors).collect();
                for at in fonts::matching(&descriptors, &request) {
                    let face = &faces[at];
                    // The slant is the font's own: asked for another, the system would slant it,
                    // which CSS does not here.
                    let weight = if face.font.alone {
                        // Within what the face is for: a weight outside it is not this face's.
                        let [light, heavy] = face.descriptors.weight;
                        request.weight.max(light).min(heavy)
                    } else {
                        face.font.weight
                    };
                    let italic = face.font.italic;
                    push(Candidate {
                        family: face.font.family.clone(),
                        weight: weight.to_bits(),
                        italic,
                        lang: request.lang,
                        range: face.descriptors.unicode_range.clone(),
                    });
                }
            } else if lower.starts_with('.') || inner.is_installed(&self.core.system, family) {
                push(Candidate {
                    family: family.clone(),
                    weight: request.weight.to_bits(),
                    italic: request.slanted(),
                    lang: request.lang,
                    range: Vec::new(),
                });
            }
        }
        stack
    }

    /// Registers the bytes of a face the page declared, as the page's `family`, for what its
    /// descriptors say. A face with the same descriptors as one before takes its place. Bytes the
    /// system already has are not added again; their page reference count is incremented instead.
    fn register(&self, family: &str, face: &FaceDescriptors, bytes: &[u8]) -> bool {
        let mut page = self.page();
        let mut inner = self.lock();
        let hash = hash_of(bytes);
        let font = match inner.added.get_mut(&hash) {
            Some(entry) => {
                if entry.batch.is_some() && page.owned_hashes.insert(hash) {
                    entry.refcount += 1;
                }
                entry.font.clone()
            }
            None => match self.add_to_system(&mut inner, hash, bytes) {
                Some(added) => {
                    page.owned_hashes.insert(hash);
                    added
                }
                // The face stays as it was: a working face is not replaced by a font nothing has.
                None => return false,
            },
        };
        let mut replaced_hashes = Vec::new();
        {
            let entry = page.faces.entry(family.to_lowercase()).or_default();
            entry.retain(|known| {
                if known.descriptors == *face {
                    if known.hash != hash {
                        replaced_hashes.push(known.hash);
                    }
                    false
                } else {
                    true
                }
            });
            entry.push(Face {
                hash,
                descriptors: face.clone(),
                font,
            });
        }
        for old_hash in replaced_hashes {
            let still_used = page
                .faces
                .values()
                .any(|faces| faces.iter().any(|f| f.hash == old_hash));
            if !still_used && page.owned_hashes.remove(&old_hash) {
                self.release_hash_locked(&mut inner, old_hash);
            }
        }
        page.resolved.clear();
        true
    }

    /// Adds a page's face to the system under a family of its own via scoped font loading; a font
    /// whose names cannot be rewritten (a collection) goes in under the first of its own names
    /// the system resolves.
    fn add_to_system(&self, inner: &mut Inner, hash: u64, bytes: &[u8]) -> Option<Added> {
        let system = &self.core.system;
        let (weight, italic) = font_name::own_style(bytes);
        let own = format!("verve-face-{hash:016x}");
        let (family, alone, batch) = match font_name::renamed(bytes, &own) {
            Some(renamed) => {
                let batch =
                    Self::add_fonts_scoped(system, &self.core.generation, inner, renamed, true)?;
                let family = if inner.is_installed_in_gpui(system, &own) {
                    own
                } else {
                    // A variable font with an axis other than weight, width and slant (optical
                    // size) is families of instances to DirectWrite, the axis in their names
                    // ("verve-face-… Text"): the first it lists.
                    let prefix = format!("{own} ");
                    let Some(found) = system.all_font_names().into_iter().find(|name| {
                        name.starts_with(&prefix) && inner.is_installed_in_gpui(system, name)
                    }) else {
                        let _ = system.remove_fonts(batch);
                        return None;
                    };
                    found
                };
                (family, true, batch)
            }
            None => {
                let names = font_name::family_names(bytes);
                if names.is_empty() {
                    return None;
                }
                let batch = Self::add_fonts_scoped(
                    system,
                    &self.core.generation,
                    inner,
                    bytes.to_vec(),
                    false,
                )?;
                let Some(found) = names
                    .into_iter()
                    .find(|name| inner.is_installed_in_gpui(system, name))
                else {
                    let _ = system.remove_fonts(batch);
                    return None;
                };
                inner.added_names.insert(found.to_lowercase());
                (found, false, batch)
            }
        };
        let added = Added {
            family,
            weight,
            italic,
            alone,
        };
        let halt = crate::ot_halt::HaltTable::from_font_bytes(bytes).map(Arc::new);
        inner.added.insert(
            hash,
            AddedEntry {
                font: added.clone(),
                batch: Some(batch),
                refcount: 1,
                halt,
            },
        );
        Some(added)
    }

    /// Hands `bytes` to the system as an unloadable batch, and forgets stale resolution caches.
    fn add_fonts_scoped(
        system: &TextSystem,
        generation: &AtomicU64,
        inner: &mut Inner,
        bytes: Vec<u8>,
        isolated_family: bool,
    ) -> Option<CustomFontBatch> {
        let batch = system.add_fonts_scoped(vec![Cow::Owned(bytes)]).ok()?;
        Self::on_system_fonts_changed(generation, inner, isolated_family);
        Some(batch)
    }

    /// Hands `bytes` to the system permanently, and forgets stale resolution caches.
    fn add_fonts_permanent(
        system: &TextSystem,
        generation: &AtomicU64,
        inner: &mut Inner,
        bytes: Vec<u8>,
    ) -> Option<()> {
        system.add_fonts(vec![Cow::Owned(bytes)]).ok()?;
        Self::on_system_fonts_changed(generation, inner, false);
        Some(())
    }

    fn on_system_fonts_changed(generation: &AtomicU64, inner: &mut Inner, isolated_family: bool) {
        // Page-scoped fonts renamed to unique `verve-face-<hash>` families cannot shadow any
        // existing system or page font stack, so keep shared resolved font caches intact to avoid
        // duplicating `inner.fonts` entries across repeated opens of the same site.
        generation.fetch_add(1, Ordering::Release);
        inner.missing_font = None;
        if !isolated_family {
            inner.installed.retain(|_, &mut known| known);
            inner.resolved.clear();
            inner.metrics.clear();
            inner.metrics_order.clear();
        }
    }

    /// Decrements the reference count for a scoped custom font `hash`, unloading its batch from
    /// GPUI and evicting derived caches when the last referencing page releases it.
    fn release_hash_locked(&self, inner: &mut Inner, hash: u64) {
        let should_unload = match inner.added.get_mut(&hash) {
            Some(entry) if entry.batch.is_some() => {
                entry.refcount = entry.refcount.saturating_sub(1);
                entry.refcount == 0
            }
            _ => false,
        };
        if !should_unload {
            return;
        }
        let Some(entry) = inner.added.remove(&hash) else {
            return;
        };
        let Some(batch) = entry.batch else {
            return;
        };
        let removed_ids = self.core.system.remove_fonts(batch).unwrap_or_default();
        self.core.generation.fetch_add(1, Ordering::Release);

        let family = &entry.font.family;
        let family_lower = family.to_lowercase();
        if !entry.font.alone {
            let still_added = inner
                .added
                .values()
                .any(|other| !other.font.alone && other.font.family.eq_ignore_ascii_case(family));
            if !still_added {
                inner.added_names.remove(&family_lower);
            }
        }
        inner.installed.remove(&family_lower);
        if entry.font.alone {
            let own = format!("verve-face-{hash:016x}");
            let prefix = format!("{own} ");
            inner
                .installed
                .retain(|name, _| name != &own && !name.starts_with(&prefix));
        }
        inner.missing_font = None;
        evict_unloaded_font_caches(inner, family, &removed_ids);
        // Evict previous- and current-frame entries in `WindowTextSystem`'s line cache.
        inner.shaper.finish_frame();
        inner.shaper.finish_frame();
    }

    /// Installs the font in `bytes` for every page under the family names it gives itself, as if
    /// the system had it: what a test runner does with the fonts its tests take for installed.
    /// Answers whether the system took it.
    pub fn install_font(&self, bytes: &[u8]) -> bool {
        let system = &self.core.system;
        let mut inner = self.lock();
        let hash = hash_of(bytes);
        if inner
            .added
            .get(&hash)
            .is_some_and(|entry| entry.batch.is_none())
        {
            return true;
        }
        let names = font_name::family_names(bytes);
        if names.is_empty()
            || Self::add_fonts_permanent(system, &self.core.generation, &mut inner, bytes.to_vec())
                .is_none()
        {
            return false;
        }
        let Some(own) = names
            .into_iter()
            .find(|name| inner.is_installed_in_gpui(system, name))
        else {
            return false;
        };
        inner.added_names.insert(own.to_lowercase());
        let (weight, italic) = font_name::own_style(bytes);
        let halt = crate::ot_halt::HaltTable::from_font_bytes(bytes).map(Arc::new);
        inner.added.insert(
            hash,
            AddedEntry {
                font: Added {
                    family: own,
                    weight,
                    italic,
                    alone: false,
                },
                batch: None,
                refcount: 0,
                halt,
            },
        );
        true
    }
}

impl Drop for GpuiMeasurer {
    fn drop(&mut self) {
        let hashes: Vec<u64> = {
            let mut page = self.page();
            if page.owned_hashes.is_empty() {
                return;
            }
            page.faces.clear();
            page.resolved.clear();
            page.owned_hashes.drain().collect()
        };
        let mut inner = self.lock();
        for hash in hashes {
            self.release_hash_locked(&mut inner, hash);
        }
    }
}

fn hash_of(bytes: &[u8]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

/// 每个回退字体仅在首次取得有效样本时记录，空白段不占用后续机会。
fn first_fallback_samples(
    recorded: &mut HashSet<FontId>,
    text: &str,
    shaped: &gpui::ShapedRun,
) -> Option<Vec<(char, u16)>> {
    if recorded.contains(&shaped.font_id) {
        return None;
    }
    let mut samples = Vec::new();
    for g in &shaped.glyphs {
        let Ok(gid) = u16::try_from(g.id.0) else {
            continue;
        };
        if gid == 0 {
            continue;
        }
        let Some(ch) = text.get(g.index..).and_then(|s| s.chars().next()) else {
            continue;
        };
        if ch.is_whitespace() || samples.iter().any(|&(seen, _)| seen == ch) {
            continue;
        }
        samples.push((ch, gid));
        if samples.len() >= 4 {
            break;
        }
    }
    if samples.is_empty() {
        return None;
    }
    recorded.insert(shaped.font_id);
    Some(samples)
}

fn line_gap_em(family: &str) -> f32 {
    let lower = family.to_lowercase();
    LINE_GAPS
        .iter()
        .find(|(name, _)| *name == lower)
        .map_or(0., |(_, gap)| *gap)
}

/// The font that stands for a stack, without fallbacks: its first font, or the system's default
/// at the request's weight and slant when it has none. Fallbacks are attached lazily on the first
/// shaped run that misses the primary face so GPUI's platform text system does not build
/// multi-family fallback tables for faces that never need them. The first font is the first that
/// draws a space when a font of the stack draws only some characters: the one whose ascent and
/// descent the line takes (CSS's "first available font").
fn primary_font(stack: &[Candidate], request: FontRequest) -> Font {
    let first = if stack.iter().any(|font| !font.range.is_empty()) {
        stack.iter().find(|font| font.covers(' ')).or(stack.first())
    } else {
        stack.first()
    };
    match first {
        Some(first) => first.font(&[]),
        None => default_font(request),
    }
}

/// The system's default font at the request's weight, slant, and language features.
fn default_font(request: FontRequest) -> Font {
    let base = Font::default();
    Font {
        weight: FontWeight(request.weight),
        style: if request.slanted() {
            FontStyle::Italic
        } else {
            base.style
        },
        features: lang_features(request.lang),
        ..base
    }
}

/// `text` shaped in a stack some of whose fonts draw only some characters: each character in the
/// first font of the stack that draws it, each font falling back on the installed families after
/// it for the glyphs it lacks, and a character none draws in the system's default.
fn shape_ranged(
    shaper: &mut WindowTextSystem,
    text: &str,
    size: f32,
    stack: &[Candidate],
    request: FontRequest,
) -> Arc<gpui::LineLayout> {
    let font_at = |at: Option<usize>| match at {
        Some(at) => {
            let fallbacks: Vec<String> = stack[at + 1..]
                .iter()
                .filter(|font| font.range.is_empty())
                .map(|font| font.family.clone())
                .collect();
            stack[at].font(&fallbacks)
        }
        None => default_font(request),
    };
    let mut runs: Vec<TextRun> = Vec::new();
    let mut current: Option<(Option<usize>, usize)> = None;
    for (byte, c) in text.char_indices() {
        let pick = stack.iter().position(|font| font.covers(c));
        match current {
            Some((font, _)) if font == pick => {}
            Some((font, start)) => {
                runs.push(text_run(byte - start, font_at(font)));
                current = Some((pick, byte));
            }
            None => current = Some((pick, byte)),
        }
    }
    if let Some((font, start)) = current {
        runs.push(text_run(text.len() - start, font_at(font)));
    }
    shaper.layout_line(text, px(size), &runs, None)
}

fn text_run(len: usize, font: Font) -> TextRun {
    TextRun {
        len,
        font,
        color: Hsla::default(),
        background_color: None,
        underline: None,
        strikethrough: None,
    }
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
    let run = text_run(text.len(), font);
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
            resolved.ranged.clone(),
        )
    });
    if let Some((.., Some((stack, request)))) = &entry {
        return shape_ranged(&mut inner.shaper, text, size, stack, *request);
    }
    let Some((primary_id, existing_fb, base, has_fallbacks, _)) = entry else {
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

    fn resolve(&self, families: &[String], request: FontRequest) -> FontKey {
        crate::hooks::mark_text_trace(crate::hooks::TextTrace::FirstResolve);
        let lookup = ResolveLookup {
            families,
            request: request.bits(),
        };
        let mut page = self.page();
        let generation = self.core.generation.load(Ordering::Acquire);
        if page.generation == generation
            && let Some(key) = page.resolved.get(&lookup as &dyn ResolveKeyRef)
        {
            return *key;
        }
        let mut inner = self.lock();
        let generation = self.core.generation.load(Ordering::Acquire);
        if page.generation != generation {
            page.resolved.clear();
            page.generation = generation;
        }
        if let Some(key) = page.resolved.get(&lookup as &dyn ResolveKeyRef) {
            return *key;
        }
        let mut stack = self.candidates(&page, &mut inner, families, request);
        if stack.is_empty() {
            // The system's default font, which differs by the weight and slant asked for.
            stack.push(Candidate {
                family: String::new(),
                weight: request.weight.to_bits(),
                italic: request.slanted(),
                lang: request.lang,
                range: Vec::new(),
            });
        }
        let key = match inner.resolved.get(&stack) {
            Some(key) => *key,
            None => {
                let named: &[Candidate] = if stack[0].family.is_empty() {
                    &[]
                } else {
                    &stack
                };
                let base = primary_font(named, request);
                let primary_id = self.core.system.resolve_font(&base);
                let key = alloc_font_key(&mut inner.primary_variants, primary_id);
                let ranged = named.iter().any(|font| !font.range.is_empty());
                let fallbacks = named
                    .iter()
                    .skip(1)
                    .map(|font| font.family.clone())
                    .collect();
                inner.fonts.insert(
                    key,
                    ResolvedFont {
                        primary_id,
                        base,
                        lang: request.lang,
                        fallbacks,
                        with_fallbacks: None,
                        ranged: ranged.then(|| (Arc::from(named), request)),
                        fallbacks_id: None,
                    },
                );
                inner.resolved.insert(stack, key);
                key
            }
        };
        page.resolved.insert(
            ResolveKey {
                families: families.to_vec(),
                request: request.bits(),
            },
            key,
        );
        crate::hooks::mark_text_trace(crate::hooks::TextTrace::ResolveDone);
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
            let target = KEPT_METRICS / 4 * 3;
            while inner.metrics.len() > target {
                let Some(old) = inner.metrics_order.pop_front() else {
                    inner.metrics.clear();
                    break;
                };
                inner.metrics.remove(&old);
            }
        }
        if inner.metrics.insert(at, metrics).is_none() {
            inner.metrics_order.push_back(at);
        }
        crate::hooks::mark_text_trace(crate::hooks::TextTrace::MetricsDone);
        metrics
    }

    #[allow(clippy::too_many_lines)]
    fn shape(&self, text: &str, font: FontKey, size: f32) -> Arc<ShapedRun> {
        let mut inner = self.lock();
        let at = (font, size.to_bits());
        if let Some(run) = inner.runs.get(&at).and_then(|runs| runs.get(text)) {
            return Arc::clone(run);
        }
        crate::hooks::mark_text_trace(crate::hooks::TextTrace::ShapeStart);
        let layout = shape_line(&mut inner, &self.core.system, text, font, size);
        let (own_ids, lang) = inner
            .fonts
            .get(&font)
            .map(|r| (Some((r.primary_id, r.fallbacks_id)), r.lang))
            .unwrap_or((None, [0; 4]));
        let mut glyphs: Vec<PlacedGlyph> = layout
            .runs
            .iter()
            .flat_map(|shaped| {
                // A run in the page's own face is drawn with the key it resolved to; only a
                // fallback face gets a key of its own.
                let is_own = own_ids.is_some_and(|(primary, with_fb)| {
                    shaped.font_id == primary || Some(shaped.font_id) == with_fb
                });
                let drawn = if is_own {
                    font
                } else {
                    if let Some(samples) =
                        first_fallback_samples(&mut inner.recorded_fallbacks, text, shaped)
                    {
                        // 只在实际登记时复制回退链，不为普通文字或已知回退字体分配。
                        let (weight, style, fallbacks) = inner
                            .fonts
                            .get(&font)
                            .map(|r| (r.base.weight.0, r.base.style, r.fallbacks.clone()))
                            .unwrap_or((400., FontStyle::Normal, Vec::new()));
                        crate::glyph_raster::register_fallback_hint(
                            shaped.font_id,
                            crate::glyph_raster::FallbackFontHint {
                                weight,
                                style,
                                fallbacks,
                                samples,
                            },
                        );
                    }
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
        let mut width = f32::from(layout.width);
        if lang != [0; 4] {
            let mut delta = 0.;
            for run in glyphs.chunk_by_mut(|before, after| before.font == after.font) {
                // 纯表情段无需本地化。组合表情的字形和单码点不对应，反查回退字体
                // 可能遍历整个系统字体集。仍需保留前面字形引起的横向偏移。
                let table = run
                    .iter()
                    .find(|glyph| !glyph.is_emoji)
                    .and_then(|glyph| self.glyph_table(&mut inner, Self::font_id(glyph.font)))
                    .filter(|table| table.has_localization(lang));
                if table.is_none() && delta == 0. {
                    continue;
                }
                for glyph in run {
                    glyph.x += delta;
                    if !glyph.is_emoji
                        && let Some((alternate, advance_delta)) =
                            table.and_then(|table| table.localized_glyph(glyph.id, lang, size))
                    {
                        glyph.id = alternate;
                        delta += advance_delta;
                    }
                }
            }
            width += delta;
        }
        let glyphs = verve_layout::GlyphBuf::from_placed(&glyphs);
        let cost = weight_of(text, glyphs.byte_size());
        let shaped = Arc::new(ShapedRun {
            font,
            size,
            glyphs,
            width,
        });
        inner.shaped_bytes += cost;
        if inner.run_bytes + cost >= RUNS_BUDGET {
            let target = (RUNS_BUDGET / 4 * 3).saturating_sub(cost);
            while inner.run_bytes > target {
                let Some((old_at, old_text, old_cost)) = inner.run_order.pop_front() else {
                    inner.runs.clear();
                    inner.run_bytes = 0;
                    break;
                };
                let removed = if let Some(bucket) = inner.runs.get_mut(&old_at)
                    && bucket.remove(&old_text).is_some()
                {
                    Some(bucket.is_empty())
                } else {
                    None
                };
                if let Some(empty) = removed {
                    inner.run_bytes = inner.run_bytes.saturating_sub(old_cost);
                    if empty {
                        inner.runs.remove(&old_at);
                    }
                }
            }
        }
        let owned_text = text.to_owned();
        if inner
            .runs
            .entry(at)
            .or_default()
            .insert(owned_text.clone(), Arc::clone(&shaped))
            .is_none()
        {
            inner.run_bytes += cost;
            inner.run_order.push_back((at, owned_text, cost));
        }
        crate::hooks::mark_text_trace(crate::hooks::TextTrace::FirstShaped);
        shaped
    }

    fn vertical_forms(&self, glyphs: &GlyphBuf) -> Option<Arc<GlyphBuf>> {
        let mut inner = self.lock();
        let mut replaced = None;
        for (index, glyph) in glyphs.iter().enumerate() {
            if !glyph.is_emoji
                && let Some(table) = self.glyph_table(&mut inner, Self::font_id(glyph.font))
                && let Some(alternate) = table.vertical_glyph(glyph.id)
            {
                let placed = replaced.get_or_insert_with(|| glyphs.iter().collect::<Vec<_>>());
                placed[index].id = alternate;
            }
        }
        replaced.map(|placed| GlyphBuf::from_placed(&placed))
    }

    fn glyph_halt(
        &self,
        _font: FontKey,
        glyph_font: FontKey,
        glyph_id: u32,
        size: f32,
        vertical: bool,
    ) -> Option<GlyphHalt> {
        let gid = u16::try_from(glyph_id).ok()?;
        self.glyph_table(&mut self.lock(), Self::font_id(glyph_font))?
            .query(gid, size, vertical)
    }

    fn finish_layout(&self) {
        crate::hooks::mark_text_trace(crate::hooks::TextTrace::LayoutFinished);
        let mut inner = self.lock();
        inner.shaper.finish_frame();
        inner.shaped_bytes = 0;
    }

    fn add_face(&self, family: &str, face: &FaceDescriptors, bytes: Arc<[u8]>) -> bool {
        self.register(family, face, &bytes)
    }
}

fn evict_unloaded_font_caches(inner: &mut Inner, family: &str, removed_ids: &[FontId]) {
    let removed_set: HashSet<FontId> = removed_ids.iter().copied().collect();
    let dead_keys: HashSet<FontKey> = inner
        .fonts
        .iter()
        .filter_map(|(&key, resolved)| {
            let uses_removed_id = removed_set.contains(&resolved.primary_id)
                || resolved
                    .fallbacks_id
                    .is_some_and(|id| removed_set.contains(&id));
            let uses_removed_family = resolved.base.family.eq_ignore_ascii_case(family)
                || resolved
                    .fallbacks
                    .iter()
                    .any(|fb| fb.eq_ignore_ascii_case(family))
                || resolved.ranged.as_ref().is_some_and(|(stack, _)| {
                    stack
                        .iter()
                        .any(|cand| cand.family.eq_ignore_ascii_case(family))
                });
            (uses_removed_id || uses_removed_family).then_some(key)
        })
        .collect();

    inner.resolved.retain(|stack, key| {
        !dead_keys.contains(key)
            && !stack
                .iter()
                .any(|cand| cand.family.eq_ignore_ascii_case(family))
    });
    if !dead_keys.is_empty() {
        inner.fonts.retain(|key, _| !dead_keys.contains(key));
        inner.metrics.retain(|(key, _), _| !dead_keys.contains(key));
        inner
            .metrics_order
            .retain(|(key, _)| !dead_keys.contains(key));
        inner.runs.retain(|(key, _), _| !dead_keys.contains(key));
        inner.run_order.retain(|((key, _), _, cost)| {
            if dead_keys.contains(key) {
                inner.run_bytes = inner.run_bytes.saturating_sub(*cost);
                false
            } else {
                true
            }
        });
    }
    if !removed_ids.is_empty() {
        for id in removed_ids {
            inner.primary_variants.remove(id);
            inner.recorded_fallbacks.remove(id);
            inner.halt_by_id.remove(id);
        }
        crate::glyph_raster::unregister_fallback_hints(removed_ids);
    }
}

#[cfg(test)]
#[path = "text_measurer_tests.rs"]
mod tests;

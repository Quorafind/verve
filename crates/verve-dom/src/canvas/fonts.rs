//! Canvas text's fonts: the system's, discovered on first use, and the page's `@font-face`s.
//!
//! `fillText` and `measureText` are synchronous and answer in pixels before they return, so they
//! cannot wait on a text system that lives on the drawing thread. This is the renderer's own
//! stack, kept behind [`Measurer`](crate::canvas::text::Measurer) so P30 can swap the advances for the
//! layout engine's without touching the drawing commands.

use std::cell::RefCell;
use std::collections::HashMap;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

use fontdb::{Database, Family, ID, Query, Stretch, Style, Weight};

/// Maximum system font binaries cached per document `FontStack` so repeated `fillText` /
/// `measureText` calls avoid re-reading multi-megabyte font files from disk while bounding memory.
const MAX_CACHED_FACES: usize = 16;

/// Maximum `(FaceId, char) -> bool` coverage entries cached per document `FontStack`.
const MAX_CACHED_COVERAGE: usize = 4096;

/// Generic family → the concrete families it names on this platform. A system with none of them
/// falls through to whatever the font database answers, so the last entry is the assumed default.
#[cfg(windows)]
pub fn generic_families(generic: &str) -> &'static [&'static str] {
    match generic {
        "serif" | "ui-serif" => &["Times New Roman", "Georgia", "Cambria"],
        "sans-serif" | "system-ui" | "ui-sans-serif" => &["Segoe UI", "Arial", "Tahoma"],
        "monospace" | "ui-monospace" => &["Consolas", "Courier New", "Lucida Console"],
        "cursive" => &["Comic Sans MS", "Segoe Script"],
        "fantasy" => &["Impact", "Gabriola"],
        _ => &[],
    }
}

#[cfg(target_os = "macos")]
pub fn generic_families(generic: &str) -> &'static [&'static str] {
    match generic {
        "serif" | "ui-serif" => &["Times New Roman", "Georgia", "Times"],
        "sans-serif" | "system-ui" | "ui-sans-serif" => &["Helvetica", "Helvetica Neue", "Arial"],
        "monospace" | "ui-monospace" => &["Menlo", "Monaco", "Courier New"],
        "cursive" => &["Apple Chancery"],
        "fantasy" => &["Papyrus"],
        _ => &[],
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
pub fn generic_families(generic: &str) -> &'static [&'static str] {
    match generic {
        "serif" | "ui-serif" => &["DejaVu Serif", "Liberation Serif", "Times New Roman"],
        "sans-serif" | "system-ui" | "ui-sans-serif" => {
            &["DejaVu Sans", "Liberation Sans", "Noto Sans", "Arial"]
        }
        "monospace" | "ui-monospace" => &["DejaVu Sans Mono", "Liberation Mono", "Courier New"],
        "cursive" => &["DejaVu Serif"],
        "fantasy" => &["DejaVu Serif"],
        _ => &[],
    }
}

/// A `@font-face` rule's descriptors: which of a family's faces a weight and style pick. P22
/// fills these from the cascade.
#[derive(Clone, Default)]
pub struct FontFaceRule {
    pub weight: u16,
    pub italic: bool,
}

/// Identifies a resolved face, distinguishing document-local `@font-face` databases from the
/// shared process-wide system font database so registering web fonts never clones system fonts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FaceId {
    web: bool,
    id: ID,
}

type CachedFaceBytes = Option<(Arc<[u8]>, u32)>;

/// The system's fonts, scanned once for the whole process, and the faces the page added.
pub struct FontStack {
    db: Arc<Database>,
    /// Separate lightweight database holding only this document's `@font-face` faces.
    web_db: Option<Database>,
    web: HashMap<String, Vec<WebFace>>,
    /// `@font-face` entries queued before the system font database is first needed.
    pending_web: Vec<PendingWebFont>,
    /// Whether the process-wide system font database (and any queued web fonts) has been loaded.
    system_loaded: bool,
    /// Per-document cache of `(family_name, weight, italic) -> fontdb::ID` for system fonts.
    query_cache: RefCell<HashMap<(String, u16, bool), Option<ID>>>,
    /// Per-document cache of `(weight, italic) -> fallback SansSerif / first system face`.
    fallback_cache: RefCell<HashMap<(u16, bool), Option<ID>>>,
    /// Per-document cache of system font binaries (`(bytes, face_index)`), bounded by [`MAX_CACHED_FACES`].
    face_bytes: RefCell<HashMap<ID, CachedFaceBytes>>,
    /// Per-document cache of `(FaceId, char) -> covered`, bounded by [`MAX_CACHED_COVERAGE`].
    coverage_cache: RefCell<HashMap<(FaceId, char), bool>>,
}

struct PendingWebFont {
    family: String,
    descriptors: FontFaceRule,
    bytes: Arc<[u8]>,
}

struct WebFace {
    id: ID,
    weight: u16,
    italic: bool,
}

/// Scanned at most once per process: a renderer per window would otherwise pay for it each time.
static SYSTEM: OnceLock<Arc<Database>> = OnceLock::new();
#[cfg(not(target_arch = "wasm32"))]
static PREWARM_STARTED: AtomicBool = AtomicBool::new(false);

/// Seeds the process-wide system `fontdb::Database` from in-memory font binaries before its first
/// use (for environments without OS system fonts such as `wasm32`).
pub fn init_bundled_font_database(fonts: &[&[u8]]) {
    let _ = SYSTEM.get_or_init(|| {
        let mut db = Database::new();
        for bytes in fonts {
            db.load_font_data((*bytes).to_vec());
        }
        db.set_sans_serif_family("IBM Plex Sans");
        db.set_serif_family("Newsreader");
        db.set_monospace_family("IBM Plex Mono");
        Arc::new(db)
    });
}

/// Returns the process-wide system `fontdb::Database`, scanning system fonts at most once.
pub fn system_font_database() -> Arc<Database> {
    Arc::clone(SYSTEM.get_or_init(|| {
        #[cfg(not(target_arch = "wasm32"))]
        let mut db = Database::new();
        #[cfg(target_arch = "wasm32")]
        let db = Database::new();
        #[cfg(not(target_arch = "wasm32"))]
        db.load_system_fonts();
        Arc::new(db)
    }))
}

/// Starts scanning the process-wide system font database on a short-lived background thread so
/// the first Canvas `fillText` / `measureText` call does not block the page thread.
///
/// Pure CPU/font-metadata scan (zero GPU memory).
pub fn prewarm_system_font_database() {
    #[cfg(target_arch = "wasm32")]
    {
        return;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if SYSTEM.get().is_some() || PREWARM_STARTED.swap(true, Ordering::AcqRel) {
            return;
        }
        if std::thread::Builder::new()
            .name("canvas-font-prewarm".into())
            .spawn(|| {
                let _ = system_font_database();
            })
            .is_err()
        {
            PREWARM_STARTED.store(false, Ordering::Release);
        }
    }
}

/// The bytes of a web font, kept as they came so `fontdb` may hand them out unchanged.
struct SharedBytes(Arc<[u8]>);

impl AsRef<[u8]> for SharedBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl FontStack {
    /// A stack that has discovered nothing yet: the system's fonts are read when text is first
    /// measured or drawn, not when a document is made.
    pub fn system() -> Self {
        Self {
            db: Arc::new(Database::new()),
            web_db: None,
            web: HashMap::new(),
            pending_web: Vec::new(),
            system_loaded: false,
            query_cache: RefCell::new(HashMap::new()),
            fallback_cache: RefCell::new(HashMap::new()),
            face_bytes: RefCell::new(HashMap::new()),
            coverage_cache: RefCell::new(HashMap::new()),
        }
    }

    /// Whether the system font database has been scanned for this stack.
    #[cfg(test)]
    pub(crate) fn is_warm(&self) -> bool {
        self.system_loaded
    }

    /// Finds the system's fonts if they have not been found, then registers any queued `@font-face`s.
    pub(crate) fn warm(&mut self) {
        if !self.system_loaded {
            self.db = system_font_database();
            self.system_loaded = true;
            self.query_cache.borrow_mut().clear();
            self.fallback_cache.borrow_mut().clear();
            self.face_bytes.borrow_mut().clear();
            self.coverage_cache.borrow_mut().clear();
            for face in std::mem::take(&mut self.pending_web) {
                self.load_web_font(&face.family, &face.descriptors, face.bytes);
            }
        }
    }

    /// Adds an `@font-face`'s bytes under the family the rule names — the font's own name may
    /// differ from the one the page declared. Deferred until canvas text is first measured or drawn.
    pub fn add_web_font(&mut self, family: &str, descriptors: &FontFaceRule, bytes: Arc<[u8]>) {
        if !self.system_loaded {
            self.pending_web.push(PendingWebFont {
                family: family.to_owned(),
                descriptors: descriptors.clone(),
                bytes,
            });
            return;
        }
        self.load_web_font(family, descriptors, bytes);
    }

    fn load_web_font(&mut self, family: &str, descriptors: &FontFaceRule, bytes: Arc<[u8]>) {
        // Store page-local `@font-face` fonts in a small private database so the shared process
        // system database is never deep-cloned via `Arc::make_mut`.
        let source = fontdb::Source::Binary(Arc::new(SharedBytes(bytes)));
        let ids = self
            .web_db
            .get_or_insert_with(Database::new)
            .load_font_source(source);
        for id in ids {
            self.web
                .entry(family.to_owned())
                .or_default()
                .push(WebFace {
                    id,
                    weight: descriptors.weight,
                    italic: descriptors.italic,
                });
        }
    }

    /// Resolves the deduplicated ordered list of candidate faces for `(families, weight, italic)`
    /// plus the fallback face used when no candidate covers a character.
    pub(crate) fn candidate_faces(
        &self,
        families: &[&str],
        weight: u16,
        italic: bool,
    ) -> (Vec<FaceId>, Option<FaceId>) {
        let mut candidates: Vec<FaceId> = Vec::with_capacity(families.len() * 2 + 2);
        let mut push_unique = |face: FaceId| {
            if !candidates.contains(&face) {
                candidates.push(face);
            }
        };
        for family in families {
            if let Some(faces) = self.web.get(*family)
                && let Some(id) = pick_web(faces, weight, italic)
            {
                push_unique(FaceId { web: true, id });
            }
            for name in std::iter::once(*family).chain(generic_families(family).iter().copied()) {
                if let Some(id) = self.matching_named_cached(name, weight, italic) {
                    push_unique(FaceId { web: false, id });
                }
            }
        }
        let fallback = self
            .fallback_face_cached(weight, italic)
            .map(|id| FaceId { web: false, id });
        (candidates, fallback)
    }

    /// Pre-warms `coverage_cache` for `(face, chars)` by parsing the face's `cmap` at most once
    /// for the entire batch of uncached characters.
    pub(crate) fn ensure_coverage_batch(&self, face: FaceId, chars: &[char]) {
        let missing: Vec<char> = {
            let cache = self.coverage_cache.borrow();
            chars
                .iter()
                .copied()
                .filter(|&ch| !cache.contains_key(&(face, ch)))
                .collect()
        };
        if missing.is_empty() {
            return;
        }
        let results = self
            .with_face(face, |data, index| {
                let parsed = rustybuzz::ttf_parser::Face::parse(data, index).ok();
                missing
                    .iter()
                    .map(|&ch| {
                        let covered = parsed.as_ref().and_then(|f| f.glyph_index(ch)).is_some();
                        (ch, covered)
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(|| missing.iter().map(|&ch| (ch, false)).collect());
        let mut cache = self.coverage_cache.borrow_mut();
        if cache.len() + results.len() > MAX_CACHED_COVERAGE {
            cache.clear();
        }
        for (ch, covered) in results {
            cache.insert((face, ch), covered);
        }
    }

    /// The face that draws `ch` for a family list, the way CSS picks one: the first family that
    /// has the character, a generic family's concrete names, then the default.
    pub fn resolve(
        &self,
        families: &[&str],
        weight: u16,
        italic: bool,
        ch: char,
    ) -> Option<FaceId> {
        let (candidates, fallback) = self.candidate_faces(families, weight, italic);
        for face in candidates {
            if self.covers(face, ch) {
                return Some(face);
            }
        }
        fallback
    }

    /// Cached lookup for a concrete family name against the system font database.
    fn matching_named_cached(&self, name: &str, weight: u16, italic: bool) -> Option<ID> {
        {
            let cache = self.query_cache.borrow();
            // Fast lookup without allocating a String when we scan small caches or find hit.
            if let Some((_, &id)) = cache
                .iter()
                .find(|((k, w, it), _)| *w == weight && *it == italic && k == name)
            {
                return id;
            }
        }
        let found = self.matching(Family::Name(name), weight, italic);
        let mut cache = self.query_cache.borrow_mut();
        if cache.len() >= 256 {
            cache.clear();
        }
        cache.insert((name.to_owned(), weight, italic), found);
        found
    }

    /// Cached fallback (`SansSerif` or first face) lookup against the system font database.
    fn fallback_face_cached(&self, weight: u16, italic: bool) -> Option<ID> {
        if let Some(&cached) = self.fallback_cache.borrow().get(&(weight, italic)) {
            return cached;
        }
        let found = self
            .matching(Family::SansSerif, weight, italic)
            .or_else(|| self.first_face());
        self.fallback_cache
            .borrow_mut()
            .insert((weight, italic), found);
        found
    }

    /// The face of `family` nearest the weight and style asked for.
    fn matching(&self, family: Family<'_>, weight: u16, italic: bool) -> Option<ID> {
        self.db.query(&Query {
            families: &[family],
            weight: Weight(weight),
            stretch: Stretch::Normal,
            style: if italic { Style::Italic } else { Style::Normal },
        })
    }

    fn database_of(&self, face: FaceId) -> Option<&Database> {
        if face.web {
            self.web_db.as_ref()
        } else {
            Some(&self.db)
        }
    }

    /// Whether the face has a glyph for `ch`: the whole of per-character fallback.
    pub(crate) fn covers(&self, face: FaceId, ch: char) -> bool {
        if let Some(&cached) = self.coverage_cache.borrow().get(&(face, ch)) {
            return cached;
        }
        let covered = self
            .with_face(face, |data, index| {
                rustybuzz::ttf_parser::Face::parse(data, index)
                    .ok()
                    .and_then(|parsed| parsed.glyph_index(ch))
                    .is_some()
            })
            .unwrap_or(false);
        let mut cache = self.coverage_cache.borrow_mut();
        if cache.len() >= MAX_CACHED_COVERAGE {
            cache.clear();
        }
        cache.insert((face, ch), covered);
        covered
    }

    /// The face's data, for shaping: `(bytes, index)`.
    ///
    /// System fonts loaded from disk are cached in memory per-document (up to [`MAX_CACHED_FACES`])
    /// so repeated `covers` / `shape` / `face_metrics` / `outline_run` calls do zero file I/O.
    pub(crate) fn with_face<R>(&self, face: FaceId, f: impl FnOnce(&[u8], u32) -> R) -> Option<R> {
        if face.web {
            return self.database_of(face)?.with_face_data(face.id, f);
        }
        if let Some(cached) = self.face_bytes.borrow().get(&face.id).cloned() {
            return cached.map(|(bytes, index)| f(&bytes, index));
        }
        let loaded = self
            .db
            .with_face_data(face.id, |data, index| (Arc::<[u8]>::from(data), index));
        if let Some((ref bytes, index)) = loaded {
            let mut cache = self.face_bytes.borrow_mut();
            if cache.len() < MAX_CACHED_FACES {
                cache.insert(face.id, Some((Arc::clone(bytes), index)));
            }
            return Some(f(bytes, index));
        }
        let mut cache = self.face_bytes.borrow_mut();
        if cache.len() < MAX_CACHED_FACES {
            cache.insert(face.id, None);
        }
        None
    }

    fn first_face(&self) -> Option<ID> {
        self.db.faces().next().map(|face| face.id)
    }
}

fn pick_web(faces: &[WebFace], weight: u16, italic: bool) -> Option<ID> {
    faces
        .iter()
        .filter(|face| face.italic == italic)
        .min_by_key(|face| (i32::from(face.weight) - i32::from(weight)).unsigned_abs())
        .or_else(|| faces.first())
        .map(|face| face.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_generic_family_names_a_concrete_one() {
        assert!(!generic_families("sans-serif").is_empty());
        assert!(generic_families("no-such-family").is_empty());
    }

    #[test]
    fn add_web_font_stays_cold_until_warmed() {
        let mut stack = FontStack::system();
        assert!(!stack.is_warm());
        stack.add_web_font(
            "DeferredFace",
            &FontFaceRule {
                weight: 400,
                italic: false,
            },
            Arc::from(&b""[..]),
        );
        assert!(
            !stack.is_warm(),
            "adding @font-face must not scan system fonts eagerly"
        );
        assert_eq!(stack.pending_web.len(), 1);
        stack.warm();
        assert!(stack.is_warm());
        assert!(stack.pending_web.is_empty());
        assert!(
            Arc::ptr_eq(&stack.db, &system_font_database()),
            "adding @font-face must keep sharing the process-wide system font database without cloning it"
        );
    }

    #[test]
    fn cached_resolution_and_face_bytes_match_uncached_behavior() {
        let mut stack = FontStack::system();
        stack.warm();
        let families = ["sans-serif", "serif"];
        let (candidates, fallback) = stack.candidate_faces(&families, 400, false);
        assert!(!candidates.is_empty() || fallback.is_some());
        if let Some(&first) = candidates.first() {
            stack.ensure_coverage_batch(first, &['A', 'b', '0']);
            let c1 = stack.covers(first, 'A');
            let c2 = stack.covers(first, 'A');
            assert_eq!(c1, c2);
            let len1 = stack.with_face(first, |data, _| data.len());
            let len2 = stack.with_face(first, |data, _| data.len());
            assert!(len1.is_some());
            assert_eq!(len1, len2);
            assert!(
                stack.face_bytes.borrow().contains_key(&first.id),
                "system face bytes should be cached per-document after first load"
            );
        }
    }
}

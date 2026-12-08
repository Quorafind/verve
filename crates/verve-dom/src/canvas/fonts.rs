//! Canvas text's fonts: the system's, discovered on first use, and the page's `@font-face`s.
//!
//! `fillText` and `measureText` are synchronous and answer in pixels before they return, so they
//! cannot wait on a text system that lives on the drawing thread. This is the renderer's own
//! stack, kept behind [`Measurer`](crate::canvas::text::Measurer) so P30 can swap the advances for the
//! layout engine's without touching the drawing commands.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use fontdb::{Database, Family, ID, Query, Stretch, Style, Weight};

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

/// Returns the process-wide system `fontdb::Database`, scanning system fonts at most once.
pub fn system_font_database() -> Arc<Database> {
    Arc::clone(SYSTEM.get_or_init(|| {
        let mut db = Database::new();
        db.load_system_fonts();
        Arc::new(db)
    }))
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

    /// The face that draws `ch` for a family list, the way CSS picks one: the first family that
    /// has the character, a generic family's concrete names, then the default.
    pub fn resolve(
        &self,
        families: &[&str],
        weight: u16,
        italic: bool,
        ch: char,
    ) -> Option<FaceId> {
        for family in families {
            if let Some(faces) = self.web.get(*family) {
                let picked = pick_web(faces, weight, italic).map(|id| FaceId { web: true, id });
                if picked.is_some_and(|face| self.covers(face, ch)) {
                    return picked;
                }
            }
            for name in std::iter::once(*family).chain(generic_families(family).iter().copied()) {
                let found = self
                    .matching(Family::Name(name), weight, italic)
                    .map(|id| FaceId { web: false, id });
                if let Some(face) = found.filter(|face| self.covers(*face, ch)) {
                    return Some(face);
                }
            }
        }
        self.matching(Family::SansSerif, weight, italic)
            .or_else(|| self.first_face())
            .map(|id| FaceId { web: false, id })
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
        self.database_of(face)
            .and_then(|db| {
                db.with_face_data(face.id, |data, index| {
                    rustybuzz::ttf_parser::Face::parse(data, index)
                        .ok()
                        .and_then(|parsed| parsed.glyph_index(ch))
                        .is_some()
                })
            })
            .unwrap_or(false)
    }

    /// The face's data, for shaping: `(bytes, index)`.
    pub(crate) fn with_face<R>(&self, face: FaceId, f: impl FnOnce(&[u8], u32) -> R) -> Option<R> {
        self.database_of(face)?.with_face_data(face.id, f)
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
}

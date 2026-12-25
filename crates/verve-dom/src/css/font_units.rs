//! The units that are a measure of a font (CSS Values 4 §6.1.1): `ex`, `ch`, `cap` and `ic`, and
//! `rex`, `rch`, `rcap` and `ric` of the root element's. What a font measures is the drawer's to
//! say ([`crate::Document::set_font_unit_provider`]); it is asked only for a value that has such a
//! unit in it.

use std::cell::RefCell;
use std::rc::Rc;

use super::style::Style;
use crate::fxhash::FxHashMap;
use crate::window_state::{Slant, stretch_percent};

/// A font as an element asks for it.
#[derive(Clone, Debug, PartialEq)]
pub struct FontQuery<'a> {
    /// The `font-family` list, as it is written.
    pub families: &'a str,
    pub weight: f32,
    pub slant: Slant,
    /// The width, in percent of normal.
    pub stretch: f32,
    /// The size in pixels.
    pub size: f32,
}

/// What the units of one font at one size come to, in pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FontUnits {
    /// The x-height.
    pub ex: f32,
    /// The advance of `0`.
    pub ch: f32,
    /// The height of a capital.
    pub cap: f32,
    /// The advance of `水`.
    pub ic: f32,
}

impl FontUnits {
    /// What is assumed of a font of `size` that nobody has measured: the spec's own fallbacks,
    /// and seven tenths of an em for a capital.
    pub fn of_size(size: f32) -> Self {
        Self {
            ex: size * 0.5,
            ch: size * 0.5,
            cap: size * 0.7,
            ic: size,
        }
    }
}

/// Measures a font: see [`crate::Document::set_font_unit_provider`].
pub type FontUnitProvider = Box<dyn Fn(&FontQuery<'_>) -> FontUnits>;

/// The families, the slant as it is written, and the bits of the weight, the width and the size.
type FontKey = (String, String, [u32; 3]);

/// What the fonts of a document's elements measure, each asked of the provider once.
#[derive(Default)]
pub(crate) struct FontTable {
    provider: Option<FontUnitProvider>,
    known: RefCell<FxHashMap<FontKey, FontUnits>>,
}

/// The table every cascade of one document shares.
pub(crate) type SharedFontTable = Rc<FontTable>;

impl FontTable {
    pub(crate) fn new(provider: Option<FontUnitProvider>) -> Self {
        Self {
            provider,
            known: RefCell::default(),
        }
    }

    /// Forgets what the fonts measured, a new one being there to be found. Answers whether any
    /// value was worked out from it.
    pub(crate) fn forget(&self) -> bool {
        let mut known = self.known.borrow_mut();
        let used = !known.is_empty();
        known.clear();
        used
    }

    /// The units of the font `style` asks for, at `size` pixels.
    pub(super) fn units(&self, style: &Style, size: f32) -> FontUnits {
        let Some(provider) = &self.provider else {
            return FontUnits::of_size(size);
        };
        let text = |property: &str| style.get(property).map_or("", |value| value.trim());
        let weight = match text("font-weight") {
            word if word.eq_ignore_ascii_case("bold") => 700.,
            word => word.parse().unwrap_or(400.),
        };
        let stretch = ["font-stretch", "font-width"]
            .into_iter()
            .find_map(|property| stretch_percent(text(property)))
            .unwrap_or(100.);
        let (families, slant) = (text("font-family"), text("font-style"));
        let key = (
            families.to_owned(),
            slant.to_owned(),
            [weight, stretch, size].map(f32::to_bits),
        );
        if let Some(known) = self.known.borrow().get(&key) {
            return *known;
        }
        let units = provider(&FontQuery {
            families,
            weight,
            slant: Slant::parse(slant),
            stretch,
            size,
        });
        self.known.borrow_mut().insert(key, units);
        units
    }
}

/// Whether `text` has a length in it in a unit that is a measure of a font.
pub(super) fn has_font_unit(text: &str) -> bool {
    let bytes = text.as_bytes();
    let starts = |rest: &[u8], unit: &[u8]| {
        rest.get(..unit.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(unit))
            && !rest.get(unit.len()).is_some_and(u8::is_ascii_alphanumeric)
    };
    (1..bytes.len()).any(|at| {
        if !(bytes[at - 1].is_ascii_digit() || bytes[at - 1] == b'.') {
            return false;
        }
        let rest = &bytes[at..];
        let rest = match rest[0] {
            b'r' | b'R' => &rest[1..],
            _ => rest,
        };
        [&b"ex"[..], b"ch", b"cap", b"ic"]
            .iter()
            .any(|unit| starts(rest, unit))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_font_unit_is_found_where_a_number_has_it() {
        for text in ["2ch", "1.5EX solid", "calc(1rch + 2px)", "0 3cap", "2ric"] {
            assert!(has_font_unit(text), "{text}");
        }
        for text in ["", "ch", "2em", "2rem", "#0cap1", "3chars", "stretch 2px"] {
            assert!(!has_font_unit(text), "{text}");
        }
    }

    #[test]
    fn a_font_is_measured_once_until_it_is_forgotten() {
        let asked = Rc::new(std::cell::Cell::new(0));
        let count = Rc::clone(&asked);
        let table = FontTable::new(Some(Box::new(move |query| {
            count.set(count.get() + 1);
            assert_eq!((query.families, query.weight), ("Mono, serif", 700.));
            FontUnits {
                ch: query.size * 0.6,
                ..FontUnits::of_size(query.size)
            }
        })));
        let mut style = Style::new();
        style.insert("font-family".into(), "Mono, serif".into());
        style.insert("font-weight".into(), "bold".into());
        assert_eq!(table.units(&style, 10.).ch, 6.);
        assert_eq!(table.units(&style, 10.).ch, 6.);
        assert_eq!(asked.get(), 1);
        assert!(table.forget());
        assert!(!table.forget());
        assert_eq!(table.units(&style, 20.).ch, 12.);
        assert_eq!(asked.get(), 2);
    }
}

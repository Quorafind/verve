//! List markers (CSS Lists 3): the `::marker` of a `display: list-item` box.
//!
//! The document gives each list item a `::marker` box whose text is already counted (`1. `, a
//! string type, or what `content` says); a bullet (`disc`, `circle`, `square`) has no text, and is
//! drawn from the type, as Chromium draws it, not set in a font.
//!
//! An `inside` marker is the first inline item of the item's content (see `flow.rs`). An
//! `outside` one is not in the layout at all, as in Chromium it takes no room and moves nothing:
//! the painter puts it at the start edge of the item, on the baseline of the item's first line
//! (see [`Marker`] and `paint.rs`).

use std::sync::Arc;

use verve_dom::css::{ContentItem, PseudoElement, Style};
use verve_dom::{NodeId, Rect, Snapshot};

use crate::display_list::{Border, BorderLine, BoxItem, Fill, PaintItem, Rgba};
use crate::fonts::Platform;
use crate::inline::style::{self, Env};
use crate::inline::vertical;
use crate::measure::ShapedRun;
use crate::tree::Builder;

/// A bullet's shape.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum Symbol {
    Disc,
    Circle,
    Square,
    /// A summary that is closed: a triangle pointing at its text.
    DisclosureClosed,
    /// A summary that is open: a triangle pointing down.
    DisclosureOpen,
}

/// What a marker shows.
pub(crate) enum Look {
    /// Text, as it is set in the marker's font. `derived` is a numbering or string the list's type
    /// made, and not what an author wrote in `content`.
    Text {
        text: String,
        derived: bool,
    },
    Symbol(Symbol),
}

/// A list item's marker as the document describes it.
pub(crate) struct Read {
    pub look: Look,
    /// The style of the `::marker` box.
    pub style: Arc<Style>,
    /// `list-style-position: inside`.
    pub inside: bool,
    /// The item's `direction` is `rtl`.
    pub rtl: bool,
}

/// Formats generated `content` items into text, expanding `open-quote` / `close-quote`
/// against the element's `quotes` property and tracking nesting depth.
pub(crate) fn resolve_content_quotes(
    items: &[ContentItem],
    style: &Style,
    depth: &mut usize,
) -> String {
    let pairs = parse_quotes(style.get("quotes").map(String::as_str));
    let mut text = String::new();
    for item in items {
        match item {
            ContentItem::Text(piece) => text.push_str(piece),
            ContentItem::OpenQuote => {
                if let Some((open, _)) = pairs.get((*depth).min(pairs.len().saturating_sub(1))) {
                    text.push_str(open);
                }
                *depth += 1;
            }
            ContentItem::CloseQuote => {
                *depth = depth.saturating_sub(1);
                if let Some((_, close)) = pairs.get((*depth).min(pairs.len().saturating_sub(1))) {
                    text.push_str(close);
                }
            }
            ContentItem::Image(_) => {}
        }
    }
    text
}

fn parse_quotes(raw: Option<&str>) -> Vec<(String, String)> {
    let default = || {
        vec![
            ("\u{201C}".to_owned(), "\u{201D}".to_owned()),
            ("\u{2018}".to_owned(), "\u{2019}".to_owned()),
        ]
    };
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return default();
    };
    if raw.eq_ignore_ascii_case("none") {
        return Vec::new();
    }
    if raw.eq_ignore_ascii_case("auto") {
        return default();
    }
    let quoted: Vec<String> = verve_dom::css::words(raw)
        .into_iter()
        .filter_map(verve_dom::css::unquote)
        .collect();
    if quoted.len() < 2 {
        return default();
    }
    quoted
        .chunks_exact(2)
        .map(|pair| (pair[0].clone(), pair[1].clone()))
        .collect()
}

/// The marker of the list item `node`, `None` when it has none to show: `list-style-type: none`
/// with no `content`, `content: none`, or text that is empty.
pub(crate) fn read(snapshot: &Snapshot, node: NodeId) -> Option<Read> {
    let pseudo = snapshot.pseudo.get(&(node, PseudoElement::Marker))?;
    let style = &pseudo.style;
    let content = style
        .get("content")
        .map(|content| content.trim().to_ascii_lowercase());
    // `display` does not apply to a `::marker`: `display: none` on it does not hide it.
    if content.as_deref() == Some("none") {
        return None;
    }
    let explicit = !matches!(content.as_deref(), None | Some("" | "normal"));
    let mut quote_depth = 0usize;
    let text = resolve_content_quotes(&pseudo.content, style, &mut quote_depth);
    let look = if !text.is_empty() {
        Look::Text {
            text,
            derived: !explicit,
        }
    } else if explicit {
        return None;
    } else {
        let symbol = match style
            .get("list-style-type")
            .map_or("disc", |kind| kind.trim())
            .to_ascii_lowercase()
            .as_str()
        {
            "disc" | "" => Symbol::Disc,
            "circle" => Symbol::Circle,
            "square" => Symbol::Square,
            "disclosure-closed" => Symbol::DisclosureClosed,
            "disclosure-open" => Symbol::DisclosureOpen,
            _ => return None,
        };
        Look::Symbol(symbol)
    };
    let own = |property: &str| snapshot.style(node, property).map(str::trim);
    Some(Read {
        look,
        style: Arc::clone(style),
        inside: own("list-style-position") == Some("inside"),
        rtl: own("direction").is_some_and(|d| d.eq_ignore_ascii_case("rtl")),
    })
}

/// A bullet to draw, with the geometry Chromium gives it (`ListMarker` and `ListMarkerPainter`,
/// with Electron 39.8.10's pictures of a 14px Arial list to check them against): the dot is a
/// square a third of the ascent across, a little under the middle of the x-height.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct Bullet {
    pub symbol: Symbol,
    /// The ascent of the marker's font.
    pub ascent: f32,
    /// The item is right to left.
    pub rtl: bool,
}

impl Bullet {
    fn ascent_px(&self) -> i32 {
        self.ascent.round() as i32
    }

    /// Two thirds of the ascent, in whole pixels: what every length of a bullet is made from.
    fn third(&self) -> i32 {
        Self::third_of(self.ascent)
    }

    fn third_of(ascent: f32) -> i32 {
        ascent.round() as i32 * 2 / 3
    }

    /// The width and height of the dot.
    pub(crate) fn side(&self) -> f32 {
        ((self.third() + 1) / 2) as f32
    }

    /// How far an `inside` bullet advances the line: Chromium's box for the dot (the dot and two
    /// pixels) less its 1px of negative margin, and the 1em margin after it. It depends on the
    /// font's size, not its ascent (Electron 39.8.10: 14, 17, 18, 19, 22, 24, 27, 32, 43 at
    /// Arial's 10, 12, 13, 14, 16, 18, 20, 24, 32px).
    pub(crate) fn advance(ascent: f32, size: f32) -> f32 {
        ((Self::third_of(ascent) + 1) / 2) as f32 + 1. + size
    }

    /// The left edge of the dot of an `inside` bullet that takes `left..left + width` of a line.
    pub(crate) fn inside_at(&self, left: f32, width: f32) -> f32 {
        if self.rtl {
            left + width - self.side()
        } else {
            left
        }
    }

    /// The left edge of the dot of an `outside` bullet whose item's content is `from..to` across.
    pub(crate) fn outside_at(&self, from: f32, to: f32) -> f32 {
        // Chromium: a margin of -(A * 2 / 3) - 7 - 1, and the dot 1px into its box.
        let gap = (self.third() + 7) as f32;
        if self.rtl {
            to + gap - self.side()
        } else {
            from - gap
        }
    }

    /// The paint items for the dot with its left edge at `x`, on the line whose baseline is `baseline`.
    pub(crate) fn items(&self, node: NodeId, color: Rgba, x: f32, baseline: f32) -> Vec<PaintItem> {
        let ascent = self.ascent_px();
        let top = baseline - ascent as f32 + (3 * (ascent - self.third()) / 2) as f32;
        if matches!(
            self.symbol,
            Symbol::DisclosureClosed | Symbol::DisclosureOpen
        ) {
            return self.triangle(node, color, x, top);
        }
        vec![self.item(node, color, x, top)]
    }

    /// A disclosure triangle, a row of pixels at a time, as Electron 39.8.10 paints one at 13px
    /// Arial (a dot of 4): the closed one is 8 rows of 2, 4, 6, 7, 6, 5, 3 and 1 pixels from the
    /// left edge of the dot, the open one 7 rows of 8, 7, 6, 5, 4, 3 and 1 pixels, each moving one
    /// pixel right every second row, the first row 2 above the dot's top. At other sizes the same
    /// shape is scaled with the dot (not observed there).
    fn triangle(&self, node: NodeId, color: Rgba, x: f32, dot_top: f32) -> Vec<PaintItem> {
        const CLOSED: [(f32, f32); 8] = [
            (0., 2.),
            (0., 4.),
            (0., 6.),
            (0., 7.),
            (0., 6.),
            (0., 5.),
            (0., 3.),
            (0., 1.),
        ];
        const OPEN: [(f32, f32); 7] = [
            (0., 8.),
            (1., 7.),
            (1., 6.),
            (2., 5.),
            (2., 4.),
            (3., 3.),
            (4., 1.),
        ];
        let rows: &[(f32, f32)] = if self.symbol == Symbol::DisclosureClosed {
            &CLOSED
        } else {
            &OPEN
        };
        let scale = self.side() / 4.;
        let count = (rows.len() as f32 * scale).round().max(1.) as usize;
        let top = dot_top - (self.side() / 2.).floor();
        (0..count)
            .map(|row| {
                let (shift, width) = rows[row * rows.len() / count];
                let width = (width * scale).round().max(1.);
                let left = if self.rtl {
                    x + self.side() - (shift * scale).round() - width
                } else {
                    x + (shift * scale).round()
                };
                PaintItem::Box(Box::new(BoxItem {
                    node,
                    bounds: Rect::new(left, top + row as f32, width, 1.),
                    radii: [0.; 4],
                    radii_y: None,
                    background: vec![Fill::Color(color)],
                    background_blend: Vec::new(),
                    border: Border::NONE,
                    shadows: Vec::new(),
                }))
            })
            .collect()
    }

    fn item(&self, node: NodeId, color: Rgba, x: f32, top: f32) -> PaintItem {
        let side = self.side();
        let rect = Rect::new(x, top, side, side);
        match self.symbol {
            Symbol::Circle => PaintItem::Box(Box::new(BoxItem {
                node,
                bounds: Rect::new(x - 0.5, top - 0.5, side + 1., side + 1.),
                radii: [side / 2. + 0.5; 4],
                radii_y: None,
                background: Vec::new(),
                background_blend: Vec::new(),
                border: Border {
                    widths: [1.; 4],
                    colors: [color; 4],
                    styles: [BorderLine::Solid; 4],
                },
                shadows: Vec::new(),
            })),
            symbol => PaintItem::Box(Box::new(BoxItem {
                node,
                bounds: rect,
                radii: [if symbol == Symbol::Disc {
                    side / 2.
                } else {
                    0.
                }; 4],
                radii_y: None,
                background: vec![Fill::Color(color)],
                background_blend: Vec::new(),
                border: Border::NONE,
                shadows: Vec::new(),
            })),
        }
    }
}

/// An `outside` marker, ready to be painted by the box of its item.
pub(crate) struct Marker {
    /// The item.
    pub node: NodeId,
    /// The marker's text shaped; no glyphs for a bullet.
    pub run: Arc<ShapedRun>,
    pub color: Rgba,
    pub bullet: Option<Bullet>,
    /// The item is right to left: the marker is after the content.
    pub rtl: bool,
    /// Where the baseline is below the top of a line of the marker's own, for an item with no
    /// line to stand on.
    pub baseline: f32,
}

impl Builder<'_> {
    /// The `outside` marker of the list item `node`, if it has one to show.
    pub(crate) fn outside_marker(&self, node: NodeId) -> Option<Marker> {
        let read = read(self.snapshot, node).filter(|read| !read.inside)?;
        let measurer = self.measurer.clone();
        let env = Env {
            measurer: &*measurer,
            snapshot: self.snapshot,
            root_font_size: self.root_font_size,
            platform: Platform::current(),
            registry: self.fonts,
        };
        let text = style::read_generated(&env, node, &read.style);
        let metrics = text.metrics;
        let (run, bullet) = match read.look {
            Look::Text {
                text: shown,
                derived,
            } => {
                // A number is written `1. ` and read in the item's direction, where the full stop
                // comes after the number on its left.
                let shown = match shown.strip_suffix(". ") {
                    Some(number) if derived && read.rtl => format!(" .{number}"),
                    _ => shown,
                };
                (measurer.shape(&shown, text.font, text.size), None)
            }
            Look::Symbol(symbol) => (
                Arc::new(ShapedRun {
                    font: text.font,
                    size: text.size,
                    glyphs: crate::measure::GlyphBuf::empty(),
                    width: 0.,
                }),
                Some(Bullet {
                    symbol,
                    ascent: metrics.ascent,
                    rtl: read.rtl,
                }),
            ),
        };
        Some(Marker {
            node,
            run,
            color: text.color,
            bullet,
            rtl: read.rtl,
            baseline: vertical::extents(&text).0,
        })
    }
}

//! Colours as CSS Color 4 and 5 define them, for what the CSSOM shows of them: a value parsed
//! strictly (a colour that is not one is refused, as a browser refuses it), kept in the space it
//! was written in with any channel it left out (`none`), and written back as a specified value
//! (`style.color`) or as a computed one (`getComputedStyle`).
//!
//! [`super::color`] turns colours into the sRGB a drawer paints with; it reads what this module
//! can, and falls back to its own lenient reading for anything else.
//!
//! The conversions are the ones CSS Color 4 gives: each space to CIE XYZ (D65, or D50 for Lab
//! and ProPhoto, with the Bradford adaptation between them) through its transfer function and
//! matrix; OKLab through its LMS matrices; HSL and HWB through sRGB.

mod convert;
mod parse;
mod resolve;
mod write;
use convert::convert;
pub(crate) use parse::parse;
use parse::{Read, Token, clamp_unit, math_text, read, tokens};
pub(crate) use resolve::{computed_text, resolve};
use write::{legacy_rgb, modern_text};
pub(crate) use write::{number_text, specified_text};

/// A space a colour can be written in or mixed in.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Space {
    Srgb,
    SrgbLinear,
    DisplayP3,
    DisplayP3Linear,
    A98Rgb,
    ProphotoRgb,
    Rec2020,
    XyzD50,
    XyzD65,
    Lab,
    Lch,
    Oklab,
    Oklch,
    Hsl,
    Hwb,
}

impl Space {
    /// A space `color()` takes, by the name it is written with.
    fn predefined(name: &str) -> Option<Self> {
        Some(match name {
            "srgb" => Self::Srgb,
            "srgb-linear" => Self::SrgbLinear,
            "display-p3" => Self::DisplayP3,
            "display-p3-linear" => Self::DisplayP3Linear,
            "a98-rgb" => Self::A98Rgb,
            "prophoto-rgb" => Self::ProphotoRgb,
            "rec2020" => Self::Rec2020,
            "xyz" | "xyz-d65" => Self::XyzD65,
            "xyz-d50" => Self::XyzD50,
            _ => return None,
        })
    }

    /// A space `color-mix()` mixes in.
    fn mixing(name: &str) -> Option<Self> {
        Self::predefined(name).or(match name {
            "lab" => Some(Self::Lab),
            "lch" => Some(Self::Lch),
            "oklab" => Some(Self::Oklab),
            "oklch" => Some(Self::Oklch),
            "hsl" => Some(Self::Hsl),
            "hwb" => Some(Self::Hwb),
            _ => None,
        })
    }

    /// The name the space is written with: in `color()`, or as a function of its own.
    fn name(self) -> &'static str {
        match self {
            Self::Srgb => "srgb",
            Self::SrgbLinear => "srgb-linear",
            Self::DisplayP3 => "display-p3",
            Self::DisplayP3Linear => "display-p3-linear",
            Self::A98Rgb => "a98-rgb",
            Self::ProphotoRgb => "prophoto-rgb",
            Self::Rec2020 => "rec2020",
            Self::XyzD50 => "xyz-d50",
            Self::XyzD65 => "xyz-d65",
            Self::Lab => "lab",
            Self::Lch => "lch",
            Self::Oklab => "oklab",
            Self::Oklch => "oklch",
            Self::Hsl => "hsl",
            Self::Hwb => "hwb",
        }
    }

    /// Which channel is a hue, in a polar space.
    fn hue(self) -> Option<usize> {
        match self {
            Self::Lch | Self::Oklch => Some(2),
            Self::Hsl | Self::Hwb => Some(0),
            _ => None,
        }
    }

    /// What each channel stands for, so that a channel left out (`none`) of a colour stays
    /// left out of the same channel's counterpart when it is turned into another space.
    fn kinds(self) -> [Kind; 3] {
        use Kind::*;
        match self {
            Self::Lab | Self::Oklab => [Lightness, OppositeA, OppositeB],
            Self::Lch | Self::Oklch => [Lightness, Colorfulness, Hue],
            Self::Hsl => [Hue, Colorfulness, Lightness],
            Self::Hwb => [Hue, Other, Other],
            _ => [Red, Green, Blue],
        }
    }
}

/// What a channel stands for (CSS Color 4 § 4.4.1, analogous components).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Red,
    Green,
    Blue,
    Lightness,
    Colorfulness,
    Hue,
    OppositeA,
    OppositeB,
    Other,
}

/// A colour in a space: its three channels and alpha, any of them missing (`none`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Color {
    pub space: Space,
    pub channels: [Option<f64>; 3],
    pub alpha: Option<f64>,
}

impl Color {
    fn new(space: Space, channels: [Option<f64>; 3], alpha: Option<f64>) -> Self {
        Self {
            space,
            channels,
            alpha,
        }
    }

    fn has_none(&self) -> bool {
        self.channels.iter().any(Option::is_none) || self.alpha.is_none()
    }

    /// The colour in `to`: missing channels count as zero on the way, and are missing again
    /// in their counterparts there; a hue that means nothing there (no chroma) is missing.
    pub fn to_space(self, to: Space) -> Self {
        if self.space == to {
            return self;
        }
        let mut values = self.channels.map(|c| c.unwrap_or(0.));
        // A colour whose hue means nothing goes over as the grey it all but is.
        if powerless(self.space, values) {
            values = achromatic(self.space, values);
        }
        let converted = convert(self.space, to, values);
        let mut channels = converted.map(Some);
        let from_kinds = self.space.kinds();
        let to_kinds = to.kinds();
        let lacks = |kind: Kind| {
            from_kinds
                .iter()
                .zip(&self.channels)
                .any(|(k, c)| *k == kind && c.is_none())
        };
        for (at, kind) in to_kinds.into_iter().enumerate() {
            if kind != Kind::Other && lacks(kind) {
                channels[at] = None;
            }
        }
        // What browsers carry over besides: a colour with no channels has none anywhere; a
        // colour without its opposite axes has no chroma or hue, and the other way round; an
        // HWB colour without whiteness and blackness has no saturation or lightness in HSL,
        // and the other way round.
        let clear = |channels: &mut [Option<f64>; 3], kinds: &[Kind]| {
            for (at, kind) in to_kinds.iter().enumerate() {
                if kinds.contains(kind) {
                    channels[at] = None;
                }
            }
        };
        if self.channels.iter().all(Option::is_none) {
            channels = [None; 3];
        }
        if lacks(Kind::OppositeA) && lacks(Kind::OppositeB) {
            clear(&mut channels, &[Kind::Colorfulness, Kind::Hue]);
        }
        if lacks(Kind::Colorfulness) && lacks(Kind::Hue) {
            clear(&mut channels, &[Kind::OppositeA, Kind::OppositeB]);
        }
        let whiteness_and_blackness =
            self.space == Space::Hwb && self.channels[1].is_none() && self.channels[2].is_none();
        if whiteness_and_blackness {
            clear(&mut channels, &[Kind::Lightness, Kind::Colorfulness]);
        }
        if to == Space::Hwb && lacks(Kind::Lightness) && lacks(Kind::Colorfulness) {
            channels[1] = None;
            channels[2] = None;
        }
        if let Some(hue) = to.hue()
            && powerless(to, converted)
        {
            channels[hue] = None;
        }
        Self::new(to, channels, self.alpha)
    }

    /// Red, green, blue and alpha in sRGB, clipped into `0..=1`, as a drawer paints.
    pub fn to_srgb_clipped(self) -> [f32; 4] {
        let [r, g, b] = convert(
            self.space,
            Space::Srgb,
            self.channels.map(|c| c.unwrap_or(0.)),
        );
        let clip = |v: f64| {
            if v.is_nan() {
                0.
            } else {
                v.clamp(0., 1.) as f32
            }
        };
        [clip(r), clip(g), clip(b), clip(self.alpha.unwrap_or(0.))]
    }
}

/// Whether the hue of a colour in the polar space `space` means nothing: it has no chroma, as
/// near none as browsers take for none.
fn powerless(space: Space, [_, y, z]: [f64; 3]) -> bool {
    match space {
        Space::Lch => y.abs() <= 0.0015,
        Space::Oklch => y.abs() <= 0.000_004,
        Space::Hsl => y.abs() <= 0.001,
        Space::Hwb => y + z >= 99.999 - 1e-9,
        _ => false,
    }
}

/// The grey a colour whose hue is powerless all but is: no chroma, no saturation, or whiteness
/// and blackness making up the whole.
fn achromatic(space: Space, [x, y, z]: [f64; 3]) -> [f64; 3] {
    match space {
        Space::Lch | Space::Oklch => [x, 0., z],
        Space::Hsl => [x, 0., z],
        Space::Hwb if y + z > 0. => {
            let white = y / (y + z) * 100.;
            [x, white, 100. - white]
        }
        _ => [x, y, z],
    }
}

// ─── Values ─────────────────────────────────────────────────────────────────────────────────

/// How an absolute colour was written, which decides how it is written back.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Notation {
    /// `#hex`, `rgb()`, `rgba()`: sRGB, written back as `rgb()`.
    Rgb,
    /// `hsl()`, `hsla()`, `hwb()`: written back as `rgb()` unless a channel is missing.
    Hsl,
    Hwb,
    /// `lab()`, `color()` and the rest: written back in the space they name.
    Modern,
}

/// A channel of a relative colour or a weight, as written: a keyword, a number, a percentage,
/// an angle, `none`, or a mathematical function (kept with its text).
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Term {
    None,
    Keyword(String),
    Number(f64),
    Percent(f64),
    Degrees(f64, String),
    Math(String),
}

/// A colour value as written, ready to be written back or worked out.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Value {
    Absolute(Color, Notation),
    /// A colour of the modern notations with a channel or its alpha written as a mathematical
    /// function, which its specified value keeps as `calc()` of what it comes to.
    Calc(Color, Box<[Option<String>; 4]>),
    /// `alpha(from <color> / <alpha>)`: the colour with another alpha.
    Alpha(Box<Value>, Term),
    /// `contrast-color(<color>)`: white or black, whichever stands out more against it.
    Contrast(Box<Value>),
    /// `color-layers([<blend-mode>,]? <color>#)`: the colours laid over one another.
    Layers(Option<&'static str>, Vec<Value>),
    Named(&'static str, Color),
    Transparent,
    CurrentColor,
    System(&'static str),
    LightDark(Box<Value>, Box<Value>),
    Mix(Box<Mix>),
    Relative(Box<Relative>),
}

impl Value {
    /// Whether the colour is of the notations sRGB had to itself, which a gradient mixes in sRGB
    /// when it says nothing else (CSS Images 4 §3.1).
    pub(crate) fn is_legacy(&self) -> bool {
        !matches!(self, Self::Absolute(_, Notation::Modern) | Self::Calc(..))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Mix {
    /// `None` when not written: OKLab.
    space: Option<Space>,
    hue: HueMethod,
    items: Vec<(Value, Option<Weight>)>,
}

/// A weight in `color-mix()`: a percentage, or a function that comes to one.
#[derive(Clone, Debug, PartialEq)]
struct Weight {
    percent: f64,
    text: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HueMethod {
    Shorter,
    Longer,
    Increasing,
    Decreasing,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Relative {
    /// The function: `rgb`, `hsl`, `hwb`, `lab`… or `color` with `space`.
    function: &'static str,
    space: Space,
    base: Value,
    channels: [Term; 3],
    alpha: Option<Term>,
}

#[cfg(test)]
mod tests;

/// The properties whose value is one colour, and the keywords each takes besides.
const COLOR_PROPERTIES: &[(&str, &[&str])] = &[
    ("color", &[]),
    ("background-color", &[]),
    ("border-top-color", &[]),
    ("border-right-color", &[]),
    ("border-bottom-color", &[]),
    ("border-left-color", &[]),
    ("border-block-start-color", &[]),
    ("border-block-end-color", &[]),
    ("border-inline-start-color", &[]),
    ("border-inline-end-color", &[]),
    ("outline-color", &["auto"]),
    ("text-decoration-color", &[]),
    ("text-emphasis-color", &[]),
    ("column-rule-color", &[]),
    ("caret-color", &["auto"]),
    ("accent-color", &["auto"]),
    ("flood-color", &[]),
    ("lighting-color", &[]),
    ("stop-color", &[]),
    ("-webkit-text-fill-color", &[]),
    ("-webkit-text-stroke-color", &[]),
    ("-webkit-tap-highlight-color", &[]),
];

/// The properties whose value is an alpha: a number, or a percentage of one.
const ALPHA_PROPERTIES: &[&str] = &[
    "opacity",
    "fill-opacity",
    "stroke-opacity",
    "flood-opacity",
    "stop-opacity",
];

/// Whether `property` takes an alpha value.
pub(crate) fn is_alpha_property(property: &str) -> bool {
    ALPHA_PROPERTIES.contains(&property)
}

/// An alpha value as a specified value writes it: a number (`50%` is `0.5`), or `calc()` of what
/// a mathematical function comes to, its percentage kept. `None` for what is no alpha.
fn alpha_specified(value: &str) -> Option<String> {
    let tokens = tokens(value)?;
    let [token] = tokens.as_slice() else {
        return None;
    };
    // A length the element's font or viewport sizes is not worked out yet: the function is
    // kept as written.
    if let Token::Function(..) = token
        && has_relative_length(value)
    {
        return Some(value.trim().to_owned());
    }
    if let Some(text) = math_text(token) {
        return (!text.ends_with("deg)")).then_some(text);
    }
    match read(token)? {
        Read::Number(n) => Some(number_text(n)),
        Read::Percent(p) => Some(number_text(p / 100.)),
        _ => None,
    }
}

/// Whether `text` has a length in a unit the font, the root or the viewport sizes (`10em`).
pub(crate) fn has_relative_length(text: &str) -> bool {
    const ABSOLUTE: &[&str] = &["px", "cm", "mm", "q", "in", "pc", "pt"];
    const OTHER: &[&str] = &[
        "deg", "grad", "rad", "turn", "s", "ms", "hz", "khz", "dpi", "dpcm", "dppx", "x", "fr", "e",
    ];
    let bytes = text.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        let starts = bytes[at].is_ascii_digit()
            && (at == 0
                || !(bytes[at - 1].is_ascii_alphanumeric()
                    || (bytes[at - 1] == b'-' && at >= 2 && bytes[at - 2].is_ascii_alphabetic())));
        if !starts {
            at += 1;
            continue;
        }
        while at < bytes.len() && (bytes[at].is_ascii_digit() || bytes[at] == b'.') {
            at += 1;
        }
        let unit_start = at;
        while at < bytes.len() && bytes[at].is_ascii_alphabetic() {
            at += 1;
        }
        let unit = text[unit_start..at].to_ascii_lowercase();
        if !unit.is_empty() && !ABSOLUTE.contains(&unit.as_str()) && !OTHER.contains(&unit.as_str())
        {
            return true;
        }
    }
    false
}

/// An alpha value's computed value: its number, clamped into `0..=1`.
pub(crate) fn alpha_computed(value: &str) -> Option<String> {
    let tokens = tokens(value)?;
    let [token] = tokens.as_slice() else {
        return None;
    };
    match read(token)? {
        Read::Number(n) => Some(number_text(clamp_unit(n))),
        Read::Percent(p) => Some(number_text(clamp_unit(p / 100.))),
        _ => None,
    }
}

/// Functions a value cannot be worked out with before computed-value time.
const DEFERRED_FUNCTIONS: &[&str] = &[
    "sibling-index(",
    "sibling-count(",
    "random(",
    "random-item(",
    "if(",
    "inherit(",
];

/// Whether `text` is a colour: a name, a hash, a function, `currentcolor` or a system colour.
pub(crate) fn is_color(text: &str) -> bool {
    parse(text).is_some()
}

/// What a colour property's value is as a declaration keeps it: `None` for a property that is
/// not one colour (nothing to say), `Some(None)` for a value that is no colour (the declaration
/// is dropped), and `Some(Some(text))` for the specified value written back. CSS-wide keywords
/// and values with `var()` are taken as they are; they are worked out later.
pub(crate) fn checked(property: &str, value: &str) -> Option<Option<String>> {
    let alpha = is_alpha_property(property);
    let keywords: &[&str] = if alpha {
        &[]
    } else {
        COLOR_PROPERTIES
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(property))?
            .1
    };
    let value = value.trim();
    let lower = value.to_ascii_lowercase();
    if value.is_empty()
        || lower.contains("var(")
        || lower.contains("env(")
        || lower.contains("attr(")
        || matches!(
            lower.as_str(),
            "initial" | "inherit" | "unset" | "revert" | "revert-layer"
        )
    {
        return Some(Some(value.to_owned()));
    }
    // What the element's place in the tree or a random draw decides is not worked out until
    // computed-value time: the value is kept as written.
    if DEFERRED_FUNCTIONS.iter().any(|f| lower.contains(f)) {
        return Some(Some(value.to_owned()));
    }
    if keywords.contains(&lower.as_str()) {
        return Some(Some(lower));
    }
    if alpha {
        return Some(alpha_specified(value));
    }
    Some(parse(value).map(|color| specified_text(&color)))
}

/// A colour part of the way `t` from `from` to `to`, as an animation moves it: in sRGB and
/// written as `rgb()` when both are of the legacy sRGB notations, in OKLab otherwise; past
/// either end it goes on, and is then held to what a colour can be. `None` when either is no
/// colour that can be worked out here (`currentcolor`).
pub(crate) fn interpolate(from: &str, to: &str, t: f32) -> Option<String> {
    let (a, b) = (parse(from)?, parse(to)?);
    let legacy = |value: &Value| {
        matches!(
            value,
            Value::Absolute(_, Notation::Rgb | Notation::Hsl | Notation::Hwb)
                | Value::Named(..)
                | Value::Transparent
                | Value::System(_)
        )
    };
    let both_legacy = legacy(&a) && legacy(&b);
    let (a, b) = (resolve(&a, None, false)?, resolve(&b, None, false)?);
    let space = if both_legacy {
        Space::Srgb
    } else {
        Space::Oklab
    };
    let (a, b) = (a.to_space(space), b.to_space(space));
    let t = f64::from(t);
    // A missing channel takes the other end's.
    let ends = |x: Option<f64>, y: Option<f64>| (x.or(y), y.or(x));
    let (from_alpha, to_alpha) = ends(a.alpha, b.alpha);
    let alpha = match (from_alpha, to_alpha) {
        (Some(x), Some(y)) => Some(clamp_unit(x + (y - x) * t)),
        _ => None,
    };
    let mut channels = [None; 3];
    for (at, slot) in channels.iter_mut().enumerate() {
        let (Some(x), Some(y)) = ends(a.channels[at], b.channels[at]) else {
            continue;
        };
        // Premultiplied by alpha, then divided back.
        let (xa, ya) = (from_alpha.unwrap_or(1.), to_alpha.unwrap_or(1.));
        let premultiplied = x * xa + (y * ya - x * xa) * t;
        *slot = Some(match alpha {
            Some(alpha) if alpha != 0. => premultiplied / alpha,
            _ => x + (y - x) * t,
        });
    }
    if both_legacy {
        let rgb = channels.map(|c| c.unwrap_or(0.));
        return Some(legacy_rgb(rgb, alpha.unwrap_or(0.)));
    }
    channels[0] = channels[0].map(|l| l.clamp(0., 1.));
    Some(modern_text(&Color::new(Space::Oklab, channels, alpha)))
}

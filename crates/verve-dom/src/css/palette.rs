//! CSS Fonts 4 `font-palette` and `palette-mix()` parsing, serialization, and interpolation.

use super::calc::{Metrics, math_text_with_metrics};
use super::color_value::number_text;
use super::media::Environment;
use super::syntax::{css_words, decimal, function_parts, split_outside};

const RECTANGULAR_SPACES: &[&str] = &[
    "srgb",
    "srgb-linear",
    "display-p3",
    "display-p3-linear",
    "a98-rgb",
    "prophoto-rgb",
    "rec2020",
    "lab",
    "oklab",
    "xyz",
    "xyz-d50",
    "xyz-d65",
];

const POLAR_SPACES: &[&str] = &["hsl", "hwb", "lch", "oklch"];

const HUE_METHODS: &[&str] = &["shorter", "longer", "increasing", "decreasing"];

#[derive(Clone, Debug)]
struct ColorSpace {
    space: &'static str,
    hue: Option<&'static str>,
}

#[derive(Clone, Debug)]
enum PalettePct {
    None,
    Static(f64),
    Math(String),
}

#[derive(Clone, Debug)]
struct PaletteItem {
    palette: String,
    pct: PalettePct,
}

#[derive(Clone, Debug)]
struct PaletteMix {
    color_space: Option<ColorSpace>,
    items: Vec<PaletteItem>,
}

/// Validates a `font-palette` value (`normal | light | dark | <dashed-ident> | palette-mix(...)`).
pub(crate) fn is_valid_font_palette(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return false;
    }
    is_valid_palette_atom(trimmed) || parse_palette_mix(trimmed, false).is_some()
}

/// Serializes a `font-palette` value for specified (`computed == false`) or computed
/// (`computed == true`) CSSOM output. Returns `None` for non-`palette-mix()` values that do not
/// need rewriting (plain keywords are lowercased, dashed-idents keep exact case).
pub(crate) fn serialize_font_palette(value: &str, computed: bool) -> Option<String> {
    let trimmed = value.trim();
    if matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "normal" | "light" | "dark"
    ) {
        return Some(trimmed.to_ascii_lowercase());
    }
    if is_dashed_ident(trimmed) {
        return Some(trimmed.to_owned());
    }
    let parsed = parse_palette_mix(trimmed, computed)?;
    Some(format_palette_mix(&parsed))
}

/// Interpolates `font-palette` values using `palette-mix()` per CSS Fonts 4 §4.3.
pub(crate) fn interpolate_font_palette(from: &str, to: &str, t: f32) -> Option<String> {
    let from = from.trim();
    let to = to.trim();
    if !is_valid_font_palette(from) || !is_valid_font_palette(to) {
        return None;
    }
    let from_canon = serialize_font_palette(from, true).unwrap_or_else(|| from.to_owned());
    let to_canon = serialize_font_palette(to, true).unwrap_or_else(|| to.to_owned());
    if from_canon == to_canon || t <= 0. {
        return Some(from_canon);
    }
    if t >= 1. {
        return Some(to_canon);
    }
    let p2 = f64::from(t) * 100.;
    let p1 = 100. - p2;
    let raw = format!(
        "palette-mix({from_canon} {}%, {to_canon} {}%)",
        decimal(p1 as f32),
        decimal(p2 as f32),
    );
    serialize_font_palette(&raw, true).or(Some(raw))
}

fn is_dashed_ident(token: &str) -> bool {
    let Some(rest) = token.strip_prefix("--") else {
        return false;
    };
    rest.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || !c.is_ascii())
}

fn is_valid_palette_atom(token: &str) -> bool {
    matches!(
        token.to_ascii_lowercase().as_str(),
        "normal" | "light" | "dark"
    ) || is_dashed_ident(token)
}

fn parse_color_space(segment: &str) -> Option<ColorSpace> {
    let words = css_words(segment.trim());
    let first = words.first()?;
    if !first.eq_ignore_ascii_case("in") {
        return None;
    }
    let space_word = words.get(1)?.to_ascii_lowercase();
    if let Some(&rect) = RECTANGULAR_SPACES.iter().find(|&&s| s == space_word) {
        if words.len() != 2 {
            return None;
        }
        let canonical = if rect == "xyz" { "xyz-d65" } else { rect };
        return Some(ColorSpace {
            space: canonical,
            hue: None,
        });
    }
    if let Some(&polar) = POLAR_SPACES.iter().find(|&&s| s == space_word) {
        return match words.as_slice() {
            [_, _] => Some(ColorSpace {
                space: polar,
                hue: None,
            }),
            [_, _, method, hue_kw] if hue_kw.eq_ignore_ascii_case("hue") => {
                let m_lower = method.to_ascii_lowercase();
                let &canonical_hue = HUE_METHODS.iter().find(|&&h| h == m_lower)?;
                Some(ColorSpace {
                    space: polar,
                    hue: (canonical_hue != "shorter").then_some(canonical_hue),
                })
            }
            _ => None,
        };
    }
    None
}

fn parse_pct_token(token: &str, computed: bool) -> Option<PalettePct> {
    let trimmed = token.trim();
    if let Some(raw_num) = trimmed.strip_suffix('%') {
        let n = raw_num.trim().parse::<f64>().ok()?;
        if !n.is_finite() || !(0. ..=100.).contains(&n) {
            return None;
        }
        return Some(PalettePct::Static(n));
    }
    let (name, _) = function_parts(trimmed)?;
    let lower = name.to_ascii_lowercase();
    if !matches!(
        lower.as_str(),
        "calc" | "min" | "max" | "clamp" | "abs" | "sign" | "round" | "mod" | "rem"
    ) {
        return None;
    }
    if computed {
        let folded = math_text_with_metrics(
            trimmed,
            Metrics::from_fonts(16., 16.),
            &Environment::default(),
        )?;
        let pct_str = folded.strip_suffix('%')?;
        let n = pct_str.trim().parse::<f64>().ok()?;
        if !n.is_finite() {
            return None;
        }
        return Some(PalettePct::Static(n.clamp(0., 100.)));
    }
    // Specified value keeps `calc(...)` (simplified when pure absolute percentage).
    let simplified = super::calc::specified_math_text(&trimmed.to_ascii_lowercase())
        .unwrap_or_else(|| trimmed.to_owned());
    // Ensure the math expression resolves to a percentage type (reject bare lengths/numbers).
    if let Some(folded) = math_text_with_metrics(
        trimmed,
        Metrics::from_fonts(16., 16.),
        &Environment::default(),
    ) && !folded.ends_with('%')
    {
        return None;
    }
    Some(PalettePct::Math(simplified))
}

fn parse_palette_token(token: &str, computed: bool) -> Option<String> {
    let trimmed = token.trim();
    let lower = trimmed.to_ascii_lowercase();
    if matches!(lower.as_str(), "normal" | "light" | "dark") {
        return Some(lower);
    }
    if is_dashed_ident(trimmed) {
        return Some(trimmed.to_owned());
    }
    let nested = parse_palette_mix(trimmed, computed)?;
    Some(format_palette_mix(&nested))
}

fn parse_palette_item(segment: &str, computed: bool) -> Option<PaletteItem> {
    let words = css_words(segment.trim());
    match words.as_slice() {
        [one] => Some(PaletteItem {
            palette: parse_palette_token(one, computed)?,
            pct: PalettePct::None,
        }),
        [a, b] => {
            if let (Some(pal), Some(pct)) = (
                parse_palette_token(a, computed),
                parse_pct_token(b, computed),
            ) {
                Some(PaletteItem { palette: pal, pct })
            } else if let (Some(pct), Some(pal)) = (
                parse_pct_token(a, computed),
                parse_palette_token(b, computed),
            ) {
                Some(PaletteItem { palette: pal, pct })
            } else {
                None
            }
        }
        _ => None,
    }
}

fn parse_palette_mix(text: &str, computed: bool) -> Option<PaletteMix> {
    let (name, inner) = function_parts(text.trim())?;
    if !name.eq_ignore_ascii_case("palette-mix") {
        return None;
    }
    let raw_parts = split_outside(inner, ',');
    if raw_parts.is_empty() || raw_parts.iter().any(|p| p.trim().is_empty()) {
        return None;
    }
    let first_words = css_words(raw_parts[0].trim());
    let (color_space, item_parts) = if first_words
        .first()
        .is_some_and(|w| w.eq_ignore_ascii_case("in"))
    {
        let cs = parse_color_space(&raw_parts[0])?;
        if raw_parts.len() < 2 {
            return None;
        }
        (Some(cs), &raw_parts[1..])
    } else {
        (None, &raw_parts[..])
    };
    if item_parts.is_empty() {
        return None;
    }
    let mut items = Vec::with_capacity(item_parts.len());
    for part in item_parts {
        items.push(parse_palette_item(part, computed)?);
    }
    Some(PaletteMix { color_space, items })
}

fn format_palette_mix(mix: &PaletteMix) -> String {
    let mut out = String::from("palette-mix(");
    if let Some(cs) = &mix.color_space
        && cs.space != "oklab"
    {
        out.push_str("in ");
        out.push_str(cs.space);
        if let Some(hue) = cs.hue {
            out.push(' ');
            out.push_str(hue);
            out.push_str(" hue");
        }
        out.push_str(", ");
    }

    let resolved = resolved_percentages(mix);

    for (idx, (item, pct)) in mix.items.iter().zip(&resolved).enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        out.push_str(&item.palette);
        match pct {
            PalettePct::None => {}
            PalettePct::Static(p) => {
                out.push(' ');
                out.push_str(&number_text(*p));
                out.push('%');
            }
            PalettePct::Math(expr) => {
                out.push(' ');
                out.push_str(expr);
            }
        }
    }
    out.push(')');
    out
}

fn resolved_percentages(mix: &PaletteMix) -> Vec<PalettePct> {
    let n = mix.items.len();
    let has_math = mix
        .items
        .iter()
        .any(|it| matches!(it.pct, PalettePct::Math(_)));
    let static_count = mix
        .items
        .iter()
        .filter(|it| matches!(it.pct, PalettePct::Static(_)))
        .count();
    let missing_count = mix
        .items
        .iter()
        .filter(|it| matches!(it.pct, PalettePct::None))
        .count();

    // Derive normalized percentages when all specified percentages are static numbers.
    if !has_math {
        if n == 1 {
            match mix.items[0].pct {
                PalettePct::None => vec![PalettePct::None],
                PalettePct::Static(p) if (p - 100.).abs() < 1e-6 => vec![PalettePct::None],
                PalettePct::Static(p) => vec![PalettePct::Static(p)],
                PalettePct::Math(_) => unreachable!(),
            }
        } else if missing_count == n {
            // All omitted -> omit all.
            vec![PalettePct::None; n]
        } else if missing_count > 0 && static_count + missing_count == n {
            let sum: f64 = mix
                .items
                .iter()
                .filter_map(|it| match it.pct {
                    PalettePct::Static(p) => Some(p),
                    _ => None,
                })
                .sum();
            let fill = ((100. - sum).max(0.)) / (missing_count as f64);
            let filled: Vec<f64> = mix
                .items
                .iter()
                .map(|it| match it.pct {
                    PalettePct::Static(p) => p,
                    PalettePct::None => fill,
                    PalettePct::Math(_) => unreachable!(),
                })
                .collect();
            if n == 2 && (filled[0] - 50.).abs() < 1e-6 && (filled[1] - 50.).abs() < 1e-6 {
                vec![PalettePct::None, PalettePct::None]
            } else {
                filled.into_iter().map(PalettePct::Static).collect()
            }
        } else if n == 2
            && let (PalettePct::Static(p1), PalettePct::Static(p2)) =
                (&mix.items[0].pct, &mix.items[1].pct)
            && (*p1 - 50.).abs() < 1e-6
            && (*p2 - 50.).abs() < 1e-6
        {
            vec![PalettePct::None, PalettePct::None]
        } else {
            mix.items.iter().map(|it| it.pct.clone()).collect()
        }
    } else {
        mix.items.iter().map(|it| it.pct.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_mix_validation_and_serialization() {
        assert_eq!(
            serialize_font_palette("palette-mix(in oklab, 30% light, dark)", false).as_deref(),
            Some("palette-mix(light 30%, dark 70%)")
        );
        assert_eq!(
            serialize_font_palette("palette-mix(in xyz, light 10%, dark)", false).as_deref(),
            Some("palette-mix(in xyz-d65, light 10%, dark 90%)")
        );
        assert_eq!(
            serialize_font_palette("palette-mix(in oklch shorter hue, light 10%, dark)", false)
                .as_deref(),
            Some("palette-mix(in oklch, light 10%, dark 90%)")
        );
        assert_eq!(
            serialize_font_palette("palette-mix(in srgb, dark 50%, light 50%)", false).as_deref(),
            Some("palette-mix(in srgb, dark, light)")
        );
        assert_eq!(
            serialize_font_palette("palette-mix(in srgb, dark 100%)", false).as_deref(),
            Some("palette-mix(in srgb, dark)")
        );
        assert_eq!(
            serialize_font_palette("palette-mix(in srgb, dark 50%, light, --foo)", false)
                .as_deref(),
            Some("palette-mix(in srgb, dark 50%, light 25%, --foo 25%)")
        );
        assert_eq!(
            serialize_font_palette("palette-mix(in srgb, dark calc(50%), light)", false).as_deref(),
            Some("palette-mix(in srgb, dark calc(50%), light)")
        );
        assert_eq!(
            serialize_font_palette("palette-mix(in srgb, dark calc(50%), light)", true).as_deref(),
            Some("palette-mix(in srgb, dark, light)")
        );
        assert!(!is_valid_font_palette(
            "palette-mix(in oklab, dark -10%, light 40%)"
        ));
        assert!(!is_valid_font_palette(
            "palette-mix(in oklab, dark 150%, light 40%)"
        ));
        assert!(!is_valid_font_palette(
            "palette-mix(oklab, dark 60%, light 40%)"
        ));
        assert!(!is_valid_font_palette(
            "palette-mix(in oklch shorter, dark 60%, light 40%)"
        ));
        assert!(!is_valid_font_palette(
            "palette-mix(in oklab, dark 60%, , light 40%)"
        ));
    }

    #[test]
    fn palette_interpolation_works() {
        assert_eq!(
            interpolate_font_palette("light", "dark", 0.3).as_deref(),
            Some("palette-mix(light 70%, dark 30%)")
        );
        assert_eq!(
            interpolate_font_palette("normal", "light", 0.5).as_deref(),
            Some("palette-mix(normal, light)")
        );
        assert_eq!(
            interpolate_font_palette("normal", "normal", 0.5).as_deref(),
            Some("normal")
        );
    }
}

//! Shared scrollbar gutter policy for computed lengths and layout.

use std::sync::OnceLock;

static CLASSIC_BY_DEFAULT: OnceLock<bool> = OnceLock::new();

/// Sets the process-wide platform default before the first style or layout pass.
pub fn set_classic_by_default(classic: bool) -> bool {
    *CLASSIC_BY_DEFAULT.get_or_init(|| classic) == classic
}

/// The thickness reserved by standard scrollbar styling, excluding legacy pseudo-elements.
pub fn classic_thickness(width: Option<&str>, color: Option<&str>) -> Option<f32> {
    let classic = *CLASSIC_BY_DEFAULT.get_or_init(|| false);
    let width = width.map(str::trim);
    let standard_color = color.is_some_and(|color| !color.trim().eq_ignore_ascii_case("auto"));
    if width.is_some_and(|width| width.eq_ignore_ascii_case("none"))
        || (!classic && width.is_none() && !standard_color)
    {
        return None;
    }
    let thickness = if width.is_some_and(|width| width.eq_ignore_ascii_case("thin")) {
        8.
    } else {
        15.
    };
    Some(thickness)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Gutter {
    Auto,
    Stable,
    BothEdges,
}

impl Gutter {
    /// A computed `scrollbar-gutter` value.
    pub fn parse(value: &str) -> Self {
        let has = |keyword| {
            value
                .split_ascii_whitespace()
                .any(|part| part.eq_ignore_ascii_case(keyword))
        };
        if !has("stable") {
            Self::Auto
        } else if has("both-edges") {
            Self::BothEdges
        } else {
            Self::Stable
        }
    }
}

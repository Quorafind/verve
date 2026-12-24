//! CSS Grid 1 §7.2.3 track-list interpolation and Web Animations composition for
//! `grid-template-columns` and `grid-template-rows`.

use super::super::syntax::{decimal, function_parts, split_outside};
use super::{linear_px_pct_info, measured};

#[derive(Clone, Debug)]
enum TrackSize {
    LengthPct(String),
    Flex(f32),
    FitContent(String),
    MinMax(Box<TrackSize>, Box<TrackSize>),
    Keyword(String),
}

#[derive(Clone, Debug)]
enum TrackEntry {
    Single(TrackSize),
    Repeat(usize, TrackList),
}

#[derive(Clone, Debug)]
struct TrackList {
    /// Line-name groups before/between/after entries (`names.len() == entries.len() + 1`).
    names: Vec<Vec<String>>,
    entries: Vec<TrackEntry>,
}

/// Interpolates two `grid-template-columns` / `grid-template-rows` track lists.
/// Returns `None` when lists are structurally incompatible (different track counts, mismatched
/// `repeat()` counts/lengths, `none`, or `auto-fill`/`auto-fit`), causing discrete fallback.
pub(super) fn interpolate_grid_template(from: &str, to: &str, t: f32) -> Option<String> {
    let (a, b) = (from.trim(), to.trim());
    if a.eq_ignore_ascii_case("none") && b.eq_ignore_ascii_case("none") {
        return Some("none".to_owned());
    }
    let la = parse_track_list(a)?;
    let lb = parse_track_list(b)?;
    let out = lerp_track_list(&la, &lb, t)?;
    Some(format_track_list(&out))
}

/// Composites `value` on top of `underlying` (`add` / `accumulate`) for `grid-template-columns`
/// and `grid-template-rows`. Returns `None` when lists are incompatible (caller falls back to
/// `value`).
pub(super) fn composite_grid_template(under: &str, val: &str) -> Option<String> {
    let la = parse_track_list(under.trim())?;
    let lb = parse_track_list(val.trim())?;
    let out = add_track_list(&la, &lb)?;
    Some(format_track_list(&out))
}

fn parse_track_list(text: &str) -> Option<TrackList> {
    let trimmed = text.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("masonry")
        || trimmed.to_ascii_lowercase().starts_with("subgrid")
    {
        return None;
    }
    let tokens = tokenize_tracks(trimmed)?;
    let mut names: Vec<Vec<String>> = vec![Vec::new()];
    let mut entries: Vec<TrackEntry> = Vec::new();
    for tok in tokens {
        if let Some(inner) = tok.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            let slot = names.last_mut()?;
            for name in inner.split_whitespace() {
                slot.push(name.to_owned());
            }
        } else if let Some((fn_name, args)) = function_parts(tok)
            && fn_name.eq_ignore_ascii_case("repeat")
        {
            let parts = split_outside(args, ',');
            if parts.len() != 2 {
                return None;
            }
            let count = parts[0].trim().parse::<usize>().ok()?;
            if count == 0 {
                return None;
            }
            let inner_list = parse_track_list(parts[1].trim())?;
            entries.push(TrackEntry::Repeat(count, inner_list));
            names.push(Vec::new());
        } else {
            let size = parse_track_size(tok)?;
            entries.push(TrackEntry::Single(size));
            names.push(Vec::new());
        }
    }
    if entries.is_empty() {
        return None;
    }
    Some(TrackList { names, entries })
}

fn tokenize_tracks(text: &str) -> Option<Vec<&str>> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        if bytes[i] == b'[' {
            i += 1;
            while i < bytes.len() && bytes[i] != b']' {
                i += 1;
            }
            if i >= bytes.len() {
                return None;
            }
            i += 1;
            out.push(&text[start..i]);
        } else {
            let mut depth = 0i32;
            while i < bytes.len() {
                match bytes[i] {
                    b'(' => depth += 1,
                    b')' => {
                        depth -= 1;
                        if depth < 0 {
                            return None;
                        }
                    }
                    b'[' if depth == 0 => break,
                    b if b.is_ascii_whitespace() && depth == 0 => break,
                    _ => {}
                }
                i += 1;
            }
            if depth != 0 {
                return None;
            }
            out.push(&text[start..i]);
        }
    }
    Some(out)
}

fn parse_track_size(tok: &str) -> Option<TrackSize> {
    let trimmed = tok.trim();
    let lower = trimmed.to_ascii_lowercase();
    if matches!(lower.as_str(), "auto" | "min-content" | "max-content") {
        return Some(TrackSize::Keyword(lower));
    }
    if let Some((n, unit)) = measured(trimmed)
        && unit.eq_ignore_ascii_case("fr")
    {
        return Some(TrackSize::Flex(n));
    }
    if let Some((name, args)) = function_parts(trimmed) {
        let lower_name = name.to_ascii_lowercase();
        if lower_name == "fit-content" {
            linear_px_pct_info(args.trim())?;
            return Some(TrackSize::FitContent(args.trim().to_owned()));
        }
        if lower_name == "minmax" {
            let parts = split_outside(args, ',');
            if parts.len() != 2 {
                return None;
            }
            let min = parse_track_size(parts[0].trim())?;
            let max = parse_track_size(parts[1].trim())?;
            return Some(TrackSize::MinMax(Box::new(min), Box::new(max)));
        }
    }
    if linear_px_pct_info(trimmed).is_some() {
        return Some(TrackSize::LengthPct(trimmed.to_owned()));
    }
    None
}

fn lerp_track_list(a: &TrackList, b: &TrackList, t: f32) -> Option<TrackList> {
    if a.entries.len() != b.entries.len() {
        return None;
    }
    let mut entries = Vec::with_capacity(a.entries.len());
    for (ea, eb) in a.entries.iter().zip(&b.entries) {
        match (ea, eb) {
            (TrackEntry::Single(sa), TrackEntry::Single(sb)) => {
                entries.push(TrackEntry::Single(lerp_track_size(sa, sb, t)));
            }
            (TrackEntry::Repeat(na, la), TrackEntry::Repeat(nb, lb)) if na == nb => {
                let inner = lerp_track_list(la, lb, t)?;
                entries.push(TrackEntry::Repeat(*na, inner));
            }
            _ => return None,
        }
    }
    // Line names interpolate discretely at t = 0.5.
    let names = if t < 0.5 {
        a.names.clone()
    } else {
        b.names.clone()
    };
    Some(TrackList { names, entries })
}

fn lerp_track_size(a: &TrackSize, b: &TrackSize, t: f32) -> TrackSize {
    match (a, b) {
        (TrackSize::LengthPct(la), TrackSize::LengthPct(lb)) => {
            if let Some(mixed) = lerp_non_negative_lp(la, lb, t) {
                TrackSize::LengthPct(mixed)
            } else if t < 0.5 {
                a.clone()
            } else {
                b.clone()
            }
        }
        (TrackSize::Flex(fa), TrackSize::Flex(fb)) => TrackSize::Flex((fa + (fb - fa) * t).max(0.)),
        (TrackSize::FitContent(la), TrackSize::FitContent(lb)) => {
            if let Some(mixed) = lerp_non_negative_lp(la, lb, t) {
                TrackSize::FitContent(mixed)
            } else if t < 0.5 {
                a.clone()
            } else {
                b.clone()
            }
        }
        (TrackSize::MinMax(a_min, a_max), TrackSize::MinMax(b_min, b_max)) => TrackSize::MinMax(
            Box::new(lerp_track_size(a_min, b_min, t)),
            Box::new(lerp_track_size(a_max, b_max, t)),
        ),
        _ => {
            if t < 0.5 {
                a.clone()
            } else {
                b.clone()
            }
        }
    }
}

/// Interpolates `<length-percentage [0,∞]>` track breadths:
/// - Pure `px` or pure `%` clamps negative extrapolated values to `0px`/`0%`.
/// - Mixed `px` + `%` preserves `calc(P% + Xpx)` (including `0%` at `t = 0`) without clamping
///   individual components, matching CSS Values 4 §10.
fn lerp_non_negative_lp(a: &str, b: &str, t: f32) -> Option<String> {
    let (a_px, a_pct, a_has_pct) = linear_px_pct_info(a)?;
    let (b_px, b_pct, b_has_pct) = linear_px_pct_info(b)?;
    let has_pct = a_has_pct || b_has_pct;
    let px = a_px + (b_px - a_px) * t;
    let pct = a_pct + (b_pct - a_pct) * t;
    if !has_pct {
        return Some(format!("{}px", decimal(px.max(0.))));
    }
    if px.abs() < 1e-4 {
        let clamped_pct = if a_has_pct && b_has_pct {
            pct.max(0.)
        } else {
            pct
        };
        return Some(format!("{}%", decimal(clamped_pct)));
    }
    if px >= 0. {
        Some(format!("calc({}% + {}px)", decimal(pct), decimal(px)))
    } else {
        Some(format!("calc({}% - {}px)", decimal(pct), decimal(-px)))
    }
}

fn add_track_list(under: &TrackList, val: &TrackList) -> Option<TrackList> {
    if under.entries.len() != val.entries.len() {
        return None;
    }
    let mut entries = Vec::with_capacity(val.entries.len());
    for (ea, eb) in under.entries.iter().zip(&val.entries) {
        match (ea, eb) {
            (TrackEntry::Single(sa), TrackEntry::Single(sb)) => {
                entries.push(TrackEntry::Single(add_track_size(sa, sb)));
            }
            (TrackEntry::Repeat(na, la), TrackEntry::Repeat(nb, lb)) if na == nb => {
                let inner = add_track_list(la, lb)?;
                entries.push(TrackEntry::Repeat(*na, inner));
            }
            _ => return None,
        }
    }
    Some(TrackList {
        names: val.names.clone(),
        entries,
    })
}

fn add_track_size(under: &TrackSize, val: &TrackSize) -> TrackSize {
    match (under, val) {
        (TrackSize::LengthPct(la), TrackSize::LengthPct(lb)) => {
            if let Some(sum) = add_lp(la, lb) {
                TrackSize::LengthPct(sum)
            } else {
                val.clone()
            }
        }
        (TrackSize::Flex(fa), TrackSize::Flex(fb)) => TrackSize::Flex((fa + fb).max(0.)),
        (TrackSize::FitContent(la), TrackSize::FitContent(lb)) => {
            if let Some(sum) = add_lp(la, lb) {
                TrackSize::FitContent(sum)
            } else {
                val.clone()
            }
        }
        (TrackSize::MinMax(a_min, a_max), TrackSize::MinMax(b_min, b_max)) => TrackSize::MinMax(
            Box::new(add_track_size(a_min, b_min)),
            Box::new(add_track_size(a_max, b_max)),
        ),
        _ => val.clone(),
    }
}

fn add_lp(a: &str, b: &str) -> Option<String> {
    let (a_px, a_pct, a_has_pct) = linear_px_pct_info(a)?;
    let (b_px, b_pct, b_has_pct) = linear_px_pct_info(b)?;
    let has_pct = a_has_pct || b_has_pct;
    let px = a_px + b_px;
    let pct = a_pct + b_pct;
    if !has_pct {
        return Some(format!("{}px", decimal(px)));
    }
    if px.abs() < 1e-4 {
        return Some(format!("{}%", decimal(pct)));
    }
    if px >= 0. {
        Some(format!("calc({}% + {}px)", decimal(pct), decimal(px)))
    } else {
        Some(format!("calc({}% - {}px)", decimal(pct), decimal(-px)))
    }
}

fn format_track_list(list: &TrackList) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(list.entries.len() * 2 + 1);
    for (idx, entry) in list.entries.iter().enumerate() {
        if let Some(slot) = list.names.get(idx)
            && !slot.is_empty()
        {
            parts.push(format!("[{}]", slot.join(" ")));
        }
        match entry {
            TrackEntry::Single(size) => parts.push(format_track_size(size)),
            TrackEntry::Repeat(count, inner) => {
                parts.push(format!("repeat({count}, {})", format_track_list(inner)));
            }
        }
    }
    if let Some(slot) = list.names.get(list.entries.len())
        && !slot.is_empty()
    {
        parts.push(format!("[{}]", slot.join(" ")));
    }
    parts.join(" ")
}

fn format_track_size(size: &TrackSize) -> String {
    match size {
        TrackSize::LengthPct(s) | TrackSize::Keyword(s) => s.clone(),
        TrackSize::Flex(f) => format!("{}fr", decimal(*f)),
        TrackSize::FitContent(s) => format!("fit-content({s})"),
        TrackSize::MinMax(min, max) => {
            format!(
                "minmax({}, {})",
                format_track_size(min),
                format_track_size(max)
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_template_interpolation_covers_mixed_lines_minmax_and_repeat() {
        assert_eq!(
            interpolate_grid_template("10px 20px 30px", "20% 30% 40px", 0.).as_deref(),
            Some("calc(0% + 10px) calc(0% + 20px) 30px")
        );
        assert_eq!(
            interpolate_grid_template("10px 20px 30px", "20% 30% 40px", 1.).as_deref(),
            Some("20% 30% 40px")
        );
        assert_eq!(
            interpolate_grid_template("1fr [a b] 1fr [d] 1fr", "2fr [c] auto 2fr", 0.4).as_deref(),
            Some("1.4fr [a b] 1fr [d] 1.4fr")
        );
        assert_eq!(
            interpolate_grid_template("1fr [a b] 1fr [d] 1fr", "2fr [c] auto 2fr", 0.6).as_deref(),
            Some("1.6fr [c] auto 1.6fr")
        );
        assert_eq!(
            interpolate_grid_template(
                "minmax(10px, 1fr) minmax(20px, 2fr)",
                "minmax(20px, 2fr) minmax(30px, auto)",
                -1.
            )
            .as_deref(),
            Some("minmax(0px, 0fr) minmax(10px, 2fr)")
        );
        assert_eq!(
            interpolate_grid_template(
                "1fr repeat(2, 2fr auto 30px) 1fr",
                "2fr repeat(2, 3fr 30px 40px) 2fr",
                0.6
            )
            .as_deref(),
            Some("1.6fr repeat(2, 2.6fr 30px 36px) 1.6fr")
        );
        assert!(interpolate_grid_template("1fr 1fr", "2fr 2fr 2fr", 0.5).is_none());
        assert!(
            interpolate_grid_template(
                "10px repeat(auto-fill, minmax(25px, 1fr)) 10px",
                "20px repeat(auto-fill, minmax(30px, 1fr)) 20px",
                0.5
            )
            .is_none()
        );
    }

    #[test]
    fn grid_template_composition_handles_single_mixed_minmax_and_repeat() {
        assert_eq!(
            composite_grid_template("50px", "100px").as_deref(),
            Some("150px")
        );
        assert_eq!(
            composite_grid_template("50px 10%", "100px 100px").as_deref(),
            Some("150px calc(10% + 100px)")
        );
        assert_eq!(
            composite_grid_template(
                "minmax(5px, 1fr) minmax(10px, 2fr)",
                "minmax(15px, 3fr) minmax(30px, auto)"
            )
            .as_deref(),
            Some("minmax(20px, 4fr) minmax(40px, auto)")
        );
        assert!(composite_grid_template("1fr 1fr", "none").is_none());
        assert!(composite_grid_template("10px 20px 30px", "15px 4px").is_none());
    }
}

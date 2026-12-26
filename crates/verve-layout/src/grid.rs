//! CSS grid's text: the track lists of `grid-template-columns`, the named areas of
//! `grid-template-areas`, and where an item says it goes.
//!
//! Taffy takes tracks as typed values and placements as line numbers, so the text is read here.
//! Named areas become line numbers (taffy 0.13 has no `grid-area: name`), and named lines go to
//! taffy's own line-name tables.

use std::collections::HashMap;

use taffy::style_helpers::{fit_content, line, span};
use taffy::{
    GridPlacement, GridTemplateComponent, GridTemplateRepetition, LengthPercentage,
    MaxTrackSizingFunction, MinMax, MinTrackSizingFunction, RepetitionCount, TrackSizingFunction,
};

use crate::calc_expr::CalcExpr;
use crate::value::{
    DimVal, Units, call_arguments, length_percent_calc, number, split_outside, words,
};

type Placement = GridPlacement<String>;

const MAX_GRID_TRACKS: usize = 10_000;

/// A track list as taffy takes it, with the names of the lines between the tracks.
#[derive(Default)]
pub(crate) struct Template {
    pub tracks: Vec<GridTemplateComponent<String>>,
    /// `names[i]` are the names of line `i` (the line before track `i`), counting from 0.
    pub names: Vec<Vec<String>>,
}

/// Whether a `grid-template-columns` / `grid-template-rows` value declares `subgrid`.
pub(crate) fn is_subgrid(text: &str) -> bool {
    words(text)
        .first()
        .is_some_and(|w| w.eq_ignore_ascii_case("subgrid"))
}

/// Parses CSS Grid 2 §2.2 `<line-name-list>` trailing a `subgrid` keyword:
/// `subgrid [a] [b c] repeat(2, [d] [e])`.
pub(crate) fn subgrid_line_names(text: &str) -> Vec<Vec<String>> {
    let tokens = track_tokens(text);
    let Some(first) = tokens.first() else {
        return Vec::new();
    };
    if !first.eq_ignore_ascii_case("subgrid") {
        return Vec::new();
    }
    let mut names: Vec<Vec<String>> = Vec::new();
    for &tok in &tokens[1..] {
        if let Some(inner) = tok.strip_prefix('[').and_then(|w| w.strip_suffix(']')) {
            names.push(inner.split_whitespace().map(str::to_owned).collect());
        } else if let Some(args) = call_arguments(tok, "repeat") {
            let Some((count_raw, body)) = args.split_once(',') else {
                continue;
            };
            let count_str = count_raw.trim();
            let times = if count_str.eq_ignore_ascii_case("auto-fill") {
                1
            } else {
                match count_str.parse::<usize>() {
                    Ok(n) if (1..=1000).contains(&n) => n,
                    _ => continue,
                }
            };
            let mut group: Vec<Vec<String>> = Vec::new();
            for item in track_tokens(body) {
                if let Some(inner) = item.strip_prefix('[').and_then(|w| w.strip_suffix(']')) {
                    group.push(inner.split_whitespace().map(str::to_owned).collect());
                }
            }
            for _ in 0..times {
                names.extend(group.iter().cloned());
            }
        }
    }
    names
}

/// Splits a grid track list into tokens, keeping parenthesized functions (`minmax(...)`,
/// `repeat(...)`, `calc(...)`) and bracketed line-name groups (`[a b c]`) intact.
fn track_tokens(text: &str) -> Vec<&str> {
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
            if i < bytes.len() {
                i += 1;
            }
            out.push(&text[start..i]);
        } else {
            let mut depth = 0i32;
            while i < bytes.len() {
                match bytes[i] {
                    b'(' => depth += 1,
                    b')' => depth = (depth - 1).max(0),
                    b'[' if depth == 0 => break,
                    c if c.is_ascii_whitespace() && depth == 0 => break,
                    _ => {}
                }
                i += 1;
            }
            if i > start {
                out.push(&text[start..i]);
            }
        }
    }
    out
}

/// A track list: `200px 1fr`, `repeat(3, minmax(0, 1fr))`, `[full-start] 1fr [full-end]`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn template(text: &str, units: &Units) -> Template {
    template_with_calc(text, units, &mut |_| std::ptr::null())
}

/// Like [`template`], allocating deferred `calc()` expressions through `alloc_calc`.
pub(crate) fn template_with_calc(
    text: &str,
    units: &Units,
    alloc_calc: &mut impl FnMut(CalcExpr) -> *const (),
) -> Template {
    let mut result = Template::default();
    let mut pending: Vec<String> = Vec::new();
    let mut saw_bracket = false;
    for word in track_tokens(text) {
        if let Some(inner) = word.strip_prefix('[').and_then(|w| w.strip_suffix(']')) {
            // CSS Grid 1 §7.2.3: two consecutive `<line-names>` without a track between them are
            // invalid at top level (`[a] [b]`).
            if saw_bracket {
                return Template::default();
            }
            saw_bracket = true;
            pending.extend(inner.split_whitespace().map(str::to_owned));
        } else if let Some(arguments) = call_arguments(word, "repeat") {
            saw_bracket = false;
            if !repeat(arguments, units, alloc_calc, &mut result, &mut pending) {
                return Template::default();
            }
        } else if let Some(track) = track(word, units, alloc_calc) {
            saw_bracket = false;
            push_track(
                &mut result,
                &mut pending,
                GridTemplateComponent::Single(track),
            );
        } else {
            // `none`, `subgrid`, `masonry`, or text that is no track list.
            return Template::default();
        }
    }
    if result.tracks.is_empty() {
        return Template::default();
    }
    result.names.resize(result.tracks.len() + 1, Vec::new());
    let last = result.tracks.len();
    result.names[last].append(&mut pending);
    result
}

fn push_track(
    result: &mut Template,
    pending: &mut Vec<String>,
    track: GridTemplateComponent<String>,
) {
    result.names.resize(result.tracks.len() + 1, Vec::new());
    let at = result.tracks.len();
    result.names[at].append(pending);
    result.tracks.push(track);
}

fn repeat(
    arguments: &str,
    units: &Units,
    alloc_calc: &mut impl FnMut(CalcExpr) -> *const (),
    result: &mut Template,
    pending: &mut Vec<String>,
) -> bool {
    let Some((count, body)) = arguments.split_once(',') else {
        return false;
    };
    let mut tracks: Vec<TrackSizingFunction> = Vec::new();
    let mut line_names: Vec<Vec<String>> = vec![Vec::new()];
    let mut saw_bracket = false;
    for word in track_tokens(body) {
        if let Some(inner) = word.strip_prefix('[').and_then(|w| w.strip_suffix(']')) {
            if saw_bracket {
                return false;
            }
            saw_bracket = true;
            if let Some(slot) = line_names.last_mut() {
                slot.extend(inner.split_whitespace().map(str::to_owned));
            }
        } else if let Some(t) = track(word, units, alloc_calc) {
            saw_bracket = false;
            tracks.push(t);
            line_names.push(Vec::new());
        } else {
            return false;
        }
    }
    if tracks.is_empty() {
        return false;
    }
    let trimmed_count = count.trim();
    let kind = if trimmed_count.eq_ignore_ascii_case("auto-fill") {
        Some(RepetitionCount::AutoFill)
    } else if trimmed_count.eq_ignore_ascii_case("auto-fit") {
        Some(RepetitionCount::AutoFit)
    } else {
        None
    };
    if let Some(count) = kind {
        push_track(
            result,
            pending,
            GridTemplateComponent::Repeat(GridTemplateRepetition {
                count,
                tracks,
                line_names,
            }),
        );
        return true;
    }
    let Some(times) = trimmed_count.parse::<usize>().ok().filter(|&n| n > 0) else {
        return false;
    };
    let Some(repeated_track_count) = times.checked_mul(tracks.len()) else {
        return false;
    };
    let Some(total_track_count) = result.tracks.len().checked_add(repeated_track_count) else {
        return false;
    };
    if total_track_count > MAX_GRID_TRACKS {
        return false;
    }
    for _ in 0..times {
        pending.extend(line_names[0].iter().cloned());
        for (idx, tr) in tracks.iter().enumerate() {
            push_track(result, pending, GridTemplateComponent::Single(*tr));
            pending.extend(line_names[idx + 1].iter().cloned());
        }
    }
    true
}

/// The tracks of `grid-auto-rows` / `grid-auto-columns`.
pub(crate) fn auto_tracks_with_calc(
    text: &str,
    units: &Units,
    alloc_calc: &mut impl FnMut(CalcExpr) -> *const (),
) -> Vec<TrackSizingFunction> {
    track_tokens(text)
        .into_iter()
        .filter_map(|word| track(word, units, alloc_calc))
        .collect()
}

fn minmax(min: MinTrackSizingFunction, max: MaxTrackSizingFunction) -> TrackSizingFunction {
    MinMax { min, max }
}

fn track(
    word: &str,
    units: &Units,
    alloc_calc: &mut impl FnMut(CalcExpr) -> *const (),
) -> Option<TrackSizingFunction> {
    if let Some(arguments) = call_arguments(word, "minmax") {
        let parts = split_outside(arguments, ',');
        if parts.len() != 2 {
            return None;
        }
        return Some(minmax(
            min_track(parts[0].trim(), units, alloc_calc)?,
            max_track(parts[1].trim(), units, alloc_calc)?,
        ));
    }
    if let Some(argument) = call_arguments(word, "fit-content") {
        let limit = match length_percent_calc(argument, units)? {
            DimVal::Px(px) if px >= 0. => LengthPercentage::length(px),
            DimVal::Percent(fraction) if fraction >= 0. => LengthPercentage::percent(fraction),
            DimVal::Calc(expr) => {
                let ptr = alloc_calc(expr.non_negative());
                if ptr.is_null() {
                    return None;
                }
                LengthPercentage::calc(ptr)
            }
            _ => return None,
        };
        return Some(fit_content(limit));
    }
    if let Some(fr) = word.strip_suffix("fr") {
        let v = number(fr)?;
        return (v >= 0.).then(|| {
            minmax(
                MinTrackSizingFunction::auto(),
                MaxTrackSizingFunction::fr(v),
            )
        });
    }
    Some(minmax(
        min_track(word, units, alloc_calc)?,
        max_track(word, units, alloc_calc)?,
    ))
}

fn min_track(
    word: &str,
    units: &Units,
    alloc_calc: &mut impl FnMut(CalcExpr) -> *const (),
) -> Option<MinTrackSizingFunction> {
    Some(match word {
        "auto" => MinTrackSizingFunction::auto(),
        "min-content" => MinTrackSizingFunction::min_content(),
        "max-content" => MinTrackSizingFunction::max_content(),
        other => match length_percent_calc(other, units)? {
            DimVal::Px(px) if px >= 0. => MinTrackSizingFunction::length(px),
            DimVal::Percent(f) if f >= 0. => MinTrackSizingFunction::percent(f),
            DimVal::Calc(expr) => {
                let ptr = alloc_calc(expr.non_negative());
                if ptr.is_null() {
                    return None;
                }
                LengthPercentage::calc(ptr).into()
            }
            _ => return None,
        },
    })
}

fn max_track(
    word: &str,
    units: &Units,
    alloc_calc: &mut impl FnMut(CalcExpr) -> *const (),
) -> Option<MaxTrackSizingFunction> {
    if let Some(fr) = word.strip_suffix("fr") {
        let v = number(fr)?;
        return (v >= 0.).then(|| MaxTrackSizingFunction::fr(v));
    }
    Some(match word {
        "auto" => MaxTrackSizingFunction::auto(),
        "min-content" => MaxTrackSizingFunction::min_content(),
        "max-content" => MaxTrackSizingFunction::max_content(),
        other => match length_percent_calc(other, units)? {
            DimVal::Px(px) if px >= 0. => MaxTrackSizingFunction::length(px),
            DimVal::Percent(f) if f >= 0. => MaxTrackSizingFunction::percent(f),
            DimVal::Calc(expr) => {
                let ptr = alloc_calc(expr.non_negative());
                if ptr.is_null() {
                    return None;
                }
                LengthPercentage::calc(ptr).into()
            }
            _ => return None,
        },
    })
}

/// The named areas of a grid, as the lines they run between (counted from 1).
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Areas {
    areas: HashMap<String, Area>,
    row_count: u16,
    column_count: u16,
}

/// An area's first and one-past-last rows and columns, as line numbers.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Area {
    row: [i16; 2],
    column: [i16; 2],
}

/// `grid-template-areas`: `"head head" "side main"`.
pub(crate) fn areas(text: &str) -> Areas {
    let mut found: HashMap<String, Area> = HashMap::new();
    let rows = quoted_rows(text);
    let mut max_cols = 0usize;
    for (r, row) in rows.iter().enumerate() {
        let mut cols_in_row = 0usize;
        for (c, name) in row.split_whitespace().enumerate() {
            cols_in_row = c + 1;
            if name.chars().all(|ch| ch == '.') {
                continue;
            }
            let (r, c) = (r as i16 + 1, c as i16 + 1);
            let area = found.entry(name.to_owned()).or_insert(Area {
                row: [r, r + 1],
                column: [c, c + 1],
            });
            area.row = [area.row[0].min(r), area.row[1].max(r + 1)];
            area.column = [area.column[0].min(c), area.column[1].max(c + 1)];
        }
        max_cols = max_cols.max(cols_in_row);
    }
    Areas {
        areas: found,
        row_count: rows.len().min(u16::MAX as usize) as u16,
        column_count: max_cols.min(u16::MAX as usize) as u16,
    }
}

fn quoted_rows(text: &str) -> Vec<String> {
    let mut rows = Vec::new();
    let mut open: Option<(char, String)> = None;
    for ch in text.chars() {
        match (&mut open, ch) {
            (None, '"' | '\'') => open = Some((ch, String::new())),
            (Some((quote, row)), c) if c == *quote => {
                rows.push(std::mem::take(row));
                open = None;
            }
            (Some((_, row)), c) => row.push(c),
            (None, _) => {}
        }
    }
    rows
}

impl Areas {
    pub(crate) fn is_empty(&self) -> bool {
        self.areas.is_empty()
    }

    /// Converts parsed areas to Taffy's representation (transposing row/column axes for vertical grids).
    pub(crate) fn to_taffy(&self, transpose: bool) -> Option<taffy::GridTemplateAreas<String>> {
        if self.row_count == 0 || self.column_count == 0 {
            return None;
        }
        let mut list: Vec<taffy::GridTemplateArea<String>> = self
            .areas
            .iter()
            .map(|(name, area)| {
                let (row_start, row_end, column_start, column_end) = if transpose {
                    (
                        area.column[0].max(1) as u16,
                        area.column[1].max(1) as u16,
                        area.row[0].max(1) as u16,
                        area.row[1].max(1) as u16,
                    )
                } else {
                    (
                        area.row[0].max(1) as u16,
                        area.row[1].max(1) as u16,
                        area.column[0].max(1) as u16,
                        area.column[1].max(1) as u16,
                    )
                };
                taffy::GridTemplateArea {
                    name: name.clone(),
                    row_start,
                    row_end,
                    column_start,
                    column_end,
                }
            })
            .collect();
        // Keep deterministic order for StylePool deduplication and hashing.
        list.sort_by(|a, b| a.name.cmp(&b.name));
        let (row_count, column_count) = if transpose {
            (self.column_count, self.row_count)
        } else {
            (self.row_count, self.column_count)
        };
        Some(taffy::GridTemplateAreas {
            areas: list,
            row_count,
            column_count,
        })
    }
}

/// An item's four placements, in taffy's terms.
pub(crate) struct Lines {
    pub row: taffy::Line<Placement>,
    pub column: taffy::Line<Placement>,
}

/// What an item's `grid-*` properties put it: `area` is `grid-area`, `row` and `column` the
/// shorthands, and the starts and ends the longhands, each as written. Later forms win over earlier
/// ones, the longhands over the shorthands.
pub(crate) struct Raw<'a> {
    pub area: Option<&'a str>,
    pub row: Option<&'a str>,
    pub column: Option<&'a str>,
    pub row_start: Option<&'a str>,
    pub row_end: Option<&'a str>,
    pub column_start: Option<&'a str>,
    pub column_end: Option<&'a str>,
}

pub(crate) fn lines(raw: &Raw, areas: &Areas) -> Lines {
    let mut row = [Placement::Auto, Placement::Auto];
    let mut column = [Placement::Auto, Placement::Auto];
    if let Some(area) = raw.area {
        area_lines(area, areas, &mut row, &mut column);
    }
    if let Some(text) = raw.row {
        pair(text, areas, Axis::Row, &mut row);
    }
    if let Some(text) = raw.column {
        pair(text, areas, Axis::Column, &mut column);
    }
    let longhands = [
        (raw.row_start, Axis::Row, 0),
        (raw.row_end, Axis::Row, 1),
        (raw.column_start, Axis::Column, 0),
        (raw.column_end, Axis::Column, 1),
    ];
    for (text, axis, end) in longhands {
        let Some(text) = text else { continue };
        let target = if axis == Axis::Row {
            &mut row
        } else {
            &mut column
        };
        target[end] = one(text, areas, axis, end == 1);
    }
    let [row_start, row_end] = row;
    let [column_start, column_end] = column;
    Lines {
        row: taffy::Line {
            start: row_start,
            end: row_end,
        },
        column: taffy::Line {
            start: column_start,
            end: column_end,
        },
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Axis {
    Row,
    Column,
}

fn area_lines(text: &str, areas: &Areas, row: &mut [Placement; 2], column: &mut [Placement; 2]) {
    let parts = split_outside(text, '/');
    if let [name] = parts.as_slice() {
        let trimmed = name.trim();
        if let Some(area) = areas.areas.get(trimmed) {
            *row = [line(area.row[0]), line(area.row[1])];
            *column = [line(area.column[0]), line(area.column[1])];
            return;
        }
        let rs = one(trimmed, areas, Axis::Row, false);
        if is_single_ident(trimmed) {
            *row = [rs, one(trimmed, areas, Axis::Row, true)];
            *column = [
                one(trimmed, areas, Axis::Column, false),
                one(trimmed, areas, Axis::Column, true),
            ];
        } else {
            *row = [rs, Placement::Auto];
            *column = [Placement::Auto, Placement::Auto];
        }
        return;
    }
    let at = |i: usize, axis, end| parts.get(i).map(|p| one(p, areas, axis, end));
    let rs_text = parts.first().map_or("", |s| s.trim());
    let cs_text = parts.get(1).map_or("", |s| s.trim());
    let rs = at(0, Axis::Row, false).unwrap_or(Placement::Auto);
    let cs = at(1, Axis::Column, false).unwrap_or_else(|| {
        if is_single_ident(rs_text) {
            one(rs_text, areas, Axis::Column, false)
        } else {
            Placement::Auto
        }
    });
    let re = at(2, Axis::Row, true).unwrap_or_else(|| {
        if is_single_ident(rs_text) {
            one(rs_text, areas, Axis::Row, true)
        } else {
            Placement::Auto
        }
    });
    let ce = at(3, Axis::Column, true).unwrap_or_else(|| {
        if parts.len() >= 2 {
            if is_single_ident(cs_text) {
                one(cs_text, areas, Axis::Column, true)
            } else {
                Placement::Auto
            }
        } else if is_single_ident(rs_text) {
            one(rs_text, areas, Axis::Column, true)
        } else {
            Placement::Auto
        }
    });
    *row = [rs, re];
    *column = [cs, ce];
}

/// `grid-row` / `grid-column`: `start / end`, or one value for the start.
fn pair(text: &str, areas: &Areas, axis: Axis, target: &mut [Placement; 2]) {
    let parts = split_outside(text, '/');
    let Some(start) = parts.first() else { return };
    target[0] = one(start, areas, axis, false);
    target[1] = match parts.get(1) {
        Some(end) => one(end, areas, axis, true),
        // A bare `<custom-ident>` alone names both ends; a number, `N name`, or `span` leaves the end auto.
        None if is_single_ident(start.trim()) => one(start, areas, axis, true),
        None => Placement::Auto,
    };
}

fn is_single_ident(text: &str) -> bool {
    !text.is_empty()
        && !text.contains(char::is_whitespace)
        && !text.eq_ignore_ascii_case("auto")
        && !text.eq_ignore_ascii_case("span")
        && text.parse::<i16>().is_err()
}

/// One placement (CSS Grid 1 §8.3 `<grid-line>`):
/// `auto | <custom-ident> | [ <integer> && <custom-ident>? ] | [ span && [ <integer> || <custom-ident> ] ]`.
fn one(text: &str, areas: &Areas, axis: Axis, end: bool) -> Placement {
    let tokens: Vec<&str> = text.split_whitespace().collect();
    if tokens.is_empty() || tokens.len() > 3 {
        return Placement::Auto;
    }
    if tokens.len() == 1 && tokens[0].eq_ignore_ascii_case("auto") {
        return Placement::Auto;
    }
    let mut has_span = false;
    let mut number: Option<i16> = None;
    let mut ident: Option<&str> = None;
    for &tok in &tokens {
        if tok.eq_ignore_ascii_case("span") {
            if has_span {
                return Placement::Auto;
            }
            has_span = true;
        } else if tok.eq_ignore_ascii_case("auto") {
            return Placement::Auto;
        } else if let Ok(n) = tok.parse::<i16>() {
            if number.is_some() || n == 0 {
                return Placement::Auto;
            }
            number = Some(n);
        } else {
            if ident.is_some() {
                return Placement::Auto;
            }
            ident = Some(tok);
        }
    }
    if has_span {
        return match (number, ident) {
            (Some(n), None) if n > 0 => span(n as u16),
            (None, Some(name)) => Placement::NamedSpan(name.to_owned(), 1),
            (Some(n), Some(name)) if n > 0 => Placement::NamedSpan(name.to_owned(), n as u16),
            _ => Placement::Auto,
        };
    }
    match (number, ident) {
        (Some(n), None) => line(n),
        (None, Some(name)) => {
            if let Some(area) = areas.areas.get(name) {
                let lines = if axis == Axis::Row {
                    area.row
                } else {
                    area.column
                };
                return line(lines[usize::from(end)]);
            }
            Placement::NamedLine(name.to_owned(), 1)
        }
        (Some(n), Some(name)) => Placement::NamedLine(name.to_owned(), n),
        (None, None) => Placement::Auto,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn units() -> Units {
        Units::new(16., 16., (800., 600.))
    }

    #[test]
    fn tracks_mix_lengths_fractions_and_functions() {
        let t = template("200px 1fr minmax(10px, 2fr) auto [end]", &units());
        assert_eq!(t.tracks.len(), 4);
        assert_eq!(t.names.len(), 5);
        assert_eq!(t.names[4], vec!["end".to_owned()]);
    }

    #[test]
    fn repeat_counts_expand_and_auto_repeats_stay_whole() {
        assert_eq!(template("repeat(3, 100px 1fr)", &units()).tracks.len(), 6);
        assert_eq!(
            template("repeat(auto-fill, minmax(100px, 1fr)) 50px", &units())
                .tracks
                .len(),
            2
        );
        assert!(template("none", &units()).tracks.is_empty());
        assert!(template("subgrid", &units()).tracks.is_empty());
    }

    #[test]
    fn large_fixed_repeats_are_not_rejected_by_the_parser() {
        assert_eq!(template("repeat(9999, 1px)", &units()).tracks.len(), 9_999);
    }

    #[test]
    fn fixed_repeats_cannot_expand_past_the_grid_track_limit() {
        assert!(
            template("repeat(5001, 1px 1px)", &units())
                .tracks
                .is_empty()
        );
        assert!(
            template("repeat(6000, 1px) repeat(6000, 1px)", &units())
                .tracks
                .is_empty()
        );
    }

    #[test]
    fn areas_are_the_rectangles_their_names_cover() {
        let a = areas("'head head' \"side main\" 'foot foot'");
        assert_eq!(
            a.areas["head"],
            Area {
                row: [1, 2],
                column: [1, 3]
            }
        );
        assert_eq!(
            a.areas["main"],
            Area {
                row: [2, 3],
                column: [2, 3]
            }
        );
        assert_eq!(
            a.areas["foot"],
            Area {
                row: [3, 4],
                column: [1, 3]
            }
        );
        assert!(areas("none").is_empty());
        assert!(areas("'. .'").is_empty());
    }

    fn raw_area(area: &str) -> Raw<'_> {
        Raw {
            area: Some(area),
            row: None,
            column: None,
            row_start: None,
            row_end: None,
            column_start: None,
            column_end: None,
        }
    }

    #[test]
    fn grid_area_names_put_an_item_on_the_area_s_lines() {
        let a = areas("'head head' 'side main'");
        let lines = lines(&raw_area("main"), &a);
        assert_eq!(lines.row.start, line::<Placement>(2));
        assert_eq!(lines.row.end, line::<Placement>(3));
        assert_eq!(lines.column.start, line::<Placement>(2));
        assert_eq!(lines.column.end, line::<Placement>(3));
        let four = lines_of("2 / 1 / 4 / span 2");
        assert_eq!(four.row.start, line::<Placement>(2));
        assert_eq!(four.column.start, line::<Placement>(1));
        assert_eq!(four.row.end, line::<Placement>(4));
        assert_eq!(four.column.end, span::<Placement>(2));
    }

    fn lines_of(area: &str) -> Lines {
        lines(&raw_area(area), &Areas::default())
    }

    #[test]
    fn row_and_column_shorthands_and_longhands() {
        let raw = Raw {
            area: None,
            row: Some("2"),
            column: Some("span 2"),
            row_start: None,
            row_end: Some("-1"),
            column_start: None,
            column_end: None,
        };
        let l = lines(&raw, &Areas::default());
        assert_eq!(l.row.start, line::<Placement>(2));
        assert_eq!(l.row.end, line::<Placement>(-1));
        assert_eq!(l.column.start, span::<Placement>(2));
        assert_eq!(l.column.end, Placement::Auto);
    }
}

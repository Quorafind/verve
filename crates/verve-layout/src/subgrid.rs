//! CSS Grid Level 2 subgrid resolution (`grid-template-columns: subgrid` /
//! `grid-template-rows: subgrid`): track slicing, named-line & area inheritance,
//! `gap` inheritance, and post-pass track sizing with subgrid margin/border/padding
//! accounting (CSS Grid 2 §2.2–2.5).

use taffy::style_helpers::length;
use taffy::{
    GridPlacement, GridTemplateArea, GridTemplateAreas, GridTemplateComponent, RepetitionCount,
    TrackSizingFunction,
};

use crate::layout::Laid;
use crate::props::Display;
use crate::tree::BoxTree;

/// Pre-layout pass: slices parent grid explicit tracks, named lines, named areas, and inherited
/// gaps into each subgrid in top-down tree order (supporting nested subgrids).
pub(crate) fn resolve_subgrids(tree: &mut BoxTree) -> bool {
    let mut changed = false;
    for index in 0..tree.boxes.len() {
        let subgrid = tree.boxes[index].props.subgrid;
        if subgrid == [false; 2] {
            continue;
        }
        let Some(parent) = tree.boxes[index].parent() else {
            continue;
        };
        if !matches!(
            tree.boxes[parent].props.display,
            Display::Grid | Display::InlineGrid
        ) {
            continue;
        }
        let Ok(parent_style) = tree.taffy.style(tree.boxes[parent].taffy).cloned() else {
            continue;
        };
        let taffy_node = tree.boxes[index].taffy;
        let Ok(current) = tree.taffy.style(taffy_node).cloned() else {
            continue;
        };
        let own_gap = tree.boxes[index].props.subgrid_own_gap();
        let mut style = current.clone();
        let mut col_slice: Option<(usize, usize)> = None;
        let mut row_slice: Option<(usize, usize)> = None;

        if subgrid[0] {
            let (tracks, parent_names) = expand_tracks_and_names(
                &parent_style.grid_template_columns,
                &parent_style.grid_template_column_names,
            );
            let (s, e) = subgrid_slice_range(
                &current.grid_column,
                tracks.len(),
                &parent_names,
                parent_style.grid_template_areas.as_ref(),
                true,
            );
            if e > s {
                col_slice = Some((s, e));
                style.grid_template_columns = tracks[s..e]
                    .iter()
                    .copied()
                    .map(GridTemplateComponent::Single)
                    .collect();
                let merged =
                    merge_line_names(&parent_names, s, e, &current.grid_template_column_names);
                if !merged.iter().all(Vec::is_empty) {
                    style.grid_template_column_names = merged;
                }
                if !own_gap[0] {
                    style.gap.width = parent_style.gap.width;
                }
            }
        }
        if subgrid[1] {
            let (tracks, parent_names) = expand_tracks_and_names(
                &parent_style.grid_template_rows,
                &parent_style.grid_template_row_names,
            );
            let (s, e) = subgrid_slice_range(
                &current.grid_row,
                tracks.len(),
                &parent_names,
                parent_style.grid_template_areas.as_ref(),
                false,
            );
            if e > s {
                row_slice = Some((s, e));
                style.grid_template_rows = tracks[s..e]
                    .iter()
                    .copied()
                    .map(GridTemplateComponent::Single)
                    .collect();
                let merged =
                    merge_line_names(&parent_names, s, e, &current.grid_template_row_names);
                if !merged.iter().all(Vec::is_empty) {
                    style.grid_template_row_names = merged;
                }
                if !own_gap[1] {
                    style.gap.height = parent_style.gap.height;
                }
            }
        }
        if style.grid_template_areas.is_none()
            && let Some(parent_areas) = parent_style.grid_template_areas.as_ref()
            && let Some(inherited) = slice_areas(parent_areas, col_slice, row_slice)
        {
            style.grid_template_areas = Some(inherited);
        }
        if style != current {
            changed |= tree.taffy.set_style(taffy_node, style).is_ok();
        }
    }
    changed
}

/// Post-first-layout pass: aligns subgrid track sizes to the parent grid's resolved pixel track
/// sizes, subtracting the subgrid's own margin, border, and padding from its outer tracks so
/// interior subgrid grid lines align with the parent grid's lines (CSS Grid 2 §2.5).
pub(crate) fn refine_subgrids(tree: &mut BoxTree, laid: &Laid) -> bool {
    let mut changed = false;
    for index in 0..tree.boxes.len() {
        let subgrid = tree.boxes[index].props.subgrid;
        if subgrid == [false; 2] {
            continue;
        }
        let Some(parent) = tree.boxes[index].parent() else {
            continue;
        };
        if !matches!(
            tree.boxes[parent].props.display,
            Display::Grid | Display::InlineGrid
        ) {
            continue;
        }
        let parent_taffy = tree.boxes[parent].taffy;
        let Some((logical_cols, logical_rows)) = tree.taffy.grid_tracks(parent_taffy).cloned()
        else {
            continue;
        };
        let Ok(parent_style) = tree.taffy.style(parent_taffy).cloned() else {
            continue;
        };
        let parent_wm = parent_style.writing_mode;
        let parent_dir = parent_style.direction;
        let (phys_x_tracks, phys_y_tracks) = if parent_wm.is_vertical() {
            (logical_rows, logical_cols)
        } else {
            (logical_cols, logical_rows)
        };
        let taffy_node = tree.boxes[index].taffy;
        let Ok(current) = tree.taffy.style(taffy_node).cloned() else {
            continue;
        };
        let Ok(sub_layout) = tree.taffy.layout(taffy_node).copied() else {
            continue;
        };
        let [bt, br, bb, bl] = laid.border[index];
        let [pt, pr, pb, pl] = laid.padding[index];
        let m = sub_layout.margin;
        let mut style = current.clone();
        let mut axis_changed = false;

        if subgrid[0] {
            let (_, parent_names) = expand_tracks_and_names(
                &parent_style.grid_template_columns,
                &parent_style.grid_template_column_names,
            );
            let explicit_total = phys_x_tracks.explicit;
            let (s, e) = subgrid_slice_range(
                &current.grid_column,
                explicit_total,
                &parent_names,
                parent_style.grid_template_areas.as_ref(),
                true,
            );
            let start_idx = phys_x_tracks.explicit_start + s;
            let end_idx = (phys_x_tracks.explicit_start + e).min(phys_x_tracks.sizes.len());
            if end_idx > start_idx {
                let reversed = parent_wm.physical_x_direction(parent_dir) == taffy::Direction::Rtl;
                let (mbp_start, mbp_end) = if reversed {
                    (m.right + br + pr, m.left + bl + pl)
                } else {
                    (m.left + bl + pl, m.right + br + pr)
                };
                let adjusted = adjust_subgrid_track_sizes(
                    &phys_x_tracks.sizes[start_idx..end_idx],
                    mbp_start,
                    mbp_end,
                );
                if tracks_differ(&current.grid_template_columns, &adjusted) {
                    style.grid_template_columns = adjusted
                        .into_iter()
                        .map(|sz| GridTemplateComponent::Single(length(sz)))
                        .collect();
                    axis_changed = true;
                }
            }
        }
        if subgrid[1] {
            let (_, parent_names) = expand_tracks_and_names(
                &parent_style.grid_template_rows,
                &parent_style.grid_template_row_names,
            );
            let explicit_total = phys_y_tracks.explicit;
            let (s, e) = subgrid_slice_range(
                &current.grid_row,
                explicit_total,
                &parent_names,
                parent_style.grid_template_areas.as_ref(),
                false,
            );
            let start_idx = phys_y_tracks.explicit_start + s;
            let end_idx = (phys_y_tracks.explicit_start + e).min(phys_y_tracks.sizes.len());
            if end_idx > start_idx {
                let reversed = parent_wm.physical_y_direction(parent_dir) == taffy::Direction::Rtl;
                let (mbp_start, mbp_end) = if reversed {
                    (m.bottom + bb + pb, m.top + bt + pt)
                } else {
                    (m.top + bt + pt, m.bottom + bb + pb)
                };
                let adjusted = adjust_subgrid_track_sizes(
                    &phys_y_tracks.sizes[start_idx..end_idx],
                    mbp_start,
                    mbp_end,
                );
                if tracks_differ(&current.grid_template_rows, &adjusted) {
                    style.grid_template_rows = adjusted
                        .into_iter()
                        .map(|sz| GridTemplateComponent::Single(length(sz)))
                        .collect();
                    axis_changed = true;
                }
            }
        }

        if axis_changed && tree.taffy.set_style(taffy_node, style).is_ok() {
            changed = true;
        }
    }
    changed
}

fn adjust_subgrid_track_sizes(parent_sizes: &[f32], mbp_start: f32, mbp_end: f32) -> Vec<f32> {
    let mut out = parent_sizes.to_vec();
    if let Some(first) = out.first_mut() {
        *first = (*first - mbp_start).max(0.);
    }
    if let Some(last) = out.last_mut() {
        *last = (*last - mbp_end).max(0.);
    }
    out
}

fn tracks_differ(current: &[GridTemplateComponent<String>], target: &[f32]) -> bool {
    if current.len() != target.len() {
        return true;
    }
    current.iter().zip(target).any(|(comp, &want)| match comp {
        GridTemplateComponent::Single(tr) => {
            let min_raw = tr.min.into_raw();
            let max_raw = tr.max.into_raw();
            min_raw.tag() != taffy::CompactLength::LENGTH_TAG
                || max_raw.tag() != taffy::CompactLength::LENGTH_TAG
                || (min_raw.value() - want).abs() > 0.01
                || (max_raw.value() - want).abs() > 0.01
        }
        GridTemplateComponent::Repeat(_) => true,
    })
}

fn expand_tracks_and_names(
    components: &[GridTemplateComponent<String>],
    names: &[Vec<String>],
) -> (Vec<TrackSizingFunction>, Vec<Vec<String>>) {
    let mut out_tracks = Vec::new();
    let mut out_names: Vec<Vec<String>> = vec![Vec::new()];
    let push_names = |dst: &mut Vec<String>, src: &[String]| {
        for name in src {
            if !dst.contains(name) {
                dst.push(name.clone());
            }
        }
    };
    for (idx, comp) in components.iter().enumerate() {
        if let Some(before) = names.get(idx)
            && let Some(slot) = out_names.last_mut()
        {
            push_names(slot, before);
        }
        match comp {
            GridTemplateComponent::Single(track) => {
                out_tracks.push(*track);
                out_names.push(Vec::new());
            }
            GridTemplateComponent::Repeat(rep) => {
                let count = match rep.count {
                    RepetitionCount::Count(n) => n as usize,
                    RepetitionCount::AutoFill | RepetitionCount::AutoFit => 1,
                };
                for _ in 0..count {
                    if let Some(first) = rep.line_names.first()
                        && let Some(slot) = out_names.last_mut()
                    {
                        push_names(slot, first);
                    }
                    for (t_idx, &track) in rep.tracks.iter().enumerate() {
                        out_tracks.push(track);
                        let mut next_slot = Vec::new();
                        if let Some(after) = rep.line_names.get(t_idx + 1) {
                            push_names(&mut next_slot, after);
                        }
                        out_names.push(next_slot);
                    }
                }
            }
        }
    }
    if let Some(last) = names.get(components.len())
        && let Some(slot) = out_names.last_mut()
    {
        push_names(slot, last);
    }
    (out_tracks, out_names)
}

fn merge_line_names(
    parent_names: &[Vec<String>],
    start: usize,
    end: usize,
    own_names: &[Vec<String>],
) -> Vec<Vec<String>> {
    let line_count = (end - start) + 1;
    let mut merged = Vec::with_capacity(line_count);
    for i in 0..line_count {
        let mut slot = parent_names.get(start + i).cloned().unwrap_or_default();
        if let Some(own) = own_names.get(i) {
            for name in own {
                if !slot.contains(name) {
                    slot.push(name.clone());
                }
            }
        }
        merged.push(slot);
    }
    merged
}

fn slice_areas(
    parent: &GridTemplateAreas<String>,
    col_slice: Option<(usize, usize)>,
    row_slice: Option<(usize, usize)>,
) -> Option<GridTemplateAreas<String>> {
    let (cs, ce) = col_slice.unwrap_or((0, parent.column_count as usize));
    let (rs, re) = row_slice.unwrap_or((0, parent.row_count as usize));
    if ce <= cs || re <= rs {
        return None;
    }
    let cs1 = cs as u16 + 1;
    let ce1 = ce as u16 + 1;
    let rs1 = rs as u16 + 1;
    let re1 = re as u16 + 1;
    let mut areas = Vec::new();
    for area in &parent.areas {
        let a_cs = area.column_start.max(cs1);
        let a_ce = area.column_end.min(ce1);
        let a_rs = area.row_start.max(rs1);
        let a_re = area.row_end.min(re1);
        if a_ce > a_cs && a_re > a_rs {
            areas.push(GridTemplateArea {
                name: area.name.clone(),
                column_start: a_cs - cs as u16,
                column_end: a_ce - cs as u16,
                row_start: a_rs - rs as u16,
                row_end: a_re - rs as u16,
            });
        }
    }
    if areas.is_empty() {
        return None;
    }
    Some(GridTemplateAreas {
        areas,
        column_count: (ce - cs) as u16,
        row_count: (re - rs) as u16,
    })
}

fn resolve_named_line(
    name: &str,
    nth: i16,
    parent_names: &[Vec<String>],
    parent_areas: Option<&GridTemplateAreas<String>>,
    is_column: bool,
    total: usize,
    is_end: bool,
) -> Option<usize> {
    let mut matches: Vec<usize> = Vec::new();
    for (idx, line_names) in parent_names.iter().enumerate() {
        if line_names.iter().any(|n| n == name) {
            matches.push(idx.min(total));
        }
    }
    if let Some(areas) = parent_areas {
        for area in &areas.areas {
            let (start, end) = if is_column {
                (area.column_start, area.column_end)
            } else {
                (area.row_start, area.row_end)
            };
            if name == format!("{}-start", area.name) || (!is_end && name == area.name) {
                let idx = (start as usize).saturating_sub(1).min(total);
                if !matches.contains(&idx) {
                    matches.push(idx);
                }
            }
            if name == format!("{}-end", area.name) || (is_end && name == area.name) {
                let idx = (end as usize).saturating_sub(1).min(total);
                if !matches.contains(&idx) {
                    matches.push(idx);
                }
            }
        }
    }
    matches.sort_unstable();
    if matches.is_empty() || nth == 0 {
        return None;
    }
    if nth > 0 {
        matches.get((nth as usize).saturating_sub(1)).copied()
    } else {
        let from_back = (-nth) as usize;
        matches
            .len()
            .checked_sub(from_back)
            .and_then(|i| matches.get(i).copied())
    }
}

fn subgrid_slice_range(
    line: &taffy::Line<GridPlacement<String>>,
    total: usize,
    parent_names: &[Vec<String>],
    parent_areas: Option<&GridTemplateAreas<String>>,
    is_column: bool,
) -> (usize, usize) {
    if total == 0 {
        return (0, 0);
    }
    let resolve_line = |p: &GridPlacement<String>, is_end: bool| -> Option<usize> {
        match p {
            GridPlacement::Line(l) => {
                let raw = l.as_i16();
                if raw > 0 {
                    Some((raw as usize).saturating_sub(1).min(total))
                } else if raw < 0 {
                    Some(((total as i32 + 1) + i32::from(raw)).clamp(0, total as i32) as usize)
                } else {
                    None
                }
            }
            GridPlacement::NamedLine(name, nth) => resolve_named_line(
                name,
                *nth,
                parent_names,
                parent_areas,
                is_column,
                total,
                is_end,
            ),
            _ => None,
        }
    };
    let span_of = |p: &GridPlacement<String>| -> Option<usize> {
        match p {
            GridPlacement::Span(n) => Some(*n as usize),
            _ => None,
        }
    };
    let start_line = resolve_line(&line.start, false);
    let end_line = resolve_line(&line.end, true);
    let (start, end) = match (start_line, end_line) {
        (Some(s), Some(e)) => {
            if e > s {
                (s, e)
            } else if s > e {
                (e, s)
            } else {
                (s, (s + 1).min(total))
            }
        }
        (Some(s), None) => {
            let e = match &line.end {
                GridPlacement::Span(n) => (s + *n as usize).min(total),
                GridPlacement::NamedSpan(name, count) => {
                    find_named_span_end(s, name, *count, parent_names, total)
                }
                _ => (s + 1).min(total),
            };
            (s, e)
        }
        (None, Some(e)) => {
            let s = match &line.start {
                GridPlacement::Span(n) => e.saturating_sub(*n as usize),
                GridPlacement::NamedSpan(name, count) => {
                    find_named_span_start(e, name, *count, parent_names)
                }
                _ => e.saturating_sub(1),
            };
            (s, e)
        }
        (None, None) => {
            let s = 0;
            let e = span_of(&line.end)
                .or_else(|| span_of(&line.start))
                .map(|n| n.min(total))
                .unwrap_or(total);
            (s, e)
        }
    };
    if end > start {
        (start, end)
    } else {
        (0, total)
    }
}

fn find_named_span_end(
    start: usize,
    name: &str,
    count: u16,
    parent_names: &[Vec<String>],
    total: usize,
) -> usize {
    let mut seen = 0u16;
    for (idx, names) in parent_names.iter().enumerate().skip(start + 1) {
        if names.iter().any(|n| n == name) {
            seen += 1;
            if seen >= count {
                return idx.min(total);
            }
        }
    }
    total
}

fn find_named_span_start(
    end: usize,
    name: &str,
    count: u16,
    parent_names: &[Vec<String>],
) -> usize {
    let mut seen = 0u16;
    for idx in (0..end).rev() {
        if parent_names
            .get(idx)
            .is_some_and(|names| names.iter().any(|n| n == name))
        {
            seen += 1;
            if seen >= count {
                return idx;
            }
        }
    }
    0
}

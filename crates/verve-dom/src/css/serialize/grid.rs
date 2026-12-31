use super::*;

/// One `<grid-line>`: `span`, the number and the name, in that order; a `span 1` with a name
/// has no number.
pub(super) fn grid_line(parts: &[String]) -> Option<String> {
    if let [one] = parts
        && one.eq_ignore_ascii_case("auto")
    {
        return Some("auto".to_owned());
    }
    let (mut span, mut number, mut name) = (false, None, None);
    for part in parts {
        if part.eq_ignore_ascii_case("span") {
            span = true;
        } else if let Some(n) = plain_number(part) {
            number = Some(number_text(n));
        } else if let Some(math) = math(part) {
            number = Some(math);
        } else if part.contains('(') {
            return None;
        } else {
            name = Some(part.clone());
        }
    }
    if span && number.as_deref() == Some("1") && name.is_some() {
        number = None;
    }
    let mut out = Vec::new();
    if span {
        out.push("span".to_owned());
    }
    out.extend(number);
    out.extend(name);
    Some(out.join(" "))
}

fn is_line_name(line: &str) -> bool {
    !line.contains(' ') && line != "auto" && plain_number(line).is_none()
}

/// `grid-row`, `grid-column` (`count` 2) and `grid-area` (4): the lines, those left out at the
/// end that would be filled in as they are.
pub(super) fn grid_lines(parts: &[String], count: usize) -> Option<String> {
    let lines: Vec<String> = by_slashes(parts)
        .into_iter()
        .map(grid_line)
        .collect::<Option<_>>()?;
    if lines.is_empty() || lines.len() > count {
        return None;
    }
    let fill = |of: &str| {
        if is_line_name(of) {
            of.to_owned()
        } else {
            "auto".to_owned()
        }
    };
    let mut lines = lines;
    if count == 2 {
        if lines.len() == 2 && lines[1] == fill(&lines[0]) {
            lines.pop();
        }
    } else {
        loop {
            let n = lines.len();
            let filled = match n {
                4 => fill(&lines[1]),
                3 | 2 => fill(&lines[0]),
                _ => break,
            };
            if lines[n - 1] != filled {
                break;
            }
            lines.pop();
        }
    }
    Some(lines.join(" / "))
}

/// Grid track lists omit empty line-name groups, combine adjacent names and normalize tracks.
pub(super) fn grid_template(parts: &[String]) -> Option<String> {
    let lower: Vec<String> = parts.iter().map(|part| part.to_ascii_lowercase()).collect();
    if matches!(lower.as_slice(), [a, slash, b] if a == "none" && slash == "/" && b == "none") {
        return Some("none".to_owned());
    }
    if lower.first().is_some_and(|part| part == "subgrid") {
        let out: Vec<String> = parts
            .iter()
            .map(|part| {
                match part
                    .strip_prefix('[')
                    .and_then(|part| part.strip_suffix(']'))
                {
                    Some(inner) => format!(
                        "[{}]",
                        inner.split_whitespace().collect::<Vec<_>>().join(" ")
                    ),
                    None => part.to_ascii_lowercase(),
                }
            })
            .collect();
        return Some(out.join(" "));
    }
    let mut out: Vec<String> = Vec::new();
    for part in parts {
        if let Some(inner) = part
            .strip_prefix('[')
            .and_then(|part| part.strip_suffix(']'))
        {
            let names: Vec<&str> = inner.split_whitespace().collect();
            if names.is_empty() {
                continue;
            }
            if let Some(last) = out.last_mut()
                && last.starts_with('[')
            {
                last.pop();
                for name in names {
                    last.push(' ');
                    last.push_str(name);
                }
                last.push(']');
            } else {
                out.push(format!("[{}]", names.join(" ")));
            }
        } else if let Some(repeat) = grid_repeat(part) {
            out.push(repeat);
        } else if part.eq_ignore_ascii_case("auto")
            && out.last().is_some_and(|part| part.starts_with(['"', '\'']))
        {
            continue;
        } else if part.starts_with(['"', '\'']) {
            out.push(string_text(&string_value(part)?));
        } else {
            out.push(length_text(part));
        }
    }
    Some(out.join(" "))
}

fn grid_repeat(part: &str) -> Option<String> {
    let open = part.find('(')?;
    if !part[..open].eq_ignore_ascii_case("repeat") || !part.ends_with(')') {
        return None;
    }
    let arguments = crate::css::syntax::split_outside(&part[open + 1..part.len() - 1], ',');
    let [count, tracks] = arguments.as_slice() else {
        return None;
    };
    let tracks = grid_template(&parts(tracks.trim()))?;
    Some(format!(
        "repeat({}, {})",
        count.trim().to_ascii_lowercase(),
        tracks
    ))
}

/// Parse and serialize named areas, including null-cell runs and rectangularity.
pub(super) fn grid_template_areas(value: &str) -> Option<String> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("none") {
        return Some("none".to_owned());
    }
    let mut rows = Vec::new();
    let mut remaining = value;
    let mut width = None;
    let mut areas = std::collections::HashMap::<String, (usize, usize, usize, usize, usize)>::new();
    loop {
        remaining = remaining.trim_start_matches([' ', '\t', '\n', '\r', '\x0c']);
        if let Some(comment) = remaining.strip_prefix("/*") {
            remaining = comment.get(comment.find("*/")? + 2..)?;
            continue;
        }
        if remaining.is_empty() {
            break;
        }
        let quote = remaining
            .chars()
            .next()
            .filter(|character| matches!(*character, '"' | '\''))?;
        let mut escaped = false;
        let mut end = None;
        for (offset, character) in remaining.char_indices().skip(1) {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == quote {
                end = Some(offset + character.len_utf8());
                break;
            } else if matches!(character, '\n' | '\r' | '\x0c') {
                return None;
            }
        }
        let end = end?;
        let row = string_value(&remaining[..end])?;
        remaining = &remaining[end..];
        let cells = area_cells(&row)?;
        if cells.is_empty() || width.is_some_and(|width| width != cells.len()) {
            return None;
        }
        width = Some(cells.len());
        let row_index = rows.len();
        for (column, cell) in cells
            .iter()
            .enumerate()
            .filter(|(_, cell)| cell.as_str() != ".")
        {
            let bounds = areas
                .entry(cell.clone())
                .or_insert((row_index, row_index, column, column, 0));
            bounds.1 = row_index;
            bounds.2 = bounds.2.min(column);
            bounds.3 = bounds.3.max(column);
            bounds.4 += 1;
        }
        rows.push(string_text(&cells.join(" ")));
    }
    if areas.values().any(|&(top, bottom, left, right, count)| {
        (bottom - top + 1).checked_mul(right - left + 1) != Some(count)
    }) {
        return None;
    }
    (!rows.is_empty()).then(|| rows.join(" "))
}

fn area_cells(row: &str) -> Option<Vec<String>> {
    let mut cells = Vec::new();
    let mut characters = row.chars().peekable();
    while let Some(character) = characters.next() {
        if matches!(character, ' ' | '\t' | '\n' | '\r' | '\x0c') {
            continue;
        }
        if character == '.' {
            while characters.next_if_eq(&'.').is_some() {}
            cells.push(".".to_owned());
        } else if character.is_ascii_alphanumeric()
            || matches!(character, '-' | '_')
            || !character.is_ascii()
        {
            let mut name = String::from(character);
            while characters.peek().is_some_and(|next| {
                next.is_ascii_alphanumeric() || matches!(*next, '-' | '_') || !next.is_ascii()
            }) {
                name.push(characters.next()?);
            }
            cells.push(name);
        } else {
            return None;
        }
    }
    Some(cells)
}

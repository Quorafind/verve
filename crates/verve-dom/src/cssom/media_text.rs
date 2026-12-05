//! Media query lists as CSSOM keeps and writes them (CSSOM § 4.2, "serialize a media query
//! list"): each query on its own, its media type and feature names in lower case, the spacing
//! made regular, an `all and` in front of features left out, and a query that does not parse
//! kept as `not all`.

/// The queries of `text`, each written as CSSOM writes it; an empty list for blank text.
pub fn parse_media_list(text: &str) -> Vec<String> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    split_top_level(text, ',')
        .into_iter()
        .map(|query| canonical_query(query).unwrap_or_else(|| "not all".to_owned()))
        .collect()
}

/// One query as CSSOM writes it, or `None` when it is not one.
pub fn parse_medium(text: &str) -> Option<String> {
    canonical_query(text)
}

/// A media query list written out: its queries between `, `.
pub fn media_text(queries: &[String]) -> String {
    queries.join(", ")
}

fn split_top_level(text: &str, at: char) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut quote = None;
    let mut start = 0;
    let mut escaped = false;
    for (index, c) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, c) {
            (_, '\\') => escaped = true,
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '(' | '[' | '{') => depth += 1,
            (None, ')' | ']' | '}') => depth = depth.saturating_sub(1),
            (None, c) if c == at && depth == 0 => {
                out.push(&text[start..index]);
                start = index + c.len_utf8();
            }
            _ => {}
        }
    }
    out.push(&text[start..]);
    out
}

/// The words and parenthesized groups of a query, comments taken out.
fn pieces(text: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut at = 0;
    while at < chars.len() {
        let c = chars[at];
        if c.is_whitespace() {
            at += 1;
            continue;
        }
        if c == '/' && chars.get(at + 1) == Some(&'*') {
            at += 2;
            while at < chars.len() && !(chars[at] == '*' && chars.get(at + 1) == Some(&'/')) {
                at += 1;
            }
            at += 2;
            continue;
        }
        if c == '(' {
            let start = at;
            let mut depth = 0usize;
            while at < chars.len() {
                match chars[at] {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
                at += 1;
            }
            if at >= chars.len() {
                return None;
            }
            at += 1;
            out.push(chars[start..at].iter().collect());
            continue;
        }
        let start = at;
        while at < chars.len()
            && (chars[at].is_alphanumeric()
                || matches!(chars[at], '-' | '_')
                || !chars[at].is_ascii())
        {
            at += 1;
        }
        if at == start {
            return None;
        }
        out.push(chars[start..at].iter().collect());
    }
    Some(out)
}

fn is_ident(word: &str) -> bool {
    let mut chars = word.chars();
    match chars.next() {
        Some('-') => chars
            .next()
            .is_some_and(|c| c.is_alphabetic() || c == '_' || c == '-'),
        Some(c) => c.is_alphabetic() || c == '_' || !c.is_ascii(),
        None => false,
    }
}

/// A `( … )` group written out: a feature (`(color)`, `(max-width: 10px)`, `(width >= 5px)`)
/// or a condition of groups (`((color) and (hover))`, `(not (color))`).
fn condition_group(group: &str) -> Option<String> {
    let inner = group.strip_prefix('(')?.strip_suffix(')')?.trim();
    if inner.is_empty() {
        return None;
    }
    if inner.starts_with('(') || inner.to_ascii_lowercase().starts_with("not ") {
        return condition(inner).map(|c| format!("({c})"));
    }
    if let Some((name, value)) = inner.split_once(':') {
        let name = name.trim();
        if !is_ident(name) {
            return None;
        }
        let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
        if value.is_empty() {
            return None;
        }
        return Some(format!("({}: {value})", name.to_ascii_lowercase()));
    }
    if inner.contains(['<', '>', '=']) {
        // A range: the operators written with a space either side.
        let mut out = String::new();
        let mut chars = inner.chars().peekable();
        while let Some(c) = chars.next() {
            if matches!(c, '<' | '>' | '=') {
                let mut op = c.to_string();
                if chars.peek() == Some(&'=') {
                    op.push('=');
                    chars.next();
                }
                out.push_str(&format!(" {op} "));
            } else {
                out.push(c);
            }
        }
        let words = out.split_whitespace().collect::<Vec<_>>();
        let words: Vec<String> = words
            .iter()
            .map(|w| {
                if is_ident(w) {
                    w.to_ascii_lowercase()
                } else {
                    (*w).to_owned()
                }
            })
            .collect();
        return Some(format!("({})", words.join(" ")));
    }
    if is_ident(inner) {
        return Some(format!("({})", inner.to_ascii_lowercase()));
    }
    None
}

/// A condition of groups joined by `and` / `or`, or `not` one group.
fn condition(text: &str) -> Option<String> {
    let words = pieces(text)?;
    let mut out = Vec::new();
    let mut expect_group = true;
    for (index, word) in words.iter().enumerate() {
        let lower = word.to_ascii_lowercase();
        if expect_group {
            if lower == "not" && index == 0 {
                out.push("not".to_owned());
                continue;
            }
            if !word.starts_with('(') {
                return None;
            }
            out.push(condition_group(word)?);
            expect_group = false;
        } else {
            if lower != "and" && lower != "or" {
                return None;
            }
            out.push(lower);
            expect_group = true;
        }
    }
    (!expect_group).then(|| out.join(" "))
}

fn canonical_query(text: &str) -> Option<String> {
    let words = pieces(text)?;
    let first = words.first()?;
    if first.starts_with('(')
        || first.eq_ignore_ascii_case("not") && words.get(1).is_some_and(|w| w.starts_with('('))
    {
        return condition(text);
    }
    let mut at = 0;
    let mut out = Vec::new();
    let lower = first.to_ascii_lowercase();
    if lower == "not" || lower == "only" {
        out.push(lower);
        at = 1;
    }
    let media_type = words.get(at)?;
    let media_type = media_type.to_ascii_lowercase();
    if !is_ident(&media_type)
        || matches!(media_type.as_str(), "and" | "or" | "not" | "only" | "layer")
    {
        return None;
    }
    at += 1;
    let rest = &words[at..];
    if rest.is_empty() {
        out.push(media_type);
        return Some(out.join(" "));
    }
    if !rest[0].eq_ignore_ascii_case("and") || rest.len() < 2 {
        return None;
    }
    let mut features = Vec::new();
    let mut expect_group = true;
    for word in &rest[1..] {
        if expect_group {
            if word.eq_ignore_ascii_case("not") {
                return None;
            }
            features.push(condition_group(word)?);
            expect_group = false;
        } else {
            if !word.eq_ignore_ascii_case("and") {
                return None;
            }
            features.push("and".to_owned());
            expect_group = true;
        }
    }
    if expect_group {
        return None;
    }
    // `all and (color)` is `(color)`; a `not` or `only` keeps its `all`.
    if !(out.is_empty() && media_type == "all") {
        out.push(media_type);
        out.push("and".to_owned());
    }
    out.extend(features);
    Some(out.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_are_written_as_cssom_writes_them() {
        let cases = [
            ("SCREEN", "screen"),
            ("  screen  ,  print  ", "screen, print"),
            ("NOT  PRINT", "not print"),
            ("screen, bad$, print", "screen, not all, print"),
            ("all and (color)", "(color)"),
            ("not all and (color)", "not all and (color)"),
            ("screen and (Color)", "screen and (color)"),
            (
                "print and (max-width:23px) and (max-width: 45px)",
                "print and (max-width: 23px) and (max-width: 45px)",
            ),
            ("(width>=600px)", "(width >= 600px)"),
            ("", ""),
        ];
        for (text, want) in cases {
            assert_eq!(media_text(&parse_media_list(text)), want, "{text}");
        }
    }
}

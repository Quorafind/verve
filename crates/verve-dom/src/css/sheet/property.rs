use super::{RegisteredProperty, raw_declarations};

/// Parses an `@property --name { syntax: "..."; inherits: true|false; initial-value: ...; }` rule.
pub(crate) fn parse_at_property(condition: &str, body: &str) -> Option<RegisteredProperty> {
    let name = condition.trim();
    if !name.starts_with("--") || name.len() <= 2 || name.chars().any(char::is_whitespace) {
        return None;
    }
    let mut syntax: Option<String> = None;
    let mut inherits: Option<bool> = None;
    let mut initial_value: Option<String> = None;
    for decl in raw_declarations(body) {
        match decl.name.as_str() {
            "syntax" => {
                let raw = decl.value.trim();
                let unquoted = raw
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .or_else(|| raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))?;
                syntax = Some(unquoted.trim().to_owned());
            }
            "inherits" => match decl.value.trim().to_ascii_lowercase().as_str() {
                "true" => inherits = Some(true),
                "false" => inherits = Some(false),
                _ => return None,
            },
            "initial-value" => {
                initial_value = Some(decl.value.trim().to_owned());
            }
            _ => {}
        }
    }
    let syntax = syntax?;
    let inherits = inherits?;
    if syntax != "*" && initial_value.is_none() {
        return None;
    }
    if let Some(init) = initial_value.as_deref()
        && !matches_property_syntax(&syntax, init)
    {
        return None;
    }
    Some(RegisteredProperty {
        name: name.to_owned(),
        syntax,
        inherits,
        initial_value,
    })
}

/// Basic CSS Properties & Values syntax validation for `@property` values.
pub(in crate::css) fn matches_property_syntax(syntax: &str, value: &str) -> bool {
    let syntax = syntax.trim();
    let value = value.trim();
    if syntax == "*" {
        return true;
    }
    if value.is_empty() {
        return false;
    }
    for alt in syntax.split('|') {
        let token = alt.trim().trim_end_matches(['+', '#']);
        if match_single_syntax(token, value) {
            return true;
        }
    }
    false
}

fn match_single_syntax(token: &str, value: &str) -> bool {
    match token {
        "*" => true,
        "<length>" => is_length_value(value),
        "<percentage>" => value
            .strip_suffix('%')
            .is_some_and(|n| n.trim().parse::<f32>().is_ok()),
        "<length-percentage>" => {
            is_length_value(value)
                || value
                    .strip_suffix('%')
                    .is_some_and(|n| n.trim().parse::<f32>().is_ok())
        }
        "<number>" => value.parse::<f32>().is_ok(),
        "<integer>" => value.parse::<i64>().is_ok(),
        "<color>" => crate::css::color::color(value).is_some(),
        "<angle>" => {
            let lower = value.to_ascii_lowercase();
            ["deg", "rad", "grad", "turn"].iter().any(|u| {
                lower
                    .strip_suffix(u)
                    .is_some_and(|n| n.parse::<f32>().is_ok())
            }) || value == "0"
        }
        "<time>" => {
            let lower = value.to_ascii_lowercase();
            ["ms", "s"].iter().any(|u| {
                lower
                    .strip_suffix(u)
                    .is_some_and(|n| n.parse::<f32>().is_ok())
            })
        }
        "<custom-ident>"
        | "<string>"
        | "<url>"
        | "<image>"
        | "<transform-function>"
        | "<transform-list>"
        | "<resolution>" => !value.is_empty(),
        literal => literal.eq_ignore_ascii_case(value),
    }
}

fn is_length_value(value: &str) -> bool {
    let lower = value.trim().to_ascii_lowercase();
    if lower == "0"
        || lower.starts_with("calc(")
        || lower.starts_with("min(")
        || lower.starts_with("max(")
        || lower.starts_with("clamp(")
    {
        return true;
    }
    const UNITS: &[&str] = &[
        "px", "em", "rem", "vw", "vh", "vmin", "vmax", "svw", "svh", "lvw", "lvh", "dvw", "dvh",
        "cm", "mm", "in", "pt", "pc", "q", "ch", "ex", "lh", "rlh", "cqw", "cqh", "cqi", "cqb",
    ];
    UNITS.iter().any(|u| {
        lower
            .strip_suffix(u)
            .is_some_and(|n| !n.is_empty() && n.parse::<f32>().is_ok())
    })
}

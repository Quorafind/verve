use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fmt::Write;

const PUBLIC_IDS: &[&str] = &[
    "-//W3C//DTD XHTML 1.0 Transitional//EN",
    "-//W3C//DTD XHTML 1.1//EN",
    "-//W3C//DTD XHTML 1.0 Strict//EN",
    "-//W3C//DTD XHTML 1.0 Frameset//EN",
    "-//W3C//DTD XHTML Basic 1.0//EN",
    "-//W3C//DTD XHTML 1.1 plus MathML 2.0//EN",
    "-//W3C//DTD XHTML 1.1 plus MathML 2.0 plus SVG 1.1//EN",
    "-//W3C//DTD MathML 2.0//EN",
    "-//WAPFORUM//DTD XHTML Mobile 1.0//EN",
    "-//WAPFORUM//DTD XHTML Mobile 1.1//EN",
    "-//WAPFORUM//DTD XHTML Mobile 1.2//EN",
];

fn whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

fn skip_space(bytes: &[u8], at: &mut usize) {
    while bytes.get(*at).is_some_and(|byte| whitespace(*byte)) {
        *at += 1;
    }
}

fn quoted<'a>(text: &'a str, at: &mut usize) -> Option<&'a str> {
    let bytes = text.as_bytes();
    let quote = *bytes.get(*at)?;
    if !matches!(quote, b'\'' | b'"') {
        return None;
    }
    *at += 1;
    let start = *at;
    while *bytes.get(*at)? != quote {
        *at += 1;
    }
    let value = &text[start..*at];
    *at += 1;
    Some(value)
}

fn subset_position(text: &str) -> Option<(usize, bool)> {
    let bytes = text.as_bytes();
    let mut at = usize::from(text.starts_with('\u{feff}')) * '\u{feff}'.len_utf8();
    loop {
        skip_space(bytes, &mut at);
        let rest = text.get(at..)?;
        if rest.starts_with("<!--") {
            at += rest.find("-->")? + 3;
        } else if rest.starts_with("<?") {
            at += rest.find("?>")? + 2;
        } else {
            break;
        }
    }
    if !text.get(at..)?.starts_with("<!DOCTYPE") {
        return None;
    }
    at += "<!DOCTYPE".len();
    if !bytes.get(at).is_some_and(|byte| whitespace(*byte)) {
        return None;
    }
    skip_space(bytes, &mut at);
    let name_start = at;
    while bytes
        .get(at)
        .is_some_and(|byte| !whitespace(*byte) && !matches!(byte, b'[' | b'>'))
    {
        at += 1;
    }
    if at == name_start || !bytes.get(at).is_some_and(|byte| whitespace(*byte)) {
        return None;
    }
    skip_space(bytes, &mut at);
    if !text.get(at..)?.starts_with("PUBLIC") {
        return None;
    }
    at += "PUBLIC".len();
    if !bytes.get(at).is_some_and(|byte| whitespace(*byte)) {
        return None;
    }
    skip_space(bytes, &mut at);
    let public = quoted(text, &mut at)?;
    let normalized = public
        .split_ascii_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if !PUBLIC_IDS.contains(&normalized.as_str())
        || !bytes.get(at).is_some_and(|byte| whitespace(*byte))
    {
        return None;
    }
    skip_space(bytes, &mut at);
    quoted(text, &mut at)?;
    skip_space(bytes, &mut at);
    match bytes.get(at)? {
        b'>' => Some((at, false)),
        b'[' => {
            at += 1;
            loop {
                let rest = bytes.get(at..)?;
                if rest.starts_with(b"<!--") {
                    at += text.get(at..)?.find("-->")? + 3;
                } else if rest.starts_with(b"<?") {
                    at += text.get(at..)?.find("?>")? + 2;
                } else {
                    match bytes.get(at)? {
                        b'\'' | b'"' => {
                            quoted(text, &mut at)?;
                        }
                        b']' => {
                            let end = at;
                            at += 1;
                            skip_space(bytes, &mut at);
                            return (bytes.get(at) == Some(&b'>')).then_some((end, true));
                        }
                        _ => at += 1,
                    }
                }
            }
        }
        _ => None,
    }
}

pub(super) fn with_local_subset(text: &str) -> Cow<'_, str> {
    let Some((position, has_subset)) = subset_position(text) else {
        return Cow::Borrowed(text);
    };
    let mut names = BTreeSet::new();
    for (at, _) in text.match_indices('&') {
        let rest = &text[at..];
        let name: String = rest[1..]
            .chars()
            .take_while(|character| character.is_ascii_alphanumeric())
            .collect();
        if name.is_empty() || !rest[1 + name.len()..].starts_with(';') {
            continue;
        }
        if matches!(name.as_str(), "amp" | "lt" | "gt" | "quot" | "apos") {
            continue;
        }
        if crate::html::named(&format!("{name};")).is_some() {
            names.insert(name);
        }
    }
    if names.is_empty() {
        return Cow::Borrowed(text);
    }
    let mut declarations = String::new();
    if !has_subset {
        declarations.push('[');
    }
    for name in names {
        let value = crate::html::named(&format!("{name};")).unwrap();
        write!(declarations, "<!ENTITY {name} \"").unwrap();
        for character in value.chars() {
            write!(declarations, "&#x{:X};", character as u32).unwrap();
        }
        declarations.push_str("\">");
    }
    if !has_subset {
        declarations.push(']');
    }
    let mut expanded = String::with_capacity(text.len() + declarations.len());
    expanded.push_str(&text[..position]);
    expanded.push_str(&declarations);
    expanded.push_str(&text[position..]);
    Cow::Owned(expanded)
}

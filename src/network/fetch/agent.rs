//! The headers `fetch` sends: a page's request spells them as the page gave them, and a hop
//! keeps one value per name. The agent itself, and the retry of a request whose pooled
//! connection was closed, are the node client's and live with it (`native`).

/// `wire`'s names as a page's request sends them: as the page gave them (`spelled`), and the
/// browser's own as Chromium writes them, each word capitalised. Lower-cased elsewhere.
pub(super) fn spelled(
    wire: &[(String, String)],
    spelled: Option<&[String]>,
) -> Vec<(String, String)> {
    let Some(spelled) = spelled else {
        return wire.to_vec();
    };
    let chromium = |name: &str| {
        name.split('-')
            .map(|word| {
                let mut chars = word.chars();
                chars.next().map_or(String::new(), |first| {
                    first.to_ascii_uppercase().to_string() + chars.as_str()
                })
            })
            .collect::<Vec<_>>()
            .join("-")
    };
    wire.iter()
        .map(|(name, value)| {
            let given = spelled.iter().find(|s| s.eq_ignore_ascii_case(name));
            (
                given.cloned().unwrap_or_else(|| chromium(name)),
                value.clone(),
            )
        })
        .collect()
}

/// `headers` as the object `http.request` is given holds them: a name given twice is one header,
/// at the place of its first, with the value of its last.
pub(super) fn merged(headers: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut kept: Vec<(String, String)> = Vec::with_capacity(headers.len());
    for (name, value) in headers {
        match kept.iter_mut().find(|(known, _)| *known == name) {
            Some(held) => held.1 = value,
            None => kept.push((name, value)),
        }
    }
    kept
}

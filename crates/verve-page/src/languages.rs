//! The languages websites are asked for: what the user chose in the system's settings, spelled the
//! way sites know them.

/// The languages of the system's settings, the preferred one first, as the system spells them:
/// `zh-Hans-CN` on macOS, `zh-CN` on Windows, `zh-CN` for a `LANG` of `zh_CN.UTF-8`.
pub fn system() -> Vec<String> {
    sys_locale::get_locales().collect()
}

/// `languages` as the list `navigator.languages` and `Accept-Language` give, separated by commas:
/// each as Chromium spells it, its language alone after the last of its regions, and English at
/// the end for a site that has none of them. English alone when there is nothing to go by.
pub fn for_pages(languages: &[String]) -> String {
    let mut tags: Vec<String> = Vec::new();
    for tag in languages.iter().filter_map(|tag| as_sites_know(tag)) {
        if !tags.contains(&tag) {
            tags.push(tag);
        }
        if tags.len() == 8 {
            break;
        }
    }
    let base = |tag: &str| tag.split('-').next().unwrap_or(tag).to_owned();
    let mut list: Vec<String> = Vec::new();
    for (at, tag) in tags.iter().enumerate() {
        let language = base(tag);
        list.push(tag.clone());
        let last = !tags[at + 1..].iter().any(|later| base(later) == language);
        if last && !tags.contains(&language) {
            list.push(language);
        }
    }
    if list.is_empty() {
        list.push("en-US".into());
    }
    if !list.iter().any(|tag| tag == "en") {
        list.push("en".into());
    }
    list.join(",")
}

/// One system language as sites know it; `None` for what is no language (`C`, `POSIX`).
///
/// macOS joins the language and the region of the formats, so English in China is `en-CN`, which
/// no site has: only the regions English is spoken in stay. Chinese goes by its script.
fn as_sites_know(tag: &str) -> Option<String> {
    let tag = tag.split(['.', '@']).next().unwrap_or(tag);
    let mut parts = tag.split(['-', '_']);
    let language = parts.next()?.to_ascii_lowercase();
    let letters = |part: &str| part.bytes().all(|b| b.is_ascii_alphabetic());
    if !matches!(language.len(), 2 | 3) || !letters(&language) {
        return None;
    }
    let (mut script, mut region) = (None, None);
    for part in parts {
        match part.len() {
            4 if letters(part) && script.is_none() => {
                let (first, rest) = part.split_at(1);
                script = Some(first.to_ascii_uppercase() + &rest.to_ascii_lowercase());
            }
            2 if letters(part) => region = Some(part.to_ascii_uppercase()),
            3 if part.bytes().all(|b| b.is_ascii_digit()) => region = Some(part.to_owned()),
            // A variant or an extension, which no site chooses its pages by.
            _ => break,
        }
    }
    let region = region.as_deref();
    match language.as_str() {
        "zh" => {
            let hong_kong = matches!(region, Some("HK" | "MO"));
            let traditional = match script.as_deref() {
                Some(script) => script == "Hant",
                None => hong_kong || region == Some("TW"),
            };
            return Some(match (traditional, hong_kong) {
                (true, true) => "zh-HK".into(),
                (true, false) => "zh-TW".into(),
                (false, _) => "zh-CN".into(),
            });
        }
        "en" => {
            const SPOKEN: [&str; 10] = ["AU", "CA", "GB", "IE", "IN", "NZ", "PH", "SG", "US", "ZA"];
            let region = region.filter(|region| SPOKEN.contains(region));
            return Some(format!("en-{}", region.unwrap_or("US")));
        }
        _ => {}
    }
    let mut known = language;
    for part in [script.as_deref(), region].into_iter().flatten() {
        known.push('-');
        known.push_str(part);
    }
    Some(known)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(system: &[&str]) -> String {
        let system: Vec<_> = system.iter().map(|&tag| tag.to_owned()).collect();
        for_pages(&system)
    }

    #[test]
    fn a_system_language_is_spelled_the_way_sites_know_it() {
        assert_eq!(list(&["zh-Hans-CN", "en-CN"]), "zh-CN,zh,en-US,en");
        assert_eq!(list(&["zh_CN.UTF-8"]), "zh-CN,zh,en");
        assert_eq!(list(&["zh-Hans-US"]), "zh-CN,zh,en");
        assert_eq!(list(&["zh-Hant-HK", "zh-Hant-TW"]), "zh-HK,zh-TW,zh,en");
        assert_eq!(list(&["zh-TW"]), "zh-TW,zh,en");
        assert_eq!(list(&["en-GB"]), "en-GB,en");
        assert_eq!(list(&["de-DE", "en-US"]), "de-DE,de,en-US,en");
        assert_eq!(list(&["sr-latn-RS"]), "sr-Latn-RS,sr,en");
        assert_eq!(list(&["es-419"]), "es-419,es,en");
    }

    #[test]
    fn a_language_is_listed_once_and_what_is_none_is_left_out() {
        assert_eq!(list(&["en-CN", "en-US", "ja"]), "en-US,en,ja");
        assert_eq!(list(&["C", "POSIX", ""]), "en-US,en");
        assert_eq!(list(&[]), "en-US,en");
        // The system's own answer is one of these, whatever it is.
        assert!(verve::set_default_languages(&list(&["fr-FR"])));
        assert_eq!(verve::default_languages(), "fr-FR,fr,en");
        assert!(verve::set_default_languages(&for_pages(&system())));
        assert!(!verve::set_default_languages("en\r\nHost: other"));
        assert!(verve::set_default_languages("en-US,en"));
    }
}

//! Which picture an `<img>` shows and which addresses a page's styles ask for: `srcset`, `sizes`
//! and `<picture>` (HTML, "updating the image data"), and the `url()`s of `background-image` and
//! `list-style-image`.
//!
//! The choice is made from the viewport and the pixel density the document was given, with no
//! layout, as the HTML algorithm has it. The rule for the density is the specification's: the
//! first candidate whose density reaches the screen's, else the densest one.

use crate::css::split_slices;
use crate::css::{Environment, MediaQuery, length_calc};
use crate::dom::{Dom, NodeId};
use crate::state::State;

/// One entry of a `srcset`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Candidate {
    pub url: String,
    /// The `Nx` descriptor.
    pub density: Option<f32>,
    /// The `Nw` descriptor.
    pub width: Option<f32>,
}

/// The entries of `srcset`: a URL, then descriptors up to the next comma.
pub(crate) fn parse_srcset(text: &str) -> Vec<Candidate> {
    let mut found = Vec::new();
    let mut rest = text;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ',');
        if rest.is_empty() {
            return found;
        }
        let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let (url, after) = rest.split_at(end);
        let trimmed = url.trim_end_matches(',');
        // A URL that ends in commas has no descriptors: the commas end the entry.
        let (descriptors, next) = if trimmed.len() < url.len() {
            ("", after)
        } else {
            let stop = comma_outside_parens(after).unwrap_or(after.len());
            (&after[..stop], &after[stop..])
        };
        rest = next;
        let mut candidate = Candidate {
            url: trimmed.to_owned(),
            density: None,
            width: None,
        };
        let mut valid = true;
        for token in descriptors.split_ascii_whitespace() {
            let (number, unit) = token.split_at(token.len() - 1);
            let value = number.parse::<f32>().ok().filter(|v| *v > 0.);
            match (unit, value) {
                ("x", Some(v)) if candidate.density.is_none() && candidate.width.is_none() => {
                    candidate.density = Some(v);
                }
                ("w", Some(v)) if candidate.density.is_none() && candidate.width.is_none() => {
                    candidate.width = Some(v);
                }
                _ => valid = false,
            }
        }
        if valid && !candidate.url.is_empty() {
            found.push(candidate);
        }
    }
}

fn comma_outside_parens(text: &str) -> Option<usize> {
    let mut depth = 0_i32;
    for (at, c) in text.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            ',' if depth <= 0 => return Some(at),
            _ => {}
        }
    }
    None
}

/// The width the picture is laid out at for the `sizes` attribute: the first entry whose media
/// condition holds, `100vw` when none does.
fn slot_width(sizes: &str, env: &Environment) -> f32 {
    for entry in split_slices(sizes, |c| c == ',') {
        let entry = entry.trim();
        let pieces: Vec<&str> = split_slices(entry, char::is_whitespace)
            .into_iter()
            .filter(|piece| !piece.is_empty())
            .collect();
        let Some(length) = pieces.last().copied() else {
            continue;
        };
        let condition = &entry[..entry.len() - length.len()];
        let holds = condition.trim().is_empty() || MediaQuery::new(condition.trim()).matches(env);
        if !holds {
            continue;
        }
        if let Some(size) = length_calc(length, 16., 16., env) {
            return (size.px + size.percent * env.width / 100.).max(0.);
        }
    }
    env.width
}

/// The candidate to show: its address and the density it is shown at.
pub(crate) fn choose(
    fallback: Option<&str>,
    srcset: &str,
    sizes: &str,
    env: &Environment,
) -> Option<(String, f32)> {
    let list = parse_srcset(srcset);
    let slot = slot_width(sizes, env);
    let widths = list.iter().any(|c| c.width.is_some());
    let mut sized: Vec<(String, f32)> = list
        .into_iter()
        .map(|c| match (c.width, c.density) {
            (Some(width), _) if slot > 0. => (c.url, width / slot),
            (Some(_), _) => (c.url, 1.),
            (None, density) => (c.url, density.unwrap_or(1.)),
        })
        .collect();
    // The `src` is the 1x candidate when no entry is, and is not one beside width entries.
    if let Some(src) = fallback.map(str::trim).filter(|src| !src.is_empty())
        && !widths
        && !sized.iter().any(|(_, density)| *density == 1.)
    {
        sized.push((src.to_owned(), 1.));
    }
    sized.sort_by(|a, b| a.1.total_cmp(&b.1));
    let wanted = env.device_pixel_ratio;
    let at = sized
        .iter()
        .position(|(_, density)| *density >= wanted)
        .or_else(|| sized.len().checked_sub(1))?;
    Some(sized.swap_remove(at))
}

/// The image types a `<source type>` may name and this renderer can show.
fn supported_type(mime: &str) -> bool {
    matches!(
        mime.trim().to_ascii_lowercase().as_str(),
        "image/png"
            | "image/apng"
            | "image/jpeg"
            | "image/jpg"
            | "image/pjpeg"
            | "image/gif"
            | "image/webp"
            | "image/bmp"
            | "image/x-icon"
            | "image/vnd.microsoft.icon"
            | "image/svg+xml"
    )
}

/// The `<source>` of its `<picture>` that the `<img>` `node` shows a picture of, with the address
/// and the density of that; `None` when it shows its own.
pub(crate) fn chosen_source(
    dom: &Dom,
    env: &Environment,
    node: NodeId,
) -> Option<(NodeId, (String, f32))> {
    let parent = dom.parent(node)?;
    if dom.get(parent)?.tag() != Some("picture") {
        return None;
    }
    for &sibling in dom.children(parent) {
        if sibling == node {
            break;
        }
        if dom.get(sibling).and_then(|n| n.tag()) != Some("source") {
            continue;
        }
        let attr = |name: &str| dom.get_attr(sibling, name);
        if attr("type").is_some_and(|t| !supported_type(&t)) {
            continue;
        }
        if attr("media").is_some_and(|m| !MediaQuery::new(&m).matches(env)) {
            continue;
        }
        let srcset = attr("srcset").unwrap_or_default();
        if srcset.trim().is_empty() {
            continue;
        }
        let sizes = attr("sizes").unwrap_or_default();
        if let Some(chosen) = choose(None, &srcset, &sizes, env)
            && !is_unsupported_image_url(&chosen.0)
        {
            return Some((sibling, chosen));
        }
    }
    None
}

/// What the `<img>` `node` shows now: the address as written (not yet resolved against the
/// document) and its density. `None` when it names nothing.
pub(crate) fn current(state: &State, node: NodeId) -> Option<(String, f32)> {
    let dom = &state.dom;
    let env = &state.env;
    if let Some((_, chosen)) = chosen_source(dom, env, node) {
        return Some(chosen);
    }
    let srcset = dom.get_attr(node, "srcset").unwrap_or_default();
    let sizes = dom.get_attr(node, "sizes").unwrap_or_default();
    let src = dom.get_attr(node, "src");
    choose(src.as_deref(), &srcset, &sizes, env)
}

fn is_unsupported_image_url(url: &str) -> bool {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    path.to_ascii_lowercase().ends_with(".avif")
}

/// The raw address in one layer of a CSS image list: `url("a.png")` or `image-set(...)` gives
/// the chosen URL for 1x density; a gradient, `none` and the like give `None`.
pub fn url_of_layer(layer: &str) -> Option<std::borrow::Cow<'_, str>> {
    url_of_layer_for(layer, 1.)
}

/// The raw address in one layer of a CSS image list resolved for device pixel ratio `dpr`:
/// handles `url(...)`, `image-set(...)`, and `-webkit-image-set(...)`.
pub fn url_of_layer_for(layer: &str, dpr: f32) -> Option<std::borrow::Cow<'_, str>> {
    let layer = layer.trim();
    if let Some(url) = parse_url_call(layer) {
        return Some(url);
    }
    parse_image_set(layer, dpr)
}

fn unquote_css_string(raw: &str) -> Option<std::borrow::Cow<'_, str>> {
    let inner = raw
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .or_else(|| {
            raw.strip_prefix('\'')
                .and_then(|rest| rest.strip_suffix('\''))
        })?;
    if inner.is_empty() {
        return None;
    }
    Some(if inner.contains('\\') {
        std::borrow::Cow::Owned(inner.replace("\\\"", "\"").replace("\\'", "'"))
    } else {
        std::borrow::Cow::Borrowed(inner)
    })
}

fn parse_url_call(token: &str) -> Option<std::borrow::Cow<'_, str>> {
    let head = token.get(..4)?;
    if !head.eq_ignore_ascii_case("url(") || !token.ends_with(')') {
        return None;
    }
    let inner = token[4..token.len() - 1].trim();
    if let Some(quoted) = unquote_css_string(inner) {
        return Some(quoted);
    }
    if inner.is_empty() {
        return None;
    }
    // A CSS string's escapes: `\"` in `url("data:image/svg+xml,<svg width=\"12\">")` is a quote.
    Some(if inner.contains('\\') {
        std::borrow::Cow::Owned(inner.replace("\\\"", "\"").replace("\\'", "'"))
    } else {
        std::borrow::Cow::Borrowed(inner)
    })
}

fn parse_resolution(token: &str) -> Option<f32> {
    let lower = token.trim().to_ascii_lowercase();
    let (num, factor) = if let Some(n) = lower.strip_suffix("dppx") {
        (n, 1.)
    } else if let Some(n) = lower.strip_suffix("dpi") {
        (n, 1. / 96.)
    } else if let Some(n) = lower.strip_suffix("dpcm") {
        (n, 2.54 / 96.)
    } else if let Some(n) = lower.strip_suffix('x') {
        (n, 1.)
    } else {
        return None;
    };
    num.parse::<f32>()
        .ok()
        .map(|v| v * factor)
        .filter(|v| *v > 0. && v.is_finite())
}

fn parse_image_set(layer: &str, dpr: f32) -> Option<std::borrow::Cow<'_, str>> {
    let inner = strip_prefix_ci(layer, "image-set(")
        .or_else(|| strip_prefix_ci(layer, "-webkit-image-set("))
        .and_then(|rest| rest.strip_suffix(')'))?;
    let mut candidates: Vec<(std::borrow::Cow<'_, str>, f32)> = Vec::new();
    for entry in split_slices(inner, |c| c == ',') {
        let tokens: Vec<&str> = split_slices(entry.trim(), char::is_whitespace)
            .into_iter()
            .filter(|piece| !piece.is_empty())
            .collect();
        let Some(&first) = tokens.first() else {
            continue;
        };
        let Some(url) = parse_url_call(first).or_else(|| unquote_css_string(first)) else {
            continue;
        };
        let mut density = 1_f32;
        let mut supported = true;
        for &opt in &tokens[1..] {
            if let Some(mime_raw) = strip_prefix_ci(opt, "type(").and_then(|s| s.strip_suffix(')'))
            {
                let mime = unquote_css_string(mime_raw.trim())
                    .unwrap_or(std::borrow::Cow::Borrowed(mime_raw.trim()));
                if !supported_type(&mime) {
                    supported = false;
                    break;
                }
            } else if let Some(res) = parse_resolution(opt) {
                density = res;
            } else {
                supported = false;
                break;
            }
        }
        if supported {
            candidates.push((url, density));
        }
    }
    if candidates.is_empty() {
        return None;
    }
    candidates.sort_by(|a, b| a.1.total_cmp(&b.1));
    let wanted = if dpr.is_finite() && dpr > 0. { dpr } else { 1. };
    let at = candidates
        .iter()
        .position(|(_, density)| *density >= wanted)
        .unwrap_or(candidates.len() - 1);
    Some(candidates.swap_remove(at).0)
}

fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then_some(&text[prefix.len()..])
}

fn has_css_image_url(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.windows(4).any(|w| w.eq_ignore_ascii_case(b"url("))
        || bytes
            .windows(10)
            .any(|w| w.eq_ignore_ascii_case(b"image-set("))
}

/// Every address `value` (a `background-image` or `list-style-image`) names, resolved against
/// `base` at 1x density.
pub fn css_urls(base: &str, value: &str) -> Vec<String> {
    css_urls_for(base, value, 1.)
}

/// Every address `value` names for device pixel ratio `dpr`, resolved against `base`.
pub fn css_urls_for(base: &str, value: &str, dpr: f32) -> Vec<String> {
    css_image_candidates(value, dpr)
        .filter_map(|raw| resolve_against(base, &raw))
        .collect()
}

/// 按图层顺序选择候选，交给调用方使用现成的文档基址。
pub(super) fn css_image_candidates(
    value: &str,
    dpr: f32,
) -> impl Iterator<Item = std::borrow::Cow<'_, str>> {
    let layers = if has_css_image_url(value) {
        split_slices(value, |c| c == ',')
    } else {
        Vec::new()
    };
    layers
        .into_iter()
        .filter_map(move |layer| url_of_layer_for(layer, dpr))
}

/// `raw` resolved against `base`, when it names something an image may be fetched from: the
/// rule of an `<img src>`, so an empty address names nothing.
pub fn resolve_against(base: &str, raw: &str) -> Option<String> {
    super::img::resolve(&url::Url::parse(base).ok()?, raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(width: f32, dpr: f32) -> Environment {
        Environment {
            width,
            device_pixel_ratio: dpr,
            ..Environment::default()
        }
    }

    fn pick(srcset: &str, sizes: &str, width: f32, dpr: f32) -> String {
        choose(None, srcset, sizes, &env(width, dpr))
            .expect("a choice")
            .0
    }

    #[test]
    fn a_srcset_is_split_at_commas_that_end_an_entry() {
        let list = parse_srcset("a.png 1x, b.png 2x,c.png 300w");
        assert_eq!(list.len(), 3);
        assert_eq!(list[1].density, Some(2.));
        assert_eq!(list[2].width, Some(300.));
        let commas = parse_srcset("data:image/png;base64,AAAA 1x");
        assert_eq!(commas[0].url, "data:image/png;base64,AAAA");
    }

    // Observed in Electron 39.8.10 (Chromium 142), `--force-device-scale-factor` 1 and 2, images
    // served over http: the first candidate that reaches the density wins, the densest otherwise.
    #[test]
    fn density_candidates_are_chosen_as_chromium_chose_them() {
        assert_eq!(pick("a 1x, b 2x, c 3x", "", 800., 1.), "a");
        assert_eq!(pick("a 1x, b 2x, c 3x", "", 800., 2.), "b");
        assert_eq!(pick("a 3x, b 2x, c 1x", "", 800., 1.), "c");
        assert_eq!(pick("a 1.5x, b 2.5x", "", 800., 1.), "a");
        assert_eq!(pick("a 1.5x, b 2.5x", "", 800., 2.), "b");
        assert_eq!(pick("a, b 2x", "", 800., 1.), "a");
        assert_eq!(pick("b 2x", "", 800., 1.), "b");
        let with_src = choose(Some("s"), "b 2x", "", &env(800., 1.)).expect("a choice");
        assert_eq!(with_src.0, "s");
        let with_src = choose(Some("s"), "b 2x", "", &env(800., 2.)).expect("a choice");
        assert_eq!(with_src, ("b".into(), 2.));
    }

    #[test]
    fn width_candidates_are_chosen_against_the_sizes_slot() {
        let set = "a 100w, b 200w, c 300w";
        assert_eq!(pick(set, "150px", 800., 1.), "b");
        assert_eq!(pick(set, "150px", 800., 2.), "c");
        assert_eq!(pick(set, "(max-width: 500px) 100px, 400px", 800., 1.), "c");
        assert_eq!(pick(set, "(max-width: 500px) 100px, 400px", 400., 1.), "a");
        assert_eq!(pick(set, "calc(50vw - 100px)", 800., 1.), "c");
        assert_eq!(pick(set, "", 800., 1.), "c");
        assert_eq!(pick(set, "", 200., 1.), "b");
    }

    #[test]
    fn a_css_url_layer_is_found_among_gradients() {
        assert_eq!(
            css_urls(
                "http://h/p/",
                "url(a.png), linear-gradient(red, blue), url('b.png')"
            ),
            ["http://h/p/a.png", "http://h/p/b.png"]
        );
        assert!(css_urls("http://h/", "none").is_empty());
    }

    #[test]
    fn image_set_picks_candidate_by_dpr_units_and_mime_type() {
        let value = r#"image-set("lo.png" 1x, url("hi.png") 2x, url("ultra.png") 288dpi)"#;
        assert_eq!(url_of_layer_for(value, 1.).as_deref(), Some("lo.png"));
        assert_eq!(url_of_layer_for(value, 2.).as_deref(), Some("hi.png"));
        assert_eq!(url_of_layer_for(value, 3.).as_deref(), Some("ultra.png"));

        let prefixed = r#"-webkit-image-set(url(a.avif) type("image/avif") 1x, url(b.webp) type("image/webp") 1x, url(c.png) 2dppx)"#;
        assert_eq!(url_of_layer_for(prefixed, 1.).as_deref(), Some("b.webp"));
        assert_eq!(
            css_urls_for("http://h/img/", prefixed, 2.),
            ["http://h/img/c.png"]
        );
    }
}

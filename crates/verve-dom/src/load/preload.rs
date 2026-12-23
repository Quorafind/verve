//! Speculative HTML preload scanner for parser-blocked document loads.
//!
//! When the HTML tree builder halts at a render-blocking `<script>` (or an inline `<script>`
//! waiting on `<head>` stylesheets), this lightweight read-only scanner looks ahead through the
//! unread network bytes in [`StreamParser`](crate::html::StreamParser) and dispatches fetches for
//! upcoming `<link rel="stylesheet">`, `<script src>`, and `<link rel="preload">` resources in
//! parallel instead of serializing them behind every preceding script.

use url::Url;

use super::{CorsMode, Destination, Document, LoadResult, Ready, Wait, net, script};
use crate::css::{Environment, MediaQuery};
use crate::fxhash::FxHashMap;
use crate::html::decode_attr;
use crate::state::shared;

/// Upper bound on speculative preload fetches per document load.
const MAX_PRELOADS: usize = 48;
/// Upper bound on speculative `<img>` preloads so below-the-fold images never starve scripts/CSS.
const MAX_IMAGE_PRELOADS: usize = 12;
/// Upper bound on speculative `preconnect` / `dns-prefetch` origins per document load.
const MAX_PRECONNECTS: usize = 12;

/// Cache key matching a speculative preload fetch to its real `<link>` / `<script>` consumer.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PreloadKey {
    pub url: String,
    pub destination: Destination,
    pub cors: CorsMode,
}

/// Lifecycle of one speculative preload fetch.
pub(crate) enum PreloadEntry {
    /// Request is still in flight; real consumers attach here so only one network fetch runs.
    Fetching(Vec<Wait>),
    /// Request completed before the real parser reached the tag; consumed immediately on demand.
    Done(LoadResult),
}

impl PreloadEntry {
    /// Whether any real consumer waiting on this preload must delay `window.onload`.
    pub(super) fn holds_load(&self) -> bool {
        matches!(self, Self::Fetching(waiters) if waiters.iter().any(Wait::holds_load))
    }
}

/// A single subresource discovered ahead of the blocked HTML parser.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Candidate {
    pub url: Url,
    pub destination: Destination,
    pub cors: CorsMode,
}

/// A speculative connection warmup (`<link rel="preconnect">` or `<link rel="dns-prefetch">`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PreconnectHint {
    pub url: Url,
    pub with_tls: bool,
}

/// Items discovered by one [`Scanner::scan`] step.
#[derive(Default)]
pub(super) struct ScanBatch {
    pub candidates: Vec<Candidate>,
    pub preconnects: Vec<PreconnectHint>,
}

/// Incremental, read-only lexical lookahead scanner over unread network HTML bytes.
#[derive(Default)]
pub(super) struct Scanner {
    in_comment: bool,
    raw_end: Option<&'static str>,
    template_depth: usize,
    picture_depth: usize,
    base_url: Option<Url>,
    emitted: usize,
    image_emitted: usize,
    /// Origins already hinted for connection warmup (`origin_key -> with_tls`).
    preconnected: FxHashMap<String, bool>,
}

impl Scanner {
    /// Records an origin-level preconnect/dns-prefetch hint and returns `true` when it should be
    /// dispatched (deduplicated per origin, allowing upgrade from `dns-prefetch` to `preconnect`).
    pub(super) fn record_preconnect(&mut self, url: &Url, with_tls: bool) -> bool {
        let Some(key) = preconnect_origin_key(url) else {
            return false;
        };
        if let Some(prev_tls) = self.preconnected.get_mut(&key) {
            if *prev_tls || !with_tls {
                return false;
            }
            *prev_tls = true;
            return true;
        }
        if self.preconnected.len() >= MAX_PRECONNECTS {
            return false;
        }
        self.preconnected.insert(key, with_tls);
        true
    }

    /// Scans `input` (from the unread network tail) and returns `(consumed_bytes, batch)`.
    /// Incomplete tags/comments at the end of a non-EOF chunk are left unconsumed for the next chunk.
    pub(super) fn scan(
        &mut self,
        input: &str,
        eof: bool,
        doc_base: &Url,
        env: &Environment,
    ) -> (usize, ScanBatch) {
        if self.emitted >= MAX_PRELOADS || input.is_empty() {
            return (input.len(), ScanBatch::default());
        }
        let bytes = input.as_bytes();
        let mut i = 0;
        let mut out = ScanBatch::default();
        while i < bytes.len() && self.emitted < MAX_PRELOADS {
            if self.in_comment {
                let Some(next) = skip_comment(input, i, eof) else {
                    return (safe_tail_stop(input, i, 2, eof), out);
                };
                self.in_comment = false;
                i = next;
                continue;
            }
            if let Some(end_tag) = self.raw_end {
                let Some(next) = skip_raw_text(input, i, end_tag) else {
                    return (safe_tail_stop(input, i, end_tag.len() + 2, eof), out);
                };
                self.raw_end = None;
                i = next;
                continue;
            }
            let Some(rel_lt) = bytes[i..].iter().position(|&b| b == b'<') else {
                return (bytes.len(), out);
            };
            i += rel_lt;
            let Some(next) = self.step_markup(input, i, eof, doc_base, env, &mut out) else {
                return (i, out);
            };
            i = next;
        }
        (i, out)
    }

    fn step_markup(
        &mut self,
        input: &str,
        lt: usize,
        eof: bool,
        doc_base: &Url,
        env: &Environment,
        out: &mut ScanBatch,
    ) -> Option<usize> {
        let rest = &input[lt..];
        if rest.starts_with("<!--") {
            self.in_comment = true;
            return Some(lt + 4);
        }
        if !eof && rest.len() < 4 && "<!--".starts_with(rest) {
            return None;
        }
        if rest.starts_with("<!") || rest.starts_with("<?") {
            let gt = rest.as_bytes().iter().position(|&b| b == b'>')?;
            return Some(lt + gt + 1);
        }
        let Some((name, closing, attr_slice, end)) = parse_tag(input, lt) else {
            return if eof { Some(input.len()) } else { None };
        };
        if closing {
            if name.eq_ignore_ascii_case("template") {
                self.template_depth = self.template_depth.saturating_sub(1);
            } else if name.eq_ignore_ascii_case("picture") {
                self.picture_depth = self.picture_depth.saturating_sub(1);
            }
            return Some(end);
        }
        self.handle_start_tag(name, attr_slice, doc_base, env, out);
        Some(end)
    }

    fn handle_start_tag(
        &mut self,
        name: &str,
        attr_slice: &str,
        doc_base: &Url,
        env: &Environment,
        out: &mut ScanBatch,
    ) {
        if name.eq_ignore_ascii_case("template") {
            self.template_depth += 1;
            return;
        }
        if name.eq_ignore_ascii_case("picture") {
            self.picture_depth += 1;
            return;
        }
        if name.eq_ignore_ascii_case("script") {
            if self.template_depth == 0 {
                let base = self.base_url.as_ref().unwrap_or(doc_base);
                if let Some(cand) = script_candidate(attr_slice, base) {
                    self.emitted += 1;
                    out.candidates.push(cand);
                }
            }
            self.raw_end = Some("</script");
            return;
        }
        if let Some(raw_end) = raw_end_tag(name) {
            self.raw_end = Some(raw_end);
            return;
        }
        if self.template_depth > 0 {
            return;
        }
        if name.eq_ignore_ascii_case("base") {
            if self.base_url.is_none()
                && let Some(href) = find_attr(attr_slice, "href")
                && let Ok(url) = doc_base.join(href.trim_ascii())
            {
                self.base_url = Some(url);
            }
            return;
        }
        if name.eq_ignore_ascii_case("link") {
            let hint = link_preconnect_hint(attr_slice, self.base_url.as_ref().unwrap_or(doc_base));
            if let Some(hint) = hint
                && self.record_preconnect(&hint.url, hint.with_tls)
            {
                out.preconnects.push(hint);
            }
            let base = self.base_url.as_ref().unwrap_or(doc_base);
            if let Some(cand) = link_candidate(attr_slice, base, env) {
                self.emitted += 1;
                out.candidates.push(cand);
            }
            return;
        }
        if name.eq_ignore_ascii_case("img")
            && self.picture_depth == 0
            && self.image_emitted < MAX_IMAGE_PRELOADS
        {
            let base = self.base_url.as_ref().unwrap_or(doc_base);
            if let Some(cand) = image_candidate(attr_slice, base, env) {
                self.image_emitted += 1;
                self.emitted += 1;
                out.candidates.push(cand);
            }
        }
    }
}

/// Dispatches an origin-deduplicated `<link rel="preconnect">` / `dns-prefetch` hint to the
/// realm's transport (if any).
pub(super) fn hint_preconnect(context: &boa_engine::Context, url: &Url, with_tls: bool) {
    let should_send = shared(context)
        .borrow_mut()
        .load
        .preload_scanner
        .record_preconnect(url, with_tls);
    if should_send {
        verve::transport::preconnect(context, url, with_tls);
    }
}

/// Looks ahead through the parser's unread network HTML bytes and starts speculative subresource
/// fetches whenever the parser is blocked on a script or stylesheet.
pub(super) fn scan_ahead(doc: &Document, runtime: &mut verve::Runtime) {
    let batch = {
        let mut state = doc.state.borrow_mut();
        let doc_base = state.base_url();
        let env = state.env.clone();
        let load = &mut state.load;
        let Some(parser) = load.parser.as_mut() else {
            return;
        };
        let (tail, eof) = parser.unscanned_tail();
        if tail.is_empty() {
            return;
        }
        let (consumed, found) = load.preload_scanner.scan(tail, eof, &doc_base, &env);
        parser.advance_preload(consumed);
        found
    };
    for hint in batch.preconnects {
        verve::transport::preconnect(runtime.context(), &hint.url, hint.with_tls);
    }
    if batch.candidates.is_empty() {
        return;
    }
    let to_fetch = register_candidates(doc, batch.candidates);
    let main_doc = doc.state.borrow().dom.document;
    for (cand, key) in to_fetch {
        net::start_as(
            runtime.context(),
            (cand.url, cand.destination),
            Vec::new(),
            (cand.cors, Some(main_doc)),
            Wait::Preload(key),
        );
    }
}

fn register_candidates(doc: &Document, candidates: Vec<Candidate>) -> Vec<(Candidate, PreloadKey)> {
    let mut state = doc.state.borrow_mut();
    let mut to_fetch = Vec::new();
    for cand in candidates {
        let key = PreloadKey {
            url: cand.url.to_string(),
            destination: cand.destination,
            cors: cand.cors,
        };
        if state.load.preloads.contains_key(&key) {
            continue;
        }
        let already_fetching = match cand.destination {
            Destination::Style => state.load.linked.values().any(|u| u == &key.url),
            Destination::Script => state
                .load
                .scripts
                .iter()
                .any(|s| s.url.as_ref().is_some_and(|u| u.as_str() == key.url)),
            Destination::Module => state.load.mods.contains_key(&key.url),
            Destination::Image => {
                state.images.has(&key.url)
                    || state.images.loading.contains(&key.url)
                    || state.images.failed.contains(&key.url)
            }
            _ => false,
        };
        if already_fetching {
            continue;
        }
        state
            .load
            .preloads
            .insert(key.clone(), PreloadEntry::Fetching(Vec::new()));
        to_fetch.push((cand, key));
    }
    to_fetch
}

/// Settles a completed speculative preload fetch: delivers immediately to any real `<link>` or
/// `<script>` already attached, or caches the response for instant consumption when parsed.
pub(super) fn arrived(
    doc: &Document,
    runtime: &mut verve::Runtime,
    key: PreloadKey,
    result: LoadResult,
) {
    let waiters = {
        let mut state = doc.state.borrow_mut();
        match state.load.preloads.remove(&key) {
            Some(PreloadEntry::Fetching(waiters)) if !waiters.is_empty() => waiters,
            Some(PreloadEntry::Fetching(_)) => {
                if state.load.ready != Ready::Complete {
                    state.load.preloads.insert(key, PreloadEntry::Done(result));
                }
                return;
            }
            _ => return,
        }
    };
    let mut result = Some(result);
    let mut iter = waiters.into_iter().peekable();
    while let Some(wait) = iter.next() {
        let item = if iter.peek().is_some() {
            result.as_ref().expect("preload result present").clone()
        } else {
            result.take().expect("preload result present")
        };
        doc.arrived(runtime, wait, item);
    }
}

fn raw_end_tag(name: &str) -> Option<&'static str> {
    if name.eq_ignore_ascii_case("style") {
        Some("</style")
    } else if name.eq_ignore_ascii_case("textarea") {
        Some("</textarea")
    } else if name.eq_ignore_ascii_case("title") {
        Some("</title")
    } else if name.eq_ignore_ascii_case("noscript") {
        Some("</noscript")
    } else if name.eq_ignore_ascii_case("xmp") {
        Some("</xmp")
    } else if name.eq_ignore_ascii_case("iframe") {
        Some("</iframe")
    } else {
        None
    }
}

fn skip_comment(input: &str, from: usize, _eof: bool) -> Option<usize> {
    input[from..].find("-->").map(|rel| from + rel + 3)
}

fn skip_raw_text(input: &str, from: usize, end_tag: &str) -> Option<usize> {
    let bytes = input.as_bytes();
    let needle = end_tag.as_bytes();
    let mut i = from;
    while i + needle.len() <= bytes.len() {
        if bytes[i] == b'<'
            && bytes[i..i + needle.len()].eq_ignore_ascii_case(needle)
            && let Some(&after) = bytes.get(i + needle.len())
            && (after == b'>' || after == b'/' || after.is_ascii_whitespace())
        {
            let gt = bytes[i + needle.len()..].iter().position(|&b| b == b'>')?;
            return Some(i + needle.len() + gt + 1);
        }
        i += 1;
    }
    None
}

fn safe_tail_stop(input: &str, from: usize, keep: usize, eof: bool) -> usize {
    if eof {
        return input.len();
    }
    let mut stop = input.len().saturating_sub(keep).max(from);
    while stop > from && !input.is_char_boundary(stop) {
        stop -= 1;
    }
    stop
}

fn parse_tag(input: &str, lt: usize) -> Option<(&str, bool, &str, usize)> {
    let bytes = input.as_bytes();
    let mut i = lt + 1;
    let closing = bytes.get(i) == Some(&b'/');
    if closing {
        i += 1;
    }
    let name_start = i;
    while let Some(&b) = bytes.get(i) {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b':' {
            i += 1;
        } else {
            break;
        }
    }
    if i == name_start {
        return Some(("", false, "", lt + 1));
    }
    let name = &input[name_start..i];
    let attr_start = i;
    let mut quote: Option<u8> = None;
    while let Some(&b) = bytes.get(i) {
        match quote {
            Some(q) if b == q => quote = None,
            Some(_) => {}
            None if b == b'"' || b == b'\'' => quote = Some(b),
            None if b == b'>' => return Some((name, closing, &input[attr_start..i], i + 1)),
            None => {}
        }
        i += 1;
    }
    None
}

fn find_attr(attrs: &str, target: &str) -> Option<String> {
    for (name, val) in AttrIter::new(attrs) {
        if name.eq_ignore_ascii_case(target) {
            return Some(decode_attr(val));
        }
    }
    None
}

fn has_attr(attrs: &str, target: &str) -> bool {
    AttrIter::new(attrs).any(|(name, _)| name.eq_ignore_ascii_case(target))
}

struct AttrIter<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> AttrIter<'a> {
    fn new(src: &'a str) -> Self {
        Self { src, pos: 0 }
    }
}

impl<'a> Iterator for AttrIter<'a> {
    type Item = (&'a str, &'a str);

    fn next(&mut self) -> Option<Self::Item> {
        let bytes = self.src.as_bytes();
        while let Some(&b) = bytes.get(self.pos) {
            if b.is_ascii_whitespace() || b == b'/' {
                self.pos += 1;
            } else {
                break;
            }
        }
        let name_start = self.pos;
        while let Some(&b) = bytes.get(self.pos) {
            if b.is_ascii_whitespace() || b == b'=' || b == b'/' || b == b'>' {
                break;
            }
            self.pos += 1;
        }
        if self.pos == name_start {
            return None;
        }
        let name = &self.src[name_start..self.pos];
        while bytes.get(self.pos).is_some_and(u8::is_ascii_whitespace) {
            self.pos += 1;
        }
        if bytes.get(self.pos) != Some(&b'=') {
            return Some((name, ""));
        }
        self.pos += 1;
        while bytes.get(self.pos).is_some_and(u8::is_ascii_whitespace) {
            self.pos += 1;
        }
        let Some(&first) = bytes.get(self.pos) else {
            return Some((name, ""));
        };
        if first == b'"' || first == b'\'' {
            self.pos += 1;
            let val_start = self.pos;
            while bytes.get(self.pos).is_some_and(|&b| b != first) {
                self.pos += 1;
            }
            let val = &self.src[val_start..self.pos];
            if bytes.get(self.pos) == Some(&first) {
                self.pos += 1;
            }
            Some((name, val))
        } else {
            let val_start = self.pos;
            while bytes
                .get(self.pos)
                .is_some_and(|&b| !b.is_ascii_whitespace() && b != b'>')
            {
                self.pos += 1;
            }
            Some((name, &self.src[val_start..self.pos]))
        }
    }
}

fn prefetchable_url(base: &Url, raw: &str) -> Option<Url> {
    let trimmed = raw.trim_ascii();
    if trimmed.is_empty() {
        return None;
    }
    let url = base.join(trimmed).ok()?;
    if matches!(url.scheme(), "data" | "blob" | "javascript" | "about") {
        return None;
    }
    Some(url)
}

fn preconnect_origin_key(url: &Url) -> Option<String> {
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?;
    let port = url.port_or_known_default()?;
    Some(format!("{}://{}:{port}", url.scheme(), host))
}

fn module_cors(crossorigin: Option<&str>) -> CorsMode {
    match CorsMode::of_attribute(crossorigin) {
        CorsMode::NoCors => CorsMode::Cors { credentials: false },
        cors => cors,
    }
}

fn script_candidate(attrs: &str, base: &Url) -> Option<Candidate> {
    let src = find_attr(attrs, "src")?;
    let kind = find_attr(attrs, "type");
    if kind
        .as_deref()
        .is_some_and(|k| k.trim_ascii().eq_ignore_ascii_case("module"))
    {
        let url = prefetchable_url(base, &src)?;
        let cors = module_cors(find_attr(attrs, "crossorigin").as_deref());
        return Some(Candidate {
            url,
            destination: Destination::Module,
            cors,
        });
    }
    if has_attr(attrs, "nomodule") {
        return None;
    }
    let language = find_attr(attrs, "language");
    let target = find_attr(attrs, "for");
    let event = find_attr(attrs, "event");
    if !script::is_classic_js(
        kind.as_deref(),
        language.as_deref(),
        target.as_deref(),
        event.as_deref(),
    ) {
        return None;
    }
    let url = prefetchable_url(base, &src)?;
    let cors = CorsMode::of_attribute(find_attr(attrs, "crossorigin").as_deref());
    Some(Candidate {
        url,
        destination: Destination::Script,
        cors,
    })
}

fn link_preconnect_hint(attrs: &str, base: &Url) -> Option<PreconnectHint> {
    let rel = find_attr(attrs, "rel")?;
    let mut is_preconnect = false;
    let mut is_dns_prefetch = false;
    for token in rel.split_ascii_whitespace() {
        if token.eq_ignore_ascii_case("preconnect") {
            is_preconnect = true;
        } else if token.eq_ignore_ascii_case("dns-prefetch") {
            is_dns_prefetch = true;
        }
    }
    if !is_preconnect && !is_dns_prefetch {
        return None;
    }
    let href = find_attr(attrs, "href")?;
    let url = prefetchable_url(base, &href)?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    Some(PreconnectHint {
        url,
        with_tls: is_preconnect,
    })
}

fn image_candidate(attrs: &str, base: &Url, env: &Environment) -> Option<Candidate> {
    if find_attr(attrs, "loading")
        .as_deref()
        .is_some_and(|v| v.trim_ascii().eq_ignore_ascii_case("lazy"))
    {
        return None;
    }
    let src = find_attr(attrs, "src");
    let srcset = find_attr(attrs, "srcset");
    let chosen = match srcset.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(set) => {
            let sizes = find_attr(attrs, "sizes").unwrap_or_default();
            crate::canvas::sources::choose(src.as_deref(), set, &sizes, env).map(|(u, _)| u)?
        }
        None => src?,
    };
    let url = prefetchable_url(base, &chosen)?;
    let cors = CorsMode::of_attribute(find_attr(attrs, "crossorigin").as_deref());
    Some(Candidate {
        url,
        destination: Destination::Image,
        cors,
    })
}

fn link_candidate(attrs: &str, base: &Url, env: &Environment) -> Option<Candidate> {
    let rel = find_attr(attrs, "rel")?;
    let mut is_stylesheet = false;
    let mut is_alternate = false;
    let mut is_preload = false;
    let mut is_modulepreload = false;
    for token in rel.split_ascii_whitespace() {
        if token.eq_ignore_ascii_case("stylesheet") {
            is_stylesheet = true;
        } else if token.eq_ignore_ascii_case("alternate") {
            is_alternate = true;
        } else if token.eq_ignore_ascii_case("preload") {
            is_preload = true;
        } else if token.eq_ignore_ascii_case("modulepreload") {
            is_modulepreload = true;
        }
    }
    if is_modulepreload {
        let href = find_attr(attrs, "href")?;
        let url = prefetchable_url(base, &href)?;
        let cors = module_cors(find_attr(attrs, "crossorigin").as_deref());
        return Some(Candidate {
            url,
            destination: Destination::Module,
            cors,
        });
    }
    if is_stylesheet && !is_alternate && !has_attr(attrs, "disabled") {
        let href = find_attr(attrs, "href")?;
        let url = prefetchable_url(base, &href)?;
        let media = find_attr(attrs, "media").unwrap_or_default();
        if MediaQuery::new(&media).matches(env) {
            return Some(Candidate {
                url,
                destination: Destination::Style,
                cors: CorsMode::NoCors,
            });
        }
        return None;
    }
    if is_preload {
        let dest = find_attr(attrs, "as").unwrap_or_default();
        let trimmed = dest.trim_ascii();
        if trimmed.eq_ignore_ascii_case("style") {
            let href = find_attr(attrs, "href")?;
            let url = prefetchable_url(base, &href)?;
            return Some(Candidate {
                url,
                destination: Destination::Style,
                cors: CorsMode::NoCors,
            });
        }
        if trimmed.eq_ignore_ascii_case("script") {
            let href = find_attr(attrs, "href")?;
            let url = prefetchable_url(base, &href)?;
            let cors = CorsMode::of_attribute(find_attr(attrs, "crossorigin").as_deref());
            return Some(Candidate {
                url,
                destination: Destination::Script,
                cors,
            });
        }
        if trimmed.eq_ignore_ascii_case("font") {
            let href = find_attr(attrs, "href")?;
            let url = prefetchable_url(base, &href)?;
            return Some(Candidate {
                url,
                destination: Destination::Font,
                cors: CorsMode::Cors { credentials: false },
            });
        }
        if trimmed.eq_ignore_ascii_case("image") {
            let href = find_attr(attrs, "href");
            let srcset = find_attr(attrs, "imagesrcset");
            let chosen = match srcset.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(set) => {
                    let sizes = find_attr(attrs, "imagesizes").unwrap_or_default();
                    crate::canvas::sources::choose(href.as_deref(), set, &sizes, env)
                        .map(|(u, _)| u)?
                }
                None => href?,
            };
            let url = prefetchable_url(base, &chosen)?;
            let cors = CorsMode::of_attribute(find_attr(attrs, "crossorigin").as_deref());
            return Some(Candidate {
                url,
                destination: Destination::Image,
                cors,
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan_all(html: &str) -> ScanBatch {
        let base = Url::parse("https://example.com/app/index.html").unwrap();
        let env = Environment::default();
        let mut scanner = Scanner::default();
        let (used, found) = scanner.scan(html, true, &base, &env);
        assert_eq!(used, html.len());
        found
    }

    #[test]
    fn discovers_blocking_css_and_scripts_while_skipping_comments_raw_and_templates() {
        let html = r#"
            <!-- <script src="/commented.js"></script> -->
            <script>var s = '<script src="/in-string.js"><\/script><link rel="stylesheet" href="/in-js.css">';</script>
            <noscript><link rel="stylesheet" href="/noscript.css"></noscript>
            <template><script src="/in-template.js"></script></template>
            <link rel="stylesheet" href="/a.css" media="all">
            <link rel="stylesheet" href="/print.css" media="print">
            <link rel="preload" as="script" href="/pre.js" crossorigin="anonymous">
            <script src="/b.js?x=1&amp;y=2" crossorigin></script>
            <script type="application/json" src="/data.json"></script>
            <script nomodule src="/legacy.js"></script>
            <script type="module" src="/mod.js"></script>
        "#;
        let found = scan_all(html).candidates;
        let urls: Vec<&str> = found.iter().map(|c| c.url.as_str()).collect();
        assert_eq!(
            urls,
            vec![
                "https://example.com/a.css",
                "https://example.com/pre.js",
                "https://example.com/b.js?x=1&y=2",
                "https://example.com/mod.js",
            ]
        );
        assert_eq!(found[0].destination, Destination::Style);
        assert_eq!(found[0].cors, CorsMode::NoCors);
        assert_eq!(found[1].destination, Destination::Script);
        assert_eq!(found[1].cors, CorsMode::Cors { credentials: false });
        assert_eq!(found[2].cors, CorsMode::Cors { credentials: false });
        assert_eq!(found[3].destination, Destination::Module);
        assert_eq!(found[3].cors, CorsMode::Cors { credentials: false });
    }

    #[test]
    fn discovers_preconnect_modulepreload_fonts_and_eager_images() {
        let html = r#"
            <link rel="dns-prefetch" href="//cdn.example.com">
            <link rel="preconnect" href="https://cdn.example.com">
            <link rel="preconnect" href="https://cdn.example.com/other">
            <link rel="modulepreload" href="/esm/entry.js" crossorigin="use-credentials">
            <link rel="preload" as="font" href="/fonts/body.woff2" crossorigin>
            <link rel="preload" as="image" href="/hero.webp">
            <img src="/above-fold.png">
            <img src="/below-fold.png" loading="lazy">
            <picture><img src="/inside-picture.png"></picture>
            <img src="/fallback.png" srcset="/a1x.png 1x, /a2x.png 2x">
        "#;
        let batch = scan_all(html);
        // Same origin upgrades once from dns-prefetch to preconnect, then deduplicates.
        assert_eq!(batch.preconnects.len(), 2);
        assert!(!batch.preconnects[0].with_tls);
        assert!(batch.preconnects[1].with_tls);
        assert_eq!(
            batch.preconnects[0].url.as_str(),
            "https://cdn.example.com/"
        );

        let urls: Vec<(&str, Destination, CorsMode)> = batch
            .candidates
            .iter()
            .map(|c| (c.url.as_str(), c.destination, c.cors))
            .collect();
        assert_eq!(
            urls,
            vec![
                (
                    "https://example.com/esm/entry.js",
                    Destination::Module,
                    CorsMode::Cors { credentials: true },
                ),
                (
                    "https://example.com/fonts/body.woff2",
                    Destination::Font,
                    CorsMode::Cors { credentials: false },
                ),
                (
                    "https://example.com/hero.webp",
                    Destination::Image,
                    CorsMode::NoCors,
                ),
                (
                    "https://example.com/above-fold.png",
                    Destination::Image,
                    CorsMode::NoCors,
                ),
                (
                    "https://example.com/a1x.png",
                    Destination::Image,
                    CorsMode::NoCors,
                ),
            ]
        );
    }

    #[test]
    fn respects_base_href_and_streaming_chunk_boundaries() {
        let base = Url::parse("https://example.com/page").unwrap();
        let env = Environment::default();
        let mut scanner = Scanner::default();
        let part1 = r#"<base href="https://cdn.example.com/v1/"><script src="a."#;
        let (used1, found1) = scanner.scan(part1, false, &base, &env);
        assert!(found1.candidates.is_empty());
        let mut buf = part1[used1..].to_owned();
        buf.push_str(r#"js"></script><!-- split"#);
        let (used2, found2) = scanner.scan(&buf, false, &base, &env);
        assert_eq!(found2.candidates.len(), 1);
        assert_eq!(
            found2.candidates[0].url.as_str(),
            "https://cdn.example.com/v1/a.js"
        );
        let mut buf2 = buf[used2..].to_owned();
        buf2.push_str(r#" comment --><link rel="stylesheet" href="b.css">"#);
        let (used3, found3) = scanner.scan(&buf2, true, &base, &env);
        assert_eq!(used3, buf2.len());
        assert_eq!(found3.candidates.len(), 1);
        assert_eq!(
            found3.candidates[0].url.as_str(),
            "https://cdn.example.com/v1/b.css"
        );
    }
}

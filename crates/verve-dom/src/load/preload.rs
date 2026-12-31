//! Speculative HTML preload scanner for parser-blocked document loads.
//!
//! When the HTML tree builder halts at a render-blocking `<script>` (or an inline `<script>`
//! waiting on `<head>` stylesheets), this lightweight read-only scanner looks ahead through the
//! unread network bytes in [`StreamParser`](crate::html::StreamParser) and dispatches fetches for
//! upcoming `<link rel="stylesheet">`, `<script src>`, and `<link rel="preload">` resources in
//! parallel instead of serializing them behind every preceding script.

use url::Url;
use verve::transport::ConnectionHint;

use super::{CorsMode, Destination, Document, Ready, Wait, net, script};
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
    /// 正常解析时发出的样式请求。只合并同一主文档内尚未交付的请求。
    Sheets {
        initiator: Url,
        committed_at: Option<web_time::Instant>,
        waiters: Vec<Wait>,
    },
    /// Request completed before the real parser reached the tag; consumed immediately on demand.
    Done(net::Received),
}

impl PreloadEntry {
    /// 仍须交付的预加载不能在文档完成时清空。图片请求还可能在滚动后被复用。
    pub(super) fn keep_after_load(&self, destination: Destination) -> bool {
        match self {
            Self::Fetching(waiters) => !waiters.is_empty() || destination == Destination::Image,
            Self::Sheets { waiters, .. } => !waiters.is_empty(),
            Self::Done(_) => false,
        }
    }

    /// Whether any real consumer waiting on this preload must delay `window.onload`.
    pub(super) fn holds_load(&self, images: &crate::canvas::ImageStore) -> bool {
        match self {
            Self::Fetching(waiters) => waiters.iter().any(|wait| wait.holds_load(images)),
            Self::Sheets { .. } => true,
            Self::Done(_) => false,
        }
    }
}

/// 仅复用浏览器解析主文档时发出的普通样式请求。显式预加载、脚本插入、
/// 子帧和宿主自定义加载器各自保留原有的请求及生命周期。
fn parser_sheet(state: &crate::state::State, url: &Url, wait: &Wait) -> bool {
    let Wait::Sheet {
        node,
        blocks_load: true,
        ..
    } = wait
    else {
        return false;
    };
    state.load.loader.is_none()
        && state.load.ready == super::Ready::Loading
        && state.load.phase == super::Phase::Reading
        && matches!(url.scheme(), "http" | "https")
        && state.dom.is_parser_made(*node)
        && state.dom.root_of(*node) == state.dom.document
        && ["integrity", "referrerpolicy", "nonce", "fetchpriority"]
            .iter()
            .all(|name| state.dom.get_attr(*node, name).is_none())
}

/// 返回需要实际发出的请求。已挂到现有请求或进入收件箱时不再发起网络请求。
pub(super) fn attach(
    state: &mut crate::state::State,
    url: &Url,
    destination: Destination,
    cors: CorsMode,
    wait: Wait,
) -> Option<Wait> {
    let key = PreloadKey {
        url: url.to_string(),
        destination,
        cors,
    };
    let sheet = destination == Destination::Style && parser_sheet(state, url, &wait);
    let load = &mut state.load;
    match load.preloads.get_mut(&key) {
        Some(PreloadEntry::Fetching(waiters)) => waiters.push(wait),
        Some(PreloadEntry::Done(_)) => {
            if let Some(PreloadEntry::Done(result)) = load.preloads.remove(&key) {
                let token = load.next;
                load.next += 1;
                load.waiting.insert(token, wait);
                load.inbox.borrow_mut().push((token, result));
                load.resume = true;
            }
        }
        Some(PreloadEntry::Sheets {
            initiator,
            committed_at,
            waiters,
        }) => {
            if !sheet || *initiator != state.url || *committed_at != load.committed_at {
                return Some(wait);
            }
            waiters.push(wait);
        }
        None if sheet => {
            load.preloads.insert(
                key.clone(),
                PreloadEntry::Sheets {
                    initiator: state.url.clone(),
                    committed_at: load.committed_at,
                    waiters: vec![wait],
                },
            );
            return Some(Wait::Preload(key));
        }
        None => return Some(wait),
    }
    None
}

/// A single subresource discovered ahead of the blocked HTML parser.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Candidate {
    pub url: Url,
    pub destination: Destination,
    pub cors: CorsMode,
    /// The referrer policy the element or a `<meta>` before it names.
    pub policy: Option<&'static str>,
}

/// A speculative connection warmup (`<link rel="preconnect">` or `<link rel="dns-prefetch">`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PreconnectHint {
    pub url: Url,
    pub kind: ConnectionHint,
}

impl PreconnectHint {
    pub(super) fn new(
        url: Url,
        connect: bool,
        crossorigin: Option<&str>,
        origin: Option<&str>,
    ) -> Self {
        let kind = if connect {
            // 与实际加载一致：匿名 CORS 只在跨源时省略凭据。base 只影响地址解析。
            let anonymous =
                CorsMode::of_attribute(crossorigin) == CorsMode::Cors { credentials: false };
            let credentials =
                !anonymous || origin.is_none_or(|o| o == url.origin().ascii_serialization());
            ConnectionHint::Connect { credentials }
        } else {
            ConnectionHint::Dns
        };
        Self { url, kind }
    }
}

#[derive(Default)]
struct WarmedPools {
    anonymous: bool,
    credentialed: bool,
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
    /// 实际文档源，不受跨域 <base> 影响。关闭 Web 安全检查时不区分来源。
    document_origin: Option<String>,
    preconnected: FxHashMap<String, WarmedPools>,
    /// 已读到的 `<meta name="referrer">`。提前请求不能泄露页面不想发送的地址。
    policy: Option<&'static str>,
}

impl Scanner {
    /// 只预看首段明确的头部标签，不推进阻塞解析器的扫描游标或预加载预算。
    fn head_hints(&mut self, text: &str, url: &Url, origin: Option<&str>) -> Vec<PreconnectHint> {
        const LIMIT: usize = 4096;
        let mut input = &text[..text.floor_char_boundary(LIMIT)];
        let mut hints = Vec::new();
        loop {
            input = input.trim_ascii_start();
            if let Some(doctype) = input.get(..15)
                && doctype.eq_ignore_ascii_case("<!doctype html>")
            {
                input = &input[doctype.len()..];
                continue;
            }
            if !input.starts_with('<') {
                break;
            }
            let Some((name, false, attrs, end)) = parse_tag(input, 0) else {
                break;
            };
            // 遇到 base、策略声明、脚本、模板或不明确的标签就交回正常解析。
            if name.is_empty() || !complete_head_attrs(attrs) {
                break;
            }
            input = &input[end..];
            if name.eq_ignore_ascii_case("html") || name.eq_ignore_ascii_case("head") {
                continue;
            }
            if name.eq_ignore_ascii_case("meta")
                && has_attr(attrs, "charset")
                && !has_attr(attrs, "http-equiv")
                && !has_attr(attrs, "name")
            {
                continue;
            }
            if !name.eq_ignore_ascii_case("link") {
                break;
            }
            let Some(hint) = link_preconnect_hint(attrs, url, origin) else {
                continue;
            };
            if has_attr(attrs, "media")
                || find_attr(attrs, "href")
                    .and_then(|raw| Url::parse(raw.trim_ascii()).ok())
                    .as_ref()
                    != Some(&hint.url)
            {
                break;
            }
            if self.record_preconnect(&hint) {
                hints.push(hint);
            }
        }
        hints
    }

    /// Records an origin-level preconnect/dns-prefetch hint and returns `true` when it should be
    /// dispatched (deduplicated per origin, allowing upgrade from `dns-prefetch` to `preconnect`).
    fn record_preconnect(&mut self, hint: &PreconnectHint) -> bool {
        let Some(key) = preconnect_origin_key(&hint.url) else {
            return false;
        };
        let seen = self.preconnected.contains_key(&key);
        if !seen && self.preconnected.len() >= MAX_PRECONNECTS {
            return false;
        }
        let pools = self.preconnected.entry(key).or_default();
        let flag = match hint.kind {
            ConnectionHint::Dns => return !seen,
            ConnectionHint::Connect { credentials: true } => &mut pools.credentialed,
            ConnectionHint::Connect { credentials: false } => &mut pools.anonymous,
        };
        !std::mem::replace(flag, true)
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

    fn with_policy(&self, candidate: Candidate, attrs: &str) -> Candidate {
        let own = find_attr(attrs, "referrerpolicy");
        Candidate {
            policy: own
                .and_then(|policy| verve::browser_net::policy_named(&policy))
                .or(self.policy),
            ..candidate
        }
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
                    out.candidates.push(self.with_policy(cand, attr_slice));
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
        if name.eq_ignore_ascii_case("meta") {
            let names = |n: String| n.trim_ascii().eq_ignore_ascii_case("referrer");
            if find_attr(attr_slice, "name").is_some_and(names)
                && let Some(content) = find_attr(attr_slice, "content")
                && let Some(policy) = super::referrer::policy_of_meta(&content)
            {
                self.policy = Some(policy);
            }
            return;
        }
        if name.eq_ignore_ascii_case("link") {
            let hint = link_preconnect_hint(
                attr_slice,
                self.base_url.as_ref().unwrap_or(doc_base),
                self.document_origin.as_deref(),
            );
            if let Some(hint) = hint
                && self.record_preconnect(&hint)
            {
                out.preconnects.push(hint);
            }
            let base = self.base_url.as_ref().unwrap_or(doc_base);
            if let Some(cand) = link_candidate(attr_slice, base, env) {
                self.emitted += 1;
                out.candidates.push(self.with_policy(cand, attr_slice));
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
                out.candidates.push(self.with_policy(cand, attr_slice));
            }
        }
    }
}

/// 主文档已经绑定最终来源，首段尚未交给 DOM。只提前连接，不发资源请求。
pub(super) fn warm_head(
    doc: &Document,
    runtime: &mut verve::Runtime,
    head: &super::LoadResult,
    text: &str,
) {
    if !(200..300).contains(&head.status)
        || !matches!(head.url.scheme(), "http" | "https")
        || !head.mime.as_deref().is_some_and(|mime| {
            mime.split(';')
                .next()
                .unwrap_or_default()
                .trim_ascii()
                .eq_ignore_ascii_case("text/html")
        })
    {
        return;
    }
    let hints = {
        let mut state = doc.state.borrow_mut();
        if state.load.loader.is_some()
            || state.load.ready != Ready::Loading
            || state.url != head.url
        {
            return;
        }
        let origin = (!state.universal_access).then(|| state.document_origin(state.dom.document));
        state
            .load
            .preload_scanner
            .head_hints(text, &head.url, origin.as_deref())
    };
    for hint in hints {
        verve::transport::connection_hint(runtime.context(), &hint.url, hint.kind);
    }
}

pub(super) fn hint_preconnect(context: &boa_engine::Context, hint: PreconnectHint) {
    let should_send = shared(context)
        .borrow_mut()
        .load
        .preload_scanner
        .record_preconnect(&hint);
    if should_send {
        verve::transport::connection_hint(context, &hint.url, hint.kind);
    }
}

/// Looks ahead through the parser's unread network HTML bytes and starts speculative subresource
/// fetches whenever the parser is blocked on a script or stylesheet.
pub(super) fn scan_ahead(doc: &Document, runtime: &mut verve::Runtime) {
    let batch = {
        let mut state = doc.state.borrow_mut();
        let doc_base = state.base_url();
        let env = state.env.clone();
        if !state.universal_access && state.load.preload_scanner.document_origin.is_none() {
            state.load.preload_scanner.document_origin =
                Some(state.document_origin(state.dom.document));
        }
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
        verve::transport::connection_hint(runtime.context(), &hint.url, hint.kind);
    }
    if batch.candidates.is_empty() {
        return;
    }
    let to_fetch = register_candidates(doc, batch.candidates);
    for (cand, key) in to_fetch {
        net::start_preload(
            runtime.context(),
            (cand.url, cand.destination),
            (cand.cors, cand.policy),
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
                    || state.images.loading.contains_key(&key.url)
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
    result: net::Received,
) {
    let waiters = {
        let mut state = doc.state.borrow_mut();
        match state.load.preloads.remove(&key) {
            Some(PreloadEntry::Sheets { waiters, .. }) => waiters,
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

/// 普通前瞻允许读取部分属性，提前连接则必须确认策略和凭证属性没有被截断。
fn complete_head_attrs(attrs: &str) -> bool {
    let mut iter = AttrIter::new(attrs);
    let mut start = 0;
    while let Some((name, value)) = iter.next() {
        let raw = &attrs[start..iter.pos];
        if !raw.as_bytes()[0].is_ascii_whitespace()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b':' | b'_'))
            || raw.contains(['<', '\0'])
        {
            return false;
        }
        let Some(tail) = raw.trim_ascii_start().strip_prefix(name) else {
            return false;
        };
        if let Some(after) = tail.trim_ascii_start().strip_prefix('=') {
            let after = after.trim_ascii_start();
            if after.is_empty()
                || (!after.starts_with(['"', '\'']) && value.contains(['"', '\'', '`', '=']))
            {
                return false;
            }
        }
        // 无值属性的迭代器会提前吃掉后面的空白。
        start += raw.trim_ascii_end().len();
    }
    iter.pos == attrs.len() && matches!(attrs[start..].trim_ascii(), "" | "/")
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
            policy: None,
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
        policy: None,
    })
}

fn link_preconnect_hint(attrs: &str, base: &Url, origin: Option<&str>) -> Option<PreconnectHint> {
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
    Some(PreconnectHint::new(
        url,
        is_preconnect,
        find_attr(attrs, "crossorigin").as_deref(),
        origin,
    ))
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
        policy: None,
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
            policy: None,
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
                cors: CorsMode::of_attribute(find_attr(attrs, "crossorigin").as_deref()),
                policy: None,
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
                cors: CorsMode::of_attribute(find_attr(attrs, "crossorigin").as_deref()),
                policy: None,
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
                policy: None,
            });
        }
        if trimmed.eq_ignore_ascii_case("font") {
            let href = find_attr(attrs, "href")?;
            let url = prefetchable_url(base, &href)?;
            return Some(Candidate {
                url,
                destination: Destination::Font,
                cors: CorsMode::Cors { credentials: false },
                policy: None,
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
                policy: None,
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
        let mut scanner = Scanner {
            document_origin: Some(base.origin().ascii_serialization()),
            ..Scanner::default()
        };
        let (used, found) = scanner.scan(html, true, &base, &env);
        assert_eq!(used, html.len());
        found
    }

    #[test]
    fn head_hints_stop_at_policy_and_parser_boundaries() {
        let url = Url::parse("https://site.test/").unwrap();
        let link = "<link rel=preconnect href=https://cdn.test crossorigin>";
        for prefix in [
            "<base href=https://elsewhere.test>",
            "<meta http-equiv=Content-Security-Policy content=\"default-src 'none'\">",
            "<meta name=referrer content=no-referrer>",
            "<script type=importmap>",
            "<style>",
            "<template>",
            "<!--",
            "<body>",
            "<iframe>",
            "<link rel=stylesheet href=/style.css><script src=/app.js></script>",
        ] {
            let mut scanner = Scanner::default();
            let text = format!("{prefix}{link}");
            assert!(scanner.head_hints(&text, &url, None).is_empty(), "{prefix}");
            assert_eq!(scanner.emitted, 0);
        }
        for text in [
            "<link rel=preconnect href=/relative>",
            "<link rel=preconnect href=https://cdn.test media=print>",
            "<link rel=preconnect href=https://cdn.test",
            "<link rel=preconnect href=file:///tmp>",
        ] {
            assert!(Scanner::default().head_hints(text, &url, None).is_empty());
        }
        let beyond = format!("{}{link}", " ".repeat(4096));
        assert!(
            Scanner::default()
                .head_hints(&beyond, &url, None)
                .is_empty()
        );
    }

    #[test]
    fn head_hints_reject_partial_attributes_before_credentials_and_policy() {
        let url = Url::parse("https://site.test/").unwrap();
        let origin = Some("https://site.test");
        let valid = r#"<link rel="preconnect" href="https://cdn.test" crossorigin>"#;
        for malformed in [
            "<link rel=preconnect href=https://cdn.test = crossorigin>",
            "<meta charset=utf-8 = http-equiv=Content-Security-Policy>",
            "<link rel=preconnect href=https://cdn.test crossorigin=>",
            r#"<link rel="preconnect"href="https://cdn.test" crossorigin>"#,
        ] {
            let mut scanner = Scanner::default();
            let input = format!("{malformed}{valid}");
            assert!(
                scanner.head_hints(&input, &url, origin).is_empty(),
                "{malformed}"
            );
            assert!(scanner.preconnected.is_empty());
        }
        let mut scanner = Scanner::default();
        let text = format!(
            r#"<!DOCTYPE html><html lang="en" data-dark-theme="dark">
            <head><meta charset="utf-8">
            <link rel="dns-prefetch" href="https://cdn.test">{valid}<script type="importmap">"#
        );
        let hints = scanner.head_hints(&text, &url, origin);
        assert_eq!(hints.len(), 2);
        assert_eq!(hints[0].kind, ConnectionHint::Dns);
        assert_eq!(
            hints[1].kind,
            ConnectionHint::Connect { credentials: false }
        );
    }

    #[test]
    fn streaming_head_connects_before_parser_and_shares_its_budget() {
        use crate::load::{LoadResult, Piece};

        std::thread::Builder::new()
            .stack_size(16 << 20)
            .spawn(|| {
                let mut runtime = verve::Runtime::new();
                let doc = crate::install(&mut runtime, crate::Options::default()).expect("DOM");
                let initial = Url::parse("https://initial.test/").unwrap();
                doc.start_load(&mut runtime, &initial);
                let head = LoadResult {
                    status: 200,
                    url: Url::parse("https://final.test/").unwrap(),
                    mime: Some("text/html; charset=utf-8".into()),
                    headers: vec![],
                    body: Ok(vec![]),
                };
                doc.document_piece(&mut runtime, Piece::Head(head));
                let text = br#"<!DOCTYPE html><html lang="en"><head><meta charset="utf-8">
                    <link rel=dns-prefetch href=https://cdn.test>
                    <link rel=preconnect href=https://cdn.test crossorigin>
                    <link rel=preconnect href=https://final.test crossorigin>
                    <script>window.ran = true</script>
                    <link rel=preconnect href=https://later.test>"#;
                doc.document_piece(&mut runtime, Piece::Bytes(text.to_vec()));
                {
                    let state = doc.state.borrow();
                    assert!(state.dom.query(state.dom.document, "link").is_none());
                    let scanner = &state.load.preload_scanner;
                    assert_eq!(scanner.preconnected.len(), 2);
                    assert!(scanner.preconnected["https://cdn.test:443"].anonymous);
                    assert!(scanner.preconnected["https://final.test:443"].credentialed);
                    assert_eq!(scanner.emitted, 0);
                    assert!(state.load.preloads.is_empty());
                }
                doc.document_piece(&mut runtime, Piece::End);
                doc.pump_loads(&mut runtime);
                let state = doc.state.borrow();
                assert!(state.dom.query(state.dom.document, "link").is_some());
                assert_eq!(state.load.preload_scanner.preconnected.len(), 3);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn preconnect_hint_pool_selection_matches_document_origin() {
        let hints = scan_all(
            r#"
            <base href="https://cdn.test/">
            <link rel=dns-prefetch href=/assets>
            <link rel=preconnect crossorigin href=/styles>
            <link rel=preconnect crossorigin="" href=/other>
            <link rel=preconnect crossorigin=anonymous href=/more>
            <link rel=preconnect crossorigin=use-credentials href=/account>
            <link rel=preconnect href=/again>
            <link rel=dns-prefetch href=/already>
            <link rel=preconnect crossorigin href="https://example.com:443/">
            <link rel=preconnect crossorigin href="https://example.com:444/">
            <link rel=preconnect href="https://third.test/">
        "#,
        )
        .preconnects;
        let credentials = ConnectionHint::Connect { credentials: true };
        let anonymous = ConnectionHint::Connect { credentials: false };
        assert_eq!(
            hints.iter().map(|h| h.kind).collect::<Vec<_>>(),
            [
                ConnectionHint::Dns,
                anonymous,
                credentials,
                credentials,
                anonymous,
                credentials
            ]
        );
        assert_eq!(hints[1].url.host_str(), Some("cdn.test"));
    }

    #[test]
    fn preconnect_origin_limit_allows_upgrade_but_not_another_site() {
        let mut scanner = Scanner::default();
        let mut hint = PreconnectHint {
            url: Url::parse("https://cdn.test/").expect("URL"),
            kind: ConnectionHint::Dns,
        };
        for i in 0..MAX_PRECONNECTS {
            hint.url
                .set_host(Some(&format!("cdn{i}.test")))
                .expect("host");
            assert!(scanner.record_preconnect(&hint));
            assert!(!scanner.record_preconnect(&hint));
        }
        hint.kind = ConnectionHint::Connect { credentials: false };
        assert!(scanner.record_preconnect(&hint));
        assert!(!scanner.record_preconnect(&hint));
        hint.url.set_host(Some("extra.test")).expect("host");
        assert!(!scanner.record_preconnect(&hint));
    }

    #[test]
    fn preconnect_dom_uses_fetch_route_and_never_resolves_proxy_targets_locally() {
        use std::sync::{Arc, Mutex};
        use verve::transport::{Transport, TransportReply, TransportRequest, TransportRoute};

        #[derive(Default)]
        struct Hints(Mutex<Vec<(ConnectionHint, TransportRoute)>>);

        impl Transport for Hints {
            fn start(&self, _: TransportRequest, _: TransportReply) {
                panic!("hints must not start HTTP requests")
            }
            fn pull(&self, _: u64) {}
            fn cancel(&self, _: u64) {}
            fn connection_hint(&self, _: &Url, kind: ConnectionHint, route: TransportRoute) {
                self.0.lock().expect("hints").push((kind, route));
            }
        }

        std::thread::Builder::new()
            .stack_size(16 << 20)
            .spawn(|| {
                let mut runtime = verve::Runtime::new();
                let doc = crate::install(&mut runtime, crate::Options::default()).expect("DOM");
                let log = Arc::new(Hints::default());
                runtime.set_permissions(verve::Permissions::all());
                runtime.set_transport(Some(log.clone()));
                runtime.set_proxy_env(Some(verve::ProxyEnv {
                    https_proxy: Some("http://proxy.test:3128".into()),
                    no_proxy: Some("example.com".into()),
                    ..Default::default()
                }));
                doc.load_html(
                    &mut runtime,
                    "https://example.com/",
                    r#"<!doctype html>
                <base href="https://cdn.test/">
                <link rel=dns-prefetch href=/assets>
                <link rel=preconnect crossorigin href=/styles>
                <link rel=preconnect crossorigin=anonymous href=/scripts>
                <link rel=preconnect href=/other>
                <link rel=dns-prefetch href=https://example.com/>
                <link rel=preconnect crossorigin href=https://example.com/>
            "#,
                );
                let proxy = TransportRoute::Proxy {
                    host: "proxy.test".into(),
                    port: 3128,
                    authorization: None,
                };
                let normal = ConnectionHint::Connect { credentials: true };
                assert_eq!(
                    log.0.lock().expect("log").as_slice(),
                    [
                        (
                            ConnectionHint::Connect { credentials: false },
                            proxy.clone()
                        ),
                        (normal, proxy),
                        (ConnectionHint::Dns, TransportRoute::Direct),
                        (normal, TransportRoute::Direct),
                    ]
                );
            })
            .expect("thread")
            .join()
            .expect("DOM test");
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
        assert_eq!(batch.preconnects[0].kind, ConnectionHint::Dns);
        assert_eq!(
            batch.preconnects[1].kind,
            ConnectionHint::Connect { credentials: true }
        );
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

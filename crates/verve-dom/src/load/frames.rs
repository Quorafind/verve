//! Frames: an `<iframe>` whose `src` names a place is given the document the loader brings from
//! there, as a browser navigates the frame (HTML's "process the iframe attributes" and
//! "navigate"). Each frame's document keeps its own address, which its `URL`, its base URL and
//! the URLs its elements name follow; its own encoding, its parent's when it says none; and its
//! own origin, which decides whether the window's scripts may reach into it. A parser of the
//! frame's own reads the document, and runs its scripts in the frame's realm
//! (`frame_parse.rs`).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use boa_engine::Context;
use encoding_rs::{Encoding, UTF_8};
use url::Url;

use verve::browser_net::PageReferrer;

use super::{LoadResult, Referral, net};
use crate::charset::{read_document, read_text, read_xml};
use crate::dom::NodeId;
use crate::request::FormBody;
use crate::state::{State, shared};

/// How deep frames may go inside frames.
const DEEPEST: usize = 16;

/// The address of each frame's document, and the navigation each frame is on.
#[derive(Debug, Default)]
pub(crate) struct Frames {
    /// Each frame's document's address; a frame's document with none is at `about:blank`.
    urls: HashMap<NodeId, Url>,
    /// The navigation each `<iframe>` is on: what comes for an older one is dropped.
    navigations: HashMap<NodeId, u64>,
    next: u64,
    /// The page and the address each `<iframe>`'s navigation under way was asked with.
    asked: HashMap<NodeId, (PageReferrer, Url)>,
    /// What each `<iframe>`'s document that has come and is about to be read came with.
    pub(super) arriving: HashMap<NodeId, Referral>,
    /// Each frame's document's base URL, with the revision of the tree it was found at: every
    /// URL its elements name is parsed against it.
    bases: RefCell<HashMap<NodeId, (u64, Url)>>,
    /// The world (realm) of each frame's document that has one, and back.
    worlds: HashMap<NodeId, verve::WorldId>,
    documents: HashMap<verve::WorldId, NodeId>,
}

impl Frames {
    pub(super) fn forget(&mut self, gone: &HashSet<NodeId>) {
        self.urls.retain(|doc, _| !gone.contains(doc));
        self.navigations.retain(|iframe, _| !gone.contains(iframe));
        self.asked.retain(|iframe, _| !gone.contains(iframe));
        self.arriving.retain(|iframe, _| !gone.contains(iframe));
        self.bases.borrow_mut().retain(|doc, _| !gone.contains(doc));
    }

    /// Notes what the navigation of `iframe` that starts is referred from.
    pub(super) fn asked_from(&mut self, iframe: NodeId, asked: Option<(PageReferrer, Url)>) {
        match asked {
            Some(asked) => self.asked.insert(iframe, asked),
            None => self.asked.remove(&iframe),
        };
    }

    /// The world of the frame's document `doc`, if it has one yet.
    pub(crate) fn world_of(&self, doc: NodeId) -> Option<verve::WorldId> {
        self.worlds.get(&doc).copied()
    }

    /// The frame's document whose world `world` is; `None` for the window's world and an
    /// isolated one.
    pub(crate) fn document_of_world(&self, world: verve::WorldId) -> Option<NodeId> {
        self.documents.get(&world).copied()
    }

    /// Notes that `world` is the realm of the frame's document `doc`.
    pub(crate) fn attach_world(&mut self, doc: NodeId, world: verve::WorldId) {
        self.worlds.insert(doc, world);
        self.documents.insert(world, doc);
    }

    /// Whether any subframe currently owns a realm world.
    pub(crate) fn has_worlds(&self) -> bool {
        !self.worlds.is_empty()
    }

    /// Lets go of the worlds of the documents no frame shows any more (`shown` says which do):
    /// answers them, for the caller to discard.
    pub(crate) fn retire_worlds(&mut self, shown: impl Fn(NodeId) -> bool) -> Vec<verve::WorldId> {
        if self.worlds.is_empty() {
            return Vec::new();
        }
        let gone: Vec<(NodeId, verve::WorldId)> = self
            .worlds
            .iter()
            .filter(|(doc, _)| !shown(**doc))
            .map(|(doc, world)| (*doc, *world))
            .collect();
        for (doc, world) in &gone {
            self.worlds.remove(doc);
            self.documents.remove(world);
        }
        gone.into_iter().map(|(_, world)| world).collect()
    }

    /// The frame's document `doc` is at `url` now, its document the same (a fragment, `pushState`).
    pub(crate) fn move_to(&mut self, doc: NodeId, url: Url) {
        self.urls.insert(doc, url);
        self.bases.get_mut().remove(&doc);
    }

    /// Starts a navigation of `iframe`, which takes over from any it was on.
    fn begin(&mut self, iframe: NodeId) -> u64 {
        self.next += 1;
        self.navigations.insert(iframe, self.next);
        self.next
    }

    fn is_current(&self, iframe: NodeId, navigation: u64) -> bool {
        self.navigations.get(&iframe) == Some(&navigation)
    }
}

/// What a response is shown as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// HTML markup.
    Html,
    /// XML markup (`application/xml`, `text/xml`, `application/xhtml+xml`, `*+xml`).
    Xml,
    /// Text shown as it is: `text/plain`, a script, a sheet, JSON.
    Text,
    Image,
    /// What a browser saves rather than shows.
    Other,
}

impl Kind {
    /// What a response with the `Content-Type` `mime` is shown as; one without any is markup.
    pub(crate) fn of(mime: Option<&str>) -> Self {
        let Some(mime) = mime else {
            return Self::Html;
        };
        let essence = mime_essence(mime);
        match essence.as_str() {
            "" | "text/html" => Self::Html,
            "application/xhtml+xml" | "text/xml" | "application/xml" | "image/svg+xml" => Self::Xml,
            "application/json"
            | "application/javascript"
            | "application/x-javascript"
            | "application/ecmascript" => Self::Text,
            essence if essence.ends_with("+xml") => Self::Xml,
            essence if essence.ends_with("+json") || essence.starts_with("text/") => Self::Text,
            essence if essence.starts_with("image/") => Self::Image,
            _ => Self::Other,
        }
    }
}

/// Whether a browser saves a document of the `Content-Type` `mime`. Types Chromium sniffs, or
/// cannot read, are still shown.
pub(super) fn is_saved(mime: &str) -> bool {
    let essence = mime_essence(mime);
    Kind::of(Some(mime)) == Kind::Other
        && essence.contains('/')
        && !matches!(
            essence.as_str(),
            "unknown/unknown" | "application/unknown" | "*/*"
        )
}

/// The MIME type essence (`type/subtype`, lower-cased, without parameters).
pub(crate) fn mime_essence(mime: &str) -> String {
    mime.split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

/// The markup a document of `kind` at `url` is read from, and the encoding it is in. Text goes
/// in a `<pre>`, as Chromium shows it; a picture in an `<img>`.
pub(crate) fn markup_of(
    kind: Kind,
    bytes: &[u8],
    mime: Option<&str>,
    url: &Url,
    parent: Option<&'static Encoding>,
) -> (String, &'static Encoding) {
    let local = !net::is_network(url.scheme());
    match kind {
        Kind::Html => read_document(bytes, mime, local, parent),
        Kind::Xml => read_xml(bytes, mime),
        Kind::Text => {
            let (text, encoding) = read_text(bytes, mime, local, parent);
            let mut markup = String::with_capacity(text.len() + 80);
            // The newline after `<pre>` is the parser's to drop, so the text's own first one
            // stays.
            markup.push_str("<pre style=\"word-wrap: break-word; white-space: pre-wrap;\">\n");
            for c in text.chars() {
                match c {
                    '&' => markup.push_str("&amp;"),
                    '<' => markup.push_str("&lt;"),
                    // Text reads a NUL as U+FFFD, where markup would drop it.
                    '\0' => markup.push('\u{fffd}'),
                    c => markup.push(c),
                }
            }
            markup.push_str("</pre>");
            (markup, encoding)
        }
        Kind::Image => {
            let src = url.as_str().replace('&', "&amp;").replace('"', "&quot;");
            let markup = format!("<body style=\"margin: 0px\"><img src=\"{src}\"></body>");
            (markup, UTF_8)
        }
        Kind::Other => (String::new(), UTF_8),
    }
}

fn is_about(url: &Url, path: &str) -> bool {
    url.scheme() == "about" && url.path() == path
}

impl State {
    /// The address of the document `doc`: the window's, or a frame's own (`about:blank` for a
    /// frame's that has none); else, for a document a script made, the window's.
    pub(crate) fn document_url(&self, doc: NodeId) -> Url {
        if doc == self.dom.document {
            return self.url.clone();
        }
        match self.load.frames.urls.get(&doc) {
            Some(url) => url.clone(),
            None if self.dom.iframe_host(doc).is_some() => about("blank"),
            None => self.url.clone(),
        }
    }

    /// The base URL of the document `doc`: its first `<base href>` against its address. A
    /// frame's document at `about:blank` or `about:srcdoc` has its parent's (HTML's "fallback
    /// base URL").
    pub(crate) fn document_base(&self, doc: NodeId) -> Url {
        if doc == self.dom.document {
            return self.base_url();
        }
        let revision = self.dom.revision;
        if let Some((at, base)) = self.load.frames.bases.borrow().get(&doc)
            && *at == revision
        {
            return base.clone();
        }
        let url = self.document_url(doc);
        let fallback = match self.dom.iframe_host(doc) {
            Some(host) if is_about(&url, "blank") || is_about(&url, "srcdoc") => {
                self.document_base(self.dom.node_document(host))
            }
            _ => url,
        };
        let base = self.dom.descendants(doc).into_iter().find(|&node| {
            self.dom.get(node).is_some_and(|n| {
                n.namespace == crate::dom::Namespace::Html
                    && n.tag() == Some("base")
                    && n.attr("href").is_some()
            })
        });
        let base = base
            .and_then(|node| self.dom.get_attr(node, "href"))
            .and_then(|href| fallback.join(href.trim_ascii()).ok())
            .unwrap_or(fallback);
        let mut bases = self.load.frames.bases.borrow_mut();
        bases.insert(doc, (revision, base.clone()));
        base
    }

    /// `input` parsed as a URL by the document `node` is in: against that document's base URL,
    /// its query in that document's encoding.
    pub(crate) fn parse_url_for(&self, node: NodeId, input: &str) -> Result<Url, url::ParseError> {
        let doc = self.dom.node_document(node);
        if doc == self.dom.document {
            return self.parse_url(input);
        }
        let encoding = self.dom.document_encoding(doc);
        crate::charset::parse_url(&self.document_base(doc), input, encoding)
    }

    /// The document whose origin `doc` has: a frame's document at `about:blank` or
    /// `about:srcdoc` has its parent's, and one at a `blob:` the window's, whose scripts alone
    /// make blobs.
    pub(crate) fn origin_document(&self, doc: NodeId) -> NodeId {
        let url = self.document_url(doc);
        match self.dom.iframe_host(doc) {
            Some(host) if is_about(&url, "blank") || is_about(&url, "srcdoc") => {
                self.origin_document(self.dom.node_document(host))
            }
            Some(_) if url.scheme() == "blob" => self.dom.document,
            _ => doc,
        }
    }

    /// Whether a document at `url` has the origin of the document `doc`: local pages (`file:`)
    /// each other's too, as Electron lets them be.
    pub(super) fn shares_origin(&self, url: &Url, doc: NodeId) -> bool {
        let other = self.document_url(self.origin_document(doc));
        (url.scheme() == "file" && other.scheme() == "file")
            || self.schemes.same_origin(url, &other)
    }

    /// Whether `doc` is fully active: the window's document, or one a frame in the page shows in
    /// a document that is. A frame's document is not once its `<iframe>` is removed or the frame
    /// goes to another.
    pub(crate) fn fully_active(&self, doc: NodeId) -> bool {
        let mut doc = doc;
        for _ in 0..=DEEPEST + 1 {
            if doc == self.dom.document {
                return true;
            }
            match self.dom.iframe_host(doc) {
                Some(iframe)
                    if self.dom.is_connected_iframe(iframe)
                        && self.dom.iframe_document(iframe) == Some(doc) =>
                {
                    doc = self.dom.node_document(iframe);
                }
                _ => return false,
            }
        }
        false
    }

    /// The origin of the document `doc` as `self.origin` and a message's `origin` write it:
    /// `"null"` for an opaque one (a frame sandboxed without `allow-same-origin`), its parent's
    /// for `about:blank` and `about:srcdoc`.
    pub(crate) fn document_origin(&self, doc: NodeId) -> String {
        if self.sandboxed(doc, "allow-same-origin") {
            return "null".to_owned();
        }
        self.origin_text(&self.document_url(self.origin_document(doc)))
    }

    /// Persistent opaque origin identity for `doc`, allocated once per document.
    pub(crate) fn opaque_id_for(&mut self, doc: NodeId) -> u64 {
        *self
            .opaque_origins
            .entry(doc)
            .or_insert_with(verve::origin::fresh_opaque_id)
    }

    /// The structured WHATWG origin of `doc` (tuple or persistent opaque identity), for the
    /// `Origin` API (`Origin.from(window)` and `Origin.from(messageEvent)`).
    pub(crate) fn document_origin_value(&mut self, doc: NodeId) -> verve::origin::OriginValue {
        if self.sandboxed(doc, "allow-same-origin") {
            return verve::origin::OriginValue::Opaque(self.opaque_id_for(doc));
        }
        let origin_doc = self.origin_document(doc);
        let url = self.document_url(origin_doc);
        match url.origin() {
            url::Origin::Tuple(scheme, host, port) => verve::origin::OriginValue::Tuple {
                scheme,
                host: host.to_string(),
                port,
            },
            url::Origin::Opaque(_) => {
                verve::origin::OriginValue::Opaque(self.opaque_id_for(origin_doc))
            }
        }
    }

    /// The origin of `url`, written: `file://` for a local page's, as Chromium writes it.
    pub(crate) fn origin_text(&self, url: &Url) -> String {
        if url.scheme() == "file" {
            return "file://".to_owned();
        }
        self.schemes.origin_of(url)
    }

    /// Whether the documents `a` and `b` have the same origin: one an opaque origin is the same
    /// as only where it came from, and a frame sandboxed without `allow-same-origin` has one.
    /// Without web security every document of the page is taken for one of the same.
    pub(crate) fn same_origin_documents(&self, a: NodeId, b: NodeId) -> bool {
        if self.universal_access {
            return true;
        }
        if a != b
            && (self.sandboxed(a, "allow-same-origin") || self.sandboxed(b, "allow-same-origin"))
        {
            return false;
        }
        let (a, b) = (self.origin_document(a), self.origin_document(b));
        a == b || self.shares_origin(&self.document_url(a), b)
    }

    /// Whether the frame that shows `doc`, or a frame it is in, is sandboxed without the keyword
    /// `allow`: it has a `sandbox` attribute (or inherited host/CSP sandbox), and that does not
    /// name it.
    pub(crate) fn sandboxed(&self, doc: NodeId, allow: &str) -> bool {
        let mut doc = doc;
        for _ in 0..=DEEPEST {
            let Some(iframe) = self.dom.iframe_host(doc) else {
                return !self.inherited_sandbox.allows(allow);
            };
            if let Some(tokens) = self.dom.get_attr(iframe, "sandbox")
                && !tokens
                    .split_ascii_whitespace()
                    .any(|token| token.eq_ignore_ascii_case(allow))
            {
                return true;
            }
            doc = self.dom.node_document(iframe);
        }
        !self.inherited_sandbox.allows(allow)
    }

    /// Computes the monotonically narrowed effective `SandboxFlags` that a child frame hosted by
    /// `iframe` must inherit (combining host-inherited sandbox, every enclosing `<iframe>`'s
    /// `sandbox` attribute, and `iframe`'s own `sandbox` attribute).
    pub(crate) fn effective_iframe_sandbox(&self, iframe: NodeId) -> crate::SandboxFlags {
        let mut flags = self.inherited_sandbox;
        let mut chain = Vec::new();
        let mut cur = Some(iframe);
        while let Some(node) = cur
            && chain.len() <= DEEPEST
        {
            chain.push(node);
            let doc = self.dom.node_document(node);
            cur = self.dom.iframe_host(doc);
        }
        for node in chain.into_iter().rev() {
            if let Some(tokens) = self.dom.get_attr(node, "sandbox") {
                flags = flags.restrict(crate::SandboxFlags::from_attr(&tokens));
            }
        }
        flags
    }

    /// Whether navigating `iframe` to `url` should be delegated to an out-of-process child
    /// renderer (Site Isolation / OOPIF): enabled whenever a [`RemoteFrameBridge`] is attached,
    /// `web_security` is enabled, `url` is `http:`/`https:`, and either `url` is cross-origin
    /// relative to `iframe`'s owner document or the effective sandbox strips `allow-same-origin`.
    pub(crate) fn should_delegate_remote_iframe(&self, iframe: NodeId, url: &Url) -> bool {
        if self.frame_bridge.is_none() || self.universal_access {
            return false;
        }
        if !matches!(url.scheme(), "http" | "https") {
            return false;
        }
        let parent_doc = self.dom.node_document(iframe);
        let sandbox = self.effective_iframe_sandbox(iframe);
        !sandbox.allows_same_origin() || !self.shares_origin(url, parent_doc)
    }

    /// Whether the scripts and the handlers of the node `id` run: its document is shown by a
    /// window (the window's, a frame's) whose frame is not sandboxed without `allow-scripts`.
    pub(crate) fn runs_scripts(&self, id: NodeId) -> bool {
        self.dom.has_window(id) && !self.sandboxed(self.dom.node_document(id), "allow-scripts")
    }

    /// The documents `iframe` is in, from its own out to the window's.
    pub(crate) fn frame_ancestors(&self, iframe: NodeId) -> Vec<NodeId> {
        let mut found = Vec::new();
        let mut doc = self.dom.node_document(iframe);
        while found.len() <= DEEPEST && !found.contains(&doc) {
            found.push(doc);
            match self.dom.iframe_host(doc) {
                Some(host) => doc = self.dom.node_document(host),
                None => break,
            }
        }
        found
    }
}

fn about(path: &str) -> Url {
    Url::parse(&format!("about:{path}")).expect("an about: URL parses")
}

/// What a frame is to show next.
enum Target {
    /// Nothing changes: a frame in a page that loads nothing, or one that would frame a document
    /// it is in.
    Stay,
    /// A `javascript:` address: its script runs in the frame's window.
    Script(Url),
    /// A new `about:blank`, for a `src` that does not parse or names `about:`.
    Blank,
    /// Delegate to an out-of-process cross-origin renderer via [`crate::RemoteFrameBridge`].
    Remote(Url),
    Fetch(Url, u64),
}

/// Sends `iframe` to what its `src` names. A `src` that does not parse is `about:blank`; a
/// `javascript:` one runs its script in the frame's window, in a task of its own; one naming a
/// document the frame is in already (or frames too deep) is refused, as HTML's "shared
/// attribute processing steps" refuse it.
pub(crate) fn navigate(context: &mut Context, iframe: NodeId) {
    let target = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let src = state.dom.get_attr(iframe, "src").unwrap_or_default();
        let url = state.parse_url_for(iframe, src.trim_ascii()).ok();
        let ancestors = state.frame_ancestors(iframe);
        let framed = |url: &Url| {
            ancestors.len() > DEEPEST
                || ancestors.iter().any(|doc| {
                    let mut seen = state.document_url(*doc);
                    seen.set_fragment(None);
                    let mut url = url.clone();
                    url.set_fragment(None);
                    seen == url
                })
        };
        match url {
            None => Target::Blank,
            Some(url) if url.scheme() == "about" => Target::Blank,
            Some(url) if url.scheme() == "javascript" => Target::Script(url),
            Some(url) if !state.load.active || framed(&url) => Target::Stay,
            Some(url) if state.should_delegate_remote_iframe(iframe, &url) => Target::Remote(url),
            Some(url) => Target::Fetch(url, state.load.frames.begin(iframe)),
        }
    };
    match target {
        Target::Stay => {}
        Target::Remote(url) => {
            delegate_remote(context, iframe, url, false);
        }
        Target::Script(url) => {
            clear_remote_if_needed(context, iframe);
            let captures = (iframe, url.as_str().to_owned());
            let callback = verve::native::closure(context, "", 0, javascript_url, captures);
            verve::set_timeout(context, callback.into(), 0., false, Vec::new());
        }
        Target::Blank => {
            clear_remote_if_needed(context, iframe);
            let doc = {
                let state = shared(context);
                let mut state = state.borrow_mut();
                state.load.frames.begin(iframe);
                state.dom.load_iframe_document(iframe, "")
            };
            shared(context)
                .borrow_mut()
                .frame_navigated(iframe, doc, "about:blank", 200);
            arrived_at(context, iframe, doc, about("blank"));
        }
        // src 由承载 iframe 元素的父文档发起。
        Target::Fetch(url, navigation) => {
            clear_remote_if_needed(context, iframe);
            net::start_frame(context, url, (iframe, navigation), (iframe, false), None);
        }
    }
}

pub(crate) fn clear_remote_if_needed(context: &Context, iframe: NodeId) {
    let bridge = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        if state.dom.set_remote_iframe(iframe, false) {
            state.frame_bridge.clone()
        } else {
            None
        }
    };
    if let Some(bridge) = bridge {
        bridge.remove_frame(iframe);
    }
}

fn delegate_remote(context: &Context, iframe: NodeId, url: Url, user_activated: bool) {
    let (bridge, req) = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let Some(bridge) = state.frame_bridge.clone() else {
            return;
        };
        state.load.frames.begin(iframe);
        state.dom.detach_iframe_document(iframe);
        state.dom.set_remote_iframe(iframe, true);
        let sandbox = state.effective_iframe_sandbox(iframe);
        let name = state.dom.get_attr(iframe, "name").unwrap_or_default();
        let referrer_policy = state.dom.get_attr(iframe, "referrerpolicy");
        let parent_doc = state.dom.node_document(iframe);
        let referrer = (!state.sandboxed(parent_doc, "allow-same-origin"))
            .then(|| state.document_url(parent_doc).to_string());
        let req = crate::RemoteFrameRequest {
            owner_node: iframe,
            url: url.to_string(),
            sandbox,
            name,
            referrer_policy,
            referrer,
            user_activated,
        };
        (bridge, req)
    };
    bridge.navigate_frame(req);
}

/// HTML's "navigate to a `javascript:` URL", in its task: the script runs in the window of the
/// document the frame shows (unless the frame is sandboxed without `allow-scripts`), and a string
/// it ends with is the markup of the frame's new document, at the address of the one it replaces.
fn javascript_url(
    _: &boa_engine::JsValue,
    _: &[boa_engine::JsValue],
    captures: &(NodeId, String),
    context: &mut Context,
) -> boa_engine::JsResult<boa_engine::JsValue> {
    let (iframe, url) = (captures.0, &captures.1);
    let doc = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        if !state.dom.is_connected_iframe(iframe) {
            return Ok(boa_engine::JsValue::undefined());
        }
        let doc = match state.dom.iframe_document(iframe) {
            Some(doc) => doc,
            None => {
                // The frame's first `about:blank`, which one whose `src` was this address from the
                // start never had.
                let doc = state.dom.load_iframe_document(iframe, "");
                state.frame_navigated(iframe, doc, "about:blank", 200);
                doc
            }
        };
        state.runs_scripts(doc).then_some(doc)
    };
    let Some(doc) = doc else {
        return Ok(boa_engine::JsValue::undefined());
    };
    let Some(world) = crate::bind::frames::world_for(context, doc)? else {
        return Ok(boa_engine::JsValue::undefined());
    };
    let source = crate::dom::percent_decode_fragment(&url["javascript:".len()..]);
    let result = verve::in_world(context, world, |context| {
        context.eval(boa_engine::Source::from_bytes(source.as_bytes()))
    });
    let markup = match result {
        Ok(value) => match value.as_string() {
            Some(text) => text.to_std_string_lossy(),
            None => return Ok(boa_engine::JsValue::undefined()),
        },
        Err(error) => {
            verve::in_world(context, world, |context| verve::report(context, &error));
            return Ok(boa_engine::JsValue::undefined());
        }
    };
    let (doc, at) = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        if state.dom.iframe_document(iframe) != Some(doc) {
            return Ok(boa_engine::JsValue::undefined());
        }
        let at = state.document_url(doc);
        state.load.frames.begin(iframe);
        (state.dom.load_iframe_document(iframe, &markup), at)
    };
    shared(context)
        .borrow_mut()
        .frame_navigated(iframe, doc, at.as_str(), 200);
    arrived_at(context, iframe, doc, at);
    Ok(boa_engine::JsValue::undefined())
}

/// Location 赋值来自当前执行脚本的文档，它也可能通过 WindowProxy 导航其他帧。
pub(crate) fn go(context: &mut Context, iframe: NodeId, url: Url) {
    let client = crate::bind::frames::window_document(context);
    go_from(context, iframe, url, client, false, None);
}

/// 链接即使以父帧为目标，发起方也始终是链接所在的文档。
pub(crate) fn go_from(
    context: &mut Context,
    iframe: NodeId,
    url: Url,
    client: NodeId,
    user_activated: bool,
    body: Option<FormBody>,
) {
    let delegate = {
        let state = shared(context);
        let state = state.borrow();
        body.is_none() && state.should_delegate_remote_iframe(iframe, &url)
    };
    if delegate {
        delegate_remote(context, iframe, url, user_activated);
        return;
    }
    clear_remote_if_needed(context, iframe);
    let navigation = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        if !state.load.active {
            return;
        }
        // A fragment of the address the frame is at only moves it.
        if body.is_none()
            && url.fragment().is_some()
            && let Some(doc) = state.dom.iframe_document(iframe)
        {
            let (mut at, mut to) = (state.document_url(doc), url.clone());
            at.set_fragment(None);
            to.set_fragment(None);
            if at == to {
                state.load.frames.move_to(doc, url);
                state.touch();
                return;
            }
        }
        state.load.frames.begin(iframe)
    };
    let client = (client, user_activated);
    net::start_frame(context, url, (iframe, navigation), client, body);
}

/// `iframe` shows a document other than one fetched for it (its `srcdoc`, a `blob:`): what was
/// on its way is no longer wanted. The document is at `url`.
pub(crate) fn shown(context: &mut Context, iframe: NodeId, doc: NodeId, url: Url) {
    let state = shared(context);
    let mut state = state.borrow_mut();
    state.load.frames.begin(iframe);
    state.load.frames.urls.insert(doc, url);
}

/// The document a frame was sent to has come: it is read into the frame, which hears `load`. A
/// document whose `X-Frame-Options` or `frame-ancestors` refuses the pages the frame is in is not:
/// the frame shows one that says why, of an opaque origin, and the console says it.
pub(super) fn fetched(context: &mut Context, iframe: NodeId, navigation: u64, result: LoadResult) {
    let save;
    let (markup, xml_type, encoding, last_modified, url, headers, said) = {
        let state = shared(context);
        let state = state.borrow();
        if !state.dom.is_connected_iframe(iframe)
            || !state.load.frames.is_current(iframe, navigation)
        {
            return;
        }
        let url = result.url.clone();
        if let Some(refusal) = super::frame_policy::refusal(&state, iframe, &url, &result.headers) {
            let framing = state.document_origin(state.dom.node_document(iframe));
            let markup = super::frame_policy::refused_document(&refusal, &url, &framing);
            let said = super::frame_policy::console_text(&refusal, &url);
            drop(state);
            verve::console_line(context, verve::Level::Error, said);
            let refused_by = (-27, "ERR_BLOCKED_BY_RESPONSE");
            let state = shared(context);
            state
                .borrow_mut()
                .frame_failed(iframe, refused_by, url.as_str());
            let refused = Url::parse(REFUSED_URL).expect("a valid address");
            let (_, reads) = super::begin_frame(context, iframe, &markup, UTF_8, Some(refused));
            if !reads {
                fire_load(context, iframe);
            }
            return;
        }
        let said = match &result.body {
            Ok(_) => Ok(result.status),
            Err(error) => Err((error.code, error.description.clone())),
        };
        let last_modified = frame_last_modified(&result);
        save = (result.body.is_ok() && net::is_attachment(&result.headers))
            .then(|| net::save_request(url.to_string(), result.clone()));
        let (markup, xml_type, encoding) = frame_markup(&state, iframe, &result, save.is_some());
        (
            markup,
            xml_type,
            encoding,
            last_modified,
            url,
            result.headers,
            said,
        )
    };
    let address = url.to_string();
    if let Some(save) = save {
        shared(context).borrow_mut().requests.push(save);
    }
    if let Err((code, description)) = &said {
        let state = shared(context);
        let failure = (*code, description.as_str());
        state.borrow_mut().frame_failed(iframe, failure, &address);
    }
    record_frame_referral(context, iframe, &headers, &url);
    // Its own parser reads it, and fires its `load` when it is in.
    let (doc, reads) = match xml_type {
        Some(content_type) => {
            super::begin_xml_frame(context, iframe, &markup, &content_type, encoding, Some(url))
        }
        None => super::begin_frame(context, iframe, &markup, encoding, Some(url)),
    };
    if let Some(ms) = last_modified {
        shared(context).borrow_mut().last_modified.insert(doc, ms);
    }
    if let Ok(status) = said {
        let state = shared(context);
        state
            .borrow_mut()
            .frame_navigated(iframe, doc, &address, status);
    }
    if !reads {
        fire_load(context, iframe);
    }
}

fn record_frame_referral(
    context: &mut Context,
    iframe: NodeId,
    headers: &[(String, String)],
    url: &Url,
) {
    let state = shared(context);
    let frames = &mut state.borrow_mut().load.frames;
    let asked = frames.asked.remove(&iframe);
    let referral = Referral::new(headers, url, asked.as_ref());
    frames.arriving.insert(iframe, referral);
}

fn frame_last_modified(result: &LoadResult) -> Option<f64> {
    result
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("last-modified"))
        .and_then(|(_, value)| crate::cookies::parse_http_date(value))
        .map(|secs| secs as f64 * 1000.0)
}

fn frame_markup(
    state: &State,
    iframe: NodeId,
    result: &LoadResult,
    attachment: bool,
) -> (String, Option<String>, &'static Encoding) {
    let url = &result.url;
    match &result.body {
        // What is to be saved, or did not come, shows an empty document.
        Ok(bytes) if !attachment => {
            let mime = result.mime.as_deref();
            let kind = Kind::of(mime);
            // A document that says no encoding is in its parent's, when they share an origin.
            let parent_doc = state.dom.node_document(iframe);
            let parent = state
                .shares_origin(url, parent_doc)
                .then(|| state.dom.document_encoding(parent_doc));
            let (markup, encoding) = markup_of(kind, bytes, mime, url, parent);
            let xml_type = (kind == Kind::Xml).then(|| {
                mime.map(mime_essence)
                    .unwrap_or_else(|| "application/xml".into())
            });
            (markup, xml_type, encoding)
        }
        _ => (String::new(), None, UTF_8),
    }
}

/// Where the document a refused frame shows says it is: a `data:` address, so that its origin is
/// opaque (no page reaches into it, as none reaches into Chromium's error page).
const REFUSED_URL: &str = "data:text/html,refused-to-frame";

/// A frame's document is in at `url`: its elements are settled and the frame hears `load`.
fn arrived_at(context: &mut Context, iframe: NodeId, doc: NodeId, url: Url) {
    shared(context)
        .borrow_mut()
        .load
        .frames
        .urls
        .insert(doc, url);
    fire_load(context, iframe);
}

/// Settles what the new document brought (its sheets and pictures are asked for), then fires
/// `load` at the frame: before its window's, which waited for it.
pub(crate) fn fire_load(context: &mut Context, iframe: NodeId) {
    crate::bind::node::with_dom(context, |_| ());
    if let Err(error) = crate::bind::events::fire_at(context, iframe, "Event", "load", &[], true) {
        verve::report(context, &error);
    }
    shared(context).borrow_mut().frame_loaded(iframe);
}

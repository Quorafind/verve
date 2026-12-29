//! Loading a page: fetching its markup, reading it as it arrives, and running, in HTML's order,
//! what it brings — scripts (classic, `defer`, `async`, modules), stylesheets, images, fonts —
//! until `load`.
//!
//! The embedder supplies a [`Loader`] (what `file:` and its own schemes are) and calls
//! [`Document::pump_loads`] on its beat: that is the one place a result is taken and the page
//! moves on, so nothing here blocks the thread, and a parser that waits for a script or a
//! sheet simply stops being stepped until the thing it waits for has arrived.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;
use web_time::Instant;

use boa_engine::object::builtins::JsFunction;
use url::Url;
use verve::ImportMap;

use crate::html::{Step, StreamParser};
use crate::{Document, FontFaceId, FontOutcome, Request};

mod frame_parse;
mod frame_policy;
mod frame_tree;
mod frames;
mod handlers;
mod modules;
mod net;
mod preload;
mod script;
mod sheets;
mod svg;
pub(crate) mod timing;

pub(crate) use frame_parse::{begin as begin_frame, begin_xml as begin_xml_frame, ready_of};
pub use frame_tree::FrameEvent;
pub(crate) use frame_tree::FrameNumbers;
pub(crate) use frames::go as frame_go;
pub(crate) use frames::mime_essence;
pub(crate) use frames::navigate as navigate_frame;
pub(crate) use frames::shown as frame_shown;
pub(crate) use sheets::link_has_sheet;

pub(crate) fn is_xml_mime(mime: Option<&str>) -> bool {
    frames::Kind::of(mime) == frames::Kind::Xml
}
/// Attribute mutation hook for event handler attributes (`on*`) and `<link>` loading attributes.
pub(crate) fn attribute(context: &mut boa_engine::Context, node: crate::dom::NodeId, name: &str) {
    handlers::attribute(context, node, name);
    if matches!(name, "href" | "rel" | "media" | "disabled" | "as" | "title") {
        sheets::attribute_changed(context, node, name);
    }
}
pub(crate) use net::{
    allows_fetch, claims, fetch_now, fetch_response, forwards, is_network, navigable,
};
pub(crate) use script::report_to_window;
pub(crate) use script::{connected, install, write};

/// What a page fetches as it loads: its scripts, sheets, images, fonts, icons — and what its
/// relative `fetch`/XHR go to when the scheme is not the network's.
pub trait Loader: 'static {
    /// Starts fetching `url`. `done` is called on the realm's thread (the embedder queues it
    /// back, e.g. as a runtime task) exactly once.
    fn fetch(&self, request: LoadRequest, done: Box<dyn FnOnce(LoadResult)>);
    /// Whether this loader answers `scheme` (file, app, custom ones registered by P16).
    /// http/https/data/blob go through Verve's own fetch unless the loader claims them.
    fn handles(&self, scheme: &str) -> bool;
    /// Whether a page's `fetch` and `XMLHttpRequest` of `scheme` are answered by the realm's own
    /// `fetch`, which the embedder's `BrowserNet` hooks (streamed bodies, the request's headers
    /// and body, abort), instead of by [`Loader::fetch`]. The page's own loads of the scheme
    /// (scripts, sheets, images) still go through [`Loader::fetch`].
    fn forwards(&self, _scheme: &str) -> bool {
        false
    }
    /// Whether `fetch()`, which XHR is not, may use a scheme that [`Loader::forwards`]: a custom
    /// scheme registered without `supportFetchAPI` is refused by `fetch()` alone.
    fn allows_fetch(&self, _scheme: &str) -> bool {
        true
    }
    /// The schemes [`Loader::forwards`] whose answers a page of another origin may read
    /// (Electron's `corsEnabled`). A `cors` load (a module script, an element with
    /// `crossorigin`) of another forwarded scheme of another origin fails before it is asked
    /// for, as Electron 39.8.10's does; a `cors` load of one of these goes as asked. None by
    /// default.
    fn cors_schemes(&self) -> Vec<String> {
        Vec::new()
    }
}

/// What is asked of a [`Loader`].
#[derive(Clone, Debug)]
pub struct LoadRequest {
    pub url: Url,
    pub destination: Destination,
    /// The document that asked for it: `None` when the browser itself did (`loadURL`), so a
    /// loader can refuse what a page may not reach (`file:` from a page that is not one).
    pub initiator: Option<Url>,
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    /// Whether the server's CORS answer must allow it.
    pub cors: CorsMode,
}

/// How a load may cross origins: the Fetch standard's request mode for it (`docs/cors.md`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum CorsMode {
    /// Read whole, whatever its origin: a document, or an element without `crossorigin`.
    #[default]
    NoCors,
    /// Allowed by the server's CORS answer, or failed: a module script, a font, an element with
    /// `crossorigin`. `credentials` when it says `use-credentials`.
    Cors { credentials: bool },
}

impl CorsMode {
    /// The mode an element's `crossorigin` attribute asks for: none without one, and any value
    /// but `use-credentials` is `anonymous`.
    pub fn of_attribute(value: Option<&str>) -> Self {
        match value {
            None => Self::NoCors,
            Some(value) => Self::Cors {
                credentials: value.eq_ignore_ascii_case("use-credentials"),
            },
        }
    }
}

/// What a fetched thing is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Destination {
    Document,
    /// A frame's document (Fetch's `iframe`).
    Frame,
    Script,
    Module,
    Style,
    Image,
    Media,
    Font,
    Icon,
    Fetch,
}

/// What a [`Loader`] answers.
#[derive(Clone, Debug)]
pub struct LoadResult {
    /// `200` for what was read from a file.
    pub status: u16,
    /// The address it came from, after any redirect.
    pub url: Url,
    pub mime: Option<String>,
    pub headers: Vec<(String, String)>,
    pub body: Result<Vec<u8>, LoadError>,
}

/// Why nothing came: a Chromium net error, like `-6` (`ERR_FILE_NOT_FOUND`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadError {
    pub code: i32,
    pub description: String,
}

impl LoadResult {
    /// The answer for a request that failed with `code`.
    pub fn failed(url: Url, code: i32, description: &str) -> Self {
        Self {
            status: 0,
            url,
            mime: None,
            headers: Vec::new(),
            body: Err(LoadError {
                code,
                description: description.to_owned(),
            }),
        }
    }
}

/// What happened to the page as it loaded, in order: [`Document::take_load_events`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadEvent {
    Started,
    /// The page's document has come and replaces the last: `did-navigate`.
    Committed(String),
    /// 同一文档中的逐次历史变动。宿主通过 [`Document::track_in_page_urls`] 启用。
    InPageUrl(String),
    DomContentLoaded,
    Loaded,
    Failed {
        code: i32,
        description: String,
        url: String,
    },
    Title(String),
    Icons(Vec<String>),
    /// The parser reached `<body>` with every blocking sheet in: something can be drawn.
    FirstPaintable,
    /// What happened to one of the page's frames.
    Frame(FrameEvent),
}

/// Where the page is in loading: `document.readyState`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Ready {
    Loading,
    Interactive,
    #[default]
    Complete,
}

impl Ready {
    pub fn name(self) -> &'static str {
        match self {
            Ready::Loading => "loading",
            Ready::Interactive => "interactive",
            Ready::Complete => "complete",
        }
    }
}

type Inbox = Rc<RefCell<Vec<(u64, net::Received)>>>;

/// Short coalescing window to hold paint back while the initial HTML stream is still arriving
/// or a `<head>` blocking script precedes `<body>` ([`Document::holds_paint`]).
const ARRIVING_HOLD: Duration = Duration::from_millis(200);

/// Soft time budget for one [`Document::pump_loads`] turn so long script bursts yield to layout,
/// image decoding, and frame publishing between tasks.
const PUMP_BUDGET: Duration = Duration::from_millis(12);

/// The pieces of the window's document as the realm's `fetch` reads them, by the token of its
/// load: the page is read as they come.
type Pieces = Rc<RefCell<Vec<(u64, Piece)>>>;

/// A piece of a document read as it arrives.
pub(crate) enum Piece {
    /// Its head: a result whose body is empty.
    Head(LoadResult),
    Bytes(Vec<u8>),
    End,
    /// The body broke off.
    Failed(LoadError),
}

/// The window's document as it arrives ([`Piece`]): what it is, and how far it has been read.
struct Streaming {
    head: LoadResult,
    /// Markup, read as it comes; anything else is read whole at its end.
    markup: bool,
    /// The bytes held until the document's encoding is known (its first 1024, when the head
    /// names none), or all of a document that is not markup.
    held: Vec<u8>,
    /// Its decoder, once its encoding is known and the document committed.
    decoder: Option<encoding_rs::Decoder>,
}

impl Streaming {
    /// Whether enough is held to know the document's encoding: the first 1024 bytes, or the
    /// first three (where a byte order mark would be) when its `Content-Type` names one. That of
    /// a document of no network scheme (a custom scheme's) is known at its end: one that is all
    /// UTF-8 is read as that.
    fn knows_encoding(&self) -> bool {
        let named = crate::charset::declares_encoding(self.head.mime.as_deref());
        self.markup
            && net::is_network(self.head.url.scheme())
            && (self.held.len() >= 1024 || (named && self.held.len() >= 3))
    }
}

/// What a request in flight is for.
pub(crate) enum Wait {
    Document,
    /// The document of an `<iframe>`, on the navigation numbered.
    Frame(crate::dom::NodeId, u64),
    Script(crate::dom::NodeId),
    Module {
        script: Option<crate::dom::NodeId>,
        url: String,
        blocks_load: bool,
    },
    /// A `<link>`'s stylesheet or style preload fetch.
    Sheet {
        node: crate::dom::NodeId,
        blocking: bool,
        blocks_load: bool,
        url: String,
        cors: CorsMode,
    },
    /// A sheet a `<link>`'s sheet `@import`s.
    Import(crate::dom::NodeId, Box<crate::state::ImportSource>, bool),
    Image(String),
    Font(FontFaceId),
    /// A page's own `fetch`, answered by the loader: how to resolve and reject it.
    Fetch(JsFunction, JsFunction),
    /// A worker's script: the runtime's hook hears the text (and final URL), or why there is none.
    /// Carries the requested URL so same-origin redirect checks compare against the requesting
    /// frame's origin rather than always the top-level document's URL.
    #[cfg(feature = "web-worker")]
    Worker(Url, verve::WorkerScriptKind, verve::WorkerScript),
    /// A host-initiated fetch (such as media byte-range loading) answered through a Rust callback.
    Callback(Box<dyn FnOnce(LoadResult)>),
    /// A speculative HTML preload fetch shared with the real `<link>` / `<script>` consumer.
    Preload(preload::PreloadKey),
}

impl Wait {
    /// Whether `load` waits for it.
    fn holds_load(&self) -> bool {
        match self {
            Wait::Fetch(..) | Wait::Callback(_) | Wait::Preload(_) => false,
            #[cfg(feature = "web-worker")]
            Wait::Worker(..) => false,
            Wait::Module { blocks_load, .. } | Wait::Sheet { blocks_load, .. } => *blocks_load,
            _ => true,
        }
    }

    /// The element it is for, when it is for one.
    fn node(&self) -> Option<crate::dom::NodeId> {
        match self {
            Wait::Frame(node, _)
            | Wait::Script(node)
            | Wait::Sheet { node, .. }
            | Wait::Import(node, ..) => Some(*node),
            Wait::Module { script, .. } => *script,
            _ => None,
        }
    }
}

/// Lets the runtime's `new Worker(url)` fetch its script through the page's loader: the request
/// waits in the state until the next `pump_loads` sends it. The runtime asks this state for the
/// document's address, and which origin an address has (a custom scheme's, only when it is
/// standard), instead of reading the page's own `location`, which a script can replace.
#[cfg(feature = "web-worker")]
pub(crate) fn install_worker_source(runtime: &mut verve::Runtime, state: &crate::Shared) {
    if !state.borrow().load.active {
        return;
    }
    let (document, world_doc, origin, fetch) = (
        Rc::downgrade(state),
        Rc::downgrade(state),
        Rc::downgrade(state),
        Rc::downgrade(state),
    );
    runtime.set_worker_world_document(Some(Rc::new(move |world| {
        world_doc.upgrade().map(|state| {
            let state = state.borrow();
            let doc = state
                .load
                .frames
                .document_of_world(world)
                .unwrap_or(state.dom.document);
            state.document_base(doc)
        })
    })));
    runtime.set_worker_host(Some(verve::WorkerHost {
        document: Rc::new(move || document.upgrade().map(|state| state.borrow().url.clone())),
        origin: Rc::new(move |url| {
            origin.upgrade().map_or_else(
                || "null".to_owned(),
                |state| state.borrow().schemes.origin_of(url),
            )
        }),
        source: Rc::new(move |url, kind, script| {
            if let Some(state) = fetch.upgrade() {
                state
                    .borrow_mut()
                    .load
                    .workers
                    .push((url.clone(), kind, script));
            }
        }),
    }));
}

/// What a worker's script fetch comes to: the text and final URL, when the answer is a success
/// (a status of 200 to 299) and, for `SameOrigin` fetches, its final address after any redirect
/// has the document's origin; else why not. `Classic` (`importScripts()`) is fetched `no-cors`
/// and allows cross-origin addresses and redirects.
#[cfg(feature = "web-worker")]
fn worker_script(
    state: &crate::Shared,
    requested: &Url,
    kind: verve::WorkerScriptKind,
    result: LoadResult,
) -> Result<verve::FetchedWorkerScript, String> {
    let bytes = result.body.map_err(|error| error.description)?;
    if !(200..300).contains(&result.status) {
        return Err(format!("HTTP status {}", result.status));
    }
    if kind == verve::WorkerScriptKind::SameOrigin {
        let state = state.borrow();
        if !state.schemes.same_origin(&result.url, requested) {
            return Err(format!(
                "the script was redirected to {}, which is of another origin",
                result.url
            ));
        }
    }
    Ok(verve::FetchedWorkerScript {
        text: String::from_utf8_lossy(&bytes).into_owned(),
        url: Some(result.url),
    })
}

/// How far the page's markup has gone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Phase {
    /// The parser is still reading.
    #[default]
    Reading,
    /// Read to its end; `DOMContentLoaded` waits for the deferred scripts.
    Read,
    /// `DOMContentLoaded` has been heard.
    Interactive,
}

/// How a script is run among the page's others.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Flow {
    /// The parser waits for it.
    Blocking,
    /// After the parse, in order.
    Defer,
    /// As soon as it is here.
    Async,
    /// As soon as it is here, but after those inserted before it (`script.async = false`).
    Ordered,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Fetching,
    Ready,
    Failed,
}

/// A `<script>` the page has to run.
pub(crate) struct Script {
    pub node: crate::dom::NodeId,
    /// The document whose script it is, as it was when it was put on the list: the window's,
    /// or a frame's, whose parser and phases it is run among.
    pub home: crate::dom::NodeId,
    pub flow: Flow,
    pub module: bool,
    pub url: Option<Url>,
    pub text: String,
    pub status: Status,
}

impl Load {
    pub(crate) fn in_page_url(&mut self, url: &Url) {
        if self.track_in_page_urls {
            self.events.push(LoadEvent::InPageUrl(url.to_string()));
        }
    }

    /// Lets go of what is kept for nodes that were freed.
    pub(crate) fn forget(&mut self, gone: &HashSet<crate::dom::NodeId>) {
        self.timings.forget(gone);
        self.handled.retain(|(node, _)| !gone.contains(node));
        self.forced.retain(|node| !gone.contains(node));
        self.ordered.retain(|node| !gone.contains(node));
        self.linked.retain(|node, _| !gone.contains(node));
        self.style_preloads.retain(|node, _| !gone.contains(node));
        self.explicitly_enabled.retain(|node| !gone.contains(node));
        self.preferred_styles.retain(|doc, _| !gone.contains(doc));
        self.import_ranks
            .retain(|(node, _), _| !gone.contains(node));
        self.import_scopes
            .retain(|(node, _), _| !gone.contains(node));
        self.imports_coming.retain(|node, _| !gone.contains(node));
        self.link_events.retain(|node, _| !gone.contains(node));
        self.pending
            .retain(|waiter, _| !matches!(waiter, modules::Waiter::Script(node) | modules::Waiter::Preload(node) if gone.contains(node)));
        self.failed_graphs
            .retain(|waiter| !matches!(waiter, modules::Waiter::Script(node) | modules::Waiter::Preload(node) if gone.contains(node)));
        self.frame_parses.retain(|doc, _| !gone.contains(doc));
        self.frames.forget(gone);
        self.numbers.forget(gone);
    }

    /// The parser reading `doc`, and whether a script it stopped at is running (what is
    /// written then goes in where it stands): the window's own for its document `main`, a
    /// frame's for a frame's document being read; `None` for any other document.
    pub(crate) fn reading(
        &mut self,
        doc: crate::dom::NodeId,
        main: crate::dom::NodeId,
    ) -> Option<(&mut Option<StreamParser>, &mut bool)> {
        if doc == main {
            return Some((&mut self.parser, &mut self.writing));
        }
        let parse = self.frame_parses.get_mut(&doc)?;
        Some((&mut parse.parser, &mut parse.writing))
    }
}

/// The state of the page's loading, kept on [`crate::state::State`].
#[derive(Default)]
pub(crate) struct Load {
    pub loader: Option<Rc<dyn Loader>>,
    /// Whether this document loads: a loader was given, or a page was handed to it.
    pub active: bool,
    pub ready: Ready,
    pub events: Vec<LoadEvent>,
    track_in_page_urls: bool,
    pub current_script: Option<crate::dom::NodeId>,
    /// A parser-inserted script is running, or one it ran: the one time `document.write` is
    /// taken while the page is read.
    pub writing: bool,
    /// A script that does not hold the parser (`async`, `defer`, a module) is running: what it
    /// `document.write`s is ignored, with a console warning, as Chromium does.
    pub apart: bool,
    /// The event handler attributes read already, by element.
    pub handled: HashSet<(crate::dom::NodeId, String)>,
    /// Scripts a page made and ran: `script.async` stays true for them.
    pub forced: HashSet<crate::dom::NodeId>,
    pub parser: Option<StreamParser>,
    pub pending_xml_scripts: std::collections::VecDeque<crate::dom::NodeId>,
    pub pending_xml_templates: Vec<crate::dom::NodeId>,
    inbox: Inbox,
    pieces: Pieces,
    /// The window's document while it arrives.
    streaming: Option<Streaming>,
    next: u64,
    waiting: HashMap<u64, Wait>,
    timings: timing::Timings,
    pub scripts: Vec<Script>,
    /// How many `@import`s each sheet of a `<link>` (by its path) has asked for: the order their
    /// sheets go in.
    import_ranks: HashMap<(crate::dom::NodeId, Vec<usize>), usize>,
    /// What the rule that asked for each sheet still coming puts around it, by its path.
    import_scopes: HashMap<(crate::dom::NodeId, Vec<usize>), crate::css::ImportScope>,
    /// How many `@import`s of each `<link>` are still coming.
    imports_coming: HashMap<crate::dom::NodeId, usize>,
    /// The `<link>`s whose own sheet is in and whose event waits for the imports: which event.
    link_events: HashMap<crate::dom::NodeId, &'static str>,
    /// The `<link>`s already asked for, mapped to the request key (resolved URL / kind) so
    /// switching `rel="preload"` -> `rel="stylesheet"` or toggling `media`/`disabled` reuses the
    /// same fetch without duplicate requests while changing `href` starts a fresh load.
    pub(crate) linked: HashMap<crate::dom::NodeId, String>,
    /// 显式样式预加载的原始凭证模式。在途和已完成的响应都按此模式校验。
    style_preloads: HashMap<crate::dom::NodeId, CorsMode>,
    /// 显式移除 disabled 的 link；节点断开时仍保留，克隆不继承。
    explicitly_enabled: HashSet<crate::dom::NodeId>,
    preferred_styles: HashMap<crate::dom::NodeId, String>,
    /// Dynamic scripts that asked to run in order (`script.async = false`).
    pub ordered: HashSet<crate::dom::NodeId>,
    /// Stylesheets still coming that scripts wait for.
    pub blocking_sheets: usize,
    pub icons: Vec<String>,
    /// Events for elements, fired once what has arrived has been dealt with: a task of their
    /// own, after the script that was waiting for the sheet.
    pub notices: Vec<(crate::dom::NodeId, &'static str)>,
    pub modules: Rc<RefCell<HashMap<String, Rc<str>>>>,
    /// What was asked for that is not a module.
    requested: HashSet<String>,
    /// Sheets to ask for once the state is free of the borrow that found them.
    wanted: Vec<(Url, Wait)>,
    /// Worker scripts the runtime asked for (`new Worker(url)`, `importScripts`), and who hears.
    #[cfg(feature = "web-worker")]
    pub(crate) workers: Vec<(Url, verve::WorkerScriptKind, verve::WorkerScript)>,
    /// The modules asked for, so one that several graphs import is fetched once.
    mods: HashMap<String, modules::Mod>,
    /// The module scripts, dynamic imports, or preloads waiting for each module still coming.
    /// Each with whether the module is one its graph cannot do without: a literal `import()` is
    /// only fetched ahead, and fails when it runs, where the page can catch it.
    waiters: HashMap<String, HashMap<modules::Waiter, bool>>,
    /// The modules each waiter's graph still waits for.
    pending: HashMap<modules::Waiter, HashSet<String>>,
    failed_graphs: HashSet<modules::Waiter>,
    /// Dynamic `import(expr)` requests queued by the runtime to fetch on the next `pump_loads`.
    dyn_imports: Vec<(Url, u64)>,
    /// Original URL requested by each in-flight dynamic `import(expr)` id (for error messages).
    dyn_urls: HashMap<u64, String>,
    /// Completed dynamic `import(expr)` graphs ready to settle in the runtime.
    dyn_ready: Vec<(u64, Result<(), String>)>,
    /// `<link rel="modulepreload">` entries queued for non-blocking graph warmup.
    module_preloads: Vec<(crate::dom::NodeId, Url)>,
    /// Speculative HTML preloads keyed by `(url, destination, cors)`.
    pub(super) preloads: HashMap<preload::PreloadKey, preload::PreloadEntry>,
    /// Incremental lookahead scanner over unread network HTML bytes.
    preload_scanner: preload::Scanner,
    pub(crate) frames: frames::Frames,
    /// The number of each frame, as [`LoadEvent::Frame`] says them.
    pub(crate) numbers: FrameNumbers,
    /// The frames' documents being read by parsers of their own, and how far each one's load
    /// has gone.
    pub(crate) frame_parses: HashMap<crate::dom::NodeId, frame_parse::FrameParse>,
    pub import_map: Option<ImportMap>,
    /// Where each module that was redirected ended up, by the address it was asked for at.
    pub redirects: HashMap<String, Url>,
    /// The runtime's `fetch` as it was before the page could replace it.
    pub original_fetch: Option<boa_engine::JsValue>,
    /// `Response.prototype.url`'s getter as it was before the page could replace it: where a
    /// response of the runtime's own `fetch` came from, whatever the page says `url` is.
    pub original_response_url: Option<boa_engine::JsValue>,
    /// The document's own `fetch` (which asks the loader for the addresses it answers), as it was
    /// installed: what `XMLHttpRequest` asks through, whatever the page does to `window.fetch`.
    pub dom_fetch: Option<boa_engine::JsValue>,
    pub module_scripts_started: usize,
    pub phase: Phase,
    painted: bool,
    /// The last [`Document::pump_loads`] stopped so the page could be shown, with more to do.
    pub(super) resume: bool,
    /// When the window's document committed.
    committed_at: Option<Instant>,
    /// Top-level XML whose tree has been committed and parsed.
    pub(super) top_level_xml_read_pending: bool,
}

impl Load {
    /// Whether a worker script is still waiting to be sent through the loader.
    fn has_worker_requests(&self) -> bool {
        #[cfg(feature = "web-worker")]
        {
            !self.workers.is_empty()
        }
        #[cfg(not(feature = "web-worker"))]
        {
            false
        }
    }

    /// Drops cached ES module source strings once initial load has completed and no module graph
    /// or dynamic import is still loading.
    pub(crate) fn clear_idle_module_sources(&mut self) {
        if self.ready == Ready::Complete
            && self.pending.is_empty()
            && self.waiters.is_empty()
            && self.dyn_imports.is_empty()
            && self.dyn_ready.is_empty()
            && self.module_preloads.is_empty()
        {
            let mut mods = self.modules.borrow_mut();
            mods.clear();
            mods.shrink_to_fit();
            self.mods.clear();
        }
    }
}

impl Document {
    /// Allows documents in one browser profile to reuse parsed public stylesheet rules.
    /// Each document still loads the resource and checks its response independently.
    pub fn set_link_sheet_cache(&self, cache: crate::css::LinkSheetCache) {
        self.state.borrow_mut().link_sheet_cache = Some(cache);
    }

    /// Loads `url` into this (fresh) document: fetches it through the loader, parses it as it
    /// arrives, runs its scripts in HTML's order. Progress comes back through
    /// [`Document::take_load_events`].
    pub fn navigate_initial(&self, runtime: &mut verve::Runtime, url: &str) {
        self.navigate_initial_with(runtime, url, |_| {});
    }

    /// [`Document::navigate_initial`], running `before` once the document is loading
    /// (`readyState` is `loading`) and nothing of it has been fetched or parsed: where an
    /// embedder runs the scripts that come before the page's, a preload.
    pub fn navigate_initial_with(
        &self,
        runtime: &mut verve::Runtime,
        url: &str,
        before: impl FnOnce(&mut verve::Runtime),
    ) {
        let Ok(parsed) = Url::parse(url) else {
            return self.fail(url, -300, "ERR_INVALID_URL");
        };
        self.start_load(runtime, &parsed);
        before(runtime);
        net::start(
            runtime.context(),
            parsed,
            Destination::Document,
            Wait::Document,
        );
        self.pump_loads(runtime);
    }

    /// Same, with the markup already in hand (`loadURL('data:…')`, tests).
    pub fn load_html(&self, runtime: &mut verve::Runtime, url: &str, html: &str) {
        let parsed = Url::parse(url).unwrap_or_else(|_| Url::parse("about:blank").expect("a URL"));
        self.start_load(runtime, &parsed);
        self.state
            .borrow_mut()
            .load
            .events
            .push(LoadEvent::Committed(parsed.to_string()));
        self.begin(html);
        self.pump_loads(runtime);
    }

    /// 逐次报告顶层页面的 History API、片段导航和历史遍历，与提交、加载事件共用有序队列。
    pub fn track_in_page_urls(&self) {
        self.state.borrow_mut().load.track_in_page_urls = true;
    }

    /// What happened since last asked, in order.
    pub fn take_load_events(&self) -> Vec<LoadEvent> {
        std::mem::take(&mut self.state.borrow_mut().load.events)
    }

    /// The world (realm) of the document the frame numbered `frame` ([`FrameEvent`]) shows, made
    /// if it has none yet: where an embedder runs a script in that frame (Electron's
    /// `webFrameMain.executeJavaScript`). `None` once the frame is gone.
    pub fn frame_world(&self, runtime: &mut verve::Runtime, frame: u32) -> Option<verve::WorldId> {
        let doc = {
            let state = self.state.borrow();
            let iframe = state.numbered_frame(frame)?;
            state.dom.iframe_document(iframe)?
        };
        crate::bind::frames::world_for(runtime.context(), doc)
            .ok()
            .flatten()
    }

    /// The address of the page: where it was loaded from, after redirects.
    pub fn url(&self) -> String {
        self.state.borrow().url.to_string()
    }

    /// 使用元素所属文档的基址，包含 iframe 回退与动态更新的 `<base href>`。
    pub fn base_url_for(&self, target: crate::NodeId) -> Url {
        let state = self.state.borrow();
        state.document_base(state.dom.node_document(target))
    }

    /// 菜单应指向命中的图片或媒体正在使用的资源，包括 srcset 和子 source。
    pub fn current_src(&self, target: crate::NodeId) -> Option<String> {
        let state = self.state.borrow();
        let node = state.dom.get(target)?;
        let source = match node.tag()? {
            "img" => crate::canvas::sources::current(&state, target)?.0,
            "video" | "audio" => {
                if let Some(record) = state.media.records.get(&target) {
                    if record.src_object.is_some() {
                        return None;
                    }
                    if !record.data.src.is_empty() {
                        return Some(record.data.src.clone());
                    }
                }
                node.attr("src")?.to_owned()
            }
            _ => return None,
        };
        let source = source.trim();
        if source.is_empty() {
            return None;
        }
        self.base_url_for(target)
            .join(source)
            .ok()
            .map(String::from)
    }

    /// How many requests are out or about to be, waiting for an answer, and one more when the
    /// last [`Document::pump_loads`] stopped to let the page be shown and has more to do.
    pub fn pending_loads(&self) -> usize {
        let state = self.state.borrow();
        state.load.waiting.len()
            + state.load.wanted.len()
            + state.load.dyn_imports.len()
            + state.load.dyn_ready.len()
            + state.load.module_preloads.len()
            + state.requests.iter().filter(|r| is_load_request(r)).count()
            + usize::from(state.load.resume)
    }

    /// Whether any render-blocking `<link rel="stylesheet">` in `<head>` is still fetching.
    pub fn has_blocking_sheets(&self) -> bool {
        self.state.borrow().load.blocking_sheets > 0
    }

    /// Whether an initial document navigation request is still in flight prior to commit.
    pub fn awaiting_commit(&self) -> bool {
        let state = self.state.borrow();
        state.load.active
            && state.load.committed_at.is_none()
            && state
                .load
                .waiting
                .values()
                .any(|w| matches!(w, Wait::Document))
    }

    /// Whether the page should briefly hold back its first paint: while render-blocking `<head>`
    /// stylesheets fetch, or within [`ARRIVING_HOLD`] while the HTML stream is still arriving or a
    /// `<head>` blocking script runs before `<body>` has any content. Once `<body>` has content
    /// and blocking sheets are done, footer `<script>` tags never hold back first paint.
    pub fn holds_paint(&self) -> bool {
        let state = self.state.borrow();
        let load = &state.load;
        if load.blocking_sheets > 0 {
            return true;
        }
        let Some(at) = load.committed_at else {
            return false;
        };
        if at.elapsed() >= ARRIVING_HOLD {
            return false;
        }
        let main = state.dom.document;
        let empty_body = state.dom.children(state.dom.body).is_empty();
        let blocking_script = load.parser.is_some()
            && (load.scripts.iter()).any(|s| s.flow == Flow::Blocking && s.home == main);
        load.streaming.is_some() || (empty_body && blocking_script)
    }

    /// Remaining duration before the [`ARRIVING_HOLD`] paint coalescing window expires, when
    /// [`Document::holds_paint`] is currently held by that window (for waking the isolate on time).
    pub fn holds_paint_remaining(&self) -> Option<Duration> {
        let state = self.state.borrow();
        let load = &state.load;
        if load.blocking_sheets > 0 {
            return None;
        }
        let at = load.committed_at?;
        let remaining = ARRIVING_HOLD.checked_sub(at.elapsed())?;
        let main = state.dom.document;
        let empty_body = state.dom.children(state.dom.body).is_empty();
        let blocking_script = load.parser.is_some()
            && (load.scripts.iter()).any(|s| s.flow == Flow::Blocking && s.home == main);
        (load.streaming.is_some() || (empty_body && blocking_script)).then_some(remaining)
    }

    /// Whether the page still has something coming that [`Document::pump_loads`] has to take.
    pub fn is_loading(&self) -> bool {
        let state = self.state.borrow();
        state.load.active
            && (state.load.ready != Ready::Complete
                || !state.load.frame_parses.is_empty()
                || !state.load.waiting.is_empty()
                || state.load.has_worker_requests()
                || !state.load.dyn_imports.is_empty()
                || !state.load.dyn_ready.is_empty()
                || !state.load.module_preloads.is_empty()
                || state.requests.iter().any(is_load_request))
    }

    fn start_load(&self, runtime: &mut verve::Runtime, url: &Url) {
        verve::browser_net::filter_document(runtime.context(), url);
        {
            let mut state = self.state.borrow_mut();
            state.set_url(url.clone());
            state.history = vec![(boa_engine::JsValue::null(), url.to_string())];
            state.history_at = 0;
            state.addresses = vec![url.to_string()];
            state.load.active = true;
            state.load.preferred_styles.clear();
            state.load.timings = timing::Timings::default();
            state.load.top_level_xml_read_pending = false;
            // Attribute changes are how a handler or a script's `src` set later is heard.
            state.dom.watch_attrs = true;
            state.load.ready = Ready::Loading;
            state.load.events.push(LoadEvent::Started);
            state.touch();
        }
        // The page's workers fetch their scripts through its loader from now on.
        #[cfg(feature = "web-worker")]
        install_worker_source(runtime, &self.state);
        // Electron's rule: only a page that is a local file may read local files.
        runtime.set_local_modules(url.scheme() == "file");
        let cache = Rc::clone(&self.state.borrow().load.modules);
        runtime.set_module_source(Some(Rc::new(move |url: &Url| {
            cache.borrow().get(url.as_str()).cloned()
        })));
        let dyn_state = Rc::downgrade(&self.state);
        runtime.set_dynamic_module_fetcher(Some(Rc::new(move |url: Url, id: u64| {
            let Some(state) = dyn_state.upgrade() else {
                return false;
            };
            let mut state = state.borrow_mut();
            if modules::graph_ready(&state, &url) {
                return false;
            }
            state.load.dyn_imports.push((url, id));
            true
        })));
    }

    fn fail(&self, url: &str, code: i32, description: &str) {
        let mut state = self.state.borrow_mut();
        state.load.ready = Ready::Complete;
        state.load.events.push(LoadEvent::Failed {
            code,
            description: description.to_owned(),
            url: url.to_owned(),
        });
    }

    /// The markup is here: the parser is made, and it has it all.
    fn begin(&self, html: &str) {
        let mut state = self.state.borrow_mut();
        let mut parser = StreamParser::new(&state.dom, state.dom.document);
        parser.feed(html);
        parser.finish();
        state.load.parser = Some(parser);
    }

    /// Fetches media bytes (optionally with an HTTP `Range: bytes=start-end` header) through the
    /// document's own [`Loader`] or realm `fetch`, respecting sandbox permissions, cookies, and
    /// custom protocols. `done` is invoked on the document thread during [`Document::pump_loads`].
    pub fn fetch_media(
        &self,
        runtime: &mut verve::Runtime,
        url: &str,
        range: Option<(u64, u64)>,
        done: Box<dyn FnOnce(LoadResult)>,
    ) {
        let base = self.state.borrow().base_url();
        let Ok(parsed) = Url::parse(url).or_else(|_| base.join(url)) else {
            let fallback = Url::parse("about:blank").expect("valid fallback url");
            done(LoadResult::failed(fallback, -300, "ERR_INVALID_URL"));
            return;
        };
        let mut headers = Vec::new();
        if let Some((start, end)) = range {
            headers.push(("Range".to_owned(), format!("bytes={start}-{end}")));
            headers.push(("Accept-Encoding".to_owned(), "identity".to_owned()));
        }
        net::start_with_headers(
            runtime.context(),
            parsed,
            Destination::Media,
            headers,
            Wait::Callback(done),
        );
    }

    /// Whether the last [`Document::pump_loads`] yielded mid-burst and wants another turn at once.
    pub fn needs_resume(&self) -> bool {
        self.state.borrow().load.resume
    }

    /// Dispatches any newly queued image/font load requests (e.g. discovered during layout's
    /// `sync_images`) immediately without waiting for the next isolate tick.
    pub fn route_load_requests(&self, runtime: &mut verve::Runtime) -> bool {
        let pending = {
            let state = self.state.borrow();
            state.load.active && state.requests.iter().any(is_load_request)
        };
        pending && self.route_requests(runtime)
    }

    /// Takes what has arrived and moves the page on as far as it can go. Answers whether
    /// anything happened. The embedder calls it on its beat, and while [`Document::is_loading`].
    pub fn pump_loads(&self, runtime: &mut verve::Runtime) -> bool {
        // The faces of the sheets' `@font-face` rules start loading when text can use them.
        if let Err(error) = crate::bind::fonts::sync_css_faces(runtime.context()) {
            verve::report(runtime.context(), &error);
        }
        if !self.state.borrow().load.active {
            let has_pending = !self.state.borrow().load.waiting.is_empty()
                || !self.state.borrow().load.inbox.borrow().is_empty();
            if !has_pending {
                return false;
            }
            runtime.run_microtasks();
            return self.deliver(runtime);
        }
        self.state.borrow_mut().load.resume = false;
        let started = Instant::now();
        let mut did = false;
        let mut delivered_images = false;
        loop {
            runtime.run_microtasks();
            let was = self.shown();
            let imgs_before = self.images_generation();
            let mut moved = self.route_requests(runtime);
            moved |= self.deliver(runtime);
            delivered_images |= self.images_generation() != imgs_before;
            moved |= self.flush_dynamic_imports(runtime);
            // Once the page is paintable and fresh image bytes just landed, yield before running
            // another ready script so `publish()` hands them to the decode pool immediately.
            if delivered_images && was.0 && self.has_ready_script() {
                self.state.borrow_mut().load.resume = true;
                return true;
            }
            moved |= self.advance(runtime);
            if !moved {
                return did;
            }
            did = true;
            // HTML renders between tasks. Once the page can first be shown, once all of it has
            // been read, or once this turn exceeds `PUMP_BUDGET`, yield so rendering and image
            // decoding proceed before more scripts run.
            let now = self.shown();
            if (now.0 && now != was) || started.elapsed() >= PUMP_BUDGET {
                self.state.borrow_mut().load.resume = true;
                return true;
            }
        }
    }

    /// The images, fonts, worker scripts, dynamic module imports, and preloads the page asked for
    /// are fetched through the loader.
    fn route_requests(&self, runtime: &mut verve::Runtime) -> bool {
        let (wanted, dyn_imports, preloads) = {
            let mut state = self.state.borrow_mut();
            (
                std::mem::take(&mut state.load.wanted),
                std::mem::take(&mut state.load.dyn_imports),
                std::mem::take(&mut state.load.module_preloads),
            )
        };
        let mut did = !wanted.is_empty() || !dyn_imports.is_empty() || !preloads.is_empty();
        #[cfg(feature = "web-worker")]
        {
            let scripts = std::mem::take(&mut self.state.borrow_mut().load.workers);
            did |= !scripts.is_empty();
            for (url, kind, script) in scripts {
                let requested = url.clone();
                net::start(
                    runtime.context(),
                    url,
                    Destination::Script,
                    Wait::Worker(requested, kind, script),
                );
            }
        }
        for (url, id) in dyn_imports {
            modules::begin_dynamic(runtime.context(), url, id);
        }
        for (node, url) in preloads {
            modules::preload(runtime.context(), node, url);
        }
        for (url, wait) in wanted {
            net::start(runtime.context(), url, Destination::Style, wait);
        }
        let asked: Vec<Request> = {
            let mut state = self.state.borrow_mut();
            let (asked, kept) = std::mem::take(&mut state.requests)
                .into_iter()
                .partition(|r| matches!(r, Request::Image(_) | Request::LoadFont { .. }));
            state.requests = kept;
            asked
        };
        did |= !asked.is_empty();
        for request in asked {
            let base = self.state.borrow().base_url();
            match request {
                Request::Image(url) => match Url::parse(&url) {
                    Ok(parsed) => {
                        let (cors, client) = self.image_cors(&url);
                        crate::img_trace::net_img_start(&url);
                        net::start_as(
                            runtime.context(),
                            (parsed, Destination::Image),
                            Vec::new(),
                            (cors, client),
                            Wait::Image(url),
                        );
                    }
                    Err(_) => self.fail_image(runtime, &url),
                },
                // A font is always fetched `cors`, as the CSS Fonts standard says.
                Request::LoadFont { face, url } => match base.join(&url) {
                    Ok(parsed) => net::start_as(
                        runtime.context(),
                        (parsed, Destination::Font),
                        Vec::new(),
                        (CorsMode::Cors { credentials: false }, None),
                        Wait::Font(face),
                    ),
                    Err(_) => self.settle_font(runtime, face, FontOutcome::Failed),
                },
                _ => {}
            }
        }
        did
    }

    /// How the image at `url` is fetched: `cors` when an `<img>` naming it has `crossorigin`,
    /// and then its pixels do not taint a canvas once the server allows it.
    fn image_cors(&self, url: &str) -> (CorsMode, Option<crate::dom::NodeId>) {
        let mut state = self.state.borrow_mut();
        let asking = state.images.nodes.iter().find_map(|(node, img)| {
            let attribute = state.dom.get_attr(*node, "crossorigin");
            (img.url.as_deref() == Some(url) && attribute.is_some())
                .then(|| (*node, CorsMode::of_attribute(attribute.as_deref())))
        });
        match asking {
            Some((node, cors)) => {
                state.images.cors.insert(url.to_owned());
                (cors, Some(node))
            }
            None => (CorsMode::NoCors, None),
        }
    }

    /// Whether the page could be shown, and whether all of it has been read.
    fn shown(&self) -> (bool, bool) {
        let load = &self.state.borrow().load;
        (load.painted, load.phase >= Phase::Read)
    }

    /// Takes the results that came back.
    fn deliver(&self, runtime: &mut verve::Runtime) -> bool {
        let (items, pieces) = {
            let state = self.state.borrow();
            let mut inbox = state.load.inbox.borrow_mut();
            let mut pieces = state.load.pieces.borrow_mut();
            (std::mem::take(&mut *inbox), std::mem::take(&mut *pieces))
        };
        let did = !items.is_empty() || !pieces.is_empty();
        for (token, result) in items {
            let wait = {
                let mut state = self.state.borrow_mut();
                state
                    .load
                    .timings
                    .finish(token, verve::now(runtime.context()));
                state.load.waiting.remove(&token)
            };
            if let Some(wait) = wait {
                self.arrived(runtime, wait, result);
            }
        }
        for (token, piece) in pieces {
            let mut state = self.state.borrow_mut();
            if !matches!(state.load.waiting.get(&token), Some(Wait::Document)) {
                continue;
            }
            if matches!(piece, Piece::End | Piece::Failed(_)) {
                state.load.waiting.remove(&token);
            }
            drop(state);
            self.document_piece(runtime, piece);
        }
        did
    }

    /// Settles dynamic `import(expr)` promises whose module graphs finished fetching (or failed).
    fn flush_dynamic_imports(&self, runtime: &mut verve::Runtime) -> bool {
        let ready = std::mem::take(&mut self.state.borrow_mut().load.dyn_ready);
        if ready.is_empty() {
            return false;
        }
        for (id, outcome) in ready {
            runtime.finish_dynamic_import(id, outcome);
        }
        true
    }

    fn arrived(&self, runtime: &mut verve::Runtime, wait: Wait, received: net::Received) {
        let net::Received { result, origin } = received;
        match wait {
            Wait::Document => self.document_arrived(runtime, result),
            Wait::Frame(iframe, navigation) => {
                frames::fetched(runtime.context(), iframe, navigation, result)
            }
            Wait::Script(node) => script::fetched(self, node, result),
            Wait::Module { url, .. } => modules::fetched(self, runtime, &url, result),
            Wait::Sheet {
                node,
                blocking,
                blocks_load,
                url,
                cors,
            } => sheets::fetched(
                self,
                node,
                blocking,
                !blocks_load,
                &url,
                cors,
                net::Received { result, origin },
            ),
            Wait::Import(node, source, blocking) => sheets::imported(
                self,
                (node, source, blocking),
                net::Received { result, origin },
            ),
            Wait::Image(url) => match result.body {
                Ok(bytes) if result.status < 400 => {
                    crate::img_trace::net_img_done(
                        &url,
                        result.status,
                        bytes.len(),
                        result.mime.as_deref(),
                    );
                    self.set_image_bytes(runtime, &url, result.mime.as_deref(), bytes.into())
                }
                _ => {
                    crate::img_trace::net_img_done(&url, result.status, 0, result.mime.as_deref());
                    self.fail_image(runtime, &url)
                }
            },
            Wait::Font(face) => match result.body {
                Ok(bytes) if result.status < 400 => self.settle_font_bytes(runtime, face, bytes),
                _ => self.settle_font(runtime, face, FontOutcome::Failed),
            },
            Wait::Fetch(resolve, reject) => net::answer(runtime, resolve, reject, result),
            #[cfg(feature = "web-worker")]
            Wait::Worker(requested, kind, script) => {
                script(worker_script(&self.state, &requested, kind, result))
            }
            Wait::Callback(done) => done(result),
            Wait::Preload(key) => {
                preload::arrived(self, runtime, key, net::Received { result, origin })
            }
        }
    }

    /// A piece of the window's document, read through the realm's `fetch` as it arrives: it
    /// commits once its encoding is known, and the parser reads each piece as it comes.
    fn document_piece(&self, runtime: &mut verve::Runtime, piece: Piece) {
        let mut streaming = self.state.borrow_mut().load.streaming.take();
        match piece {
            Piece::Head(head) => {
                let markup = !svg::handles_mime(head.mime.as_deref())
                    && matches!(
                        frames::Kind::of(head.mime.as_deref()),
                        frames::Kind::Html | frames::Kind::Xml | frames::Kind::Other
                    );
                // 流式页面在解析第一批字节前绑定最终站点，中间的跳转不影响例外规则。
                if markup && self.state.borrow().url != head.url {
                    verve::browser_net::filter_document(runtime.context(), &head.url);
                }
                streaming = Some(Streaming {
                    head,
                    markup,
                    held: Vec::new(),
                    decoder: None,
                });
            }
            Piece::Bytes(bytes) => {
                let Some(stream) = streaming.as_mut() else {
                    return;
                };
                match stream.decoder.as_mut() {
                    Some(decoder) => {
                        let text = decode(decoder, &bytes, false);
                        self.read_on(&text, false);
                    }
                    None => {
                        stream.held.extend_from_slice(&bytes);
                        if stream.knows_encoding() {
                            self.commit_stream(runtime, stream);
                        }
                    }
                }
            }
            Piece::End => {
                if let Some(stream) = streaming.take() {
                    self.end_stream(runtime, stream);
                }
            }
            Piece::Failed(error) => {
                let Some(stream) = streaming.take() else {
                    return;
                };
                if stream.decoder.is_none() && stream.held.is_empty() {
                    // Nothing came: the load fails, as one whose body could not be read did.
                    return self.fail(stream.head.url.as_str(), error.code, &error.description);
                }
                // What came is the page, as Chromium shows what it had read.
                self.end_stream(runtime, stream);
            }
        }
        self.state.borrow_mut().load.streaming = streaming;
    }

    /// The document's encoding is known from what is held: it commits, and the parser reads
    /// what is held.
    fn commit_stream(&self, runtime: &mut verve::Runtime, stream: &mut Streaming) {
        let url = &stream.head.url;
        let local = !net::is_network(url.scheme());
        let mime = stream.head.mime.as_deref();
        let encoding = crate::charset::document_encoding(&stream.held, mime, local, None);
        let mut decoder = encoding.new_decoder();
        let text = decode(&mut decoder, &std::mem::take(&mut stream.held), false);
        // A byte order mark the decoder found wins over the encoding chosen.
        self.commit(url.clone(), &stream.head.headers, decoder.encoding());
        stream.decoder = Some(decoder);
        preload::warm_head(self, runtime, &stream.head, &text);
        let mut state = self.state.borrow_mut();
        let mut parser = StreamParser::new(&state.dom, state.dom.document);
        parser.feed(&text);
        state.load.parser = Some(parser);
    }

    /// The document has all come: the parser reads the rest and its end. One that is not markup,
    /// and one too short to have committed, is read whole.
    fn end_stream(&self, runtime: &mut verve::Runtime, mut stream: Streaming) {
        if stream.markup && stream.decoder.is_none() {
            self.commit_stream(runtime, &mut stream);
        }
        match stream.decoder.as_mut() {
            Some(decoder) => {
                let text = decode(decoder, &[], true);
                self.read_on(&text, true);
            }
            None => {
                let mut result = stream.head;
                result.body = Ok(stream.held);
                self.document_arrived(runtime, result);
            }
        }
    }

    /// More of the window's document, for its parser; `last` when it is the end.
    fn read_on(&self, text: &str, last: bool) {
        let mut state = self.state.borrow_mut();
        if let Some(parser) = state.load.parser.as_mut() {
            parser.feed(text);
            if last {
                parser.finish();
            }
        }
    }

    /// The window's document has come from `url`: the page is the one there, read in
    /// `encoding`.
    fn commit(
        &self,
        url: Url,
        headers: &[(String, String)],
        encoding: &'static encoding_rs::Encoding,
    ) {
        let last_modified = headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("last-modified"))
            .and_then(|(_, value)| crate::cookies::parse_http_date(value))
            .map(|secs| secs as f64 * 1000.0);
        let mut state = self.state.borrow_mut();
        state.load.committed_at = Some(Instant::now());
        state.load.top_level_xml_read_pending = false;
        let document = state.dom.document;
        state.dom.set_document_encoding(document, encoding);
        if let Some(ms) = last_modified {
            state.last_modified.insert(document, ms);
        }
        state
            .load
            .events
            .push(LoadEvent::Committed(url.to_string()));
        state.load.pending_xml_scripts.clear();
        state.load.pending_xml_templates.clear();
        // The document is the one at the address it was committed at.
        state.addresses = vec![url.to_string()];
        state.set_url(url);
    }

    fn document_arrived(&self, runtime: &mut verve::Runtime, result: LoadResult) {
        if net::is_attachment(&result.headers) && result.body.is_ok() {
            // The browser saves what it is told to save and shows nothing: the load fails, and
            // the embedder is asked to download the address.
            let url = result.url.to_string();
            self.state
                .borrow_mut()
                .requests
                .push(crate::Request::Download {
                    url: url.clone(),
                    filename: None,
                });
            return self.fail(&url, -2, "ERR_FAILED");
        }
        match result.body {
            Err(error) => self.fail(result.url.as_str(), error.code, &error.description),
            Ok(bytes) => {
                let url = result.url;
                if self.state.borrow().url != url {
                    verve::browser_net::filter_document(runtime.context(), &url);
                }
                let mime = result.mime.as_deref();
                if svg::handles_mime(mime) {
                    svg::document_arrived(self, runtime, url, &result.headers, mime, bytes);
                    return;
                }
                let kind = frames::Kind::of(mime);
                // Text and pictures are shown as Chromium shows them; what it would save is read
                // as markup still.
                let kind = if matches!(kind, frames::Kind::Other | frames::Kind::Xml) {
                    frames::Kind::Html
                } else {
                    kind
                };
                let (text, encoding) = frames::markup_of(kind, &bytes, mime, &url, None);
                self.commit(url, &result.headers, encoding);
                self.begin(&text);
            }
        }
    }

    /// Runs what can run, reads on, and moves the page through its phases.
    fn advance(&self, runtime: &mut verve::Runtime) -> bool {
        svg::advance_templates(self, runtime);
        // A page that can be shown is shown before the next script runs, unless markup has come
        // that the parser has not read yet: it reads that first, after the script.
        let unread =
            (self.state.borrow().load.parser.as_ref()).is_some_and(StreamParser::has_unread);
        if !unread && self.first_paintable() {
            return true;
        }
        let mut did = false;
        // One script at a time, as each is a task of its own: what arrived meanwhile (a sheet
        // the page waits for to be shown) is taken before the next runs.
        if let Some(script) = self.next_script() {
            script::execute(self, runtime, script);
            did = true;
        }
        did |= svg::advance_script(self, runtime);
        did |= self.parse(runtime);
        did |= frame_parse::advance(self, runtime);
        did |= self.phases(runtime);
        let notices = std::mem::take(&mut self.state.borrow_mut().load.notices);
        for (node, kind) in notices {
            script::fire_on(runtime.context(), node, kind);
            did = true;
        }
        did
    }

    /// Whether any fetched script is ready to execute on the next step.
    fn has_ready_script(&self) -> bool {
        let state = self.state.borrow();
        script::ready_index(&state.load, state.dom.document).is_some()
    }

    /// The next script that may run now, taken out of the list. Each document's scripts go in
    /// their own order, after its own parse: the window's, or a frame's (whose scripts do not
    /// wait for sheets).
    fn next_script(&self) -> Option<Script> {
        let mut state = self.state.borrow_mut();
        let main = state.dom.document;
        let at = script::ready_index(&state.load, main)?;
        Some(state.load.scripts.remove(at))
    }

    /// Steps the parser until it needs something, hands it each script it stops at.
    fn parse(&self, runtime: &mut verve::Runtime) -> bool {
        let mut did = false;
        loop {
            let (has_parser, blocked) = {
                let state = self.state.borrow();
                let main = state.dom.document;
                (
                    state.load.parser.is_some(),
                    (state.load.scripts.iter()).any(|s| s.flow == Flow::Blocking && s.home == main),
                )
            };
            if !has_parser {
                return did;
            }
            if blocked {
                preload::scan_ahead(self, runtime);
                return did;
            }
            let Some(mut parser) = self.state.borrow_mut().load.parser.take() else {
                return did;
            };
            let step = crate::bind::node::with_dom(runtime.context(), |dom| parser.step(dom));
            match step {
                Step::Script(node) => {
                    self.state.borrow_mut().load.parser = Some(parser);
                    script::parsed(self, runtime, node);
                }
                Step::NeedMore => {
                    self.state.borrow_mut().load.parser = Some(parser);
                    return did;
                }
                Step::Done => {
                    self.state.borrow_mut().load.phase = Phase::Read;
                    return true;
                }
            }
            did = true;
        }
    }

    /// `interactive`, `DOMContentLoaded`, `complete` and `load`, each when it is time.
    fn phases(&self, runtime: &mut verve::Runtime) -> bool {
        // What the parse asked for is on its way before `load` is thought of.
        let mut did = self.route_requests(runtime);
        did |= self.first_paintable();
        let (parsed, ready, deferred, dcl) = {
            let state = self.state.borrow();
            let load = &state.load;
            let main = state.dom.document;
            let deferred = (load.scripts.iter()).any(|s| s.flow == Flow::Defer && s.home == main);
            (
                load.phase >= Phase::Read,
                load.ready,
                deferred,
                load.phase >= Phase::Interactive,
            )
        };
        let context = runtime.context();
        if parsed && ready == Ready::Loading {
            self.state.borrow_mut().load.ready = Ready::Interactive;
            script::fire_on_document(context, "readystatechange", false);
            did = true;
        }
        if parsed && !deferred && !dcl {
            self.state.borrow_mut().load.phase = Phase::Interactive;
            self.announce_page();
            script::fire_on_document(runtime.context(), "DOMContentLoaded", true);
            self.state
                .borrow_mut()
                .load
                .events
                .push(LoadEvent::DomContentLoaded);
            did = true;
        }
        did | self.complete(runtime)
    }

    /// The title and icons the page named, once its head is read.
    fn announce_page(&self) {
        let mut state = self.state.borrow_mut();
        let title = state
            .dom
            .first_tag(state.dom.document, "title")
            .map(|node| state.dom.text_content(node))
            .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "))
            .unwrap_or_default();
        let icons = std::mem::take(&mut state.load.icons);
        if !title.is_empty() {
            state.load.events.push(LoadEvent::Title(title));
        }
        if !icons.is_empty() {
            state.load.events.push(LoadEvent::Icons(icons));
        }
    }

    fn first_paintable(&self) -> bool {
        let mut state = self.state.borrow_mut();
        let started =
            !state.dom.children(state.dom.body).is_empty() || state.load.phase >= Phase::Read;
        if state.load.painted || !started || state.load.blocking_sheets > 0 {
            return false;
        }
        state.load.painted = true;
        state.load.events.push(LoadEvent::FirstPaintable);
        true
    }

    /// `complete` and `load`: when every subresource and every script is in.
    fn complete(&self, runtime: &mut verve::Runtime) -> bool {
        let done = {
            let state = self.state.borrow();
            let load = &state.load;
            load.phase >= Phase::Interactive
                && load.ready == Ready::Interactive
                && load.scripts.is_empty()
                && load.pending_xml_scripts.is_empty()
                && load.frame_parses.is_empty()
                && load.notices.is_empty()
                && !load.waiting.values().any(Wait::holds_load)
                && !load
                    .preloads
                    .values()
                    .any(preload::PreloadEntry::holds_load)
        };
        if !done {
            return false;
        }
        {
            let mut state = self.state.borrow_mut();
            state.load.ready = Ready::Complete;
            state.load.preloads.clear();
        }
        let context = runtime.context();
        script::fire_on_document(context, "readystatechange", false);
        script::fire_on_window(context, "load");
        script::fire_on_window(context, "pageshow");
        crate::bind::window::flush_idle_callbacks(context);
        self.state.borrow_mut().load.events.push(LoadEvent::Loaded);
        true
    }
}

/// What `decoder` reads `bytes` as; `last` at the end of its input.
fn decode(decoder: &mut encoding_rs::Decoder, bytes: &[u8], last: bool) -> String {
    let room = decoder
        .max_utf8_buffer_length(bytes.len())
        .unwrap_or(bytes.len().saturating_mul(3).saturating_add(16));
    let mut text = String::with_capacity(room);
    // With that much room, the decoder reads all of `bytes`.
    let _ = decoder.decode_to_string(bytes, &mut text, last);
    text
}

/// Whether `request` is one the loader answers (a picture or a font), which the next pump asks
/// for.
pub(crate) fn is_load_request(request: &Request) -> bool {
    matches!(request, Request::Image(_) | Request::LoadFont { .. })
}

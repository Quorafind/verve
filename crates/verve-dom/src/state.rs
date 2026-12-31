//! What the document knows apart from the engine: the arena, the stylesheets, where the drawer
//! last painted each node, the storages, the observers and the rest of the window's state.
//!
//! Kept in the realm's host data as an `Rc<RefCell<State>>`. A native function borrows it for
//! as long as it reads or writes and never while JavaScript runs: a callback a native calls may
//! itself call a native, and that one must find the state free.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

use boa_engine::object::WeakJsObject;
use boa_engine::object::builtins::JsFunction;
use boa_engine::{Context, JsObject, JsValue};

use crate::bind::custom::Registry;
use crate::bind::fonts::Fonts;
use crate::bind::slot::Slots;
use crate::css::{AnimationStore, Environment, MediaQuery, Origin, Sheet, Styler};
use crate::dom::{Dom, NodeId};
use crate::fxhash::{FxHashMap, FxHashSet};
use crate::request::Requests;
use crate::{Rect, StorageBackend};
use verve::WorldId;

pub type Shared = Rc<RefCell<State>>;
pub type ObserverLayoutMark = ((u64, (f32, f32)), u64);

/// 来源状态随文本一起缓存和释放，预加载转为样式表时也不能丢失。
#[derive(Clone)]
pub struct LinkSource {
    pub text: std::sync::Arc<str>,
    pub url: url::Url,
    pub origin_clean: bool,
    pub shareable: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportSource {
    pub path: Vec<usize>,
    pub href: String,
    pub origin_clean: bool,
}

/// A stylesheet in the cascade, and where it came from.
pub struct SheetRecord {
    pub owner: SheetOwner,
    pub sheet: Sheet,
    /// The tree it applies in: the document, or a shadow root's.
    pub tree: NodeId,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SheetOwner {
    /// The user agent's defaults.
    UserAgent,
    /// What it adds to them for a document in quirks mode.
    Quirks,
    /// One the embedder added, by the name it gave.
    Embedder(String),
    /// One the embedder added as the user's own (`webFrame.insertCSS` with `cssOrigin: 'user'`):
    /// in the cascade between the user agent's and the page's.
    User(String),
    /// A `<style>` element in the document.
    Element(NodeId),
    /// A `new CSSStyleSheet()` adopted by the document, by its number.
    Adopted(u32),
    /// A `<link rel=stylesheet>` in the document.
    Link(NodeId),
    /// A sheet the `<link>`'s `@import`s, by its path of positions (an import of an import
    /// extends its importer's): an import comes before the sheet that imports it.
    Import(NodeId, Box<ImportSource>),
}

/// An observer, and what it watches.
pub struct ObserverRecord {
    pub id: u32,
    pub watch: Watch,
    pub object: WeakJsObject,
    /// The world the observer was made in: its records are made, and it is told, there.
    pub world: verve::WorldId,
    /// 只有待交付记录临时保活观察者和记录引用的节点。
    pub kept: Vec<JsObject>,
    pub transient: Vec<(NodeId, MutationOptions)>,
    pub targets: Vec<ObservedTarget>,
    /// Mutation records not yet delivered (`takeRecords` takes them).
    pub records: Vec<crate::dom::Mutation>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Watch {
    Resize,
    Mutation,
    Intersection,
}

#[derive(Clone, Debug)]
pub struct ObservedTarget {
    pub node: NodeId,
    /// The box it was last heard at (resize), or whether it was in sight (intersection).
    pub last: Option<[f32; 4]>,
    /// Whether this target has been sampled at least once for `ResizeObserver`.
    pub resize_seen: bool,
    pub intersecting: Option<bool>,
    /// Threshold band index last reported for `IntersectionObserver` (`None` before first check).
    pub threshold_band: Option<usize>,
    pub options: MutationOptions,
}

/// What `MutationObserver.observe` was asked to watch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MutationOptions {
    pub child_list: bool,
    pub attributes: bool,
    pub character_data: bool,
    pub subtree: bool,
    pub attribute_old_value: bool,
    pub character_data_old_value: bool,
    pub attribute_filter: Option<Vec<String>>,
}

/// One queued `window.requestIdleCallback` entry awaiting document completion or its timeout.
pub struct IdleCallback {
    pub id: u32,
    pub callback: JsValue,
    /// Optional `set_timeout` handle scheduled for `options.timeout` or post-load delivery.
    pub timer: Option<u32>,
}

/// How `requestAnimationFrame` is paced.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FrameClock {
    /// On the realm's own timers, every 16 ms while callbacks wait — for a realm nothing draws.
    #[default]
    Timer,
    /// When the drawer says it is drawing a frame: [`crate::Document::frame`].
    Host,
}

/// A `finished` promise that has not been settled, and how to settle it.
pub struct Pending {
    pub promise: JsObject,
    pub resolve: JsFunction,
    pub reject: JsFunction,
}

/// A script-constructed `KeyframeEffect` (`new KeyframeEffect(target, keyframes, options)`),
/// either standalone or attached to a script [`AnimationRecord`].
pub struct KeyframeEffectRecord {
    pub target: Option<NodeId>,
    pub pseudo: Option<crate::css::PseudoElement>,
    pub keyframes: std::sync::Arc<crate::css::Keyframes>,
    pub timing: crate::css::Timing,
    pub iteration_composite: String,
    /// Animation store id when attached to an `Animation`.
    pub animation: Option<u32>,
}

/// What the realm keeps of an animation's object. While the animation is in the store with its
/// `finished` unsettled the object is held, since a script may have let go of it and the promise
/// it made must still settle; once settled only a weak reference is kept, and the record goes
/// when the object does.
pub struct AnimationRecord {
    pub object: WeakJsObject,
    /// The object, while `finished` waits.
    pub held: Option<JsObject>,
    pub finished: Option<Pending>,
    /// How `finished` was settled.
    pub outcome: Option<crate::css::AnimationOutcome>,
    /// Milliseconds into its effect where it last ended or was cancelled.
    pub ended_at: f64,
    /// Script-assigned `animation.id` string.
    pub id_name: String,
    /// Script-assigned `animation.effect` value, if any.
    pub effect: Option<JsValue>,
    /// Script-assigned `animation.timeline` value, if overridden.
    pub timeline: Option<JsValue>,
    /// Target element preserved even after a finished transition leaves the active store.
    pub target: Option<NodeId>,
    /// Target pseudo-element preserved alongside `target`.
    pub pseudo: Option<crate::css::PseudoElement>,
    /// Last known timing snapshot for `effect.getTiming()` after completion.
    pub last_timing: Option<crate::css::Timing>,
}

pub struct State {
    pub dom: Dom,
    pub url: url::Url,
    pub title_fallback: String,
    /// The embedder's custom schemes: which have an origin and which are secure.
    pub schemes: crate::schemes::Schemes,
    /// The origins whose documents a frame shows whatever their framing headers say
    /// (`Options::framing_allowed`).
    pub(crate) framing_allowed: Vec<String>,
    /// Whether every document of the page reaches into every other (`Options::web_security`
    /// off).
    pub(crate) universal_access: bool,
    /// Whether the realm is a worker's (`crate::worker`), with no document to show.
    pub(crate) worker: bool,
    /// Each node's object in each world, held without keeping it alive.
    pub wrappers: FxHashMap<(WorldId, NodeId), WeakJsObject>,
    /// The parent each object was linked to (see `bind::node::relink`).
    pub links: FxHashMap<(WorldId, NodeId), NodeId>,
    /// The classes each world made, by name: constructor and prototype.
    pub classes: FxHashMap<(WorldId, &'static str), (JsObject, JsObject)>,
    /// Weak handles to live static `NodeList` node vectors so lazily wrapped static lists keep
    /// their detached nodes alive across [`crate::Document::sweep`] until the list is GC'd.
    pub pinned_lists: Vec<std::rc::Weak<Vec<NodeId>>>,
    /// How many worlds there are: the page's, and the isolated ones made for it.
    pub worlds: WorldId,
    pub sheets: Vec<SheetRecord>,
    pub link_sheet_cache: Option<crate::css::LinkSheetCache>,
    /// Moves when a sheet comes, goes or changes.
    pub sheets_key: u64,
    /// 连续一批可局部重算的外链之前的样式版本。
    pub(crate) append_from: Option<u64>,
    /// What the `<style>` elements held when they were last read.
    pub style_texts: Vec<(NodeId, String)>,
    pub style_revision: Option<u64>,
    pub styler: Option<(u64, Rc<Styler>)>,
    pub env: Environment,
    /// The sheets scripts asked for, read into CSSOM rules; a changed one is what the cascade
    /// reads in place of its element's text.
    pub cssom: crate::cssom::Cssom,
    /// The script object of each CSSOM sheet, rule, rule list, declaration block and media
    /// list, held weakly so transient wrappers can be garbage collected.
    pub cssom_objects: HashMap<(u8, u32), WeakJsObject>,
    /// The CSSOM's revision when the sheets were last read.
    pub cssom_seen: u64,
    /// Each `<link>`'s fetched sheet text and where it came from: what its CSSOM sheet is read
    /// from, and what the cascade reads again when a script's change is undone.
    pub link_sources: HashMap<NodeId, LinkSource>,
    /// What each tree (a document, or a shadow root) adopted, by the tree's root.
    pub adopted: BTreeMap<NodeId, Vec<(u32, JsObject)>>,
    /// Where the drawer last painted each node it measured.
    pub rects: HashMap<NodeId, Rect>,
    /// Works `rects` out again when a script reads them after the document changed, if a layout
    /// provider is installed ([`crate::Document::set_layout_provider`]).
    pub layout_hook: Option<Rc<dyn Fn()>>,
    /// Answers the boxes of a range of text, if the page's layout can
    /// ([`crate::Document::set_range_provider`]).
    pub range_hook: Option<crate::layout_provider::RangeHook>,
    /// Answers the text position under a point, if the page's layout can
    /// ([`crate::Document::set_position_provider`]).
    pub position_hook: Option<crate::layout_provider::PositionHook>,
    /// Answers the element painted topmost under a point, if the page's layout can
    /// ([`crate::Document::set_hit_provider`]).
    pub hit_hook: Option<crate::layout_provider::HitHook>,
    /// Answers `client*` and `offset*` of an element, if the page's layout can
    /// ([`crate::Document::set_geometry_provider`]).
    pub geometry_hook: Option<crate::layout_provider::GeometryHook>,
    /// Answers single-node box, geometry, fragment and scroll-extent queries on demand
    /// ([`crate::Document::set_box_query_provider`]).
    pub box_query_hook: Option<crate::layout_provider::BoxQueryHook>,
    /// Whether `offsetParent` is resolved from DOM and computed styles along the ancestor chain
    /// without forcing layout ([`crate::Document::set_style_offset_parent`]).
    pub style_offset_parent: bool,
    /// Answers the value bytes of a text field under a point, if the page's layout can
    /// ([`crate::Document::set_field_position_provider`]).
    pub field_hook: Option<crate::layout_provider::FieldHook>,
    /// 光标在视觉行之间的移动（[`crate::Document::set_line_provider`]）。
    pub line_hook: Option<crate::layout_provider::LineHook>,
    /// The provider of [`crate::Document::list_rows`].
    pub list_hook: Option<crate::layout_provider::ListHook>,
    /// The on-demand SVG box provider ([`crate::Document::set_svg_provider`]).
    pub svg_hook: Option<crate::layout_provider::SvgHook>,
    /// Takes the bytes of a font a page declared, if the page's text can use them
    /// ([`crate::Document::set_font_provider`]).
    pub font_hook: Option<crate::window_state::FontHook>,
    /// What the fonts of the document's elements measure
    /// ([`crate::Document::set_font_unit_provider`]).
    pub font_table: crate::css::SharedFontTable,
    /// `[scrollWidth, scrollHeight]` of each box, as the provider last worked them out.
    pub scroll_extents: HashMap<NodeId, [f32; 2]>,
    /// The revision and viewport the provider last laid the document out for.
    pub laid: Option<(u64, (f32, f32))>,
    /// A scroll moved the boxes since the provider last put their rects here: what reads a rect
    /// (`getBoundingClientRect`, a hit test, an intersection) has the provider place them again,
    /// and what does not (`scrollTop`, `client*`, `offset*`, an engine query) is right as it is.
    pub rects_stale: bool,
    pub scroll_offsets: HashMap<NodeId, [f32; 2]>,
    pub(crate) requests: Requests,
    pub link_preview_filter: Option<crate::request::LinkPreviewFilter>,
    pub dialog_handler: Option<crate::request::DialogHandler>,
    pub window_bridge: Option<std::sync::Arc<dyn crate::RemoteWindowBridge>>,
    pub opener_window: Option<u64>,
    pub closed_remote_windows: HashSet<u64>,
    pub remote_window_proxies: HashMap<(WorldId, u64), WeakJsObject>,
    /// Host-inherited sandbox restrictions (for OOPIFs or CSP `sandbox` documents).
    pub inherited_sandbox: crate::SandboxFlags,
    /// Out-of-process iframe lifecycle & messaging bridge (installed in multi-process workers).
    pub frame_bridge: Option<std::sync::Arc<dyn crate::RemoteFrameBridge>>,
    /// Present when this document itself is an out-of-process child `<iframe>`.
    pub remote_frame: Option<crate::RemoteFrameContext>,
    /// Remote ancestor/sibling `FrameToken`s marked closed by the host.
    pub closed_remote_frames: HashSet<crate::FrameToken>,
    /// 顶层导航得到无法显示的类型时请求下载。
    pub save_unshown: bool,
    /// The `FileList` each file input last answered `files` with, until its files change.
    pub file_lists: HashMap<NodeId, JsObject>,
    /// What editing keeps between calls: the undo histories and the composition.
    pub editing: crate::editing::EditState,
    /// The selection's revision the page was last told of, and whether telling it is queued.
    pub selection_seen: u64,
    pub selection_queued: bool,
    pub media: crate::media::MediaStore,
    pub mse: crate::mse::MseStore,
    /// The pixels and objects of the page's canvases.
    #[cfg(feature = "canvas")]
    pub canvas: crate::canvas::CanvasStore,
    /// The images the page has bytes for, and what each `<img>` names.
    pub images: crate::canvas::ImageStore,
    pub local: BTreeMap<String, String>,
    pub session: BTreeMap<String, String>,
    pub storage: Option<Box<dyn StorageBackend>>,
    /// The embedder's cookie jar, which `document.cookie` goes to when there is one.
    pub cookies: Option<Rc<dyn crate::CookieBackend>>,
    /// The embedder's answers to the permissions a page uses, and the questions it has yet to
    /// answer.
    pub permissions: Option<Rc<dyn crate::PermissionBackend>>,
    pub permissions_pending: crate::bind::permissions::Pending,
    /// The clipboard reads the shell has yet to answer.
    pub clipboard: crate::bind::clipboard::Pending,
    pub observers: Vec<ObserverRecord>,
    /// A microtask is queued to deliver mutation records.
    pub mutation_queued: bool,
    /// Monotonic counter bumped whenever layout rects or scroll offsets are updated/invalidated.
    pub observer_layout_gen: u64,
    /// Last `(layout_key, observer_layout_gen)` sampled by `deliver_layout`.
    pub observer_delivered: Option<ObserverLayoutMark>,
    pub frame_clock: FrameClock,
    pub frames: Vec<(u32, JsValue)>,
    /// Deferred `requestIdleCallback` entries held until initial document load completes.
    pub idle_callbacks: Vec<IdleCallback>,
    /// Active post-load `requestIdleCallback` `(handle_id, timer_id)` pairs for `cancelIdleCallback`.
    pub idle_timers: HashMap<u32, u32>,
    /// The `XMLHttpRequest`s whose asynchronous fetch is under way, with their documents:
    /// `window.stop()` aborts a document's. Those done since are let go at the next `send()`.
    pub xhrs: Vec<(crate::NodeId, JsValue)>,
    /// The forms constructing their entry list (in their `formdata` event).
    pub forms_constructing: Vec<crate::NodeId>,
    /// The timer that runs the next frame, on [`FrameClock::Timer`].
    pub frame_timer: Option<u32>,
    /// Every transition and animation the document runs.
    pub animations: AnimationStore,
    /// The objects of the animations a script has been handed, by animation.
    pub animation_records: HashMap<u32, AnimationRecord>,
    /// Standalone or attached script-constructed `KeyframeEffect` records.
    pub keyframe_effects: HashMap<u32, KeyframeEffectRecord>,
    pub next_effect_id: u32,
    /// The time of the last frame, in milliseconds.
    pub now: f64,
    /// The revision of the arena a frame was last asked for at.
    pub woken: u64,
    /// Every `matchMedia` list a script still holds, and whether it matched when last asked.
    pub media_lists: Vec<(WeakJsObject, MediaQuery, bool)>,
    pub slots: Slots,
    pub custom: Registry,
    pub template_contents: HashMap<NodeId, NodeId>,
    pub(crate) template_documents: HashMap<NodeId, NodeId>,
    /// The `WindowProxy` of each browsing context code was handed (`bind::window_proxy`).
    pub(crate) window_proxies: HashMap<crate::bind::window_proxy::Browsing, JsObject>,
    /// The `Location` of each browsing context, as code of another origin holds it.
    pub(crate) location_proxies: HashMap<crate::bind::window_proxy::Browsing, JsObject>,
    /// The functions made for the properties of a window of another origin, so that code of an
    /// origin is handed the same one each time.
    pub(crate) cross_origin_functions: HashMap<crate::bind::window_proxy::CrossKey, JsObject>,
    /// Blank `<iframe>` elements awaiting their initial `about:blank` `load` event.
    pub pending_iframe_loads: Vec<NodeId>,
    pub iframe_load_queued: bool,
    /// The documents other than the window's a script has opened (`document.open()`) and not
    /// closed, each with the parser that reads what is written to it.
    pub open_documents: HashMap<NodeId, crate::html::StreamParser>,
    /// Each document's HTTP `Last-Modified` timestamp in milliseconds since the Unix epoch.
    pub last_modified: HashMap<NodeId, f64>,
    /// What each document fetched was referred by, and the policy it came with.
    pub referrals: HashMap<NodeId, crate::load::Referral>,
    /// Persistent opaque origin identity per document (`data:`, `about:blank`, sandboxed frames),
    /// kept stable for the lifetime of the document and distinct after navigation/reload.
    pub opaque_origins: HashMap<NodeId, u64>,
    /// Whether the active fullscreen session was entered via a `-webkit` prefixed API.
    pub fullscreen_prefixed: bool,
    pub fonts: Fonts,
    /// Whether the window is out of sight (minimized, hidden): `document.hidden`.
    pub hidden: bool,
    /// Whether the window has the keyboard: `document.hasFocus()`.
    pub window_focused: bool,
    /// When a person last pressed, released or typed: transient activation, which lets a script
    /// write the clipboard for a few seconds ([`State::has_activation`], set by
    /// `Document::activate`). Menu and keybinding commands do not need it.
    pub activation: Option<web_time::Instant>,
    /// The input whose pop-up (colour, date, time) a click asked for, until the shell takes it.
    pub picker_open: Option<NodeId>,
    /// Whether the keydown being handled did something besides type (see `Document::key_down_unhandled`).
    pub key_acted: bool,
    /// What each text field can be taken back to (Ctrl+Z).
    pub field_history: HashMap<crate::NodeId, crate::controls::field_undo::FieldHistory>,
    /// 正在编辑的输入框，和用户首次改动前的文字。离开时据此决定是否触发 `change`。
    pub field_edited: Option<(NodeId, String)>,
    /// The rectangles of the lines an inline box is broken over, as the drawer reported them;
    /// `getClientRects` answers these over the one border box.
    pub fragments: HashMap<NodeId, Vec<crate::Rect>>,
    /// The boxes inside inline SVGs in the drawings' own pixels, as the layout reported them.
    pub svg_boxes: HashMap<NodeId, crate::Rect>,
    /// The history's entries: `pushState`'s states and their addresses, and where it stands.
    pub history: Vec<(JsValue, String)>,
    pub history_at: usize,
    /// Every address the document has had since it loaded. A script or handler compiled under
    /// one of them is still the document's own: `pushState`, `replaceState` and a fragment change
    /// move the address, and `replaceState` takes the old one out of the history.
    pub addresses: Vec<String>,
    /// `base_url()` for the document as it was at a revision: (revision, address, base).
    base_cache: std::cell::RefCell<Option<(u64, url::Url, url::Url)>>,
    pub next_id: u32,
    /// Moves when something outside the arena changed: a sheet, the viewport, the title.
    pub revision: u64,
    /// The page's loading.
    pub load: crate::load::Load,
}

impl State {
    /// Whether a person pressed, released or typed within the last five seconds.
    pub(crate) fn has_activation(&self) -> bool {
        self.activation
            .is_some_and(|at| at.elapsed() < std::time::Duration::from_secs(5))
    }

    /// Moves the document to the address `url`, as `pushState`, `replaceState` and a fragment
    /// change do, and keeps it among [`State::addresses`].
    pub fn move_to(&mut self, url: url::Url) {
        let address = url.to_string();
        if !self.addresses.contains(&address) {
            self.addresses.push(address);
        }
        self.set_url(url);
    }

    /// Sets the document's address and syncs the DOM's `:target` fragment.
    pub fn set_url(&mut self, url: url::Url) {
        self.dom.set_target_fragment(url.fragment());
        self.url = url;
    }

    #[allow(clippy::too_many_lines)]
    pub fn new(url: url::Url) -> Self {
        let mut dom = Dom::new();
        dom.set_target_fragment(url.fragment());
        Self {
            dom,
            history: vec![(JsValue::null(), url.to_string())],
            addresses: vec![url.to_string()],
            url,
            title_fallback: String::new(),
            schemes: crate::schemes::Schemes::default(),
            framing_allowed: Vec::new(),
            universal_access: false,
            worker: false,
            wrappers: FxHashMap::default(),
            links: FxHashMap::default(),
            classes: FxHashMap::default(),
            pinned_lists: Vec::new(),
            worlds: 1,
            sheets: Vec::new(),
            link_sheet_cache: None,
            sheets_key: 1,
            append_from: None,
            style_texts: Vec::new(),
            style_revision: None,
            styler: None,
            env: Environment::default(),
            cssom: crate::cssom::Cssom::default(),
            cssom_objects: HashMap::new(),
            cssom_seen: 0,
            link_sources: HashMap::new(),
            adopted: BTreeMap::new(),
            rects: HashMap::new(),
            layout_hook: None,
            range_hook: None,
            geometry_hook: None,
            box_query_hook: None,
            style_offset_parent: false,
            position_hook: None,
            hit_hook: None,
            field_hook: None,
            line_hook: None,
            list_hook: None,
            svg_hook: None,
            font_hook: None,
            font_table: crate::css::SharedFontTable::default(),
            scroll_extents: HashMap::new(),
            laid: None,
            rects_stale: false,
            scroll_offsets: HashMap::new(),
            requests: Requests::default(),
            link_preview_filter: None,
            dialog_handler: None,
            window_bridge: None,
            opener_window: None,
            closed_remote_windows: HashSet::new(),
            remote_window_proxies: HashMap::new(),
            inherited_sandbox: crate::SandboxFlags::NONE,
            frame_bridge: None,
            remote_frame: None,
            closed_remote_frames: HashSet::new(),
            save_unshown: false,
            file_lists: HashMap::new(),
            editing: Default::default(),
            selection_seen: 0,
            selection_queued: false,
            media: crate::media::MediaStore::default(),
            mse: crate::mse::MseStore::default(),
            #[cfg(feature = "canvas")]
            canvas: crate::canvas::CanvasStore::default(),
            images: crate::canvas::ImageStore::default(),
            local: BTreeMap::new(),
            session: BTreeMap::new(),
            storage: None,
            cookies: None,
            permissions: None,
            permissions_pending: crate::bind::permissions::Pending::default(),
            clipboard: crate::bind::clipboard::Pending::default(),
            observers: Vec::new(),
            mutation_queued: false,
            observer_layout_gen: 0,
            observer_delivered: None,
            frame_clock: FrameClock::Timer,
            frames: Vec::new(),
            idle_callbacks: Vec::new(),
            idle_timers: HashMap::new(),
            xhrs: Vec::new(),
            forms_constructing: Vec::new(),
            frame_timer: None,
            animations: AnimationStore::default(),
            animation_records: HashMap::new(),
            keyframe_effects: HashMap::new(),
            next_effect_id: 1,
            now: 0.,
            woken: 0,
            media_lists: Vec::new(),
            slots: Default::default(),
            custom: Default::default(),
            template_contents: HashMap::new(),
            template_documents: HashMap::new(),
            window_proxies: HashMap::new(),
            location_proxies: HashMap::new(),
            cross_origin_functions: HashMap::new(),
            pending_iframe_loads: Vec::new(),
            iframe_load_queued: false,
            open_documents: HashMap::new(),
            last_modified: HashMap::new(),
            referrals: HashMap::new(),
            opaque_origins: HashMap::new(),
            fullscreen_prefixed: false,
            fonts: Default::default(),
            hidden: false,
            window_focused: true,
            activation: None,
            picker_open: None,
            key_acted: false,
            field_history: HashMap::new(),
            field_edited: None,
            fragments: HashMap::new(),
            svg_boxes: HashMap::new(),
            history_at: 0,
            base_cache: Default::default(),
            next_id: 1,
            revision: 0,
            load: Default::default(),
        }
    }

    /// `input` parsed as the document parses a URL that its markup or a script gives it (HTML's
    /// "encoding-parsing a URL"): against [`State::base_url`], its query in the document's
    /// encoding.
    pub(crate) fn parse_url(&self, input: &str) -> Result<url::Url, url::ParseError> {
        let encoding = self.dom.document_encoding(self.dom.document);
        crate::charset::parse_url(&self.base_url(), input, encoding)
    }

    /// What relative addresses resolve against: the first `<base href>`, else the document's own.
    pub fn base_url(&self) -> url::Url {
        if let Some((revision, url, base)) = &*self.base_cache.borrow()
            && *revision == self.dom.revision
            && *url == self.url
        {
            return base.clone();
        }
        let base = self.dom.query(self.dom.document, "base[href]");
        let href = base.and_then(|node| self.dom.get_attr(node, "href"));
        let base = href
            .and_then(|href| self.url.join(href.trim_ascii()).ok())
            .unwrap_or_else(|| self.url.clone());
        *self.base_cache.borrow_mut() = Some((self.dom.revision, self.url.clone(), base.clone()));
        base
    }

    pub fn id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn touch(&mut self) {
        self.revision = self.revision.wrapping_add(1);
    }

    /// The revision and viewport a layout of the document is for.
    pub fn layout_key(&self) -> (u64, (f32, f32)) {
        (
            self.dom.revision.wrapping_add(self.revision),
            (self.env.width, self.env.height),
        )
    }

    pub fn class(&self, world: WorldId, name: &str) -> Option<(JsObject, JsObject)> {
        self.classes.get(&(world, name)).cloned()
    }

    pub fn prototype(&self, world: WorldId, name: &str) -> JsObject {
        self.classes
            .get(&(world, name))
            .map(|(_, p)| p.clone())
            .unwrap_or_else(|| panic!("the class {name} is installed"))
    }

    /// Whether some world has an object for the node alive.
    pub fn has_object(&self, id: NodeId) -> bool {
        (0..self.worlds).any(|w| self.wrappers.get(&(w, id)).is_some_and(|o| o.is_alive()))
    }

    /// Reads the `<style>` elements and the adopted sheets again, when what they hold changed:
    /// answers whether the cascade's effective sheets changed.
    pub fn read_style_elements(&mut self) -> bool {
        let revision = self.dom.styles_revision();
        let cssom = self.cssom.revision();
        let relinked = self.cssom_seen != cssom && self.read_changed_links();
        let pruned_effective = self.prune_links() | relinked;
        let found = if self.style_revision == Some(revision) && self.cssom_seen == cssom {
            None
        } else {
            // A sheet a script changed counts as its rules, not its element's text.
            let mut found = self.dom.style_sheets();
            for (id, text) in &mut found {
                if let Some(changed) = self.cssom.effective_text(*id, text) {
                    *text = changed;
                }
            }
            Some(found)
        };
        self.style_revision = Some(revision);
        self.cssom_seen = cssom;
        // A `<style>` in a document a script made (`DOMParser`) is no sheet of the window's.
        let adopted = self.adopted_texts();
        let adopted_same = self.adopted_matches(&adopted);
        if found
            .as_ref()
            .is_none_or(|found| *found == self.style_texts)
            && adopted_same
        {
            if pruned_effective {
                self.sheets_changed();
            }
            return pruned_effective;
        }
        let effective_before = self.effective_sheets();
        let found = found.unwrap_or_else(|| self.style_texts.clone());
        let replaced_elements = self.replace_dynamic_sheets(&found, adopted);
        self.style_texts = found;
        self.order_sheets();
        let effective_after = self.effective_sheets();
        let effective_changed = pruned_effective || effective_before != effective_after;
        if effective_changed {
            let localized = !pruned_effective
                && adopted_same
                && self.try_targeted_style_invalidation(
                    &effective_before,
                    &effective_after,
                    &replaced_elements,
                );
            if !localized {
                self.sheets_changed();
            }
        }
        effective_changed
    }

    fn adopted_texts(&mut self) -> Vec<(u32, String, NodeId)> {
        if self.adopted.is_empty() {
            return Vec::new();
        }
        let adopted: Vec<(u32, NodeId)> = self
            .adopted
            .iter()
            .flat_map(|(tree, sheets)| sheets.iter().map(move |(id, _)| (*id, *tree)))
            .collect();
        adopted
            .into_iter()
            .map(|(id, tree)| (id, self.cssom.sheet_text(id), tree))
            .collect()
    }

    fn adopted_matches(&self, adopted: &[(u32, String, NodeId)]) -> bool {
        if adopted.is_empty() {
            return !self
                .sheets
                .iter()
                .any(|r| matches!(r.owner, SheetOwner::Adopted(_)));
        }
        let known: Vec<(u32, &str, NodeId)> = self
            .sheets
            .iter()
            .filter_map(|r| match r.owner {
                SheetOwner::Adopted(id) => Some((id, r.sheet.source(), r.tree)),
                _ => None,
            })
            .collect();
        known.len() == adopted.len()
            && known
                .iter()
                .zip(adopted)
                .all(|((ka, ks, kt), (a, s, t))| ka == a && *ks == s.as_str() && kt == t)
    }

    fn replace_dynamic_sheets(
        &mut self,
        found: &[(NodeId, String)],
        adopted: Vec<(u32, String, NodeId)>,
    ) -> HashMap<NodeId, Sheet> {
        let mut old_elements: HashMap<NodeId, SheetRecord> = HashMap::new();
        let mut old_adopted: HashMap<(u32, NodeId), SheetRecord> = HashMap::new();
        let mut replaced_elements: HashMap<NodeId, Sheet> = HashMap::new();
        let mut kept = Vec::with_capacity(self.sheets.len());
        for record in self.sheets.drain(..) {
            match record.owner {
                SheetOwner::Element(id) => {
                    old_elements.insert(id, record);
                }
                SheetOwner::Adopted(id) => {
                    old_adopted.insert((id, record.tree), record);
                }
                _ => kept.push(record),
            }
        }
        self.sheets = kept;
        for (id, text) in found {
            let tree = self.dom.root_of(*id);
            let mut sheet = match old_elements.remove(id) {
                Some(prev) if prev.sheet.source() == text.as_str() => prev.sheet,
                Some(prev) => {
                    replaced_elements.insert(*id, prev.sheet);
                    Sheet::parse(text)
                }
                None => Sheet::parse(text),
            };
            sheet.set_scope_root(self.dom.parent(*id));
            self.sheets.push(SheetRecord {
                owner: SheetOwner::Element(*id),
                sheet,
                // A `<style>` counts in the tree it is in, a shadow tree's among its own.
                tree,
            });
        }
        for (id, text, tree) in adopted {
            let sheet = match old_adopted.remove(&(id, tree)) {
                Some(prev) if prev.sheet.source() == text.as_str() => prev.sheet,
                _ => {
                    let sheet = Sheet::parse(&text);
                    match self
                        .cssom
                        .sheet(id)
                        .and_then(|data| data.constructed_base.as_deref())
                    {
                        Some(base) => sheet.with_base(base.clone()),
                        None => sheet,
                    }
                }
            };
            self.sheets.push(SheetRecord {
                owner: SheetOwner::Adopted(id),
                sheet,
                tree,
            });
        }
        replaced_elements
    }

    /// Ordered identity of every sheet that contributes rules, layers or keyframes.
    fn effective_sheets(&self) -> Vec<(SheetOwner, u64, NodeId, Option<NodeId>)> {
        self.sheets
            .iter()
            .filter(|r| r.sheet.has_effect())
            .map(|r| (r.owner.clone(), r.sheet.id(), r.tree, r.sheet.scope_root()))
            .collect()
    }

    /// When only existing main-document `<style>` elements were edited in place with small,
    /// subject-bounded rules, invalidates just matching DOM elements instead of clearing the
    /// entire document cascade.
    fn try_targeted_style_invalidation(
        &mut self,
        before: &[(SheetOwner, u64, NodeId, Option<NodeId>)],
        after: &[(SheetOwner, u64, NodeId, Option<NodeId>)],
        replaced: &HashMap<NodeId, Sheet>,
    ) -> bool {
        if before.len() != after.len() {
            return false;
        }
        let mut targets = crate::css::SheetTargets::default();
        let mut saw_diff = false;
        for ((b_owner, b_id, b_tree, b_scope), (a_owner, a_id, a_tree, a_scope)) in
            before.iter().zip(after.iter())
        {
            if b_owner != a_owner || b_tree != a_tree || b_scope != a_scope {
                return false;
            }
            if b_id == a_id {
                continue;
            }
            let SheetOwner::Element(elem_id) = *a_owner else {
                return false;
            };
            if *a_tree != self.dom.document {
                return false;
            }
            let Some(old_sheet) = replaced.get(&elem_id) else {
                return false;
            };
            let Some(new_sheet) = self
                .sheets
                .iter()
                .find(|r| r.owner == SheetOwner::Element(elem_id))
                .map(|r| &r.sheet)
            else {
                return false;
            };
            let Some(diff) = old_sheet.targeted_diff(new_sheet) else {
                return false;
            };
            targets.ids.extend(diff.ids);
            targets.classes.extend(diff.classes);
            saw_diff = true;
        }
        if !saw_diff {
            return false;
        }
        if !self.mark_targets(&targets) {
            return false;
        }
        self.styler = None;
        true
    }

    /// 小范围的样式表编辑保留未命中节点的已计算样式。
    fn mark_targets(&mut self, targets: &crate::css::SheetTargets) -> bool {
        let Some(matched) = self.collect_targeted_nodes(targets) else {
            return false;
        };
        for id in matched {
            self.dom.mark_style(id);
        }
        self.touch();
        true
    }

    fn collect_targeted_nodes(&self, targets: &crate::css::SheetTargets) -> Option<Vec<NodeId>> {
        const MAX_TARGETED_NODES: usize = 256;
        let mut matched = Vec::new();
        for id in self.dom.subtree(self.dom.document) {
            let Some(node) = self.dom.get(id) else {
                continue;
            };
            if !node.is_element() {
                continue;
            }
            let hit_id = !targets.ids.is_empty()
                && node
                    .attr("id")
                    .is_some_and(|val| targets.ids.iter().any(|wanted| wanted == val));
            let hit_class = !hit_id
                && !targets.classes.is_empty()
                && node
                    .classes()
                    .iter()
                    .any(|cls| targets.classes.iter().any(|wanted| wanted == cls.as_ref()));
            if hit_id || hit_class {
                if id == self.dom.html || matched.len() >= MAX_TARGETED_NODES {
                    return None;
                }
                matched.push(id);
            }
        }
        Some(matched)
    }

    /// Puts in the cascade the rules of each `<link>` sheet a script changed, or its fetched
    /// text again once the change is gone. Whether any changed.
    fn read_changed_links(&mut self) -> bool {
        let mut any = false;
        for record in &mut self.sheets {
            let SheetOwner::Link(node) = record.owner else {
                continue;
            };
            let Some(source) = self.link_sources.get(&node) else {
                continue;
            };
            let wanted = self.cssom.changed_text(node);
            let wanted = wanted.as_deref().unwrap_or(&source.text);
            if record.sheet.source() != wanted {
                record.sheet = crate::css::Sheet::parse(wanted).with_base(source.url.clone());
                any = true;
            }
        }
        any
    }

    /// 断开关联时同时丢弃请求键和 CSSOM 所有权，重新插入后才能获得独立的新表。
    pub(crate) fn prune_links(&mut self) -> bool {
        let mut removed_effective = false;
        let dom = &self.dom;
        self.link_sources.retain(|node, _| {
            if dom.is_connected(*node) {
                return true;
            }
            self.load.unlink_sheet(*node);
            self.cssom.release_element(*node);
            false
        });
        self.sheets.retain(|r| {
            let keep = match r.owner {
                SheetOwner::Link(node) | SheetOwner::Import(node, _) => dom.is_connected(node),
                _ => true,
            };
            if !keep && r.sheet.has_effect() {
                removed_effective = true;
            }
            keep
        });
        removed_effective
    }

    /// The page's sheets in the order of their elements, those it adopted last.
    pub(crate) fn order_sheets(&mut self) {
        let dom = &self.dom;
        let group = |owner: &SheetOwner| match owner {
            SheetOwner::UserAgent
            | SheetOwner::Quirks
            | SheetOwner::Embedder(_)
            | SheetOwner::User(_) => 0,
            SheetOwner::Element(_) | SheetOwner::Link(_) | SheetOwner::Import(..) => 1,
            SheetOwner::Adopted(_) => 2,
        };
        // Where in the page an element's sheets are, and in what order: imports, then its own.
        fn place(owner: &SheetOwner) -> Option<(NodeId, &[usize])> {
            match owner {
                SheetOwner::Element(x) | SheetOwner::Link(x) => Some((*x, &[])),
                SheetOwner::Import(x, source) => Some((*x, source.path.as_slice())),
                _ => None,
            }
        }
        let before = |a: &SheetRecord, b: &SheetRecord| match (place(&a.owner), place(&b.owner)) {
            (Some((x, px)), Some((y, py))) => dom.order(x, y).then(import_order(px, py)),
            _ => group(&a.owner).cmp(&group(&b.owner)),
        };
        // An insertion sort, stable, in place: the list is nearly in order, and a sort of the
        // standard library would be one more copy of it in the binary.
        for i in 1..self.sheets.len() {
            let mut at = i;
            while at > 0 && before(&self.sheets[at - 1], &self.sheets[at]).is_gt() {
                self.sheets.swap(at - 1, at);
                at -= 1;
            }
        }
    }

    /// Adds the embedder's sheet `owner`, or replaces it: after the user agent's and before the
    /// page's.
    pub fn put_sheet(&mut self, owner: SheetOwner, css: &str) {
        let sheet = Sheet::parse(css);
        match self.sheets.iter_mut().find(|r| r.owner == owner) {
            Some(record) => record.sheet = sheet,
            None => {
                let at = self
                    .sheets
                    .iter()
                    .position(|r| {
                        matches!(r.owner, SheetOwner::Element(_) | SheetOwner::Adopted(_))
                    })
                    .unwrap_or(self.sheets.len());
                let tree = self.dom.document;
                self.sheets.insert(at, SheetRecord { owner, sheet, tree });
            }
        }
        self.sheets_changed();
    }

    pub fn drop_sheet(&mut self, owner: &SheetOwner) {
        self.sheets.retain(|r| r.owner != *owner);
        self.sheets_changed();
    }

    /// 原有表可以整体后移，但任何两张旧表的相对顺序都不能改变。
    pub(crate) fn add_link_sheet(&mut self, record: SheetRecord) {
        let sheet = &record.sheet;
        let plan = if record.tree == self.dom.document
            && !self.dom.is_in_quirks_mode(self.dom.document)
            && (self.append_from.is_some()
                || self
                    .styler
                    .as_ref()
                    .is_some_and(|(key, _)| *key == self.sheets_key))
            && let Some(targets) = sheet.append_targets()
            && !self.sheets.iter().any(|r| r.sheet.id() == sheet.id())
            && let Some(nodes) = self.collect_targeted_nodes(&targets)
        {
            let order: Vec<_> = self.sheets.iter().map(|r| r.owner.clone()).collect();
            Some((order, nodes))
        } else {
            None
        };
        let previous = self.append_from.unwrap_or(self.sheets_key);
        let added = record.owner.clone();
        self.sheets.push(record);
        self.order_sheets();
        self.sheets_changed();
        if let Some((order, nodes)) = plan
            && self
                .sheets
                .iter()
                .filter(|r| r.owner != added)
                .map(|r| &r.owner)
                .eq(order.iter())
        {
            // 始终重建规则索引，保留并合并原有 DOM 变更；目标整棵子树重新级联。
            self.append_from = Some(previous);
            for node in nodes {
                self.dom.mark(node);
            }
        }
    }

    pub fn sheets_changed(&mut self) {
        self.append_from = None;
        self.sheets_key = self.sheets_key.wrapping_add(1);
        self.touch();
    }

    /// 更新媒体环境。只有样式表已经失效或索引正被共享时才重建索引。
    pub(crate) fn sync_environment(
        &mut self,
        env: Environment,
        recompute_styles: bool,
        computed: &mut crate::css::Computed,
    ) {
        self.read_style_elements();
        let resized = self.env.width != env.width || self.env.height != env.height;
        self.env = env;
        let Some(styler) = self
            .styler
            .as_mut()
            .filter(|(key, _)| *key == self.sheets_key)
            .and_then(|(_, styler)| Rc::get_mut(styler))
        else {
            self.sheets_changed();
            return;
        };
        let targets = styler.set_environment(&self.env, &self.dom);
        if !recompute_styles
            && let Some(targets) = targets
            // 未处理的 DOM 变动可能仍需旧选择器的传播关系，不能只查新树。
            && (targets.is_empty() || (resized && !self.dom.has_changes()))
        {
            computed.media_changed(targets);
            self.touch();
            return;
        }
        self.sheets_changed();
        // 强制刷新计算值，但规则索引已经同步，无需下次重新建立。
        if let Some((key, _)) = &mut self.styler {
            *key = self.sheets_key;
        }
    }

    /// A font was added, so the text laid out in another one is stale, and with it the lengths
    /// that are measures of the font.
    pub(crate) fn fonts_changed(&mut self) {
        self.laid = None;
        if self.font_table.forget() {
            self.sheets_changed();
        }
    }

    /// The button is held down on `now` (or let go, `None`): `:active` follows. The elements it
    /// is in are marked too when a rule says `:active`, as it is true for each of them.
    pub fn set_active(&mut self, now: Option<NodeId>) {
        let rules = self.styler().features().active;
        self.dom.set_active(now, rules);
    }

    /// Adds the user agent's sheet for quirks mode to its own when the document is in that mode,
    /// and takes it out when it is not.
    fn settle_quirks(&mut self) {
        let wanted = self.dom.is_in_quirks_mode(self.dom.document);
        let at = self
            .sheets
            .iter()
            .position(|r| r.owner == SheetOwner::Quirks);
        if wanted == at.is_some() {
            return;
        }
        if let Some(at) = at {
            self.sheets.remove(at);
        } else if let Some(own) =
            (self.sheets.iter()).position(|r| r.owner == SheetOwner::UserAgent)
        {
            let record = SheetRecord {
                owner: SheetOwner::Quirks,
                sheet: crate::install::quirks_sheet(),
                tree: self.dom.document,
            };
            self.sheets.insert(own + 1, record);
        } else {
            return;
        }
        self.sheets_changed();
    }

    pub(crate) fn active_sheets(&self) -> impl Iterator<Item = &SheetRecord> {
        self.sheets.iter().filter(|record| match record.owner {
            SheetOwner::Import(node, _) => !self.cssom.element_disabled(node),
            _ => true,
        })
    }

    /// The cascade of every sheet now, for the environment now.
    pub fn styler(&mut self) -> Rc<Styler> {
        self.prepare_stylesheets();
        self.prepared_styler()
    }

    /// 同步样式来源及版本。CSSOM 和文档模式都可能在没有普通 DOM 变更时改变规则。
    pub(crate) fn prepare_stylesheets(&mut self) {
        self.settle_quirks();
        self.read_style_elements();
    }

    /// 仅在本轮已调用 prepare_stylesheets 且样式来源未再变化时使用。
    pub(crate) fn prepared_styler(&mut self) -> Rc<Styler> {
        if let Some((key, styler)) = &self.styler
            && *key == self.sheets_key
        {
            return styler.clone();
        }
        let styler = Rc::new(self.fresh_styler());
        self.styler = Some((self.sheets_key, styler.clone()));
        styler
    }

    pub(crate) fn fresh_styler(&self) -> Styler {
        let sheets: Vec<(Origin, &Sheet, NodeId)> = self
            .active_sheets()
            .map(|r| {
                let origin = match r.owner {
                    SheetOwner::UserAgent | SheetOwner::Quirks => Origin::UserAgent,
                    SheetOwner::User(_) => Origin::User,
                    _ => Origin::Author,
                };
                (origin, &r.sheet, r.tree)
            })
            .collect();
        let mut styler = Styler::new(&sheets, &self.env);
        styler.set_fonts(Rc::clone(&self.font_table));
        styler
    }

    /// Writes `localStorage` where it is kept, if anywhere.
    pub fn persist_storage(&self) {
        if let Some(storage) = &self.storage {
            storage.save(&self.local);
        }
    }
}

/// The state, from inside a native function.
/// How two sheets of one `<link>` go, by their paths: the imports of a sheet come before it, in
/// the order it names them.
fn import_order(a: &[usize], b: &[usize]) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    if a == b {
        Ordering::Equal
    } else if a.starts_with(b) {
        Ordering::Less
    } else if b.starts_with(a) {
        Ordering::Greater
    } else {
        a.cmp(b)
    }
}

/// The class `name` of the world that is running: constructor and prototype.
pub fn class_of(context: &Context, name: &str) -> Option<(JsObject, JsObject)> {
    shared(context)
        .borrow()
        .class(verve::current_world(context), name)
}

/// The prototype of the class `name` of the world that is running.
///
/// # Panics
///
/// The class is not installed.
pub fn class_prototype(context: &Context, name: &str) -> JsObject {
    shared(context)
        .borrow()
        .prototype(verve::current_world(context), name)
}

pub fn shared(context: &Context) -> Shared {
    context
        .get_data::<Shared>()
        .cloned()
        .expect("verve-dom installed its state")
}

/// The state, when a document is installed.
pub fn try_shared(context: &Context) -> Option<Shared> {
    context.get_data::<Shared>().cloned()
}

impl State {
    /// Registers a static `NodeList`'s node buffer so detached nodes it references stay alive
    /// across sweeps without eagerly creating JS wrappers for every element in the list.
    pub fn pin_node_list(&mut self, list: std::rc::Weak<Vec<NodeId>>) {
        if self.pinned_lists.len() >= 64 {
            self.pinned_lists.retain(|w| w.strong_count() > 0);
        }
        self.pinned_lists.push(list);
    }

    /// The detached trees among `roots` that are still wanted: some object of a node in them is
    /// alive, or the arena pins one, or a template keeps them through its content.
    pub fn reachable(&self, roots: &[NodeId]) -> HashSet<NodeId> {
        let mut alive = HashSet::from([self.dom.document]);
        let pinned_by_list: FxHashSet<NodeId> = if self.pinned_lists.is_empty() {
            FxHashSet::default()
        } else {
            let mut set = FxHashSet::default();
            for weak in &self.pinned_lists {
                if let Some(ids) = weak.upgrade() {
                    set.extend(ids.iter().copied());
                }
            }
            set
        };
        let in_use = |id: &NodeId| {
            self.dom.is_pinned(*id) || self.has_object(*id) || pinned_by_list.contains(id)
        };
        for root in roots {
            if self.dom.shadow_including_tree(*root).iter().any(in_use) {
                alive.insert(*root);
            }
        }
        // A template keeps its content alive, and the other way round only through the objects
        // of the nodes. Only real ownership edges keep a tree.
        let mut edges = HashMap::<NodeId, Vec<NodeId>>::new();
        for (&source, &inert) in &self.template_documents {
            edges.entry(source).or_default().push(inert);
        }
        for (template, content) in &self.template_contents {
            edges
                .entry(*content)
                .or_default()
                .push(self.dom.node_document(*content));
            edges
                .entry(self.dom.root_of(*template))
                .or_default()
                .push(*content);
        }
        let mut pending: Vec<NodeId> = alive.iter().copied().collect();
        while let Some(root) = pending.pop() {
            for next in edges.get(&root).into_iter().flatten() {
                if alive.insert(*next) {
                    pending.push(*next);
                }
            }
        }
        alive
    }

    /// Forgets what is kept against the nodes `freed`, which a sweep has freed.
    pub fn forget_nodes(&mut self, freed: &[NodeId], gone: &HashSet<NodeId>) {
        for id in freed {
            for world in 0..self.worlds {
                self.wrappers.remove(&(world, *id));
                self.links.remove(&(world, *id));
            }
            // The boxes `::before` and `::after` made have ids of the slot, not of the node.
            for part in [
                crate::css::PseudoElement::Before,
                crate::css::PseudoElement::After,
            ] {
                if let Some(pseudo) = crate::dom::pseudo_node(*id, part) {
                    self.rects.remove(&pseudo);
                    self.fragments.remove(&pseudo);
                    self.scroll_offsets.remove(&pseudo);
                    self.scroll_extents.remove(&pseudo);
                }
            }
            self.rects.remove(id);
            self.fragments.remove(id);
            self.svg_boxes.remove(id);
            self.scroll_offsets.remove(id);
            self.custom.forget(*id);
            self.cssom.release_element(*id);
            self.adopted.remove(id);
            self.link_sources.remove(id);
            self.field_history.remove(id);
            self.field_edited.take_if(|(field, _)| field == id);
            self.file_lists.remove(id);
            self.last_modified.remove(id);
            self.referrals.remove(id);
            self.dom.files.remove(id);
            self.dom.custom_validity.remove(id);
        }
        crate::canvas::forget(self, gone);
        self.load.forget(gone);
        self.template_contents
            .retain(|t, f| !gone.contains(t) && !gone.contains(f));
        self.template_documents
            .retain(|source, inert| !gone.contains(source) && !gone.contains(inert));
        let kept = |browsing: &crate::bind::window_proxy::Browsing| {
            !browsing
                .iframe()
                .is_some_and(|iframe| gone.contains(&iframe))
        };
        self.window_proxies.retain(|browsing, _| kept(browsing));
        self.location_proxies.retain(|browsing, _| kept(browsing));
        self.cross_origin_functions
            .retain(|(_, browsing, doc, _, _), _| kept(browsing) && !gone.contains(doc));
        self.pending_iframe_loads.retain(|id| !gone.contains(id));
        self.open_documents.retain(|doc, _| !gone.contains(doc));
        if self.dom.fullscreen().is_none() {
            self.fullscreen_prefixed = false;
        }
        for observer in &mut self.observers {
            observer.targets.retain(|t| !gone.contains(&t.node));
            observer.transient.retain(|(node, _)| !gone.contains(node));
        }
        self.observers
            .retain(|o| o.object.is_alive() && (!o.targets.is_empty() || !o.records.is_empty()));
        self.dom.record_mutations = self
            .observers
            .iter()
            .any(|o| o.watch == Watch::Mutation && !o.targets.is_empty());
    }

    /// Drops dead weak CSSOM wrapper entries and reclaims detached rules and orphaned sheets that
    /// no live script object or adopted stylesheet list references any more.
    pub fn prune_dead_cssom(&mut self) {
        self.cssom_objects
            .retain(|_, object| object.upgrade().is_some());
        let alive_ids: HashSet<u32> = self.cssom_objects.keys().map(|(_, id)| *id).collect();
        let adopted_ids: HashSet<u32> = self
            .adopted
            .values()
            .flat_map(|sheets| sheets.iter().map(|(id, _)| *id))
            .collect();
        self.cssom.prune_dead(&alive_ids, &adopted_ids);
    }
}

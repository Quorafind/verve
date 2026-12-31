//! A headless web document for [Verve](verve): the DOM, CSS's cascade and the window's platform
//! pieces, every one a native Rust function on Verve's Boa, so React and DOM-using libraries run
//! unchanged with no browser and no webview.
//!
//! [`install`] gives a [`verve::Runtime`] a `window` and a `document`; nothing else in Verve has
//! one. Scripts build and change the document as in a browser; whoever draws it — a GPUI view,
//! a terminal, a test — reads it from the [`Document`] handle:
//!
//! - **what to draw**: [`Document::update`] answers a [`Snapshot`] (the arena and every node's
//!   computed style, cheap to copy and `Send`) and the [`Changes`] since the last one — the
//!   nodes changed, the styles that moved, and the *partitions* (subtrees drawn as views of
//!   their own, [`Document::set_partition`]) that need drawing again;
//! - **what a person does**: pointer, wheel, key, text and focus input, dispatched as the DOM's
//!   events with a browser's default actions ([`Document::pointer_down`],
//!   [`Document::key_down`], [`Document::insert_text`]…);
//! - **where things landed**: the boxes the drawer painted, reported back
//!   ([`Document::set_layout`]), are what `getBoundingClientRect`, `offsetWidth`,
//!   `ResizeObserver` and `IntersectionObserver` answer;
//! - **what only the embedder can do**: navigate, open a window, write the clipboard, scroll —
//!   [`Document::take_requests`].
//!
//! The arena, the CSS engine and most of the bindings are lifted from su-editor's Obsidian
//! host, where the same document holds every Obsidian plugin's DOM; what was Obsidian's own
//! (`createEl`, `setText`, its user agent and `app://obsidian.md`) is left to the embedder,
//! which can add methods to any class with [`host::extend`].

mod absorb;
mod animation;
mod bind;
pub mod canvas;
mod charset;
mod clipboard;
mod controls;
mod cookies;
pub mod css;
mod cssom;
mod disabled;
pub mod dom;
mod drag;
mod editing;
pub mod field;
pub mod fxhash;
pub mod html;
mod ime;
pub mod img_trace;
mod inner_text;
mod input;
mod install;
mod key_input;
pub mod keys;
mod layout_provider;
mod load;
mod media;
mod media_protocol;
mod media_select;
mod mse;
mod options;
mod permissions;
mod person;
mod pointer_input;
mod rect;
mod request;
mod schemes;
pub mod selection;
mod snapshot;
mod state;
mod storage;
mod update;
mod window_state;
pub mod woff;
#[cfg(feature = "web-worker")]
mod worker;
mod world;
mod xml;

pub use layout_provider::{
    Boundary, BoxAnswer, BoxQuery, BoxQueryProvider, FieldPositionProvider, Geometry,
    GeometryProvider, GridTracks, HitProvider, Layout, LayoutProvider, ListRowProvider, ListRows,
    OffsetBox, PositionProvider, RangeProvider, ResolvedLayout, SvgBox, SvgProvider,
};
pub use update::{Changes, Update};
pub use window_state::{
    Align, FaceDescriptors, FontData, FontFaceId, FontOutcome, FontProvider, ScrollRequest, Slant,
    stretch_percent,
};

use std::cell::{Ref, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use crate::fxhash::FxHashSet;

use boa_engine::{Context, JsValue};
use verve::browser_net::RequestSource;

pub use clipboard::ClipboardData;
pub use controls::file_input::FileRequest;
pub use controls::media_controls::{
    MEDIA_THUMB_RADIUS, MediaBarHit, MediaBarLayout, VIDEO_BAR_HEIGHT,
};
pub use controls::range_drag::SliderRun;
pub use controls::select_keys::TypeAhead;
pub use cookies::{CookieBackend, cookie_expires};
pub use css::{Computed, Environment, FontQuery, FontUnitProvider, FontUnits, Style};
#[cfg(feature = "renderer-process")]
pub use dom::host::{HostSnapshot, bounded_vec};
pub use dom::{Direction, RangeData, RangeError};
pub use dom::{Dom, Namespace, Node, NodeId, NodeKind};
pub use drag::{DropEffect, ExternalDrag};
pub use field::{Draft, utf8_offset_to_utf16, utf16_offset_to_utf8};
#[cfg(all(feature = "renderer-process", any(unix, windows)))]
pub use input::native_paths;
pub use input::{Key, Modifiers, Pointer};
pub use install::install;
pub(crate) use install::install_classes;
pub use load::{
    CorsMode, Destination, FrameEvent, LoadError, LoadEvent, LoadRequest, LoadResult, Loader, Ready,
};
pub use media::{
    AppendMode, EndOfStreamError, MediaCommand, MediaCommandKind, MediaError, MediaSettings,
    MediaSourceReadyState, MediaState, MediaUpdate, MseErrorKind,
};
pub use media_select::{AutoplayPolicy, CanPlay, MediaTypeCheck};
pub use mse::{can_parse_mse_mime, intersect_mse_buffered};
pub use options::Options;
pub use permissions::PermissionBackend;
pub(crate) use pointer_input::hit_test;
pub use rect::Rect;
pub use request::{FormPost, Request};
pub use snapshot::{Snapshot, SnapshotData};
pub use state::FrameClock;
pub use storage::{
    FileStorage, StorageBackend, StorageChange, StorageOperation, StorageRead, StorageReply,
    WebStorageArea,
};
pub use world::{create_world, insert_stylesheet, remove_stylesheet};

use state::{Shared, SheetOwner, shared};

/// The handle whoever draws the document keeps. Every method that dispatches events takes the
/// runtime, runs the microtasks the listeners queued, and leaves the document settled.
#[derive(Clone)]
pub struct Document {
    state: Shared,
    view: Rc<RefCell<View>>,
}

type CachedSnapshot = ((u64, (f32, f32)), Snapshot);

/// What the drawer has been told so far.
#[derive(Default)]
pub(crate) struct View {
    computed: Computed,
    focus_within_path: Vec<NodeId>,
    changed: FxHashSet<NodeId>,
    restyled: FxHashSet<NodeId>,
    partitions: FxHashSet<NodeId>,
    removed: Vec<NodeId>,
    restyled_all: bool,
    /// What a layout took from the next update ([`Document::set_layout_provider`]).
    carried: Changes,
    /// Snapshot captured by the most recent layout pass, reused by the immediately following
    /// [`Document::update`] when no further mutations occurred.
    cached_snapshot: Option<CachedSnapshot>,
    /// The element a button went down on, for the click its release makes.
    pressed: Option<NodeId>,
    /// The element the pointer was last over.
    over: Option<NodeId>,
    /// The letters typed at a drop-down, and the pop-up the shell is to open.
    select: controls::select_keys::SelectState,
    /// The drag and drop the document is in the middle of.
    drag: drag::DragState,
}

impl Document {
    fn new(state: Shared) -> Self {
        Self {
            state,
            view: Rc::new(RefCell::new(View::default())),
        }
    }

    /// The document installed in `runtime`, if one is.
    pub fn of(runtime: &mut verve::Runtime) -> Option<Document> {
        let state = state::try_shared(runtime.context())?;
        let view = runtime.context().get_data::<Rc<RefCell<View>>>().cloned();
        let document = match view {
            Some(view) => Document { state, view },
            None => {
                let document = Document::new(state);
                runtime.context().insert_data(document.view.clone());
                document
            }
        };
        Some(document)
    }

    /// The document installed in the realm of `context`, once its embedder has asked for it.
    pub(crate) fn at(context: &Context) -> Option<Document> {
        let state = state::try_shared(context)?;
        let view = context.get_data::<Rc<RefCell<View>>>().cloned()?;
        Some(Document { state, view })
    }

    /// The arena itself, as it is now.
    pub fn dom(&self) -> Ref<'_, Dom> {
        Ref::map(self.state.borrow(), |state| &state.dom)
    }

    /// The window's document node.
    pub fn document_node(&self) -> NodeId {
        self.state.borrow().dom.document
    }

    pub fn body(&self) -> NodeId {
        self.state.borrow().dom.body
    }

    /// Every node's style, up to date.
    pub fn computed(&self) -> Ref<'_, Computed> {
        self.absorb();
        Ref::map(self.view.borrow(), |view| &view.computed)
    }

    /// Draws `node`'s subtree as a view of its own: a change inside it marks only it dirty (see
    /// [`Changes::partitions`]).
    pub fn set_partition(&self, node: NodeId, on: bool) {
        self.state.borrow_mut().dom.set_partition(node, on);
    }

    /// What scripts asked of the window since this was last asked.
    pub fn take_requests(&self) -> Vec<Request> {
        self.take_requests_as(|(request, _)| request)
    }

    /// 取出与 [`Self::take_requests`] 相同的一批请求，并附带发起时的来源。
    /// 未提供来源的请求使用 [`RequestSource::default`]。两个接口消费同一队列。
    pub fn take_requests_with_sources(&self) -> Vec<(Request, RequestSource)> {
        self.take_requests_as(std::convert::identity)
    }

    fn take_requests_as<T>(&self, project: impl FnMut((Request, RequestSource)) -> T) -> Vec<T> {
        let state = &mut *self.state.borrow_mut();
        let loading = state.load.active;
        // 加载器接手的图片和字体留在原队列中，等下一次 pump_loads。
        state
            .requests
            .extract_if(|request| !loading || !load::is_load_request(request))
            .filter(|(request, _)| {
                let Request::Submit(form) = request else {
                    return true;
                };
                if !state.dom.exists(*form) {
                    return false;
                }
                let action = state.dom.get_attr(*form, "action").unwrap_or_default();
                state
                    .url
                    .join(&action)
                    .is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
            })
            .map(project)
            .collect()
    }

    /// Whether `node` has a listener for any of `kinds` (`click`, `pointerdown`…): what makes a
    /// box something to press.
    pub fn listens(&self, runtime: &mut verve::Runtime, node: NodeId, kinds: &[&str]) -> bool {
        let context = runtime.context();
        let Some(object) = bind::node::existing_wrapper(context, node) else {
            return false;
        };
        verve::dom_events::listens(&object.into(), kinds, context)
    }

    /// Whether the drawer should follow the pointer on `node`: a `:hover` or `:active` rule
    /// would change how it looks.
    pub fn hover_sensitive(&self, node: NodeId) -> bool {
        self.computed().hover_sensitive(node)
    }

    /// Whether an element in the document is currently in fullscreen mode.
    pub fn is_fullscreen(&self) -> bool {
        self.state.borrow().dom.fullscreen().is_some()
    }

    /// Exits fullscreen mode on behalf of the host (e.g. when the user presses `Escape`),
    /// firing `fullscreenchange` / `webkitfullscreenchange` and running microtasks.
    pub fn exit_fullscreen(&self, runtime: &mut verve::Runtime) -> bool {
        let exited = match bind::document::exit_fullscreen(runtime.context(), None) {
            Ok(exited) => exited,
            Err(error) => {
                verve::report(runtime.context(), &error);
                false
            }
        };
        if exited {
            runtime.run_microtasks();
        }
        exited
    }

    /// Adds (or replaces) a stylesheet of the embedder's, by name: after the user agent's and
    /// before the page's.
    pub fn set_stylesheet(&self, name: &str, css: &str) {
        let owner = SheetOwner::Embedder(name.to_owned());
        self.state.borrow_mut().put_sheet(owner, css);
    }

    pub fn remove_stylesheet(&self, name: &str) {
        let owner = SheetOwner::Embedder(name.to_owned());
        self.state.borrow_mut().drop_sheet(&owner);
    }

    // ─── Where things landed ────────────────────────────────────────────────────────────────

    /// The viewport's size: `innerWidth`, `innerHeight`, what `@media` asks of. The window
    /// hears `resize`, and `matchMedia` lists whose answer moved hear `change`.
    pub fn set_viewport(&self, runtime: &mut verve::Runtime, width: f32, height: f32) {
        let scale = self.state.borrow().env.device_pixel_ratio;
        self.set_viewport_with_scale(runtime, width, height, scale);
    }

    /// 同时更新 CSS 视口和设备像素比。仅切换显示密度时通知媒体查询，
    /// 不触发窗口 resize，避免脚本把未改变的逻辑尺寸重新布局一遍。
    pub fn set_viewport_with_scale(
        &self,
        runtime: &mut verve::Runtime,
        width: f32,
        height: f32,
        scale: f32,
    ) {
        let resized = {
            let mut state = self.state.borrow_mut();
            let resized = state.env.width != width || state.env.height != height;
            let scale = if scale.is_finite() && scale > 0. {
                scale
            } else {
                state.env.device_pixel_ratio
            };
            if !resized && state.env.device_pixel_ratio == scale {
                return;
            }
            let mut next = state.env.clone();
            next.width = width;
            next.height = height;
            next.device_pixel_ratio = scale;
            let computed = &mut self.view.borrow_mut().computed;
            let full = computed.viewport_changed(state.dom.html, &next);
            state.sync_environment(next, full, computed);
            resized
        };
        if resized {
            let context = runtime.context();
            let global: JsValue = context.global_object().into();
            let _ = bind::events::fire(
                context,
                &global,
                "UIEvent",
                "resize",
                &[("bubbles", false.into()), ("cancelable", false.into())],
            );
        }
        self.notify_media_changes(runtime);
    }

    /// The colour scheme the window prefers: `prefers-color-scheme`.
    pub fn set_color_scheme(&self, runtime: &mut verve::Runtime, dark: bool) {
        let uses_color_scheme = self.view.borrow().computed.uses_color_scheme();
        {
            let mut state = self.state.borrow_mut();
            if state.env.dark == dark {
                return;
            }
            let mut next = state.env.clone();
            next.dark = dark;
            state.sync_environment(
                next,
                uses_color_scheme,
                &mut self.view.borrow_mut().computed,
            );
        }
        self.notify_media_changes(runtime);
    }

    /// 设置网页的 `prefers-reduced-motion` 偏好。是否减少动画由网站决定。
    pub fn set_reduced_motion(&self, runtime: &mut verve::Runtime, reduced: bool) {
        {
            let mut state = self.state.borrow_mut();
            if state.env.reduced_motion == reduced {
                return;
            }
            let mut next = state.env.clone();
            next.reduced_motion = reduced;
            state.sync_environment(next, false, &mut self.view.borrow_mut().computed);
        }
        self.notify_media_changes(runtime);
    }

    fn notify_media_changes(&self, runtime: &mut verve::Runtime) {
        let context = runtime.context();
        if let Err(error) = bind::window::media_changed(context) {
            verve::report(context, &error);
        }
        runtime.run_microtasks();
    }

    /// Where the drawer painted the nodes it measured, each its border box in viewport
    /// coordinates: what `getBoundingClientRect` and the sizes answer from now on, replacing
    /// what was reported before. The resize and intersection observers whose targets moved
    /// hear it.
    pub fn set_layout(
        &self,
        runtime: &mut verve::Runtime,
        rects: impl IntoIterator<Item = (NodeId, Rect)>,
    ) {
        {
            let mut state = self.state.borrow_mut();
            state.rects.clear();
            state.rects.extend(rects);
            state.editing.caret = None;
            state.observer_layout_gen = state.observer_layout_gen.wrapping_add(1);
        }
        self.deliver_layout(runtime);
    }

    /// [`Document::set_layout`] for some nodes only, the others kept.
    pub fn update_layout(
        &self,
        runtime: &mut verve::Runtime,
        rects: impl IntoIterator<Item = (NodeId, Rect)>,
    ) {
        {
            let mut state = self.state.borrow_mut();
            state.rects.extend(rects);
            state.editing.caret = None;
            state.observer_layout_gen = state.observer_layout_gen.wrapping_add(1);
        }
        self.deliver_layout(runtime);
    }

    /// Tells the resize and intersection observers whose targets moved or changed size. A drawer
    /// that reports boxes does it with them; a page whose layout is the provider's does it
    /// itself, after each turn.
    pub fn deliver_layout(&self, runtime: &mut verve::Runtime) {
        self.deliver_layout_with_marks(runtime, || ());
    }

    /// 冷恢复诊断。返回延迟图片、布局观察者和微任务三段耗时（微秒）。
    /// 第一段可包含图片可见性查询触发的同步布局。
    #[doc(hidden)]
    pub fn trace_resume_layout(&self, runtime: &mut verve::Runtime) -> [u128; 3] {
        let start = web_time::Instant::now();
        let (images, observers) = self.deliver_layout_with_marks(runtime, web_time::Instant::now);
        [
            (images - start).as_micros(),
            (observers - images).as_micros(),
            observers.elapsed().as_micros(),
        ]
    }

    // 正常调用的空标记在单态化后消除，诊断与日常布局遵守同一交付顺序。
    fn deliver_layout_with_marks<T>(
        &self,
        runtime: &mut verve::Runtime,
        mark: impl Fn() -> T,
    ) -> (T, T) {
        self.resume_lazy_images();
        let images = mark();
        let context = runtime.context();
        if bind::observers::watching_layout(context)
            && let Err(error) = bind::observers::deliver_layout(context)
        {
            verve::report(context, &error);
        }
        let observers = mark();
        runtime.run_microtasks();
        (images, observers)
    }

    /// The scrolling the drawer did (by the person, or for a [`Request::Scroll`]): each box's
    /// offset `[left, top]`, the document's root element for the window's. Every box whose
    /// offset moved hears `scroll`.
    pub fn set_scroll_offsets(
        &self,
        runtime: &mut verve::Runtime,
        offsets: impl IntoIterator<Item = (NodeId, [f32; 2])>,
    ) {
        let moved: Vec<NodeId> = {
            let mut state = self.state.borrow_mut();
            let mut moved = Vec::new();
            state.editing.caret = None;
            for (node, offset) in offsets {
                if state.scroll_offsets.get(&node) != Some(&offset) {
                    state.scroll_offsets.insert(node, offset);
                    moved.push(node);
                }
            }
            if !moved.is_empty() {
                state.observer_layout_gen = state.observer_layout_gen.wrapping_add(1);
            }
            moved
        };
        let context = runtime.context();
        let root = shared(context).borrow().dom.html;
        for node in moved {
            let result = if node == root {
                let document = bind::node::wrap(context, shared(context).borrow().dom.document);
                bind::events::fire(
                    context,
                    &document,
                    "Event",
                    "scroll",
                    &[("bubbles", true.into())],
                )
            } else {
                bind::events::fire_at(
                    context,
                    node,
                    "Event",
                    "scroll",
                    &[("bubbles", false.into())],
                    true,
                )
            };
            if let Err(error) = result {
                verve::report(context, &error);
            }
        }
        runtime.run_microtasks();
    }

    // ─── Time ───────────────────────────────────────────────────────────────────────────────

    /// A frame is being drawn ([`FrameClock::Host`]): the `requestAnimationFrame` callbacks run
    /// with `now`, and the resize and intersection observers hear what moved. Answers how many
    /// callbacks ran.
    pub fn frame(&self, runtime: &mut verve::Runtime, now: f64) -> usize {
        self.frame_with_marks(runtime, now, || ()).0
    }

    /// 可见帧诊断。按事件与动画、帧回调、延迟图片、观察者及后续微任务分段。
    #[doc(hidden)]
    pub fn trace_frame(&self, runtime: &mut verve::Runtime, now: f64) -> (usize, [u128; 4]) {
        let start = web_time::Instant::now();
        let (ran, animations, callbacks, images) =
            self.frame_with_marks(runtime, now, web_time::Instant::now);
        (
            ran,
            [
                (animations - start).as_micros(),
                (callbacks - animations).as_micros(),
                (images - callbacks).as_micros(),
                images.elapsed().as_micros(),
            ],
        )
    }

    fn frame_with_marks<T>(
        &self,
        runtime: &mut verve::Runtime,
        now: f64,
        mark: impl Fn() -> T,
    ) -> (usize, T, T, T) {
        let context = runtime.context();
        canvas::flush_events(context);
        // Animations are brought to the frame, and tell what happened, before the callbacks of
        // the frame run: a callback reads the values it will be drawn with.
        animation::advance::<false>(context, now);
        runtime.run_microtasks();
        let animations = mark();
        let ran = bind::window::run_frame(runtime.context(), now);
        runtime.run_microtasks();
        let callbacks = mark();
        let (images, _) = self.deliver_layout_with_marks(runtime, mark);
        (ran, animations, callbacks, images)
    }

    /// Whether `requestAnimationFrame` callbacks are waiting, or something is still moving in
    /// the document, or an animation has something to tell.
    pub fn wants_frame(&self) -> bool {
        let state = self.state.borrow();
        !state.frames.is_empty() || animation::wants(&state, &self.view.borrow().computed)
    }

    /// Reclaims every detached tree nothing can reach any more: no object of a node in it is
    /// alive, and the document holds none of it. Answers how many nodes were freed.
    pub fn sweep(&self, runtime: &mut verve::Runtime) -> usize {
        runtime.run_microtasks();
        runtime.collect_garbage();
        self.sweep_after_gc(runtime)
    }

    /// 先由 Boa 更新弱引用，随后只检查 DOM 可达性，不再重复遍历整个 JS 堆。
    fn sweep_after_gc(&self, runtime: &mut verve::Runtime) -> usize {
        {
            let mut state = self.state.borrow_mut();
            state.mse.prune_dead();
            state.images.clear_decoded();
            state.load.clear_idle_module_sources();
            state.pinned_lists.retain(|w| w.strong_count() > 0);
        }
        let roots = self.state.borrow().dom.detached_roots();
        let alive = self.state.borrow().reachable(&roots);
        let mut freed_all = Vec::new();
        for root in roots {
            if alive.contains(&root) {
                continue;
            }
            let freed = self.state.borrow_mut().dom.free(root);
            freed_all.extend(freed);
        }
        animation::swept(runtime.context(), &freed_all);
        self.view.borrow_mut().cached_snapshot = None;
        if !freed_all.is_empty() {
            let gone: HashSet<NodeId> = freed_all.iter().copied().collect();
            for id in &freed_all {
                if let Err(error) = media::forget(runtime.context(), *id) {
                    verve::report(runtime.context(), &error);
                }
            }
            runtime.run_microtasks();
            self.state.borrow_mut().forget_nodes(&freed_all, &gone);
            let mut view = self.view.borrow_mut();
            view.computed.forget(&freed_all);
            view.select.lists.forget(&gone);
            view.changed.retain(|id| !gone.contains(id));
            view.restyled.retain(|id| !gone.contains(id));
            view.partitions.retain(|id| !gone.contains(id));
            let carried = &mut view.carried;
            for nodes in [
                &mut carried.nodes,
                &mut carried.restyled,
                &mut carried.partitions,
            ] {
                nodes.retain(|id| !gone.contains(id));
            }
            view.removed.extend(freed_all.iter().copied());
        }
        {
            let mut state = self.state.borrow_mut();
            state.prune_dead_cssom();
            #[cfg(feature = "canvas")]
            state.canvas.prune_dead();
            #[cfg(feature = "gpu")]
            {
                let crate::state::State { dom, canvas, .. } = &mut *state;
                canvas.gpu.release_idle_webgl(
                    |node| dom.is_connected(node),
                    std::time::Duration::from_millis(1500),
                    std::time::Duration::from_secs(5),
                );
            }
        }
        freed_all.len()
    }

    /// Releases idle WebGL staging buffers or devices without running GC or losing framebuffer
    /// contents. Disconnected and offscreen canvases use `unconnected_idle`, others `connected_idle`.
    pub fn release_idle_webgl(
        &self,
        unconnected_idle: std::time::Duration,
        connected_idle: std::time::Duration,
    ) -> usize {
        #[cfg(feature = "gpu")]
        {
            let mut state = self.state.borrow_mut();
            let crate::state::State { dom, canvas, .. } = &mut *state;
            canvas.gpu.release_idle_webgl(
                |node| dom.is_connected(node),
                unconnected_idle,
                connected_idle,
            )
        }
        #[cfg(not(feature = "gpu"))]
        {
            let _ = (unconnected_idle, connected_idle);
            0
        }
    }

    /// Immediately drops every WebGL context owned by this document and reclaims the shared GPU
    /// device/adapter when no other document still holds WebGL state.
    pub fn shutdown_webgl(&self) {
        #[cfg(feature = "gpu")]
        {
            let mut state = self.state.borrow_mut();
            state.canvas.gpu.shutdown_webgl();
        }
    }

    /// Sum of cached Canvas system font payload lengths, not unique or resident bytes.
    pub fn canvas_cached_system_font_bytes(&self) -> usize {
        #[cfg(feature = "canvas")]
        {
            self.state
                .borrow()
                .canvas
                .fonts
                .as_ref()
                .map_or(0, |fonts| fonts.cached_system_font_bytes())
        }
        #[cfg(not(feature = "canvas"))]
        {
            0
        }
    }

    /// Releases transient caches held by a hibernated background document (decoded canvas pixmaps,
    /// completed ES module source buffers, CSS selector index, cached geometry tables, JIT code,
    /// feedback vectors, and unreachable JS/DOM garbage) without losing DOM or live script state.
    pub fn release_transient_caches(&self, runtime: &mut verve::Runtime) {
        {
            let mut state = self.state.borrow_mut();
            state.images.clear_decoded();
            state.load.clear_idle_module_sources();
            #[cfg(feature = "canvas")]
            if let Some(fonts) = state.canvas.fonts.as_mut() {
                fonts.release_caches();
            }
            #[cfg(feature = "gpu")]
            {
                let crate::state::State { dom, canvas, .. } = &mut *state;
                canvas.gpu.release_idle_webgl(
                    |node| dom.is_connected(node),
                    std::time::Duration::ZERO,
                    std::time::Duration::ZERO,
                );
            }
            state.styler = None;
            state.laid = None;
            state.rects_stale = true;
            state.rects.clear();
            state.rects.shrink_to_fit();
            state.scroll_extents.clear();
            state.scroll_extents.shrink_to_fit();
        }
        {
            let mut view = self.view.borrow_mut();
            view.cached_snapshot = None;
            view.computed.release_scratch_memo();
        }
        runtime.run_microtasks();
        // Boa 在空闲完整 GC 标记时解除 JIT 和反馈缓存引用。若仍有脚本帧，
        // Boa 会跳过空闲清理，此时按常规路径回收后才能检查脱离文档的节点。
        let before = runtime.context().heap().stats().full_collections;
        runtime.release_idle_caches();
        if runtime.context().heap().stats().full_collections == before {
            runtime.collect_garbage();
        }
        self.sweep_after_gc(runtime);
        dom::release_selector_cache();
    }
}

/// Starts enumerating the shared WebGL `wgpu::Adapter` on a background thread without creating
/// a logical GPU device, overlapping cold DX12/DXGI driver scans with page network fetches.
pub fn prewarm_webgl_adapter() {
    #[cfg(feature = "gpu")]
    verve_gpu::webgl::prewarm_shared_webgl_adapter();
}

/// What an embedder that extends the document builds with: its own methods on the DOM's
/// classes — su-editor's `createEl` and `setText`, say — reading and changing the same arena.
pub mod host;

#[cfg(test)]
mod tests {
    fn on_big_stack(f: impl FnOnce() + Send + 'static) {
        std::thread::Builder::new()
            .stack_size(16 << 20)
            .spawn(f)
            .expect("spawn test thread")
            .join()
            .expect("test thread panicked");
    }

    #[test]
    fn a_snapshot_crosses_threads() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<super::Snapshot>();
        send_sync::<super::Changes>();
    }

    #[test]
    fn hibernation_keeps_detached_nodes_until_the_last_strong_reference_is_gone() {
        on_big_stack(|| {
            let mut runtime = verve::Runtime::new();
            let doc = crate::install(&mut runtime, crate::Options::default()).expect("install dom");
            runtime
                .eval(
                    r#"
                    document.body.innerHTML = '<div><span>a</span><span>b</span></div>';
                    globalThis.list = document.querySelectorAll('span');
                    globalThis.kept = list[0];
                    kept.draft = '未保存';
                    globalThis.weak = new WeakRef(kept);
                    kept.parentNode.remove();
                    "#,
                )
                .expect("detach draft");
            doc.release_transient_caches(&mut runtime);
            let live = runtime
                .eval("weak.deref() === kept && kept.draft === '未保存' && list[1].textContent === 'b'")
                .expect("read detached draft");
            assert_eq!(verve::print(&live), "true");
            runtime
                .eval("delete globalThis.kept; delete globalThis.list;")
                .expect("drop strong references");
            doc.release_transient_caches(&mut runtime);
            let dead = runtime
                .eval("weak.deref() === undefined")
                .expect("read weak");
            assert_eq!(verve::print(&dead), "true");
        });
    }

    #[test]
    fn idle_release_preserves_selectors_styles_and_live_nodes() {
        on_big_stack(|| {
            let mut runtime = verve::Runtime::new();
            let doc = crate::install(&mut runtime, crate::Options::default()).expect("install dom");
            runtime
                .eval(
                    r#"
                    document.body.innerHTML = '<div class="card" style="width:var(--w)"></div>';
                    document.body.style.setProperty('--w', '17px');
                    window.keptNode = document.querySelector('body > .card');
                    window.keptStyle = getComputedStyle(keptNode);
                    "#,
                )
                .expect("create live node and style");
            let old = doc.snapshot();
            let selector = "body > .card";
            let node = old.dom.query(old.dom.document, selector).expect("card");
            let held = crate::dom::parse_selector_cached(selector).expect("parse selector");
            assert_eq!(old.styles.get(node, "width"), Some("17px"));

            let before = runtime.context().heap().stats().full_collections;
            doc.release_transient_caches(&mut runtime);
            let delta = runtime.context().heap().stats().full_collections - before;
            assert!((1..=2).contains(&delta), "休眠时完整 GC 次数为 {delta}");
            doc.release_transient_caches(&mut runtime);
            let rebuilt = crate::dom::parse_selector_cached(selector).expect("reparse selector");
            assert!(!std::sync::Arc::ptr_eq(&held, &rebuilt));
            assert_eq!(held.select(&doc.dom(), [node], None, true), vec![node]);
            assert_eq!(doc.computed().get(node, "width"), Some("17px"));
            let result = runtime
                .eval(
                    r#"
                    document.body.style.setProperty('--w', '23px');
                    [keptNode === document.querySelector('body > .card'), keptStyle.width].join('/');
                    "#,
                )
                .expect("reuse node and update style");
            assert_eq!(verve::print(&result), "true/23px");
            assert_eq!(old.styles.get(node, "width"), Some("17px"));
        });
    }

    #[test]
    fn clean_layout_after_hibernation_does_not_rebuild_the_selector_index() {
        on_big_stack(|| {
            let mut runtime = verve::Runtime::new();
            let doc = crate::install(&mut runtime, crate::Options::default()).expect("install dom");
            runtime
                .eval("document.head.innerHTML = '<style>body {width:17px}</style>'")
                .expect("stylesheet");
            let calls = std::rc::Rc::new(std::cell::Cell::new(0));
            let measured = calls.clone();
            doc.set_layout_provider(Some(Box::new(move |_| {
                measured.set(measured.get() + 1);
                crate::Layout::default()
            })));
            doc.ensure_layout();
            let before = doc.update().snapshot;
            let body = before.dom.query(before.dom.document, "body").expect("body");
            assert_eq!(before.styles.get(body, "width"), Some("17px"));
            assert!(doc.state.borrow().styler.is_some());

            doc.set_visibility(&mut runtime, true);
            doc.forget_layout();
            doc.release_transient_caches(&mut runtime);
            assert!(doc.state.borrow().styler.is_none());
            doc.set_visibility(&mut runtime, false);
            doc.ensure_layout();
            doc.ensure_layout();
            assert_eq!(calls.get(), 2, "initial layout and one rebuild");
            assert_eq!(
                doc.update().snapshot.styles.get(body, "width"),
                Some("17px")
            );
            assert!(doc.state.borrow().styler.is_none());
        });
    }

    #[test]
    fn stylesheet_and_dom_edits_after_hibernation_rebuild_the_selector_index() {
        on_big_stack(|| {
            let mut runtime = verve::Runtime::new();
            let doc = crate::install(&mut runtime, crate::Options::default()).expect("install dom");
            runtime
                .eval("document.head.innerHTML = '<style>body {width:17px} .wide {width:45px}</style>'")
                .expect("stylesheet");
            let before = doc.update().snapshot;
            let body = before.dom.query(before.dom.document, "body").expect("body");
            doc.set_visibility(&mut runtime, true);
            doc.release_transient_caches(&mut runtime);
            // CSSOM 的修改没有替换 <style> 文本，仍必须在判断级联是否过期前读取。
            runtime
                .eval("document.head.firstChild.sheet.insertRule('body {width:32px}', 2)")
                .expect("insert rule");
            let changed = doc.update().snapshot;
            assert_eq!(changed.styles.get(body, "width"), Some("32px"));
            assert!(doc.state.borrow().styler.is_some());
            assert!(doc.restyle_disagreements().is_empty());

            doc.release_transient_caches(&mut runtime);
            runtime
                .eval("document.body.className = 'wide'")
                .expect("change class");
            doc.set_visibility(&mut runtime, false);
            assert_eq!(
                doc.update().snapshot.styles.get(body, "width"),
                Some("45px")
            );
            assert!(doc.restyle_disagreements().is_empty());
            assert_eq!(before.styles.get(body, "width"), Some("17px"));
        });
    }

    #[test]
    fn viewport_scale_updates_script_media_and_snapshot_without_spurious_resize() {
        on_big_stack(|| {
            let mut runtime = verve::Runtime::new();
            let doc = crate::install(&mut runtime, crate::Options::default()).expect("install dom");
            doc.set_viewport(&mut runtime, 640., 480.);
            runtime
                .eval(
                    r#"
                    document.head.innerHTML = '<style>body {width:10px} @media (min-resolution:144dpi) { body {width:20px} }</style>';
                    window.query = matchMedia('(resolution: 1dppx)');
                    window.events = [];
                    query.addEventListener('change', e => events.push('media:' + e.matches));
                    addEventListener('resize', () => events.push('size:' + innerWidth + '@' + devicePixelRatio));
                    "#,
                )
                .expect("watch viewport");
            let values = |runtime: &mut verve::Runtime| {
                verve::print(
                    &runtime
                        .eval("[devicePixelRatio,query.matches,getComputedStyle(document.body).width,events.join(',')].join('/')")
                        .expect("read viewport"),
                )
            };
            assert_eq!(values(&mut runtime), "1/true/10px/");
            doc.set_viewport_with_scale(&mut runtime, 640., 480., 1.5);
            doc.set_viewport_with_scale(&mut runtime, 640., 480., 1.5);
            doc.set_viewport_with_scale(&mut runtime, 640., 480., f32::NAN);
            assert_eq!(values(&mut runtime), "1.5/false/20px/media:false");
            let snapshot = doc.snapshot();
            assert_eq!(snapshot.device_pixel_ratio, 1.5);
            assert_eq!(snapshot.viewport, (640., 480.));
            doc.set_viewport(&mut runtime, 720., 480.);
            doc.set_viewport_with_scale(&mut runtime, 800., 600., 1.);
            assert_eq!(
                values(&mut runtime),
                "1/true/10px/media:false,size:720@1.5,size:800@1,media:true"
            );
        });
    }

    #[test]
    fn viewport_units_keep_the_index_until_rules_change() {
        on_big_stack(|| {
            let mut runtime = verve::Runtime::new();
            let doc = crate::install(&mut runtime, crate::Options::default()).expect("install dom");
            runtime
                .eval(
                    r#"document.head.innerHTML = '<style>body {width:50vw;height:10vh} @media (max-width:700px) { @media (max-height:600px) { body {width:25vw} } }</style>';"#,
                )
                .expect("stylesheet");
            let index = || {
                doc.update();
                std::rc::Rc::as_ptr(&doc.state.borrow_mut().styler())
            };
            let sizes = |runtime: &mut verve::Runtime| {
                verve::print(&runtime.eval("getComputedStyle(document.body).width + '/' + getComputedStyle(document.body).height").expect("sizes"))
            };
            let first = index();
            doc.set_viewport(&mut runtime, 980., 750.);
            assert_eq!(sizes(&mut runtime), "490px/75px");
            assert_eq!(first, index(), "same media, same selector index");
            // 内层高度条件此时仍被外层宽度挡住。之后第一次同时匹配时必须重建。
            doc.set_viewport(&mut runtime, 900., 500.);
            assert_eq!(sizes(&mut runtime), "450px/50px");
            doc.set_viewport(&mut runtime, 600., 500.);
            assert_eq!(sizes(&mut runtime), "150px/50px");
            assert!(doc.restyle_disagreements().is_empty());
            runtime
                .eval(
                    "document.head.firstChild.sheet.insertRule('body {height:35vh !important}',0)",
                )
                .expect("change stylesheet");
            doc.set_viewport(&mut runtime, 580., 400.);
            assert_eq!(sizes(&mut runtime), "145px/140px");
            // 持有旧索引时不能在原位改变其环境。
            let held = doc.state.borrow_mut().styler();
            doc.set_viewport(&mut runtime, 560., 420.);
            assert_eq!(sizes(&mut runtime), "140px/147px");
            assert_ne!(std::rc::Rc::as_ptr(&held), index());
            assert!(doc.restyle_disagreements().is_empty());
        });
    }

    #[test]
    fn viewport_restyle_media_targets_ids_classes_and_new_elements() {
        on_big_stack(|| {
            let mut runtime = verve::Runtime::new();
            let doc = crate::install(&mut runtime, crate::Options::default()).expect("install dom");
            runtime
                .eval(
                    r#"
                    document.head.innerHTML = '<style>#panel {font-size:14px} .tile {width:80px} @media (max-width:700px) { #panel {font-size:22px} .tile {width:42px} }</style>';
                    document.body.innerHTML = '<div id="panel"><span></span></div><div class="tile"></div><aside></aside>';
                    "#,
                )
                .expect("fixture");
            let sizes = |runtime: &mut verve::Runtime| {
                verve::print(&runtime.eval(
                    "getComputedStyle(document.querySelector('span')).fontSize + '/' + getComputedStyle(document.querySelector('.tile')).width"
                ).expect("inherited font size and width"))
            };
            doc.set_viewport(&mut runtime, 900., 600.);
            doc.update();
            assert_eq!(sizes(&mut runtime), "14px/80px");
            doc.set_viewport(&mut runtime, 600., 600.);
            assert!(!doc.update().changes.restyled_all);
            assert_eq!(sizes(&mut runtime), "22px/42px");
            assert!(doc.restyle_disagreements().is_empty());

            runtime
                .eval("document.body.appendChild(document.createElement('div')).className = 'tile'")
                .expect("insert tile");
            doc.update();
            let last = |runtime: &mut verve::Runtime| {
                verve::print(
                    &runtime
                        .eval("getComputedStyle(document.body.lastElementChild).width")
                        .expect("new tile"),
                )
            };
            assert_eq!(last(&mut runtime), "42px");
            assert!(doc.restyle_disagreements().is_empty());
            doc.set_viewport(&mut runtime, 900., 600.);
            assert!(!doc.update().changes.restyled_all);
            assert_eq!(sizes(&mut runtime), "14px/80px");
            assert_eq!(last(&mut runtime), "80px");
            assert!(doc.restyle_disagreements().is_empty());
        });
    }

    #[test]
    fn viewport_restyle_media_removes_pseudo_and_handles_pending_ancestor_change() {
        on_big_stack(|| {
            let mut runtime = verve::Runtime::new();
            let doc = crate::install(&mut runtime, crate::Options::default()).expect("install dom");
            runtime
                .eval(
                    r#"
                    document.head.innerHTML = '<style>.tile {width:80px} @media (max-width:700px) { .parent .tile {width:42px} } @media (max-width:500px) { .parent::before {content:"label"} }</style>';
                    document.body.className = 'parent';
                    document.body.innerHTML = '<div class="tile"></div>';
                    "#,
                )
                .expect("fixture");
            let body = doc.state.borrow().dom.body;
            let has_before = || {
                doc.view
                    .borrow()
                    .computed
                    .cascaded_pseudo(body, crate::css::PseudoElement::Before)
                    .is_some()
            };
            doc.set_viewport(&mut runtime, 400., 600.);
            doc.update();
            assert!(has_before());
            doc.set_viewport(&mut runtime, 600., 600.);
            doc.update();
            assert!(!has_before());
            assert!(doc.restyle_disagreements().is_empty());
            let width = |runtime: &mut verve::Runtime| {
                verve::print(
                    &runtime
                        .eval("getComputedStyle(document.querySelector('.tile')).width")
                        .expect("tile width"),
                )
            };
            assert_eq!(width(&mut runtime), "42px");
            runtime
                .eval("document.body.classList.remove('parent')")
                .expect("remove ancestor class");
            doc.set_viewport(&mut runtime, 900., 600.);
            doc.update();
            assert_eq!(width(&mut runtime), "80px");
            assert!(doc.restyle_disagreements().is_empty());
        });
    }

    #[test]
    fn viewport_restyle_media_lazy_activation_keeps_index_and_source_order() {
        on_big_stack(|| {
            let mut runtime = verve::Runtime::new();
            let doc = crate::install(&mut runtime, crate::Options::default()).expect("install dom");
            runtime
                .eval(
                    r#"
                    document.head.innerHTML = `<style>
                        .tile { width:80px; color:rgb(0, 0, 255) }
                        @media (max-width:700px) {
                            @media (max-height:500px) {
                                .tile { width:42px; color:rgb(255, 0, 0); height:12px }
                            }
                        }
                        .tile { height:30px }
                    </style>`;
                    document.body.innerHTML = '<div class="tile"></div>';
                    "#,
                )
                .expect("fixture");
            doc.set_viewport(&mut runtime, 900., 700.);
            doc.update();
            let index = || std::rc::Rc::as_ptr(&doc.state.borrow_mut().styler());
            let initial = index();
            let check = |runtime: &mut verve::Runtime, width, height, expected: &str| {
                doc.set_viewport(runtime, width, height);
                assert!(!doc.update().changes.restyled_all);
                assert_eq!(index(), initial);
                let styles = runtime
                    .eval(
                        r#"Array.from(document.querySelectorAll('.tile'), tile => {
                            const s = getComputedStyle(tile);
                            return [s.width, s.height, s.color].join('/');
                        }).join('|')"#,
                    )
                    .expect("computed tiles");
                assert_eq!(verve::print(&styles), expected);
                assert!(doc.restyle_disagreements().is_empty());
            };
            let off = "80px/30px/rgb(0, 0, 255)";
            let on = "42px/30px/rgb(255, 0, 0)";
            check(&mut runtime, 900., 400., off);
            check(&mut runtime, 600., 400., on);
            check(&mut runtime, 600., 700., off);
            runtime
                .eval("document.body.appendChild(document.createElement('div')).className = 'tile'")
                .expect("insert while inactive");
            let both_off = format!("{off}|{off}");
            let both_on = format!("{on}|{on}");
            check(&mut runtime, 600., 700., &both_off);
            for _ in 0..2 {
                check(&mut runtime, 600., 400., &both_on);
                check(&mut runtime, 900., 400., &both_off);
            }
        });
    }

    #[test]
    fn sweep_reclaims_detached_cssom_rules_and_unadopted_sheets() {
        on_big_stack(|| {
            let mut runtime = verve::Runtime::new();
            let doc = crate::install(&mut runtime, crate::Options::default()).expect("install dom");
            runtime
                .eval(
                    r#"
                    (() => {
                        const style = document.createElement('style');
                        style.textContent = '.a { color: red; } .b { color: blue; }';
                        document.head.appendChild(style);
                        const sheet = style.sheet;
                        globalThis.keptRule = sheet.cssRules[0];
                        sheet.deleteRule(0); // kept alive by globalThis.keptRule
                        sheet.deleteRule(0); // unreachable after GC
                        const tempSheet = new CSSStyleSheet();
                        tempSheet.replaceSync('.c { width: 10px; } .d { height: 20px; }');
                    })();
                    "#,
                )
                .expect("setup cssom");

            doc.sweep(&mut runtime);
            let kept_val = runtime
                .eval("globalThis.keptRule.cssText")
                .expect("kept rule alive");
            let kept_text = verve::print(&kept_val);
            assert!(
                kept_text.contains("color: red"),
                "detached rule held by JS must remain readable: {kept_text}"
            );
            assert_eq!(
                doc.state.borrow().cssom.rule_count(),
                1,
                "only keptRule should remain"
            );
            assert_eq!(
                doc.state.borrow().cssom.sheet_count(),
                1,
                "unadopted temporary constructed sheet should be reclaimed"
            );

            runtime
                .eval("globalThis.keptRule = null;")
                .expect("drop keptRule");
            doc.sweep(&mut runtime);
            assert_eq!(
                doc.state.borrow().cssom.rule_count(),
                0,
                "detached rule must be reclaimed once JS releases its wrapper"
            );
            assert!(
                doc.state.borrow().cssom_objects.is_empty(),
                "dead weak CSSOM wrappers must be pruned"
            );
        });
    }

    #[cfg(feature = "canvas")]
    #[test]
    fn sweep_reclaims_offscreen_and_transient_canvas_objects_while_preserving_bound_paints() {
        on_big_stack(|| {
            let mut runtime = verve::Runtime::new();
            let doc = crate::install(&mut runtime, crate::Options::default()).expect("install dom");
            runtime
                .eval(
                    r#"
                    const domCanvas = document.createElement('canvas');
                    domCanvas.width = 4;
                    domCanvas.height = 4;
                    document.body.appendChild(domCanvas);
                    const domCtx = domCanvas.getContext('2d');
                    // Bind a gradient to the live DOM canvas, then drop the JS variable.
                    {
                        const bound = domCtx.createLinearGradient(0, 0, 4, 0);
                        bound.addColorStop(0, '#ff0000');
                        bound.addColorStop(1, '#ff0000');
                        domCtx.fillStyle = bound;
                        // Create an unbound gradient, pattern, Path2D, and OffscreenCanvas + bitmap.
                        const unusedGrad = domCtx.createLinearGradient(0, 0, 2, 0);
                        unusedGrad.addColorStop(0, '#00ff00');
                        const off = new OffscreenCanvas(8, 8);
                        const offCtx = off.getContext('2d');
                        offCtx.fillStyle = '#0000ff';
                        offCtx.fillRect(0, 0, 8, 8);
                        domCtx.createPattern(off, 'repeat');
                        const bmp = off.transferToImageBitmap();
                        void bmp.width;
                        new Path2D('M 0 0 L 4 4');
                    }
                    globalThis.domCtx = domCtx;
                    "#,
                )
                .expect("setup canvas");

            assert!(doc.state.borrow().canvas.canvases.len() >= 2);
            assert_eq!(doc.state.borrow().canvas.gradients.len(), 2);
            assert_eq!(doc.state.borrow().canvas.patterns.len(), 1);
            assert_eq!(doc.state.borrow().canvas.paths.len(), 1);
            assert_eq!(doc.state.borrow().canvas.bitmaps.len(), 1);

            doc.sweep(&mut runtime);

            {
                let state = doc.state.borrow();
                assert_eq!(
                    state.canvas.canvases.len(),
                    1,
                    "unreachable OffscreenCanvas must be reclaimed while DOM canvas stays"
                );
                assert_eq!(
                    state.canvas.gradients.len(),
                    1,
                    "gradient bound to live canvas fillStyle must survive, unused gradient reclaimed"
                );
                assert_eq!(state.canvas.patterns.len(), 0);
                assert_eq!(state.canvas.paths.len(), 0);
                assert_eq!(state.canvas.bitmaps.len(), 0);
            }

            // Drawing with the surviving bound gradient must still paint red pixels.
            let red = runtime
                .eval(
                    r#"
                    globalThis.domCtx.fillRect(0, 0, 4, 4);
                    globalThis.domCtx.getImageData(0, 0, 1, 1).data[0]
                    "#,
                )
                .expect("fill with bound gradient");
            assert_eq!(verve::print(&red), "255");
        });
    }
}

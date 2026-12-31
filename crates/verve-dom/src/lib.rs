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
mod remote_frame;
mod request;
mod sandbox;
mod schemes;
pub mod selection;
mod snapshot;
mod state;
mod storage;
pub mod text_keys;
mod update;
mod window_state;
pub mod woff;
#[cfg(feature = "web-worker")]
mod worker;
mod world;
mod xml;

pub use layout_provider::{
    Boundary, BoxAnswer, BoxQuery, BoxQueryProvider, FieldPositionProvider, Geometry,
    GeometryProvider, GridTracks, HitProvider, Layout, LayoutProvider, LineProvider, LineStep,
    LineTarget, ListRowProvider, ListRows, OffsetBox, PositionProvider, RangeProvider,
    ResolvedLayout, SvgBox, SvgProvider,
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

pub use bind::remote_window::RemoteWindowBridge;
#[cfg(all(windows, feature = "gpu"))]
pub use canvas::gpu_store::DxgiCanvasWriter;
#[cfg(feature = "gpu")]
pub use canvas::gpu_store::{DirectGpuSurfaceRemover, DirectGpuSurfaceWriter};
pub use clipboard::{ClipboardData, is_paste_key};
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
pub use load::frame_policy::{
    Refusal as FramingRefusal, check_framing_policy, console_text as framing_console_text,
    refused_document as framing_refused_document,
};
pub use load::{
    CorsMode, Destination, FrameEvent, LoadError, LoadEvent, LoadRequest, LoadResult, Loader,
    Navigation, Ready,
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
pub use remote_frame::{
    FrameToken, RemoteFrameBridge, RemoteFrameContext, RemoteFrameRequest, RemoteFrameSource,
    RemoteFrameTarget,
};
pub use request::{DialogAnswer, DialogKind, DialogRequest, FormBody, Request};
pub use sandbox::SandboxFlags;
pub use snapshot::{Snapshot, SnapshotData};
pub use state::FrameClock;
pub use storage::{
    FileStorage, StorageBackend, StorageChange, StorageDelta, StorageOperation, StorageRead,
    StorageReply, WebStorageArea,
};
pub use text_keys::{Motion, TextKey};
#[cfg(all(windows, feature = "gpu"))]
pub use verve_gpu::dxgi::CanvasTexture;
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

    /// Installs optional out-of-band direct GPU surface export callbacks for WebGL / WebGPU
    /// `<canvas>` elements so frames bypass CPU `CanvasFrame` copies and tile re-rasterization.
    #[cfg(feature = "gpu")]
    pub fn set_direct_gpu_surface_hooks(
        &self,
        writer: Option<DirectGpuSurfaceWriter>,
        remover: Option<DirectGpuSurfaceRemover>,
    ) {
        self.state
            .borrow_mut()
            .canvas
            .gpu
            .set_direct_surface_hooks(writer, remover);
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
mod tests;

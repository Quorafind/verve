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

pub use clipboard::ClipboardData;
pub use controls::file_input::FileRequest;
pub use controls::media_controls::{
    MEDIA_THUMB_RADIUS, MediaBarHit, MediaBarLayout, VIDEO_BAR_HEIGHT,
};
pub use controls::range_drag::SliderRun;
pub use controls::select_keys::TypeAhead;
pub use cookies::{CookieBackend, cookie_expires};
pub use css::{Computed, Environment, FontQuery, FontUnitProvider, FontUnits, Style};
pub use dom::{Direction, RangeData, RangeError};
pub use dom::{Dom, Namespace, Node, NodeId, NodeKind};
pub use drag::{DropEffect, ExternalDrag};
pub use field::{Draft, utf8_offset_to_utf16, utf16_offset_to_utf8};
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
pub use request::Request;
pub use snapshot::{Snapshot, SnapshotData};
pub use state::FrameClock;
pub use storage::{FileStorage, StorageBackend};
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
        let mut state = self.state.borrow_mut();
        let mut requests = std::mem::take(&mut state.requests);
        if state.load.active {
            // The pictures and fonts of a page that loads are the loader's: the next pump asks
            // for them. Handed to the embedder here they would never be fetched.
            let (loads, rest): (Vec<_>, Vec<_>) =
                requests.into_iter().partition(load::is_load_request);
            state.requests = loads;
            requests = rest;
        }
        requests.retain(|request| {
            if let Request::Submit(form) = request {
                if !state.dom.exists(*form) {
                    return false;
                }
                let action = state.dom.get_attr(*form, "action").unwrap_or_default();
                return state
                    .url
                    .join(&action)
                    .is_ok_and(|url| matches!(url.scheme(), "http" | "https"));
            }
            true
        });
        requests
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
        let uses_viewport = self.view.borrow().computed.uses_viewport();
        {
            let mut state = self.state.borrow_mut();
            if state.env.width == width && state.env.height == height {
                return;
            }
            let mut next = state.env.clone();
            next.width = width;
            next.height = height;
            state.sync_environment(next, uses_viewport);
        }
        let context = runtime.context();
        let global: JsValue = context.global_object().into();
        let _ = bind::events::fire(
            context,
            &global,
            "UIEvent",
            "resize",
            &[("bubbles", false.into()), ("cancelable", false.into())],
        );
        if let Err(error) = bind::window::media_changed(context) {
            verve::report(context, &error);
        }
        runtime.run_microtasks();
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
            state.sync_environment(next, uses_color_scheme);
        }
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
        let context = runtime.context();
        if bind::observers::watching_layout(context)
            && let Err(error) = bind::observers::deliver_layout(context)
        {
            verve::report(context, &error);
        }
        runtime.run_microtasks();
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
        let context = runtime.context();
        canvas::flush_events(context);
        // Animations are brought to the frame, and tell what happened, before the callbacks of
        // the frame run: a callback reads the values it will be drawn with.
        animation::advance(context, now);
        runtime.run_microtasks();
        let ran = bind::window::run_frame(runtime.context(), now);
        runtime.run_microtasks();
        self.deliver_layout(runtime);
        ran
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
        self.view.borrow_mut().cached_snapshot = None;
        let _ = self.sweep(runtime);
        runtime.release_idle_caches();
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

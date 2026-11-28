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
mod clipboard;
mod cookies;
pub mod css;
mod disabled;
pub mod dom;
mod drag;
mod editing;
pub mod field;
mod field_click;
mod field_input;
mod field_undo;
mod file_input;
mod picker;
pub use file_input::FileRequest;
pub mod html;
mod ime;
mod inner_text;
mod input;
mod install;
mod key_input;
mod layout_provider;
mod list_box;
mod load;
mod media;
mod options;
mod permissions;
mod person;
mod range_drag;
mod rect;
mod request;
mod schemes;
mod select_keys;
pub mod selection;
mod snapshot;
mod state;
mod storage;
mod update;
mod window_state;
mod world;

pub use layout_provider::{
    Boundary, FieldPositionProvider, Geometry, GeometryProvider, Layout, LayoutProvider,
    ListRowProvider, ListRows, OffsetBox, PositionProvider, RangeProvider,
};
pub use update::{Changes, Update};
pub use window_state::{Align, FontData, FontFaceId, FontOutcome, FontProvider, ScrollRequest};

use std::cell::{Ref, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use boa_engine::{Context, JsValue};

pub use clipboard::ClipboardData;
pub use cookies::CookieBackend;
pub use css::{Computed, Environment, Style};
pub use dom::{Direction, RangeData, RangeError};
pub use dom::{Dom, Namespace, Node, NodeId, NodeKind};
pub use drag::{DropEffect, ExternalDrag};
pub use field::{Draft, utf8_offset_to_utf16, utf16_offset_to_utf8};
pub use input::{Key, Modifiers, Pointer};
pub use install::install;
pub(crate) use install::install_classes;
pub use load::{Destination, LoadError, LoadEvent, LoadRequest, LoadResult, Loader, Ready};
pub use media::{
    MediaCommand, MediaCommandKind, MediaError, MediaSettings, MediaState, MediaUpdate,
};
pub use options::Options;
pub use permissions::PermissionBackend;
pub use rect::Rect;
pub use request::Request;
pub use select_keys::TypeAhead;
pub use snapshot::{Snapshot, SnapshotData};
pub use state::FrameClock;
pub use storage::{FileStorage, StorageBackend};
pub use world::{create_world, insert_stylesheet, remove_stylesheet};

use person::Act;
use state::{Shared, SheetOwner, State, shared};

/// The nodes under the point `(x, y)`, innermost first: the deepest painted box that holds the
/// point, then each element it is in — what `elementFromPoint` answers and what the pointer
/// events of [`Document::pointer_move`] target.
pub(crate) fn hit_test(state: &State, x: f32, y: f32) -> Vec<NodeId> {
    let dom = &state.dom;
    // The deepest painted box holding the point; of two as deep, the later in document order.
    let mut best: Option<(usize, NodeId)> = None;
    for (node, rect) in &state.rects {
        if !rect.contains(x, y)
            || !dom.is_connected(*node)
            || !dom.get(*node).is_some_and(|n| n.is_element())
        {
            continue;
        }
        if !dom.is_shown(*node) {
            continue;
        }
        let depth = bind::node::ancestry(dom, *node).len();
        let better = match best {
            None => true,
            Some((d, other)) => depth > d || (depth == d && dom.order(*node, other).is_gt()),
        };
        if better {
            best = Some((depth, *node));
        }
    }
    let Some((_, target)) = best else {
        return Vec::new();
    };
    let mut path = vec![target];
    let mut at = dom.parent_element(target);
    while let Some(parent) = at {
        path.push(parent);
        at = dom.parent_element(parent);
    }
    path
}

/// The handle whoever draws the document keeps. Every method that dispatches events takes the
/// runtime, runs the microtasks the listeners queued, and leaves the document settled.
#[derive(Clone)]
pub struct Document {
    state: Shared,
    view: Rc<RefCell<View>>,
}

/// What the drawer has been told so far.
#[derive(Default)]
pub(crate) struct View {
    computed: Computed,
    changed: HashSet<NodeId>,
    restyled: HashSet<NodeId>,
    partitions: HashSet<NodeId>,
    removed: Vec<NodeId>,
    restyled_all: bool,
    /// What a layout took from the next update ([`Document::set_layout_provider`]).
    carried: Changes,
    /// The element a button went down on, for the click its release makes.
    pressed: Option<NodeId>,
    /// The element the pointer was last over.
    over: Option<NodeId>,
    /// The letters typed at a drop-down, and the pop-up the shell is to open.
    select: select_keys::SelectState,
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
        {
            let mut state = self.state.borrow_mut();
            if state.env.width == width && state.env.height == height {
                return;
            }
            state.env.width = width;
            state.env.height = height;
            state.sheets_changed();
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
        {
            let mut state = self.state.borrow_mut();
            if state.env.dark == dark {
                return;
            }
            state.env.dark = dark;
            state.sheets_changed();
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
        if freed_all.is_empty() {
            return 0;
        }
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
        freed_all.len()
    }

    // ─── What a person does ─────────────────────────────────────────────────────────────────

    /// The element under `(x, y)`, from what was last painted: what the pointer's events
    /// target. `None` outside every painted box.
    pub fn hit_test(&self, x: f32, y: f32) -> Option<NodeId> {
        hit_test(&self.laid(), x, y).first().copied()
    }

    fn pointer_target(&self, pointer: &Pointer) -> NodeId {
        let hit = {
            let state = self.laid();
            hit_test(&state, pointer.x, pointer.y)
                .first()
                .copied()
                .unwrap_or(state.dom.body)
        };
        self.event_target(hit, pointer)
    }

    /// What a pointer event at `pointer` is for when it landed on `node`, whoever found `node`
    /// (the hit test here, or a drawer's hitboxes): the row's `<option>` over a list box, the node
    /// itself anywhere else. A drawer's hitbox over a list box is the `<select>`.
    pub(crate) fn event_target(&self, node: NodeId, pointer: &Pointer) -> NodeId {
        self.option_under(node, pointer.y).unwrap_or(node)
    }

    /// The fields of a mouse event for `pointer` with `buttons` held; its `detail` is the click
    /// count (see `person.rs` for the events that have none).
    fn pointer_init(pointer: &Pointer, buttons: u16) -> Vec<(&'static str, JsValue)> {
        person::fields(pointer, buttons, pointer.count.max(1))
    }

    fn fire(
        &self,
        runtime: &mut verve::Runtime,
        node: NodeId,
        class: &str,
        kind: &str,
        init: &[(&str, JsValue)],
    ) -> bool {
        let context = runtime.context();
        match bind::events::fire_at(context, node, class, kind, init, true) {
            Ok(allowed) => allowed,
            Err(error) => {
                verve::report(context, &error);
                true
            }
        }
    }

    /// The pointer moved to `pointer`'s place: see [`Document::pointer_move_on`].
    pub fn pointer_move(&self, runtime: &mut verve::Runtime, pointer: &Pointer) {
        let target = self.pointer_target(pointer);
        self.pointer_move_on(runtime, target, pointer);
    }

    /// The pointer left the document.
    pub fn pointer_leave(&self, runtime: &mut verve::Runtime) {
        self.hover_node(runtime, None, &Pointer::default());
        runtime.run_microtasks();
    }

    /// The pointer is over `node` now (or over nothing): the hover events and `:hover`, without
    /// hit testing — for a drawer that knows which node is under the pointer itself.
    pub fn hover(&self, runtime: &mut verve::Runtime, node: Option<NodeId>, pointer: &Pointer) {
        self.hover_node(runtime, node, pointer);
        runtime.run_microtasks();
    }

    /// A button pressed at `pointer`: `pointerdown` and `mousedown` at the element under it,
    /// `:active`, and — unless `mousedown` was prevented — the focus moving to it (or to what
    /// focusable thing it is in; away, for none). Answers whether nothing prevented it.
    pub fn pointer_down(&self, runtime: &mut verve::Runtime, pointer: &Pointer) -> bool {
        let target = self.pointer_target(pointer);
        self.press_down(runtime, target, pointer, true)
    }

    /// [`Document::pointer_down`] on `node`, without hit testing.
    pub fn pointer_down_on(
        &self,
        runtime: &mut verve::Runtime,
        node: NodeId,
        pointer: &Pointer,
    ) -> bool {
        self.press_down(runtime, self.event_target(node, pointer), pointer, true)
    }

    fn press_down(
        &self,
        runtime: &mut verve::Runtime,
        target: NodeId,
        pointer: &Pointer,
        placed: bool,
    ) -> bool {
        self.person(Act::Press);
        self.hover_node(runtime, Some(target), pointer);
        let held = match pointer.button {
            1 => 4,
            2 => 2,
            3 => 8,
            4 => 16,
            _ => 1,
        };
        let held = held | pointer.buttons;
        let init = person::fields(pointer, held, 0);
        let pointer_allowed = self.fire(runtime, target, "PointerEvent", "pointerdown", &init);
        let init = Self::pointer_init(pointer, held);
        let allowed =
            pointer_allowed && self.fire(runtime, target, "MouseEvent", "mousedown", &init);
        {
            let mut state = self.state.borrow_mut();
            state.set_active(Some(target));
        }
        self.view.borrow_mut().pressed = Some(target);
        if allowed && pointer.button <= 2 {
            let context = runtime.context();
            let focus = {
                let mut at = Some(target);
                let mut found = None;
                while let Some(node) = at {
                    if bind::node::read_dom(context, |dom| bind::events::is_focusable(dom, node)) {
                        found = Some(node);
                        break;
                    }
                    at = self.state.borrow().dom.parent(node);
                }
                found
            };
            if focus.is_none() {
                self.pointer_missed();
            }
            if let Err(error) = bind::events::set_focus_from(context, focus, true) {
                verve::report(context, &error);
            }
            if let Some(focus) = focus {
                let field = self
                    .state
                    .borrow()
                    .dom
                    .get(focus)
                    .is_some_and(|n| n.draft.is_some());
                if field {
                    bind::node::with_dom(runtime.context(), |dom| {
                        bind::element::ensure_draft(dom, focus)
                    });
                }
            }
        }
        // After the focus has moved: Chromium focuses before it selects.
        if allowed {
            self.drag_pressed(runtime, target, (pointer, placed));
            // The pop-up of a drop-down opens on a press `mousedown` did not prevent.
            if let Some(select) = self.dropdown_under(target).filter(|_| pointer.button == 0) {
                self.open_select(select);
            }
        }
        runtime.run_microtasks();
        allowed
    }

    /// The button let go at `pointer`: `pointerup` and `mouseup`, then what the button makes of
    /// it where it went down and came up — `click` (with its activation: a box ticked, a form
    /// submitted, a label's control pressed) and `dblclick` on the second of two for the
    /// primary button, `auxclick` for the middle, `contextmenu` for the secondary. Answers
    /// whether nothing prevented the click.
    pub fn pointer_up(&self, runtime: &mut verve::Runtime, pointer: &Pointer) -> bool {
        let target = self.pointer_target(pointer);
        self.release(runtime, target, pointer)
    }

    /// [`Document::pointer_up`] on `node`, without hit testing.
    pub fn pointer_up_on(
        &self,
        runtime: &mut verve::Runtime,
        node: NodeId,
        pointer: &Pointer,
    ) -> bool {
        self.release(runtime, self.event_target(node, pointer), pointer)
    }

    fn release(&self, runtime: &mut verve::Runtime, target: NodeId, pointer: &Pointer) -> bool {
        self.person(Act::Release);
        if let Some(dropped) = self.drag_released(runtime, target, pointer) {
            return dropped;
        }
        let none = person::fields(pointer, pointer.buttons, 0);
        self.fire(runtime, target, "PointerEvent", "pointerup", &none);
        let init = Self::pointer_init(pointer, pointer.buttons);
        self.fire(runtime, target, "MouseEvent", "mouseup", &init);
        {
            let mut state = self.state.borrow_mut();
            state.set_active(None);
        }
        self.range_changed(runtime);
        let pressed = self.view.borrow_mut().pressed.take();
        // The click goes to what both the press and the release were in.
        let clicked = match pressed {
            Some(down) => {
                let dom = &self.state.borrow().dom;
                let mut at = Some(target);
                let mut found = None;
                while let Some(node) = at {
                    if dom.contains(node, down) {
                        found = Some(node);
                        break;
                    }
                    at = dom.parent(node);
                }
                found
            }
            None => Some(target),
        };
        let mut allowed = true;
        if let Some(clicked) = clicked {
            match pointer.button {
                0 => {
                    let context = runtime.context();
                    allowed = bind::events::click(context, clicked, &init, true).unwrap_or_else(
                        |error| {
                            verve::report(context, &error);
                            true
                        },
                    );
                    if pointer.count == 2 {
                        self.fire(runtime, clicked, "MouseEvent", "dblclick", &init);
                    }
                }
                1 | 3 | 4 => {
                    allowed = self.fire(runtime, clicked, "PointerEvent", "auxclick", &init);
                }
                _ => {
                    // Chromium says `auxclick` for the secondary button too, ahead of the menu.
                    self.fire(runtime, clicked, "PointerEvent", "auxclick", &init);
                    allowed = self.fire(runtime, clicked, "PointerEvent", "contextmenu", &none);
                }
            }
        }
        runtime.run_microtasks();
        allowed
    }

    /// A press on `node` from start to end — down, up, click — as a pointer at its painted
    /// box's middle: for a drawer that hit tests itself, and for tests.
    pub fn press(&self, runtime: &mut verve::Runtime, node: NodeId) -> bool {
        let rect = self.laid().rects.get(&node).copied().unwrap_or_default();
        let pointer = Pointer {
            x: rect.x + rect.width / 2.,
            y: rect.y + rect.height / 2.,
            count: 1,
            ..Pointer::default()
        };
        self.press_down(runtime, node, &pointer, false);
        self.release(runtime, node, &pointer)
    }

    /// The wheel turned at `pointer`: `wheel` at the element under it. Answers whether nothing
    /// prevented it — whether the drawer should scroll.
    pub fn wheel(
        &self,
        runtime: &mut verve::Runtime,
        pointer: &Pointer,
        delta_x: f32,
        delta_y: f32,
    ) -> bool {
        let target = self.pointer_target(pointer);
        self.wheel_on(runtime, target, pointer, (delta_x, delta_y))
    }

    /// The element with the keyboard.
    pub fn focused(&self) -> Option<NodeId> {
        self.state.borrow().dom.focused
    }

    /// Gives `node` the focus (or takes it away), with the focus events.
    pub fn focus(&self, runtime: &mut verve::Runtime, node: Option<NodeId>) {
        let context = runtime.context();
        if let Err(error) = bind::events::set_focus_from(context, node, true) {
            verve::report(context, &error);
        }
        runtime.run_microtasks();
    }
}

/// What an embedder that extends the document builds with: its own methods on the DOM's
/// classes — su-editor's `createEl` and `setText`, say — reading and changing the same arena.
pub mod host;

#[cfg(test)]
mod tests {
    #[test]
    fn a_snapshot_crosses_threads() {
        fn send_sync<T: Send + Sync>() {}
        send_sync::<super::Snapshot>();
        send_sync::<super::Changes>();
    }
}

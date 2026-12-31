//! What the window around the document tells it and what the document asks of it besides
//! drawing: whether it is in sight or has the keyboard, where the lines of inline boxes were
//! painted, how a font the page asked for fared, and the flat tree a drawer walks.

use boa_engine::{JsValue, js_string};

use crate::bind;
use crate::dom::NodeId;
use crate::{Document, Rect, Snapshot};

/// A scroll a script asked for, for the drawer to do (and then report with
/// [`Document::set_scroll_offsets`]).
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum ScrollRequest {
    /// `scrollTo`, or `scrollTop`/`scrollLeft` set: to this offset, on the axes given. The
    /// document's root element stands for the window.
    To {
        node: NodeId,
        left: Option<f32>,
        top: Option<f32>,
    },
    /// `scrollBy`: this much further.
    By { node: NodeId, left: f32, top: f32 },
    /// `scrollTo({ behavior: 'smooth' })`, or `scrollTo` on a `scroll-behavior: smooth` box.
    SmoothTo {
        node: NodeId,
        left: Option<f32>,
        top: Option<f32>,
    },
    /// `scrollBy({ behavior: 'smooth' })`, or `scrollBy` on a `scroll-behavior: smooth` box.
    SmoothBy { node: NodeId, left: f32, top: f32 },
    /// `scrollIntoView`: whatever scrolls `node`'s box, until `node` is in sight, lined up on
    /// each axis as asked; `smooth` when `behavior` said so.
    Reveal {
        node: NodeId,
        block: Align,
        inline: Align,
        smooth: bool,
    },
}

/// Where `scrollIntoView` puts a box along an axis: `block` and `inline` of its options.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum Align {
    /// The box's start edge at the scrolling box's.
    Start,
    /// The box in the middle.
    Center,
    /// The box's end edge at the scrolling box's.
    End,
    /// The least scrolling that brings it into sight, none if it already is.
    Nearest,
}

/// The number the host knows a face by while it fetches it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(
    feature = "renderer-process",
    derive(serde::Serialize, serde::Deserialize)
)]
pub struct FontFaceId(pub(crate) u32);

/// A font a page declared, with its bytes: what [`Document::set_font_provider`]'s provider is
/// given.
#[derive(Clone, Debug)]
pub struct FontData {
    /// The family the page calls it by.
    pub family: String,
    /// What its `@font-face` rule or `FontFace` says it is for.
    pub face: FaceDescriptors,
    /// An OpenType font: a WOFF or WOFF2 file is unpacked before it gets here.
    pub bytes: std::sync::Arc<[u8]>,
}

/// What a face is for, from its descriptors: CSS's font matching picks among the faces of a
/// family by these, not by what the font file says of itself. Every range is in order, the
/// smaller end first, however the page wrote it.
#[derive(Clone, Debug, PartialEq)]
pub struct FaceDescriptors {
    /// The weights it is for.
    pub weight: [f32; 2],
    /// Its slant.
    pub slant: Slant,
    /// The widths it is for, in percent of normal.
    pub stretch: [f32; 2],
    /// The characters it draws: empty for every one.
    pub unicode_range: Vec<std::ops::RangeInclusive<u32>>,
}

impl Default for FaceDescriptors {
    fn default() -> Self {
        Self {
            weight: [400., 400.],
            slant: Slant::Normal,
            stretch: [100., 100.],
            unicode_range: Vec::new(),
        }
    }
}

impl FaceDescriptors {
    /// Whether the face draws `c`.
    pub fn covers(&self, c: char) -> bool {
        self.unicode_range.is_empty()
            || self
                .unicode_range
                .iter()
                .any(|range| range.contains(&u32::from(c)))
    }
}

/// A slant: a face's, from its `font-style` descriptor, or the one text asks for with the
/// property.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Slant {
    Normal,
    Italic,
    /// Slanted by angles in degrees, the smaller first: a face's range, or the one angle text
    /// asks for, twice.
    Oblique(f32, f32),
}

impl Slant {
    /// The slant `font-style` text names: `normal`, `italic`, `oblique` (14 degrees) or
    /// `oblique` with an angle, or with two for a face's range. Anything else is normal.
    pub fn parse(text: &str) -> Self {
        let mut words = text.split_whitespace();
        match words.next().map(str::to_ascii_lowercase).as_deref() {
            Some("italic") => Self::Italic,
            Some("oblique") => {
                let angles: Vec<f32> = words
                    .filter_map(crate::css::angle)
                    .filter(|angle| angle.is_finite())
                    .collect();
                match angles[..] {
                    [one] => Self::Oblique(one, one),
                    [a, b, ..] => Self::Oblique(a.min(b), a.max(b)),
                    [] => Self::Oblique(14., 14.),
                }
            }
            _ => Self::Normal,
        }
    }
}

/// The width a `font-stretch` keyword or percentage names, in percent of normal.
pub fn stretch_percent(word: &str) -> Option<f32> {
    Some(match word.trim().to_ascii_lowercase().as_str() {
        "ultra-condensed" => 50.,
        "extra-condensed" => 62.5,
        "condensed" => 75.,
        "semi-condensed" => 87.5,
        "normal" => 100.,
        "semi-expanded" => 112.5,
        "expanded" => 125.,
        "extra-expanded" => 150.,
        "ultra-expanded" => 200.,
        other => other
            .strip_suffix('%')?
            .trim()
            .parse()
            .ok()
            .filter(|percent: &f32| percent.is_finite() && *percent > 0.)?,
    })
}

/// Takes the bytes of a declared font and answers whether the page's text can use them.
pub type FontProvider = Box<dyn Fn(FontData) -> bool>;

pub(crate) type FontHook = std::rc::Rc<dyn Fn(FontData) -> bool>;

/// How the host's fetch of a face ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FontOutcome {
    /// The font was fetched and is usable.
    Loaded,
    /// It could not be fetched or parsed.
    Failed,
}

impl Document {
    /// Where the lines of inline boxes were painted, each box's border boxes one per line, in
    /// viewport coordinates: what `getClientRects` answers, replacing what was reported before.
    /// A box not reported has the one rectangle of [`Document::set_layout`].
    pub fn set_fragments(&self, fragments: impl IntoIterator<Item = (NodeId, Vec<Rect>)>) {
        let mut state = self.state.borrow_mut();
        state.fragments.clear();
        state.fragments.extend(fragments);
    }

    /// Makes `provider` the one that takes the bytes of every font the page declares (`new
    /// FontFace(family, buffer)`, and the body of a `url()` face fetched for `load()`): the face
    /// is `loaded` when it answers `true` and `error` when it answers `false`. A layout that
    /// uses a font is laid out again after it. Without one every face with bytes loads.
    pub fn set_font_provider(&self, provider: Option<FontProvider>) {
        self.state.borrow_mut().font_hook =
            provider.map(|provider| std::rc::Rc::from(provider) as FontHook);
    }

    /// Makes `provider` the one that measures the fonts `ex`, `ch`, `cap` and `ic` are written
    /// against. Without one they are what the spec assumes of a font that does not say:
    /// half an em, and an em for `ic`.
    pub fn set_font_unit_provider(&self, provider: Option<crate::css::FontUnitProvider>) {
        let mut state = self.state.borrow_mut();
        let used = state.font_table.forget();
        state.font_table = std::rc::Rc::new(crate::css::FontTable::new(provider));
        if used {
            state.sheets_changed();
        } else {
            state.styler = None;
        }
    }

    /// The two ends of the first range of the window's selection: what a drawer paints as
    /// selected. `None` when nothing is selected.
    pub fn selection_boundaries(
        &self,
        runtime: &mut verve::Runtime,
    ) -> Option<(crate::Boundary, crate::Boundary)> {
        bind::range::selection_bounds(runtime.context())
    }

    /// 选中两个位置之间的内容，页面会收到与拖选相同的 `selectionchange`。
    pub fn select_between(
        &self,
        runtime: &mut verve::Runtime,
        anchor: crate::Boundary,
        focus: crate::Boundary,
    ) {
        bind::node::with_dom(runtime.context(), |dom| dom.select_between(anchor, focus));
    }

    /// How many ranges the document holds: the selection's, and one for each `Range` object not
    /// yet collected.
    pub fn live_ranges(&self) -> usize {
        let mut state = self.state.borrow_mut();
        state.dom.ranges.count()
    }

    /// A face the host was asked for was fetched: these are its bytes. The provider
    /// ([`Document::set_font_provider`]) decides whether it loaded.
    pub fn settle_font_bytes(
        &self,
        runtime: &mut verve::Runtime,
        face: FontFaceId,
        bytes: Vec<u8>,
    ) {
        let context = runtime.context();
        if let Err(error) = bind::fonts::deliver_face(context, face, bytes.into()) {
            verve::report(context, &error);
        }
        runtime.run_microtasks();
    }

    /// A font the host was asked for ([`crate::Request::LoadFont`]) was fetched, or failed: the
    /// face's `status` and `loaded`, and the events and `ready` of `document.fonts`, follow.
    pub fn settle_font(
        &self,
        runtime: &mut verve::Runtime,
        face: FontFaceId,
        outcome: FontOutcome,
    ) {
        let context = runtime.context();
        if let Err(error) = bind::fonts::settle_face(context, face, outcome) {
            verve::report(context, &error);
        }
        runtime.run_microtasks();
    }

    /// The embedder answered a permission question ([`crate::PermissionBackend::ask`] said it
    /// would later): whatever the page asked is settled.
    pub fn settle_permission(&self, runtime: &mut verve::Runtime, ask: u64, granted: bool) {
        let context = runtime.context();
        if let Err(error) = bind::permissions::settle(context, ask, granted) {
            verve::report(context, &error);
        }
        runtime.run_microtasks();
    }

    /// Whether the window is out of sight (`document.hidden`): such a page runs no frames.
    pub fn is_hidden(&self) -> bool {
        self.state.borrow().hidden
    }

    /// Whether the window is out of sight: `document.hidden` and `visibilityState`, and
    /// `visibilitychange` when that moves.
    pub fn set_visibility(&self, runtime: &mut verve::Runtime, hidden: bool) {
        if std::mem::replace(&mut self.state.borrow_mut().hidden, hidden) == hidden {
            return;
        }
        let context = runtime.context();
        let document = self.state.borrow().dom.document;
        let target = bind::node::wrap(context, document);
        if let Err(error) = bind::events::fire(context, &target, "Event", "visibilitychange", &[]) {
            verve::report(context, &error);
        }
        // What asked for frames while it was hidden — a callback, or an animation that went on
        // moving on the page's clock — gets them again now.
        if !hidden && self.wants_frame() {
            bind::window::schedule_frame(context);
        }
        runtime.run_microtasks();
    }

    /// Dispatches a page lifecycle event without changing visibility. Frames removed by an
    /// earlier listener are skipped; newly created frames participate in later transitions.
    pub fn dispatch_freeze_event(&self, runtime: &mut verve::Runtime, frozen: bool) {
        let context = runtime.context();
        let documents = {
            let state = self.state.borrow();
            let mut documents = vec![(verve::MAIN_WORLD, state.dom.document)];
            documents.extend(verve::live_worlds(context).into_iter().filter_map(|world| {
                let document = state.load.frames.document_of_world(world)?;
                let iframe = state.dom.iframe_host(document)?;
                state
                    .dom
                    .is_connected_iframe(iframe)
                    .then_some((world, document))
            }));
            documents
        };
        let kind = if frozen { "freeze" } else { "resume" };
        let init = [
            ("bubbles", JsValue::from(false)),
            ("cancelable", JsValue::from(false)),
            ("composed", JsValue::from(false)),
        ];
        for (world, document) in documents {
            if world != verve::MAIN_WORLD {
                let state = self.state.borrow();
                if state.load.frames.document_of_world(world) != Some(document)
                    || !state
                        .dom
                        .iframe_host(document)
                        .is_some_and(|iframe| state.dom.is_connected_iframe(iframe))
                {
                    continue;
                }
            }
            let Some(realm) = verve::world_realm(context, world) else {
                continue;
            };
            verve::in_realm(context, &realm, |context| {
                if let Err(error) =
                    bind::events::fire_at(context, document, "Event", kind, &init, true)
                {
                    verve::report(context, &error);
                }
            });
        }
        runtime.run_microtasks();
    }

    /// Dispatches a trusted `StorageEvent` (`storage`) on `window` for every connected document
    /// (main document and connected same-origin iframes) whose origin matches `origin`.
    pub fn dispatch_storage_event(
        &self,
        runtime: &mut verve::Runtime,
        origin: &verve::origin::OriginValue,
        delta: &crate::StorageDelta,
        url: &str,
    ) {
        if origin.is_opaque() {
            return;
        }
        let context = runtime.context();
        let documents = {
            let state = self.state.borrow();
            let mut documents = vec![(verve::MAIN_WORLD, state.dom.document)];
            documents.extend(verve::live_worlds(context).into_iter().filter_map(|world| {
                let document = state.load.frames.document_of_world(world)?;
                let iframe = state.dom.iframe_host(document)?;
                state
                    .dom
                    .is_connected_iframe(iframe)
                    .then_some((world, document))
            }));
            documents
        };
        for (world, document) in documents {
            let matches_origin = {
                let mut state = self.state.borrow_mut();
                let alive = world == verve::MAIN_WORLD
                    || (state.load.frames.document_of_world(world) == Some(document)
                        && state
                            .dom
                            .iframe_host(document)
                            .is_some_and(|iframe| state.dom.is_connected_iframe(iframe)));
                alive && state.document_origin_value(document).is_same_origin(origin)
            };
            if !matches_origin {
                continue;
            }
            let Some(realm) = verve::world_realm(context, world) else {
                continue;
            };
            verve::in_realm(context, &realm, |cx| {
                let global = cx.global_object();
                let storage_area = global
                    .get(boa_engine::js_string!("localStorage"), cx)
                    .unwrap_or_else(|_| JsValue::null());
                let key = delta
                    .key
                    .as_deref()
                    .map_or_else(JsValue::null, verve::native::js_text);
                let old_value = delta
                    .old_value
                    .as_deref()
                    .map_or_else(JsValue::null, verve::native::js_text);
                let new_value = delta
                    .new_value
                    .as_deref()
                    .map_or_else(JsValue::null, verve::native::js_text);
                let init = [
                    ("key", key),
                    ("oldValue", old_value),
                    ("newValue", new_value),
                    ("url", verve::native::js_text(url)),
                    ("storageArea", storage_area),
                ];
                let target: JsValue = global.into();
                if let Err(error) =
                    bind::events::fire_event(cx, &target, "StorageEvent", "storage", &init, true)
                {
                    verve::report(cx, &error);
                }
            });
        }
        runtime.run_microtasks();
    }

    /// Installs or clears the cross-process `window.open` / `window.opener` bridge.
    pub fn set_window_bridge(&self, bridge: Option<std::sync::Arc<dyn crate::RemoteWindowBridge>>) {
        bind::remote_window::set_window_bridge(&self.state, bridge);
    }

    /// Binds `window.opener` on the top-level document to a remote window handle (or clears it).
    pub fn set_opener_window(&self, runtime: &mut verve::Runtime, opener_id: Option<u64>) {
        bind::remote_window::set_opener(runtime.context(), opener_id);
        runtime.run_microtasks();
    }

    /// Delivers a host-forwarded cross-process `postMessage` to the top-level window.
    pub fn dispatch_remote_window_message(
        &self,
        runtime: &mut verve::Runtime,
        source_id: u64,
        source_origin: &verve::origin::OriginValue,
        target_origin: Option<&str>,
        payload: &[u8],
    ) {
        bind::remote_window::dispatch_remote_message(
            runtime.context(),
            source_id,
            source_origin,
            target_origin,
            payload,
        );
        runtime.run_microtasks();
    }

    /// Marks remote window `id` as closed so `proxy.closed` immediately returns `true`.
    pub fn mark_remote_window_closed(&self, id: u64) {
        self.state.borrow_mut().closed_remote_windows.insert(id);
    }

    /// Installs or clears the out-of-process cross-origin `<iframe>` (OOPIF) host bridge.
    pub fn set_remote_frame_bridge(
        &self,
        bridge: Option<std::sync::Arc<dyn crate::RemoteFrameBridge>>,
    ) {
        self.state.borrow_mut().frame_bridge = bridge;
    }

    /// Delivers a host-forwarded cross-process frame `postMessage` to this document's window,
    /// binding `event.source` to the matching `WindowProxy`.
    pub fn dispatch_remote_frame_message(
        &self,
        runtime: &mut verve::Runtime,
        source: crate::RemoteFrameSource,
        source_origin: &verve::origin::OriginValue,
        target_origin: Option<&str>,
        payload: &[u8],
    ) {
        bind::remote_window::dispatch_remote_frame_message(
            runtime.context(),
            source,
            source_origin,
            target_origin,
            payload,
        );
        runtime.run_microtasks();
    }

    /// Fires the `load` event on a connected remote `<iframe>` element after the host reports that
    /// the OOPIF document finished loading.
    pub fn notify_remote_frame_loaded(
        &self,
        runtime: &mut verve::Runtime,
        owner_node: crate::NodeId,
    ) {
        let live = {
            let state = self.state.borrow();
            state.dom.is_connected_iframe(owner_node) && state.dom.is_remote_iframe(owner_node)
        };
        if live {
            crate::load::frames::fire_load(runtime.context(), owner_node);
            runtime.run_microtasks();
        }
    }

    /// Marks remote ancestor/sibling frame `token` as closed so `proxy.closed` returns `true`.
    pub fn mark_remote_frame_closed(&self, token: crate::FrameToken) {
        self.state.borrow_mut().closed_remote_frames.insert(token);
    }

    /// The window is about to close: `beforeunload` is dispatched at it. Answers whether the page
    /// let it go ahead — a handler that called `preventDefault()` or set `returnValue` to text
    /// kept it.
    pub fn before_unload(&self, runtime: &mut verve::Runtime) -> bool {
        let context = runtime.context();
        let window: JsValue = context.global_object().into();
        let fired = bind::events::fire_event(
            context,
            &window,
            "BeforeUnloadEvent",
            "beforeunload",
            &[],
            false,
        );
        let proceed = match fired {
            Ok((allowed, event)) => {
                let value = event
                    .get(js_string!("returnValue"), context)
                    .unwrap_or_default();
                allowed && value.as_string().is_none_or(|text| text.is_empty())
            }
            Err(error) => {
                verve::report(context, &error);
                true
            }
        };
        runtime.run_microtasks();
        proceed
    }

    /// The window closes: `pagehide`, the document going hidden, then `unload`.
    pub fn unload(&self, runtime: &mut verve::Runtime) {
        let persisted = [("persisted", JsValue::from(false))];
        self.fire_at_window(runtime, "PageTransitionEvent", "pagehide", &persisted);
        self.set_visibility(runtime, true);
        self.fire_at_window(runtime, "Event", "unload", &[]);
        runtime.run_microtasks();
    }

    fn fire_at_window(
        &self,
        runtime: &mut verve::Runtime,
        class: &str,
        kind: &str,
        init: &[(&str, JsValue)],
    ) {
        let context = runtime.context();
        let window: JsValue = context.global_object().into();
        if let Err(error) = bind::events::fire(context, &window, class, kind, init) {
            verve::report(context, &error);
        }
    }

    /// Whether the window has the keyboard: `document.hasFocus()`, and `focus` or `blur` at the
    /// window when that moves.
    pub fn set_window_focus(&self, runtime: &mut verve::Runtime, focused: bool) {
        if std::mem::replace(&mut self.state.borrow_mut().window_focused, focused) == focused {
            return;
        }
        let context = runtime.context();
        let window: JsValue = context.global_object().into();
        let kind = if focused { "focus" } else { "blur" };
        if let Err(error) = bind::events::fire(context, &window, "FocusEvent", kind, &[]) {
            verve::report(context, &error);
        }
        runtime.run_microtasks();
    }
}

impl Snapshot {
    /// The children a box is drawn with: see [`crate::dom::Dom::flat_children`]. A drawer that
    /// walks the document to paint it walks these, not `children`, or shadow trees are never
    /// drawn.
    pub fn flat_children(&self, node: NodeId) -> Vec<NodeId> {
        self.dom.flat_children(node)
    }

    /// The parent in the flat tree: see [`crate::dom::Dom::flat_parent`].
    pub fn flat_parent(&self, node: NodeId) -> Option<NodeId> {
        self.dom.flat_parent(node)
    }
}

//! Everything a document's canvases keep: the pixels, the gradients and patterns, the paths of
//! `Path2D`, the bitmaps, and the fonts text is drawn with.
//!
//! The JavaScript objects (`CanvasRenderingContext2D`, `CanvasGradient`, `Path2D`…) hold only the
//! number their thing is stored under, so the state stays on the renderer's side of the realm.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use boa_engine::object::WeakJsObject;
use boa_engine::{Context, JsError, JsObject, JsResult, JsValue};
use tiny_skia::{PathBuilder, Pixmap};
use verve::native::type_error;

use crate::bind::node::wrap;
use crate::bind::{Kind, handle_of, native_instance};
use crate::canvas::CanvasFrame;
use crate::canvas::context2d::{Canvas2d, CanvasOwner, Scene};
use crate::canvas::fonts::FontStack;
use crate::canvas::paint::{GradientSpec, PatternSpec};
use crate::dom::NodeId;
use crate::state::{State, shared};

/// The number a canvas, gradient, pattern, path or bitmap is stored under.
pub type CanvasId = u32;

/// The rendering context mode locked to a canvas on its first successful `getContext()` call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContextMode {
    TwoD,
    BitmapRenderer,
    #[cfg(feature = "gpu")]
    WebGpu,
    #[cfg(feature = "gpu")]
    WebGl,
    #[cfg(feature = "gpu")]
    WebGl2,
}

/// A document's canvas state.
#[derive(Default)]
pub struct CanvasStore {
    pub canvases: HashMap<CanvasId, Canvas2d>,
    /// The locked context mode of each canvas that has handed out a rendering context.
    pub modes: HashMap<CanvasId, ContextMode>,
    /// The owner (DOM element or OffscreenCanvas) of each canvas id, across 2D and GPU contexts.
    pub owners: HashMap<CanvasId, CanvasOwner>,
    /// WebGPU and WebGL 1/2 contexts and offscreen surfaces when the `gpu` feature is enabled.
    #[cfg(feature = "gpu")]
    pub gpu: crate::canvas::gpu_store::GpuStore,
    pub gradients: HashMap<CanvasId, GradientSpec>,
    pub patterns: HashMap<CanvasId, PatternSpec>,
    /// `Path2D`'s paths.
    pub paths: HashMap<CanvasId, PathBuilder>,
    /// `ImageBitmap`'s pixels.
    pub bitmaps: HashMap<CanvasId, Arc<Pixmap>>,
    /// The canvas each `<canvas>` element draws into, once it has a context.
    pub elements: HashMap<NodeId, CanvasId>,
    /// The script object last handed out for each number and class — a context, a gradient, a pattern, an
    /// `OffscreenCanvas` — so asking again answers the same one while a script holds it.
    objects: HashMap<(CanvasId, &'static str), WeakJsObject>,
    /// The renderer's own font stack, discovered when canvas text is first measured or drawn.
    pub fonts: Option<FontStack>,
    /// Whether the console was told a `<video>` is no image source.
    pub warned_video: bool,
    bitmaps_accounted: usize,
    next: CanvasId,
}

impl Drop for CanvasStore {
    fn drop(&mut self) {
        if self.bitmaps_accounted > 0 {
            boa_heap::record_external_free(self.bitmaps_accounted);
            self.bitmaps_accounted = 0;
        }
    }
}

impl CanvasStore {
    fn sync_bitmap_bytes(&mut self) {
        let now: usize = self
            .bitmaps
            .values()
            .fold(0usize, |acc, p| acc.saturating_add(p.data().len()));
        if now > self.bitmaps_accounted {
            boa_heap::record_external_alloc(now - self.bitmaps_accounted);
        } else if now < self.bitmaps_accounted {
            boa_heap::record_external_free(self.bitmaps_accounted - now);
        }
        self.bitmaps_accounted = now;
    }
    pub(crate) fn allocate(&mut self) -> CanvasId {
        self.next += 1;
        self.next
    }

    pub fn add_canvas(&mut self, canvas: Canvas2d) -> CanvasId {
        let id = self.allocate();
        self.owners.insert(id, canvas.owner);
        self.canvases.insert(id, canvas);
        id
    }

    /// The owner of `id`, whether 2D or GPU-backed.
    pub fn owner_of(&self, id: CanvasId) -> Option<CanvasOwner> {
        self.owners
            .get(&id)
            .copied()
            .or_else(|| self.canvases.get(&id).map(|canvas| canvas.owner))
    }

    /// Current pixel dimensions of canvas `id`, whether 2D or GPU-backed.
    pub fn canvas_size(&self, id: CanvasId) -> Option<(u32, u32)> {
        if let Some(canvas) = self.canvases.get(&id) {
            return Some((canvas.width, canvas.height));
        }
        #[cfg(feature = "gpu")]
        if let Some(entry) = self.gpu.entries.get(&id) {
            return Some((entry.width, entry.height));
        }
        None
    }

    /// Resizes one side of canvas `id`, dispatching to 2D or GPU backing as appropriate.
    pub fn resize_canvas_side(&mut self, id: CanvasId, axis: crate::canvas::Axis, value: u32) {
        if let Some(canvas) = self.canvases.get_mut(&id) {
            canvas.resize_side(axis, value);
        }
        #[cfg(feature = "gpu")]
        if let Some(entry) = self.gpu.entries.get(&id) {
            let (width, height) = match axis {
                crate::canvas::Axis::Width => (value, entry.height),
                crate::canvas::Axis::Height => (entry.width, value),
            };
            self.gpu.resize(id, width, height);
        }
    }

    /// Exports the current premultiplied pixels of canvas `id` and its taint flag.
    pub fn export_canvas(&mut self, id: CanvasId) -> Option<(Option<Pixmap>, bool)> {
        #[cfg(feature = "gpu")]
        if let Some(exported) = self.gpu.export_pixmap(id) {
            return Some(exported);
        }
        let canvas = self.canvases.get(&id)?;
        Some((canvas.pixmap.clone(), canvas.tainted))
    }

    pub fn add_gradient(&mut self, gradient: GradientSpec) -> CanvasId {
        let id = self.allocate();
        self.gradients.insert(id, gradient);
        id
    }

    pub fn add_pattern(&mut self, pattern: PatternSpec) -> CanvasId {
        let id = self.allocate();
        self.patterns.insert(id, pattern);
        id
    }

    pub fn add_path(&mut self, path: PathBuilder) -> CanvasId {
        let id = self.allocate();
        self.paths.insert(id, path);
        id
    }

    pub fn add_bitmap(&mut self, pixmap: Arc<Pixmap>) -> CanvasId {
        let id = self.allocate();
        self.bitmaps.insert(id, pixmap);
        self.sync_bitmap_bytes();
        id
    }

    pub fn remove_bitmap(&mut self, id: CanvasId) -> Option<Arc<Pixmap>> {
        let removed = self.bitmaps.remove(&id);
        if removed.is_some() {
            self.sync_bitmap_bytes();
        }
        removed
    }

    /// A copy of the path a command means: the `Path2D` given, or else the canvas's current one.
    pub fn path_of(&self, path: Option<CanvasId>, canvas: CanvasId) -> Option<PathBuilder> {
        match path {
            Some(id) => self.paths.get(&id).cloned(),
            None => self.canvases.get(&canvas).map(|canvas| canvas.path.clone()),
        }
    }

    /// One canvas with the stores a paint reads.
    pub fn scene(&mut self, id: CanvasId) -> Option<Scene<'_>> {
        let CanvasStore {
            canvases,
            gradients,
            patterns,
            fonts,
            ..
        } = self;
        let canvas = canvases.get_mut(&id)?;
        // System fonts stay cold for pure geometry/image draws (`fillRect`, `drawImage`);
        // `Scene::draw_text` and `Scene::measure` call `fonts.warm()` on first text use.
        let fonts = fonts.get_or_insert_with(FontStack::system);
        Some(Scene {
            canvas,
            gradients,
            patterns,
            fonts,
        })
    }

    /// Drops what the nodes in `gone` drew into.
    pub fn forget_elements(&mut self, gone: &HashSet<NodeId>) {
        let dropped: Vec<CanvasId> = self
            .elements
            .iter()
            .filter(|(node, _)| gone.contains(node))
            .map(|(_, id)| *id)
            .collect();
        self.elements.retain(|node, _| !gone.contains(node));
        for id in dropped {
            self.canvases.remove(&id);
            self.modes.remove(&id);
            self.owners.remove(&id);
            #[cfg(feature = "gpu")]
            self.gpu.forget(id);
        }
        self.canvases.retain(|_, canvas| match canvas.owner {
            CanvasOwner::Element(node) => !gone.contains(&node),
            CanvasOwner::Offscreen => true,
        });
        self.objects.retain(|_, object| object.upgrade().is_some());
    }

    /// Registers a weak JS handle for `id` so [`prune_dead`](Self::prune_dead) keeps the backing
    /// store entry alive while script references it.
    pub fn track_object(&mut self, id: CanvasId, class: &'static str, object: &JsObject) {
        self.objects.insert((id, class), object.downgrade());
    }

    /// Reclaims unreachable offscreen canvases and transient canvas objects (gradients, patterns,
    /// `Path2D`, `ImageBitmap`) once no live JS object or live canvas draw state references them.
    pub fn prune_dead(&mut self) {
        self.objects.retain(|_, object| object.upgrade().is_some());
        let live_ids: HashSet<CanvasId> = self.objects.keys().map(|(id, _)| *id).collect();

        let dead_offscreen: Vec<CanvasId> = self
            .owners
            .iter()
            .filter(|(id, owner)| **owner == CanvasOwner::Offscreen && !live_ids.contains(id))
            .map(|(id, _)| *id)
            .collect();
        for id in dead_offscreen {
            self.canvases.remove(&id);
            self.modes.remove(&id);
            self.owners.remove(&id);
            #[cfg(feature = "gpu")]
            self.gpu.forget(id);
        }
        self.canvases
            .retain(|id, canvas| canvas.owner != CanvasOwner::Offscreen || live_ids.contains(id));

        let mut used_gradients = HashSet::new();
        let mut used_patterns = HashSet::new();
        for canvas in self.canvases.values() {
            canvas.referenced_paints(&mut used_gradients, &mut used_patterns);
        }
        self.gradients
            .retain(|id, _| live_ids.contains(id) || used_gradients.contains(id));
        self.patterns
            .retain(|id, _| live_ids.contains(id) || used_patterns.contains(id));
        self.paths.retain(|id, _| live_ids.contains(id));
        self.bitmaps.retain(|id, _| live_ids.contains(id));
        self.sync_bitmap_bytes();
    }
}

/// The script object for `id`: the one handed out before while a script still holds it, else a
/// new `class` object.
pub fn canvas_object(
    context: &mut Context,
    id: CanvasId,
    (kind, class): (Kind, &'static str),
) -> JsObject {
    let state = shared(context);
    let known = state
        .borrow()
        .canvas
        .objects
        .get(&(id, class))
        .and_then(WeakJsObject::upgrade);
    if let Some(known) = known {
        return known;
    }
    let object = native_instance(context, class, kind, id);
    state
        .borrow_mut()
        .canvas
        .objects
        .insert((id, class), object.downgrade());
    object
}

/// `context.canvas`: the element a context draws into, or the `OffscreenCanvas`.
pub fn owner_of_context(this: &JsValue, context: &mut Context) -> JsResult<JsValue> {
    let id = handle_of(this, Kind::Context2d)
        .or_else(|| handle_of(this, Kind::BitmapRenderer))
        .ok_or_else(|| illegal_invocation("CanvasRenderingContext2D"))?;
    owner_value_of(id, context)
}

/// Resolves the `HTMLCanvasElement` or `OffscreenCanvas` owning canvas `id`.
pub fn owner_value_of(id: CanvasId, context: &mut Context) -> JsResult<JsValue> {
    let owner = shared(context).borrow().canvas.owner_of(id);
    Ok(match owner {
        Some(CanvasOwner::Element(node)) => wrap(context, node),
        Some(CanvasOwner::Offscreen) => {
            canvas_object(context, id, (Kind::Offscreen, "OffscreenCanvas")).into()
        }
        None => JsValue::null(),
    })
}

/// The number behind the `kind` object a method was called on, or the `TypeError` a browser
/// throws for a method called on anything else.
pub fn this_handle(this: &JsValue, kind: Kind, class: &str) -> JsResult<CanvasId> {
    handle_of(this, kind).ok_or_else(|| illegal_invocation(class))
}

/// The `TypeError` for a method called on something that is not a `class`.
pub fn illegal_invocation(class: &str) -> JsError {
    type_error(format!("Illegal invocation: not a {class}"))
}

/// Runs `look` on the canvas behind the `kind` object `this`; `None` when it has none.
pub fn read_canvas<R>(
    this: &JsValue,
    context: &Context,
    (kind, class): (Kind, &str),
    look: impl FnOnce(&Canvas2d) -> R,
) -> JsResult<Option<R>> {
    let id = this_handle(this, kind, class)?;
    let state = shared(context);
    let state = state.borrow();
    Ok(state.canvas.canvases.get(&id).map(look))
}

/// Every connected canvas whose pixels moved since the last frame: the nodes the drawer must
/// repaint. Disconnected `<canvas>` elements drop any stale committed `CanvasFrame` so offscreen
/// scratch canvases never duplicate pixel buffers.
pub fn commit(state: &mut State) -> Vec<NodeId> {
    let dom = &state.dom;
    #[cfg_attr(not(feature = "gpu"), allow(unused_mut))]
    let mut nodes: Vec<NodeId> = state
        .canvas
        .canvases
        .values_mut()
        .filter_map(|canvas| match canvas.owner {
            CanvasOwner::Element(node) if dom.is_connected(node) => canvas.commit(),
            CanvasOwner::Element(_) => {
                canvas.drop_frame();
                None
            }
            CanvasOwner::Offscreen => {
                canvas.dirty = false;
                None
            }
        })
        .collect();
    #[cfg(feature = "gpu")]
    nodes.extend(state.canvas.gpu.commit(|node| dom.is_connected(node)));
    nodes
}

/// The frames the drawer paints, by the `<canvas>` they belong to.
pub fn snapshot_canvases(state: &State) -> HashMap<NodeId, CanvasFrame> {
    let attached = |node: &NodeId| state.dom.is_connected(*node);
    #[cfg_attr(not(feature = "gpu"), allow(unused_mut))]
    let mut frames: HashMap<NodeId, CanvasFrame> = state
        .canvas
        .canvases
        .values()
        .filter_map(|canvas| match canvas.owner {
            CanvasOwner::Element(node) if attached(&node) => {
                canvas.frame.clone().map(|frame| (node, frame))
            }
            _ => None,
        })
        .collect();
    #[cfg(feature = "gpu")]
    state.canvas.gpu.snapshot_into(attached, &mut frames);
    frames
}

/// Tells the console once that a `<video>` is no canvas image source: a page that draws one
/// every frame should not fill it.
pub fn warn_video_once(state: &mut State, context: &mut Context) {
    if !std::mem::replace(&mut state.canvas.warned_video, true) {
        let message = "a <video> is not a canvas image source in Verve".to_owned();
        verve::console_line(context, verve::Level::Warn, message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canvas::context2d::Op;
    use crate::canvas::path::rectangle;
    use tiny_skia::FillRule;

    #[test]
    fn geometry_paint_keeps_fonts_cold_until_text_is_used() {
        let mut store = CanvasStore::default();
        let id = store.add_canvas(Canvas2d::new(CanvasOwner::Offscreen, 6, 1, true));
        {
            let mut scene = store.scene(id).expect("canvas scene");
            let source = scene.canvas.draw.paint_for(Op::Fill(FillRule::Winding));
            scene.paint(
                &rectangle([0., 0., 6., 1.]),
                Op::Fill(FillRule::Winding),
                &source,
            );
            assert!(
                !scene.fonts.is_warm(),
                "fillRect must not scan system fonts"
            );
        }
        {
            let mut scene = store.scene(id).expect("canvas scene");
            let _ = scene.measure("hello");
            assert!(scene.fonts.is_warm(), "measureText must warm system fonts");
        }
    }
}

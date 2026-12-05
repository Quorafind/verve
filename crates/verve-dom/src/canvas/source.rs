//! The images `drawImage`, `createPattern` and `createImageBitmap` take: an `<img>`, a
//! `<canvas>`, an `ImageBitmap` or an `OffscreenCanvas`.

use std::sync::Arc;

use boa_engine::{Context, JsResult, JsValue};
use tiny_skia::Pixmap;

use crate::bind::{Kind, handle_of, node_id};
use crate::canvas::store::{CanvasId, CanvasStore, warn_video_once};
use crate::dom::NodeId;
use crate::state::{State, shared};

/// An image to draw, and whether drawing it taints the canvas.
pub struct Source {
    pub pixmap: Arc<Pixmap>,
    pub tainted: bool,
}

/// The pixels behind a source — or none, which is what a `<video>` or an image that has not
/// loaded answers.
pub fn source_pixmap(value: &JsValue, context: &mut Context) -> JsResult<Option<Source>> {
    let state = shared(context);
    let mut state = state.borrow_mut();
    if let Some(id) = handle_of(value, Kind::Bitmap) {
        let pixmap = state.canvas.bitmaps.get(&id).cloned();
        return Ok(pixmap.map(|pixmap| Source {
            pixmap,
            tainted: false,
        }));
    }
    if let Some(id) = handle_of(value, Kind::Offscreen) {
        return Ok(copy_canvas_id(&mut state.canvas, id));
    }
    let Some(node) = node_id(value) else {
        return Ok(None);
    };
    let tag = state.dom.get(node).and_then(|node| node.tag());
    Ok(match tag {
        Some("canvas") => state
            .canvas
            .elements
            .get(&node)
            .copied()
            .and_then(|id| copy_canvas_id(&mut state.canvas, id)),
        Some("img") => image_source(&mut state, node),
        Some("video" | "audio") => {
            warn_video_once(&mut state, context);
            None
        }
        _ => None,
    })
}

/// A copy of the canvas's pixels, so drawing it into itself reads what it was.
fn copy_canvas_id(store: &mut CanvasStore, id: CanvasId) -> Option<Source> {
    let (pixmap, tainted) = store.export_canvas(id)?;
    Some(Source {
        pixmap: Arc::new(pixmap?),
        tainted,
    })
}

fn image_source(state: &mut State, node: NodeId) -> Option<Source> {
    let url = state.images.nodes.get(&node)?.url.clone()?;
    state.images.natural(&url)?;
    // An image of another origin taints the canvas, unless this element asked for it with
    // `crossorigin` and the server allowed it: the same bytes drawn from an element without
    // the attribute still taint.
    let allowed =
        state.images.cors.contains(&url) && state.dom.get_attr(node, "crossorigin").is_some();
    let tainted = state.images.is_tainted(&url) && !allowed;
    let pixmap = state.images.pixmap(&url)?;
    Some(Source { pixmap, tainted })
}

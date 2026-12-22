//! Unified per-document GPU canvas state hosted by `CanvasStore` when the `gpu` feature is on.
//!
//! Tracks WebGPU and WebGL 1/2 canvas bindings by `CanvasId`, handling resize, per-frame readback
//! commit into `CanvasFrame`, synchronous pixmap export (`toDataURL` / `drawImage`), and cleanup
//! when `<canvas>` elements leave the document.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use boa_engine::JsObject;
use tiny_skia::Pixmap;
use verve_gpu::webgl::{WebGlContext, state::WebGlAttributes};
use verve_gpu::webgpu::{BufferId, WebGpuEngine};

use crate::canvas::CanvasFrame;
use crate::canvas::context2d::CanvasOwner;
use crate::canvas::image::pixmap_of;
use crate::canvas::store::CanvasId;
use crate::dom::NodeId;

/// Committed offscreen frame metadata owned by a GPU-backed `<canvas>`.
pub struct GpuCanvasEntry {
    pub owner: CanvasOwner,
    pub width: u32,
    pub height: u32,
    pub generation: u64,
    pub frame: Option<CanvasFrame>,
    pub tainted: bool,
}

impl GpuCanvasEntry {
    pub fn new(owner: CanvasOwner, width: u32, height: u32) -> Self {
        Self {
            owner,
            width,
            height,
            generation: 0,
            frame: None,
            tainted: false,
        }
    }

    /// Publishes fresh premultiplied RGBA8 pixels as the canvas's next committed frame.
    pub fn publish_pixels(&mut self, width: u32, height: u32, pixels: Vec<u8>) -> Option<NodeId> {
        self.width = width;
        self.height = height;
        self.generation += 1;
        self.frame = Some(CanvasFrame {
            width,
            height,
            generation: self.generation,
            pixels: Arc::from(pixels),
        });
        match self.owner {
            CanvasOwner::Element(node) => Some(node),
            CanvasOwner::Offscreen => None,
        }
    }

    /// Exports the latest committed pixels (or a blank surface of the current size) as a `Pixmap`.
    pub fn to_pixmap(&self) -> Option<Pixmap> {
        if let Some(frame) = &self.frame {
            return pixmap_of(frame.width, frame.height, frame.pixels.to_vec());
        }
        Pixmap::new(self.width, self.height)
    }
}

/// Metadata stored behind a `WebGLUniformLocation` handle: `(canvas_id, program_id, uniform_index)`.
#[derive(Clone, Copy, Debug)]
pub struct UniformLocRecord {
    pub canvas_id: CanvasId,
    pub program_id: u32,
    pub index: usize,
}

/// Per-document container for GPU canvas entries, WebGPU engine, and WebGL 1/2 contexts.
#[derive(Default)]
pub struct GpuStore {
    pub entries: HashMap<CanvasId, GpuCanvasEntry>,
    pub webgpu: WebGpuEngine,
    /// Active JS `ArrayBuffer` ranges handed out by `GPUBuffer.getMappedRange()`.
    pub mapped_ranges: HashMap<BufferId, Vec<(u64, JsObject)>>,
    /// WebGL 1/2 rendering contexts indexed by `CanvasId`.
    pub webgl: HashMap<CanvasId, WebGlContext>,
    /// Lookup table for `WebGLUniformLocation` handles.
    pub uniform_locs: HashMap<u32, UniformLocRecord>,
    next_loc_id: u32,
}

impl GpuStore {
    /// Registers a new WebGPU canvas entry under `id`.
    pub fn register_webgpu(&mut self, id: CanvasId, owner: CanvasOwner, width: u32, height: u32) {
        self.entries
            .insert(id, GpuCanvasEntry::new(owner, width, height));
        self.webgpu.register_canvas(id, width, height);
    }

    /// Registers a new WebGL 1 or WebGL 2 context under `id`.
    pub fn register_webgl(
        &mut self,
        id: CanvasId,
        owner: CanvasOwner,
        width: u32,
        height: u32,
        is_webgl2: bool,
        attrs: WebGlAttributes,
    ) -> bool {
        let Ok(ctx) = WebGlContext::new(is_webgl2, width, height, attrs) else {
            return false;
        };
        self.entries
            .insert(id, GpuCanvasEntry::new(owner, width, height));
        self.webgl.insert(id, ctx);
        true
    }

    /// Allocates a handle id for a `WebGLUniformLocation`.
    pub fn add_uniform_loc(&mut self, canvas_id: CanvasId, program_id: u32, index: usize) -> u32 {
        self.next_loc_id = self.next_loc_id.wrapping_add(1).max(1);
        let id = self.next_loc_id;
        self.uniform_locs.insert(
            id,
            UniformLocRecord {
                canvas_id,
                program_id,
                index,
            },
        );
        id
    }

    /// Updates the backing dimensions of GPU canvas `id`.
    pub fn resize(&mut self, id: CanvasId, width: u32, height: u32) {
        if let Some(entry) = self.entries.get_mut(&id) {
            entry.width = width;
            entry.height = height;
            entry.frame = None;
        }
        self.webgpu.resize_canvas(id, width, height);
        if let Some(gl) = self.webgl.get_mut(&id) {
            gl.resize(width, height);
        }
    }

    /// Reads the latest pixels of GPU canvas `id` as a `Pixmap`, flushing dirty GPU draws first.
    pub fn export_pixmap(&mut self, id: CanvasId) -> Option<(Option<Pixmap>, bool)> {
        if !self.entries.contains_key(&id) {
            return None;
        }
        if let Ok(Some((w, h, pixels))) = self.webgpu.readback_canvas(id, false)
            && let Some(entry) = self.entries.get_mut(&id)
        {
            entry.publish_pixels(w, h, pixels);
        }
        if let Some(gl) = self.webgl.get_mut(&id)
            && let Ok(Some((w, h, pixels))) = gl.readback(false)
            && let Some(entry) = self.entries.get_mut(&id)
        {
            entry.publish_pixels(w, h, pixels);
        }
        let entry = self.entries.get(&id)?;
        Some((entry.to_pixmap(), entry.tainted))
    }

    /// Commits every dirty GPU canvas that is currently connected to the DOM into a fresh
    /// `CanvasFrame`, dropping stale frames for disconnected elements to avoid duplicating
    /// offscreen pixel buffers.
    pub fn commit(&mut self, connected: impl Fn(NodeId) -> bool) -> Vec<NodeId> {
        let mut repaints = Vec::new();
        for (id, w, h, pixels) in self.webgpu.commit_dirty_canvases() {
            if let Some(entry) = self.entries.get_mut(&id) {
                match entry.owner {
                    CanvasOwner::Element(node) if connected(node) => {
                        if let Some(node) = entry.publish_pixels(w, h, pixels) {
                            repaints.push(node);
                        }
                    }
                    CanvasOwner::Element(_) => {
                        entry.frame = None;
                    }
                    CanvasOwner::Offscreen => {}
                }
            }
        }
        let gl_ids: Vec<CanvasId> = self.webgl.keys().copied().collect();
        for id in gl_ids {
            let is_connected_elem = self
                .entries
                .get(&id)
                .is_some_and(|e| matches!(e.owner, CanvasOwner::Element(n) if connected(n)));
            if !is_connected_elem {
                if let Some(entry) = self.entries.get_mut(&id) {
                    entry.frame = None;
                }
                continue;
            }
            if let Some(gl) = self.webgl.get_mut(&id)
                && let Ok(Some((w, h, pixels))) = gl.readback(false)
                && let Some(entry) = self.entries.get_mut(&id)
                && let Some(node) = entry.publish_pixels(w, h, pixels)
            {
                repaints.push(node);
            }
        }
        repaints
    }

    /// Releases `wgpu::Device` handles held by idle WebGL contexts (preserving committed frames
    /// for connected canvases) and drops any expired process-wide prewarmed device handle.
    /// Disconnected/offscreen canvases (such as one-shot fingerprinting canvases) use the shorter
    /// `unconnected_idle` threshold so transient GPU drivers are torn down promptly.
    pub fn release_idle_webgl(
        &mut self,
        connected: impl Fn(NodeId) -> bool,
        unconnected_idle: Duration,
        connected_idle: Duration,
    ) -> usize {
        let mut released = 0usize;
        let gl_ids: Vec<CanvasId> = self.webgl.keys().copied().collect();
        for id in gl_ids {
            let is_connected_elem = self
                .entries
                .get(&id)
                .is_some_and(|e| matches!(e.owner, CanvasOwner::Element(n) if connected(n)));
            let max_idle = if is_connected_elem {
                connected_idle
            } else {
                unconnected_idle
            };
            if let Some(gl) = self.webgl.get_mut(&id) {
                if is_connected_elem {
                    if let Ok(Some((w, h, pixels))) = gl.readback(false)
                        && let Some(entry) = self.entries.get_mut(&id)
                    {
                        entry.publish_pixels(w, h, pixels);
                    }
                } else {
                    gl.flush_pending();
                    gl.surface.clear_dirty();
                    if let Some(entry) = self.entries.get_mut(&id) {
                        entry.frame = None;
                    }
                }
                if gl.release_gpu_if_idle(max_idle) {
                    released += 1;
                }
            }
        }
        verve_gpu::webgl::reclaim_idle_shared_webgl_device(unconnected_idle.min(connected_idle));
        released
    }

    /// Drops every WebGL context owned by this document and triggers immediate reclamation of the
    /// shared WebGL device/adapter if no other tab still uses WebGL.
    pub fn shutdown_webgl(&mut self) {
        let gl_ids: Vec<CanvasId> = self.webgl.keys().copied().collect();
        for id in gl_ids {
            self.forget(id);
        }
        verve_gpu::webgl::reclaim_idle_shared_webgl_device(Duration::ZERO);
    }

    /// Collects committed frames for every connected GPU `<canvas>` element into `out`.
    pub fn snapshot_into(
        &self,
        attached: impl Fn(&NodeId) -> bool,
        out: &mut HashMap<NodeId, CanvasFrame>,
    ) {
        for entry in self.entries.values() {
            if let CanvasOwner::Element(node) = entry.owner
                && attached(&node)
                && let Some(frame) = &entry.frame
            {
                out.insert(node, frame.clone());
            }
        }
    }

    /// Drops GPU resources owned by canvas `id`.
    pub fn forget(&mut self, id: CanvasId) {
        self.entries.remove(&id);
        self.webgpu.forget_canvas(id);
        self.webgl.remove(&id);
        self.uniform_locs.retain(|_, rec| rec.canvas_id != id);
    }
}

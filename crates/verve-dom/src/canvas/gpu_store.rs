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

/// Callback writing straight-alpha BGRA8 pixels for a dirty GPU `<canvas>` directly into a
/// platform shared surface (e.g. macOS `IOSurface`) without allocating an intermediate `Vec<u8>`.
pub type DirectGpuSurfaceWriter =
    Arc<dyn Fn(NodeId, u32, u32, &mut dyn FnMut(&mut [u8], usize) -> bool) -> bool + Send + Sync>;

/// Callback notifying the host that a direct GPU `<canvas>` surface was detached or destroyed.
pub type DirectGpuSurfaceRemover = Arc<dyn Fn(NodeId) + Send + Sync>;

/// 先由渲染器检查额度和节点状态，再按需提交 GPU 导出，避免禁用后仍执行着色。
#[cfg(windows)]
pub type DxgiCanvasWriter = Arc<
    dyn Fn(NodeId, u32, u32, &mut dyn FnMut() -> Option<Arc<crate::CanvasTexture>>) -> bool
        + Send
        + Sync,
>;

/// Committed offscreen frame metadata owned by a GPU-backed `<canvas>`.
pub struct GpuCanvasEntry {
    pub owner: CanvasOwner,
    pub width: u32,
    pub height: u32,
    pub generation: u64,
    pub frame: Option<CanvasFrame>,
    pub direct_surface: bool,
    pub tainted: bool,
}

impl GpuCanvasEntry {
    fn detach(&mut self, remover: &Option<DirectGpuSurfaceRemover>) {
        if std::mem::take(&mut self.direct_surface)
            && let CanvasOwner::Element(node) = self.owner
            && let Some(remove) = remover
        {
            remove(node);
        }
    }

    pub fn new(owner: CanvasOwner, width: u32, height: u32) -> Self {
        Self {
            owner,
            width,
            height,
            generation: 0,
            frame: None,
            direct_surface: false,
            tainted: false,
        }
    }

    /// Publishes fresh premultiplied RGBA8 pixels as the canvas's next committed frame.
    pub fn publish_pixels(&mut self, width: u32, height: u32, pixels: Vec<u8>) -> Option<NodeId> {
        self.width = width;
        self.height = height;
        self.direct_surface = false;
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

    /// Marks this canvas as backed by an active out-of-band direct GPU surface (no CPU pixel copy
    /// kept in `CanvasFrame`). Only returns a repaint node on first entry or dimension change so
    /// 60 fps animations bypass `DisplayList` rebuilds and tile re-rasterization.
    pub fn publish_direct_surface(&mut self, width: u32, height: u32) -> Option<NodeId> {
        let geometry_changed = !self.direct_surface
            || self.width != width
            || self.height != height
            || self.frame.is_none();
        self.width = width;
        self.height = height;
        self.direct_surface = true;
        if geometry_changed {
            self.generation += 1;
            self.frame = Some(CanvasFrame {
                width,
                height,
                generation: self.generation,
                pixels: Arc::from([]),
            });
            match self.owner {
                CanvasOwner::Element(node) => Some(node),
                CanvasOwner::Offscreen => None,
            }
        } else {
            None
        }
    }

    /// Exports the latest committed pixels (or a blank surface of the current size) as a `Pixmap`.
    pub fn to_pixmap(&self) -> Option<Pixmap> {
        if let Some(frame) = &self.frame
            && !frame.pixels.is_empty()
        {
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
    direct_writer: Option<DirectGpuSurfaceWriter>,
    #[cfg(windows)]
    dxgi_writer: Option<DxgiCanvasWriter>,
    direct_remover: Option<DirectGpuSurfaceRemover>,
    next_loc_id: u32,
}

impl GpuStore {
    #[cfg(windows)]
    pub fn set_dxgi_hooks(&mut self, writer: DxgiCanvasWriter, remover: DirectGpuSurfaceRemover) {
        self.dxgi_writer = Some(writer);
        self.direct_remover = Some(remover);
    }

    pub fn fallback(&mut self, node: NodeId) -> bool {
        let Some((&id, entry)) = self.entries.iter_mut().find(|(_, e)| {
            e.direct_surface && matches!(e.owner, CanvasOwner::Element(n) if n == node)
        }) else {
            return false;
        };
        let pixels = match self.webgl.get_mut(&id) {
            Some(gl) => {
                gl.detach_presentation();
                gl.readback(true)
            }
            None => {
                self.webgpu.detach_presentation(id);
                self.webgpu.readback_canvas(id, true)
            }
        };
        // 宿主已撤销原表面，不再等待下一次脏帧。
        entry.direct_surface = false;
        if let Ok(Some((w, h, pixels))) = pixels {
            entry.publish_pixels(w, h, pixels);
        } else {
            entry.frame = None;
        }
        true
    }

    /// Installs optional out-of-band direct GPU surface export callbacks (e.g. macOS `IOSurface`
    /// zero-copy host compositing).
    pub fn set_direct_surface_hooks(
        &mut self,
        writer: Option<DirectGpuSurfaceWriter>,
        remover: Option<DirectGpuSurfaceRemover>,
    ) {
        self.direct_writer = writer;
        self.direct_remover = remover;
    }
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
            entry.detach(&self.direct_remover);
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
        let needs_force = self.entries.get(&id).is_some_and(|e| {
            e.direct_surface && e.frame.as_ref().is_none_or(|f| f.pixels.is_empty())
        });
        if !self.entries.contains_key(&id) {
            return None;
        }
        if let Ok(Some((w, h, pixels))) = self.webgpu.readback_canvas(id, needs_force)
            && let Some(entry) = self.entries.get_mut(&id)
        {
            if needs_force {
                return Some((pixmap_of(w, h, pixels), entry.tainted));
            }
            entry.publish_pixels(w, h, pixels);
        }
        if let Some(gl) = self.webgl.get_mut(&id)
            && let Ok(Some((w, h, pixels))) = gl.readback(needs_force)
            && let Some(entry) = self.entries.get_mut(&id)
        {
            if needs_force {
                return Some((pixmap_of(w, h, pixels), entry.tainted));
            }
            entry.publish_pixels(w, h, pixels);
        }
        let entry = self.entries.get(&id)?;
        Some((entry.to_pixmap(), entry.tainted))
    }

    /// Commits every dirty GPU canvas that is currently connected to the DOM into either an
    /// out-of-band direct GPU surface (zero CPU `CanvasFrame` copy) or a `CanvasFrame`, dropping
    /// stale frames for disconnected elements.
    pub fn commit(&mut self, connected: impl Fn(NodeId) -> bool) -> Vec<NodeId> {
        let mut repaints = Vec::new();
        self.detach_disconnected_canvases(&connected);
        self.commit_webgpu(&connected, &mut repaints);
        self.commit_webgl(&connected, &mut repaints);
        repaints
    }

    fn detach_disconnected_canvases(&mut self, connected: &impl Fn(NodeId) -> bool) {
        // WebGPU 的脏列表不包含已停止绘制的元素。移出 DOM 也应归还其宿主表面。
        for (&id, entry) in &mut self.entries {
            if entry.frame.is_some()
                && let CanvasOwner::Element(node) = entry.owner
                && !connected(node)
            {
                entry.detach(&self.direct_remover);
                entry.frame = None;
                if let Some(gl) = self.webgl.get_mut(&id) {
                    gl.detach_presentation();
                } else {
                    self.webgpu.detach_presentation(id);
                }
            }
        }
    }

    fn commit_webgpu(&mut self, connected: &impl Fn(NodeId) -> bool, repaints: &mut Vec<NodeId>) {
        for (id, w, h) in self.webgpu.dirty_canvas_sizes() {
            let Some(entry) = self.entries.get_mut(&id) else {
                continue;
            };
            match entry.owner {
                CanvasOwner::Element(node) if connected(node) => {
                    #[cfg(windows)]
                    if let Some(export) = &self.dxgi_writer
                        && export(node, w, h, &mut || self.webgpu.export_canvas_dxgi(id))
                    {
                        if let Some(node) = entry.publish_direct_surface(w, h) {
                            repaints.push(node);
                        }
                        continue;
                    }
                    if let Some(direct) = &self.direct_writer
                        && direct(node, w, h, &mut |dst, stride| {
                            self.webgpu
                                .readback_canvas_into_bgra_strided(id, dst, stride)
                                .ok()
                                .flatten()
                                .is_some()
                        })
                    {
                        if let Some(node) = entry.publish_direct_surface(w, h) {
                            repaints.push(node);
                        }
                    } else if let Ok(Some((rw, rh, pixels))) = self.webgpu.readback_canvas(id, true)
                    {
                        entry.detach(&self.direct_remover);
                        entry.publish_pixels(rw, rh, pixels);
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

    fn commit_webgl(&mut self, connected: &impl Fn(NodeId) -> bool, repaints: &mut Vec<NodeId>) {
        for (&id, gl) in &mut self.webgl {
            let Some(entry) = self.entries.get_mut(&id) else {
                continue;
            };
            let CanvasOwner::Element(node) = entry.owner else {
                continue;
            };
            if !connected(node) {
                entry.frame = None;
                continue;
            }
            let Some((w, h)) = gl.dirty_size() else {
                continue;
            };
            #[cfg(windows)]
            if let Some(export) = &self.dxgi_writer
                && export(node, w, h, &mut || gl.export_dxgi())
            {
                if let Some(node) = entry.publish_direct_surface(w, h) {
                    repaints.push(node);
                }
                continue;
            }
            if let Some(direct) = &self.direct_writer
                && direct(node, w, h, &mut |dst, stride| {
                    gl.readback_into_bgra_strided(dst, stride)
                        .ok()
                        .flatten()
                        .is_some()
                })
            {
                if let Some(node) = entry.publish_direct_surface(w, h) {
                    repaints.push(node);
                }
                continue;
            }
            let t = super::webgl::trace::start();
            if let Ok(Some((w, h, pixels))) = gl.readback(true) {
                if let Some(t) = t {
                    super::webgl::trace::record(t, id, "readback", "canvas", pixels.len());
                }
                entry.detach(&self.direct_remover);
                if let Some(node) = entry.publish_pixels(w, h, pixels) {
                    repaints.push(node);
                }
            }
        }
    }

    /// Reclaims idle staging buffers or unused devices without discarding live WebGL framebuffers.
    pub fn release_idle_webgl(
        &mut self,
        connected: impl Fn(NodeId) -> bool,
        unconnected_idle: Duration,
        connected_idle: Duration,
    ) -> usize {
        let mut released = 0;
        for (id, gl) in &mut self.webgl {
            let is_connected = self.entries.get(id).is_some_and(
                |entry| matches!(entry.owner, CanvasOwner::Element(node) if connected(node)),
            );
            let timeout = if is_connected {
                connected_idle
            } else {
                unconnected_idle
            };
            if gl.trim_gpu_if_idle(timeout) {
                released += 1;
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
        if let Some(mut entry) = self.entries.remove(&id) {
            entry.detach(&self.direct_remover);
        }
        self.webgpu.forget_canvas(id);
        self.webgl.remove(&id);
        self.uniform_locs.retain(|_, rec| rec.canvas_id != id);
    }
}

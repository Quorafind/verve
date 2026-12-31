//! 渲染子进程侧跨进程共享表面管理（Windows DXGI 硬件视频 + macOS IOSurface GPU 画布）。
//! 仅在收到宿主 `Release` / `Disable` 或节点移除后才归还底层表面租约，确保零拷贝安全。

#[cfg(any(
    all(target_os = "macos", feature = "gpu"),
    all(windows, feature = "media")
))]
use std::collections::HashMap;
use std::collections::HashSet;
#[cfg(all(target_os = "macos", feature = "gpu"))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use verve_dom::NodeId;
use verve_page::surface::LiveSurfaceControl;
#[cfg(any(
    all(target_os = "macos", feature = "gpu"),
    all(windows, feature = "media")
))]
use verve_page::surface::{
    LiveSurfaceEvent, MAX_LIVE_SURFACES_PER_TAB, SharedSurfaceDescriptor, SharedSurfaceFormat,
    SharedSurfaceKind,
};

#[cfg(any(
    all(target_os = "macos", feature = "gpu"),
    all(windows, feature = "media")
))]
use super::wire::ToHost;

#[cfg(any(
    all(target_os = "macos", feature = "gpu"),
    all(windows, feature = "media")
))]
const MAX_LEASES: usize = MAX_LIVE_SURFACES_PER_TAB * 4;

#[cfg(all(target_os = "macos", feature = "gpu"))]
#[derive(Default)]
struct MacosSurfaces {
    rings: HashMap<NodeId, verve_page::surface::macos::IoSurfaceRing>,
    leases: HashMap<(NodeId, u64), Arc<verve_page::surface::macos::OwnedIoSurface>>,
}

#[cfg(all(windows, feature = "media"))]
#[derive(Default)]
struct WindowsSurfaces {
    live: Option<Arc<verve_page::LiveVideoFrames>>,
    last_rev: u64,
    last_sent: HashMap<NodeId, u64>,
    leases: HashMap<(NodeId, u64), Arc<verve_page::media::SharedVideoFrame>>,
    pending_sizes: HashMap<NodeId, (u32, u32)>,
}

pub(super) struct LiveSurfaceManager {
    active_nodes: Mutex<HashSet<NodeId>>,
    #[cfg(any(
        all(target_os = "macos", feature = "gpu"),
        all(windows, feature = "media")
    ))]
    disabled_nodes: Mutex<HashSet<NodeId>>,
    #[cfg(all(target_os = "macos", feature = "gpu"))]
    next_seq: AtomicU64,
    #[cfg(any(
        all(target_os = "macos", feature = "gpu"),
        all(windows, feature = "media")
    ))]
    wake: verve::Waker,
    #[cfg(all(target_os = "macos", feature = "gpu"))]
    macos: Mutex<MacosSurfaces>,
    #[cfg(all(windows, feature = "media"))]
    windows: Mutex<WindowsSurfaces>,
}

impl LiveSurfaceManager {
    pub(super) fn new(_wake: verve::Waker) -> Arc<Self> {
        Arc::new(Self {
            active_nodes: Mutex::default(),
            #[cfg(any(
                all(target_os = "macos", feature = "gpu"),
                all(windows, feature = "media")
            ))]
            disabled_nodes: Mutex::default(),
            #[cfg(all(target_os = "macos", feature = "gpu"))]
            next_seq: AtomicU64::new(0),
            #[cfg(any(
                all(target_os = "macos", feature = "gpu"),
                all(windows, feature = "media")
            ))]
            wake: _wake,
            #[cfg(all(target_os = "macos", feature = "gpu"))]
            macos: Mutex::default(),
            #[cfg(all(windows, feature = "media"))]
            windows: Mutex::default(),
        })
    }

    pub(super) fn active_nodes(&self) -> HashSet<NodeId> {
        self.active_nodes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn install_gpu_canvas_hooks(self: &Arc<Self>, _document: &mut verve_dom::Document) {
        #[cfg(all(target_os = "macos", feature = "gpu"))]
        {
            if !direct_gpu_surface_enabled() {
                return;
            }
            let write_mgr = Arc::clone(self);
            let remove_mgr = Arc::clone(self);
            let writer: verve_dom::DirectGpuSurfaceWriter =
                Arc::new(move |node, width, height, fill| {
                    write_mgr.publish_macos_canvas(node, width, height, fill)
                });
            let remover: verve_dom::DirectGpuSurfaceRemover =
                Arc::new(move |node| remove_mgr.remove_macos_canvas(node));
            _document.set_direct_gpu_surface_hooks(Some(writer), Some(remover));
        }
    }

    #[cfg(all(windows, feature = "media"))]
    pub(super) fn attach_windows_live(self: &Arc<Self>, live: Arc<verve_page::LiveVideoFrames>) {
        if direct_video_surface_enabled() {
            live.request_textures(verve_page::media::VideoOutput::Nv12);
        }
        {
            let mut state = self.windows.lock().unwrap_or_else(PoisonError::into_inner);
            for (&node, &(w, h)) in &state.pending_sizes {
                live.set_display_size(node, w, h);
            }
            state.live = Some(Arc::clone(&live));
        }
        let mgr = Arc::clone(self);
        live.set_waker(Some(Arc::new(move || mgr.drain_windows_live())));
    }

    pub(super) fn handle_control(&self, ctrl: LiveSurfaceControl) {
        match ctrl {
            LiveSurfaceControl::Release { node, seq } => self.release_lease(node, seq),
            LiveSurfaceControl::Disable { node } => self.disable_node(node),
            LiveSurfaceControl::DisplaySize {
                node,
                width,
                height,
            } => self.set_display_size(node, width, height),
        }
    }

    fn release_lease(&self, _node: NodeId, _seq: u64) {
        #[cfg(all(target_os = "macos", feature = "gpu"))]
        {
            self.macos
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .leases
                .remove(&(_node, _seq));
        }
        #[cfg(all(windows, feature = "media"))]
        {
            self.windows
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .leases
                .remove(&(_node, _seq));
        }
    }

    fn disable_node(&self, _node: NodeId) {
        #[cfg(any(
            all(target_os = "macos", feature = "gpu"),
            all(windows, feature = "media")
        ))]
        {
            self.disabled_nodes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(_node);
        }
        #[cfg(all(target_os = "macos", feature = "gpu"))]
        {
            let mut state = self.macos.lock().unwrap_or_else(PoisonError::into_inner);
            state.rings.remove(&_node);
            state.leases.retain(|&(n, _), _| n != _node);
        }
        #[cfg(all(windows, feature = "media"))]
        {
            let frame = {
                let mut state = self.windows.lock().unwrap_or_else(PoisonError::into_inner);
                state.last_sent.remove(&_node);
                let mut found = None;
                state.leases.retain(|&(n, _), lease| {
                    if n == _node {
                        found = Some(Arc::clone(lease));
                        false
                    } else {
                        true
                    }
                });
                found.or_else(|| {
                    state.live.as_ref().and_then(|live| {
                        let table = live.snapshot();
                        match table.sample(_node) {
                            Some(verve_page::media::VideoSample::Texture(f)) => Some(Arc::clone(f)),
                            _ => None,
                        }
                    })
                })
            };
            if let Some(frame) = frame {
                frame.disable();
            }
        }
        #[cfg(any(
            all(target_os = "macos", feature = "gpu"),
            all(windows, feature = "media")
        ))]
        {
            let removed = self
                .active_nodes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&_node);
            if removed {
                (self.wake)();
            }
        }
    }

    fn set_display_size(&self, _node: NodeId, _width: u32, _height: u32) {
        #[cfg(all(windows, feature = "media"))]
        {
            let mut state = self.windows.lock().unwrap_or_else(PoisonError::into_inner);
            state.pending_sizes.insert(_node, (_width, _height));
            if let Some(live) = &state.live {
                live.set_display_size(_node, _width, _height);
            }
        }
    }

    #[cfg(all(target_os = "macos", feature = "gpu"))]
    fn publish_macos_canvas(
        &self,
        node: NodeId,
        width: u32,
        height: u32,
        fill: &mut dyn FnMut(&mut [u8], usize) -> bool,
    ) -> bool {
        if self
            .disabled_nodes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&node)
        {
            return false;
        }
        let (seq, desc) = {
            let mut state = self.macos.lock().unwrap_or_else(PoisonError::into_inner);
            if !state.rings.contains_key(&node) && state.rings.len() >= MAX_LIVE_SURFACES_PER_TAB {
                return false;
            }
            let ring = state.rings.entry(node).or_default();
            let Ok(surface) = ring.acquire(width, height, SharedSurfaceFormat::Bgra8) else {
                return false;
            };
            let written = surface
                .write_strided(|dst, stride| fill(dst, stride))
                .unwrap_or(false);
            if !written {
                return false;
            }
            let seq = self.next_seq.fetch_add(1, Ordering::Relaxed) + 1;
            evict_oldest_lease(&mut state.leases, node);
            state.leases.insert((node, seq), Arc::clone(&surface));
            let desc = SharedSurfaceDescriptor::IoSurface {
                surface_id: surface.id(),
                width,
                height,
                format: SharedSurfaceFormat::Bgra8,
                bt601: false,
            };
            (seq, desc)
        };
        let first_active = self
            .active_nodes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(node);
        super::send(ToHost::LiveSurface(LiveSurfaceEvent::Present {
            node,
            seq,
            kind: SharedSurfaceKind::GpuCanvas,
            desc,
        }));
        if first_active {
            (self.wake)();
        }
        true
    }

    #[cfg(all(target_os = "macos", feature = "gpu"))]
    fn remove_macos_canvas(&self, node: NodeId) {
        {
            let mut state = self.macos.lock().unwrap_or_else(PoisonError::into_inner);
            state.rings.remove(&node);
            state.leases.retain(|&(n, _), _| n != node);
        }
        self.disabled_nodes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&node);
        let removed = self
            .active_nodes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&node);
        if removed {
            super::send(ToHost::LiveSurface(LiveSurfaceEvent::Remove { node }));
            (self.wake)();
        }
    }

    #[cfg(all(windows, feature = "media"))]
    fn drain_windows_live(&self) {
        use std::os::windows::io::AsRawHandle;

        let mut events = Vec::new();
        let mut active_changed = false;
        let disabled = self
            .disabled_nodes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut state = self.windows.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(live) = state.live.as_ref().cloned() else {
            return;
        };
        let Some(table) = live.snapshot_if_changed(&mut state.last_rev) else {
            return;
        };
        let mut current_textures = HashSet::new();
        for (&node, sample) in table.samples_iter() {
            let verve_page::media::VideoSample::Texture(frame) = sample else {
                continue;
            };
            if disabled.contains(&node) {
                continue;
            }
            if !state.last_sent.contains_key(&node)
                && state.last_sent.len() >= MAX_LIVE_SURFACES_PER_TAB
            {
                continue;
            }
            current_textures.insert(node);
            if state.last_sent.get(&node) == Some(&frame.seq) {
                continue;
            }
            let seq = frame.seq;
            let format = if frame.is_nv12() {
                SharedSurfaceFormat::Nv12
            } else {
                SharedSurfaceFormat::Bgra8
            };
            let desc = SharedSurfaceDescriptor::Dxgi {
                texture_handle: frame.texture_handle().as_raw_handle() as usize as u64,
                ready_handle: frame.ready_handle().as_raw_handle() as usize as u64,
                release_handle: frame.release_handle().as_raw_handle() as usize as u64,
                ready_value: frame.ready_value(),
                width: frame.width,
                height: frame.height,
                format,
                bt601: frame.bt601,
            };
            evict_oldest_lease(&mut state.leases, node);
            state.leases.insert((node, seq), Arc::clone(frame));
            state.last_sent.insert(node, seq);
            events.push(LiveSurfaceEvent::Present {
                node,
                seq,
                kind: SharedSurfaceKind::Video,
                desc,
            });
        }
        let stale: Vec<NodeId> = state
            .last_sent
            .keys()
            .copied()
            .filter(|n| !current_textures.contains(n))
            .collect();
        for node in stale {
            state.last_sent.remove(&node);
            state.leases.retain(|&(n, _), _| n != node);
            events.push(LiveSurfaceEvent::Remove { node });
        }
        drop(state);
        {
            let mut active = self
                .active_nodes
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            for event in &events {
                match event {
                    LiveSurfaceEvent::Present { node, .. } => {
                        active_changed |= active.insert(*node);
                    }
                    LiveSurfaceEvent::Remove { node } => {
                        active_changed |= active.remove(node);
                    }
                }
            }
        }
        for event in events {
            super::send(ToHost::LiveSurface(event));
        }
        if active_changed {
            (self.wake)();
        }
    }
}

#[cfg(any(
    all(target_os = "macos", feature = "gpu"),
    all(windows, feature = "media")
))]
fn evict_oldest_lease<T>(leases: &mut HashMap<(NodeId, u64), T>, preferred_node: NodeId) {
    while leases.len() >= MAX_LEASES {
        let victim = leases
            .keys()
            .filter(|&&(n, _)| n == preferred_node)
            .min_by_key(|&&(_, seq)| seq)
            .copied()
            .or_else(|| leases.keys().min_by_key(|&&(_, seq)| seq).copied());
        match victim {
            Some(key) => {
                leases.remove(&key);
            }
            None => break,
        }
    }
}

#[cfg(all(target_os = "macos", feature = "gpu"))]
fn direct_gpu_surface_enabled() -> bool {
    std::env::var_os("VERVE_DIRECT_GPU_SURFACE").is_none_or(|v| v != "0")
}

#[cfg(all(windows, feature = "media"))]
fn direct_video_surface_enabled() -> bool {
    std::env::var_os("VERVE_DIRECT_VIDEO_SURFACE").is_none_or(|v| v != "0")
}

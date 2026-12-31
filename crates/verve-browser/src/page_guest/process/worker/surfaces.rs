//! 渲染子进程侧跨进程共享表面管理（Windows DXGI 视频与画布、macOS IOSurface 画布）。
//! Windows 上只有收到宿主的 Release 后才能归还租约。移除节点只停止发布。

#[cfg(all(target_os = "macos", feature = "gpu"))]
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
mod windows;

pub(super) struct LiveSurfaceManager {
    #[cfg(all(target_os = "macos", feature = "gpu"))]
    active_nodes: Mutex<HashSet<NodeId>>,
    #[cfg(any(
        all(windows, feature = "media"),
        all(target_os = "macos", feature = "gpu")
    ))]
    enabled: bool,
    #[cfg(all(target_os = "macos", feature = "gpu"))]
    disabled_nodes: Mutex<HashSet<NodeId>>,
    #[cfg(all(target_os = "macos", feature = "gpu"))]
    next_seq: AtomicU64,
    #[cfg(all(target_os = "macos", feature = "gpu"))]
    wake: verve::Waker,
    #[cfg(all(target_os = "macos", feature = "gpu"))]
    macos: Mutex<MacosSurfaces>,
    #[cfg(all(windows, feature = "media"))]
    windows: Mutex<windows::WindowsSurfaces>,
}

impl LiveSurfaceManager {
    pub(super) fn new(_wake: verve::Waker, _enabled: bool) -> Arc<Self> {
        Arc::new(Self {
            #[cfg(any(
                all(windows, feature = "media"),
                all(target_os = "macos", feature = "gpu")
            ))]
            enabled: _enabled,
            #[cfg(all(target_os = "macos", feature = "gpu"))]
            active_nodes: Mutex::default(),
            #[cfg(all(target_os = "macos", feature = "gpu"))]
            disabled_nodes: Mutex::default(),
            #[cfg(all(target_os = "macos", feature = "gpu"))]
            next_seq: AtomicU64::new(0),
            #[cfg(all(target_os = "macos", feature = "gpu"))]
            wake: _wake,
            #[cfg(all(target_os = "macos", feature = "gpu"))]
            macos: Mutex::default(),
            #[cfg(all(windows, feature = "media"))]
            windows: Mutex::default(),
        })
    }

    pub(super) fn active_nodes(&self) -> HashSet<NodeId> {
        #[cfg(all(windows, feature = "media"))]
        return self
            .windows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .active
            .clone();
        #[cfg(all(target_os = "macos", feature = "gpu"))]
        return self
            .active_nodes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        #[cfg(not(any(
            all(windows, feature = "media"),
            all(target_os = "macos", feature = "gpu")
        )))]
        HashSet::new()
    }

    pub(super) fn install_gpu_canvas_hooks(self: &Arc<Self>, _document: &mut verve_dom::Document) {
        #[cfg(all(windows, feature = "media", feature = "gpu"))]
        if self.enabled && direct_gpu_surface_enabled() {
            self.install_dxgi_canvas_hooks(_document);
        }
        #[cfg(all(target_os = "macos", feature = "gpu"))]
        {
            if !self.enabled || !direct_gpu_surface_enabled() {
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

    pub(super) fn handle_control(&self, ctrl: LiveSurfaceControl) {
        match ctrl {
            LiveSurfaceControl::Release {
                node,
                seq,
                release_value,
            } => self.release_lease(node, seq, release_value),
            LiveSurfaceControl::Disable { node } => self.disable_node(node),
            LiveSurfaceControl::DisplaySize {
                node,
                width,
                height,
            } => self.set_display_size(node, width, height),
        }
    }

    fn release_lease(&self, _node: NodeId, _seq: u64, _value: u64) {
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
                .release(_node, _seq, _value);
        }
    }

    fn disable_node(&self, _node: NodeId) {
        #[cfg(all(windows, feature = "media"))]
        self.windows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .disable(_node);
        #[cfg(all(target_os = "macos", feature = "gpu"))]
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
        #[cfg(all(target_os = "macos", feature = "gpu"))]
        {
            let removed = self
                .active_nodes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&_node);
            if removed {
                super::send(ToHost::LiveSurface(LiveSurfaceEvent::Remove {
                    node: _node,
                }));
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
}

#[cfg(all(target_os = "macos", feature = "gpu"))]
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

#[cfg(all(
    feature = "gpu",
    any(target_os = "macos", all(windows, feature = "media"))
))]
fn direct_gpu_surface_enabled() -> bool {
    std::env::var_os("VERVE_DIRECT_GPU_SURFACE").is_none_or(|v| v != "0")
}

#[cfg(all(windows, feature = "media"))]
fn direct_video_surface_enabled() -> bool {
    std::env::var_os("VERVE_DIRECT_VIDEO_SURFACE").is_none_or(|v| v != "0")
}

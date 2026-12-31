//! 同一文档内的 D3D11 视频和 D3D12 画布共用额度、序号与宿主回执。

use std::collections::{HashMap, HashSet};
use std::os::windows::io::AsRawHandle;
use std::sync::{Arc, PoisonError};

use verve_dom::NodeId;
use verve_page::media::{LiveVideoFrames, SharedVideoFrame, VideoOutput, VideoSample};

use super::super::send;
use super::{
    LiveSurfaceEvent, LiveSurfaceManager, MAX_LEASES, MAX_LIVE_SURFACES_PER_TAB,
    SharedSurfaceDescriptor, SharedSurfaceFormat, SharedSurfaceKind, ToHost,
    direct_video_surface_enabled,
};

enum Lease {
    Video(Arc<SharedVideoFrame>),
    #[cfg(feature = "gpu")]
    Canvas(Arc<verve_dom::CanvasTexture>),
}

#[derive(Default)]
pub(super) struct WindowsSurfaces {
    live: Option<Arc<LiveVideoFrames>>,
    pub(super) active: HashSet<NodeId>,
    disabled: HashSet<NodeId>,
    last_rev: u64,
    last_sent: HashMap<NodeId, u64>,
    next_seq: u64,
    leases: HashMap<(NodeId, u64), Lease>,
}

impl WindowsSurfaces {
    fn can_present(&self, node: NodeId) -> bool {
        !self.disabled.contains(&node)
            && self.leases.len() < MAX_LEASES
            && (self.active.contains(&node) || self.active.len() < MAX_LIVE_SURFACES_PER_TAB)
    }

    fn present(&mut self, node: NodeId, width: u32, height: u32, lease: Lease) -> bool {
        if !self.can_present(node) {
            return false;
        }
        let (kind, format, bt601, texture, ready, release, ready_value, release_value) =
            match &lease {
                Lease::Video(frame) => (
                    SharedSurfaceKind::Video,
                    if frame.is_nv12() {
                        SharedSurfaceFormat::Nv12
                    } else {
                        SharedSurfaceFormat::Bgra8
                    },
                    frame.bt601,
                    frame.texture_handle(),
                    frame.ready_handle(),
                    frame.release_handle(),
                    frame.ready_value(),
                    frame.release_value(),
                ),
                #[cfg(feature = "gpu")]
                Lease::Canvas(frame) => (
                    SharedSurfaceKind::GpuCanvas,
                    SharedSurfaceFormat::Bgra8,
                    false,
                    frame.texture_handle(),
                    frame.ready_handle(),
                    frame.release_handle(),
                    frame.ready_value(),
                    frame.release_value(),
                ),
            };
        let desc = SharedSurfaceDescriptor::Dxgi {
            texture_handle: texture.as_raw_handle() as usize,
            ready_handle: ready.as_raw_handle() as usize,
            release_handle: release.as_raw_handle() as usize,
            ready_value,
            release_value,
            width,
            height,
            format,
            bt601,
        };
        if desc.validate().is_err() {
            return false;
        }
        // 播放源、画布尺寸和设备可能换代，不能用生产者局部的帧号回收租约。
        self.next_seq += 1;
        let seq = self.next_seq;
        self.leases.insert((node, seq), lease);
        self.active.insert(node);
        send(ToHost::LiveSurface(LiveSurfaceEvent::Present {
            node,
            seq,
            kind,
            desc,
        }));
        true
    }

    pub(super) fn release(&mut self, node: NodeId, seq: u64, value: u64) {
        match self.leases.remove(&(node, seq)) {
            Some(Lease::Video(frame)) => frame.record_release(value),
            #[cfg(feature = "gpu")]
            Some(Lease::Canvas(frame)) => frame.record_release(value),
            None => {}
        }
    }

    fn remove(&mut self, node: NodeId) {
        self.last_sent.remove(&node);
        if self.active.remove(&node) {
            // 宿主可能仍在绘制旧帧。只撤销节点，已发租约继续等各自的 Release。
            send(ToHost::LiveSurface(LiveSurfaceEvent::Remove { node }));
        }
    }

    pub(super) fn set_video_size(&self, node: NodeId, width: u32, height: u32) {
        // 画布也使用 Video 绘制命令。只给已发布的视频调整解码目标大小。
        if self.last_sent.contains_key(&node)
            && let Some(live) = &self.live
        {
            live.set_display_size(node, width, height);
        }
    }

    pub(super) fn disable(&mut self, node: NodeId) {
        if !self.active.contains(&node) {
            return;
        }
        self.disabled.insert(node);
        if let Some(live) = &self.live
            && let Some(VideoSample::Texture(frame)) = live.snapshot().sample(node)
        {
            frame.disable();
        }
        self.remove(node);
    }

    /// 仅首帧、节点移除、切回软件帧时需要文档线程重新发布页面。
    fn drain_video(&mut self) -> bool {
        let Some(table) = self
            .live
            .as_ref()
            .and_then(|live| live.snapshot_if_changed(&mut self.last_rev))
        else {
            return false;
        };
        let mut wake = false;
        let stale: Vec<_> = self
            .last_sent
            .keys()
            .copied()
            .filter(|&node| !matches!(table.sample(node), Some(VideoSample::Texture(_))))
            .collect();
        for node in stale {
            self.remove(node);
            wake = true;
        }
        for (&node, sample) in table.samples_iter() {
            let VideoSample::Texture(frame) = sample else {
                wake = true;
                continue;
            };
            if self.last_sent.get(&node) == Some(&frame.seq) {
                continue;
            }
            if self.present(node, frame.width, frame.height, Lease::Video(frame.clone())) {
                wake |= self.last_sent.insert(node, frame.seq).is_none();
            } else {
                frame.disable();
                self.remove(node);
                wake = true;
            }
        }
        wake || self.last_sent.is_empty()
    }
}

impl LiveSurfaceManager {
    pub(in super::super) fn media(self: &Arc<Self>) -> Box<dyn verve_page::media::MediaBackend> {
        use super::super::media;
        if !self.enabled || !direct_video_surface_enabled() {
            return media::deferred();
        }
        let weak = Arc::downgrade(self);
        media::deferred_with_live(Arc::new(move |live, wake| {
            let Some(manager) = weak.upgrade() else {
                return;
            };
            live.request_textures(VideoOutput::Nv12);
            let mut state = manager
                .windows
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            state.live = Some(live.clone());
            let weak = weak.clone();
            live.set_waker(Some(Arc::new(move || {
                if let Some(manager) = weak.upgrade()
                    && manager
                        .windows
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .drain_video()
                    && let Some(wake) = &wake
                {
                    wake();
                }
            })));
        }))
    }

    #[cfg(feature = "gpu")]
    pub(super) fn install_dxgi_canvas_hooks(self: &Arc<Self>, document: &mut verve_dom::Document) {
        let writer = Arc::clone(self);
        let remover = Arc::clone(self);
        document.set_dxgi_canvas_hooks(
            Arc::new(move |node, width, height, export| {
                if verve_page::surface::validate_surface_dimensions(width, height, false).is_err() {
                    return false;
                }
                if !writer
                    .windows
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .can_present(node)
                {
                    return false;
                }
                // 着色和提交不持锁，避免阻塞解码线程及宿主回执。
                let Some(texture) = export() else {
                    return false;
                };
                writer
                    .windows
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .present(node, width, height, Lease::Canvas(texture))
            }),
            Arc::new(move |node| {
                remover
                    .windows
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(node);
            }),
        );
    }
}

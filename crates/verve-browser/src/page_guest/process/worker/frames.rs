//! 渲染子进程侧跨进程 `<iframe>` (OOPIF) 桥接器。
//!
//! 追踪本进程当前委派给宿主的全部远端 `<iframe>` 宿主节点集合，供 `Encoder` 在瓦片光栅化时
//! 跳过（overlay）或挖孔（underlay），并将跨帧导航与 `postMessage` 转发给宿主 `FrameTree`。

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};

use verve_dom::{NodeId, RemoteFrameBridge, RemoteFrameRequest, RemoteFrameTarget};

use super::wire::{FrameToHost, ToHost};

const MAX_FRAME_URL_BYTES: usize = 64 * 1024;
const MAX_FRAME_NAME_BYTES: usize = 4 * 1024;
const MAX_FRAME_MESSAGE_BYTES: usize = 4 * 1024 * 1024;

pub(super) struct RemoteFrameClient {
    active_children: Mutex<HashSet<NodeId>>,
    wake: verve::Waker,
}

impl RemoteFrameClient {
    pub(super) fn new(wake: verve::Waker) -> Arc<Self> {
        Arc::new(Self {
            active_children: Mutex::default(),
            wake,
        })
    }

    pub(super) fn active_children(&self) -> HashSet<NodeId> {
        self.active_children
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl RemoteFrameBridge for RemoteFrameClient {
    fn navigate_frame(&self, mut request: RemoteFrameRequest) {
        if request.url.len() > MAX_FRAME_URL_BYTES {
            return;
        }
        if request.name.len() > MAX_FRAME_NAME_BYTES {
            request
                .name
                .truncate(request.name.floor_char_boundary(MAX_FRAME_NAME_BYTES));
        }
        let inserted = self
            .active_children
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(request.owner_node);
        super::send(ToHost::FrameEvent(FrameToHost::NavigateChild(request)));
        if inserted {
            (self.wake)();
        }
    }

    fn remove_frame(&self, owner_node: NodeId) {
        let removed = self
            .active_children
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&owner_node);
        super::send(ToHost::FrameEvent(FrameToHost::RemoveChild { owner_node }));
        if removed {
            (self.wake)();
        }
    }

    fn post_message(
        &self,
        target: RemoteFrameTarget,
        target_origin: Option<String>,
        payload: Vec<u8>,
    ) {
        if payload.len() > MAX_FRAME_MESSAGE_BYTES {
            return;
        }
        if target_origin
            .as_ref()
            .is_some_and(|origin| origin.len() > MAX_FRAME_NAME_BYTES)
        {
            return;
        }
        super::send(ToHost::FrameEvent(FrameToHost::PostMessage {
            target,
            target_origin,
            payload,
        }));
    }

    fn navigate_top(&self, url: String, user_activated: bool) {
        if url.len() > MAX_FRAME_URL_BYTES {
            return;
        }
        super::send(ToHost::FrameEvent(FrameToHost::NavigateTop {
            url,
            user_activated,
        }));
    }
}

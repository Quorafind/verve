//! Profile 级跨进程窗口关系代理（`window.open` / `window.opener` / `postMessage` / `closed` / `close()`）。
//!
//! 安全不变量：
//! - 只有经由宿主 `allocate_child` 建立过父子关系（`opener <-> child`）的窗口才允许互发 `postMessage`；
//! - 发送方源地址由宿主按已提交主帧权威签发，绝不信任渲染进程自报；
//! - `close()` 仅允许由打开者关闭其子窗口，或由脚本打开的子窗口关闭自身（不可关闭 opener 或无关标签）。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};

use verve::origin::OriginValue;

/// 单条跨窗口 `postMessage` 序列化载荷上限（4 MiB）。
pub(crate) const MAX_WINDOW_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
/// 每个打开者最多分配的活跃子窗口句柄数，防止恶意页面无限占用宿主表项。
const MAX_CHILDREN_PER_OPENER: usize = 64;
/// 子窗口尚未完成挂载前允许缓冲的在途消息条数。
const MAX_PENDING_MESSAGES: usize = 64;

#[derive(Clone, Debug)]
pub(crate) struct WindowMessage {
    pub source: u64,
    pub source_origin: OriginValue,
    pub target_origin: Option<String>,
    pub payload: Vec<u8>,
}

#[derive(Clone, Debug)]
pub(crate) enum WindowEvent {
    Message(WindowMessage),
    Closed(u64),
}

type EventSink = Arc<dyn Fn(WindowEvent) + Send + Sync>;
type CloseHook = Arc<dyn Fn() + Send + Sync>;

#[derive(Default)]
struct BrokerState {
    next_id: u64,
    next_attach: u64,
    endpoints: HashMap<u64, (u64, EventSink)>,
    close_hooks: HashMap<u64, CloseHook>,
    /// 无向边：允许互发 `postMessage` 的窗口对（opener <-> child）。
    links: HashMap<u64, HashSet<u64>>,
    /// 有向边：opener -> 它打开的子窗口集合。
    children_of: HashMap<u64, HashSet<u64>>,
    /// 有向边：child -> 它的 opener，以及是否已被实际标签认领。
    opener_of: HashMap<u64, (u64, bool)>,
    closed: HashSet<u64>,
    pending: HashMap<u64, VecDeque<WindowMessage>>,
}

/// 一个 Profile 共用的跨进程窗口关系注册表。
#[derive(Clone, Default)]
pub(crate) struct WindowBroker {
    inner: Arc<Mutex<BrokerState>>,
}

/// 持有某一代渲染器对 `window_id` 的挂载；释放时只注销同一代 `attach_id`，不会误删后续导航的新一代挂载。
pub(crate) struct WindowAttachment {
    window_id: u64,
    attach_id: u64,
    inner: Arc<Mutex<BrokerState>>,
}

impl Drop for WindowAttachment {
    fn drop(&mut self) {
        let mut state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if state
            .endpoints
            .get(&self.window_id)
            .is_some_and(|(id, _)| *id == self.attach_id)
        {
            state.endpoints.remove(&self.window_id);
        }
    }
}

impl WindowBroker {
    /// 为新标签页分配唯一的逻辑窗口句柄（跨导航保持不变，直至标签关闭）。
    pub(crate) fn allocate_window(&self) -> u64 {
        let mut state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        state.next_id = state.next_id.saturating_add(1).max(1);
        state.next_id
    }

    /// 响应 `window.open()`（未指定 `noopener`/`noreferrer`），为 `opener_id` 分配受控子句柄。
    pub(crate) fn allocate_child(&self, opener_id: u64) -> Option<u64> {
        if opener_id == 0 {
            return None;
        }
        let mut state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if state.closed.contains(&opener_id) {
            return None;
        }
        if state
            .children_of
            .get(&opener_id)
            .is_some_and(|kids| kids.len() >= MAX_CHILDREN_PER_OPENER)
        {
            return None;
        }
        state.next_id = state.next_id.saturating_add(1).max(1);
        let child_id = state.next_id;
        state.links.entry(opener_id).or_default().insert(child_id);
        state.links.entry(child_id).or_default().insert(opener_id);
        state
            .children_of
            .entry(opener_id)
            .or_default()
            .insert(child_id);
        state.opener_of.insert(child_id, (opener_id, false));
        Some(child_id)
    }

    /// 核对 `TabEvent::OpenTab` 携带的 `child_id` 确实由 `opener_id` 申请且尚未被认领。
    pub(crate) fn claim_child(&self, opener_id: u64, child_id: u64) -> bool {
        let mut state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        match state.opener_of.get_mut(&child_id) {
            Some((owner, claimed)) if *owner == opener_id && !*claimed => {
                *claimed = true;
                true
            }
            _ => false,
        }
    }

    /// 绑定当前文档代次的事件接收器，并立即排空启动前缓冲的在途消息及已关闭的对端状态。
    pub(crate) fn attach(&self, window_id: u64, sink: EventSink) -> WindowAttachment {
        let (attach_id, buffered, closed_peers) = {
            let mut state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            state.next_attach = state.next_attach.saturating_add(1).max(1);
            let attach_id = state.next_attach;
            state
                .endpoints
                .insert(window_id, (attach_id, Arc::clone(&sink)));
            let buffered: Vec<WindowMessage> = state
                .pending
                .remove(&window_id)
                .map(|q| q.into_iter().collect())
                .unwrap_or_default();
            let closed_peers: Vec<u64> = state
                .links
                .get(&window_id)
                .map(|peers| {
                    peers
                        .iter()
                        .copied()
                        .filter(|p| state.closed.contains(p))
                        .collect()
                })
                .unwrap_or_default();
            (attach_id, buffered, closed_peers)
        };
        for peer in closed_peers {
            sink(WindowEvent::Closed(peer));
        }
        for msg in buffered {
            sink(WindowEvent::Message(msg));
        }
        WindowAttachment {
            window_id,
            attach_id,
            inner: Arc::clone(&self.inner),
        }
    }

    /// 注册宿主侧关窗回调（由 `TabSession` 持有），收到合法 `window.close()` 时唤醒宿主关闭标签。
    pub(crate) fn register_close_hook(&self, window_id: u64, hook: CloseHook) {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .close_hooks
            .insert(window_id, hook);
    }

    /// 在已建立关系的两个窗口间路由 `postMessage`；未建立关系的跨标签投递一律丢弃。
    pub(crate) fn post_message(
        &self,
        sender_id: u64,
        target_id: u64,
        source_origin: OriginValue,
        target_origin: Option<String>,
        payload: Vec<u8>,
    ) -> bool {
        if payload.len() > MAX_WINDOW_MESSAGE_BYTES || source_origin.is_opaque() {
            return false;
        }
        let msg = WindowMessage {
            source: sender_id,
            source_origin,
            target_origin,
            payload,
        };
        let sink = {
            let mut state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            let linked = state
                .links
                .get(&sender_id)
                .is_some_and(|peers| peers.contains(&target_id));
            if !linked || state.closed.contains(&target_id) {
                return false;
            }
            match state.endpoints.get(&target_id) {
                Some((_, sink)) => Some(Arc::clone(sink)),
                None => {
                    let queue = state.pending.entry(target_id).or_default();
                    if queue.len() < MAX_PENDING_MESSAGES {
                        queue.push_back(msg);
                    }
                    return true;
                }
            }
        };
        if let Some(sink) = sink {
            sink(WindowEvent::Message(msg));
        }
        true
    }

    /// 校验权限后请求宿主关闭目标窗口（`target_id == 0` 表示关闭自身）。
    pub(crate) fn request_close(&self, requester_id: u64, target_id: u64) -> bool {
        let actual = if target_id == 0 {
            requester_id
        } else {
            target_id
        };
        let hook = {
            let state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if state.closed.contains(&actual) {
                return false;
            }
            let allowed = if actual == requester_id {
                state.opener_of.contains_key(&actual)
            } else {
                state
                    .children_of
                    .get(&requester_id)
                    .is_some_and(|kids| kids.contains(&actual))
            };
            if !allowed {
                return false;
            }
            state.close_hooks.get(&actual).cloned()
        };
        if let Some(hook) = hook {
            hook();
            return true;
        }
        false
    }

    /// 标记逻辑窗口已彻底关闭（标签关闭或销毁），并向所有关联对端推送 `Closed(window_id)`。
    pub(crate) fn close_window(&self, window_id: u64) {
        if window_id == 0 {
            return;
        }
        let notify: Vec<EventSink> = {
            let mut state = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if !state.closed.insert(window_id) {
                return;
            }
            state.endpoints.remove(&window_id);
            state.close_hooks.remove(&window_id);
            state.pending.remove(&window_id);
            if let Some((opener, _)) = state.opener_of.remove(&window_id)
                && let Some(kids) = state.children_of.get_mut(&opener)
            {
                kids.remove(&window_id);
            }
            let peers = state.links.remove(&window_id).unwrap_or_default();
            peers
                .into_iter()
                .filter_map(|peer| state.endpoints.get(&peer).map(|(_, s)| Arc::clone(s)))
                .collect()
        };
        for sink in notify {
            sink(WindowEvent::Closed(window_id));
        }
    }

    /// 本地同进程标签页使用的 [`verve_dom::RemoteWindowBridge`] 适配器，与多进程标签页完全互通。
    pub(crate) fn local_bridge(
        &self,
        window_id: u64,
        origin: Arc<Mutex<Option<OriginValue>>>,
    ) -> Arc<dyn verve_dom::RemoteWindowBridge> {
        Arc::new(LocalWindowBridge {
            window_id,
            origin,
            broker: self.clone(),
        })
    }
}

struct LocalWindowBridge {
    window_id: u64,
    origin: Arc<Mutex<Option<OriginValue>>>,
    broker: WindowBroker,
}

impl verve_dom::RemoteWindowBridge for LocalWindowBridge {
    fn allocate_child(&self) -> Option<u64> {
        self.broker.allocate_child(self.window_id)
    }

    fn post_message(&self, target: u64, target_origin: Option<String>, payload: Vec<u8>) {
        let Some(origin) = self
            .origin
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        else {
            return;
        };
        let _ = self
            .broker
            .post_message(self.window_id, target, origin, target_origin, payload);
    }

    fn close_window(&self, target: u64) {
        let _ = self.broker.request_close(self.window_id, target);
    }
}

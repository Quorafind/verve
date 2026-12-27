//! 缩放只改变环境。缓存选择器的命中顺序，不缓存媒体、容器条件或计算值。

use super::invalidation::MatchState;
use super::{Dom, FxHashMap, FxHashSet, NodeId};
use std::sync::{Mutex, MutexGuard};

#[cfg(test)]
mod tests;

// 每个命中 16 字节，内容最多 192 KiB；空行和极端密集节点也分别限量。
const MAX_NODES: usize = 512;
const MAX_HITS: usize = 12_288;
const MAX_PER_NODE: usize = 256;

#[derive(Clone, Copy)]
pub(in crate::css) struct Hit {
    pub(in crate::css) rule: u32,
    pub(in crate::css) selector: u32,
    pub(in crate::css) proximity: u32,
    pub(in crate::css) probe: bool,
}

#[derive(Default)]
struct Rows {
    nodes: FxHashMap<NodeId, Box<[Hit]>>,
    count: usize,
}

struct Window {
    state: MatchState,
    rows: Mutex<Rows>,
}

#[derive(Default)]
pub(in crate::css) struct Viewport(Option<Box<Window>>);

impl Clone for Viewport {
    // 快照和其他窗口不复制缓存，也不能共享各自增量启用的媒体桶。
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl Viewport {
    pub(super) fn resize(&mut self, dom: &Dom) {
        if self.0.as_ref().is_none_or(|w| !w.state.matches(dom)) {
            self.0 = Some(Box::new(Window {
                state: MatchState::from(dom),
                rows: Mutex::default(),
            }));
        }
    }

    /// 首次建桶时，媒体失效集合已覆盖普通匹配和指针探测，且没有过滤容器条件。
    /// 同一份 DOM 上只删除可能缺少新选择器的整行，不能追加命中而打乱原始顺序。
    pub(super) fn buckets_changed(&mut self, dom: &Dom, targets: Option<&FxHashSet<NodeId>>) {
        let Some(window) = &mut self.0 else {
            return;
        };
        let Some(targets) = targets.filter(|_| window.state.matches(dom)) else {
            window.rows = Mutex::default();
            return;
        };
        let Ok(Rows { nodes, count }) = window.rows.get_mut() else {
            window.rows = Mutex::default();
            return;
        };
        if targets.is_empty() {
            return;
        }
        // 缓存行数有上限，遍历缓存避免再扫描可能很大的失效集合。
        nodes.retain(|id, hits| {
            if targets.contains(id) {
                *count -= hits.len();
                false
            } else {
                true
            }
        });
    }

    pub(in crate::css) fn lookup(&self, dom: &Dom, id: NodeId) -> Option<Lookup<'_>> {
        let window = self.0.as_ref()?;
        if !window.state.matches(dom) {
            return None;
        }
        // 争用时直接走正常匹配路径。避免互等，也避免逐行克隆命中列表。
        let rows = window.rows.try_lock().ok()?;
        if (rows.nodes.len() >= MAX_NODES || rows.count >= MAX_HITS)
            && !rows.nodes.contains_key(&id)
        {
            return None;
        }
        Some(Lookup {
            id,
            rows,
            pending: Vec::new(),
        })
    }
}

pub(in crate::css) struct Lookup<'a> {
    rows: MutexGuard<'a, Rows>,
    id: NodeId,
    pending: Vec<Hit>,
}

impl Lookup<'_> {
    pub(in crate::css) fn hits(&self) -> Option<&[Hit]> {
        self.rows.nodes.get(&self.id).map(Box::as_ref)
    }

    pub(in crate::css) fn record(&mut self, hit: Hit) -> bool {
        if self.pending.len() >= MAX_PER_NODE || self.rows.count + self.pending.len() >= MAX_HITS {
            return false;
        }
        self.pending.push(hit);
        true
    }

    pub(in crate::css) fn finish(mut self) {
        self.rows.count += self.pending.len();
        self.rows
            .nodes
            .insert(self.id, self.pending.into_boxed_slice());
    }
}

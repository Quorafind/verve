//! 为大文档的 :has(.class) 提供保守的缺失判断。所有槽位都计入，已移除、未挂接、
//! 其他文档的节点和哈希碰撞只会多做一次正常匹配，不会产生肯定的匹配结果。
use std::hash::Hasher;
use std::sync::{Arc, OnceLock};

use super::{Dom, Node, NodeId, split};
use crate::fxhash::FxHasher;

const WORDS: usize = 256;
type Bits = [u64; WORDS];

/// 第一次从文档根发起大范围查询才创建。快照共享 2 KiB 位图，新增位时再分离。
#[derive(Clone, Debug, Default)]
pub(super) struct ClassHint(OnceLock<Arc<Bits>>);

fn masks(class: &str) -> [(usize, u64); 2] {
    let mut hasher = FxHasher::default();
    hasher.write(class.as_bytes());
    let hash = hasher.finish();
    [hash, hash >> 32].map(|n| (((n >> 6) as usize) & (WORDS - 1), 1 << (n & 63)))
}

fn include(bits: &mut Arc<Bits>, class: &str) {
    for (word, mask) in masks(class) {
        if bits[word] & mask == 0 {
            Arc::make_mut(bits)[word] |= mask;
        }
    }
}

impl ClassHint {
    pub(super) fn add_node(&mut self, node: &Node) {
        if let Some(bits) = self.0.get_mut() {
            for class in node.classes() {
                include(bits, class);
            }
        }
    }

    pub(super) fn add_token(&mut self, class: &str) {
        if let Some(bits) = self.0.get_mut() {
            include(bits, class);
        }
    }

    pub(super) fn invalidate(&mut self) {
        self.0.take();
    }
}

impl Dom {
    pub(super) fn note_classes(&mut self, id: NodeId) {
        if self.class_hint.0.get().is_some()
            && let Some(node) = self.slots.get(split(id).0).and_then(|s| s.node.as_deref())
        {
            self.class_hint.add_node(node);
        }
    }

    pub(crate) fn class_may_exist(&self, anchor: NodeId, class: &str) -> bool {
        let bits = if let Some(bits) = self.class_hint.0.get() {
            bits
        } else {
            // 避免为了小范围查询或高度稀疏的文档扫描整个存储区。
            if (anchor != self.html && anchor != self.body)
                || self.live < 512
                || self.slots.len() > self.live * 2
            {
                return true;
            }
            self.class_hint.0.get_or_init(|| {
                let mut bits = Arc::new([0; WORDS]);
                for i in 0..self.slots.len() {
                    if let Some(node) = self.slots.get(i).and_then(|s| s.node.as_deref()) {
                        for class in node.classes() {
                            include(&mut bits, class);
                        }
                    }
                }
                bits
            })
        };
        masks(class)
            .iter()
            .all(|&(word, mask)| bits[word] & mask != 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lazy_hint_survives_unrelated_writes_and_shares_unchanged_snapshots() {
        let mut dom = Dom::new();
        for _ in 0..520 {
            let id = dom.create_element("i");
            dom.append(dom.body, id);
        }
        assert!(dom.class_hint.0.get().is_none());
        assert!(!dom.class_may_exist(dom.body, "absent"));
        let snap = dom.clone();
        let bits = snap.class_hint.0.get().expect("initialized");
        for i in 0..10 {
            dom.set_attr(dom.body, "title", &i.to_string());
            assert!(!dom.class_may_exist(dom.html, "absent"));
            assert!(Arc::ptr_eq(bits, dom.class_hint.0.get().unwrap()));
        }
        dom.add_class(dom.body, "absent");
        assert!(dom.class_may_exist(dom.html, "absent"));
        assert!(!snap.class_may_exist(snap.html, "absent"));
        assert!(!Arc::ptr_eq(bits, dom.class_hint.0.get().unwrap()));
    }
}

//! What the host marks on nodes: those it holds itself, those drawn as views of their own, and
//! the `<script>`s that have run or never will.

use super::{Dom, Node, NodeId};

impl Dom {
    /// The host holds `id` itself: it is never reclaimed.
    pub fn pin(&mut self, id: NodeId) {
        self.pinned.insert(id);
    }

    pub fn unpin(&mut self, id: NodeId) {
        self.pinned.remove(&id);
    }

    pub fn is_pinned(&self, id: NodeId) -> bool {
        self.pinned.contains(&id)
    }

    /// Draws `id`'s subtree as a view of its own, redrawn only when something in it changes.
    pub fn set_partition(&mut self, id: NodeId, on: bool) {
        if on {
            self.partitions.insert(id);
        } else {
            self.partitions.remove(&id);
        }
    }

    pub fn is_partition(&self, id: NodeId) -> bool {
        self.partitions.contains(&id)
    }

    /// Marks the `<script>` `id` as one that has run or never will (HTML's "already started"):
    /// the parser's own, and those `innerHTML` made.
    pub fn mark_started(&mut self, id: NodeId) {
        self.started.insert(id);
    }

    /// Takes the "already started" mark off a script the parser made and then found it had
    /// nothing to run: it runs when it is given some.
    pub fn unmark_started(&mut self, id: NodeId) {
        self.started.remove(&id);
    }

    /// Marks the `<link>` `id` as one the page's own parser made.
    pub fn mark_parser_made(&mut self, id: NodeId) {
        self.parser_made.insert(id);
    }

    /// Whether the page's own parser made `id`.
    pub fn is_parser_made(&self, id: NodeId) -> bool {
        self.parser_made.contains(&id)
    }

    /// Lets the scripts under `root` run when they are put in a page, unlike those `innerHTML`
    /// made (a contextual fragment's do).
    pub fn let_scripts_run(&mut self, root: NodeId) {
        for id in self.shadow_including_tree(root) {
            if self.get(id).and_then(|n| n.tag()) == Some("script") {
                self.started.remove(&id);
            }
        }
    }

    /// Whether the `<script>` `id` has run or never will.
    pub fn is_started(&self, id: NodeId) -> bool {
        self.started.contains(&id)
    }

    /// Whether `id` is inside a `<template>`: its contents are inert, nothing in them runs or
    /// loads.
    pub fn in_template(&self, id: NodeId) -> bool {
        let mut at = self.parent(id);
        while let Some(node) = at {
            if self.get(node).and_then(|n| n.tag()) == Some("template") {
                return true;
            }
            at = self.parent(node);
        }
        false
    }
}

/// How a node that is marked changed was reached when it did not change itself: what the restyle
/// has to do about it is less than for a node whose own state changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Touch {
    /// Only its list of children changed: a child came or went.
    Children,
    /// 唯一的非空文本子节点被等方向的非空文本替换。父子双方的标记必须仍然有效。
    TextReplacement,
    /// 文本未改变父级的 :empty、dir=auto 或任何元素的相对位置。
    TextData,
    /// Only what a selector asks of it from outside changed (the button is held down on
    /// something inside it, for `:active`): its own style is worked out again, and what is below
    /// it only if that came out different.
    Subject,
    /// Only its inline `style` declarations changed (no other attribute, class or tree change).
    Style,
    /// 仅增删单个类名，可能同时改变 class 属性的空白。
    ClassToken(u64),
    /// 增删单个类名并改写内联样式，不能使用纯内联更新的缓存。
    ClassAndStyle(u64),
    /// 首次 add 前没有 class 属性，故原始属性选择器之前均不匹配新增的属性。
    /// 再次增删会产生不同标记，按混合写入完整失效。
    ClassCreated(u64),
    /// 只改写了同一个 data-* 或 aria-* 属性。选择器依赖按名称过滤。
    DataOrAria(u64),
}

impl Touch {
    pub(crate) fn class_token(token: &str) -> Self {
        Self::ClassToken(selector_key(token))
    }

    pub(crate) fn data_or_aria(name: &str) -> Option<Self> {
        let prefix = name.get(..5)?;
        (prefix.eq_ignore_ascii_case("data-") || prefix.eq_ignore_ascii_case("aria-"))
            .then(|| Self::DataOrAria(selector_key(name)))
    }
}

/// 只用来排除不可能命中的依赖。大小写折叠和哈希碰撞最多多刷新一些节点。
fn selector_key(token: &str) -> u64 {
    use std::hash::Hasher;
    let mut key = crate::fxhash::FxHasher::default();
    for byte in token.bytes() {
        key.write_u8(byte.to_ascii_lowercase());
    }
    key.finish()
}

impl Dom {
    pub(crate) fn mark_custom_failed(&mut self, id: NodeId) {
        if let Some(node) = self.node_mut(id) {
            node.set_custom_failed(true);
        }
    }

    pub(crate) fn mark_custom_defined(&mut self, id: NodeId) {
        let Some(node) = self.node_mut(id) else {
            return;
        };
        if node.is_defined() {
            return;
        }
        node.set_custom_defined(true);
        self.mark(id);
    }

    /// Marks `id` changed in its list of children only: a child came or went.
    pub fn mark_children(&mut self, id: NodeId) {
        self.mark_children_from(id, 0);
    }

    /// [`Dom::mark_children`], when nothing before the child at `from` came, went or moved.
    pub(crate) fn mark_children_from(&mut self, id: NodeId, from: usize) {
        self.mark_touched(id, Touch::Children);
        let lowest = self.child_from.entry(id).or_insert(from);
        *lowest = (*lowest).min(from);
    }

    /// Marks `id` changed for the selectors that name it as their subject only: see
    /// [`Touch::Subject`].
    pub fn mark_subject(&mut self, id: NodeId) {
        self.mark_touched(id, Touch::Subject);
    }

    /// Marks `id` changed in its inline `style` attribute only: see [`Touch::Style`].
    pub(crate) fn mark_style(&mut self, id: NodeId) {
        self.mark_touched(id, Touch::Style);
    }

    pub(super) fn mark_class_token(&mut self, id: NodeId, token: &str, created: bool) {
        let touch = if created {
            Touch::ClassCreated(selector_key(token))
        } else {
            Touch::class_token(token)
        };
        self.mark_touched(id, touch);
    }

    pub(super) fn mark_attr(&mut self, id: NodeId, name: &str) {
        if name == "style" {
            self.mark_style(id);
        } else if let Some(touch) = Touch::data_or_aria(name) {
            self.mark_touched(id, touch);
        } else {
            self.mark(id);
        }
    }

    /// 只合并可以同时追踪的写入。完整失效的节点不能被后续写入重新缩小范围。
    pub(super) fn mark_touched(&mut self, id: NodeId, how: Touch) {
        let merged = if !self.changed_set.contains(&id) {
            Some(how)
        } else {
            match (self.touched.get(&id).copied(), how) {
                (Some(old), new) if old == new => Some(old),
                (Some(Touch::ClassToken(key) | Touch::ClassAndStyle(key)), Touch::Style)
                | (Some(Touch::Style), Touch::ClassToken(key)) => Some(Touch::ClassAndStyle(key)),
                _ => None,
            }
        };
        self.mark(id);
        if let Some(change) = merged {
            self.touched.insert(id, change);
        }
    }

    /// The button is held down on `now` (or let go, `None`): marks it and the one it was held on
    /// changed so `:active` is applied or taken off. With `ancestors`, the elements they are in
    /// are marked too, since `:active` is true for each of them.
    pub fn set_active(&mut self, now: Option<NodeId>, ancestors: bool) {
        let before = std::mem::replace(&mut self.active, now);
        for end in [before, now].into_iter().flatten() {
            if self.exists(end) {
                self.mark(end);
            }
        }
        if !ancestors {
            return;
        }
        for end in [before, now].into_iter().flatten() {
            let mut at = self.parent(end);
            while let Some(id) = at {
                if self.get(id).is_some_and(Node::is_element) {
                    self.mark_subject(id);
                }
                at = self.parent(id);
            }
        }
    }
}

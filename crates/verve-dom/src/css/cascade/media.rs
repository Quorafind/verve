//! 媒体规则或行内变量变化会改变后代可读的 CSSOM。仍传递最新变量表，
//! 但只为受影响的选择器和变量使用者重新匹配、执行声明和求值。
//! 所有缓存限于一次遍历，不按窗口尺寸或历史 DOM 复用结果。

use super::{Computed, Dom, NodeId, Style, Styler};
use crate::css::variables::all_variable_reads;
use crate::fxhash::{FxHashMap, FxHashSet};
use std::sync::Arc;

#[cfg(test)]
mod tests;

/// 仅复用最近一次通过检查的父级。真实父节点决定所属文档，
/// 扁平树的父样式决定继承值，分槽时两者可能来自不同节点。
struct CheckedParent {
    node: NodeId,
    previous: Arc<Style>,
    current: Arc<Style>,
    same_customs: bool,
}

#[derive(Default)]
pub(super) struct MediaRestyle {
    checked_parent: Option<CheckedParent>,
    dirty: FxHashSet<NodeId>,
    /// dirty 的子集。只因变量名入选，父级的实际输入相等时可以保留原样式。
    variable_only: FxHashSet<NodeId>,
    parts: FxHashMap<NodeId, Vec<super::PseudoElement>>,
    names: FxHashSet<String>,
    /// 旧、新样式由 before 和样式表持有，地址在本次遍历内不会复用。
    pairs: FxHashMap<(usize, usize), bool>,
    replaced: FxHashMap<(usize, usize, usize), Arc<Style>>,
    /// 同一变量层可被普通属性不同的样式共用。仅借用本轮已生成的样式作为变量来源。
    layers: FxHashMap<(usize, usize, usize), Arc<Style>>,
}

impl MediaRestyle {
    pub(super) fn begin(
        dirty: FxHashSet<NodeId>,
        dom: &Dom,
        styler: &Styler,
        computed: &Computed,
    ) -> Option<Self> {
        let mut pass = Self {
            dirty,
            ..Self::default()
        };
        // 根级主题等到根节点重算后再取实际值差异。局部变量只沿
        // 已受影响的子树传递，未展开的兄弟无需同步变量表。
        if pass.dirty.contains(&dom.html) {
            return Some(pass);
        }
        let names: FxHashSet<_> = styler.media_writes().collect();
        if names.is_empty() || !pass.collect(dom, dom.document, styler, computed, names) {
            return None;
        }
        Some(pass)
    }

    /// 根字号、书写方向等变化可影响任意深度的后代。只有普通属性不变
    /// 才允许仅传递自定义属性。别名以根节点实际计算结果为准。
    pub(super) fn prepare(
        &mut self,
        dom: &Dom,
        styler: &Styler,
        computed: &Computed,
        old: &Style,
        new: &Style,
    ) -> bool {
        if !old.same_inherited(new) || old.own() != new.own() {
            return false;
        }
        let mut names = old.changed_customs(new);
        names.extend(styler.media_writes());
        self.pairs
            .insert((old.custom_key(), new.custom_key()), true);
        self.collect(dom, dom.document, styler, computed, names)
    }

    /// 只有行内声明变动时从当前子树找读者，跳过文档的其他分支。
    pub(super) fn inline(
        dom: &Dom,
        root: NodeId,
        styler: &Styler,
        computed: &Computed,
        old: &Style,
        new: &Style,
    ) -> Option<Self> {
        if old.same_customs(new)
            || dom.get(root)?.children().is_empty()
            || dom.root_of(root) != dom.document
            || (root == dom.html && (!old.same_inherited(new) || old.own() != new.own()))
        {
            return None;
        }
        let mut pass = Self::default();
        pass.pairs
            .insert((old.custom_key(), new.custom_key()), true);
        pass.collect(dom, root, styler, computed, old.changed_customs(new))
            .then_some(pass)
    }

    fn collect(
        &mut self,
        dom: &Dom,
        root: NodeId,
        styler: &Styler,
        computed: &Computed,
        names: FxHashSet<&str>,
    ) -> bool {
        let _time = super::profile::time(super::Phase::Dependencies);
        self.dirty.extend(computed.viewport.nodes.keys().copied());
        self.dirty
            .extend(computed.viewport.containers.iter().copied());
        if !names.is_empty() {
            let Some(mut nodes) = styler.variable_targets(dom, root, &names) else {
                return false;
            };
            self.names.extend(names.into_iter().map(str::to_owned));
            // 空名称集只返回依赖 attr()、if() 或间接变量名的动态规则。
            // 仅整文档媒体更新复用刚建立的依赖索引；行内变更仍按原范围重算。
            if root == dom.document
                && nodes.iter().any(|id| !self.dirty.contains(id))
                && let Some(dynamic) = styler.variable_targets(dom, root, &FxHashSet::default())
            {
                self.dirty.extend(dynamic);
                nodes.retain(|id| !self.dirty.contains(id));
                self.dirty.extend(nodes.iter().copied());
                self.variable_only = nodes;
            } else {
                self.dirty.extend(nodes);
            }
        }
        for &(id, part) in computed.boxes.all().keys() {
            if !self.dirty.contains(&id) {
                self.parts.entry(id).or_default().push(part);
            }
        }
        true
    }

    /// 某个中间节点可能还改写了另一个变量。只在已知变化集覆盖整对
    /// 父级变量表时执行快捷路径，否则重新计算其子元素。
    fn covered(&mut self, old: &Style, new: &Style) -> bool {
        let key = (old.custom_key(), new.custom_key());
        if let Some(answer) = self.pairs.get(&key) {
            return *answer;
        }
        let answer = old.covered_changes(new, &self.names, &self.pairs);
        self.pairs.insert(key, answer);
        answer
    }

    pub(super) fn inherit_parts(
        &self,
        boxes: &mut super::Boxes,
        id: NodeId,
        old: &Style,
        new: &Style,
    ) -> bool {
        self.parts
            .get(&id)
            .is_none_or(|parts| boxes.inherit_variables(id, parts, old, new, &self.names))
    }

    pub(super) fn inherit(
        &mut self,
        dom: &Dom,
        id: NodeId,
        old: &Arc<Style>,
        previous: &Arc<Style>,
        parent: &Arc<Style>,
    ) -> Option<Arc<Style>> {
        let _time = super::profile::time(super::Phase::Rebase);
        let dirty = self.dirty.contains(&id);
        if (dirty && !self.variable_only.contains(&id))
            || dom.shadow_root(id).is_some()
            || dom.is_iframe_document_root(id)
            || old.reads_changed_own(previous, parent)
        {
            return None;
        }
        let node = dom.parent(id)?;
        let same_customs = if let Some(checked) = &self.checked_parent
            && checked.node == node
            && Arc::ptr_eq(&checked.previous, previous)
            && Arc::ptr_eq(&checked.current, parent)
        {
            checked.same_customs
        } else {
            if dom.root_of(node) != dom.document || !previous.same_inherited(parent) {
                return None;
            }
            let same = previous.same_customs(parent);
            if !same && (dirty || !self.covered(previous, parent)) {
                return None;
            }
            self.checked_parent = Some(CheckedParent {
                node,
                previous: Arc::clone(previous),
                current: Arc::clone(parent),
                same_customs: same,
            });
            same
        };
        if same_customs {
            if dirty {
                // 行内声明及展示属性不在样式表索引内，遇到动态值仍走完整求值。
                let node = dom.get(id)?;
                if node
                    .style()
                    .iter()
                    .any(|(_, v)| !all_variable_reads(v, |_| true))
                    || node
                        .attrs()
                        .iter()
                        .any(|(_, v)| !all_variable_reads(v, |_| true))
                {
                    return None;
                }
            }
            return Some(Arc::clone(old));
        }
        // 父变量发生变化时，不能把读者或同名遮蔽者当成普通继承节点。
        if dirty {
            return None;
        }
        // 内联样式与 HTML 展示属性不在规则索引中，另行排除动态取值。
        let node = dom.get(id)?;
        let depends = |s: &str| !all_variable_reads(s, |name| !self.names.contains(name));
        if node
            .style()
            .iter()
            .any(|(k, v)| self.names.contains(k.as_ref()) || depends(v))
            || node.attrs().iter().any(|(_, v)| depends(v))
        {
            return None;
        }
        self.rebase(old, previous, parent)
    }

    /// 通过依赖检查后，先复用整份样式，再尝试复用同一局部变量层。
    fn rebase(&mut self, old: &Arc<Style>, previous: &Style, parent: &Style) -> Option<Arc<Style>> {
        let key = (
            Arc::as_ptr(old) as usize,
            previous.custom_key(),
            parent.custom_key(),
        );
        let entry = match self.replaced.entry(key) {
            std::collections::hash_map::Entry::Occupied(entry) => {
                return Some(Arc::clone(entry.get()));
            }
            std::collections::hash_map::Entry::Vacant(entry) => entry,
        };
        let layer = old.custom_key();
        let next = if layer == key.1 {
            Arc::new(old.replace_customs(parent))
        } else if let Some(shared) = self.layers.get(&(layer, key.1, key.2)) {
            Arc::new(old.replace_customs(shared))
        } else {
            let made = Arc::new(old.rebase_with_coverage(
                previous,
                parent,
                &self.names,
                Some(&self.pairs),
            )?);
            // 父层变化已验证，局部值和删除标记原封不动。后代无需再次逐键证明。
            self.pairs.insert((layer, made.custom_key()), true);
            if self.layers.len() < 256 {
                self.layers.insert((layer, key.1, key.2), Arc::clone(&made));
            }
            made
        };
        entry.insert(Arc::clone(&next));
        Some(next)
    }
}

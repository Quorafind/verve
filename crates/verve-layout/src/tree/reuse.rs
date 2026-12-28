//! 在媒体查询切换或 DOM 变化时沿用上一棵求解树。盒子序号会随 display 改变，
//! 布局节点只按 DOM 身份配对。匿名文本盒还需核对其宿主和实际行内内容。
use std::rc::Rc;

use taffy::NodeId;
use verve_dom::fxhash::FxHashMap;

use super::{BoxNode, BoxTree};
use crate::inline::{Ifc, Parts};
use crate::layout_tree::LayoutTree;

/// 与新盒子的顺序一致。列表之外的节点在创建新叶子之前已断开父边。
#[derive(Default)]
pub(super) struct Slots {
    nodes: Vec<Option<NodeId>>,
    pub root: Option<NodeId>,
}

impl Slots {
    pub(super) fn retained_all(&self, boxes: &[BoxNode], preserved: &[usize]) -> bool {
        preserved
            .iter()
            .all(|&i| self.nodes[i] == Some(boxes[i].taffy))
    }

    pub(super) fn prepare(
        mut old: BoxTree,
        boxes: &mut [BoxNode],
        rebuild: bool,
    ) -> (LayoutTree<Ifc>, Self) {
        let mut anonymous = FxHashMap::<_, Vec<_>>::default();
        for (idx, node) in old.boxes.iter().enumerate().rev() {
            if node.anonymous {
                anonymous.entry(node.node).or_default().push(idx);
            }
        }
        let mut removed = Vec::new();
        let mut kept = vec![false; old.boxes.len()];
        let mut nodes = Vec::with_capacity(boxes.len());
        for node in boxes {
            let previous = if node.anonymous {
                anonymous.get_mut(&node.node).and_then(Vec::pop)
            } else {
                old.by_node.remove(&node.node).map(|n| n as usize)
            };
            // 同一节点可能被移到原有子节点下。按父先子后的顺序校验真实包含块和
            // 扁平父级。换父的整段先拆除旧边，再建新节点，避免短暂成环或带入旧网格。
            let previous = previous.filter(|&idx| {
                if !rebuild {
                    return true;
                }
                let before = &old.boxes[idx];
                let same = |prior: Option<usize>, next: Option<usize>| match (prior, next) {
                    (Some(a), Some(b)) => nodes.get(b) == Some(&Some(old.boxes[a].taffy)),
                    (None, None) => true,
                    _ => false,
                };
                before.atomic == node.atomic
                    && same(before.parent(), node.parent())
                    && same(before.flat_parent(), node.flat_parent())
            });
            nodes.push(previous.map(|idx| {
                kept[idx] = true;
                let before = &old.boxes[idx];
                if node.follows_ghost != [false; 2] {
                    node.set_ghost(before.ghost());
                } else if let Some(ghost) = before.ghost() {
                    removed.push(ghost);
                }
                if node.atomic != before.atomic || node.props.display != before.props.display {
                    let _ = old.taffy.mark_dirty(before.taffy);
                }
                before.taffy
            }));
        }
        for (node, keep) in old.boxes.iter().zip(kept) {
            if !keep {
                if let Some(ghost) = node.ghost() {
                    removed.push(ghost);
                }
                removed.push(node.taffy);
            }
        }
        old.taffy.release_branches(&removed);
        (
            old.taffy,
            Self {
                nodes,
                root: Some(old.root),
            },
        )
    }

    pub(super) fn install(
        &self,
        taffy: &mut LayoutTree<Ifc>,
        style: Rc<taffy::Style>,
        node: &BoxNode,
        index: usize,
        parts: Option<Parts>,
    ) -> NodeId {
        let retained = self.nodes.get(index).copied().flatten();
        if let Some(id) = retained {
            taffy.update_style(id, style);
            let unchanged = match (&parts, taffy.get_node_context_mut(id)) {
                (Some(new), Some(old)) => old.reuse_parts(new, index, &node.props),
                (None, None) => true,
                _ => false,
            };
            if !unchanged {
                let context = parts.map(|p| Ifc::of_box(p, index, &node.props));
                let _ = taffy.set_node_context(id, context);
            }
            id
        } else {
            match parts {
                Some(parts) => {
                    let _tag = verve::alloc_tag::scope(verve::alloc_tag::IFC);
                    let ifc = Ifc::of_box(parts, index, &node.props);
                    taffy.new_leaf_with_context(style, ifc)
                }
                None => taffy.new_leaf(style),
            }
            .expect("a leaf is made from a style alone")
        }
    }
}

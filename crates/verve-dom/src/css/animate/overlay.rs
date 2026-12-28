//! 动画样式的采样、合成与继承。只在一次叠加内共享结果，脚本可以在同一时刻
//! 修改播放位置或取消动画，下一次读取仍须看到新的值。

use std::collections::HashMap;
use std::sync::Arc;

use super::keyframes::join_position_axes;
use super::{AnimationStore, Computed, Dom, NodeId, PseudoElement, Running, Style};
use crate::css::is_inherited;
use crate::fxhash::FxHashMap;

impl Running {
    fn composite_order(&self) -> (u8, usize, u32) {
        (self.layer(), self.list_index(), self.id)
    }
}

impl AnimationStore {
    /// 合成同一目标的动画。单个生效的动画可以直接交出样式，无需拆成键值对再插入。
    fn composite(&self, ordered: &[&Running], now: f64) -> Option<Style> {
        ordered
            .iter()
            .filter_map(|r| r.values(now, &self.registered))
            .reduce(|mut style, values| {
                style.extend(values);
                style
            })
    }

    /// What the animations on `node` make of its properties at `now`, and only those.
    pub(crate) fn animated(&self, node: NodeId, now: f64) -> Option<Style> {
        self.animated_target((node, None), now)
    }

    pub(crate) fn animated_pseudo(
        &self,
        node: NodeId,
        part: PseudoElement,
        now: f64,
    ) -> Option<Style> {
        self.animated_target((node, Some(part)), now)
    }

    fn animated_target(&self, target: (NodeId, Option<PseudoElement>), now: f64) -> Option<Style> {
        let mut running: Vec<_> = self
            .running
            .iter()
            .filter(|r| (r.node, r.pseudo) == target)
            .collect();
        running.sort_by_key(|r| r.composite_order());
        self.composite(&running, now)
    }

    /// 每个目标只采样一次。只排序引用，不改变事件和脚本可见的动画顺序。
    pub(crate) fn overlay(&self, dom: &Dom, computed: &mut Computed, now: f64) -> Vec<NodeId> {
        let mut ordered: Vec<_> = self.running.iter().collect();
        ordered.sort_by_key(|r| (r.node, r.pseudo, r.composite_order()));
        let mut direct = FxHashMap::default();
        let mut pseudos = HashMap::new();
        for group in ordered.chunk_by(|a, b| a.node == b.node && a.pseudo == b.pseudo) {
            let node = group[0].node;
            if let Some(part) = group[0].pseudo {
                if let Some(base) = computed.cascaded_pseudo(node, part)
                    && let Some(values) = self.composite(group, now)
                {
                    pseudos.insert((node, part), overlay_style(&base, values));
                }
            } else if let Some(base) = computed.cascaded_ref(node)
                && let Some(values) = self.composite(group, now)
            {
                direct.insert(node, (base, values));
            }
        }

        // 先用原始动画值判定继承，避免把合并背景轴生成的值或继承值误判成子项自己的动画。
        let inherited = inherited_values(dom, computed, &direct);
        let mut shown: HashMap<_, _> = direct
            .into_iter()
            .map(|(node, (base, values))| (node, overlay_style(base, values)))
            .collect();
        for (child, property, value) in inherited {
            if let Some(base) = computed.cascaded_ref(child) {
                let entry = shown.entry(child).or_insert_with(|| Arc::clone(base));
                Arc::make_mut(entry).insert(property, value);
            }
        }

        // 最后一个动画结束时，空的叠加层也必须覆盖上次的结果。
        let mut changed = computed.set_overlay(shown);
        let pseudo_changed = computed.set_pseudo_overlay(pseudos);
        if !pseudo_changed.is_empty() {
            changed.extend(pseudo_changed);
            changed.sort_unstable();
            changed.dedup();
        }
        changed
    }
}

fn overlay_style(base: &Style, mut values: Style) -> Arc<Style> {
    join_position_axes(base, &mut values);
    let mut shown = base.clone();
    shown.extend(values);
    Arc::new(shown)
}

fn inherited_values(
    dom: &Dom,
    computed: &Computed,
    direct: &FxHashMap<NodeId, (&Arc<Style>, Style)>,
) -> Vec<(NodeId, String, String)> {
    let mut inherited = Vec::new();
    for (&node, (base, values)) in direct {
        for (property, value) in values.iter() {
            let inherited_base = is_inherited(property).then(|| base.get(property));
            let mut stack = dom.style_children(node);
            while let Some(child) = stack.pop() {
                let Some(style) = computed.cascaded_ref(child) else {
                    continue;
                };
                let inherits = inherited_base.is_some_and(|base| style.get(property) == base)
                    || style.is_explicit_inherit(property);
                if !inherits
                    || direct
                        .get(&child)
                        .is_some_and(|(_, own)| own.contains_key(property))
                {
                    continue;
                }
                inherited.push((child, property.clone(), value.clone()));
                stack.extend(dom.style_children(child));
            }
        }
    }
    inherited
}

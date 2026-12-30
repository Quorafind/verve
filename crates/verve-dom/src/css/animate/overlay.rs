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
                    let key = (node, part);
                    let previous = computed.pseudo().get(&key).map(|entry| &entry.style);
                    pseudos.insert(key, overlay_style(&base, values, previous));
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
            .map(|(node, (base, values))| {
                (node, overlay_style(base, values, computed.style_arc(node)))
            })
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

/// 步进动画常会连续多帧给出相同结果。先核实覆盖的值，再按旧样式和当前
/// 级联的差异核实其余属性，避免先复制完整样式再丢弃。继承层变化走常规合成。
fn matches_overlay(base: &Style, values: &Style, previous: &Style) -> bool {
    !values.has_inherited()
        && values.custom_key() == 0
        && !base.has_explicit_inherits()
        && !previous.has_explicit_inherits()
        && base.shares_inherited_with(previous)
        && base.custom_key() == previous.custom_key()
        && values
            .own()
            .iter()
            .all(|(name, value)| previous.own().get(name) == Some(value))
        && base.for_each_plain_diff(previous, |name| values.own().contains_key(name))
}

fn overlay_style(base: &Style, mut values: Style, previous: Option<&Arc<Style>>) -> Arc<Style> {
    join_position_axes(base, &mut values);
    if let Some(previous) = previous
        && matches_overlay(base, &values, previous)
    {
        return Arc::clone(previous);
    }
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
    // 沿用后进先出的继承顺序，所有属性和目标共用本次采样的临时栈。
    let mut stack = Vec::new();
    for (&node, (base, values)) in direct {
        let children = dom.style_children_view(node);
        if children.is_empty() {
            continue;
        }
        for (property, value) in values.iter() {
            let inherited_base = is_inherited(property).then(|| base.get(property));
            stack.extend_from_slice(&children);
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
                stack.extend_from_slice(&dom.style_children_view(child));
            }
        }
    }
    inherited
}

#[cfg(test)]
mod tests {
    use super::*;

    fn style(key: &str, value: &str) -> Style {
        Style::from_iter([(key.to_owned(), value.to_owned())])
    }

    #[test]
    fn unchanged_steps_reuse_the_shown_style_but_new_inputs_do_not() {
        let mut base = style("transform", "translateX(1px)");
        base.insert("color".into(), "red".into());
        base.insert("--theme".into(), "day".into());
        let opacity = || style("opacity", "0");
        let old = overlay_style(&base, opacity(), None);
        let next = overlay_style(&base, opacity(), Some(&old));
        assert!(Arc::ptr_eq(&old, &next));

        let moved = overlay_style(&base, style("opacity", "1"), Some(&old));
        assert_eq!(moved["opacity"], "1");
        assert_eq!(old["opacity"], "0");
        for (name, value) in [
            ("transform", "none"),
            ("color", "blue"),
            ("--theme", "night"),
        ] {
            let mut changed = base.clone();
            changed.insert(name.into(), value.into());
            let shown = overlay_style(&changed, opacity(), Some(&old));
            assert_eq!(shown[name], value);
            assert_eq!(shown["opacity"], "0");
        }
        base.mark_explicit_inherit("transform");
        let explicit = overlay_style(&base, opacity(), Some(&old));
        assert!(explicit.is_explicit_inherit("transform"));
    }

    #[test]
    fn overlay_reuse_cannot_keep_a_finished_property_or_drop_inherited_animation_values() {
        let base = style("opacity", "1");
        let old = overlay_style(&base, style("transform", "rotate(30deg)"), None);
        let shown = overlay_style(&base, style("opacity", "1"), Some(&old));
        assert!(!shown.contains_key("transform"));
        for (key, value) in [("color", "red"), ("--size", "10px")] {
            let fresh = overlay_style(&base, style(key, value), Some(&shown));
            assert_eq!(fresh[key], value);
        }
    }
}

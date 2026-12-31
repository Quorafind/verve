use std::collections::HashSet;

use super::declared::dom_depth;
use super::{Dom, NodeId, PseudoElement, RestartInputs, Running, Style};

fn has_animation_name(style: &Style) -> bool {
    style
        .get("animation-name")
        .is_some_and(|name| name.trim() != "none")
}

/// 限于没有运行中目标、关键帧及伪元素的宿主。首次样式没有旧端点；
/// 有起始样式时祖先显隐也可能触发过渡，仍需走完整判定。
pub(super) fn idle_transition(
    style: &Style,
    old: Option<&Style>,
    has_starting_style: bool,
) -> bool {
    let properties = style.get("transition-property");
    if properties.is_some_and(|p| p.trim() == "none") {
        return true;
    }
    if has_starting_style {
        return false;
    }
    let Some(old) = old else { return true };
    // 显式自定义属性可能仅存储层不同，不能只比较普通属性。
    if properties.is_some_and(|p| p.contains("--") || p.contains('\\')) {
        return false;
    }
    if old.for_each_plain_diff(style, |_| false) {
        return true;
    }
    same_explicit_endpoints(style, old)
}

/// 仅处理明确列出的长属性。resolved_transition_value 对这两项不读取
/// currentColor；字体相同且共用 root_font 时，相同原值必得到相同端点。
fn same_explicit_endpoints(style: &Style, old: &Style) -> bool {
    style.get("transition-property").is_some_and(|list| {
        list.split(',')
            .map(str::trim)
            .all(|name| matches!(name, "opacity" | "transform") && old.get(name) == style.get(name))
            && old.get("font-size") == style.get("font-size")
            && old.get("display") == style.get("display")
    })
}

/// 只有新声明能启动动画。旧声明、伪元素消失时，运行中的目标仍要进入取消流程。
pub(super) fn pseudo_restart_hosts(
    (before, before_pseudo, after): RestartInputs<'_>,
    nodes: &[NodeId],
    running: &[Running],
    running_nodes: &HashSet<NodeId>,
    has_starting_style: bool,
) -> HashSet<NodeId> {
    let mut hosts: HashSet<_> = running
        .iter()
        .filter(|r| r.pseudo.is_some())
        .map(|r| r.node)
        .collect();
    let pseudos = after.cascaded_pseudo_map();
    let needs_restart = |node, part, style: &Style| {
        if has_animation_name(style) {
            return true;
        }
        if style.get("transition-duration").is_none() {
            return false;
        }
        if has_starting_style || running_nodes.contains(&node) {
            return true;
        }
        let Some(old) = before_pseudo.get(&(node, part)).map(|b| &*b.style) else {
            return true;
        };
        // 宿主的声明仍由 restart_candidates 独立处理。无起始样式、无活动目标时，
        // 祖先显隐不能让相同的伪元素端点开始过渡，也没有待取消的事件。
        if old.get("transition-duration").is_none()
            || has_animation_name(old)
            || !same_explicit_endpoints(style, old)
        {
            return true;
        }
        match (before.get(&node), after.cascaded_ref(node)) {
            (Some(Some(prev)), Some(next)) => prev.get("display") != next.get("display"),
            _ => true,
        }
    };
    // 少量高度依赖节点刷新时，避免扫描整个文档的伪元素。
    if nodes.len() < pseudos.len() / 2 {
        for &node in nodes {
            if [PseudoElement::Before, PseudoElement::After]
                .into_iter()
                .any(|part| {
                    pseudos
                        .get(&(node, part))
                        .is_some_and(|b| needs_restart(node, part, &b.style))
                })
            {
                hosts.insert(node);
            }
        }
    } else {
        for (&(node, part), pseudo) in pseudos.iter() {
            if needs_restart(node, part, &pseudo.style) {
                hosts.insert(node);
            }
        }
    }
    hosts
}

/// CSS 变量变化可能让整棵树重新计算样式。先筛出实际要处理的宿主，
/// 再为它们计算深度，避免一个活动动画让所有节点都走两次祖先链。
pub(super) fn restart_candidates(
    dom: &Dom,
    (before, before_pseudo, after): RestartInputs<'_>,
    nodes: &[NodeId],
    running: &HashSet<NodeId>,
    pseudos: &HashSet<NodeId>,
    has_starting_style: bool,
) -> Vec<NodeId> {
    let mut ordered = Vec::new();
    let mut seen = HashSet::new();
    let mut needs_transition_order = !running.is_empty();
    for &node in nodes {
        let Some(style) = after.cascaded_ref(node) else {
            continue;
        };
        let named = has_animation_name(style);
        let declared = named || style.get("transition-duration").is_some();
        needs_transition_order |= declared;
        // 旧声明已移除时仍要处理取消，伪元素的宿主也可能没有任何动画声明。
        // 即便未设置 duration，正延迟的离散 display 过渡也会影响后代可见性判定。
        if !named && !running.contains(&node) && !pseudos.contains(&node) {
            if declared {
                let old = before.get(&node).and_then(Option::as_deref);
                if idle_transition(style, old, has_starting_style) {
                    continue;
                }
            } else if style.get("transition-delay").is_none()
                || ![PseudoElement::Before, PseudoElement::After]
                    .into_iter()
                    .any(|part| {
                        before_pseudo.contains_key(&(node, part))
                            || after.cascaded_pseudo_map().contains_key(&(node, part))
                    })
            {
                continue;
            }
        }
        // 宿主和伪元素可能分别上报同一个节点。同深度的事件保留首次出现的顺序。
        if seen.insert(node) {
            ordered.push(node);
        }
    }
    if ordered.len() > 1 && needs_transition_order {
        ordered.sort_by_cached_key(|&node| {
            let mut depth = 0;
            let mut ancestor = dom.flat_parent(node);
            while let Some(id) = ancestor {
                depth += 1;
                ancestor = dom.flat_parent(id);
            }
            (depth, dom_depth(dom, node))
        });
    }
    ordered
}

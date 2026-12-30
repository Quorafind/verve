//! 单段相对选择器的快速匹配。复用范围限于同一轮、同一选择器和同一 DOM 树。
use super::{
    Combinator, Compound, Dom, MatchContext, MatchMemo, Node, NodeId, Pseudo, Reach, Selector,
};

impl Compound {
    #[inline]
    pub(super) fn matches_candidate(
        &self,
        dom: &Dom,
        id: NodeId,
        matching: &MatchContext,
        cache: &mut MatchMemo,
    ) -> bool {
        #[cfg(test)]
        {
            cache.relative_visits += 1;
        }
        self.matches(dom, id, matching, cache)
    }
}

impl Selector {
    /// 仅处理当前分支直接要求的单个状态。不能把 :not()、:is() 内的条件
    /// 当成必需状态，鼠标探测也可能暂时让 :hover 和 :active 成立。
    pub(super) fn required_state_absent(&self, dom: &Dom, matching: &MatchContext) -> bool {
        let [(target, _)] = self.parts.as_slice() else {
            return false;
        };
        if target.reach != Reach::Own || target.is_pseudo_element() {
            return false;
        }
        match target.pseudo.as_slice() {
            [Pseudo::FocusVisible] => dom.focused.is_none() || !dom.focus_visible,
            [Pseudo::Focus | Pseudo::FocusWithin] => dom.focused.is_none(),
            [Pseudo::Hover] => dom.hovered().is_none() && matching.hover_probe.is_none(),
            [Pseudo::Active] => dom.active.is_none() && matching.hover_probe.is_none(),
            _ => false,
        }
    }

    pub(super) fn plain_relative_target(&self) -> Option<&Compound> {
        let [(target, _)] = self.parts.as_slice() else {
            return None;
        };
        (target.reach == Reach::Own && !target.is_pseudo_element() && target.pseudo.is_empty())
            .then_some(target)
    }

    pub(super) fn matches_plain_relative(
        &self,
        target: &Compound,
        dom: &Dom,
        anchor: NodeId,
        matching: &MatchContext,
        cache: &mut MatchMemo,
    ) -> bool {
        let key = self as *const Self as usize;
        match self.relative.unwrap_or(Combinator::Descendant) {
            Combinator::Child => dom
                .children(anchor)
                .iter()
                .any(|&at| target.matches_candidate(dom, at, matching, cache)),
            Combinator::Next => dom
                .sibling(anchor, 1, true)
                .is_some_and(|at| target.matches_candidate(dom, at, matching, cache)),
            Combinator::Subsequent => {
                let Some(parent) = dom.parent(anchor) else {
                    return false;
                };
                let Some(index) = dom.index_of(parent, anchor) else {
                    return false;
                };
                if let Some((owner, run, found)) = cache.following.get(&key)
                    && *owner == parent
                    && run.contains(&index)
                {
                    return *found;
                }
                let rest = &dom.children(parent)[index + 1..];
                let mut end = rest.len();
                let mut found = false;
                for (offset, &at) in rest.iter().enumerate() {
                    if !dom.get(at).is_some_and(Node::is_element) {
                        continue;
                    }
                    if target.matches_candidate(dom, at, matching, cache) {
                        end = offset;
                        found = true;
                        break;
                    }
                    if let Some(&hit) = cache.relative.get(&(key, at)) {
                        end = offset;
                        found = hit;
                        break;
                    }
                }
                // 命中元素不能算作自己的后继。区间包含起点，排除命中元素。
                if end != 0 {
                    cache
                        .following
                        .insert(key, (parent, index..index + 1 + end, found));
                }
                found
            }
            Combinator::Descendant | Combinator::None => {
                if target
                    .classes
                    .iter()
                    .any(|class| !dom.class_may_exist(anchor, class))
                {
                    return false;
                }
                // 仅普通后代满足这两个包含关系，不能用于直接子元素或跨影子树的父链。
                if dom
                    .parent(anchor)
                    .is_some_and(|p| cache.relative.get(&(key, p)) == Some(&false))
                {
                    return false;
                }
                let mut pending = std::mem::take(&mut cache.relative_pending);
                pending.extend_from_slice(dom.children(anchor));
                let mut found = false;
                while let Some(at) = pending.pop() {
                    if target.matches_candidate(dom, at, matching, cache) {
                        let mut ancestor = dom.parent(at);
                        while let Some(id) = ancestor {
                            // 仅限额外预填。防止大量只问一次的规则各自登记整条长链。
                            const PREFILL_LIMIT: usize = 4096;
                            if id == anchor || cache.relative.len() >= PREFILL_LIMIT {
                                break;
                            }
                            cache.relative.insert((key, id), true);
                            ancestor = dom.parent(id);
                        }
                        found = true;
                        break;
                    }
                    pending.extend_from_slice(dom.children(at));
                }
                pending.clear();
                cache.relative_pending = pending;
                found
            }
        }
    }
}

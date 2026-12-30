//! What a selector reads beside its own element: what comes after it among its siblings, and
//! what its ancestors must have.

use super::{Combinator, Compound, MatchContext, MatchMemo, Pseudo, Selector};
use crate::css::scope::Reach;
use crate::css::styler::RuleKey;
use crate::dom::{Dom, NodeId};
use crate::fxhash::FxHashMap;

/// Minimal subject constraint guaranteeing any element matched by a selector holds this id or class.
pub(in crate::css) enum TargetedKey<'a> {
    Id(&'a str),
    Class(&'a str),
}

/// What a compound asks of the siblings after its element.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reads {
    /// Nothing.
    No,
    /// Only whether there is one (`:last-child`, `:only-child`).
    Edge,
    /// How many there are, or which of a kind (`:nth-last-child(2n)`, `:last-of-type`).
    Count,
    /// Something about some other element than the compound's own (`:is(.a .b:last-child)`).
    Elsewhere,
}

impl Compound {
    #[inline]
    pub(in crate::css) fn classes(&self) -> &[String] {
        &self.classes
    }

    /// Whether evaluating this compound on an element itself can differ between two siblings with
    /// identical tag, attributes, classes, inline style, and interactive/empty state.
    fn is_sibling_sensitive(&self, check_nested_combinators: bool) -> bool {
        self.reach != Reach::Own
            || self.pseudo.iter().any(|pseudo| match pseudo {
                Pseudo::Nth { .. }
                | Pseudo::Has(_)
                | Pseudo::Dir(_)
                | Pseudo::Scope
                | Pseudo::Host(_)
                | Pseudo::HostContext(_)
                | Pseudo::Slotted(_)
                | Pseudo::Part(_) => true,
                Pseudo::Not(list) | Pseudo::Is(list) | Pseudo::Where(list) => {
                    list.0.iter().any(|inner| {
                        inner.is_sibling_sensitive()
                            || (check_nested_combinators
                                && inner.parts.iter().any(|(c, comb)| {
                                    matches!(comb, Combinator::Next | Combinator::Subsequent)
                                        || c.is_sibling_sensitive(true)
                                }))
                    })
                }
                _ => false,
            })
    }

    fn reads_after(&self) -> Reads {
        let mut out = Reads::No;
        let mut note = |reads: Reads| {
            out = match (out, reads) {
                (Reads::Elsewhere, _) | (_, Reads::Elsewhere) => Reads::Elsewhere,
                (Reads::Count, _) | (_, Reads::Count) => Reads::Count,
                (Reads::Edge, _) | (_, Reads::Edge) => Reads::Edge,
                _ => Reads::No,
            };
        };
        for pseudo in &self.pseudo {
            match pseudo {
                Pseudo::Nth {
                    a,
                    b,
                    last: true,
                    of_type,
                    of,
                } => note(if *a == 0 && *b == 1 && !*of_type && of.is_none() {
                    Reads::Edge
                } else {
                    Reads::Count
                }),
                Pseudo::Not(list) | Pseudo::Is(list) | Pseudo::Where(list) => {
                    for selector in &list.0 {
                        for (compound, _) in &selector.parts {
                            let inner = compound.reads_after();
                            note(if selector.parts.len() > 1 && inner != Reads::No {
                                Reads::Elsewhere
                            } else {
                                inner
                            });
                        }
                    }
                }
                Pseudo::Nth { of: Some(list), .. }
                    if list
                        .0
                        .iter()
                        .any(|s| s.parts.iter().any(|(c, _)| c.reads_after() != Reads::No)) =>
                {
                    note(Reads::Elsewhere);
                }
                _ => {}
            }
        }
        out
    }
}

impl Selector {
    /// :has() 的相对分支向下查找，但其中的 :is(.a:last-child > span) 会向上回读
    /// .a 的后续兄弟。只在内层选择器实际跨过父子关系后才计入这种位置依赖。
    pub(super) fn reads_ancestor_position(&self) -> bool {
        fn reads(parts: &[(Compound, Combinator)], mut above: bool, relative: bool) -> bool {
            for (compound, hop) in parts {
                for pseudo in &compound.pseudo {
                    match pseudo {
                        Pseudo::Nth { last: true, .. } if above => return true,
                        Pseudo::Is(list)
                        | Pseudo::Not(list)
                        | Pseudo::Where(list)
                        | Pseudo::Nth { of: Some(list), .. }
                            if list.0.iter().any(|inner| reads(&inner.parts, above, false)) =>
                        {
                            return true;
                        }
                        _ => {}
                    }
                }
                above |= !relative && matches!(hop, Combinator::Child | Combinator::Descendant);
            }
            false
        }
        reads(&self.parts, false, true)
    }

    /// 仅当所有位置条件都作用于最终目标本身，才可根据该元素的样式差异剪枝。
    /// :is(.a .b:last-child) 的位置仍在目标上，:is(.a:last-child .b) 则不在。
    pub(in crate::css) fn positions_on_subject(&self) -> bool {
        fn local(selector: &Selector, subject: bool) -> bool {
            selector.relative.is_none()
                && selector.parts.iter().enumerate().all(|(at, (part, _))| {
                    let here = subject && at == 0;
                    part.reach == Reach::Own
                        && part.pseudo.iter().all(|pseudo| match pseudo {
                            Pseudo::Nth { of, .. } => here && of.is_none(),
                            Pseudo::Not(list) | Pseudo::Is(list) | Pseudo::Where(list) => {
                                list.0.iter().all(|inner| local(inner, here))
                            }
                            Pseudo::Has(_)
                            | Pseudo::Host(_)
                            | Pseudo::HostContext(_)
                            | Pseudo::Slotted(_)
                            | Pseudo::Part(_) => false,
                            _ => true,
                        })
                })
        }
        local(self, true)
    }

    /// The compounds of the selector that read what comes after their element among its
    /// siblings, as what each says of the element (the elements it could be), and whether it
    /// asks no more than whether anything does.
    pub(in crate::css) fn after_readers(&self) -> Vec<(Compound, bool)> {
        self.parts
            .iter()
            .filter_map(|(compound, _)| match compound.reads_after() {
                Reads::No => None,
                Reads::Edge => Some((compound.anchor(), true)),
                Reads::Count => Some((compound.anchor(), false)),
                Reads::Elsewhere => Some((Compound::default(), false)),
            })
            .collect()
    }

    /// The ids, classes and tags the elements above the subject must have for the selector to
    /// match: those of the compounds joined by descendant and child combinators, which are the
    /// subject's ancestors. Empty for a selector that reaches beyond its own tree.
    pub(in crate::css) fn ancestor_tokens(&self) -> Vec<u64> {
        use crate::css::bloom::{Kind, token};
        let mut out = Vec::new();
        if self.relative.is_some() || self.parts.iter().any(|(c, _)| c.reach != Reach::Own) {
            return out;
        }
        for pair in self.parts.windows(2) {
            match pair[0].1 {
                Combinator::Child | Combinator::Descendant => {}
                // A sibling combinator stays under the same parent, so any ancestor combinator
                // further to the left still constrains the subject's own ancestors.
                Combinator::Next | Combinator::Subsequent => continue,
                Combinator::None => break,
            }
            let ancestor = &pair[1].0;
            if let Some(tag) = &ancestor.tag {
                out.push(token(Kind::Tag, tag));
            }
            if let Some(id) = &ancestor.id {
                out.push(token(Kind::Id, id));
            }
            out.extend(ancestor.classes.iter().map(|c| token(Kind::Class, c)));
        }
        out
    }

    /// How many compounds the selector has.
    pub(in crate::css) fn part_count(&self) -> usize {
        self.parts.len()
    }

    /// Whether this selector can match differently for two siblings under the same parent that
    /// have identical tag, attributes, classes, inline style, and interactive/empty state.
    pub(in crate::css) fn is_sibling_sensitive(&self) -> bool {
        let Some((subject, combinator)) = self.parts.first() else {
            return false;
        };
        matches!(combinator, Combinator::Next | Combinator::Subsequent)
            || subject.is_sibling_sensitive(true)
    }

    /// Whether this selector can match differently for two elements with identical own data whose
    /// ancestor chains are structurally identical siblings (cousin style sharing), because a
    /// non-subject ancestor compound depends on sibling position, sibling combinators, `:has()`,
    /// `:dir()`, or `:scope`.
    pub(in crate::css) fn is_cousin_sensitive(&self) -> bool {
        self.parts.iter().skip(1).any(|(compound, combinator)| {
            matches!(combinator, Combinator::Next | Combinator::Subsequent)
                || compound.is_sibling_sensitive(true)
        })
    }

    /// Returns an id or class required on the subject compound when the selector stays strictly
    /// within its own tree and targets no pseudo-element; `None` if broader matching is possible.
    pub(in crate::css) fn targeted_subject_key(&self) -> Option<TargetedKey<'_>> {
        let (subject, _) = self.parts.first()?;
        if self
            .parts
            .iter()
            .any(|(c, _)| c.element.is_some() || c.foreign || c.reach != Reach::Own)
        {
            return None;
        }
        if let Some(id) = &subject.id {
            return Some(TargetedKey::Id(id));
        }
        subject
            .classes
            .first()
            .map(|class| TargetedKey::Class(class))
    }

    /// 仅本元素的标签、ID、类，不会在其他元素上读状态或属性。
    pub(in crate::css) fn local_key_only(&self) -> bool {
        self.relative.is_none()
            && matches!(self.parts.as_slice(),
                [(part, Combinator::None)] if part.reach == Reach::Own && part.pseudo.is_empty() && part.attrs.is_empty()
            )
    }

    /// What the subject must be — an id, `:root`, the rarest class, a tag, an attribute — for
    /// an index of rules to file it under.
    pub(in crate::css) fn key_with(&self, class_freq: &FxHashMap<&str, usize>) -> RuleKey<'_> {
        let Some((subject, _)) = self.parts.first() else {
            return RuleKey::Any;
        };
        if let Some(id) = &subject.id {
            return RuleKey::Id(id);
        }
        if subject.pseudo.iter().any(|p| matches!(p, Pseudo::Root)) {
            return RuleKey::Root;
        }
        if let Some(class) = subject
            .classes
            .iter()
            .min_by_key(|c| class_freq.get(c.as_str()).copied().unwrap_or(usize::MAX))
        {
            return RuleKey::Class(class);
        }
        if let Some(tag) = &subject.tag {
            return RuleKey::Tag(tag);
        }
        if let Some(attr) = subject.attrs.first()
            && attr.ns == super::AttrNs::None
            && !attr.name.bytes().any(|b| b.is_ascii_uppercase())
        {
            return RuleKey::Attr(&attr.name);
        }
        RuleKey::Any
    }

    /// Whether the combinators before the subject contain at most one backtracking axis
    /// (`Descendant` or `Subsequent`), so matching needs neither heap allocation nor state memo.
    pub(super) fn is_simple_chain(&self) -> bool {
        let mut axes = 0u8;
        for (_, combinator) in &self.parts[..self.parts.len().saturating_sub(1)] {
            if matches!(
                combinator,
                Combinator::Descendant | Combinator::Subsequent | Combinator::None
            ) {
                axes += 1;
                if axes > 1 {
                    return false;
                }
            }
        }
        true
    }

    /// 候选匹配自己的复合选择器之后，才可按左侧的 `:host` 跨越边界。
    pub(super) fn next_ancestor_candidate(
        &self,
        dom: &Dom,
        at: NodeId,
        part: usize,
    ) -> Option<NodeId> {
        if self.parts[part].0.reach == Reach::Own
            && self
                .parts
                .get(part + 1)
                .is_some_and(|(next, _)| next.reach == Reach::Host)
        {
            dom.parent_element(at)
        } else {
            self.step_out(dom, at, part)
        }
    }

    /// Matches parts `part + 1..` starting from `at` (which already matched `parts[part]`),
    /// without allocating a stack or touching `memo.states`.
    pub(super) fn match_simple_from(
        &self,
        dom: &Dom,
        mut at: NodeId,
        mut part: usize,
        matching: &MatchContext,
        memo: &mut MatchMemo,
    ) -> bool {
        let last = self.parts.len() - 1;
        while part < last {
            let next_part = part + 1;
            match self.parts[part].1 {
                Combinator::Child => {
                    let Some(next) = self.step_out(dom, at, part) else {
                        return false;
                    };
                    if !self.parts[next_part].0.matches(dom, next, matching, memo) {
                        return false;
                    }
                    at = next;
                    part = next_part;
                }
                Combinator::Next => {
                    let Some(next) = dom.sibling(at, -1, true) else {
                        return false;
                    };
                    if !self.parts[next_part].0.matches(dom, next, matching, memo) {
                        return false;
                    }
                    at = next;
                    part = next_part;
                }
                Combinator::Descendant | Combinator::None => {
                    let mut cur = self.step_out(dom, at, part);
                    while let Some(node) = cur {
                        if self.parts[next_part].0.matches(dom, node, matching, memo)
                            && (next_part == last
                                || self.match_simple_from(dom, node, next_part, matching, memo))
                        {
                            return true;
                        }
                        cur = self.next_ancestor_candidate(dom, node, next_part);
                    }
                    return false;
                }
                Combinator::Subsequent => {
                    let mut cur = dom.sibling(at, -1, true);
                    while let Some(node) = cur {
                        if self.parts[next_part].0.matches(dom, node, matching, memo)
                            && (next_part == last
                                || self.match_simple_from(dom, node, next_part, matching, memo))
                        {
                            return true;
                        }
                        cur = dom.sibling(node, -1, true);
                    }
                    return false;
                }
            }
        }
        true
    }
}

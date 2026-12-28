//! Static selector traversal: collecting combinators, pseudo-classes, anchors, `[style]` reads,
//! and sibling targets for incremental restyle reachability.

use super::{AttrSelector, Combinator, Compound, Pseudo, Reach, Selector};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Nesting {
    Top,
    /// 仅通过单一复合选择器的 :is()、:where()、:not() 留在最终目标上。
    SameSubject,
    Other,
}

/// What [`Selector::visit`] meets.
pub(in crate::css) enum Visit<'a> {
    /// The combinator a compound is joined to the one on its left by.
    Combinator(Combinator),
    /// How a relative selector (inside `:has()`) is joined to the element `:has()` is on.
    Relative(Combinator),
    Pseudo(&'a Pseudo),
    /// :has() 内层选择器向上回读的正向位置。of 过滤还依赖前面兄弟的属性。
    AncestorNth {
        filtered: bool,
    },
    /// A compound that is not the subject and has a pseudo-class whose answer is not on the
    /// element (`:has()`, `:empty`, `:active`): when the answer moves, so can the style of the
    /// elements the selector goes on to.
    Anchor(&'a Compound),
    /// A compound whose own element is evaluated against `:has(...)` (directly or through a
    /// single-compound `:not()`/`:is()`/`:where()`/`:host()`/`::slotted()`).
    HasSubject {
        compound: &'a Compound,
        propagates: bool,
        reads_following_siblings: bool,
        reads_ancestor_position: bool,
    },
    /// A compound whose own element is evaluated against `:empty`.
    EmptySubject(&'a Compound),
    /// 无论命名空间如何，按本地名登记属性依赖。仅直接目标上的读取可以局部刷新。
    Attribute {
        attr: &'a AttrSelector,
        local: bool,
        same_subject: bool,
    },
    /// 祖先、兄弟、作用域边界或嵌套选择器上的类名。
    ClassDependency(&'a str),
    /// A sibling element on the right side of a `+` or `~` combinator (`None` shape matches any
    /// element), with its optional direct parent shape (when bounded by `>`) and whether only the
    /// immediate next sibling is reached.
    SiblingTarget {
        shape: Option<&'a Compound>,
        parent: Option<&'a Compound>,
        next_only: bool,
    },
}

impl Selector {
    /// Calls `f` with everything the selector reads beside the element it is about, those
    /// inside `:is()`, `:not()`, `:where()`, `:has()`, `:host()`, `::slotted()` and
    /// `:nth-child(of …)` too; its second argument is whether it is inside a `:has()`. `subject`
    /// is whether the selector is about the element the rule styles, not one it is reached from.
    pub(in crate::css) fn visit(
        &self,
        subject: bool,
        in_has: bool,
        f: &mut dyn FnMut(Visit<'_>, bool),
    ) {
        self.visit_covered(subject, in_has, Nesting::Top, (false, false), false, f);
    }

    fn emit_sibling_target(
        &self,
        at: usize,
        compound: &Compound,
        combinator: Combinator,
        nested: bool,
        f: &mut dyn FnMut(Visit<'_>, bool),
    ) {
        if nested {
            f(
                Visit::SiblingTarget {
                    shape: None,
                    parent: None,
                    next_only: false,
                },
                false,
            );
            return;
        }
        let mut left = at;
        while left + 1 < self.parts.len()
            && matches!(
                self.parts[left].1,
                Combinator::Next | Combinator::Subsequent
            )
        {
            left += 1;
        }
        let next_only = matches!(combinator, Combinator::Next) && left == at + 1;
        let parent = (self.parts[left].1 == Combinator::Child && left + 1 < self.parts.len())
            .then(|| &self.parts[left + 1].0);
        f(
            Visit::SiblingTarget {
                shape: Some(compound),
                parent,
                next_only,
            },
            false,
        );
    }

    fn visit_covered(
        &self,
        subject: bool,
        in_has: bool,
        nesting: Nesting,
        (covered_has, covered_empty): (bool, bool),
        mut above: bool,
        f: &mut dyn FnMut(Visit<'_>, bool),
    ) {
        let nested = nesting != Nesting::Top;
        if let Some(relative) = self.relative {
            f(Visit::Relative(relative), in_has);
        }
        for (at, (compound, combinator)) in self.parts.iter().enumerate() {
            let subject = subject && at == 0;
            f(Visit::Combinator(*combinator), in_has);
            // 嵌套选择器及 ::slotted()、::part() 这类跨树选择器可读取规则目标之外的属性。
            let same_subject =
                subject && !in_has && nesting != Nesting::Other && compound.reach == Reach::Own;
            let local = same_subject && !nested;
            if !local {
                for class in &compound.classes {
                    f(Visit::ClassDependency(class), in_has);
                }
            }
            for attr in &compound.attrs {
                f(
                    Visit::Attribute {
                        attr,
                        local,
                        same_subject,
                    },
                    in_has,
                );
            }
            // :has() 内嵌的非相对选择器可从候选节点回溯到锚点以外的兄弟。
            if (!in_has || self.relative.is_none())
                && matches!(combinator, Combinator::Next | Combinator::Subsequent)
            {
                self.emit_sibling_target(at, compound, *combinator, nested, f);
            }
            if !subject && !in_has && compound.reads_state() {
                f(Visit::Anchor(compound), in_has);
            }
            if !in_has && !covered_has {
                compound.visit_has_subject(subject, nested, f);
            }
            if !in_has && !covered_empty && compound.reads_self(|p| matches!(p, Pseudo::Empty)) {
                f(Visit::EmptySubject(compound), in_has);
            }
            for pseudo in &compound.pseudo {
                f(Visit::Pseudo(pseudo), in_has);
                if above
                    && let Pseudo::Nth {
                        last: false, of, ..
                    } = pseudo
                {
                    f(
                        Visit::AncestorNth {
                            filtered: of.is_some(),
                        },
                        true,
                    );
                }
                match pseudo {
                    Pseudo::Has(list) => list.0.iter().for_each(|inner| {
                        inner.visit_covered(true, true, Nesting::Other, (true, true), false, f)
                    }),
                    Pseudo::Not(list)
                    | Pseudo::Is(list)
                    | Pseudo::Where(list)
                    | Pseudo::Host(Some(list))
                    | Pseudo::Slotted(list) => {
                        for inner in &list.0 {
                            let same_element = !in_has && inner.parts.len() == 1;
                            let nesting = if same_subject
                                && same_element
                                && matches!(
                                    pseudo,
                                    Pseudo::Not(_) | Pseudo::Is(_) | Pseudo::Where(_)
                                ) {
                                Nesting::SameSubject
                            } else {
                                Nesting::Other
                            };
                            inner.visit_covered(
                                subject,
                                in_has,
                                nesting,
                                (same_element, covered_empty || same_element),
                                above,
                                f,
                            );
                        }
                    }
                    Pseudo::Nth { of: Some(list), .. } | Pseudo::HostContext(list) => {
                        for inner in &list.0 {
                            inner.visit_covered(
                                subject,
                                in_has,
                                Nesting::Other,
                                (false, false),
                                above,
                                f,
                            );
                        }
                    }
                    _ => {}
                }
            }
            // 相对分支本身只向外查找。仅其中的复杂选择器能从候选节点向上回读。
            above |= in_has
                && self.relative.is_none()
                && matches!(combinator, Combinator::Child | Combinator::Descendant);
        }
    }

    pub(in crate::css) fn says(&self, f: &dyn Fn(&Pseudo) -> bool) -> bool {
        self.parts.iter().any(|(compound, _)| {
            compound.pseudo.iter().any(|p| {
                f(p) || match p {
                    Pseudo::Not(list)
                    | Pseudo::Is(list)
                    | Pseudo::Where(list)
                    | Pseudo::Has(list) => list.says(f),
                    Pseudo::Nth { of: Some(list), .. } => list.says(f),
                    _ => false,
                }
            })
        })
    }
}

// 任一分支可从兄弟开始即可，不能只看第一个分支，也不能把连续的 + 当成仅相邻一项。
fn has_sibling_branch(pseudo: &Pseudo) -> bool {
    matches!(pseudo, Pseudo::Has(list) if list.0.iter().any(|selector| {
        matches!(selector.relative, Some(Combinator::Next | Combinator::Subsequent))
    }))
}

impl Compound {
    fn visit_has_subject(&self, subject: bool, nested: bool, f: &mut dyn FnMut(Visit<'_>, bool)) {
        if !self.reads_self(|p| matches!(p, Pseudo::Has(_))) {
            return;
        }
        // 每一段独立记录。嵌套的复杂选择器、nth-child(of …) 和作用域边界保守传播。
        let conservative = nested || self.reach != Reach::Own;
        f(
            Visit::HasSubject {
                compound: self,
                propagates: !subject || conservative,
                reads_following_siblings: conservative || self.reads_self(has_sibling_branch),
                reads_ancestor_position: self.reads_self(|p| {
                    matches!(p, Pseudo::Has(list) if list.0.iter().any(Selector::reads_ancestor_position))
                }),
            },
            false,
        );
    }

    /// Whether this compound directly evaluates a pseudo matching `pred` on the same element
    /// (including through single-compound `:not()`/`:is()`/`:where()`/`:host()`/`::slotted()`).
    fn reads_self(&self, pred: fn(&Pseudo) -> bool) -> bool {
        self.pseudo.iter().any(|pseudo| {
            pred(pseudo)
                || match pseudo {
                    Pseudo::Not(list)
                    | Pseudo::Is(list)
                    | Pseudo::Where(list)
                    | Pseudo::Host(Some(list))
                    | Pseudo::Slotted(list) => list
                        .0
                        .iter()
                        .any(|inner| inner.parts.len() == 1 && inner.parts[0].0.reads_self(pred)),
                    _ => false,
                }
        })
    }

    /// Whether the compound, or a list in it, has a pseudo-class that reads state outside it.
    fn reads_state(&self) -> bool {
        self.pseudo.iter().any(|pseudo| match pseudo {
            Pseudo::Has(_)
            | Pseudo::Empty
            | Pseudo::Active
            | Pseudo::Hover
            | Pseudo::FocusWithin
            | Pseudo::PopoverOpen
            | Pseudo::Fullscreen => true,
            Pseudo::Not(list)
            | Pseudo::Is(list)
            | Pseudo::Where(list)
            | Pseudo::Nth { of: Some(list), .. }
            | Pseudo::Host(Some(list))
            | Pseudo::HostContext(list)
            | Pseudo::Slotted(list) => list
                .0
                .iter()
                .any(|inner| inner.parts.iter().any(|(part, _)| part.reads_state())),
            _ => false,
        })
    }
}

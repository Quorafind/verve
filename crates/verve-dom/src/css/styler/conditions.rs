//! 首次媒体条件翻转时才建立反向索引。规则只记录尚未通过的条件数，
//! 同一次环境更新先合并所有变化，再决定规则是否切换。

use super::{Environment, FxHashMap, MediaQuery, RuleEntry};
use std::sync::Arc;

#[derive(Clone, Copy)]
struct Conditional {
    rule: u32,
    missing: u32,
}

#[derive(Clone, Default)]
pub(super) struct Conditions {
    pub(super) queries: Vec<(MediaQuery, bool)>,
    rules: Vec<Conditional>,
    /// 每个条件对应的规则槽位。映射不随环境变化，克隆时只共享这部分。
    dependents: Option<Arc<[Vec<u32>]>>,
}

impl Conditions {
    pub(super) fn push(&mut self, index: usize) {
        // 与选择器桶采用相同的规则编号；首屏仍只需要每条条件规则 8 字节。
        self.rules.push(Conditional {
            rule: index as u32,
            missing: 0,
        });
    }

    pub(super) fn changes(
        &mut self,
        env: &Environment,
        entries: &[RuleEntry],
    ) -> Vec<(usize, bool)> {
        let mut touched = Vec::new();
        let mut flipped = false;
        for (id, (query, last)) in self.queries.iter_mut().enumerate() {
            let now = query.matches(env);
            if now == *last {
                continue;
            }
            *last = now;
            flipped = true;
            if let Some(dependents) = &self.dependents {
                for &slot in &dependents[id] {
                    let rule = &mut self.rules[slot as usize];
                    let was_active = rule.missing == 0;
                    if now {
                        rule.missing -= 1;
                    } else {
                        rule.missing += 1;
                    }
                    if was_active != (rule.missing == 0) {
                        touched.push(slot);
                    }
                }
            }
        }
        if !flipped {
            return Vec::new();
        }
        if self.dependents.is_none() {
            return self.build(env, entries);
        }
        // 不同条件可能指向同一规则，也可能在本轮互相抵消。按原始顺序输出，
        // 使反向跨断点能复用同一份匹配结果。
        touched.sort_unstable();
        touched.dedup();
        touched
            .into_iter()
            .filter_map(|slot| self.rules[slot as usize].change(entries))
            .collect()
    }

    fn build(&mut self, env: &Environment, entries: &[RuleEntry]) -> Vec<(usize, bool)> {
        let mut known: FxHashMap<_, _> = self
            .queries
            .iter()
            .enumerate()
            .map(|(id, (query, on))| (query.text(), (id, *on)))
            .collect();
        let mut dependents = vec![Vec::new(); self.queries.len()];
        let mut extra = Vec::new();
        let mut changes = Vec::new();
        for (slot, rule) in self.rules.iter_mut().enumerate() {
            for query in &entries[rule.rule as usize].rule.media {
                // 首屏按条件短路，可能未检查内层条件。已求值的条件沿用本轮结果。
                let (id, on) = *known.entry(query.text()).or_insert_with(|| {
                    let id = dependents.len();
                    let on = query.matches(env);
                    dependents.push(Vec::new());
                    extra.push((query.clone(), on));
                    (id, on)
                });
                // 同名内外条件在计数和反向表中都保留相同次数。
                dependents[id].push(slot as u32);
                rule.missing += u32::from(!on);
            }
            if let Some(change) = rule.change(entries) {
                changes.push(change);
            }
        }
        self.queries.extend(extra);
        self.dependents = Some(dependents.into());
        changes
    }
}

impl Conditional {
    fn change(self, entries: &[RuleEntry]) -> Option<(usize, bool)> {
        let index = self.rule as usize;
        let active = self.missing == 0;
        (active != entries[index].active()).then_some((index, active))
    }
}

#[cfg(test)]
mod tests {
    use crate::css::{Environment, Origin, Sheet, Styler};
    use crate::dom::Dom;
    use crate::fxhash::FxHashSet;

    fn env(width: f32, height: f32) -> Environment {
        Environment {
            width,
            height,
            ..Environment::default()
        }
    }

    /// 测试表的所有条件规则只匹配 body；逐条求值对照最终开关和失效目标。
    fn check(styler: &mut Styler, dom: &Dom, next: &Environment) {
        let expected: Vec<_> = styler
            .rules
            .iter()
            .map(|entry| entry.rule.media.iter().all(|query| query.matches(next)))
            .collect();
        let changed = styler
            .rules
            .iter()
            .zip(&expected)
            .any(|(r, &on)| r.active() != on);
        let nodes = styler.set_environment(next, dom).expect("author rules");
        let mut dirty = FxHashSet::default();
        if changed {
            dirty.insert(dom.body);
        }
        assert_eq!(nodes, dirty, "{next:?}");
        assert!(
            styler.rules.iter().map(|r| r.active()).eq(expected),
            "{next:?}"
        );
    }

    #[test]
    fn inactive_outer_query_can_reveal_an_unseen_condition_without_changing_rules() {
        let mut dom = Dom::new();
        dom.take_changes();
        let sheet = Sheet::parse(
            "@media (min-width: 700px) {
                @media (min-height: 500px) { body { left: 1px } }
             }",
        );
        let mut s = Styler::new(&[(Origin::Author, &sheet, dom.document)], &env(500., 400.));
        check(&mut s, &dom, &env(600., 400.));
        assert_eq!(s.media.queries.len(), 1);
        assert!(s.media.dependents.is_none());
        check(&mut s, &dom, &env(700., 400.));
        assert_eq!(s.media.queries.len(), 2);
        assert!(s.media.dependents.is_some());
        for (w, h) in [(600., 550.), (700., 500.), (600., 400.), (800., 800.)] {
            check(&mut s, &dom, &env(w, h));
        }
    }

    #[test]
    fn repeated_conditions_preferences_and_clones_follow_direct_evaluation() {
        let mut dom = Dom::new();
        dom.take_changes();
        let sheet = Sheet::parse(
            "@media (min-width: 700px) {
                body { top: 1px }
                @media (min-width: 700px) { body { left: 2px } }
                @media (prefers-color-scheme: dark) { body { right: 3px } }
             }
             @media (prefers-reduced-motion: reduce) { body { bottom: 4px } }
             @media (min-resolution: 2dppx) { body { opacity: 0.5 } }
             @media print { body { display: none } }",
        );
        let mut s = Styler::new(&[(Origin::Author, &sheet, dom.document)], &env(500., 440.));
        check(&mut s, &dom, &env(800., 440.));
        assert_eq!(s.media.queries.len(), 5);
        let mut other = s.clone();
        for i in 0..64 {
            let next = Environment {
                width: if i % 2 == 0 { 650. } else { 730. },
                dark: i & 2 != 0,
                reduced_motion: i & 4 != 0,
                print: i & 8 != 0,
                device_pixel_ratio: if i & 16 == 0 { 1. } else { 2. },
                ..env(500., 440.)
            };
            check(&mut s, &dom, &next);
            check(
                &mut other,
                &dom,
                &Environment {
                    dark: !next.dark,
                    width: 750.,
                    ..next
                },
            );
        }
    }
}

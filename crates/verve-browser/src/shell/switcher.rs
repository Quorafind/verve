//! 最近使用顺序只记录实际激活的标签。预览期间固定顺序，松开修饰键后再切换页面。
use std::cmp::Reverse;
use std::collections::HashMap;

use super::tabs::{TabInfo, Tabs};
use crate::workspace::Tier;

#[derive(Default)]
pub struct Recency {
    serial: u64,
    activations: HashMap<u64, u64>,
}

impl Recency {
    pub fn activated(&mut self, id: u64) {
        self.serial += 1;
        self.activations.insert(id, self.serial);
    }

    pub fn closed(&mut self, id: u64) {
        self.activations.remove(&id);
    }

    pub fn begin<T: TabInfo>(&self, scope: &Tabs<'_, T>) -> Option<TabCycle> {
        let active = scope.tabs.get(scope.active)?.meta();
        if !scope.tab_in_scope(scope.active) || matches!(active.tier, Tier::Peek { .. }) {
            return None;
        }
        // 启动后尚未激活的标签用持久化时间排在已访问标签之后。
        let mut candidates = scope
            .tabs
            .iter()
            .enumerate()
            .filter(|(i, _)| scope.tab_in_scope(*i))
            .map(|(_, tab)| tab.meta())
            .filter(|tab| !matches!(tab.tier, Tier::Peek { .. }))
            .collect::<Vec<_>>();
        if candidates.len() < 2 {
            return None;
        }
        candidates.sort_by_cached_key(|t| {
            Reverse((
                t.id == active.id,
                self.activations.get(&t.id).copied(),
                t.last_seen,
            ))
        });
        Some(TabCycle {
            space: scope.workspace.active,
            profile: active.profile,
            ids: candidates.into_iter().map(|t| t.id).collect(),
            selected: 0,
        })
    }
}

/// 仅保存稳定 ID。空间或账号切换后，旧选择立即失效。
pub struct TabCycle {
    space: u64,
    profile: u64,
    ids: Vec<u64>,
    selected: usize,
}

impl TabCycle {
    pub fn step(&mut self, backwards: bool) {
        let len = self.ids.len();
        self.selected = (self.selected + if backwards { len - 1 } else { 1 }) % len;
    }

    pub fn ids(&self) -> &[u64] {
        &self.ids
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn resolve<T: TabInfo>(&self, scope: &Tabs<'_, T>) -> Option<usize> {
        if self.space != scope.workspace.active
            || self.profile != scope.workspace.current().profile
            || scope.tabs.get(scope.active)?.meta().id != self.ids[0]
        {
            return None;
        }
        let i = scope.tab_index(self.ids[self.selected])?;
        (scope.tab_in_scope(i) && !matches!(scope.tabs[i].meta().tier, Tier::Peek { .. }))
            .then_some(i)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::tabs::TabMeta;
    use crate::workspace::Workspace;

    #[test]
    fn recent_order_filters_scope_and_resolves_after_reorder() {
        let mut workspace = Workspace::default();
        let profile = workspace.current().profile;
        let other = workspace.create_space("Work".into(), Some(profile));
        let first = TabMeta {
            id: 1,
            profile,
            space: workspace.active,
            tier: Tier::Today,
            last_seen: 3,
        };
        let mut tabs = [
            first,
            TabMeta {
                id: 2,
                last_seen: 9,
                ..first
            },
            TabMeta {
                id: 3,
                space: other,
                ..first
            },
            TabMeta {
                id: 4,
                profile: profile + 1,
                ..first
            },
            TabMeta {
                id: 5,
                tier: Tier::Peek { parent: 1 },
                ..first
            },
            TabMeta {
                id: 6,
                tier: Tier::Favorite(7),
                space: other,
                ..first
            },
        ];
        let mut recent = Recency::default();
        recent.activated(2);
        recent.activated(6);
        recent.activated(1);
        let scope = || Tabs {
            workspace: &workspace,
            tabs: &tabs,
            active: 0,
            fullscreen: false,
        };
        let mut cycle = recent.begin(&scope()).expect("three tabs");
        assert_eq!(cycle.ids(), [1, 6, 2]);
        cycle.step(true);
        assert_eq!(cycle.resolve(&scope()), Some(1));
        cycle.step(false);
        cycle.step(false);
        assert_eq!(cycle.resolve(&scope()), Some(5));
        tabs.swap(1, 5);
        assert_eq!(
            cycle.resolve(&Tabs {
                workspace: &workspace,
                tabs: &tabs,
                active: 0,
                fullscreen: false
            }),
            Some(1)
        );
        workspace.active = other;
        assert_eq!(
            cycle.resolve(&Tabs {
                workspace: &workspace,
                tabs: &tabs,
                active: 0,
                fullscreen: false
            }),
            None
        );
    }
}

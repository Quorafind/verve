//! 最近使用顺序只记录实际激活的标签。预览期间固定顺序，松开修饰键后再切换页面。
use std::cmp::Reverse;
use std::collections::HashMap;
use std::ops::Range;

use super::tabs::{TabInfo, Tabs};
use crate::workspace::Tier;

/// 切换器的全部状态。窗口只绘制 `preview`，并在松开修饰键或点击后激活返回的标签。
#[derive(Default)]
pub struct Switcher {
    recent: Recency,
    preview: Option<TabCycle>,
}

impl Switcher {
    pub fn is_open(&self) -> bool {
        self.preview.is_some()
    }

    pub fn preview(&self) -> Option<&TabCycle> {
        self.preview.as_ref()
    }

    pub fn activated(&mut self, id: u64) {
        self.preview = None;
        self.recent.activated(id);
    }

    pub fn closed(&mut self, id: u64) {
        self.preview = None;
        self.recent.closed(id);
    }

    /// 返回切换器此前是否打开。
    pub fn cancel(&mut self) -> bool {
        self.preview.take().is_some()
    }

    pub fn step<T: TabInfo>(&mut self, scope: &Tabs<'_, T>, backwards: bool) {
        if self.preview.is_none() {
            self.preview = self.recent.begin(scope);
        }
        if let Some(cycle) = &mut self.preview {
            cycle.step(backwards);
        }
    }

    /// 关闭切换器，返回要激活的标签。点击时传入所点的标签。
    pub fn confirm<T: TabInfo>(
        &mut self,
        scope: &Tabs<'_, T>,
        clicked: Option<u64>,
    ) -> Option<usize> {
        self.preview.take()?.resolve(scope, clicked)
    }
}

/// 预览页不参与切换。
fn candidate<T: TabInfo>(scope: &Tabs<'_, T>, id: u64) -> Option<usize> {
    let index = scope.tab_index(id)?;
    (scope.tab_in_scope(index) && !matches!(scope.tabs[index].meta().tier, Tier::Peek { .. }))
        .then_some(index)
}

#[derive(Default)]
struct Recency {
    serial: u64,
    activations: HashMap<u64, u64>,
}

impl Recency {
    fn activated(&mut self, id: u64) {
        self.serial += 1;
        self.activations.insert(id, self.serial);
    }

    fn closed(&mut self, id: u64) {
        self.activations.remove(&id);
    }

    fn begin<T: TabInfo>(&self, scope: &Tabs<'_, T>) -> Option<TabCycle> {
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
    fn step(&mut self, backwards: bool) {
        let len = self.ids.len();
        self.selected = (self.selected + if backwards { len - 1 } else { 1 }) % len;
    }

    pub fn ids(&self) -> &[u64] {
        &self.ids
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    /// 窗口高度放得下的几行，选中的一行尽量居中。
    pub fn rows(&self, height: f32) -> Range<usize> {
        let total = self.ids.len();
        let count = (((height - 84.) / 42.).clamp(1., 6.) as usize).min(total);
        let start = self.selected.saturating_sub(count / 2).min(total - count);
        start..start + count
    }

    /// 选中或点击的标签。每次都重新核对来源和范围，不使用绘制时的旧索引。
    pub fn resolve<T: TabInfo>(&self, scope: &Tabs<'_, T>, clicked: Option<u64>) -> Option<usize> {
        if self.space != scope.workspace.active
            || self.profile != scope.workspace.current().profile
            || scope.tabs.get(scope.active)?.meta().id != self.ids[0]
        {
            return None;
        }
        let id = match clicked {
            Some(id) => self.ids.contains(&id).then_some(id)?,
            None => self.ids[self.selected],
        };
        candidate(scope, id)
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
        assert_eq!(cycle.resolve(&scope(), None), Some(1));
        cycle.step(false);
        cycle.step(false);
        assert_eq!(cycle.resolve(&scope(), None), Some(5));
        tabs.swap(1, 5);
        assert_eq!(
            cycle.resolve(
                &Tabs {
                    workspace: &workspace,
                    tabs: &tabs,
                    active: 0,
                    fullscreen: false
                },
                None
            ),
            Some(1)
        );
        workspace.active = other;
        assert_eq!(
            cycle.resolve(
                &Tabs {
                    workspace: &workspace,
                    tabs: &tabs,
                    active: 0,
                    fullscreen: false
                },
                None
            ),
            None
        );
    }

    #[test]
    fn switching_keeps_preview_order_and_rechecks_clicked_tab() {
        let w = Workspace::default();
        let mut tabs: Vec<_> = (1..=9)
            .map(|id| TabMeta {
                id,
                space: w.active,
                profile: w.current().profile,
                tier: Tier::Today,
                last_seen: id,
            })
            .collect();
        let mut state = Switcher::default();
        state.activated(3);
        state.activated(1);
        let scope = Tabs {
            workspace: &w,
            tabs: &tabs,
            active: 0,
            fullscreen: false,
        };
        let mut cycle = state.recent.begin(&scope).unwrap();
        cycle.step(false);
        assert_eq!(cycle.resolve(&scope, None), Some(2));
        assert_eq!(cycle.rows(800.), 0..6);
        cycle.step(true);
        cycle.step(true);
        assert_eq!(cycle.rows(800.), 3..9);
        assert_eq!(cycle.rows(100.), 8..9);
        assert_eq!(cycle.resolve(&scope, Some(3)), Some(2));
        assert_eq!(cycle.resolve(&scope, Some(10)), None);
        tabs[2].tier = Tier::Peek { parent: 1 };
        let scope = Tabs {
            workspace: &w,
            tabs: &tabs,
            active: 0,
            fullscreen: false,
        };
        assert_eq!(cycle.resolve(&scope, Some(3)), None);
        state.preview = Some(cycle);
        state.closed(3);
        assert!(state.preview.is_none());
    }
}

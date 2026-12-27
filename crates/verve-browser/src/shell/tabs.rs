//! 宿主持有页面会话和视图。这里借用同一份标签列表，只读取选择和排序所需的元数据。

use crate::workspace::{SavedTab, Space, Tier, Workspace};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TabMeta {
    pub id: u64,
    pub space: u64,
    pub profile: u64,
    pub tier: Tier,
    pub last_seen: u64,
}

/// 提供当前元数据即可，不需要克隆会话、页面标题或地址。
pub trait TabInfo {
    fn meta(&self) -> TabMeta;
}

impl TabInfo for TabMeta {
    fn meta(&self) -> TabMeta {
        *self
    }
}

impl TabInfo for SavedTab {
    fn meta(&self) -> TabMeta {
        TabMeta {
            id: self.id,
            space: self.space,
            profile: self.profile,
            tier: self.tier,
            last_seen: self.last_seen,
        }
    }
}

impl TabMeta {
    fn in_space(self, space: &Space) -> bool {
        self.profile == space.profile
            && (self.space == space.id || matches!(self.tier, Tier::Favorite(_)))
    }
}

/// 返回的索引只在标签顺序不变时有效，跨操作引用应使用稳定的标签 ID。
pub struct Tabs<'a, T> {
    pub workspace: &'a Workspace,
    pub tabs: &'a [T],
    /// 关闭当前标签后可短暂等于列表长度，表示尚未选择新标签。
    pub active: usize,
    pub fullscreen: bool,
}

impl<T: TabInfo> Tabs<'_, T> {
    /// 按 ID 在全部空间查找，操作当前空间前还需检查作用域。
    pub fn tab_index(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.meta().id == id)
    }

    pub fn tab_in_scope(&self, index: usize) -> bool {
        self.tabs
            .get(index)
            .is_some_and(|t| t.meta().in_space(self.workspace.current()))
    }

    pub fn favorite_index(&self, id: u64) -> Option<usize> {
        let profile = self.workspace.current().profile;
        self.tabs.iter().position(|t| {
            let tab = t.meta();
            tab.profile == profile && tab.tier == Tier::Favorite(id)
        })
    }

    /// 按收藏、固定（含文件夹）、Today 的顺序切换，组内保留拖放顺序。
    pub fn current_indices(&self) -> Vec<usize> {
        let space = self.workspace.current();
        let mut indices = (0..self.tabs.len())
            .filter(|&i| {
                let tab = self.tabs[i].meta();
                tab.in_space(space) && !matches!(tab.tier, Tier::Peek { .. })
            })
            .collect::<Vec<_>>();
        indices.sort_by_key(|&i| match self.tabs[i].meta().tier {
            Tier::Favorite(id) => (0, self.workspace.favorites.iter().position(|f| f.id == id)),
            Tier::Pinned(folder) => (
                1,
                folder.and_then(|id| space.folders.iter().position(|f| f.id == id)),
            ),
            _ => (2, None),
        });
        indices
    }

    /// 优先恢复已选标签。没有有效选择时，收藏入口不抢占新空间的起始页。
    pub fn space_selection(&self) -> Option<usize> {
        let space = self.workspace.current();
        space
            .selected
            .and_then(|id| self.tab_index(id))
            .filter(|&i| self.tab_in_scope(i))
            .or_else(|| {
                self.tabs
                    .iter()
                    .map(TabInfo::meta)
                    .enumerate()
                    .filter(|(_, tab)| {
                        tab.in_space(space) && !matches!(tab.tier, Tier::Favorite(_))
                    })
                    .max_by_key(|(_, tab)| tab.last_seen)
                    .map(|(i, _)| i)
            })
    }

    /// 移除标签后保留仍有效的选择，否则找最靠近旧位置的标签。
    pub fn nearby_selection(&self, old: usize) -> Option<usize> {
        if self.tab_in_scope(self.active) {
            return Some(self.active);
        }
        self.current_indices()
            .into_iter()
            .min_by_key(|i| i.abs_diff(old))
    }

    /// 离开固定标签时先回到最近的 Today，全部固定时再按最近使用时间选择。
    pub fn after_leaving_fixed(&self, index: usize) -> Option<usize> {
        self.current_indices()
            .into_iter()
            .filter(|&i| i != index)
            .max_by_key(|&i| {
                let tab = self.tabs[i].meta();
                (!tab.tier.fixed(), tab.last_seen)
            })
    }

    pub fn peek_parent(&self) -> Option<u64> {
        match self.tabs.get(self.active)?.meta().tier {
            Tier::Peek { parent } => Some(parent),
            _ => None,
        }
    }

    /// 预览覆盖在原页面上方，底层分屏是否激活仍由原页面决定。
    pub fn base_id(&self) -> Option<u64> {
        let tab = self.tabs.get(self.active)?.meta();
        Some(match tab.tier {
            Tier::Peek { parent } => parent,
            _ => tab.id,
        })
    }

    pub fn split_active(&self) -> bool {
        !self.fullscreen
            && self
                .base_id()
                .is_some_and(|id| self.workspace.current().split.contains(id))
    }

    pub fn tab_visible(&self, index: usize) -> bool {
        if !self.tab_in_scope(index) {
            return false;
        }
        if index == self.active {
            return true;
        }
        if self.fullscreen {
            return false;
        }
        let id = self.tabs[index].meta().id;
        self.peek_parent() == Some(id)
            || (self.split_active() && self.workspace.current().split.contains(id))
    }
}

impl Workspace {
    /// 只记住常驻标签。侧栏会单独显示折叠文件夹里的当前页，无需改变折叠偏好。
    pub fn remember_selection(&mut self, tab: TabMeta) {
        if !matches!(tab.tier, Tier::Peek { .. }) {
            self.current_mut().selected = Some(tab.id);
        }
    }

    pub fn reveal_folder(&mut self, tier: Tier) {
        if let Tier::Pinned(Some(id)) = tier
            && let Some(folder) = self.current_mut().folders.iter_mut().find(|f| f.id == id)
        {
            folder.collapsed = false;
        }
    }
}

/// `slot` 是移动前的插入缝隙，允许在最后一个标签之后。原地移动，保持活动标签身份。
pub fn move_tab_to_slot<T>(tabs: &mut [T], active: &mut usize, from: usize, slot: usize) -> bool {
    if from >= tabs.len() {
        return false;
    }
    let slot = slot.min(tabs.len());
    let to = slot - usize::from(slot > from);
    if from == to {
        return false;
    }
    if from < to {
        tabs[from..=to].rotate_left(1);
    } else {
        tabs[to..=from].rotate_right(1);
    }
    if *active == from {
        *active = to;
    } else if from < *active && *active <= to {
        *active -= 1;
    } else if to <= *active && *active < from {
        *active += 1;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::Favorite;

    fn tab(workspace: &Workspace, id: u64, tier: Tier) -> TabMeta {
        TabMeta {
            id,
            tier,
            space: workspace.active,
            profile: workspace.current().profile,
            last_seen: id,
        }
    }

    fn scope<'a>(
        workspace: &'a Workspace,
        tabs: &'a [TabMeta],
        active: usize,
    ) -> Tabs<'a, TabMeta> {
        Tabs {
            workspace,
            tabs,
            active,
            fullscreen: false,
        }
    }

    #[test]
    fn ordering_is_stable_and_only_favorites_cross_spaces_in_the_same_profile() {
        let mut w = Workspace::default();
        let profile = w.current().profile;
        let other = w.create_space("Work".into(), Some(profile));
        let separate = w.create_profile("Separate".into());
        let first = w.create_folder("First".into());
        let second = w.create_folder("Second".into());
        w.favorites.extend([7, 5].map(|id| Favorite {
            id,
            title: String::new(),
            url: String::new(),
        }));
        let tabs = [
            tab(&w, 1, Tier::Today),
            tab(&w, 2, Tier::Pinned(Some(second))),
            TabMeta {
                profile: separate,
                ..tab(&w, 3, Tier::Favorite(5))
            },
            tab(&w, 4, Tier::Favorite(5)),
            tab(&w, 5, Tier::Pinned(None)),
            TabMeta {
                space: other,
                ..tab(&w, 6, Tier::Favorite(7))
            },
            tab(&w, 7, Tier::Pinned(Some(first))),
            tab(&w, 8, Tier::Today),
            TabMeta {
                space: other,
                ..tab(&w, 9, Tier::Today)
            },
            tab(&w, 10, Tier::Peek { parent: 1 }),
        ];
        let s = scope(&w, &tabs, 0);
        assert_eq!(s.current_indices(), [5, 3, 4, 6, 1, 0, 7]);
        assert_eq!(s.favorite_index(5), Some(3));
        assert_eq!(s.favorite_index(7), Some(5));
        assert_eq!(s.tab_index(9), Some(8));
        assert!(!s.tab_in_scope(8));
        assert!(s.tab_in_scope(9));
        assert!(!s.tab_in_scope(10));
    }

    #[test]
    fn selection_prefers_saved_then_recent_and_leaving_fixed_prefers_today() {
        let mut w = Workspace::default();
        let folder = w.create_folder("Pinned".into());
        w.current_mut().folders[0].collapsed = true;
        let tabs = [
            tab(&w, 8, Tier::Favorite(9)),
            tab(&w, 5, Tier::Pinned(Some(folder))),
            tab(&w, 6, Tier::Pinned(None)),
            tab(&w, 2, Tier::Today),
        ];
        assert_eq!(scope(&w, &tabs[..1], 1).space_selection(), None);
        w.current_mut().selected = Some(99);
        assert_eq!(scope(&w, &tabs, 0).space_selection(), Some(2));
        w.remember_selection(tabs[1]);
        assert!(w.current().folders[0].collapsed);
        w.reveal_folder(tabs[1].tier);
        assert!(!w.current().folders[0].collapsed);
        w.remember_selection(tab(&w, 9, Tier::Peek { parent: 5 }));
        assert_eq!(scope(&w, &tabs, 0).space_selection(), Some(1));
        assert_eq!(scope(&w, &tabs, 1).after_leaving_fixed(1), Some(3));
        assert_eq!(scope(&w, &tabs[..3], 1).after_leaving_fixed(1), Some(0));
        assert_eq!(scope(&w, &tabs, 0).nearby_selection(3), Some(0));
        assert_eq!(scope(&w, &tabs, 4).nearby_selection(4), Some(3));
        assert_eq!(scope(&w, &[], 0).nearby_selection(0), None);
    }

    #[test]
    fn peek_keeps_parent_split_visible_until_fullscreen() {
        let mut w = Workspace::default();
        assert!(w.current_mut().split.insert(1, 2, false));
        let tabs = [
            tab(&w, 1, Tier::Today),
            tab(&w, 2, Tier::Pinned(None)),
            tab(&w, 3, Tier::Today),
            tab(&w, 4, Tier::Peek { parent: 2 }),
        ];
        let mut s = scope(&w, &tabs, 3);
        assert_eq!(s.base_id(), Some(2));
        assert!(s.split_active());
        assert_eq!(
            [0, 1, 2, 3].map(|i| s.tab_visible(i)),
            [true, true, false, true]
        );
        s.fullscreen = true;
        assert!(!s.split_active());
        assert_eq!(
            [0, 1, 2, 3].map(|i| s.tab_visible(i)),
            [false, false, false, true]
        );
        s.fullscreen = false;
        s.active = 2;
        assert!(!s.split_active());
        assert!(!s.tab_visible(1));
        s.active = tabs.len();
        assert_eq!(s.base_id(), None);
        assert!(!s.tab_visible(0));
    }

    #[test]
    fn reorder_preserves_identity_and_relative_order_for_all_slots() {
        for len in 0..=6 {
            let original: Vec<usize> = (0..len).collect();
            for from in 0..=len {
                for slot in (0..=len).chain([usize::MAX]) {
                    for initial in 0..=len {
                        let mut expected = original.clone();
                        if from < len {
                            let item = expected.remove(from);
                            expected.insert(slot.min(len) - usize::from(slot > from), item);
                        }
                        let mut actual = original.clone();
                        let mut active = initial;
                        let moved = move_tab_to_slot(&mut actual, &mut active, from, slot);
                        assert_eq!(moved, original != expected);
                        assert_eq!(actual, expected);
                        assert_eq!(actual.get(active), original.get(initial));
                        if initial == len {
                            assert_eq!(active, initial);
                        }
                    }
                }
            }
        }
    }
}

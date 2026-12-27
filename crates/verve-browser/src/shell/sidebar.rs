//! 当前空间侧栏的可见行和拖放区域。行索引只用于本次绘制，事件保存稳定的标签 ID。
use super::commands::Action;
use super::tabs::{TabInfo, Tabs};
use crate::workspace::Tier;
use std::collections::HashMap;

const COMPACT_COLUMNS: usize = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Row {
    Header(Section, usize),
    Apps(usize, [Option<usize>; COMPACT_COLUMNS]),
    Folder(usize, usize),
    Tab(usize),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Section {
    Favorites,
    Pinned,
    Today,
}

impl Row {
    pub fn is_active(&self, browser: &Tabs<'_, impl TabInfo>) -> bool {
        match self {
            Self::Tab(i) => browser.sidebar_active(*i),
            Self::Apps(_, instances) => instances
                .iter()
                .flatten()
                .any(|&i| browser.sidebar_active(i)),
            _ => false,
        }
    }
}

impl<T: TabInfo> Tabs<'_, T> {
    /// 同一个标签拖回收藏区不会取消收藏。放下前重新核对当前空间与文件夹。
    pub fn section_drop(&self, id: u64, section: Section, folder: Option<u64>) -> Option<Action> {
        let tab = self.tabs[self.scoped_index(id)?].meta();
        if matches!(tab.tier, Tier::Peek { .. }) {
            return None;
        }
        match section {
            Section::Favorites => {
                (!matches!(tab.tier, Tier::Favorite(_))).then_some(Action::Favorite(id))
            }
            Section::Pinned => {
                if let Some(folder) = folder {
                    self.workspace
                        .current()
                        .folders
                        .iter()
                        .find(|f| f.id == folder)?;
                }
                Some(Action::Tier(id, Tier::Pinned(folder)))
            }
            Section::Today => Some(Action::Tier(id, Tier::Today)),
        }
    }

    pub fn sidebar_active(&self, i: usize) -> bool {
        self.tabs
            .get(i)
            .is_some_and(|tab| self.active == i || self.peek_parent() == Some(tab.meta().id))
    }

    pub fn favorite_columns(&self) -> usize {
        if self.workspace.experiments.compact_favorites {
            COMPACT_COLUMNS
        } else {
            2
        }
    }

    /// 一次遍历按当前账号分组。不为隐藏的标签复制网页标题或借用其页面会话。
    pub fn sidebar_rows(&self) -> Vec<Row> {
        let space = self.workspace.current();
        let mut apps = HashMap::new();
        let mut pinned = Vec::new();
        let mut folders = HashMap::<u64, Vec<Row>>::new();
        let mut today = Vec::new();
        for (i, t) in self
            .tabs
            .iter()
            .map(TabInfo::meta)
            .enumerate()
            .filter(|(_, t)| t.profile == space.profile)
        {
            match t.tier {
                Tier::Favorite(id) => {
                    apps.insert(id, i);
                }
                _ if t.space != space.id => {}
                Tier::Pinned(None) => pinned.push(Row::Tab(i)),
                Tier::Pinned(Some(id)) => folders.entry(id).or_default().push(Row::Tab(i)),
                Tier::Today => today.push(Row::Tab(i)),
                Tier::Peek { .. } => {}
            }
        }
        let favorites = &self.workspace.favorites;
        let mut rows = vec![Row::Header(Section::Favorites, favorites.len())];
        let columns = self.favorite_columns();
        for (i, group) in favorites.chunks(columns).enumerate() {
            let instances =
                std::array::from_fn(|at| group.get(at).and_then(|f| apps.get(&f.id).copied()));
            rows.push(Row::Apps(i * columns, instances));
        }
        rows.push(Row::Header(
            Section::Pinned,
            pinned.len() + folders.values().map(Vec::len).sum::<usize>(),
        ));
        rows.extend(pinned);
        for (i, f) in space.folders.iter().enumerate() {
            let tabs = folders.remove(&f.id).unwrap_or_default();
            rows.push(Row::Folder(i, tabs.len()));
            // 保留当前页或 Peek 来源，切换标签后自动收起，不改变文件夹的保存状态。
            rows.extend(
                tabs.into_iter()
                    .filter(|row| !f.collapsed || row.is_active(self)),
            );
        }
        rows.push(Row::Header(Section::Today, today.len()));
        rows.extend(today);
        rows
    }
}

pub fn favorite_label(f: &crate::workspace::Favorite) -> (String, String) {
    let label = if f.title.is_empty() || f.title == f.url {
        url::Url::parse(&f.url)
            .ok()
            .and_then(|u| {
                u.host_str()
                    .map(|s| s.trim_start_matches("www.").to_owned())
            })
            .unwrap_or_else(|| "Start".to_owned())
    } else {
        f.title.clone()
    };
    let initial = label
        .chars()
        .find(|c| c.is_alphanumeric())
        .unwrap_or('V')
        .to_uppercase()
        .to_string();
    (label, initial)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabDrop {
    Before,
    After,
    Split { left: bool },
}

/// 上下边始终用于排序。只有在行中部靠左或靠右拖放时才创建分屏。
pub fn tab_drop([x, y]: [f32; 2], [width, height]: [f32; 2], can_split: bool) -> TabDrop {
    let left = x < width * 0.5;
    if can_split && x.min(width - x) < 36. && (y - height * 0.5).abs() < height * 0.29 {
        TabDrop::Split { left }
    } else if y >= height * 0.5 {
        TabDrop::After
    } else {
        TabDrop::Before
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::tabs::TabMeta;
    use crate::workspace::{Favorite, Workspace};

    #[test]
    fn expanded_rows_follow_tab_switching_and_collapsed_rows_keep_peek_source() {
        let mut w = Workspace::default();
        let folder = w.create_folder("Work".into());
        w.favorites.extend([7, 5, 1].map(|id| Favorite {
            id,
            url: String::new(),
            title: String::new(),
        }));
        let tab = |id, tier| TabMeta {
            id,
            tier,
            profile: w.current().profile,
            space: w.current().id,
            last_seen: 0,
        };
        let tabs = [
            tab(1, Tier::Today),
            tab(2, Tier::Pinned(Some(folder))),
            TabMeta {
                space: 999,
                ..tab(3, Tier::Favorite(5))
            },
            tab(4, Tier::Pinned(None)),
            TabMeta {
                profile: 999,
                ..tab(5, Tier::Favorite(7))
            },
            tab(6, Tier::Pinned(Some(folder))),
            tab(7, Tier::Peek { parent: 2 }),
            TabMeta {
                space: 999,
                ..tab(8, Tier::Today)
            },
        ];
        let scope = Tabs {
            workspace: &w,
            tabs: &tabs,
            active: 6,
            fullscreen: false,
        };
        let rows = scope.sidebar_rows();
        let mut indices = Vec::new();
        for row in rows {
            match row {
                Row::Tab(i) => indices.push(i),
                Row::Apps(_, instances) => indices.extend(instances.into_iter().flatten()),
                _ => {}
            }
        }
        assert_eq!(indices, scope.current_indices());
        assert_eq!(indices, [2, 3, 1, 5, 0]);
        assert_eq!(scope.section_drop(3, Section::Favorites, None), None);
        assert_eq!(scope.section_drop(7, Section::Today, None), None);
        assert_eq!(scope.section_drop(8, Section::Favorites, None), None);
        assert_eq!(scope.section_drop(1, Section::Pinned, Some(999)), None);
        assert_eq!(
            scope.section_drop(1, Section::Pinned, Some(folder)),
            Some(Action::Tier(1, Tier::Pinned(Some(folder))))
        );
        w.current_mut().folders[0].collapsed = true;
        w.experiments.compact_favorites = true;
        let scope = Tabs {
            workspace: &w,
            tabs: &tabs,
            active: 6,
            fullscreen: false,
        };
        let rows = scope.sidebar_rows();
        assert_eq!(rows[1], Row::Apps(0, [None, Some(2), None, None]));
        assert!(rows.contains(&Row::Folder(0, 2)));
        assert!(!rows.contains(&Row::Tab(5)));
        assert_eq!(
            rows.iter().find(|row| row.is_active(&scope)),
            Some(&Row::Tab(1))
        );
    }

    #[test]
    fn favorite_label_uses_host_or_first_alphanumeric_character() {
        let mut favorite = Favorite {
            id: 1,
            title: String::new(),
            url: "https://www.example.org/foo".into(),
        };
        assert_eq!(
            favorite_label(&favorite),
            ("example.org".into(), "E".into())
        );
        favorite.title = "✨ 书签".into();
        assert_eq!(favorite_label(&favorite), ("✨ 书签".into(), "书".into()));
    }

    #[test]
    fn edges_keep_sorting_at_corners() {
        let hit = |x, y, split| tab_drop([x, y], [200., 32.], split);
        assert_eq!(hit(2., 2., true), TabDrop::Before);
        assert_eq!(hit(198., 30., true), TabDrop::After);
        assert_eq!(hit(2., 15., true), TabDrop::Split { left: true });
        assert_eq!(hit(198., 16., true), TabDrop::Split { left: false });
        assert_eq!(hit(36., 16., true), TabDrop::After);
        assert_eq!(hit(2., 15., false), TabDrop::Before);
    }
}

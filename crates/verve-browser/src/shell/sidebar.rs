//! 当前空间侧栏的可见行和拖放区域。行索引只用于本次绘制，事件保存稳定的标签 ID。
mod menu;
mod sites;
mod split;

use super::commands::Action;
use super::components::Component;
use super::icons::ChromeIcon;
use super::tabs::{TabInfo, Tabs};
use crate::workspace::{FolderNode, Space, SpaceColor, Tier, Workspace};
use std::collections::HashMap;

pub use menu::{MenuEntry, MenuKey, MenuKind, SidebarMenu, Slider};
pub use sites::{QUICK_LINKS, QuickLink, SiteBadge, site_badge};
pub use split::SplitRow;

/// 两个宿主均按整行虚拟化。行内上下留白要算在相同的滚动步长中。
pub const ROW_HEIGHT: f32 = 42.;
pub const ITEM_HEIGHT: f32 = 36.;
pub const GUTTER: f32 = 8.;
const COMPACT_COLUMNS: usize = 4;

/// 仅为可见的资料库和新建按钮留出宽度及间隙。空间多时始终显示当前位置。
pub fn visible_spaces(workspace: &Workspace, sidebar_width: f32) -> &[Space] {
    let buttons = Component::Spaces
        .controls()
        .iter()
        .filter(|&&c| workspace.components.control_visible(c))
        .count() as f32;
    let size = ((sidebar_width - 2. * GUTTER - 34. * buttons) / 32.)
        .floor()
        .max(1.) as usize;
    let spaces = &workspace.spaces;
    let index = spaces
        .iter()
        .position(|s| s.id == workspace.active)
        .unwrap_or_default();
    let first = index
        .saturating_sub(size / 2)
        .min(spaces.len().saturating_sub(size));
    &spaces[first..(first + size).min(spaces.len())]
}

pub fn space_icon(space: &Space) -> ChromeIcon {
    match space.color {
        SpaceColor::Iris => ChromeIcon::Home,
        SpaceColor::Lagoon => ChromeIcon::Layers,
        SpaceColor::Pine => ChromeIcon::Sparkles,
        SpaceColor::Clay => ChromeIcon::Folder,
        SpaceColor::Rose => ChromeIcon::Star,
        SpaceColor::Slate => ChromeIcon::Terminal,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Row {
    Header(Section, usize),
    Apps(usize, [Option<usize>; COMPACT_COLUMNS]),
    Folder(usize, usize),
    Split(SplitRow),
    Tab(usize),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Section {
    Favorites,
    Pinned,
    Today,
}

/// 按停靠顺序合并相邻的虚拟列表，保留每行的右键目标。折叠目录和分屏仍由
/// sidebar_rows 决定归属，避免不同宿主为组合标签重复推断分组。
pub fn component_rows(rows: &[Row], sections: &[Component]) -> Vec<(Component, Row)> {
    let start = |section| {
        rows.iter()
            .position(|row| matches!(row, Row::Header(s, _) if *s == section))
            .unwrap_or(rows.len())
    };
    let tabs = start(Section::Today);
    let pinned = start(Section::Pinned).min(tabs);
    let mut result = Vec::new();
    for &component in sections {
        let group = match component {
            Component::Favorites => &rows[..pinned],
            Component::Pinned => &rows[pinned..tabs],
            Component::Tabs => &rows[tabs..],
            _ => continue,
        };
        result.extend(group.iter().map(|&row| (component, row)));
    }
    result
}

impl Row {
    pub fn is_active(&self, browser: &Tabs<'_, impl TabInfo>) -> bool {
        match self {
            Self::Tab(i) => browser.sidebar_active(*i),
            Self::Split(group) => group.active(browser),
            Self::Apps(_, instances) => {
                !browser.split_active()
                    && instances
                        .iter()
                        .flatten()
                        .any(|&i| browser.sidebar_active(i))
            }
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
            3
        }
    }

    /// 一次遍历按当前账号分组。不为隐藏的标签复制网页标题或借用其页面会话。
    pub fn sidebar_rows(&self) -> Vec<Row> {
        let space = self.workspace.current();
        let order = space.folder_order().unwrap_or_default();
        let split = self.split_row(&order);
        let mut apps = HashMap::new();
        let mut pinned = Vec::new();
        let mut folders = HashMap::<u64, Vec<Row>>::new();
        let mut today = Vec::new();
        if let Some(group) = split.filter(|group| group.anchor().is_none()) {
            // 全为收藏时没有普通标签可替换，组入口放在当前空间名下。
            pinned.push(Row::Split(group));
        }
        for (i, t) in self
            .tabs
            .iter()
            .map(TabInfo::meta)
            .enumerate()
            .filter(|(_, t)| t.profile == space.profile)
        {
            if let Tier::Favorite(id) = t.tier {
                apps.insert(id, i);
                continue;
            }
            if t.space != space.id {
                continue;
            }
            let row = match split {
                Some(group) if group.anchor() == Some(i) => Row::Split(group),
                Some(group) if group.members().contains(&i) => continue,
                _ => Row::Tab(i),
            };
            match t.tier {
                Tier::Pinned(None) => pinned.push(row),
                Tier::Pinned(Some(id)) => folders.entry(id).or_default().push(row),
                Tier::Today => today.push(row),
                Tier::Peek { .. } | Tier::Favorite(_) => {}
            }
        }
        let favorites = &self.workspace.favorites;
        let mut rows = Vec::new();
        if favorites.is_empty() {
            rows.push(Row::Header(Section::Favorites, 0));
        }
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
        self.append_folders(&mut rows, folders, &order);
        rows.push(Row::Header(Section::Today, today.len()));
        rows.extend(today);
        rows
    }

    fn append_folders(
        &self,
        rows: &mut Vec<Row>,
        mut folders: HashMap<u64, Vec<Row>>,
        order: &[FolderNode<'_>],
    ) {
        if order.is_empty() {
            return;
        }
        // 子树在先序中连续。用前缀和统计折叠目录下的全部标签，避免逐层重复扫描。
        let mut counts = vec![0; order.len() + 1];
        let mut active = None;
        for (i, node) in order.iter().enumerate() {
            counts[i + 1] = counts[i];
            if let Some(tabs) = folders.get(&node.folder.id) {
                counts[i + 1] += tabs.len();
                if tabs.iter().any(|row| row.is_active(self)) {
                    active = Some(i);
                }
            }
        }
        let mut folded_until = 0;
        for (i, node) in order.iter().enumerate() {
            // 折叠路径只临时显示当前页或 Peek 来源及其祖先，不改动用户的折叠状态。
            if i < folded_until && !active.is_some_and(|at| (i..node.end).contains(&at)) {
                continue;
            }
            if node.folder.collapsed {
                folded_until = folded_until.max(node.end);
            }
            rows.push(Row::Folder(node.index, counts[node.end] - counts[i]));
            if let Some(tabs) = folders.remove(&node.folder.id) {
                rows.extend(
                    tabs.into_iter()
                        .filter(|row| i >= folded_until || row.is_active(self)),
                );
            }
        }
    }
}

pub fn favorite_label(f: &crate::workspace::Favorite) -> String {
    if f.title.is_empty() || f.title == f.url {
        url::Url::parse(&f.url)
            .ok()
            .and_then(|u| {
                u.host_str()
                    .map(|s| s.trim_start_matches("www.").to_owned())
            })
            .unwrap_or_else(|| "Start".to_owned())
    } else {
        f.title.clone()
    }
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
    fn panel_order_tracks_tiles_without_a_header_and_nested_folder_rows() {
        use Component::{Favorites, Pinned, Tabs};
        let rows = [
            Row::Apps(0, [Some(1), None, None, None]),
            Row::Header(Section::Pinned, 1),
            Row::Folder(0, 1),
            Row::Tab(0),
            Row::Header(Section::Today, 1),
            Row::Tab(2),
        ];
        assert_eq!(
            component_rows(&rows, &[Tabs, Favorites]),
            [(Tabs, rows[4]), (Tabs, rows[5]), (Favorites, rows[0])]
        );
        let original = component_rows(&rows, &[Favorites, Pinned, Tabs]);
        assert_eq!(original[2], (Pinned, rows[2]));
        assert_eq!(
            original.into_iter().map(|(_, row)| row).collect::<Vec<_>>(),
            rows
        );
        assert!(component_rows(&[], &[Favorites, Tabs]).is_empty());
    }

    #[test]
    fn nested_folders_preserve_keyboard_order_and_only_expose_the_active_path() {
        let mut w = Workspace::default();
        let root = w.create_folder("Root".into());
        let other = w.create_folder("Other".into());
        let child = w.create_subfolder(root, "Child").unwrap();
        let sibling = w.create_subfolder(root, "Sibling").unwrap();
        let leaf = w.create_subfolder(child, "Leaf").unwrap();
        let tab = |id, tier| TabMeta {
            id,
            tier,
            profile: w.current().profile,
            space: w.active,
            last_seen: 0,
        };
        let tabs = [
            tab(1, Tier::Pinned(Some(other))),
            tab(2, Tier::Pinned(Some(leaf))),
            tab(3, Tier::Pinned(Some(sibling))),
            tab(4, Tier::Pinned(Some(root))),
            tab(5, Tier::Pinned(Some(leaf))),
            tab(6, Tier::Peek { parent: 2 }),
        ];
        let view = |workspace: &Workspace, active| {
            let model = Tabs {
                workspace,
                tabs: &tabs,
                active,
                fullscreen: false,
            };
            assert_eq!(model.current_indices(), [3, 1, 4, 2, 0]);
            model
                .sidebar_rows()
                .into_iter()
                .filter(|row| matches!(row, Row::Folder(..) | Row::Tab(_)))
                .collect::<Vec<_>>()
        };
        let expanded = view(&w, 1);
        assert_eq!(expanded[0], Row::Folder(0, 4));
        assert_eq!(expanded[2], Row::Folder(2, 2));
        w.current_mut().folders[0].collapsed = true;
        w.current_mut().folders[2].collapsed = true;
        let active = [
            Row::Folder(0, 4),
            Row::Folder(2, 2),
            Row::Folder(4, 2),
            Row::Tab(1),
            Row::Folder(1, 1),
            Row::Tab(0),
        ];
        assert_eq!(view(&w, 1), active);
        assert_eq!(view(&w, 5), active);
        assert_eq!(
            view(&w, 0),
            [Row::Folder(0, 4), Row::Folder(1, 1), Row::Tab(0)]
        );
        w.reveal_folder(tabs[1].tier);
        assert_eq!(view(&w, 1), expanded);
    }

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
        assert_eq!(rows[0], Row::Apps(0, [None, Some(2), None, None]));
        assert!(rows.contains(&Row::Folder(0, 2)));
        assert!(!rows.contains(&Row::Tab(5)));
        assert_eq!(
            rows.iter().find(|row| row.is_active(&scope)),
            Some(&Row::Tab(1))
        );
    }

    #[test]
    fn hidden_controls_leave_room_for_more_spaces() {
        use crate::shell::components::Control;
        let mut w = Workspace::default();
        for i in 0..8 {
            w.create_space(format!("Space {i}"), None);
        }
        let width = crate::shell::layout::MIN_SIDEBAR_WIDTH;
        assert_eq!(visible_spaces(&w, width).len(), 3);
        w.components.set_control_visible(Control::Library, false);
        assert_eq!(visible_spaces(&w, width).len(), 4);
        w.components.set_control_visible(Control::Create, false);
        let range = visible_spaces(&w, width);
        assert_eq!(range.len(), 5);
        assert!(range.iter().any(|s| s.id == w.active));
    }

    #[test]
    fn compact_sidebar_keeps_active_space_and_replaces_empty_shortcuts() {
        let mut w = Workspace::default();
        for i in 0..16 {
            w.create_space(format!("Space {i}"), None);
        }
        for index in 0..w.spaces.len() {
            w.active = w.spaces[index].id;
            let range = visible_spaces(&w, crate::shell::layout::MIN_SIDEBAR_WIDTH);
            assert!(range.iter().any(|s| s.id == w.active));
            assert_eq!(range.len(), 3);
        }
        let rows = |w: &Workspace| {
            Tabs::<TabMeta> {
                workspace: w,
                tabs: &[],
                active: 0,
                fullscreen: false,
            }
            .sidebar_rows()
        };
        assert_eq!(rows(&w)[0], Row::Header(Section::Favorites, 0));
        w.favorites.extend((1..=4).map(|id| Favorite {
            id,
            url: "about:blank".into(),
            title: String::new(),
        }));
        assert_eq!(
            &rows(&w)[..2],
            &[Row::Apps(0, [None; 4]), Row::Apps(3, [None; 4])]
        );
        assert_eq!(
            site_badge("https://www.page.test/a", "A", false),
            site_badge("https://page.test/b", "B", false)
        );
    }

    #[test]
    fn favorite_label_uses_host_or_custom_name() {
        let mut favorite = Favorite {
            id: 1,
            title: String::new(),
            url: "https://www.example.org/foo".into(),
        };
        assert_eq!(favorite_label(&favorite), "example.org");
        favorite.title = "✨ 书签".into();
        assert_eq!(favorite_label(&favorite), "✨ 书签");
        assert!(matches!(site_badge("about:blank", &favorite.title, false),
            SiteBadge::Letter(initial, _) if initial == "书"));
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

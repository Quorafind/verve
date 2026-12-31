//! 只为通过作用域筛选的候选项借用标题和地址。匹配时不克隆会话快照。

use super::{Action, FEEDBACK_LABEL, FEEDBACK_SHORTCUT, Mode, Name, Section, Step, TabInfo, Tabs};
use crate::shell::app_menu::CLEAR_DATA;
use crate::shell::components::chord;
use crate::shell::icons::ChromeIcon as Icon;
use crate::shell::palette::{Row, fuzzy_score};
use crate::url_bar::is_search_input;
use crate::workspace::{Expiry, Pin, SavedTab, SpaceColor, Tier, Workspace, now_ms, restorable};

/// 提供命令面板需要的临时数据。不能冻结的标签不显示冻结动作。
pub struct TabDetails<'a> {
    pub title: &'a str,
    pub url: &'a str,
    pub pin: Option<&'a Pin>,
    pub frozen: Option<bool>,
}

impl TabDetails<'_> {
    fn display_title<'a>(&'a self, tier: Tier, workspace: &'a Workspace) -> &'a str {
        workspace.tab_label(tier, self.pin).unwrap_or(self.title)
    }
}

/// 宿主可以借用自己的会话（例如 RefCell）或直接使用已保存的标签。
pub trait CommandTab: TabInfo {
    fn with_details(&self, visit: impl FnOnce(TabDetails<'_>));
}

impl CommandTab for SavedTab {
    fn with_details(&self, visit: impl FnOnce(TabDetails<'_>)) {
        visit(TabDetails {
            title: &self.title,
            url: &self.url,
            pin: self.pin.as_deref(),
            frozen: None,
        });
    }
}

fn shortcut(key: &str) -> String {
    chord(&format!("Ctrl+{key}"))
}

/// 按查询筛选并排序的候选项。得分相同时保留加入顺序。
pub(in crate::shell) struct Results<'a> {
    query: &'a str,
    rows: Vec<(i64, Row, Action)>,
}

impl<'a> Results<'a> {
    pub(in crate::shell) fn new(query: &'a str) -> Self {
        Self {
            query: query.trim(),
            rows: Vec::new(),
        }
    }
}

impl Results<'_> {
    pub(in crate::shell) fn push(
        &mut self,
        icon: Icon,
        title: &str,
        detail: &str,
        hint: &str,
        action: Action,
    ) {
        let score = if self.query.is_empty() {
            Some(0)
        } else {
            fuzzy_score(self.query, title)
                .or_else(|| fuzzy_score(self.query, detail).map(|s| s - 700))
        };
        if let Some(rank) = score {
            self.rows
                .push((rank, Row::new(icon, title, detail, hint), action));
        }
    }

    fn pin_actions(&mut self, id: u64, tier: Tier, title: &str) {
        let pinned = matches!(tier, Tier::Pinned(_));
        let favorite = matches!(tier, Tier::Favorite(_));
        self.push(
            Icon::Pin,
            if pinned { "Unpin to Today" } else { "Pin tab" },
            title,
            "",
            Action::Tier(
                id,
                if pinned {
                    Tier::Today
                } else {
                    Tier::Pinned(None)
                },
            ),
        );
        self.push(
            Icon::Star,
            if favorite {
                "Remove from Favorites"
            } else {
                "Add to Favorites"
            },
            "Visible across spaces",
            "",
            Action::Favorite(id),
        );
        self.push(
            Icon::Folder,
            "Move to folder",
            "Keep this tab pinned",
            "",
            Action::Mode(Mode::Folder(id)),
        );
    }

    fn fixed_tab_actions(&mut self, id: u64, tier: Tier, title: &str, details: &TabDetails<'_>) {
        match tier {
            Tier::Favorite(favorite) => self.push(
                Icon::Star,
                "Rename Favorite",
                title,
                "",
                Action::Mode(Mode::Name(Name::Favorite(favorite))),
            ),
            Tier::Pinned(_) => {
                let Some(pin) = details.pin else {
                    // 内存页首次导航至可恢复地址时，允许补上固定入口。
                    if let Some(url) = restorable(details.url) {
                        self.push(
                            Icon::Pin,
                            "Set pinned URL",
                            &url,
                            "",
                            Action::ReplacePin(id),
                        );
                    }
                    return;
                };
                self.push(
                    Icon::Pin,
                    "Rename pinned tab",
                    title,
                    "",
                    Action::Mode(Mode::Name(Name::Pinned(id))),
                );
                if pin.label.is_some() {
                    self.push(
                        Icon::Restore,
                        "Reset tab name",
                        details.title,
                        "",
                        Action::ResetTabName(id),
                    );
                }
                if pin.url != details.url {
                    self.push(
                        Icon::Back,
                        "Back to pinned URL",
                        &pin.url,
                        "",
                        Action::BackToPin(id),
                    );
                    if let Some(url) = restorable(details.url)
                        && url != pin.url
                    {
                        self.push(
                            Icon::Pin,
                            "Replace pinned URL",
                            &url,
                            "",
                            Action::ReplacePin(id),
                        );
                    }
                }
            }
            _ => {}
        }
    }

    fn exit_split(&mut self) {
        self.push(
            Icon::ClosePane,
            "Exit split view",
            "Keep all tabs",
            "",
            Action::StopSplit,
        );
    }

    fn settings_actions(&mut self, reduce_motion: bool) {
        self.push(
            Icon::Settings,
            "Settings",
            "General preferences, search engine, auto-archive and Peek",
            &shortcut(","),
            Action::Settings(Section::Settings),
        );
        self.push(
            Icon::Sparkles,
            "Experiments",
            "Feature flags · verve://flag",
            "",
            Action::Settings(Section::Flags),
        );
        self.push(
            Icon::Shield,
            "Protection settings",
            "Block ads and trackers",
            "",
            Action::Settings(Section::Protection),
        );
        self.push(
            Icon::Layers,
            "Extensions",
            "Import or manage local rule plugins",
            "",
            Action::Settings(Section::Extensions),
        );
        self.push(
            Icon::Settings,
            "Storage locations",
            "Profile, history, snapshots and cache",
            "",
            Action::Settings(Section::Storage),
        );
        self.push(
            Icon::Settings,
            if reduce_motion {
                "Allow motion on websites"
            } else {
                "Reduce motion on websites"
            },
            "Applies on next page load · All profiles",
            "",
            Action::ReduceMotion(!reduce_motion),
        );
    }

    pub(in crate::shell) fn finish(mut self) -> (Vec<Row>, Vec<Action>) {
        self.rows
            .sort_by_key(|(rank, _, _)| std::cmp::Reverse(*rank));
        self.rows
            .into_iter()
            .map(|(_, row, action)| (row, action))
            .unzip()
    }
}

impl<T: CommandTab> Tabs<'_, T> {
    /// 返回同一次查询的行和动作，同一个索引始终指向同一条命令。
    pub fn results(&self, mode: Mode, input: &str) -> (Vec<Row>, Vec<Action>) {
        let input = input.trim();
        let (prefix, query) = if mode == Mode::Search && input.starts_with(['>', '@', '#']) {
            (&input[..1], input[1..].trim_start())
        } else {
            ("", input)
        };
        let mut list = Results::new(query);
        match mode {
            Mode::Search => self.search_results(prefix, &mut list),
            Mode::Name(target) => {
                if !query.is_empty() {
                    list.rows.push((
                        0,
                        Row::new(
                            Icon::Check,
                            query,
                            match target {
                                Name::NewSpace => "Create space with a separate profile",
                                Name::NewProfile => "Create profile and bind it to this space",
                                Name::NewFolder(_) => "Create folder in this space",
                                Name::NewSubfolder(_) => "Create subfolder",
                                _ => "Save name",
                            },
                            chord("Enter"),
                        ),
                        Action::Name(target),
                    ));
                }
            }
            Mode::Tab(id) => self.tab_actions(id, &mut list),
            Mode::Spaces => self.space_results(&mut list),
            Mode::Split => self.split_results(&mut list),
            Mode::Profiles => self.profile_results(&mut list),
            Mode::Colors => self.color_results(&mut list),
            Mode::Folder(id) => self.folder_results(id, &mut list),
            Mode::ManageFolder(id) => self.manage_folder_results(id, &mut list),
            Mode::MoveFolder(id) => self.move_folder_results(id, &mut list),
            Mode::Expiry => self.expiry_results(&mut list),
            Mode::Archive => self.archive_results(&mut list),
            // 内容来自异步历史查询和下载列表，由宿主提供。
            Mode::History(_) | Mode::Downloads | Mode::Download(_) => {}
        }
        list.finish()
    }

    fn search_results(&self, prefix: &str, list: &mut Results<'_>) {
        let input = list.query;
        if prefix.is_empty() {
            let row = if input.is_empty() {
                Row::new(Icon::Plus, "New tab", "Open the start page", chord("Enter"))
            } else if is_search_input(input) {
                Row::new(
                    Icon::Search,
                    input,
                    format!("Search {}", self.workspace.search_engine.name()),
                    chord("Enter"),
                )
            } else {
                Row::new(
                    Icon::Globe,
                    input,
                    "Open address in a new tab",
                    chord("Enter"),
                )
            };
            list.rows.push((i64::MAX, row, Action::Go));
        }
        if prefix.is_empty() || prefix == "@" {
            self.tab_results(list, false);
        }
        if prefix.is_empty() || prefix == "#" {
            self.space_results(list);
        }
        if prefix.is_empty() || prefix == ">" {
            self.common_results(list);
            if let Some(tab) = self.tabs.get(self.active) {
                self.tab_actions(tab.meta().id, list);
            }
        }
    }

    fn split_results(&self, list: &mut Results<'_>) {
        if self.split_active() && self.peek_parent().is_none() {
            list.exit_split();
            list.push(
                Icon::Split,
                "Equal widths",
                "Balance all panes",
                "",
                Action::Balance,
            );
        }
        if self.can_add_pane() {
            self.tab_results(list, true);
        }
    }

    fn profile_results(&self, list: &mut Results<'_>) {
        let space = self.workspace.current();
        list.push(
            Icon::Plus,
            "New profile",
            "Use a separate sign-in for this space",
            "",
            Action::Mode(Mode::Name(Name::NewProfile)),
        );
        for p in &self.workspace.profiles {
            let current = p.id == self.workspace.current().profile;
            list.push(
                if current { Icon::Check } else { Icon::Profile },
                &p.name,
                if current {
                    "Current profile"
                } else {
                    "Switch tabs and account in this space"
                },
                "",
                Action::Profile(p.id),
            );
        }
        list.push(
            Icon::Profile,
            "Rename profile",
            self.workspace.profile_name(space.profile),
            "",
            Action::Mode(Mode::Name(Name::Profile)),
        );
    }

    fn color_results(&self, list: &mut Results<'_>) {
        let space = self.workspace.current();
        for color in SpaceColor::ALL {
            list.push(
                if color == space.color {
                    Icon::Check
                } else {
                    Icon::Palette
                },
                color.name(),
                &space.name,
                "Theme",
                Action::Color(color),
            );
        }
    }

    fn folder_results(&self, id: u64, list: &mut Results<'_>) {
        list.push(
            Icon::Plus,
            "New folder",
            "Create and pin here",
            "",
            Action::Mode(Mode::Name(Name::NewFolder(Some(id)))),
        );
        list.push(
            Icon::Pin,
            "Pinned tabs",
            "Outside folders",
            "",
            Action::Tier(id, Tier::Pinned(None)),
        );
        self.folder_choices(list, "Pin here", |folder| {
            Some(Action::Tier(id, Tier::Pinned(Some(folder))))
        });
    }

    fn manage_folder_results(&self, id: u64, list: &mut Results<'_>) {
        let space = self.workspace.current();
        let Some(folder) = space.folders.iter().find(|f| f.id == id) else {
            return;
        };
        list.push(
            Icon::Brush,
            "Rename folder",
            &folder.name,
            "",
            Action::Mode(Mode::Name(Name::Folder(id))),
        );
        if space.can_add_subfolder(id) {
            list.push(
                Icon::Plus,
                "New subfolder",
                &folder.name,
                "",
                Action::Mode(Mode::Name(Name::NewSubfolder(id))),
            );
        }
        if !space.folder_targets(id).is_empty() {
            list.push(
                Icon::FolderOpen,
                "Move folder to…",
                &folder.name,
                "",
                Action::Mode(Mode::MoveFolder(id)),
            );
        }
        if let Some(tab) = self.tabs.get(self.active).map(TabInfo::meta)
            && self.tab_in_scope(self.active)
            && !matches!(tab.tier, Tier::Peek { .. })
            && tab.tier != Tier::Pinned(Some(id))
        {
            list.push(
                Icon::Pin,
                "Pin current tab here",
                if matches!(tab.tier, Tier::Favorite(_)) {
                    "Removes this Favorite across spaces"
                } else {
                    &folder.name
                },
                "",
                Action::Tier(tab.id, Tier::Pinned(Some(id))),
            );
        }
    }

    fn move_folder_results(&self, id: u64, list: &mut Results<'_>) {
        let space = self.workspace.current();
        let targets: std::collections::HashSet<_> = space.folder_targets(id).into_iter().collect();
        if targets.contains(&None) {
            list.push(
                Icon::Spaces,
                "Move to root",
                &space.name,
                "",
                Action::MoveFolder(id, None),
            );
        }
        self.folder_choices(list, "Move here", |parent| {
            targets
                .contains(&Some(parent))
                .then_some(Action::MoveFolder(id, Some(parent)))
        });
    }

    /// 显示父级路径，避免不同目录下的同名文件夹混淆。
    fn folder_choices(
        &self,
        list: &mut Results<'_>,
        hint: &str,
        action: impl Fn(u64) -> Option<Action>,
    ) {
        let space = self.workspace.current();
        let mut path = vec![space.name.as_str()];
        for node in space.folder_order().unwrap_or_default() {
            path.truncate(node.depth + 1);
            if let Some(action) = action(node.folder.id) {
                list.push(
                    Icon::Folder,
                    &node.folder.name,
                    &path.join(" › "),
                    hint,
                    action,
                );
            }
            path.push(&node.folder.name);
        }
    }

    fn expiry_results(&self, list: &mut Results<'_>) {
        for expiry in Expiry::ALL {
            list.push(
                if expiry == self.workspace.archive_after {
                    Icon::Check
                } else {
                    Icon::Clock
                },
                expiry.label(),
                if expiry == Expiry::Never {
                    "Keep all Today tabs"
                } else {
                    "Archive after this much time away"
                },
                "",
                Action::Expiry(expiry),
            );
        }
    }

    fn archive_results(&self, list: &mut Results<'_>) {
        let space = self.workspace.current();
        let now = now_ms();
        for record in self
            .workspace
            .archive
            .iter()
            .rev()
            .filter(|a| a.tab.profile == space.profile)
        {
            let hours = now.saturating_sub(record.archived_at) / 3_600_000;
            let time = if hours == 0 {
                "Recently".to_owned()
            } else {
                format!("{hours}h ago")
            };
            list.push(
                Icon::Restore,
                &record.tab.title,
                &record.tab.url,
                &time,
                Action::Restore(record.tab.id),
            );
        }
        if list.rows.is_empty() && list.query.is_empty() {
            list.push(
                Icon::Clock,
                "No archived tabs",
                "Change automatic archiving",
                self.workspace.archive_after.label(),
                Action::Mode(Mode::Expiry),
            );
        }
    }

    fn tab_results(&self, list: &mut Results<'_>, split: bool) {
        let profile = self.workspace.current().profile;
        for (i, entry) in self.tabs.iter().enumerate() {
            let tab = entry.meta();
            if tab.profile != profile
                || matches!(tab.tier, Tier::Peek { .. })
                || i == self.active
                || (split && (!self.tab_in_scope(i) || self.tab_visible(i)))
            {
                continue;
            }
            let Some(space) = self
                .workspace
                .spaces
                .iter()
                .find(|s| s.id == tab.space && s.profile == profile)
                .or_else(|| {
                    matches!(tab.tier, Tier::Favorite(_)).then(|| self.workspace.current())
                })
            else {
                continue;
            };
            entry.with_details(|s| {
                let hint = if split {
                    "Split"
                } else if self.tab_in_scope(i) {
                    "Switch"
                } else {
                    &space.name
                };
                let icon = if split { Icon::Split } else { Icon::Globe };
                list.push(
                    icon,
                    s.display_title(tab.tier, self.workspace),
                    &s.url[..s.url.floor_char_boundary(2048)],
                    hint,
                    if split {
                        Action::Split(tab.id)
                    } else {
                        Action::Tab(tab.id)
                    },
                );
            });
        }
        if split {
            list.push(
                Icon::Plus,
                "New split pane",
                "Open a new tab alongside this page",
                "",
                Action::NewPane,
            );
        } else {
            for f in self
                .workspace
                .favorites
                .iter()
                .filter(|f| self.favorite_index(f.id).is_none())
            {
                list.push(
                    Icon::Star,
                    &f.title,
                    &f.url,
                    "Favorite",
                    Action::Launch(f.id),
                );
            }
        }
    }

    fn space_results(&self, list: &mut Results<'_>) {
        for s in &self.workspace.spaces {
            if s.id != self.workspace.active {
                list.push(
                    Icon::Spaces,
                    &s.name,
                    self.workspace.profile_name(s.profile),
                    "Space",
                    Action::Space(s.id),
                );
            }
        }
        list.push(
            Icon::Plus,
            "New space",
            "Create a separate workspace and profile",
            "",
            Action::Mode(Mode::Name(Name::NewSpace)),
        );
        list.push(
            Icon::Profile,
            "Switch profile",
            self.workspace
                .profile_name(self.workspace.current().profile),
            "",
            Action::Mode(Mode::Profiles),
        );
        list.push(
            Icon::Palette,
            "Space color",
            self.workspace.current().color.name(),
            "",
            Action::Mode(Mode::Colors),
        );
        list.push(
            Icon::Spaces,
            "Rename space",
            &self.workspace.current().name,
            "",
            Action::Mode(Mode::Name(Name::Space)),
        );
    }

    fn tab_actions(&self, id: u64, list: &mut Results<'_>) {
        let Some(i) = self.tab_index(id).filter(|&i| self.tab_in_scope(i)) else {
            return;
        };
        let entry = &self.tabs[i];
        let tab = entry.meta();
        if matches!(tab.tier, Tier::Peek { .. }) {
            list.push(
                Icon::External,
                "Keep as tab",
                "Open this preview in Today",
                "",
                Action::Keep,
            );
            return;
        }
        entry.with_details(|details| {
            let title = details.display_title(tab.tier, self.workspace);
            list.pin_actions(id, tab.tier, title);
            list.fixed_tab_actions(id, tab.tier, title, &details);
            if self.after_detaching_pane(id).is_some() {
                list.push(
                    Icon::ClosePane,
                    "Remove from split",
                    title,
                    "",
                    Action::DetachPane(id),
                );
                list.exit_split();
            }
            if self.can_add_pane() && !self.tab_visible(i) {
                list.push(
                    Icon::Split,
                    "Split with current tab",
                    title,
                    "",
                    Action::Split(id),
                );
            }
            if let Some(frozen) = details.frozen {
                list.push(
                    Icon::Moon,
                    if frozen { "Resume tab" } else { "Freeze tab" },
                    title,
                    "",
                    Action::Freeze(id),
                );
            }
            list.push(
                Icon::TabClose,
                if tab.tier.fixed() {
                    "Leave fixed tab"
                } else {
                    "Close tab"
                },
                title,
                "",
                Action::Close(id),
            );
        });
    }

    fn common_results(&self, list: &mut Results<'_>) {
        list.push(
            Icon::Sidebar,
            "Toggle sidebar",
            "Show or hide the vertical tabs",
            &shortcut("S"),
            Action::Sidebar,
        );
        list.push(
            Icon::Split,
            "Split view",
            "Read pages side by side",
            "",
            Action::Mode(Mode::Split),
        );
        list.push(
            Icon::Brush,
            "Boosts",
            "Change site design, hide elements, edit CSS or JavaScript",
            &shortcut("Shift+B"),
            Action::Boosts,
        );
        list.push(
            Icon::External,
            "Little Verve",
            "Open a lightweight window",
            &shortcut("Shift+N"),
            Action::Little,
        );
        self.history_results(list);
        list.push(
            Icon::Download,
            "Downloads",
            "Saved files and transfers in progress",
            &shortcut("J"),
            Action::Mode(Mode::Downloads),
        );
        list.push(
            Icon::Folder,
            "New folder",
            "Organize pinned tabs",
            "",
            Action::Mode(Mode::Name(Name::NewFolder(None))),
        );
        list.settings_actions(self.workspace.reduce_motion);
        if !list.query.is_empty() {
            for flag in crate::shell::preferences::Experiment::ALL {
                let status = if flag.enabled(self.workspace.experiments) {
                    "On"
                } else {
                    "Off"
                };
                list.push(
                    Icon::Sparkles,
                    flag.name(),
                    "Show in Experiments",
                    status,
                    Action::ShowExperiment(flag),
                );
            }
        }
        self.page_results(list);
    }

    fn page_results(&self, list: &mut Results<'_>) {
        list.push(
            Icon::Search,
            "Find in page",
            "Search the text of this page",
            &shortcut("F"),
            Action::Find,
        );
        list.push(
            Icon::Copy,
            "Copy URL",
            "Copy the current address",
            &shortcut("Shift+C"),
            Action::CopyUrl,
        );
        if self.tabs.get(self.active).is_some() {
            list.push(
                Icon::Copy,
                FEEDBACK_LABEL,
                "Quick feedback · Local performance and crash diagnostics",
                &chord(FEEDBACK_SHORTCUT),
                Action::CopyFeedbackReport,
            );
        }
        for (title, key, step) in [
            ("Zoom in", "=", Step::In),
            ("Zoom out", "-", Step::Out),
            ("Actual size", "0", Step::Reset),
        ] {
            let detail = "Page zoom for this site";
            list.push(
                Icon::View,
                title,
                detail,
                &shortcut(key),
                Action::Zoom(step),
            );
        }
        // macOS 的 Option 加方向键用于移动光标。
        let (back, forward) = if cfg!(target_os = "macos") {
            (shortcut("["), shortcut("]"))
        } else {
            ("Alt+←".to_owned(), "Alt+→".to_owned())
        };
        list.push(Icon::Back, "Back", "Previous page", &back, Action::Back);
        list.push(
            Icon::Forward,
            "Forward",
            "Next page",
            &forward,
            Action::Forward,
        );
        list.push(
            Icon::Reload,
            "Reload or stop",
            "Current page",
            &shortcut("R"),
            Action::Reload,
        );
    }

    fn history_results(&self, list: &mut Results<'_>) {
        list.push(
            Icon::History,
            "History",
            "Every recorded visit in this profile",
            &shortcut(if cfg!(target_os = "macos") { "Y" } else { "H" }),
            Action::Mode(Mode::History(false)),
        );
        list.push(
            Icon::Camera,
            "Save snapshot",
            "Save the visible page and element coordinates",
            &shortcut("Shift+S"),
            Action::Save,
        );
        list.push(
            Icon::View,
            "Saved snapshots",
            "View saved pages offline",
            &shortcut("Shift+H"),
            Action::Mode(Mode::History(true)),
        );
        list.push(
            Icon::Copy,
            "Copy page elements",
            "AI · Rendered bounds and click points as JSON",
            "",
            Action::Elements,
        );
        list.push(
            Icon::Settings,
            "Clear browsing data",
            "Site data, history or web cache",
            &chord(CLEAR_DATA),
            Action::Settings(Section::Storage),
        );
        list.push(
            Icon::Archive,
            "Archived tabs",
            "Restore a Today tab",
            &shortcut("Shift+T"),
            Action::Mode(Mode::Archive),
        );
        list.push(
            Icon::Clock,
            "Auto-archive Today tabs",
            self.workspace.archive_after.label(),
            "",
            Action::Mode(Mode::Expiry),
        );
    }
}

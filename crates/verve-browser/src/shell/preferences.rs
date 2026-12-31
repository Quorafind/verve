//! 原生页的分区导航与实验开关。不同 GUI 可以共用同一份描述和工作区配置。

mod rows;

use std::path::{Path, PathBuf};

use crate::appearance::Appearance;
use crate::extensions::ExtensionChange;
use crate::locations::Location;
use crate::protection::{Plugin, Protection, Settings as Rules};
use crate::shell::browsing_data::{Data, Task};
use crate::shell::commands::Action as Command;
use crate::shell::keys::KeyInput;
use crate::url_bar::{InternalPage, SearchEngine};
use crate::web_language::WebLanguage;
use crate::workspace::{Experiments, Expiry, Workspace};
pub use rows::{Control, ControlKind, Preferences, Row};

/// 设置页下方的结果提示。
pub mod notes {
    pub const FOLDER_SAVED: &str =
        "Folder saved for the next launch. Existing files stay in place.";
    pub const PATH_COPIED: &str = "Path copied";
    /// 发起更改的页面已经关闭，改用窗口提示。
    pub const NOT_SAVED: &str = "A settings change could not be saved.";

    pub fn folder_failed(error: &std::io::Error) -> String {
        format!("Could not change folder · {error}")
    }
}

impl InternalPage {
    pub fn name(self) -> &'static str {
        match self {
            Self::Settings => "General",
            _ => self.title(),
        }
    }

    pub fn next(self, backwards: bool) -> Self {
        let index = Self::ALL
            .iter()
            .position(|s| *s == self)
            .expect("known section");
        let count = Self::ALL.len();
        Self::ALL[(index + if backwards { count - 1 } else { 1 }) % count]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Experiment {
    CompactFavorites,
    TabSwitcher,
    HoverSidebar,
}

impl Experiment {
    pub const ALL: [Self; 3] = [
        Self::CompactFavorites,
        Self::TabSwitcher,
        Self::HoverSidebar,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::CompactFavorites => "Compact Favorites",
            Self::TabSwitcher => "Recent tab switcher",
            Self::HoverSidebar => "Reveal sidebar on hover",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::CompactFavorites => {
                "Show four icons per row. Hover over a Favorite to see its name."
            }
            Self::TabSwitcher => {
                "Hold Ctrl and press Tab to preview recent tabs in this space. Release to switch."
            }
            Self::HoverSidebar => {
                "With the sidebar hidden, move to the left edge to reveal it over the page."
            }
        }
    }

    fn field(self, flags: &mut Experiments) -> &mut bool {
        match self {
            Self::CompactFavorites => &mut flags.compact_favorites,
            Self::TabSwitcher => &mut flags.tab_switcher,
            Self::HoverSidebar => &mut flags.hover_sidebar,
        }
    }

    pub fn enabled(self, mut flags: Experiments) -> bool {
        *self.field(&mut flags)
    }

    pub fn toggle(self, flags: &mut Experiments) {
        let value = self.field(flags);
        *value = !*value;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    DefaultBrowser,
    Search(SearchEngine),
    Language(WebLanguage),
    Appearance(Appearance),
    Expiry(Expiry),
    ShiftPeek,
    PinnedPeek,
    Motion,
    Toggle(Experiment),
    ResetExperiments,
    Rule(Change),
    ExceptionsPage(usize),
    Import,
    LoadUnpackedExtension,
    LoadExtensionPackage,
    Extension(ExtensionChange),
    History,
    Persistent,
    /// 先在原处显示确认按钮。
    AskClear(Data),
    KeepData,
    Clear(Data),
    AskDownloads,
    ChooseDownloads,
    ResetDownloads,
    Choose(Location),
    Reset(Location),
    Copy(Location),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    Ads,
    Trackers,
    Pause(String),
    Toggle(usize),
    Remove(usize),
    Load(PathBuf),
}

impl Change {
    pub(crate) fn edit(self, rules: &mut Rules) -> Result<(), String> {
        match self {
            Self::Ads => rules.ads = !rules.ads,
            Self::Trackers => rules.trackers = !rules.trackers,
            Self::Pause(site) => {
                if !rules.paused.remove(&site) {
                    rules.paused.insert(site);
                }
            }
            Self::Toggle(index) => {
                let plugin = rules
                    .plugins
                    .get_mut(index)
                    .ok_or("Rule pack unavailable")?;
                plugin.enabled = !plugin.enabled;
            }
            Self::Remove(index) => {
                // 只从配置中取消注册，保留用户选择的原始文件。
                if index >= rules.plugins.len() {
                    return Err("Rule pack unavailable".into());
                }
                rules.plugins.remove(index);
            }
            Self::Load(path) => rules.plugins.push(Plugin::load(&path)?),
        }
        Ok(())
    }
}

/// 请求过滤已切换到新规则。写盘失败时仍保留活动会话的规则，并提供错误提示。
pub struct Applied {
    pub rules: Rules,
    pub error: Option<String>,
}

/// 在后台先读取并验证规则，再应用和保存。调用方负责串行提交并保留原 Profile。
pub fn apply_rules(
    change: Change,
    mut rules: Rules,
    engine: &Protection,
    dir: Option<&Path>,
) -> Result<Applied, String> {
    change.edit(&mut rules)?;
    engine.apply(&rules)?;
    let error = dir
        .and_then(|d| rules.save(d).err())
        .map(|e| format!("Active for this session only. Could not save rules · {e}"));
    Ok(Applied { rules, error })
}

/// 需要系统选择器的设置项。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick {
    Rules,
    UnpackedExtension,
    ExtensionPackage,
    Downloads,
    Location(Location),
}

impl Pick {
    pub fn is_folder(self) -> bool {
        !matches!(self, Self::Rules | Self::ExtensionPackage)
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Rules => "Import rules",
            Self::UnpackedExtension => "Load unpacked extension",
            Self::ExtensionPackage => "Load extension package (.crx / .zip)",
            Self::Downloads | Self::Location(_) => "Choose folder",
        }
    }
}

/// 设置的工作区变更同步完成。窗口执行返回的命令、保存任务或平台操作。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Effect {
    Persist,
    SyncPreviews,
    /// 保存后重新计算窗口和网页的深浅色。
    Appearance,
    RefreshExperiments,
    /// 请系统询问用户。结果返回后重绘。
    DefaultBrowser,
    /// 只改变页面上的确认按钮。
    Confirm,
    /// 保存工作区后，在后台执行。
    Data(Task),
    Command(Command),
    ExceptionsPage(usize),
    Rule(Change),
    Extension(ExtensionChange),
    Pick(Pick),
    Reset(Location),
    Copy(Location),
}

impl Action {
    /// 执行后等待确认的清除操作。其他操作都会取消此前的确认。
    pub fn asks(&self) -> Option<Data> {
        match self {
            Self::AskClear(data) => Some(*data),
            _ => None,
        }
    }

    #[must_use]
    pub fn apply(self, workspace: &mut Workspace) -> Effect {
        match self {
            Self::DefaultBrowser => return Effect::DefaultBrowser,
            Self::Search(engine) => workspace.search_engine = engine,
            Self::Language(choice) => {
                workspace.web_language = choice;
                choice.apply();
            }
            Self::Appearance(choice) => {
                workspace.appearance = choice;
                return Effect::Appearance;
            }
            Self::Expiry(expiry) => return Effect::Command(Command::Expiry(expiry)),
            Self::Motion => {
                return Effect::Command(Command::ReduceMotion(!workspace.reduce_motion));
            }
            Self::ShiftPeek | Self::PinnedPeek => {
                let prefs = &mut workspace.previews;
                let toggle = if self == Self::ShiftPeek {
                    &mut prefs.shift_click
                } else {
                    &mut prefs.pinned_links
                };
                *toggle = !*toggle;
                return Effect::SyncPreviews;
            }
            Self::Toggle(flag) => {
                flag.toggle(&mut workspace.experiments);
                return Effect::RefreshExperiments;
            }
            Self::ResetExperiments => {
                workspace.experiments = Default::default();
                return Effect::RefreshExperiments;
            }
            Self::History => workspace.record_history = !workspace.record_history,
            Self::Persistent => {
                let profile = workspace.current().profile;
                if let Some(current) = workspace.profiles.iter_mut().find(|p| p.id == profile) {
                    current.persistent = !current.persistent;
                    return Effect::Data(Task::Keep);
                }
            }
            Self::AskClear(_) | Self::KeepData => return Effect::Confirm,
            Self::Clear(data) => return Effect::Data(Task::Clear(data)),
            Self::ExceptionsPage(index) => return Effect::ExceptionsPage(index),
            Self::Rule(change) => return Effect::Rule(change),
            Self::AskDownloads => workspace.downloads.ask = !workspace.downloads.ask,
            Self::ResetDownloads => workspace.downloads.folder = None,
            Self::ChooseDownloads => return Effect::Pick(Pick::Downloads),
            Self::Import => return Effect::Pick(Pick::Rules),
            Self::LoadUnpackedExtension => return Effect::Pick(Pick::UnpackedExtension),
            Self::LoadExtensionPackage => return Effect::Pick(Pick::ExtensionPackage),
            Self::Extension(change) => return Effect::Extension(change),
            Self::Choose(kind) => return Effect::Pick(Pick::Location(kind)),
            Self::Reset(kind) => return Effect::Reset(kind),
            Self::Copy(kind) => return Effect::Copy(kind),
        }
        Effect::Persist
    }
}

impl Change {
    /// 列表发生重排时，所有同账号页面都应丢弃旧选中位置。
    pub fn invalidates(&self) -> Option<InternalPage> {
        match self {
            Self::Remove(_) => Some(InternalPage::Extensions),
            Self::Pause(_) => Some(InternalPage::Protection),
            _ => None,
        }
    }

    pub fn success_message(&self) -> &'static str {
        match self {
            Self::Load(_) => "Rule pack imported. Reload the page to apply it to existing content.",
            Self::Remove(_) => "Rule pack removed. The original file is unchanged.",
            _ => "Protection updated. Reload to apply it to existing content.",
        }
    }
}

pub fn controls(rows: &[Row]) -> impl Iterator<Item = (usize, &Action)> + Clone {
    rows.iter().enumerate().flat_map(|(i, row)| {
        row.controls
            .iter()
            .filter_map(move |c| c.action.as_ref().map(|a| (i, a)))
    })
}

fn cycle(current: Option<usize>, len: usize, backwards: bool) -> usize {
    match (current, backwards) {
        (Some(i), true) => (i + len - 1) % len,
        (Some(i), false) => (i + 1) % len,
        (None, true) => len - 1,
        (None, false) => 0,
    }
}

/// 控件索引只计算可操作项，滚动定位则使用对应的行号。
#[derive(Debug, PartialEq, Eq)]
pub enum KeyAction {
    Consume,
    Open(InternalPage),
    Select { index: usize, row: usize },
    Clear,
    Trigger(Action),
}

impl Preferences<'_> {
    /// 命令栏只定位实验开关，不会在打开搜索结果时改变偏好。
    pub fn experiment_position(&self, flag: Experiment) -> Option<(usize, usize)> {
        self.position(InternalPage::Flags, |a| *a == Action::Toggle(flag))
    }

    /// 确认按钮的出现和消失会改变后续控件的索引。返回执行 `action` 后应选中的控件，
    /// 停留在同一行，并落在不会删除数据的按钮上。`asked` 是此前等待确认的操作。
    pub fn selection_after(
        &self,
        section: InternalPage,
        action: &Action,
        asked: Option<Data>,
    ) -> Option<usize> {
        let target = match (action, asked) {
            (Action::AskClear(_), _) => &Action::KeepData,
            (Action::KeepData | Action::Clear(_), Some(data)) => &Action::AskClear(data),
            _ => action,
        };
        self.position(section, |a| a == target).map(|(i, _)| i)
    }

    fn position(
        &self,
        section: InternalPage,
        found: impl Fn(&Action) -> bool,
    ) -> Option<(usize, usize)> {
        controls(&self.rows(section))
            .enumerate()
            .find(|(_, (_, action))| found(action))
            .map(|(index, (row, _))| (index, row))
    }

    /// 未消费的组合键留给浏览器，包括前进、后退和标签操作。
    pub fn key(
        &self,
        section: InternalPage,
        selected: Option<usize>,
        busy: bool,
        key: KeyInput<'_>,
    ) -> Option<KeyAction> {
        if key.accel() || key.alt || (key.shift && key.key != "tab") {
            return None;
        }
        match key.key {
            "left" | "right" if key.held => Some(KeyAction::Consume),
            "left" | "right" => Some(KeyAction::Open(section.next(key.key == "left"))),
            "escape" if selected.is_some() => Some(KeyAction::Clear),
            "tab" | "up" | "down" | "enter" | "space" if !busy => {
                let rows = self.rows(section);
                let mut controls = controls(&rows);
                if matches!(key.key, "enter" | "space") {
                    let action = selected
                        .filter(|_| !key.held)
                        .and_then(|index| controls.nth(index))
                        .map(|(_, action)| KeyAction::Trigger(action.clone()));
                    return Some(action.unwrap_or(KeyAction::Consume));
                }
                let len = controls.clone().count();
                if len == 0 {
                    return Some(KeyAction::Consume);
                }
                let index = cycle(
                    selected.filter(|i| *i < len),
                    len,
                    key.key == "up" || key.shift,
                );
                let (row, _) = controls.nth(index).expect("valid selectable control");
                Some(KeyAction::Select { index, row })
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::default_browser::DefaultBrowser;

    fn prefs(workspace: &Workspace) -> Preferences<'_> {
        Preferences {
            workspace,
            writable: false,
            locations: None,
            rules: None,
            extensions: Vec::new(),
            counts: Default::default(),
            site: None,
            exceptions_page: 0,
            confirm: None,
            default_browser: DefaultBrowser::Unavailable,
        }
    }

    #[test]
    fn keyboard_skips_disabled_items_and_dispatches_the_same_actions_as_buttons() {
        let workspace = Workspace::default();
        let view = prefs(&workspace);
        let section = InternalPage::Settings;
        let key = |selected, input| view.key(section, selected, false, input);
        let down = KeyInput {
            key: "down",
            ..Default::default()
        };
        assert_eq!(
            key(None, down),
            Some(KeyAction::Select { index: 0, row: 0 })
        );
        assert_eq!(
            key(Some(0), down),
            Some(KeyAction::Select { index: 1, row: 0 })
        );
        let enter = KeyInput {
            key: "enter",
            ..Default::default()
        };
        assert_eq!(
            key(Some(1), enter),
            Some(KeyAction::Trigger(Action::Search(SearchEngine::Google)))
        );
        assert_eq!(
            key(
                Some(1),
                KeyInput {
                    held: true,
                    ..enter
                }
            ),
            Some(KeyAction::Consume)
        );
        assert_eq!(
            key(
                None,
                KeyInput {
                    alt: true,
                    key: "left",
                    ..down
                }
            ),
            None
        );
        assert_eq!(
            key(
                None,
                KeyInput {
                    platform: true,
                    key: "l",
                    ..down
                }
            ),
            None
        );
        for disabled in [InternalPage::Protection, InternalPage::Extensions] {
            assert_eq!(
                view.key(disabled, None, false, down),
                Some(KeyAction::Consume)
            );
        }
    }

    #[test]
    fn experiments_can_be_revealed_and_reset_independently_of_search() {
        let mut workspace = Workspace::default();
        assert!(matches!(
            Action::Search(SearchEngine::Google).apply(&mut workspace),
            Effect::Persist
        ));
        for (i, flag) in Experiment::ALL.into_iter().enumerate() {
            assert_eq!(
                prefs(&workspace).experiment_position(flag),
                Some((i, i + 1))
            );
            assert!(!flag.enabled(workspace.experiments));
            assert!(matches!(
                Action::Toggle(flag).apply(&mut workspace),
                Effect::RefreshExperiments
            ));
            assert!(flag.enabled(workspace.experiments));
        }
        let backwards = KeyInput {
            shift: true,
            key: "tab",
            ..Default::default()
        };
        assert_eq!(
            prefs(&workspace).key(InternalPage::Flags, None, false, backwards),
            Some(KeyAction::Select { index: 3, row: 4 })
        );
        assert!(matches!(
            Action::ResetExperiments.apply(&mut workspace),
            Effect::RefreshExperiments
        ));
        assert_eq!(workspace.experiments, Experiments::default());
        assert_eq!(workspace.search_engine, SearchEngine::Google);
    }

    #[test]
    fn the_default_browser_is_offered_only_where_the_system_allows_it() {
        let workspace = Workspace::default();
        let first = |default_browser| {
            let view = Preferences {
                default_browser,
                ..prefs(&workspace)
            };
            view.rows(InternalPage::Settings).swap_remove(0)
        };
        assert_eq!(first(DefaultBrowser::Unavailable).title, "Search engine");
        let verve = first(DefaultBrowser::Verve);
        assert!(verve.title == "Default browser" && verve.controls.is_empty());
        let other = first(DefaultBrowser::Other("Safari".into()));
        assert_eq!(other.detail, "Links from other apps open in Safari.");
        assert_eq!(other.controls[0].action, Some(Action::DefaultBrowser));
    }

    #[test]
    fn exception_pages_exclude_the_source_host_and_clamp_after_removal() {
        let workspace = Workspace::default();
        let mut rules = Rules::default();
        rules.paused.extend((0..22).map(|n| format!("{n:02}.test")));
        let view = Preferences {
            rules: Some(&rules),
            site: Some("00.test"),
            exceptions_page: 99,
            ..prefs(&workspace)
        };
        let rows = view.rows(InternalPage::Protection);
        assert_eq!(rows[3].controls[0].label, "Resume");
        assert_eq!(rows[4].controls[0].action, Some(Action::ExceptionsPage(0)));
        assert_eq!(rows[5].title, "21.test");
        assert_eq!(controls(&rows).count(), 5);
    }

    #[test]
    fn clearing_data_is_confirmed_in_place_with_cancel_under_the_pointer() {
        let mut workspace = Workspace::default();
        let view = |confirm| Preferences {
            confirm,
            ..prefs(&workspace)
        };
        let actions = |confirm| {
            let rows = view(confirm).rows(InternalPage::Storage);
            let all: Vec<_> = controls(&rows).map(|(_, a)| a.clone()).collect();
            all
        };
        let (site, cache) = (Data::Site, Data::Cache);
        let ask = Action::AskClear(cache);
        assert_eq!(actions(None), [Action::AskClear(site), ask.clone()]);
        assert_eq!(
            actions(Some(cache)),
            [
                Action::AskClear(site),
                Action::Clear(cache),
                Action::KeepData
            ]
        );
        let after = |confirm, action: &Action, asked| {
            view(confirm).selection_after(InternalPage::Storage, action, asked)
        };
        assert_eq!(after(ask.asks(), &ask, None), Some(2));
        assert_eq!(after(None, &Action::KeepData, Some(cache)), Some(1));
        assert_eq!(after(None, &Action::Clear(site), Some(site)), Some(0));
        // 改为清除另一项时，上一行的确认按钮收起。
        assert_eq!(after(ask.asks(), &ask, Some(site)), Some(2));
        assert_eq!(Action::KeepData.asks(), None);
        assert_eq!(ask.apply(&mut workspace), Effect::Confirm);
        assert_eq!(
            Action::Clear(cache).apply(&mut workspace),
            Effect::Data(Task::Clear(cache))
        );
    }

    #[test]
    fn section_routes_and_keyboard_order_agree() {
        let mut section = InternalPage::Settings;
        for expected in InternalPage::ALL {
            assert_eq!(section, expected);
            assert_eq!(InternalPage::parse(section.url()), Some(section));
            assert_eq!(section.next(true).next(false), section);
            section = section.next(false);
        }
        assert_eq!(section, InternalPage::Settings);
    }

    #[test]
    fn flags_are_independent_and_opt_in() {
        for flag in Experiment::ALL {
            let mut flags = Experiments::default();
            assert!(!flag.enabled(flags));
            flag.toggle(&mut flags);
            for other in Experiment::ALL {
                assert_eq!(other.enabled(flags), other == flag);
            }
            flag.toggle(&mut flags);
            assert_eq!(flags, Experiments::default());
        }
    }
}

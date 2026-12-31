//! 命令栏、菜单与快捷键使用同一组动作。标签、空间和 Profile 都由稳定 ID 指定。

mod results;
mod shortcuts;
#[cfg(test)]
mod tests;

use super::keys::KeyInput;
use super::palette::PaletteEvent;
use super::tabs::{TabInfo, Tabs};
use crate::workspace::{Expiry, SpaceColor, Tier, Workspace, clean_name};
use crate::zoom::Step;

pub(in crate::shell) use results::Results;
pub use results::{CommandTab, TabDetails};
pub use shortcuts::BrowserShortcut;

pub use crate::url_bar::InternalPage as Section;

pub(crate) const FEEDBACK_LABEL: &str = "Copy Feedback Report";
pub(crate) const FEEDBACK_SHORTCUT: &str = "Ctrl+Shift+P";
pub const FEEDBACK_COPIED: &str = "Report copied locally. Nothing sent.";

#[derive(Default)]
pub struct CommandBar {
    mode: Option<Mode>,
    choices: Vec<Action>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Search,
    Spaces,
    Profiles,
    Colors,
    Tab(u64),
    Folder(u64),
    ManageFolder(u64),
    MoveFolder(u64),
    Expiry,
    Archive,
    History(bool),
    Downloads,
    Download(u64),
    Split,
    Name(Name),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Name {
    NewSpace,
    Space,
    Profile,
    NewProfile,
    NewFolder(Option<u64>),
    NewSubfolder(u64),
    Folder(u64),
    Pinned(u64),
    Favorite(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Go,
    Mode(Mode),
    Name(Name),
    Space(u64),
    Profile(u64),
    Color(SpaceColor),
    Tab(u64),
    Tier(u64, Tier),
    MoveFolder(u64, Option<u64>),
    BackToPin(u64),
    ReplacePin(u64),
    ResetTabName(u64),
    Favorite(u64),
    Launch(u64),
    Split(u64),
    NewPane,
    DetachPane(u64),
    StopSplit,
    Balance,
    Close(u64),
    Freeze(u64),
    Restore(u64),
    Expiry(Expiry),
    Sidebar,
    Little,
    Boosts,
    Save,
    CopyUrl,
    CopyFeedbackReport,
    Find,
    /// 跳到下一处匹配，为假时跳到上一处。
    FindNext(bool),
    Zoom(Step),
    Elements,
    Settings(Section),
    ShowExperiment(crate::shell::preferences::Experiment),
    ReduceMotion(bool),
    Back,
    Forward,
    Reload,
    Keep,
    Download(crate::downloads::Action),
}

/// 命令栏只记住最后显示的动作。访问记录的索引属于异步历史查询，单独交给宿主。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandEvent<'a> {
    Cancel,
    Refresh(Mode, &'a str),
    Visit(usize),
    Execute(Action, &'a str),
}

impl CommandBar {
    pub fn mode(&self) -> Option<Mode> {
        self.mode
    }

    pub fn open(&mut self, mode: Mode) {
        self.mode = Some(mode);
        self.choices.clear();
    }

    pub fn set_choices(&mut self, choices: Vec<Action>) {
        self.choices = choices;
    }

    pub fn on_event<'a>(&self, event: &'a PaletteEvent) -> Option<CommandEvent<'a>> {
        let mode = self.mode?;
        match event {
            PaletteEvent::Cancel => Some(CommandEvent::Cancel),
            PaletteEvent::Changed(query) => Some(CommandEvent::Refresh(mode, query)),
            PaletteEvent::Submit(index, query) => {
                let index = (*index)?;
                if matches!(mode, Mode::History(_)) {
                    Some(CommandEvent::Visit(index))
                } else {
                    self.choices
                        .get(index)
                        .map(|&action| CommandEvent::Execute(action, query))
                }
            }
        }
    }
}

impl Name {
    /// 修改工作区，若还需要切换作用域或移动标签则交给宿主执行相应动作。
    pub fn apply(self, workspace: &mut Workspace, raw: &str) -> Option<Action> {
        let name = clean_name(raw);
        if name.is_empty() {
            return None;
        }
        match self {
            Self::NewSpace => return Some(Action::Space(workspace.create_space(name, None))),
            Self::Space => workspace.current_mut().name = name,
            // 固定页标题属于宿主持有的标签。收藏名由同一工作区的所有空间共享。
            Self::Pinned(_) => return None,
            Self::Favorite(id) => {
                if let Some(f) = workspace.favorites.iter_mut().find(|f| f.id == id) {
                    f.title = name;
                }
            }
            Self::NewProfile => return Some(Action::Profile(workspace.create_profile(name))),
            Self::Profile => {
                let profile = workspace.current().profile;
                if let Some(p) = workspace.profiles.iter_mut().find(|p| p.id == profile) {
                    p.name = name;
                }
            }
            Self::NewFolder(tab) => {
                let folder = workspace.create_folder(name);
                return tab.map(|id| Action::Tier(id, Tier::Pinned(Some(folder))));
            }
            Self::NewSubfolder(parent) => {
                workspace.create_subfolder(parent, &name)?;
            }
            Self::Folder(id) => {
                if let Some(f) = workspace
                    .current_mut()
                    .folders
                    .iter_mut()
                    .find(|f| f.id == id)
                {
                    f.name = name;
                }
            }
        }
        None
    }
}

impl Mode {
    pub fn initial(self, workspace: &Workspace) -> &str {
        let space = workspace.current();
        match self {
            Self::Name(Name::Space) => &space.name,
            Self::Name(Name::Profile) => workspace.profile_name(space.profile),
            Self::Name(Name::Favorite(id)) => workspace
                .favorites
                .iter()
                .find(|f| f.id == id)
                .map_or("", |f| f.title.as_str()),
            Self::Name(Name::Folder(id)) => space
                .folders
                .iter()
                .find(|f| f.id == id)
                .map_or("", |f| f.name.as_str()),
            _ => "",
        }
    }
    pub fn hint(self) -> &'static str {
        match self {
            Self::Search => "Search the web, tabs, spaces or commands…",
            Self::Spaces => "Switch or manage spaces…",
            Self::Profiles => "Choose an account for this space…",
            Self::Colors => "Choose a space color…",
            Self::Tab(_) => "Tab actions…",
            Self::Folder(_) => "Pin to a folder…",
            Self::ManageFolder(_) => "Folder actions…",
            Self::MoveFolder(_) => "Move folder to…",
            Self::Expiry => "Archive inactive Today tabs after…",
            Self::Archive => "Search archived tabs…",
            Self::History(false) => "Search browsing history…",
            Self::History(true) => "Search saved snapshots…",
            Self::Downloads => "Search downloads…",
            Self::Download(_) => "Choose what to do with this download…",
            Self::Split => "Choose a page to view alongside this one…",
            Self::Name(Name::NewSpace) => "Name your space…",
            Self::Name(Name::Space) => "Rename this space…",
            Self::Name(Name::Profile) => "Rename this profile…",
            Self::Name(Name::NewProfile) => "New profile name…",
            Self::Name(Name::NewFolder(_)) => "New folder name…",
            Self::Name(Name::NewSubfolder(_)) => "New subfolder name…",
            Self::Name(Name::Folder(_)) => "Rename this folder…",
            Self::Name(Name::Pinned(_)) => "Rename this pinned tab…",
            Self::Name(Name::Favorite(_)) => "Rename this Favorite across spaces…",
        }
    }
}

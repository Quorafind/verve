//! 持久工作区只保存可恢复的导航信息。Cookie、页面运行时和 Peek 均不序列化。

mod store;

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::boosts::BoostStore;
use crate::shell::layout::DEFAULT_SIDEBAR_WIDTH;
use crate::url_bar::{InternalPage, START_URL, SearchEngine};

pub use store::{State, WorkspaceFile, default_data_dir};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Workspace {
    version: u32,
    next_id: u64,
    pub active: u64,
    pub spaces: Vec<Space>,
    pub profiles: Vec<Profile>,
    pub favorites: Vec<Favorite>,
    pub archive: Arc<Vec<Archived>>,
    pub archive_after: Expiry,
    pub boosts: BoostStore,
    pub sidebar_open: bool,
    pub sidebar_width: f32,
    pub record_history: bool,
    #[serde(default)]
    pub reduce_motion: bool,
    #[serde(default)]
    pub search_engine: SearchEngine,
    #[serde(default)]
    pub previews: LinkPreviews,
    #[serde(default)]
    pub experiments: Experiments,
}

/// 两种 Peek 手势独立配置。未设置过的工作区保留原有预览行为。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LinkPreviews {
    pub pinned_links: bool,
    pub shift_click: bool,
}

impl Default for LinkPreviews {
    fn default() -> Self {
        Self {
            pinned_links: true,
            shift_click: true,
        }
    }
}

/// 实验随工作区保存。新增字段默认关闭，移除实验不影响旧文件读取。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Experiments {
    pub compact_favorites: bool,
    pub tab_switcher: bool,
    pub hover_sidebar: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Profile {
    pub id: u64,
    pub name: String,
    pub identity: [u8; 16],
    pub persistent: bool,
}

impl Profile {
    fn new(id: u64, name: String) -> Self {
        let mut identity = [0; 16];
        getrandom::fill(&mut identity).expect("OS randomness for a new browser profile");
        Self {
            id,
            name,
            identity,
            persistent: false,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Space {
    pub id: u64,
    pub name: String,
    pub profile: u64,
    pub color: SpaceColor,
    pub folders: Vec<Folder>,
    pub selected: Option<u64>,
    pub split: Split,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Folder {
    pub id: u64,
    pub name: String,
    pub collapsed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Favorite {
    pub id: u64,
    pub url: String,
    pub title: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Tier {
    Today,
    Pinned(Option<u64>),
    Favorite(u64),
    #[serde(skip)]
    Peek {
        parent: u64,
    },
}

impl Tier {
    pub fn fixed(self) -> bool {
        matches!(self, Self::Pinned(_) | Self::Favorite(_))
    }
}

/// 固定时保存的入口和自定义名称。标签内的后续导航只更新 SavedTab.url。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pin {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

impl Pin {
    /// 将收藏转换为可恢复的固定入口，沿用工作区地址和自定义名称的校验。
    pub fn from_favorite(favorite: &Favorite) -> Option<Arc<Self>> {
        let name = clean_name(&favorite.title);
        Some(Arc::new(Self {
            url: restorable(&favorite.url)?,
            label: (!name.is_empty() && favorite.title != favorite.url).then_some(name),
        }))
    }

    pub fn new(url: &str) -> Option<Arc<Self>> {
        Some(Arc::new(Self {
            url: restorable(url)?,
            label: None,
        }))
    }
}

impl Workspace {
    pub fn tab_label<'a>(&'a self, tier: Tier, pin: Option<&'a Pin>) -> Option<&'a str> {
        match tier {
            Tier::Pinned(_) => pin.and_then(|pin| pin.label.as_deref()),
            Tier::Favorite(id) => self
                .favorites
                .iter()
                .find(|f| f.id == id)
                .map(|f| f.title.as_str()),
            _ => None,
        }
        .filter(|name| !name.is_empty())
    }
}

/// 命令栏输入和工作区恢复共用同一名称限制，按 Unicode 字符计数。
pub fn clean_name(raw: &str) -> String {
    let mut name: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .skip_while(|c| c.is_whitespace())
        .take(64)
        .collect();
    name.truncate(name.trim_end().len());
    name
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SavedTab {
    pub id: u64,
    pub space: u64,
    pub profile: u64,
    pub tier: Tier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<Arc<Pin>>,
    pub title: String,
    pub url: String,
    pub last_seen: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Archived {
    pub tab: SavedTab,
    pub archived_at: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpaceColor {
    Iris,
    Lagoon,
    Pine,
    Clay,
    Rose,
    Slate,
}

impl SpaceColor {
    pub const ALL: [Self; 6] = [
        Self::Iris,
        Self::Lagoon,
        Self::Pine,
        Self::Clay,
        Self::Rose,
        Self::Slate,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Iris => "Iris",
            Self::Lagoon => "Lagoon",
            Self::Pine => "Pine",
            Self::Clay => "Clay",
            Self::Rose => "Rose",
            Self::Slate => "Slate",
        }
    }

    pub fn accent(self, dark: bool) -> u32 {
        let (day, night) = match self {
            Self::Iris => (0x6054c9, 0xb6aaff),
            Self::Lagoon => (0x1965ab, 0x82c0ff),
            Self::Pine => (0x107663, 0x86dcc9),
            Self::Clay => (0xa55726, 0xf5b081),
            Self::Rose => (0xb13f67, 0xff9fc2),
            Self::Slate => (0x476179, 0xa1c3dc),
        };
        if dark { night } else { day }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Expiry {
    TwelveHours,
    Day,
    Week,
    ThirtyDays,
    Never,
}

impl Expiry {
    pub const ALL: [Self; 5] = [
        Self::TwelveHours,
        Self::Day,
        Self::Week,
        Self::ThirtyDays,
        Self::Never,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::TwelveHours => "12 hours",
            Self::Day => "24 hours",
            Self::Week => "7 days",
            Self::ThirtyDays => "30 days",
            Self::Never => "Never",
        }
    }

    pub fn deadline(self, last_seen: u64) -> Option<u64> {
        let hours = match self {
            Self::TwelveHours => 12,
            Self::Day => 24,
            Self::Week => 7 * 24,
            Self::ThirtyDays => 30 * 24,
            Self::Never => return None,
        };
        Some(last_seen.saturating_add(hours * 3_600_000))
    }
}

const VERSION: u32 = 1;

impl Default for Workspace {
    fn default() -> Self {
        let mut workspace = Self {
            version: VERSION,
            next_id: 1,
            active: 0,
            profiles: Vec::new(),
            spaces: Vec::new(),
            favorites: Vec::new(),
            archive: Arc::default(),
            archive_after: Expiry::Day,
            boosts: BoostStore::default(),
            sidebar_open: true,
            sidebar_width: DEFAULT_SIDEBAR_WIDTH,
            record_history: true,
            reduce_motion: false,
            search_engine: SearchEngine::default(),
            previews: LinkPreviews::default(),
            experiments: Experiments::default(),
        };
        workspace.active = workspace.create_space("Personal".into(), None);
        workspace
    }
}

impl Workspace {
    /// 待写盘的工作区快照共享归档，只有归档变化时才需要分离旧版本。
    pub fn archive_mut(&mut self) -> &mut Vec<Archived> {
        Arc::make_mut(&mut self.archive)
    }

    /// 小窗只继承当前账号和空间配置，不复制归档、收藏或主窗标签的视图状态。
    pub fn for_little(&self) -> Self {
        let mut space = self.current().clone();
        space.selected = None;
        space.split = Split::default();
        let profile = self
            .profiles
            .iter()
            .find(|p| p.id == space.profile)
            .expect("current space profile");
        Self {
            version: self.version,
            next_id: self.next_id,
            active: space.id,
            spaces: vec![space],
            profiles: vec![profile.clone()],
            favorites: Vec::new(),
            archive: Arc::default(),
            archive_after: self.archive_after,
            boosts: self.boosts.for_profile(profile.id),
            sidebar_open: self.sidebar_open,
            sidebar_width: self.sidebar_width,
            record_history: self.record_history,
            reduce_motion: self.reduce_motion,
            search_engine: self.search_engine,
            previews: self.previews,
            experiments: self.experiments,
        }
    }

    pub fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    pub fn current(&self) -> &Space {
        self.spaces
            .iter()
            .find(|s| s.id == self.active)
            .expect("current space")
    }

    pub fn current_mut(&mut self) -> &mut Space {
        self.spaces
            .iter_mut()
            .find(|s| s.id == self.active)
            .expect("current space")
    }

    pub fn profile_name(&self, profile: u64) -> &str {
        &self
            .profiles
            .iter()
            .find(|p| p.id == profile)
            .expect("space profile")
            .name
    }

    pub fn adjacent(&self, direction: i32) -> u64 {
        let index = self
            .spaces
            .iter()
            .position(|s| s.id == self.active)
            .expect("current space");
        self.spaces[(index as i32 + direction).rem_euclid(self.spaces.len() as i32) as usize].id
    }

    pub fn create_profile(&mut self, name: String) -> u64 {
        let id = self.next_id();
        self.profiles.push(Profile::new(id, name));
        id
    }

    pub fn create_space(&mut self, name: String, profile: Option<u64>) -> u64 {
        let profile = profile.unwrap_or_else(|| self.create_profile(name.clone()));
        let id = self.next_id();
        let color = SpaceColor::ALL[self.spaces.len() % SpaceColor::ALL.len()];
        self.spaces.push(Space {
            id,
            name,
            profile,
            color,
            folders: Vec::new(),
            selected: None,
            split: Split::default(),
        });
        id
    }

    pub fn create_folder(&mut self, name: String) -> u64 {
        let id = self.next_id();
        self.current_mut().folders.push(Folder {
            id,
            name,
            collapsed: false,
        });
        id
    }

    pub fn forget_tab(&mut self, id: u64) {
        for space in &mut self.spaces {
            if space.selected == Some(id) {
                space.selected = None;
            }
            space.split.remove(id);
        }
    }
}

/// 工作区记录标签最近使用时间和归档时间所用的 Unix 毫秒时间戳。
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// 禁止把地址中的凭据、整份 data: 文档或不可重访的内部页写进恢复文件。
pub fn restorable(raw: &str) -> Option<String> {
    // 旧版允许 64 KiB 原文，每个 UTF-8 字节经百分号编码后最多占三个字节。
    // 输入与输出共用上限，保证已存地址下次启动仍能通过同一检查。
    const LIMIT: usize = 3 * 64 * 1024;
    if let Some(page) = InternalPage::parse(raw) {
        return Some(page.url().to_owned());
    }
    if raw == START_URL || raw == "about:blank" {
        return Some(raw.to_owned());
    }
    if raw.len() > LIMIT || !(raw.starts_with("http://") || raw.starts_with("https://")) {
        return None;
    }
    let mut url = url::Url::parse(raw).ok()?;
    url.set_password(None).ok()?;
    url.set_username("").ok()?;
    (url.as_str().len() <= LIMIT).then(|| url.into())
}

/// 每个空间记住最近一组并排的标签。焦点移出组时挂起，返回任一成员即恢复。
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Split {
    pub panes: Vec<Pane>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pane {
    pub id: u64,
    pub weight: f32,
}

impl Split {
    pub const LIMIT: usize = 4;
    pub const GAP: f32 = 7.;

    pub fn contains(&self, id: u64) -> bool {
        self.panes.iter().any(|p| p.id == id)
    }

    pub fn insert(&mut self, host: u64, id: u64, left: bool) -> bool {
        if id == host {
            return false;
        }
        if !self.contains(host) {
            self.panes = vec![Pane {
                id: host,
                weight: 1.,
            }];
        }
        if let Some(from) = self.panes.iter().position(|p| p.id == id) {
            let item = self.panes.remove(from);
            let to = self
                .panes
                .iter()
                .position(|p| p.id == host)
                .expect("split host");
            self.panes.insert(to + usize::from(!left), item);
            return true;
        }
        if self.panes.len() == Self::LIMIT {
            return false;
        }
        let index = self
            .panes
            .iter()
            .position(|p| p.id == host)
            .expect("split host");
        self.panes
            .insert(index + usize::from(!left), Pane { id, weight: 1. });
        self.balance();
        true
    }

    pub fn remove(&mut self, id: u64) {
        if !self.contains(id) {
            return;
        }
        self.panes.retain(|p| p.id != id);
        if self.panes.len() < 2 {
            self.panes.clear();
        } else {
            self.balance();
        }
    }

    pub fn balance(&mut self) {
        let count = self.panes.len();
        for pane in &mut self.panes {
            pane.weight = 1. / count as f32;
        }
    }

    pub fn available(&self, width: f32) -> f32 {
        (width - Self::GAP * self.panes.len().saturating_sub(1) as f32).max(1.)
    }

    /// 累计边界在设备像素上对齐，避免分隔线与相邻两侧各自取整导致的空隙。
    pub fn edge(&self, at: usize, width: f32, scale: f32) -> f32 {
        let weight = self
            .panes
            .iter()
            .take(at + 1)
            .map(|p| p.weight)
            .sum::<f32>();
        let logical = weight * self.available(width) + Self::GAP * at as f32;
        (logical * scale).round() / scale
    }

    /// 拖动时只改变相邻两栏，限制最小宽度并兼顾小窗口。
    pub fn resize(&mut self, divider: usize, x: f32, width: f32) {
        if divider + 1 >= self.panes.len() {
            return;
        }
        let usable = self.available(width);
        let pair = self.panes[divider].weight + self.panes[divider + 1].weight;
        let start = self.panes[..divider].iter().map(|p| p.weight).sum::<f32>();
        let min = (144. / usable).min(pair * 0.44);
        let left = ((x - Self::GAP * divider as f32) / usable - start).clamp(min, pair - min);
        self.panes[divider].weight = left;
        self.panes[divider + 1].weight = pair - left;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_workspaces_allow_motion_and_preserve_later_changes() -> serde_json::Result<()> {
        let mut saved = serde_json::to_value(Workspace::default())?;
        let fields = saved.as_object_mut().expect("workspace object");
        assert_eq!(fields.remove("reduce_motion"), Some(false.into()));
        let mut workspace: Workspace = serde_json::from_value(saved)?;
        assert!(!workspace.reduce_motion);
        workspace.reduce_motion = true;
        let saved = serde_json::to_vec(&workspace)?;
        let restored: Workspace = serde_json::from_slice(&saved)?;
        assert!(restored.reduce_motion);
        assert!(restored.for_little().reduce_motion);
        Ok(())
    }

    #[test]
    fn spaces_isolate_by_default_and_can_share_an_existing_profile() {
        let mut w = Workspace::default();
        let first = w.active;
        let account = w.current().profile;
        let second = w.create_space("Work".into(), None);
        assert_eq!(w.adjacent(1), second);
        w.active = second;
        assert_ne!(w.current().profile, account);
        assert_eq!(w.adjacent(1), first);
        w.create_space("Writing".into(), Some(account));
        assert_eq!(w.profiles.len(), 2);
        assert_eq!(w.spaces[2].profile, account);
        assert_ne!(w.spaces[0].color, w.spaces[1].color);
    }

    #[test]
    fn expires_only_at_the_configured_deadline() {
        assert_eq!(Expiry::TwelveHours.deadline(10), Some(43_200_010));
        assert_eq!(Expiry::Day.deadline(10), Some(86_400_010));
        assert_eq!(Expiry::Week.deadline(10), Some(604_800_010));
        assert_eq!(Expiry::ThirtyDays.deadline(10), Some(2_592_000_010));
        assert_eq!(Expiry::Never.deadline(10), None);
        assert_eq!(Expiry::Day.deadline(u64::MAX), Some(u64::MAX));
    }

    #[test]
    fn missing_preferences_preserve_behavior_and_ignore_retired_experiments()
    -> serde_json::Result<()> {
        let mut saved = serde_json::to_value(Workspace::default())?;
        let fields = saved.as_object_mut().expect("workspace");
        for field in ["previews", "experiments", "search_engine"] {
            fields.remove(field);
        }
        let mut workspace: Workspace = serde_json::from_value(saved)?;
        assert!(workspace.previews.pinned_links && workspace.previews.shift_click);
        assert_eq!(workspace.search_engine, SearchEngine::DuckDuckGo);
        assert_eq!(workspace.experiments, Experiments::default());
        workspace.previews.pinned_links = false;
        workspace.search_engine = SearchEngine::Bing;
        let mut saved = serde_json::to_value(workspace)?;
        saved["experiments"] = serde_json::json!({"tab_switcher":true,"removed":true});
        let restored: Workspace = serde_json::from_value(saved)?;
        assert!(restored.experiments.tab_switcher && !restored.experiments.hover_sidebar);
        let little = restored.for_little();
        assert!(!little.previews.pinned_links && little.previews.shift_click);
        assert_eq!(little.search_engine, SearchEngine::Bing);
        Ok(())
    }

    #[test]
    fn restored_settings_routes_drop_no_arbitrary_url_parts() {
        assert_eq!(
            restorable("verve://flags/").as_deref(),
            Some("verve://flag")
        );
        assert_eq!(
            restorable("verve://settings/storage").as_deref(),
            Some("verve://settings/storage")
        );
        assert_eq!(restorable("verve://settings?profile=2"), None);
        assert_eq!(restorable("verve://settings/made-up"), None);
    }

    #[test]
    fn split_tracks_identity_and_only_resizes_adjacent_panes() {
        let mut split = Split::default();
        assert!(split.insert(10, 11, true));
        assert!(split.insert(10, 12, false));
        assert!(split.insert(10, 13, false));
        assert!(!split.insert(10, 14, false));
        assert_eq!(
            split.panes.iter().map(|p| p.id).collect::<Vec<_>>(),
            [11, 10, 13, 12]
        );
        let outside = split.panes[0].weight;
        split.resize(1, 600., 1021.);
        assert_eq!(split.panes[0].weight, outside);
        assert!((split.panes.iter().map(|p| p.weight).sum::<f32>() - 1.).abs() < 0.001);
        split.remove(10);
        split.remove(11);
        split.remove(13);
        assert!(split.panes.is_empty());
    }

    #[test]
    fn persisted_urls_fit_the_same_limit_after_encoding() {
        let raw = format!("https://host.test/{}", "文".repeat(20_000));
        let encoded = restorable(&raw).expect("旧版可保存的中文地址");
        assert!(encoded.len() > 64 * 1024);
        assert_eq!(restorable(&encoded).as_deref(), Some(encoded.as_str()));

        let too_long = format!("https://host.test/{}", "文".repeat(22_000));
        assert!(restorable(&too_long).is_none());
    }

    #[test]
    fn persistence_does_not_keep_credentials_or_inline_documents() {
        assert_eq!(
            restorable("https://me:pw@host.test/path").as_deref(),
            Some("https://host.test/path")
        );
        assert_eq!(restorable("file:///private"), None);
        assert_eq!(restorable("data:text/html,private"), None);
    }
}

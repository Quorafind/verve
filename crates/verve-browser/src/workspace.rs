//! 持久工作区只保存可恢复的导航信息。Cookie、页面运行时和 Peek 均不序列化。

mod folders;
mod store;

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::appearance::Appearance;
use crate::boosts::BoostStore;
use crate::shell::components::Config;
use crate::shell::layout::DEFAULT_SIDEBAR_WIDTH;
use crate::url_bar::{InternalPage, START_URL, SearchEngine};
use crate::web_language::WebLanguage;

pub(crate) use folders::FolderNode;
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
    #[serde(
        default,
        deserialize_with = "read_components",
        serialize_with = "write_components"
    )]
    pub components: Config,
    pub record_history: bool,
    #[serde(default)]
    pub reduce_motion: bool,
    #[serde(default)]
    pub search_engine: SearchEngine,
    #[serde(default)]
    pub web_language: WebLanguage,
    #[serde(default)]
    pub appearance: Appearance,
    #[serde(default)]
    pub previews: LinkPreviews,
    #[serde(default)]
    pub experiments: Experiments,
    #[serde(default)]
    pub downloads: crate::downloads::Preferences,
}

// 左栏宽度与开关沿用原工作区字段。旧版本、未知组件或损坏的布局不能阻止恢复页面。
fn read_components<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Config, D::Error> {
    let raw = serde_json::Value::deserialize(d)?;
    let mut config = serde_json::from_value::<Config>(raw).unwrap_or_default();
    config.normalize();
    Ok(config)
}

fn write_components<S: serde::Serializer>(config: &Config, s: S) -> Result<S::Ok, S::Error> {
    use serde::ser::SerializeStruct;
    let mut out = s.serialize_struct("Components", 7)?;
    out.serialize_field("left", &config.left)?;
    out.serialize_field("right", &config.right)?;
    out.serialize_field("top", &config.top)?;
    out.serialize_field("hidden", &config.hidden)?;
    out.serialize_field("hiddenControls", &config.hidden_controls)?;
    out.serialize_field("rightOpen", &config.right_open)?;
    out.serialize_field("rightWidth", &config.right_width)?;
    out.end()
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
    #[serde(default)]
    pub glass: Glass,
    pub folders: Vec<Folder>,
    pub selected: Option<u64>,
    pub split: Split,
}

/// 以百分比存储每个空间独立的材质参数。旧工作区与缺少单项的配置使用默认值。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Glass {
    #[serde(deserialize_with = "read_percent")]
    pub intensity: u8,
    #[serde(deserialize_with = "read_percent")]
    pub grain: u8,
}

fn read_percent<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u8, D::Error> {
    Ok(i64::deserialize(d)?.clamp(0, 100) as u8)
}

impl Default for Glass {
    fn default() -> Self {
        Self {
            intensity: 65,
            grain: 18,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Folder {
    pub id: u64,
    pub name: String,
    pub collapsed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<u64>,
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
            components: Config::default(),
            record_history: true,
            reduce_motion: false,
            search_engine: SearchEngine::default(),
            web_language: WebLanguage::default(),
            appearance: Appearance::default(),
            previews: LinkPreviews::default(),
            experiments: Experiments::default(),
            downloads: Default::default(),
        };
        workspace.active = workspace.create_space("Personal".into(), None);
        workspace
    }
}

impl Workspace {
    /// 在设置中选择下载文件夹。返回显示给用户的结果。
    pub fn choose_download_folder(
        &mut self,
        folder: &std::path::Path,
    ) -> Result<&'static str, &'static str> {
        self.downloads.set_folder(Some(folder))?;
        Ok("New downloads will be saved in this folder.")
    }

    pub fn component_config(&self) -> Config {
        Config {
            left_open: self.sidebar_open,
            left_width: self.sidebar_width,
            ..self.components.clone()
        }
    }

    pub fn set_component_config(&mut self, mut config: Config) {
        config.normalize();
        self.sidebar_open = config.left_open;
        self.sidebar_width = config.left_width;
        self.components = config;
    }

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
            components: self.component_config(),
            record_history: self.record_history,
            reduce_motion: self.reduce_motion,
            search_engine: self.search_engine,
            web_language: self.web_language,
            appearance: self.appearance,
            previews: self.previews,
            experiments: self.experiments,
            downloads: self.downloads.clone(),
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
            glass: Glass::default(),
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
            parent: None,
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
    const MIN_WIDTH: f32 = 144.;

    pub fn contains(&self, id: u64) -> bool {
        self.panes.iter().any(|p| p.id == id)
    }

    pub fn insert(&mut self, host: u64, id: u64, left: bool) -> bool {
        self.insert_pane(host, id, left, None)
    }

    /// 网页落点只拆分目标栏。width 是包含所有分隔线的内容区逻辑宽度。
    pub fn insert_at_page(&mut self, host: u64, id: u64, left: bool, width: f32) -> bool {
        self.insert_pane(host, id, left, Some(width))
    }

    fn insert_pane(&mut self, host: u64, id: u64, left: bool, width: Option<f32>) -> bool {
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
        if self.panes.len() >= Self::LIMIT {
            return false;
        }
        let index = self
            .panes
            .iter()
            .position(|p| p.id == host)
            .expect("split host");
        let weight = width.and_then(|w| self.halve_pane(index, w));
        self.panes.insert(
            index + usize::from(!left),
            Pane {
                id,
                weight: weight.unwrap_or_default(),
            },
        );
        if weight.is_none() {
            self.balance();
        }
        true
    }

    /// 在插入前算出新旧两栏共用的权重。几何或已保存比例无效时交给调用方均分。
    fn halve_pane(&mut self, index: usize, width: f32) -> Option<f32> {
        let usable = width - Self::GAP * self.panes.len() as f32;
        if !usable.is_finite() || usable <= Self::MIN_WIDTH * (self.panes.len() + 1) as f32 {
            return None;
        }
        let total = self.panes.iter().map(|p| p.weight).sum::<f32>();
        let old = self.available(width);
        if !total.is_finite()
            || (total - 1.).abs() > 0.001
            || self.panes.iter().any(|p| p.weight * old < 1.)
        {
            return None;
        }
        // 先还原为逻辑宽度，新增的分隔线由目标栏承担。仅在目标过窄时，
        // 其余各栏按超过最小宽度的部分等比例让出空间。
        let min = Self::MIN_WIDTH;
        let mut spare = 0.;
        for (i, pane) in self.panes.iter_mut().enumerate() {
            pane.weight = pane.weight / total * old;
            if i != index {
                spare += (pane.weight - min).max(0.);
            }
        }
        let pair = self.panes[index].weight - Self::GAP;
        let needed = (2. * min - pair).max(0.);
        let share = if spare > 0. {
            (needed / spare).min(1.)
        } else {
            0.
        };
        let half = pair.max(2. * min) * 0.5 / usable;
        for (i, pane) in self.panes.iter_mut().enumerate() {
            pane.weight = if i == index {
                half
            } else {
                (pane.weight - (pane.weight - min).max(0.) * share) / usable
            };
        }
        Some(half)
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
        let min = (Self::MIN_WIDTH / usable).min(pair * 0.44);
        let left = ((x - Self::GAP * divider as f32) / usable - start).clamp(min, pair - min);
        self.panes[divider].weight = left;
        self.panes[divider + 1].weight = pair - left;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glass_settings_migrate_without_changing_existing_space_colors() -> serde_json::Result<()> {
        let mut original = Workspace::default();
        original.current_mut().color = SpaceColor::Rose;
        original.create_space("Work".into(), None);
        let mut data = serde_json::to_value(&original)?;
        data["spaces"][0]
            .as_object_mut()
            .expect("space")
            .remove("glass");
        data["spaces"][1]["glass"] = serde_json::json!({"grain": 130});
        let mut w: Workspace = serde_json::from_value(data)?;
        assert_eq!(w.current().color, SpaceColor::Rose);
        assert_eq!(w.current().glass, Glass::default());
        assert_eq!(
            w.spaces[1].glass,
            Glass {
                intensity: 65,
                grain: 100
            }
        );
        w.current_mut().glass = Glass {
            intensity: 20,
            grain: 0,
        };
        let next: Workspace = serde_json::from_slice(&serde_json::to_vec(&w)?)?;
        assert_eq!(next.current().glass, w.current().glass);
        assert_ne!(next.spaces[1].glass, next.current().glass);
        Ok(())
    }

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
        for field in [
            "previews",
            "experiments",
            "search_engine",
            "web_language",
            "appearance",
        ] {
            fields.remove(field);
        }
        let mut workspace: Workspace = serde_json::from_value(saved)?;
        assert!(workspace.previews.pinned_links && workspace.previews.shift_click);
        assert_eq!(workspace.search_engine, SearchEngine::DuckDuckGo);
        assert_eq!(workspace.web_language, WebLanguage::System);
        assert_eq!(workspace.appearance, Appearance::System);
        assert_eq!(workspace.experiments, Experiments::default());
        workspace.previews.pinned_links = false;
        workspace.search_engine = SearchEngine::Bing;
        workspace.web_language = WebLanguage::English;
        workspace.appearance = Appearance::Dark;
        let mut saved = serde_json::to_value(workspace)?;
        saved["experiments"] = serde_json::json!({"tab_switcher":true,"removed":true});
        let restored: Workspace = serde_json::from_value(saved)?;
        assert!(restored.experiments.tab_switcher && !restored.experiments.hover_sidebar);
        let little = restored.for_little();
        assert!(!little.previews.pinned_links && little.previews.shift_click);
        assert_eq!(little.search_engine, SearchEngine::Bing);
        assert_eq!(little.web_language, WebLanguage::English);
        assert_eq!(little.appearance, Appearance::Dark);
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
    fn page_drop_preserves_outer_edges_and_splits_the_target_at_fractional_scale() {
        let width = 1214.4;
        let scale = 1.25;
        let mut split = Split::default();
        split.insert(1, 2, false);
        split.insert(2, 3, false);
        for (pane, weight) in split.panes.iter_mut().zip([0.2, 0.5, 0.3]) {
            pane.weight = weight;
        }
        let before = split.clone();
        assert!(split.insert_at_page(2, 4, true, width));
        assert_eq!(
            split.panes.iter().map(|p| p.id).collect::<Vec<_>>(),
            [1, 4, 2, 3]
        );
        assert_eq!(split.edge(0, width, scale), before.edge(0, width, scale));
        assert_eq!(split.edge(2, width, scale), before.edge(1, width, scale));
        assert_eq!(split.edge(3, width, scale), before.edge(2, width, scale));
        let half = (before.available(width) * 0.5 - Split::GAP) / 2.;
        for pane in &split.panes[1..3] {
            assert!((pane.weight * split.available(width) - half).abs() < 0.001);
        }
        let full = split.clone();
        assert!(!split.insert_at_page(2, 5, true, width));
        assert!(!split.insert_at_page(2, 2, true, width));
        assert_eq!(split, full);
        assert!(split.insert_at_page(3, 1, false, width));
        assert_eq!(split.panes[3], full.panes[0]);
        assert_eq!(split.panes[..3], full.panes[1..]);
    }

    #[test]
    fn page_drop_borrows_only_spare_width_and_recovers_from_invalid_geometry() {
        let mut split = Split::default();
        assert!(split.insert_at_page(1, 2, false, 1014.));
        assert_eq!(split.panes[0].weight, 0.5);
        split.insert(2, 3, false);
        // 两个相邻页面分别能让出 200 和 400，目标栏缺 39。
        let width = 344. + 256. + 544. + 2. * Split::GAP;
        let usable = split.available(width);
        for (pane, size) in split.panes.iter_mut().zip([344., 256., 544.]) {
            pane.weight = size / usable;
        }
        assert!(split.insert_at_page(2, 4, false, width));
        for (pane, size) in split.panes.iter().zip([331., 144., 144., 518.]) {
            assert!((pane.weight * split.available(width) - size).abs() < 0.001);
        }
        for w in [0., -1., 10., 302., f32::INFINITY, f32::NAN] {
            let mut split = Split::default();
            split.insert(1, 2, false);
            assert!(split.insert_at_page(1, 3, false, w));
            assert!(split.panes.iter().all(|pane| pane.weight == 1. / 3.));
        }
    }

    #[test]
    fn page_drop_normalizes_saved_rounding_and_replaces_bad_weights() {
        for first in [0.6007, 0., -0.2, 12., f32::NAN, f32::INFINITY] {
            let mut split = Split::default();
            split.insert(1, 2, false);
            split.panes[0].weight = first;
            split.panes[1].weight = 0.4;
            assert!(split.insert_at_page(1, 3, false, 1200.));
            assert!(
                split
                    .panes
                    .iter()
                    .all(|p| p.weight.is_finite() && p.weight > 0.)
            );
            assert!((split.panes.iter().map(|p| p.weight).sum::<f32>() - 1.).abs() < 1e-6);
        }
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

//! 每行控件只维护一份动作描述，键盘、读屏和鼠标共享顺序及禁用状态。

use super::{Action, Change, Experiment};
use crate::appearance::Appearance;
use crate::cookies::BrowserCookies;
use crate::downloads::folder_label;
use crate::extensions::ExtensionChange;
use crate::locations::{Location, Locations};
use crate::protection::{Counts, Settings as Rules};
use crate::shell::browsing_data::Data;
use crate::shell::default_browser::DefaultBrowser;
use crate::shell::icons::ChromeIcon as Icon;
use crate::url_bar::InternalPage as Section;
use crate::url_bar::SearchEngine;
use crate::web_language::WebLanguage;
use crate::workspace::Expiry;
use crate::workspace::Workspace;

#[derive(Clone, Copy)]
pub enum ControlKind {
    Button,
    Switch(bool),
    Choice(bool),
}

pub struct Control {
    pub label: &'static str,
    pub action: Option<Action>,
    pub kind: ControlKind,
}

pub struct Row {
    pub icon: Icon,
    pub title: String,
    pub detail: String,
    pub controls: Vec<Control>,
    pub highlight: bool,
}

impl Row {
    fn new(icon: Icon, title: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            icon,
            title: title.into(),
            detail: detail.into(),
            controls: vec![],
            highlight: false,
        }
    }

    fn highlight(mut self) -> Self {
        self.highlight = true;
        self
    }

    fn button(mut self, label: &'static str, action: Action) -> Self {
        self.controls.push(Control {
            label,
            action: Some(action),
            kind: ControlKind::Button,
        });
        self
    }

    fn choice(mut self, label: &'static str, chosen: bool, action: Action) -> Self {
        self.controls.push(Control {
            label,
            action: Some(action),
            kind: ControlKind::Choice(chosen),
        });
        self
    }

    fn toggle(mut self, checked: bool, action: Option<Action>) -> Self {
        self.controls.push(Control {
            label: if checked { "On" } else { "Off" },
            action,
            kind: ControlKind::Switch(checked),
        });
        self
    }
}

/// 页面只借用工作区和当前账号的配置。来源站点和例外分页由各标签独立保留。
pub struct Preferences<'a> {
    pub workspace: &'a Workspace,
    pub writable: bool,
    pub locations: Option<&'a Locations>,
    pub rules: Option<&'a Rules>,
    pub extensions: Vec<verve_extensions::ExtensionSummary>,
    pub counts: Counts,
    pub site: Option<&'a str>,
    pub exceptions_page: usize,
    /// 正在等待确认的清除操作。
    pub confirm: Option<Data>,
    pub default_browser: DefaultBrowser,
}

impl Preferences<'_> {
    pub fn rows(&self, section: Section) -> Vec<Row> {
        let mut rows = match section {
            Section::Settings => self.general_rows(),
            Section::Flags => self.experiment_rows(),
            Section::Protection | Section::Extensions => {
                let Some(rules) = self.rules else {
                    return vec![Row::new(
                        Icon::Lock,
                        "Rules unavailable",
                        "The saved settings could not be read. Your original files are unchanged.",
                    )];
                };
                if section == Section::Protection {
                    self.protection_rows(rules)
                } else {
                    extension_rows(rules, &self.extensions)
                }
            }
            Section::Storage => return self.storage_rows(),
        };
        if !self.writable {
            rows.push(Row::new(
                Icon::Clock,
                "Session only",
                "Changes in this window won't be saved when Verve closes.",
            ));
        }
        rows
    }

    fn general_rows(&self) -> Vec<Row> {
        let previews = &self.workspace.previews;
        let rows = [
            self.search_row(),
            self.appearance_row(),
            self.language_row(),
            self.archive_row(),
            self.folder_row(),
            Row::new(
                Icon::FolderOpen,
                "Ask where to save each file",
                "Choose a name and folder before every download.",
            )
            .toggle(self.workspace.downloads.ask, Some(Action::AskDownloads)),
            Row::new(
                Icon::Pin,
                "Peek from Pinned tabs and Favorites",
                "Preview links to other origins without leaving the pinned page.",
            )
            .toggle(previews.pinned_links, Some(Action::PinnedPeek)),
            Row::new(
                Icon::Eye,
                "Shift-click to Peek",
                "Hold Shift while clicking a link to preview it in place.",
            )
            .toggle(previews.shift_click, Some(Action::ShiftPeek)),
            Row::new(
                Icon::View,
                "Reduce motion on websites",
                "Ask sites to limit animation. Reload open pages when you're ready.",
            )
            .toggle(self.workspace.reduce_motion, Some(Action::Motion)),
        ];
        self.default_browser_row().into_iter().chain(rows).collect()
    }

    /// 系统不能更换默认浏览器时没有这一行。
    fn default_browser_row(&self) -> Option<Row> {
        let row = |detail: String| Row::new(Icon::Globe, "Default browser", detail);
        match &self.default_browser {
            DefaultBrowser::Unavailable => None,
            DefaultBrowser::Verve => Some(row(
                "Links from other apps open in Verve Browser.".to_owned()
            )),
            DefaultBrowser::Other(name) => {
                let detail = match name.as_str() {
                    "" => "Links from other apps don't open in Verve Browser.".to_owned(),
                    name => format!("Links from other apps open in {name}."),
                };
                Some(row(detail).button("Use Verve…", Action::DefaultBrowser))
            }
        }
    }

    fn search_row(&self) -> Row {
        let row = Row::new(
            Icon::Search,
            "Search engine",
            "Used for searches from the address bar and Command Bar.",
        );
        let current = self.workspace.search_engine;
        SearchEngine::ALL.into_iter().fold(row, |row, engine| {
            row.choice(engine.name(), current == engine, Action::Search(engine))
        })
    }

    fn appearance_row(&self) -> Row {
        let row = Row::new(
            Icon::Moon,
            "Appearance",
            "For the browser and for websites that offer a dark design.",
        );
        let current = self.workspace.appearance;
        Appearance::ALL.into_iter().fold(row, |row, choice| {
            row.choice(choice.name(), current == choice, Action::Appearance(choice))
        })
    }

    fn language_row(&self) -> Row {
        let current = self.workspace.web_language;
        let row = Row::new(
            Icon::Globe,
            "Website language",
            format!(
                "Sites are asked for {}. Reload open pages to update them.",
                current.list().replace(',', ", ")
            ),
        );
        WebLanguage::ALL.into_iter().fold(row, |row, choice| {
            row.choice(choice.name(), current == choice, Action::Language(choice))
        })
    }

    fn archive_row(&self) -> Row {
        let row = Row::new(
            Icon::Archive,
            "Auto-archive Today tabs",
            "Move inactive tabs to the archive. Pinned tabs and Favorites stay in place.",
        );
        let current = self.workspace.archive_after;
        Expiry::ALL.into_iter().fold(row, |row, expiry| {
            row.choice(expiry.label(), current == expiry, Action::Expiry(expiry))
        })
    }

    fn folder_row(&self) -> Row {
        let downloads = &self.workspace.downloads;
        let row = Row::new(
            Icon::Download,
            "Downloads folder",
            downloads.folder().map_or_else(
                || "Choose where to save files.".to_owned(),
                |path| folder_label(&path),
            ),
        )
        .button("Change…", Action::ChooseDownloads);
        if downloads.folder.is_some() {
            row.button("Use default", Action::ResetDownloads)
        } else {
            row
        }
    }

    fn experiment_rows(&self) -> Vec<Row> {
        let flags = self.workspace.experiments;
        let mut rows = vec![Row::new(Icon::Sparkles, "Try new features",
            "Changes apply immediately across this workspace. These features may change or disappear.")
            .highlight()];
        for flag in Experiment::ALL {
            let icon = match flag {
                Experiment::CompactFavorites => Icon::Star,
                Experiment::TabSwitcher => Icon::Layers,
                Experiment::HoverSidebar => Icon::Sidebar,
            };
            rows.push(
                Row::new(icon, flag.name(), flag.description())
                    .toggle(flag.enabled(flags), Some(Action::Toggle(flag))),
            );
        }
        rows.push(
            Row::new(
                Icon::Restore,
                "Restore defaults",
                "Turn off all experiments. Other settings stay the same.",
            )
            .button("Reset all", Action::ResetExperiments),
        );
        rows
    }

    fn protection_rows(&self, rules: &Rules) -> Vec<Row> {
        let counts = self.counts;
        let mut rows = vec![
            Row::new(
                Icon::Lock,
                format!("{} requests blocked in this profile", counts.total()),
                format!(
                    "This session   ·   {} ads   ·   {} trackers   ·   {} from extensions",
                    counts.ads, counts.trackers, counts.plugins
                ),
            )
            .highlight(),
            Row::new(
                Icon::Eye,
                "Block trackers",
                "Stop requests to known third-party tracking services.",
            )
            .toggle(rules.trackers, Some(Action::Rule(Change::Trackers))),
            Row::new(
                Icon::View,
                "Block ads",
                "Block requests to known third-party advertising networks.",
            )
            .toggle(rules.ads, Some(Action::Rule(Change::Ads))),
        ];
        let site = self.site;
        if let Some(host) = site {
            let paused = rules.paused.contains(host);
            let title = if paused {
                "Protection paused"
            } else {
                "Site protection"
            };
            rows.push(
                Row::new(
                    Icon::Globe,
                    format!("{title} · {host}"),
                    "Pausing skips all rules and extensions for this host.",
                )
                .button(
                    if paused { "Resume" } else { "Pause" },
                    Action::Rule(Change::Pause(host.to_owned())),
                ),
            );
        } else {
            rows.push(Row::new(
                Icon::Globe,
                "Site exceptions",
                "Select the shield on a website to manage protection for that host.",
            ));
        }
        self.append_exceptions(&mut rows, rules);
        rows
    }

    fn append_exceptions(&self, rows: &mut Vec<Row>, rules: &Rules) {
        let site = self.site;
        let requested = self.exceptions_page;
        // 限制每帧构建的控件数量。当前网站已在上方单独显示。
        const PAGE_SIZE: usize = 20;
        let here = site.is_some_and(|host| rules.paused.contains(host));
        let pages = (rules.paused.len() - usize::from(here)).div_ceil(PAGE_SIZE);
        let page = requested.min(pages.saturating_sub(1));
        if pages > 1 {
            let mut pager = Row::new(
                Icon::Globe,
                "Site exceptions",
                format!("Page {} of {}", page + 1, pages),
            );
            if page > 0 {
                pager = pager.button("Previous", Action::ExceptionsPage(page - 1));
            }
            if page + 1 < pages {
                pager = pager.button("Next", Action::ExceptionsPage(page + 1));
            }
            rows.push(pager);
        }
        for host in rules
            .paused
            .iter()
            .filter(|host| site != Some(host.as_str()))
            .skip(page * PAGE_SIZE)
            .take(PAGE_SIZE)
        {
            rows.push(
                Row::new(Icon::Globe, host, "Protection paused")
                    .button("Resume", Action::Rule(Change::Pause(host.clone()))),
            );
        }
    }

    fn storage_rows(&self) -> Vec<Row> {
        let profile = self.workspace.current().profile;
        let current = self
            .workspace
            .profiles
            .iter()
            .find(|p| p.id == profile)
            .expect("current profile");
        let Some(paths) = self.locations.filter(|_| self.writable) else {
            return vec![
                Row::new(
                    Icon::Clock,
                    "Session only",
                    "This window cannot write a workspace. Open Verve with a writable data folder to manage storage.",
                ),
                self.clear_row(Data::Site, &current.name),
                self.clear_row(Data::Cache, &current.name),
            ];
        };
        let switching = paths.changed(Location::Workspace);
        let persistence = if cfg!(windows) {
            "Stay signed in to websites. Cookies and local storage are encrypted with your Windows account. Turning this off deletes the saved copy."
        } else if cfg!(target_os = "macos") {
            "Stay signed in to websites. Cookies and local storage are encrypted with a key in your Keychain. Turning this off deletes the saved copy."
        } else {
            "Encrypted storage requires Windows or macOS. This profile uses session memory."
        };
        let folders = if switching {
            "Restart to use the selected workspace before changing its other folders. No files are moved."
        } else {
            "Folder changes take effect on restart. Old files stay in place. Choose a private folder you trust."
        };
        let mut rows = vec![
            Row::new(
                Icon::History,
                "Record browsing history",
                "All profiles · Pausing leaves earlier visits and manual snapshots intact.",
            )
            .toggle(self.workspace.record_history, Some(Action::History)),
            Row::new(
                Icon::Lock,
                format!("Keep site data · {}", current.name),
                persistence,
            )
            .toggle(
                BrowserCookies::CAN_PERSIST && current.persistent,
                BrowserCookies::CAN_PERSIST.then_some(Action::Persistent),
            ),
            self.clear_row(Data::Site, &current.name),
            self.clear_row(Data::History, &current.name),
            self.clear_row(Data::Cache, &current.name),
            Row::new(Icon::FolderOpen, "Storage locations", folders).highlight(),
        ];
        let kinds = [
            (Location::Workspace, "Workspace"),
            (Location::Profiles, "All profiles"),
            (Location::Profile(profile), "This profile"),
            (Location::History, "Browsing history"),
            (Location::Snapshots, "Snapshots"),
            (Location::Cache, "Web cache"),
        ];
        for (kind, name) in kinds {
            if switching && kind != Location::Workspace {
                continue;
            }
            rows.push(location_row(paths, kind, name));
        }
        if paths.cache_overridden() {
            rows.push(Row::new(
                Icon::Terminal,
                "Cache override",
                "Some cache settings are controlled by environment variables.",
            ));
        }
        rows
    }

    fn clear_row(&self, data: Data, profile: &str) -> Row {
        let (icon, title, detail) = match data {
            Data::Site => (
                Icon::Globe,
                format!("Clear site data · {profile}"),
                "Sign out of websites and delete their cookies and local storage.",
            ),
            Data::History => (
                Icon::History,
                format!("Clear browsing history · {profile}"),
                "Delete the recorded visits. Manual snapshots stay.",
            ),
            Data::Cache => (
                Icon::Layers,
                "Clear web cache · All profiles".to_owned(),
                "Delete downloaded page files and compiled scripts. Pages may load slower once.",
            ),
        };
        if self.confirm != Some(data) {
            return Row::new(icon, title, detail).button("Clear…", Action::AskClear(data));
        }
        // 取消留在原按钮的位置，连续点击两次不会删除数据。
        Row::new(icon, title, format!("{detail} This can't be undone."))
            .button("Clear", Action::Clear(data))
            .button("Cancel", Action::KeepData)
    }
}

fn location_row(paths: &Locations, kind: Location, name: &str) -> Row {
    let custom = paths.is_custom(kind);
    let title = if paths.changed(kind) {
        format!("{name} · next launch")
    } else if custom {
        format!("{name} · custom")
    } else {
        name.to_owned()
    };
    let mut row = Row::new(
        Icon::Folder,
        title,
        paths.pending_path(kind).display().to_string(),
    )
    .button("Copy", Action::Copy(kind));
    if custom {
        row = row.button("Reset", Action::Reset(kind));
    }
    row.button("Choose…", Action::Choose(kind))
}

fn extension_rows(rules: &Rules, extensions: &[verve_extensions::ExtensionSummary]) -> Vec<Row> {
    let import = Row::new(
        Icon::Layers,
        "Local rule packs",
        "Import Verve JSON, hosts files or domain rules from a compatible filter list. Packs cannot run code.",
    )
    .highlight()
    .button("Import…", Action::Import);
    let mut rows = vec![import];
    for (index, plugin) in rules.plugins.iter().enumerate() {
        rows.push(
            Row::new(
                Icon::Layers,
                plugin.name(),
                format!("{} rules", plugin.len()),
            )
            .button("Remove", Action::Rule(Change::Remove(index)))
            .toggle(plugin.enabled, Some(Action::Rule(Change::Toggle(index)))),
        );
    }
    if rules.plugins.is_empty() {
        rows.push(Row::new(
            Icon::Folder,
            "No packs installed",
            "Built-in ad and tracker settings are available under Protection.",
        ));
    }
    rows.push(Row::new(
        Icon::Lock,
        "Local copies",
        "Verve checks new requests against these rules. Remove a pack and import it again to update its copy.",
    ));
    rows.push(
        Row::new(
            Icon::Sparkles,
            "Chrome extensions",
            "Load Manifest V3 or compatible V2 extensions inside Verve's isolated extension sandbox.",
        )
        .highlight()
        .button("Load unpacked…", Action::LoadUnpackedExtension)
        .button("Load package…", Action::LoadExtensionPackage),
    );
    for ext in extensions {
        let mv = match ext.manifest_version {
            verve_extensions::ManifestVersion::V2 => "MV2",
            verve_extensions::ManifestVersion::V3 => "MV3",
        };
        let mem = format_extension_memory(ext);
        let detail = if ext.description.is_empty() {
            format!(
                "v{} · {mv} · {mem} · {} permissions",
                ext.version,
                ext.permissions.len()
            )
        } else {
            format!("v{} · {mv} · {mem} · {}", ext.version, ext.description)
        };
        rows.push(
            Row::new(Icon::Layers, &ext.name, detail)
                .button(
                    "Remove",
                    Action::Extension(ExtensionChange::Remove(ext.id.clone())),
                )
                .toggle(
                    ext.enabled,
                    Some(Action::Extension(ExtensionChange::Toggle(
                        ext.id.clone(),
                        !ext.enabled,
                    ))),
                ),
        );
    }
    if extensions.is_empty() {
        rows.push(Row::new(
            Icon::Folder,
            "No Chrome extensions installed",
            "Choose an unpacked folder or a .crx / .zip archive to install in this profile.",
        ));
    }
    rows
}

fn format_extension_memory(ext: &verve_extensions::ExtensionSummary) -> String {
    let used = format_mb(ext.memory_bytes);
    let cap = if ext.memory_limit_bytes > 0 {
        format!(" / {}", format_mb(ext.memory_limit_bytes))
    } else {
        String::new()
    };
    if ext.worker_suspended && ext.has_background && ext.enabled {
        format!("Idle · {used}{cap}")
    } else {
        format!("{used}{cap}")
    }
}

fn format_mb(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const KIB: f64 = 1024.0;
    if bytes >= 1024 * 1024 {
        let mib = bytes as f64 / MIB;
        if (mib - mib.round()).abs() < 0.05 {
            format!("{} MB", mib.round() as u64)
        } else {
            format!("{mib:.1} MB")
        }
    } else if bytes >= 1024 {
        format!("{} KB", (bytes as f64 / KIB).round() as u64)
    } else {
        format!("{bytes} B")
    }
}

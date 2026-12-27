//! 每行控件只维护一份动作描述，键盘、读屏和鼠标共享顺序及禁用状态。

use super::{Action, Change, Experiment};
use crate::locations::{Location, Locations};
use crate::protection::{Counts, Settings as Rules};
use crate::shell::icons::ChromeIcon as Icon;
use crate::url_bar::InternalPage as Section;
use crate::url_bar::SearchEngine;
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
    pub counts: Counts,
    pub site: Option<&'a str>,
    pub exceptions_page: usize,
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
                    extension_rows(rules)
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
        let mut search = Row::new(
            Icon::Search,
            "Search engine",
            "Used for searches from the address bar and Command Bar.",
        );
        for engine in SearchEngine::ALL {
            search = search.choice(
                engine.name(),
                self.workspace.search_engine == engine,
                Action::Search(engine),
            );
        }
        let mut archive = Row::new(
            Icon::Archive,
            "Auto-archive Today tabs",
            "Move inactive tabs to the archive. Pinned tabs and Favorites stay in place.",
        );
        for expiry in Expiry::ALL {
            archive = archive.choice(
                expiry.label(),
                self.workspace.archive_after == expiry,
                Action::Expiry(expiry),
            );
        }
        vec![
            search,
            archive,
            Row::new(
                Icon::Pin,
                "Peek from Pinned tabs and Favorites",
                "Preview links to other origins without leaving the pinned page.",
            )
            .toggle(
                self.workspace.previews.pinned_links,
                Some(Action::PinnedPeek),
            ),
            Row::new(
                Icon::Eye,
                "Shift-click to Peek",
                "Hold Shift while clicking a link to preview it in place.",
            )
            .toggle(self.workspace.previews.shift_click, Some(Action::ShiftPeek)),
            Row::new(
                Icon::View,
                "Reduce motion on websites",
                "Ask sites to limit animation. Reload open pages when you're ready.",
            )
            .toggle(self.workspace.reduce_motion, Some(Action::Motion)),
        ]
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
        let Some(paths) = self.locations.filter(|_| self.writable) else {
            return vec![Row::new(
                Icon::Clock,
                "Session only",
                "This window cannot write a workspace. Open Verve with a writable data folder to manage storage.",
            )];
        };
        let profile = self.workspace.current().profile;
        let current = self
            .workspace
            .profiles
            .iter()
            .find(|p| p.id == profile)
            .expect("current profile");
        let switching = paths.changed(Location::Workspace);
        let persistence = if cfg!(windows) {
            "Encrypt persistent cookies and local storage with your Windows account. Takes effect after restart."
        } else {
            "Encrypted storage requires Windows. This profile uses session memory."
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
                cfg!(windows) && current.persistent,
                cfg!(windows).then_some(Action::Persistent),
            ),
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

fn extension_rows(rules: &Rules) -> Vec<Row> {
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
    rows
}

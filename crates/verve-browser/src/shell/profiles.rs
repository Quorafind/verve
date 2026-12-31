//! 两个桌面前端共用账号隔离、站点数据加载和小窗继承规则。

use std::collections::HashMap;
use std::path::PathBuf;

use crate::cookies::BrowserCookies;
use crate::downloads::Downloads;
use crate::locations::{Location, Locations};
use crate::protection::Settings;
use crate::timeline::TimelineWorker;
use crate::workspace::Workspace;

pub fn profile_dir(
    workspace: &Workspace,
    locations: Option<&Locations>,
    id: u64,
) -> Option<PathBuf> {
    let identity = workspace.profiles.iter().find(|p| p.id == id)?.identity;
    Some(
        locations?
            .path(Location::Profile(id))
            .join(format!("{:032x}", u128::from_be_bytes(identity))),
    )
}

pub struct Profiles<'a> {
    pub workspace: &'a Workspace,
    pub locations: Option<&'a Locations>,
    pub timeline: Option<&'a TimelineWorker>,
    pub wake_tx: &'a async_channel::Sender<()>,
    pub profiles: &'a mut HashMap<u64, BrowserCookies>,
    pub cookies: &'a mut BrowserCookies,
    pub protections: &'a mut HashMap<u64, Settings>,
    pub downloads: &'a Downloads,
    pub little: bool,
}

#[must_use]
pub struct Activation {
    /// 只绑定本账号尚未启动的标签，不改变已加载页面的存储分区。
    pub bind_unused: bool,
    pub warnings: Vec<String>,
}

impl Profiles<'_> {
    pub fn activate(&mut self, id: u64) -> Activation {
        let profile = self
            .workspace
            .profiles
            .iter()
            .find(|p| p.id == id)
            .expect("selected profile");
        let mut warnings = Vec::new();
        if let Some(worker) = self.timeline
            && let Err(error) = worker.bind_profile(id, profile.identity)
        {
            warnings.push(format!("History unavailable · {error}"));
        }
        let dir = if let Some(cookies) = self.profiles.get(&id) {
            *self.cookies = cookies.clone();
            // 同进程小窗沿用来源窗口的写入通知和实时保护设置。
            if !self.little {
                self.cookies.set_persistence_wake(self.wake_tx.clone());
            }
            if self.little || self.protections.contains_key(&id) {
                return Activation {
                    bind_unused: false,
                    warnings,
                };
            }
            profile_dir(self.workspace, self.locations, id)
        } else {
            let dir = profile_dir(self.workspace, self.locations, id);
            let cookies = if profile.persistent
                && let Some(dir) = &dir
            {
                match BrowserCookies::open_persistent(dir, &profile.identity) {
                    Ok(cookies) => {
                        cookies.set_persistence_wake(self.wake_tx.clone());
                        cookies
                    }
                    Err(error) => {
                        warnings.push(format!(
                            "Sign-in data unavailable · Using memory only · {error}"
                        ));
                        BrowserCookies::new()
                    }
                }
            } else if self.profiles.is_empty() {
                self.cookies.clone()
            } else {
                BrowserCookies::new()
            };
            *self.cookies = cookies.clone();
            self.profiles.insert(id, cookies);
            dir
        };
        match dir
            .as_deref()
            .map(|dir| self.cookies.protection().load_settings(dir))
            .transpose()
        {
            Ok(settings) => {
                self.protections.insert(id, settings.unwrap_or_default());
            }
            Err(error) => warnings.push(format!("Protection settings unavailable · {error}")),
        }
        if let Some(Err(error)) = dir.as_deref().map(|dir| self.cookies.zooms().open(dir)) {
            warnings.push(format!("Zoom levels unavailable · {error}"));
        }
        if let Some(dir) = dir.as_deref() {
            warnings.extend(self.cookies.extensions().open(dir, self.cookies));
        } else {
            self.cookies.extensions().bind_cookies(self.cookies);
        }
        let prefs = &self.workspace.downloads;
        if let Some(Err(error)) =
            (dir.as_deref()).map(|dir| self.downloads.open(dir, self.cookies, prefs))
        {
            warnings.push(format!("Download list unavailable · {error}"));
        }
        Activation {
            bind_unused: true,
            warnings,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use verve_dom::CookieBackend;

    #[test]
    fn identity_partitions_the_profile_directory() {
        let mut workspace = Workspace::default();
        let locations = Locations::for_root(std::path::Path::new("test"));
        let id = workspace.current().profile;
        workspace.profiles[0].identity = [0; 16];
        let first = profile_dir(&workspace, Some(&locations), id);
        workspace.profiles[0].identity = [1; 16];
        assert_ne!(first, profile_dir(&workspace, Some(&locations), id));
        assert_eq!(None, profile_dir(&workspace, None, id));
        assert_eq!(None, profile_dir(&workspace, Some(&locations), u64::MAX));
    }

    #[test]
    fn persistence_failure_keeps_fresh_memory_partition() {
        let mut workspace = Workspace::default();
        let id = workspace.current().profile;
        workspace.profiles[0].persistent = true;
        let file = tempfile::NamedTempFile::new().expect("temporary file");
        let locations = Locations::for_root(file.path());
        let (wake_tx, _rx) = async_channel::bounded(1);
        let mut state = Profiles {
            workspace: &workspace,
            locations: Some(&locations),
            timeline: None,
            wake_tx: &wake_tx,
            profiles: &mut HashMap::new(),
            cookies: &mut BrowserCookies::new(),
            protections: &mut HashMap::new(),
            downloads: &Downloads::default(),
            little: false,
        };
        let url = "https://example.org/";
        state.cookies.set(url, "account=previous");
        let result = state.activate(id);
        assert!(result.bind_unused);
        assert!(
            result
                .warnings
                .iter()
                .any(|msg| msg.contains("Using memory only"))
        );
        assert_eq!(state.cookies.get(url), "");
        state.cookies.set(url, "account=memory");
        assert_eq!(state.profiles[&id].get(url), "account=memory");
    }

    #[test]
    fn inherited_little_profile_preserves_source_and_main_loads_once() {
        let mut workspace = Workspace::default();
        let id = workspace.current().profile;
        let other = workspace.create_profile("other".into());
        let source = BrowserCookies::new();
        let url = "https://example.org/";
        source.set(url, "account=source");
        let (wake_tx, _rx) = async_channel::bounded(1);
        let mut state = Profiles {
            workspace: &workspace,
            locations: None,
            timeline: None,
            wake_tx: &wake_tx,
            profiles: &mut HashMap::from([(id, source)]),
            cookies: &mut BrowserCookies::new(),
            protections: &mut HashMap::new(),
            downloads: &Downloads::default(),
            little: true,
        };
        assert!(!state.activate(id).bind_unused);
        assert!(state.protections.is_empty());
        assert_eq!(state.cookies.get(url), "account=source");
        state.little = false;
        assert!(state.activate(id).bind_unused);
        assert!(state.protections.contains_key(&id));
        assert!(state.activate(other).bind_unused);
        assert_eq!(state.cookies.get(url), "");
        assert!(!state.activate(id).bind_unused);
        assert_eq!(state.cookies.get(url), "account=source");
    }
}

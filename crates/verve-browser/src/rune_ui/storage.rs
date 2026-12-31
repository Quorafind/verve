//! 交互窗口持有写锁。脚本、演示、小窗不会接管另一个窗口的工作区。
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rune::{Tx, WakeKey};
use verve_browser::cookies::BrowserCookies;
use verve_browser::locations::{Location, Locations};
use verve_browser::shell::{inbox, profiles};
use verve_browser::timeline::TimelineWorker;
use verve_browser::workspace::WorkspaceFile;

use super::browser::{Browser, Tab};

const INBOX_WAKE: WakeKey = WakeKey::new(u64::from_be_bytes(*b"link-box"));
const SAVE_WAKE: WakeKey = WakeKey::new(u64::from_be_bytes(*b"metadata"));

impl Browser {
    /// 返回磁盘上是否已有工作区。
    pub(super) fn load_workspace(&mut self, root: &Path) -> bool {
        let (file, state) = match WorkspaceFile::open(root, self.wake_tx.clone()) {
            Ok(pair) => pair,
            Err(err) => {
                self.toast(format!("Workspace unavailable · Using memory only · {err}"));
                return false;
            }
        };
        self.workspace_file = Some(file);
        self.workspace = state.workspace;
        self.workspace.web_language.apply();
        self.restored = state.tabs;
        self.attach_little_storage(root);
        match inbox::Inbox::open(root) {
            Ok(inbox) => self.inbox = Some(inbox),
            Err(e) => self.toast(format!("External links unavailable · {e}")),
        }
        state.loaded
    }

    /// 小窗复用账号的历史记录和快照路径，只有主窗可以写工作区和接收外链。
    pub(super) fn attach_little_storage(&mut self, root: &Path) {
        let paths = Locations::for_root(root);
        match TimelineWorker::with_dirs(
            paths.path(Location::History),
            paths.path(Location::Snapshots),
            self.wake_tx.clone(),
        ) {
            Ok(worker) => self.timeline = Some(worker),
            Err(e) => self.toast(format!("History unavailable · {e}")),
        }
        self.locations = Some(paths);
    }

    pub(super) fn load_little_workspace(&mut self, root: Option<&Path>) {
        let Some(root) = root else {
            return;
        };
        match WorkspaceFile::for_little(root) {
            Ok(state) => {
                self.workspace = state.workspace;
                self.workspace.web_language.apply();
                self.attach_little_storage(root);
            }
            Err(e) => self.toast(format!("Workspace unavailable · Using memory only · {e}")),
        }
    }

    pub(super) fn profile_dir(&self, id: u64) -> Option<PathBuf> {
        profiles::profile_dir(&self.workspace, self.locations.as_ref(), id)
    }

    pub(super) fn use_profile(&mut self, id: u64) {
        let little = self.is_little();
        let result = profiles::Profiles {
            workspace: &self.workspace,
            locations: self.locations.as_ref(),
            timeline: self.timeline.as_ref(),
            wake_tx: &self.wake_tx,
            profiles: &mut self.profiles,
            cookies: &mut self.cookies,
            protections: &mut self.protections,
            downloads: &self.downloads.list,
            little,
        }
        .activate(id);
        if result.bind_unused {
            for tab in self.tabs.iter_mut().filter(|t| t.meta.profile == id) {
                tab.session.bind_unused_profile(&self.cookies);
            }
        }
        for warning in result.warnings {
            self.toast(warning);
        }
    }

    pub(super) fn persist_workspace(&mut self) {
        let Some(file) = &self.workspace_file else {
            return;
        };
        if self.panes.dragging() || self.sidebar_drag.is_some() {
            return;
        }
        self.metadata_due = None;
        let tabs = if self.closing {
            Vec::new()
        } else {
            self.tabs.iter().filter_map(Tab::workspace_entry).collect()
        };
        file.save(self.workspace.clone(), tabs);
    }

    pub(super) fn poll_storage(&mut self, tx: &mut Tx, metadata: bool) -> bool {
        let now = Instant::now();
        let mut changed = false;
        if self.workspace_file.is_some() && metadata && self.metadata_due.is_none() {
            self.metadata_due = Some(now + Duration::from_millis(300));
        }
        if let Some(due) = self.metadata_due {
            if due <= now {
                self.persist_workspace();
            } else {
                tx.wake_after_key(SAVE_WAKE, due - now);
            }
        }
        if let Some(err) = self
            .workspace_file
            .as_ref()
            .and_then(WorkspaceFile::error)
            .or_else(|| {
                self.profiles
                    .values()
                    .find_map(BrowserCookies::persistence_error)
            })
        {
            self.toast(err);
            changed = true;
        }
        if let Some(inbox) = &mut self.inbox {
            if self.inbox_due <= now && self.little.ready_for_batch() {
                self.inbox_due = now + inbox::POLL;
                match inbox.drain() {
                    Ok(urls) => {
                        for url in urls {
                            self.open_little(url);
                            changed = true;
                        }
                    }
                    Err(e) => {
                        self.inbox = None;
                        self.toast(format!("External links unavailable · {e}"));
                        changed = true;
                    }
                }
            }
            let delay = if self.little.ready_for_batch() {
                self.inbox_due.saturating_duration_since(now)
            } else {
                inbox::POLL
            };
            tx.wake_after_key(INBOX_WAKE, delay);
        }
        changed
    }

    pub(super) fn window_closed(&mut self, tx: &mut Tx) {
        self.little_closed(tx);
        self.cancel_pane_drag();
        self.cancel_sidebar_drag();
        drop(self.inbox.take());
        self.close_downloads();
        self.persist_workspace();
        for tab in &mut self.tabs {
            tab.session.close();
        }
        for profile in self.profiles.values() {
            if let Err(err) = profile.flush() {
                eprintln!("verve-browser-rune: profile flush failed: {err}");
            }
        }
        // 等写入线程处理完最后一帧工作区数据，再释放主窗写锁。
        drop(self.workspace_file.take());
    }
}

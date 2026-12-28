//! 工作区只持有标签的可恢复信息。两个窗口后端共用固定入口、跨空间收藏和归档规则。

use std::sync::Arc;
use std::time::Duration;

use super::tabs::{TabInfo, TabMeta, Tabs};
use crate::page_guest::TabSession;
use crate::url_bar::START_URL;
use crate::workspace::{
    Archived, Expiry, Favorite, Pin, SavedTab, Tier, Workspace, clean_name, restorable,
};

#[cfg(test)]
mod tests;

/// 借用当前页面的地址与标题，固定入口独立于后续导航。
pub struct Entry<'a> {
    pub meta: TabMeta,
    pub pin: Option<&'a Arc<Pin>>,
    pub url: &'a str,
    pub title: &'a str,
}

impl<'a> Entry<'a> {
    pub fn new(meta: TabMeta, pin: Option<&'a Arc<Pin>>, session: &'a TabSession) -> Self {
        Self {
            meta,
            pin,
            url: session.url(),
            title: session.title(),
        }
    }

    pub fn display_title(&self, workspace: &'a Workspace) -> &'a str {
        workspace
            .tab_label(self.meta.tier, self.pin.map(Arc::as_ref))
            .unwrap_or(if self.url == START_URL {
                "New tab"
            } else {
                self.title
            })
    }

    pub fn pin_name(&self, workspace: &Workspace) -> String {
        let title = self.display_title(workspace);
        if title == self.url {
            self.pin
                .map_or_else(String::new, |pin| clean_name(&pin.url))
        } else {
            clean_name(title)
        }
    }

    pub fn saved(&self) -> Option<SavedTab> {
        if matches!(self.meta.tier, Tier::Peek { .. }) {
            return None;
        }
        let url = restorable(self.url)?;
        let title = if self.title == self.url {
            url.clone()
        } else {
            self.title[..self.title.floor_char_boundary(4096)].to_owned()
        };
        Some(self.saved_at(url, title))
    }

    /// 临时文档不能恢复。保留已验证的固定入口，不保存临时文档的标题或地址。
    pub fn workspace_entry(&self) -> Option<SavedTab> {
        self.saved().or_else(|| {
            let pin = self.pin?;
            Some(self.saved_at(pin.url.clone(), String::new()))
        })
    }

    fn saved_at(&self, url: String, title: String) -> SavedTab {
        SavedTab {
            id: self.meta.id,
            space: self.meta.space,
            profile: self.meta.profile,
            tier: self.meta.tier,
            pin: self.pin.cloned(),
            last_seen: self.meta.last_seen,
            title,
            url,
        }
    }
}

impl<T: TabInfo> Tabs<'_, T> {
    pub fn scoped_index(&self, id: u64) -> Option<usize> {
        self.tab_index(id).filter(|&i| self.tab_in_scope(i))
    }

    pub fn pinned_index(&self, id: u64) -> Option<usize> {
        self.scoped_index(id)
            .filter(|&i| matches!(self.tabs[i].meta().tier, Tier::Pinned(_)))
    }
}

/// 只有层级变化时才写回宿主。宿主负责同步会话的固定标记，不重新加载页面。
pub trait DeskTab: TabInfo {
    fn with_entry<R>(&self, read: impl FnOnce(Entry<'_>) -> R) -> R;
    fn place(&mut self, meta: TabMeta, pin: Option<Arc<Pin>>);
}

/// 目标标签须由 [`Tabs::scoped_index`] 定位。在解除共享前先取出原收藏的入口和名称。
pub fn change_tier(
    workspace: &mut Workspace,
    tabs: &mut [impl DeskTab],
    index: usize,
    tier: Tier,
    now: u64,
) -> Result<bool, &'static str> {
    let Some(tab) = tabs.get(index) else {
        return Ok(false);
    };
    let mut meta = tab.meta();
    if meta.tier == tier || matches!(meta.tier, Tier::Peek { .. }) {
        return Ok(false);
    }
    // 旧命令可能来自另一个空间。写入悬空引用会让整个工作区无法恢复。
    if let Tier::Pinned(Some(id)) = tier
        && !workspace.current().folders.iter().any(|f| f.id == id)
    {
        return Ok(false);
    }
    let pin = if matches!(tier, Tier::Pinned(_)) {
        match meta.tier {
            Tier::Pinned(_) => tab.with_entry(|entry| entry.pin.cloned()),
            Tier::Favorite(favorite) => Some(
                workspace
                    .favorites
                    .iter()
                    .find(|f| f.id == favorite)
                    .and_then(Pin::from_favorite)
                    .ok_or("The original Favorite can't be pinned.")?,
            ),
            _ => tab.with_entry(|entry| Pin::new(entry.url)),
        }
    } else {
        None
    };
    if let Tier::Favorite(favorite) = meta.tier {
        workspace.favorites.retain(|f| f.id != favorite);
        // 每个账号各有一个实例，不能丢弃其它账号中未提交的工作。
        for tab in tabs.iter_mut() {
            let mut other = tab.meta();
            if other.tier != Tier::Favorite(favorite) {
                continue;
            }
            let owner = if other.id == meta.id {
                workspace.active
            } else {
                other.space
            };
            for space in workspace.spaces.iter_mut().filter(|s| s.id != owner) {
                space.split.remove(other.id);
                if space.selected == Some(other.id) {
                    space.selected = None;
                }
            }
            if other.id != meta.id {
                other.tier = Tier::Today;
                other.last_seen = now;
                tab.place(other, None);
            }
        }
    }
    meta.tier = tier;
    meta.space = workspace.active;
    meta.last_seen = now;
    tabs[index].place(meta, pin);
    workspace.reveal_folder(tier);
    Ok(true)
}

/// 由宿主随后执行 [`change_tier`]，已收藏时撤销收藏。
pub fn favorite_tier(workspace: &mut Workspace, tab: &impl DeskTab) -> Result<Tier, &'static str> {
    if matches!(tab.meta().tier, Tier::Favorite(_)) {
        return Ok(Tier::Today);
    }
    let saved = tab
        .with_entry(|entry| entry.saved())
        .ok_or("Only website addresses can be shared across spaces.")?;
    if workspace.favorites.iter().any(|f| f.url == saved.url) {
        return Err("This page is already in Favorites.");
    }
    let id = workspace.next_id();
    workspace.favorites.push(Favorite {
        id,
        url: saved.url,
        title: saved
            .pin
            .as_ref()
            .and_then(|pin| pin.label.clone())
            .unwrap_or(saved.title),
    });
    Ok(Tier::Favorite(id))
}

pub fn set_pin_name(pin: &mut Option<Arc<Pin>>, name: Option<String>) -> bool {
    let Some(pin) = pin else { return false };
    if pin.label == name {
        return false;
    }
    Arc::make_mut(pin).label = name;
    true
}

pub fn replace_pin(pin: &mut Option<Arc<Pin>>, url: &str) -> Result<bool, &'static str> {
    let url = restorable(url).ok_or("This address can't be saved as a pinned URL.")?;
    if let Some(pin) = pin {
        if pin.url == url {
            return Ok(false);
        }
        Arc::make_mut(pin).url = url;
    } else {
        *pin = Some(Arc::new(Pin { url, label: None }));
    }
    Ok(true)
}

/// 一次到期检查。只对隐藏的 Today 页面请求冻结，并等页面线程确认后再归档。
pub struct ArchiveCheck {
    expiry: Expiry,
    now: u64,
    next: u64,
}

impl ArchiveCheck {
    pub fn new(expiry: Expiry, now: u64) -> Option<Self> {
        Some(Self {
            expiry,
            now,
            next: expiry.deadline(now)?,
        })
    }

    pub fn due<S: std::ops::DerefMut<Target = TabSession>>(
        &mut self,
        meta: TabMeta,
        hidden: bool,
        session: impl FnOnce() -> S,
    ) -> bool {
        if meta.tier != Tier::Today || !hidden {
            return false;
        }
        let Some(deadline) = self.expiry.deadline(meta.last_seen) else {
            return false;
        };
        if deadline > self.now {
            self.next = self.next.min(deadline);
            return false;
        }
        let mut session = session();
        if session.internal_page().is_some()
            || session.is_discarded()
            || session.can_discard_automatically()
        {
            return true;
        }
        if session.can_schedule_auto_discard() {
            session.request_early_freeze();
            self.next = self.next.min(self.now.saturating_add(2_000));
        }
        false
    }

    /// 返回是否应移除标签。未能保存的临时页面留在原位，设置页和空白页直接关闭。
    pub fn archive(
        &self,
        workspace: &mut Workspace,
        saved: Option<SavedTab>,
        internal: bool,
    ) -> bool {
        let Some(saved) = saved else { return false };
        if !internal && saved.url != START_URL && saved.url != "about:blank" {
            workspace.archive_mut().push(Archived {
                tab: saved,
                archived_at: self.now,
            });
        }
        true
    }

    pub fn delay(&self) -> Duration {
        Duration::from_millis(self.next.saturating_sub(self.now).clamp(1_000, 300_000))
    }
}

/// 归档仅在同一账号内恢复。调用者分配新会话 ID，防止旧文档的坐标再次生效。
pub fn take_archived(workspace: &mut Workspace, id: u64, now: u64) -> Option<SavedTab> {
    let profile = workspace.current().profile;
    let at = workspace
        .archive
        .iter()
        .position(|record| record.tab.id == id && record.tab.profile == profile)?;
    let mut tab = workspace.archive_mut().remove(at).tab;
    tab.space = workspace.active;
    tab.last_seen = now;
    Some(tab)
}

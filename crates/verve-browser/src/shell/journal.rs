//! 时间线面板的查询状态、分页、显示文案和打开地址策略。
//! 文件读写由 TimelineWorker 调度，窗口只负责展示结果和执行选择。

use std::path::PathBuf;

use super::{icons::ChromeIcon, palette::Row, tabs::TabInfo};
use crate::timeline::{HistoryPage, TimelineEvent, TimelineWorker, Visit, VisitKind};
use crate::workspace::{Tier, Workspace};

mod copy;
pub use copy::{Copied, CopyKind, Copying, NOT_READY, PageStamp};

#[derive(Default)]
pub struct Search {
    pub profile: u64,
    pub snapshots: bool,
    pub query: String,
    pub pending: Option<u64>,
    pub cursors: Vec<u64>,
    pub page: HistoryPage,
}

#[derive(Debug, PartialEq)]
pub enum Choice {
    Open(Visit),
    Older(u64),
    Newer,
}

/// 选中一行之后窗口要做的事。
#[derive(Debug)]
pub enum Picked {
    /// 正在翻页，先显示这些行。
    Rows(Vec<Row>),
    Snapshot(Visit, PathBuf),
    Page(String),
    Refused(&'static str),
}

#[derive(Debug)]
pub enum Notice {
    Text(String),
    /// 快照已经保存，提示可以打开它或所在的文件夹。
    Saved(Visit, PathBuf),
}

/// 时间线线程的一条回复对窗口的影响。两项都为空时不需要重绘。
#[derive(Debug, Default)]
pub struct Update {
    pub notice: Option<Notice>,
    pub rows: Option<Vec<Row>>,
}

impl Update {
    fn text(text: impl Into<String>) -> Self {
        Self {
            notice: Some(Notice::Text(text.into())),
            rows: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.notice.is_none() && self.rows.is_none()
    }
}

/// 按工作区的设置记录一次访问。返回写入失败的提示。
pub fn record(
    workspace: &Workspace,
    timeline: Option<&TimelineWorker>,
    tab: Option<&impl TabInfo>,
    kind: VisitKind,
    url: &str,
    title: &str,
) -> Result<(), String> {
    let (true, Some(worker), Some(tab)) = (workspace.record_history, timeline, tab) else {
        return Ok(());
    };
    let visit = visit(workspace, tab, kind, url, title);
    if !visit.is_recordable() {
        return Ok(());
    }
    worker
        .append(visit)
        .map_err(|err| format!("Could not record history · {err}"))
}

/// 保存快照后的提示。
pub fn saved_text(path: &std::path::Path) -> String {
    format!("Snapshot saved · {}", path.display())
}

impl Search {
    pub fn new(profile: u64, query: &str, snapshots: bool) -> Self {
        Self {
            profile,
            query: query.to_owned(),
            snapshots,
            ..Self::default()
        }
    }

    pub fn visible(&self, profile: u64, mode: Option<bool>) -> bool {
        self.profile == profile && mode == Some(self.snapshots)
    }

    pub fn choice(&self, index: usize) -> Option<Choice> {
        if self.pending.is_some() {
            return None;
        }
        if let Some(visit) = self.page.entries.get(index) {
            return (visit.profile == self.profile && visit.snapshot.is_some() == self.snapshots)
                .then(|| Choice::Open(visit.clone()));
        }
        let extra = index - self.page.entries.len();
        if extra == 0
            && let Some(cursor) = self.page.next
        {
            return Some(Choice::Older(cursor));
        }
        (extra == usize::from(self.page.next.is_some()) && !self.cursors.is_empty())
            .then_some(Choice::Newer)
    }

    /// 打开或翻页。面板已经换成别的内容时不做任何事。
    pub fn pick(
        &mut self,
        worker: Option<&TimelineWorker>,
        workspace: &Workspace,
        mode: Option<bool>,
        index: usize,
    ) -> Option<Picked> {
        Some(
            match self.select(workspace.current().profile, mode, index)? {
                Choice::Older(_) | Choice::Newer => Picked::Rows(vec![self.request(worker)]),
                Choice::Open(visit) if visit.snapshot.is_some() => {
                    match worker.and_then(|w| w.snapshot_path(&visit).ok()) {
                        Some(path) => Picked::Snapshot(visit, path),
                        None => Picked::Refused("Snapshot unavailable"),
                    }
                }
                Choice::Open(visit) if web_url(&visit.url) => Picked::Page(visit.url),
                Choice::Open(_) => Picked::Refused("Cannot open this address"),
            },
        )
    }

    /// 取出时间线线程的下一条回复。`mode` 为当前打开的面板。
    pub fn poll(
        &mut self,
        worker: Option<&TimelineWorker>,
        workspace: &Workspace,
        mode: Option<bool>,
        address: &mut crate::address_bar::UrlEditor,
    ) -> Option<Update> {
        let worker = worker?;
        Some(match worker.try_recv()? {
            TimelineEvent::WriteError(err) => {
                Update::text(format!("Could not save history · {err}"))
            }
            TimelineEvent::Saved(Err(err)) => {
                Update::text(format!("Could not save snapshot · {err}"))
            }
            // 其他账号保存的快照不提示，也不泄露路径。
            TimelineEvent::Saved(Ok(visit)) if visit.profile != workspace.current().profile => {
                Update::default()
            }
            TimelineEvent::Saved(Ok(visit)) => {
                let rows = (mode == Some(true) && self.visible(visit.profile, mode)).then(|| {
                    self.cursors.clear();
                    vec![self.request(Some(worker))]
                });
                let notice = match worker.snapshot_path(&visit) {
                    Ok(path) => Notice::Saved(visit, path),
                    Err(_) => Notice::Text("Snapshot saved".to_owned()),
                };
                Update {
                    notice: Some(notice),
                    rows,
                }
            }
            TimelineEvent::Page { request, result } => {
                if let Ok(page) = &result
                    && address.receive_history(request, workspace.current().profile, page)
                {
                    return Some(Update::default());
                }
                let rows = self.receive(workspace, mode, request, result);
                let skipped = self.page.skipped;
                Update {
                    notice: (rows.is_some() && skipped > 0)
                        .then(|| Notice::Text(format!("Skipped {skipped} unreadable entries"))),
                    rows,
                }
            }
        })
    }

    /// 选择可见行并更新分页游标；只有翻页时宿主才需要重新发起请求。
    pub fn select(&mut self, profile: u64, mode: Option<bool>, index: usize) -> Option<Choice> {
        if !self.visible(profile, mode) {
            return None;
        }
        let choice = self.choice(index)?;
        match choice {
            Choice::Older(cursor) => self.cursors.push(cursor),
            Choice::Newer => {
                self.cursors.pop();
            }
            Choice::Open(_) => {}
        }
        Some(choice)
    }
}

pub fn timestamp(ms: u64) -> String {
    let Ok(dt) =
        cookie::time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
    else {
        return "Unknown time".to_owned();
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC",
        dt.year(),
        u8::from(dt.month()),
        dt.day(),
        dt.hour(),
        dt.minute(),
        dt.second()
    )
}

fn visit_label(kind: VisitKind) -> &'static str {
    match kind {
        VisitKind::Open => "Opened",
        VisitKind::Navigate => "Visited",
        VisitKind::Back => "Back",
        VisitKind::Forward => "Forward",
        VisitKind::Reload => "Reloaded",
        VisitKind::Redirect => "Redirected",
        VisitKind::SameDocument => "In page",
        VisitKind::Restore => "Restored",
        VisitKind::Snapshot => "Snapshot",
    }
}

pub fn preview(text: &str) -> &str {
    &text[..text.floor_char_boundary(512)]
}

pub fn web_url(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| {
        matches!(u.scheme(), "http" | "https")
            && u.has_host()
            && u.username().is_empty()
            && u.password().is_none()
    })
}

pub fn visit(
    workspace: &Workspace,
    tab: &impl TabInfo,
    kind: VisitKind,
    url: &str,
    title: &str,
) -> Visit {
    // 常驻应用可在同一账号的多个空间切换，不能一直记在创建标签的空间。
    let tab = tab.meta();
    let space =
        if matches!(tab.tier, Tier::Favorite(_)) && tab.profile == workspace.current().profile {
            workspace.active
        } else {
            tab.space
        };
    Visit::new(tab.profile, space, tab.id, kind, url, title)
}

impl Search {
    /// 新请求发出后，上一页的索引不再允许触发打开或翻页。
    pub fn request(&mut self, worker: Option<&TimelineWorker>) -> Row {
        self.page = HistoryPage::default();
        self.pending = None;
        let result = worker
            .ok_or_else(|| "Local storage unavailable".to_owned())
            .and_then(|worker| {
                worker
                    .search(
                        self.profile,
                        &self.query,
                        self.snapshots,
                        self.cursors.last().copied(),
                        32,
                    )
                    .map_err(|e| e.to_string())
            });
        match result {
            Ok(id) => {
                self.pending = Some(id);
                Row::new(ChromeIcon::Clock, "Searching…", "", "")
            }
            Err(err) => Row::new(ChromeIcon::History, "Search unavailable", err, ""),
        }
    }

    /// 切换账号、关闭面板或输入新查询后，丢弃已经失效的回复。
    pub fn receive(
        &mut self,
        workspace: &Workspace,
        mode: Option<bool>,
        request: u64,
        result: std::io::Result<HistoryPage>,
    ) -> Option<Vec<Row>> {
        if self.pending != Some(request) || !self.visible(workspace.current().profile, mode) {
            return None;
        }
        self.pending = None;
        Some(match result {
            Ok(page) => {
                self.page = page;
                self.rows(workspace)
            }
            Err(err) => vec![Row::new(
                ChromeIcon::History,
                "Could not read entries",
                err.to_string(),
                "",
            )],
        })
    }

    fn rows(&self, workspace: &Workspace) -> Vec<Row> {
        let icon = if self.snapshots {
            ChromeIcon::Camera
        } else {
            ChromeIcon::History
        };
        let mut rows = Vec::new();
        for visit in &self.page.entries {
            let space = workspace
                .spaces
                .iter()
                .find(|s| s.id == visit.space && s.profile == visit.profile)
                .map(|s| s.name.as_str())
                .unwrap_or("Past space");
            rows.push(Row::new(
                icon,
                preview(&visit.title),
                format!(
                    "{} · {} · {}",
                    visit_label(visit.kind),
                    space,
                    preview(&visit.url)
                ),
                timestamp(visit.unix_ms),
            ));
        }
        if self.page.next.is_some() {
            rows.push(Row::new(ChromeIcon::Forward, "Older results", "", ""));
        }
        if !self.cursors.is_empty() {
            rows.push(Row::new(ChromeIcon::Back, "Newer results", "", ""));
        }
        if rows.is_empty() {
            let (title, detail) = if !self.query.trim().is_empty() {
                ("No matches", "Try a different title or address")
            } else if self.snapshots {
                (
                    "No snapshots yet",
                    "Use Save snapshot to keep a page offline",
                )
            } else if !workspace.record_history {
                ("History is off", "Enable browsing history in Settings")
            } else {
                ("No visits yet", "Visited web pages will appear here")
            };
            rows.push(Row::new(icon, title, detail, ""));
        }
        rows
    }
}

#[cfg(test)]
mod tests;

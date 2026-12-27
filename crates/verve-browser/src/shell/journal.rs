//! 时间线面板的查询状态、分页、显示文案和打开地址策略。
//! 文件读写由 TimelineWorker 调度，窗口只负责展示结果和执行选择。

use super::{icons::ChromeIcon, palette::Row, tabs::TabInfo};
use crate::timeline::{HistoryPage, TimelineWorker, Visit, VisitKind};
use crate::workspace::{Tier, Workspace};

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
mod tests {
    use super::*;

    #[test]
    fn current_query_alone_can_replace_the_visible_rows() {
        let workspace = Workspace::default();
        let profile = workspace.current().profile;
        let mut search = Search::new(profile, "Example", false);
        search.pending = Some(4);
        for (mode, request) in [(Some(false), 3), (Some(true), 4), (None, 4)] {
            assert!(
                search
                    .receive(&workspace, mode, request, Ok(HistoryPage::default()))
                    .is_none()
            );
            assert_eq!(search.pending, Some(4));
        }
        let page = HistoryPage {
            entries: vec![visit_for(&workspace)],
            next: Some(10),
            skipped: 0,
        };
        let rows = search
            .receive(&workspace, Some(false), 4, Ok(page))
            .unwrap();
        assert_eq!(rows[0].title, "Example");
        assert!(rows[0].detail.contains(&workspace.current().name));
        assert_eq!(rows[1].title, "Older results");
        assert_eq!(search.choice(1), Some(Choice::Older(10)));
        assert_eq!(search.select(profile, Some(true), 1), None);
        assert!(search.cursors.is_empty());
        assert_eq!(
            search.select(profile, Some(false), 1),
            Some(Choice::Older(10))
        );
        assert_eq!(search.cursors, vec![10]);
        assert_eq!(search.select(profile, Some(false), 2), Some(Choice::Newer));
        assert!(search.cursors.is_empty());
        assert_eq!(search.pending, None);
    }

    fn visit_for(workspace: &Workspace) -> Visit {
        let space = workspace.current();
        Visit::new(
            space.profile,
            space.id,
            8,
            VisitKind::Navigate,
            "https://example.org/",
            "Example",
        )
    }

    #[test]
    fn unavailable_storage_clears_previous_selection() {
        let workspace = Workspace::default();
        let mut search = Search::new(workspace.current().profile, "", false);
        search.page.entries.push(visit_for(&workspace));
        assert!(search.choice(0).is_some());
        assert_eq!(search.request(None).title, "Search unavailable");
        assert_eq!(search.choice(0), None);
    }
}

//! 地址栏只在聚焦时收集一次本地候选。时间线的回执不会改写已经显示的补全。

use super::{PREVIEW_BYTES, UrlEditor};
use crate::shell::{commands::CommandTab, sidebar::QUICK_LINKS, tabs::Tabs};
use crate::timeline::{HistoryPage, TimelineWorker};
use crate::workspace::Tier;
use url::{Position, Url};

#[derive(Clone, Debug, Default)]
pub struct AddressCandidates {
    urls: Vec<Url>,
    pending: Option<(u64, u64)>,
}

impl<T: CommandTab> Tabs<'_, T> {
    pub fn address_candidates(&self, timeline: Option<&TimelineWorker>) -> AddressCandidates {
        let mut candidates = AddressCandidates::default();
        for favorite in &self.workspace.favorites {
            candidates.push(&favorite.url);
        }
        for (i, tab) in self.tabs.iter().enumerate() {
            if self.tab_in_scope(i) && !matches!(tab.meta().tier, Tier::Peek { .. }) {
                tab.with_details(|details| {
                    if let Some(pin) = details.pin {
                        candidates.push(&pin.url);
                    }
                    candidates.push(details.url);
                });
            }
        }
        if self.workspace.record_history
            && let Some(worker) = timeline
        {
            let profile = self.workspace.current().profile;
            if let Ok(request) = worker.search(profile, "", false, None, 64) {
                candidates.pending = Some((request, profile));
            }
        }
        for link in QUICK_LINKS {
            candidates.push(&format!("https://{}", link.host));
        }
        candidates
    }
}

impl AddressCandidates {
    fn push(&mut self, raw: &str) {
        // 不收集查询串、片段、用户信息或内嵌文档。超长地址不参与行内预览。
        if !raw.starts_with("https://") && !raw.starts_with("http://") {
            return;
        }
        let address = raw.split(['?', '#']).next().unwrap_or_default();
        if address.len() <= PREVIEW_BYTES
            && let Ok(url) = Url::parse(address)
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && url.as_str().len() <= PREVIEW_BYTES
        {
            self.urls.push(url);
        }
    }

    fn suffix(&self, input: &str) -> &str {
        if input.is_empty() || input.len() >= PREVIEW_BYTES || input.contains(char::is_whitespace) {
            return "";
        }
        let explicit = input.split_once("://");
        let rest = explicit.map_or(input, |(_, rest)| rest);
        if rest.is_empty() {
            return "";
        }
        let start = if explicit.is_some() {
            Position::BeforeScheme
        } else {
            Position::BeforeHost
        };
        let mut found = "";
        for url in &self.urls {
            let origin = &url[start..Position::BeforePath];
            let suffix = if let Some((_, path)) = rest.split_once('/') {
                // 输入路径之后才补全路径，保留路径本身的大小写。
                let authority = &input[..input.len() - path.len() - 1];
                if !origin.eq_ignore_ascii_case(authority) || path.is_empty() {
                    continue;
                }
                let Some(tail) = url.path()[1..].strip_prefix(path) else {
                    continue;
                };
                tail
            } else {
                if !origin
                    .get(..input.len())
                    .is_some_and(|s| s.eq_ignore_ascii_case(input))
                {
                    continue;
                }
                &origin[input.len()..]
            };
            if suffix.is_empty() {
                return "";
            }
            if found.is_empty() {
                // 省略协议时，地址栏按原有规则推断的地址必须和预览的来源一致。
                if explicit.is_none()
                    && crate::url_bar::normalize_input(origin) != &url[..Position::BeforePath]
                {
                    continue;
                }
                found = suffix;
            }
        }
        found
    }
}

impl UrlEditor {
    pub fn focus_address(&mut self, url: &str, candidates: AddressCandidates) {
        self.focus_select_all(url);
        self.candidates = candidates;
    }

    pub fn receive_history(&mut self, request: u64, profile: u64, page: &HistoryPage) -> bool {
        if self.candidates.pending != Some((request, profile)) {
            return false;
        }
        self.candidates.pending = None;
        for visit in &page.entries {
            if visit.profile == profile && visit.snapshot.is_none() {
                self.candidates.push(&visit.url);
            }
        }
        true
    }

    pub fn completion(&self) -> &str {
        &self.completion
    }

    /// 只为键入或输入法上屏的文字补全。粘贴直接使用 insert。
    pub fn type_text(&mut self, text: &str) {
        if text.chars().all(char::is_control) {
            return;
        }
        if self.edit().type_text(text) == super::LineUpdate::Changed {
            self.complete_typed_text();
        }
    }

    /// 原生输入法确认文字后复用键入时的候选。选择、删除和粘贴不触发。
    pub fn complete_typed_text(&mut self) {
        self.completion.clear();
        let draft = self.line.draft();
        if !self.line.is_composing()
            && draft.caret() == draft.text().len()
            && !draft.has_selection()
        {
            self.completion
                .push_str(self.candidates.suffix(draft.text()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timeline::{Visit, VisitKind};
    use crate::workspace::{Favorite, SavedTab, Workspace};

    #[test]
    fn address_completion_respects_scope_and_only_exposes_the_typed_part_of_a_url() {
        let mut w = Workspace::default();
        w.favorites.push(Favorite {
            id: 1,
            title: String::new(),
            url: "https://favorite.test/".into(),
        });
        let tab = SavedTab {
            id: 2,
            space: w.active,
            profile: w.current().profile,
            tier: Tier::Today,
            pin: None,
            url: "https://example.test/Docs?key=private#hash".into(),
            title: String::new(),
            last_seen: 1,
        };
        let other = SavedTab {
            id: 3,
            profile: tab.profile + 1,
            url: "https://other.test/".into(),
            ..tab.clone()
        };
        let mut candidates = Tabs {
            workspace: &w,
            tabs: &[tab, other],
            active: 0,
            fullscreen: false,
        }
        .address_candidates(None);
        candidates.push("https://name@hidden.test/");
        candidates.push("http://local.test/");
        candidates.push("https://example.test.bad.test/");
        assert_eq!(candidates.suffix("fav"), "orite.test");
        assert_eq!(candidates.suffix("EXA"), "mple.test");
        assert_eq!(candidates.suffix("https://exa"), "mple.test");
        assert_eq!(candidates.suffix("example.test/D"), "ocs");
        assert_eq!(candidates.suffix("http://loc"), "al.test");
        for input in [
            "example.test",
            "example.test/d",
            "example.test/Docs",
            "other",
            "hid",
            "loc",
            "https://",
            "🌱",
        ] {
            assert_eq!(candidates.suffix(input), "", "{input}");
        }
    }

    #[test]
    fn address_completion_history_checks_the_request_and_never_changes_a_visible_preview() {
        let mut editor = UrlEditor::default();
        let mut candidates = AddressCandidates {
            pending: Some((9, 1)),
            ..Default::default()
        };
        candidates.push("https://open.test");
        editor.focus_address("", candidates);
        editor.type_text("op");
        let page = HistoryPage {
            entries: vec![
                Visit::new(1, 1, 1, VisitKind::Open, "https://opera.test", ""),
                Visit::new(2, 1, 1, VisitKind::Open, "https://foreign.test", ""),
            ],
            ..Default::default()
        };
        assert!(!editor.receive_history(8, 1, &page));
        assert!(!editor.receive_history(9, 2, &page));
        assert!(editor.receive_history(9, 1, &page));
        assert_eq!(editor.completion(), "en.test");
        editor.type_text("er");
        assert_eq!(editor.completion(), "a.test");
        editor.select_all();
        editor.type_text("for");
        assert!(editor.completion().is_empty());
        editor.reset_to("");
        editor.type_text("oper");
        assert!(editor.completion().is_empty());
    }
}

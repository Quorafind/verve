//! Per-tab navigation history stack (`back`, `forward`, `push`, `replace`).

use verve::browser_net::PageReferrer;

/// One entry in a tab's navigation history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryEntry {
    pub url: String,
    pub title: String,
    /// 打开这一条时的来源页面，后退、前进和刷新时继续使用。
    pub referrer: Option<PageReferrer>,
}

/// Linear navigation history stack with an active cursor.
#[derive(Clone, Debug, Default)]
pub struct History {
    entries: Vec<HistoryEntry>,
    index: usize,
}

impl History {
    pub fn new(initial_url: String) -> Self {
        let title = fallback_title(&initial_url);
        Self {
            entries: vec![HistoryEntry {
                url: initial_url,
                title,
                referrer: None,
            }],
            index: 0,
        }
    }

    pub fn current(&self) -> Option<&HistoryEntry> {
        self.entries.get(self.index)
    }

    pub fn can_back(&self) -> bool {
        self.index > 0
    }

    pub fn can_forward(&self) -> bool {
        self.index + 1 < self.entries.len()
    }

    /// Pushes a new entry after the current cursor, truncating any forward history.
    pub fn push(&mut self, url: String) {
        if self.current().is_some_and(|cur| cur.url == url) {
            return;
        }
        if !self.entries.is_empty() {
            self.entries.truncate(self.index + 1);
        }
        let title = fallback_title(&url);
        self.entries.push(HistoryEntry {
            url,
            title,
            referrer: None,
        });
        self.index = self.entries.len() - 1;
    }

    /// 跨文档替换不会新增后退步骤，也不能让新页面继承旧文档的标题。
    /// 单页应用在同一文档内更新地址时使用 [Self::update_url]。
    pub fn replace(&mut self, url: String) {
        if let Some(entry) = self.entries.get_mut(self.index) {
            entry.title = fallback_title(&url);
            entry.url = url;
        } else {
            self.push(url);
        }
    }

    /// 重定向和单页应用更新地址时不改变来源。
    pub fn set_referrer(&mut self, referrer: Option<PageReferrer>) {
        if let Some(entry) = self.entries.get_mut(self.index) {
            entry.referrer = referrer;
        }
    }

    /// Moves one step back and returns the destination URL, if possible.
    pub fn back(&mut self) -> Option<String> {
        if !self.can_back() {
            return None;
        }
        self.index -= 1;
        self.current().map(|e| e.url.clone())
    }

    /// Moves one step forward and returns the destination URL, if possible.
    pub fn forward(&mut self) -> Option<String> {
        if !self.can_forward() {
            return None;
        }
        self.index += 1;
        self.current().map(|e| e.url.clone())
    }

    /// Updates the current entry's title (ignoring empty strings).
    pub fn update_title(&mut self, title: String) {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Some(entry) = self.entries.get_mut(self.index) {
            entry.title = trimmed.to_owned();
        }
    }

    /// Updates the current entry's URL (e.g. after a server redirect or `pushState`).
    pub fn update_url(&mut self, url: String) {
        if let Some(entry) = self.entries.get_mut(self.index) {
            let was_fallback = entry.title == fallback_title(&entry.url);
            entry.url = url.clone();
            if was_fallback {
                entry.title = fallback_title(&url);
            }
        }
    }
}

/// Produces a readable tab label when a page has not reported a `<title>` yet.
pub fn fallback_title(url: &str) -> String {
    if let Some(page) = crate::url_bar::InternalPage::parse(url) {
        return page.title().to_owned();
    }
    if url.eq_ignore_ascii_case(crate::url_bar::START_URL) {
        return "New Tab".to_owned();
    }
    if let Ok(parsed) = url::Url::parse(url)
        && let Some(host) = parsed.host_str()
    {
        return host.to_owned();
    }
    if url.is_empty() {
        "New Tab".to_owned()
    } else {
        url.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacement_clears_the_previous_document_title_but_in_page_changes_keep_it() {
        let mut history = History::new("https://first.test/".into());
        history.push("https://second.test/".into());
        history.update_title("First page".into());
        history.replace("https://second.test/other".into());
        assert_eq!(history.current().unwrap().title, "second.test");
        history.update_title("New document".into());
        history.update_url("https://second.test/other#chapter".into());
        assert_eq!(history.current().unwrap().title, "New document");
        assert_eq!(history.back().as_deref(), Some("https://first.test/"));
        assert_eq!(
            history.forward().as_deref(),
            Some("https://second.test/other#chapter")
        );
    }

    #[test]
    fn push_back_forward_and_truncate_forward_stack() {
        let mut h = History::new("https://a.test/".into());
        assert!(!h.can_back());
        assert!(!h.can_forward());

        h.push("https://b.test/".into());
        h.push("https://c.test/".into());
        assert!(h.can_back());
        assert!(!h.can_forward());

        assert_eq!(h.back().as_deref(), Some("https://b.test/"));
        assert!(h.can_back());
        assert!(h.can_forward());

        assert_eq!(h.forward().as_deref(), Some("https://c.test/"));
        assert!(!h.can_forward());

        assert_eq!(h.back().as_deref(), Some("https://b.test/"));
        h.push("https://d.test/".into());
        assert!(!h.can_forward());
        assert_eq!(h.current().map(|e| e.url.as_str()), Some("https://d.test/"));
        assert_eq!(h.back().as_deref(), Some("https://b.test/"));
        assert_eq!(h.back().as_deref(), Some("https://a.test/"));
        assert_eq!(h.back(), None);
    }
}

//! Per-tab navigation history stack (`back`, `forward`, `push`, `replace`).

/// One entry in a tab's navigation history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryEntry {
    pub url: String,
    pub title: String,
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
        self.entries.push(HistoryEntry { url, title });
        self.index = self.entries.len() - 1;
    }

    /// Replaces the current entry's URL without altering the stack depth.
    pub fn replace(&mut self, url: String) {
        if let Some(entry) = self.entries.get_mut(self.index) {
            entry.url = url;
        } else {
            self.push(url);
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

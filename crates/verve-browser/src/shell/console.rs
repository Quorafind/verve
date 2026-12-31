//! 本机控制台的历史、日志过滤与显示信息。窗口、焦点和求值留给各自宿主。
use crate::address_bar::UrlEditor;
use crate::diag::{DiagEntry, Verdict};

/// Default height of the top/bottom-docked DevTools console panel.
pub const PANEL_HEIGHT: f32 = 288.;
/// Comfortable expanded height when inspecting Elements, Network, Storage, Cache, or Files.
pub const PANEL_HEIGHT_EXPANDED: f32 = 440.;
/// Minimum height allowed when drag-resizing a top/bottom-docked DevTools drawer.
pub const PANEL_HEIGHT_MIN: f32 = 176.;
/// Default width of the left/right-docked DevTools console panel.
pub const PANEL_WIDTH: f32 = 432.;
/// Comfortable expanded width when side-docked.
pub const PANEL_WIDTH_EXPANDED: f32 = 590.;
/// Minimum width allowed when drag-resizing a left/right-docked DevTools drawer.
pub const PANEL_WIDTH_MIN: f32 = 300.;

/// Docking edge of the embedded DevTools console panel relative to the web page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConsoleDock {
    Left,
    #[default]
    Bottom,
    Top,
    Right,
}

impl ConsoleDock {
    pub const ALL: [Self; 4] = [Self::Left, Self::Bottom, Self::Top, Self::Right];

    pub const fn is_horizontal(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }

    pub const fn is_vertical(self) -> bool {
        matches!(self, Self::Top | Self::Bottom)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Left => "Left",
            Self::Bottom => "Bottom",
            Self::Top => "Top",
            Self::Right => "Right",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "left" | "l" => Some(Self::Left),
            "bottom" | "b" | "down" => Some(Self::Bottom),
            "top" | "t" | "up" => Some(Self::Top),
            "right" | "r" => Some(Self::Right),
            _ => None,
        }
    }
}

/// Maximum number of console commands retained for `Up`/`Down` history recall.
const MAX_HISTORY: usize = 100;

/// Top-level panels inside the embedded DevTools console drawer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConsoleTab {
    #[default]
    Console,
    Elements,
    Network,
    Performance,
    Storage,
    Cache,
    Files,
}

impl ConsoleTab {
    pub const ALL: [Self; 7] = [
        Self::Console,
        Self::Elements,
        Self::Network,
        Self::Performance,
        Self::Storage,
        Self::Cache,
        Self::Files,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Console => "Console",
            Self::Elements => "Elements",
            Self::Network => "Network",
            Self::Performance => "Performance",
            Self::Storage => "Storage",
            Self::Cache => "Cache",
            Self::Files => "Files",
        }
    }
}

/// Resource type filter inside the DevTools Network tab.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NetworkFilter {
    #[default]
    All,
    Doc,
    Css,
    Js,
    Fetch,
    Img,
    Other,
}

impl NetworkFilter {
    pub const ALL: [Self; 7] = [
        Self::All,
        Self::Doc,
        Self::Css,
        Self::Js,
        Self::Fetch,
        Self::Img,
        Self::Other,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Doc => "Doc",
            Self::Css => "CSS",
            Self::Js => "JS",
            Self::Fetch => "Fetch",
            Self::Img => "Img",
            Self::Other => "Other",
        }
    }

    pub fn matches_kind(self, kind: &str) -> bool {
        match self {
            Self::All => true,
            Self::Doc => kind == "DOC",
            Self::Css => kind == "CSS",
            Self::Js => kind == "JS",
            Self::Fetch => kind == "FETCH" || kind == "XHR",
            Self::Img => kind == "IMG",
            Self::Other => !matches!(kind, "DOC" | "CSS" | "JS" | "FETCH" | "XHR" | "IMG"),
        }
    }
}

/// Sub-sections inside the DevTools Storage tab.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StorageSection {
    #[default]
    Cookies,
    LocalStorage,
    SessionStorage,
    IndexedDb,
    Extensions,
}

impl StorageSection {
    pub const ALL: [Self; 5] = [
        Self::Cookies,
        Self::LocalStorage,
        Self::SessionStorage,
        Self::IndexedDb,
        Self::Extensions,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Cookies => "Cookies",
            Self::LocalStorage => "localStorage",
            Self::SessionStorage => "sessionStorage",
            Self::IndexedDb => "IndexedDB",
            Self::Extensions => "Extensions",
        }
    }
}

/// Sub-sections inside the DevTools Files tab.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FilesSection {
    #[default]
    PageResources,
    ExtensionFiles,
    BrowserPaths,
}

impl FilesSection {
    pub const ALL: [Self; 3] = [
        Self::PageResources,
        Self::ExtensionFiles,
        Self::BrowserPaths,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::PageResources => "Page",
            Self::ExtensionFiles => "Extensions",
            Self::BrowserPaths => "Data Paths",
        }
    }
}

/// Filter tabs displayed in the DevTools header bar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConsoleFilter {
    #[default]
    All,
    Browser,
    Page,
    Console,
}

impl ConsoleFilter {
    pub const ALL: [Self; 4] = [Self::All, Self::Browser, Self::Page, Self::Console];

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Browser => "Browser",
            Self::Page => "Page",
            Self::Console => "Logs",
        }
    }

    pub fn matches(self, entry: &DiagEntry) -> bool {
        match self {
            Self::All => true,
            Self::Browser => entry.verdict == Verdict::Browser,
            Self::Page => entry.verdict == Verdict::Page,
            Self::Console => entry.kind.starts_with("console_") || entry.kind.starts_with("repl_"),
        }
    }
}

/// Pure, window-independent editing & filter state for the embedded console (unit-tested headless).
#[derive(Clone, Debug, Default)]
pub struct ConsoleState {
    pub open: bool,
    pub dock: ConsoleDock,
    pub tab: ConsoleTab,
    pub network_filter: NetworkFilter,
    pub storage_section: StorageSection,
    pub files_section: FilesSection,
    pub expanded: bool,
    /// User-dragged custom height (Top/Bottom dock); cleared when toggling Expand/Compact.
    pub custom_height: Option<f32>,
    /// User-dragged custom width (Left/Right dock); cleared when toggling Expand/Compact.
    pub custom_width: Option<f32>,
    pub filter: ConsoleFilter,
    /// Optional case-insensitive text query active in the Console log view (`:find <text>`).
    pub search_query: String,
    pub input: UrlEditor,
    history: Vec<String>,
    history_cursor: Option<usize>,
    history_draft: String,
    pub last_seq: u64,
}

impl ConsoleState {
    /// Target drawer height in logical pixels clamped to the window height.
    pub fn preferred_height(&self, window_height: f32) -> f32 {
        let max_h = (window_height * 0.78).max(PANEL_HEIGHT_MIN);
        if let Some(custom) = self.custom_height {
            return custom
                .clamp(PANEL_HEIGHT_MIN, max_h)
                .min(window_height * 0.82);
        }
        let target = if self.expanded {
            PANEL_HEIGHT_EXPANDED
        } else {
            PANEL_HEIGHT
        };
        let ratio = if self.expanded { 0.64 } else { 0.45 };
        (window_height * ratio).min(target)
    }

    /// Sets an interactive drag-resized height clamped to a safe window band.
    pub fn set_custom_height(&mut self, height: f32, window_height: f32) {
        let max_h = (window_height * 0.78).max(PANEL_HEIGHT_MIN);
        let clamped = height.clamp(PANEL_HEIGHT_MIN, max_h);
        self.custom_height = Some(clamped);
        self.expanded = clamped >= (PANEL_HEIGHT + PANEL_HEIGHT_EXPANDED) * 0.5;
    }

    /// Target drawer width in logical pixels when docked Left/Right, leaving room for the page.
    pub fn preferred_width(&self, available_width: f32) -> f32 {
        if available_width <= 0. {
            return 0.;
        }
        let max_w = (available_width * 0.72)
            .min((available_width - 220.).max(available_width * 0.5))
            .max(0.);
        let min_w = PANEL_WIDTH_MIN.min(max_w);
        if let Some(custom) = self.custom_width {
            return custom.clamp(min_w, max_w);
        }
        let target = if self.expanded {
            PANEL_WIDTH_EXPANDED
        } else {
            PANEL_WIDTH
        };
        let ratio = if self.expanded { 0.56 } else { 0.44 };
        (available_width * ratio).min(target).clamp(min_w, max_w)
    }

    /// Sets an interactive drag-resized width clamped to a safe content band.
    pub fn set_custom_width(&mut self, width: f32, available_width: f32) {
        let max_w = (available_width * 0.72)
            .min((available_width - 220.).max(available_width * 0.5))
            .max(0.);
        let min_w = PANEL_WIDTH_MIN.min(max_w);
        let clamped = width.clamp(min_w, max_w);
        self.custom_width = Some(clamped);
        self.expanded = clamped >= (PANEL_WIDTH + PANEL_WIDTH_EXPANDED) * 0.5;
    }

    /// Returns whether `entry` matches both the active category filter and text search query.
    pub fn matches_entry(&self, entry: &DiagEntry) -> bool {
        if !self.filter.matches(entry) {
            return false;
        }
        let query = self.search_query.trim();
        if query.is_empty() {
            return true;
        }
        let needle = query.to_ascii_lowercase();
        entry.message.to_ascii_lowercase().contains(&needle)
            || entry.kind.to_ascii_lowercase().contains(&needle)
            || entry.url.to_ascii_lowercase().contains(&needle)
    }
    pub fn push_history(&mut self, line: &str) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.history.last().map(String::as_str) != Some(trimmed) {
            if self.history.len() >= MAX_HISTORY {
                self.history.remove(0);
            }
            self.history.push(trimmed.to_owned());
        }
        self.reset_history_cursor();
    }

    pub fn history_prev(&mut self) -> bool {
        if self.history.is_empty() {
            return false;
        }
        let next = match self.history_cursor {
            None => {
                self.history_draft = self.input.text().to_owned();
                self.history.len() - 1
            }
            Some(0) => 0,
            Some(idx) => idx - 1,
        };
        self.history_cursor = Some(next);
        self.input.set_raw(&self.history[next]);
        true
    }

    pub fn history_next(&mut self) -> bool {
        let Some(idx) = self.history_cursor else {
            return false;
        };
        if idx + 1 < self.history.len() {
            let next = idx + 1;
            self.history_cursor = Some(next);
            self.input.set_raw(&self.history[next]);
        } else {
            self.input.set_raw(&self.history_draft);
            self.reset_history_cursor();
        }
        true
    }

    pub fn reset_history_cursor(&mut self) {
        self.history_cursor = None;
        self.history_draft.clear();
    }
}

pub struct LogStyle {
    pub badge_bg: u32,
    pub badge_fg: u32,
    pub msg_fg: u32,
    pub meta: String,
}

impl LogStyle {
    pub fn for_entry(entry: &DiagEntry) -> Self {
        let (badge_bg, badge_fg, msg_fg) = match (entry.verdict, entry.kind.as_str()) {
            (Verdict::Browser, _) => (0x003b_1d24, 0x00f9_7583, 0x00fe_d7d7),
            (Verdict::Page, _) => (0x003b_2d18, 0x00ff_ab70, 0x00fe_f0c7),
            (_, "repl_in") => (0x001b_2a3d, 0x0079_c0ff, 0x0079_c0ff),
            (_, "repl_out") => (0x0018_3329, 0x007e_e787, 0x00d1_fae5),
            _ => (0x0024_2b36, 0x0094_a3b8, 0x00cb_d5e1),
        };

        let mut meta = format!(
            "[{:6.2}s] ({}) tab={}",
            entry.ts_ms as f64 / 1000.0,
            entry.kind,
            entry.tab_id
        );
        if let Some(ms) = entry.elapsed_ms {
            meta.push_str(&format!(" {ms}ms"));
        }
        if let Some(mb) = entry.mem_mb {
            meta.push_str(&format!(" {mb:.1}MB"));
        }

        Self {
            badge_bg,
            badge_fg,
            msg_fg,
            meta,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_entry(verdict: Verdict, kind: &str) -> DiagEntry {
        DiagEntry {
            seq: 1,
            ts_ms: 100,
            verdict,
            kind: kind.into(),
            tab_id: 1,
            phase: "test".into(),
            url: "https://example.com".into(),
            message: "msg".into(),
            stack: Vec::new(),
            elapsed_ms: None,
            mem_mb: None,
        }
    }

    #[test]
    fn filter_classifies_browser_page_and_console_entries() {
        let browser = sample_entry(Verdict::Browser, "stall");
        let page = sample_entry(Verdict::Page, "console_error");
        let repl = sample_entry(Verdict::Info, "repl_out");
        let life = sample_entry(Verdict::Info, "tab_discarded");

        assert!(ConsoleFilter::All.matches(&browser));
        assert!(ConsoleFilter::All.matches(&life));
        assert!(ConsoleFilter::Browser.matches(&browser));
        assert!(!ConsoleFilter::Browser.matches(&page));
        assert!(ConsoleFilter::Page.matches(&page));
        assert!(!ConsoleFilter::Page.matches(&browser));
        assert!(ConsoleFilter::Console.matches(&page));
        assert!(ConsoleFilter::Console.matches(&repl));
        assert!(!ConsoleFilter::Console.matches(&life));
    }

    #[test]
    fn bounded_history_ignores_blank_lines_and_cancels_recall_on_edit() {
        let mut state = ConsoleState::default();
        for n in 0..=MAX_HISTORY {
            state.push_history(&format!(" {n} "));
        }
        state.push_history("  ");
        assert_eq!(state.history.len(), MAX_HISTORY);
        for _ in 0..=MAX_HISTORY {
            assert!(state.history_prev());
        }
        assert_eq!(state.input.text(), "1");
        state.input.insert("字");
        state.reset_history_cursor();
        assert!(!state.history_next());
        assert_eq!(state.input.text(), "1字");
    }

    #[test]
    fn log_metadata_keeps_attribution_and_optional_measurements() {
        let mut entry = sample_entry(Verdict::Page, "console_error");
        entry.elapsed_ms = Some(12);
        entry.mem_mb = Some(31.2);
        let meta = LogStyle::for_entry(&entry).meta;
        assert!(meta.contains("console_error"));
        assert!(meta.contains("tab=1 12ms 31.2MB"));
    }

    #[test]
    fn history_navigation_preserves_draft_and_deduplicates() {
        let mut st = ConsoleState::default();
        st.push_history(":mem");
        st.push_history(":mem");
        st.push_history("document.title");
        assert_eq!(st.history, vec![":mem", "document.title"]);

        st.input.set_raw("draft()");
        assert!(st.history_prev());
        assert_eq!(st.input.text(), "document.title");
        assert!(st.history_prev());
        assert_eq!(st.input.text(), ":mem");
        assert!(st.history_next());
        assert_eq!(st.input.text(), "document.title");
        assert!(st.history_next());
        assert_eq!(st.input.text(), "draft()");
        assert!(!st.history_next());
    }

    #[test]
    fn tabs_sections_and_preferred_height_behave_consistently() {
        assert_eq!(ConsoleTab::ALL.len(), 7);
        assert!(ConsoleTab::ALL.contains(&ConsoleTab::Performance));
        assert_eq!(ConsoleTab::Performance.label(), "Performance");
        assert_eq!(ConsoleTab::Elements.label(), "Elements");
        assert_eq!(ConsoleTab::Network.label(), "Network");
        assert_eq!(ConsoleTab::Storage.label(), "Storage");
        assert_eq!(ConsoleTab::Cache.label(), "Cache");
        assert_eq!(ConsoleTab::Files.label(), "Files");
        assert_eq!(NetworkFilter::ALL.len(), 7);
        assert!(NetworkFilter::Css.matches_kind("CSS"));
        assert!(!NetworkFilter::Css.matches_kind("JS"));
        assert_eq!(StorageSection::ALL.len(), 5);
        assert_eq!(FilesSection::ALL.len(), 3);

        let mut st = ConsoleState::default();
        assert_eq!(st.tab, ConsoleTab::Console);
        assert_eq!(st.preferred_height(800.), PANEL_HEIGHT);
        assert_eq!(st.preferred_height(400.), 180.);
        st.expanded = true;
        assert_eq!(st.preferred_height(800.), PANEL_HEIGHT_EXPANDED);

        st.set_custom_height(350., 800.);
        assert_eq!(st.preferred_height(800.), 350.);
        st.set_custom_height(50., 800.);
        assert_eq!(st.preferred_height(800.), PANEL_HEIGHT_MIN);

        let entry = sample_entry(Verdict::Page, "console_warn");
        st.search_query = "WARN".into();
        assert!(st.matches_entry(&entry));
        st.search_query = "nomatch".into();
        assert!(!st.matches_entry(&entry));
    }

    #[test]
    fn dock_parsing_and_side_width_clamping() {
        assert_eq!(ConsoleDock::ALL.len(), 4);
        assert_eq!(ConsoleDock::default(), ConsoleDock::Bottom);
        assert_eq!(ConsoleDock::parse("left"), Some(ConsoleDock::Left));
        assert_eq!(ConsoleDock::parse("RIGHT"), Some(ConsoleDock::Right));
        assert_eq!(ConsoleDock::parse("Top"), Some(ConsoleDock::Top));
        assert_eq!(ConsoleDock::parse("bottom"), Some(ConsoleDock::Bottom));
        assert_eq!(ConsoleDock::parse("invalid"), None);
        assert!(ConsoleDock::Left.is_horizontal());
        assert!(ConsoleDock::Right.is_horizontal());
        assert!(ConsoleDock::Top.is_vertical());
        assert!(ConsoleDock::Bottom.is_vertical());

        let mut st = ConsoleState::default();
        assert_eq!(st.preferred_width(1000.), PANEL_WIDTH);
        st.expanded = true;
        assert_eq!(st.preferred_width(1000.), 560.);
        st.set_custom_width(480., 1000.);
        assert_eq!(st.preferred_width(1000.), 480.);
        st.set_custom_width(100., 1000.);
        assert_eq!(st.preferred_width(1000.), PANEL_WIDTH_MIN);
        st.set_custom_width(950., 1000.);
        assert_eq!(st.preferred_width(1000.), 720.);
    }
}

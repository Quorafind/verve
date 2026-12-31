//! 普通窗口内的本机控制台、页面检查和性能快照。
//! 输入只交给用户选中的活动页；缓存/站点清理在后台线程执行，不阻塞 UI。

use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rune::{ClipboardContent, Drag, El, Ime, Phase, Tx};
use verve_browser::{
    address_bar::AddressKeyOutcome,
    diag::{self, DiagEntry, LocalConsole, Verdict},
    page_guest::ConsoleEval,
    shell::{
        browsing_data::{Data as ClearData, Source as DataSource, Task as DataTask},
        console::{
            ConsoleDock, ConsoleFilter, ConsoleState, ConsoleTab, FilesSection, NetworkFilter,
            StorageSection,
        },
        console_inspect::{
            self, CacheSnapshot, DomNodeRow, FilesSnapshot, NetworkRow, PAGE_INSPECT_SCRIPT,
            PageInspectPayload, StorageSnapshot, format_bytes, parse_page_inspect,
            preview_inline_text, remove_storage_key_script, scroll_into_view_script,
        },
        keys::{ConsoleShortcut, KeyInput},
        layout::WindowLayout,
        line::{LineEditor, LineUpdate},
    },
};
use verve_extensions::{ExtensionId, StorageAreaKind};

use super::{browser::Browser, events::Clipboard, line};

mod inspect_view;
mod performance;
mod tabs_view;
mod view;

pub(super) fn panel(
    s: &Browser,
    layout: WindowLayout,
    card_w: f32,
    card_h: f32,
) -> Option<(ConsoleDock, El)> {
    let dock = s.console_dock()?;
    let (width, height) = match dock {
        ConsoleDock::Bottom if layout.tools_height > 0. => (card_w, layout.tools_height + 1.),
        ConsoleDock::Top if layout.tools_top > 0. => (card_w, layout.tools_top + 1.),
        ConsoleDock::Left if layout.tools_left > 0. => (layout.tools_left + 1., card_h),
        ConsoleDock::Right if layout.tools_right > 0. => (layout.tools_right + 1., card_h),
        _ => return None,
    };
    Some((dock, view::panel(s, width, height, dock)))
}

// 与本地日志同寿命。收件时即使活动页已改变，结果仍属于提交时的页面。
struct PendingEval {
    tab_id: u64,
    url: String,
    eval: ConsoleEval,
}

struct PendingInspect {
    tab_id: u64,
    generation: u64,
    eval: ConsoleEval,
}

struct PendingAction {
    label: &'static str,
    worker: JoinHandle<Result<&'static str, String>>,
}

#[derive(Default)]
pub(super) struct Console {
    profile: Option<u64>,
    log: Option<Arc<LocalConsole>>,
    pending: Vec<PendingEval>,
    inspect_pending: Option<PendingInspect>,
    action_pending: Option<PendingAction>,
    page_inspect: Option<PageInspectPayload>,
    inspected_tab: Option<(u64, u64, String)>,
    performance: Option<performance::Snapshot>,
    pub(super) storage: StorageSnapshot,
    pub(super) cache: CacheSnapshot,
    pub(super) files: FilesSnapshot,
    pub(super) state: ConsoleState,
    focused: bool,
    revision: u64,
    pub(super) entries: Vec<DiagEntry>,
    pub(super) browser_count: usize,
    pub(super) page_count: usize,
    // 相对最新日志的偏移行数（Console 标签页专用）。
    pub(super) offset: usize,
    pub(super) wheel: f32,
    // Elements / Network / Storage / Cache / Files / Preview 的独立滚动与选中态。
    pub(super) elements_scroll: usize,
    pub(super) styles_scroll: usize,
    pub(super) network_scroll: usize,
    pub(super) storage_scroll: usize,
    pub(super) cache_scroll: usize,
    pub(super) files_scroll: usize,
    pub(super) preview_scroll: usize,
    pub(super) tab_wheel: f32,
    pub(super) selected_dom: usize,
    pub(super) selected_network: Option<usize>,
    pub(super) selected_storage: Option<(String, String)>,
    resize_origin: Option<f32>,
}

impl Console {
    pub(super) fn dom_nodes(&self) -> &[DomNodeRow] {
        self.page_inspect
            .as_ref()
            .map_or(&[], |p| p.dom_nodes.as_slice())
    }

    pub(super) fn selected_dom_node(&self) -> Option<&DomNodeRow> {
        let nodes = self.dom_nodes();
        nodes.get(self.selected_dom).or_else(|| nodes.first())
    }

    pub(super) fn network_rows(&self) -> &[NetworkRow] {
        self.page_inspect
            .as_ref()
            .map_or(&[], |p| p.network.as_slice())
    }

    pub(super) fn has_pending_eval(&self) -> bool {
        !self.pending.is_empty()
    }
    pub(super) fn log_for(&self, profile: u64) -> Option<&Arc<LocalConsole>> {
        self.log.as_ref().filter(|_| self.profile == Some(profile))
    }

    fn switch_profile(&mut self, profile: u64) {
        if self.profile == Some(profile) {
            return;
        }
        // 不复用旧环，也不把修订号归零。A → B → A 后，A 的旧粘贴回调仍然失效。
        let open = self.state.open;
        let dock = self.state.dock;
        let tab = self.state.tab;
        let expanded = self.state.expanded;
        let custom_height = self.state.custom_height;
        let custom_width = self.state.custom_width;
        *self = Self {
            profile: Some(profile),
            revision: self.revision.wrapping_add(1),
            ..Self::default()
        };
        self.state.open = open;
        self.state.dock = dock;
        self.state.tab = tab;
        self.state.expanded = expanded;
        self.state.custom_height = custom_height;
        self.state.custom_width = custom_width;
    }

    fn is_visible(&self, profile: u64, little: bool, fullscreen: bool) -> bool {
        self.state.open && self.profile == Some(profile) && !fullscreen && !little
    }

    fn height(&self, window_height: f32, little: bool, fullscreen: bool) -> f32 {
        if !self.state.open || fullscreen || little {
            return 0.;
        }
        self.state.preferred_height(window_height)
    }

    fn width(&self, available_width: f32, little: bool, fullscreen: bool) -> f32 {
        if !self.state.open || fullscreen || little {
            return 0.;
        }
        self.state.preferred_width(available_width)
    }

    fn snapshot(&mut self) {
        let Some(log) = &self.log else {
            return;
        };
        (
            self.state.last_seq,
            self.browser_count,
            self.page_count,
            self.entries,
        ) = log.snapshot();
        self.follow();
    }

    pub(super) fn follow(&mut self) {
        self.offset = 0;
        self.wheel = 0.;
    }

    pub(super) fn clear(&mut self) {
        self.pending.clear();
        if let Some(log) = &self.log {
            log.clear();
        }
        self.snapshot();
    }

    pub(super) fn reset_tab_scroll(&mut self) {
        match self.state.tab {
            ConsoleTab::Console => self.follow(),
            ConsoleTab::Elements => {
                self.elements_scroll = 0;
                self.styles_scroll = 0;
            }
            ConsoleTab::Network => self.network_scroll = 0,
            ConsoleTab::Performance => {} // 刷新快照时同时重置滚动位置。
            ConsoleTab::Storage => self.storage_scroll = 0,
            ConsoleTab::Cache => self.cache_scroll = 0,
            ConsoleTab::Files => self.files_scroll = 0,
        }
        self.tab_wheel = 0.;
    }

    fn wake_for_deadline(&self, tx: &mut Tx) {
        let mut earliest = self.pending.iter().map(|p| p.eval.deadline()).min();
        if let Some(inspect) = &self.inspect_pending {
            let d = inspect.eval.deadline();
            earliest = Some(earliest.map_or(d, |cur| cur.min(d)));
        }
        if let Some(due) = earliest {
            tx.wake_after(due.saturating_duration_since(Instant::now()));
        }
        if self.action_pending.is_some() {
            tx.wake_after(Duration::from_millis(24));
        }
    }

    fn receive(&mut self, profile: u64, tx: &mut Tx) {
        if self.pending.is_empty() {
            return;
        }
        let Some(log) = self.log_for(profile).cloned().filter(|_| self.state.open) else {
            self.pending.clear();
            return;
        };
        // 不让慢页面挡住其他标签页的回包。正常回包由页面唤醒，定时器只负责超时。
        self.pending.retain(|pending| {
            let Some(result) = pending.eval.try_result() else {
                return true;
            };
            let (verdict, kind, message) = match result {
                Ok(value) => (Verdict::Info, "repl_out", format!("<- {value}")),
                Err(error) => (Verdict::Page, "repl_err", format!("ERR {error}")),
            };
            log.emit_repl(verdict, kind, pending.tab_id, &pending.url, &message);
            false
        });
        self.wake_for_deadline(tx);
    }

    fn edited(&mut self) {
        self.state.reset_history_cursor();
        self.revision = self.revision.wrapping_add(1);
    }

    pub(super) fn filter_count(&self, filter: ConsoleFilter) -> usize {
        self.entries
            .iter()
            .filter(|entry| filter.matches(entry))
            .count()
    }
}

impl Browser {
    pub(super) fn sync_console_profile(&mut self) {
        let profile = self.workspace.current().profile;
        self.console.switch_profile(profile);
        if !self.console.state.open || self.console.log.is_some() || self.is_little() {
            return;
        }
        let log = LocalConsole::open(self.wake_tx.clone());
        for tab in self
            .tabs
            .iter_mut()
            .filter(|tab| tab.meta.profile == profile)
        {
            tab.session.attach_console(&log);
        }
        self.console.log = Some(log);
        self.console.snapshot();
        self.select_console_tab(self.console.state.tab);
    }

    pub(super) fn console_visible(&self) -> bool {
        self.console.is_visible(
            self.workspace.current().profile,
            self.is_little(),
            self.fullscreen,
        )
    }

    pub(super) fn console_height_for(&self, window_height: f32) -> f32 {
        if self.console.profile != Some(self.workspace.current().profile) {
            return 0.;
        }
        self.console
            .height(window_height, self.is_little(), self.fullscreen)
    }

    pub(super) fn console_width_for(&self, available_width: f32) -> f32 {
        if self.console.profile != Some(self.workspace.current().profile) {
            return 0.;
        }
        self.console
            .width(available_width, self.is_little(), self.fullscreen)
    }

    pub(super) fn console_focused(&self) -> bool {
        self.console.focused
            && self.console.state.tab != ConsoleTab::Performance
            && self.console_visible()
    }

    pub(super) fn blur_console(&mut self) {
        self.console.focused = false;
        let _ = self.console.state.input.edit().cancel_composition();
        self.console.revision = self.console.revision.wrapping_add(1);
    }

    pub(super) fn focus_console(&mut self) {
        self.dismiss_popups();
        self.cancel_switcher();
        self.close_prompt();
        self.close_snapshot();
        self.close_boosts();
        if self.editing {
            self.editing = false;
            self.address.reset_to(self.tabs[self.active].session.url());
        }
        self.console.focused = true;
        self.sync_focus();
    }

    pub(super) fn open_console(&mut self) {
        if self.is_little() || self.tabs.is_empty() {
            return;
        }
        self.exit_page_fullscreen();
        self.console.state.open = true;
        self.sync_console_profile();
        self.focus_console();
    }

    pub(super) fn close_console(&mut self) {
        self.console.state.open = false;
        self.console.pending.clear();
        self.console.inspect_pending = None;
        self.console.performance = None;
        self.console.entries.clear();
        self.console.log = None;
        self.focus_page();
    }

    pub(super) fn select_console_tab(&mut self, tab: ConsoleTab) {
        self.console.state.tab = tab;
        self.console.reset_tab_scroll();
        self.console.performance = None;
        match tab {
            ConsoleTab::Console => {}
            ConsoleTab::Performance => {
                // 性能面板只读取宿主记录，不能再向可能卡住的页面发送检查脚本。
                self.console.inspect_pending = None;
                self.refresh_performance();
            }
            _ => self.refresh_console_inspector(true),
        }
    }

    pub(super) fn select_storage_section(&mut self, section: StorageSection) {
        self.console.state.storage_section = section;
        self.console.storage_scroll = 0;
        self.console.selected_storage = None;
        self.console.tab_wheel = 0.;
    }

    pub(super) fn select_files_section(&mut self, section: FilesSection) {
        self.console.state.files_section = section;
        self.console.files_scroll = 0;
        self.console.files.preview = None;
        self.console.preview_scroll = 0;
        self.console.tab_wheel = 0.;
    }

    pub(super) fn select_network_filter(&mut self, filter: NetworkFilter) {
        self.console.state.network_filter = filter;
        self.console.network_scroll = 0;
        self.console.tab_wheel = 0.;
    }

    pub(super) fn select_console_network_row(&mut self, idx: usize) {
        self.console.selected_network = if self.console.selected_network == Some(idx) {
            None
        } else {
            Some(idx)
        };
    }

    pub(super) fn select_console_dom_node(&mut self, idx: usize) {
        self.console.selected_dom = idx;
        self.console.styles_scroll = 0;
    }

    pub(super) fn highlight_console_dom_node(&mut self, selector: String) {
        if self.tabs.is_empty() || selector.is_empty() {
            return;
        }
        let script = scroll_into_view_script(&selector);
        let _ = self.current().session.eval_console(script, None);
        self.toast(format!("Highlighted {selector}"));
    }

    pub(super) fn select_console_storage_detail(&mut self, title: String, value: String) {
        self.console.selected_storage = Some((title, value));
    }

    pub(super) fn clear_console_storage_detail(&mut self) {
        self.console.selected_storage = None;
    }

    pub(super) fn clear_console_search(&mut self) {
        self.console.state.search_query.clear();
        self.console.follow();
    }

    pub(super) fn set_console_dock(&mut self, dock: ConsoleDock) {
        if self.console.state.dock == dock {
            return;
        }
        self.console.state.dock = dock;
        self.console.resize_origin = None;
        self.refresh_visibility();
    }

    pub(super) fn toggle_console_expand(&mut self) {
        if self.console.state.dock.is_horizontal() {
            self.console.state.custom_width = None;
        } else {
            self.console.state.custom_height = None;
        }
        self.console.state.expanded = !self.console.state.expanded;
        self.refresh_visibility();
    }

    pub(super) fn resize_console_drag(&mut self, drag: &Drag) {
        let dock = self.console.state.dock;
        let win_h = self.window_size.1;
        let layout = self.window_layout();
        let avail_w =
            layout.content_size(self.window_size).0 + layout.tools_left + layout.tools_right;
        if (dock.is_vertical() && win_h <= 0.) || (dock.is_horizontal() && avail_w <= 0.) {
            return;
        }
        let apply = |st: &mut ConsoleState, start: f32| match dock {
            ConsoleDock::Bottom => st.set_custom_height(start - drag.dy, win_h),
            ConsoleDock::Top => st.set_custom_height(start + drag.dy, win_h),
            ConsoleDock::Right => st.set_custom_width(start - drag.dx, avail_w),
            ConsoleDock::Left => st.set_custom_width(start + drag.dx, avail_w),
        };
        match drag.phase {
            Phase::Down => {
                let current = match dock {
                    ConsoleDock::Bottom => layout.tools_height,
                    ConsoleDock::Top => layout.tools_top,
                    ConsoleDock::Left => layout.tools_left,
                    ConsoleDock::Right => layout.tools_right,
                };
                self.console.resize_origin = Some(current);
            }
            Phase::Move => {
                if let Some(start) = self.console.resize_origin {
                    apply(&mut self.console.state, start);
                }
            }
            Phase::Up => {
                if let Some(start) = self.console.resize_origin.take()
                    && !drag.cancelled()
                {
                    apply(&mut self.console.state, start);
                }
            }
        }
    }

    pub(super) fn copy_console_text(&mut self, text: String, label: &str) {
        if text.is_empty() {
            return;
        }
        self.pending_clipboard = Some(ClipboardContent::new(text));
        self.toast(format!("Copied {label} to clipboard"));
    }

    pub(super) fn compact_single_extension(&mut self, ext_id: ExtensionId) {
        let mgr = self.cookies.extensions().manager();
        match mgr.compact_extension(&ext_id, true) {
            Ok(snap) => {
                self.toast(format!(
                    "Compacted extension to {}",
                    format_bytes(snap.total_bytes)
                ));
                self.refresh_console_inspector(false);
            }
            Err(err) => self.toast(format!("Compaction failed: {err}")),
        }
    }

    pub(super) fn preview_console_page_resource(&mut self, idx: usize) {
        let Some(res) = self.console.files.page_resources.get(idx) else {
            return;
        };
        let Some(src) = res.preview_text.as_deref() else {
            return;
        };
        let preview = preview_inline_text(res.name.clone(), src, res.bytes as u64);
        self.console.files.preview = Some(preview);
        self.console.preview_scroll = 0;
    }

    pub(super) fn copy_console_logs(&mut self) {
        let mut out = String::new();
        for entry in self
            .console
            .entries
            .iter()
            .filter(|e| self.console.state.matches_entry(e))
        {
            out.push_str(&format!(
                "[{}] ({}) tab={} {}\n",
                entry.verdict.as_str(),
                entry.kind,
                entry.tab_id,
                entry.message
            ));
        }
        if out.is_empty() {
            self.toast("No console entries to copy");
            return;
        }
        self.pending_clipboard = Some(ClipboardContent::new(out));
        self.toast("Copied console logs to clipboard");
    }

    pub(super) fn refresh_console_inspector(&mut self, probe_page: bool) {
        if self.tabs.is_empty() || self.console.state.tab == ConsoleTab::Performance {
            return;
        }
        let tab = self.current();
        let tab_id = tab.session.id();
        let generation = tab.session.generation();
        let url = tab.session.url().to_owned();
        let title = tab.session.title().to_owned();
        let is_internal = tab.session.internal_page().is_some();
        let profile_id = self.workspace.current().profile;

        let tab_changed =
            self.console.inspected_tab.as_ref() != Some(&(tab_id, generation, url.clone()));
        if tab_changed {
            self.console.page_inspect = None;
            self.console.inspected_tab = Some((tab_id, generation, url.clone()));
        }

        let page_ref = self.console.page_inspect.as_ref();
        self.console.storage = console_inspect::collect_storage(&self.cookies, &url, page_ref);
        self.console.cache = console_inspect::collect_cache(&self.cookies, self.locations.as_ref());
        let existing_preview = self.console.files.preview.clone();
        self.console.files = console_inspect::collect_files(
            &self.cookies,
            self.locations.as_ref(),
            profile_id,
            &url,
            &title,
            page_ref,
            existing_preview,
        );

        if probe_page && !is_internal {
            let eval = self
                .current()
                .session
                .eval_console(PAGE_INSPECT_SCRIPT.to_owned(), None);
            self.console.inspect_pending = Some(PendingInspect {
                tab_id,
                generation,
                eval,
            });
        }
    }

    pub(super) fn remove_console_cookie(&mut self, url: String, name: String) {
        if console_inspect::remove_cookie(&self.cookies, &url, &name) {
            self.toast(format!("Removed cookie '{name}'"));
            self.refresh_console_inspector(false);
        }
    }

    pub(super) fn remove_console_storage_key(&mut self, is_session: bool, key: String) {
        if self.tabs.is_empty() {
            return;
        }
        let script = remove_storage_key_script(is_session, &key);
        let _ = self.current().session.eval_console(script, None);
        self.toast(format!("Removed key '{key}'"));
        self.refresh_console_inspector(true);
    }

    pub(super) fn clear_extension_storage(&mut self, ext_id: ExtensionId) {
        let mgr = self.cookies.extensions().manager();
        let storage = mgr.storage();
        let _ = storage.clear_area(&ext_id, StorageAreaKind::Local);
        let _ = storage.clear_area(&ext_id, StorageAreaKind::Session);
        self.toast("Cleared extension local & session storage");
        self.refresh_console_inspector(false);
    }

    pub(super) fn clear_console_data(&mut self, data: ClearData) {
        if self.console.action_pending.is_some() {
            return;
        }
        let profile = self.workspace.current().profile;
        let source = DataSource {
            workspace: &self.workspace,
            locations: self.locations.as_ref(),
            timeline: self.timeline.as_ref(),
            cookies: &self.cookies,
        };
        let work = DataTask::Clear(data).prepare(profile, &source);
        let wake = self.wake.clone();
        let label = match data {
            ClearData::Cache => "Clear cache",
            ClearData::Site => "Clear site data",
            ClearData::History => "Clear history",
        };
        let worker = thread::spawn(move || {
            let result = work();
            wake();
            result
        });
        self.console.action_pending = Some(PendingAction { label, worker });
    }

    pub(super) fn compact_console_extensions(&mut self) {
        let mgr = self.cookies.extensions().manager();
        let mut compacted = 0usize;
        for ext in mgr.list() {
            if ext.enabled && mgr.compact_extension(&ext.id, true).is_ok() {
                compacted += 1;
            }
        }
        self.toast(format!("Compacted {compacted} extension worker(s)"));
        self.refresh_console_inspector(false);
    }

    pub(super) fn suspend_console_extensions(&mut self) {
        let mgr = self.cookies.extensions().manager();
        let actions = mgr.suspend_idle_workers(Duration::ZERO);
        self.toast(format!("Suspended {} MV3 worker(s)", actions.len()));
        self.refresh_console_inspector(false);
    }

    pub(super) fn preview_console_extension_file(&mut self, ext_id: ExtensionId, rel_path: String) {
        let preview = console_inspect::preview_extension_file(&self.cookies, &ext_id, &rel_path);
        self.console.files.preview = Some(preview);
        self.console.preview_scroll = 0;
    }

    pub(super) fn close_console_file_preview(&mut self) {
        self.console.files.preview = None;
        self.console.preview_scroll = 0;
    }

    pub(super) fn poll_console(&mut self, tx: &mut Tx) -> bool {
        if self.fullscreen && self.console.focused {
            self.blur_console();
            self.sync_focus();
        }
        let mut changed = false;
        self.console.receive(self.workspace.current().profile, tx);
        changed |= self.poll_console_inspect(tx);
        changed |= self.poll_console_action(tx);

        if self.console_visible() {
            if self.console.state.tab == ConsoleTab::Performance {
                return self.sync_performance() || changed;
            }
            if self.console.state.tab != ConsoleTab::Console && !self.tabs.is_empty() {
                let tab = self.current();
                let key = (
                    tab.session.id(),
                    tab.session.generation(),
                    tab.session.url().to_owned(),
                );
                if self.console.inspected_tab.as_ref() != Some(&key) {
                    self.refresh_console_inspector(true);
                    changed = true;
                }
            }
            if self
                .console
                .log
                .as_ref()
                .is_some_and(|log| self.console.state.last_seq != log.latest_seq())
            {
                self.console.snapshot();
                changed = true;
            }
        }
        changed
    }

    fn poll_console_inspect(&mut self, tx: &mut Tx) -> bool {
        let Some(pending) = self.console.inspect_pending.take() else {
            return false;
        };
        let Some(result) = pending.eval.try_result() else {
            self.console.inspect_pending = Some(pending);
            self.console.wake_for_deadline(tx);
            return false;
        };
        let active_matches = self.tabs.get(self.active).is_some_and(|t| {
            t.session.id() == pending.tab_id && t.session.generation() == pending.generation
        });
        if active_matches
            && let Ok(raw) = result
            && let Some(payload) = parse_page_inspect(&raw)
        {
            let dom_len = payload.dom_nodes.len();
            if self.console.selected_dom >= dom_len {
                // Default selection to `<body>` when present for immediate Box Model inspection.
                self.console.selected_dom = payload
                    .dom_nodes
                    .iter()
                    .position(|n| n.tag == "body")
                    .unwrap_or(0);
            }
            self.console.page_inspect = Some(payload);
            self.refresh_console_inspector(false);
            return true;
        }
        false
    }

    fn poll_console_action(&mut self, tx: &mut Tx) -> bool {
        let finished = self
            .console
            .action_pending
            .as_ref()
            .is_some_and(|job| job.worker.is_finished());
        if !finished {
            if self.console.action_pending.is_some() {
                self.console.wake_for_deadline(tx);
            }
            return false;
        }
        let Some(job) = self.console.action_pending.take() else {
            return false;
        };
        match job.worker.join() {
            Ok(Ok(msg)) => self.toast(msg),
            Ok(Err(err)) => self.toast(err),
            Err(_) => self.toast(format!("{} failed unexpectedly", job.label)),
        }
        self.refresh_console_inspector(true);
        true
    }

    // 异步剪贴板回调需同时命中原窗口焦点、文档、Profile 和未变更的输入位置。
    fn console_target(&self) -> Option<(u64, u64, u64, u64, u64)> {
        if !self.console_focused()
            || !self.window_active
            || self.basic_interaction_blocked()
            || self.switcher_open()
            || self.console.state.input.line().is_composing()
        {
            return None;
        }
        let session = &self.tabs.get(self.active)?.session;
        Some((
            session.id(),
            session.generation(),
            self.workspace.current().profile,
            self.focus_epoch,
            self.console.revision,
        ))
    }

    pub(super) fn console_key(&mut self, key: KeyInput<'_>, tx: &mut Tx) -> bool {
        if key.toggles_devtools() && !self.is_little() {
            if !key.held {
                if self.console.state.open {
                    self.close_console();
                } else {
                    self.open_console();
                }
            }
            return true;
        }
        if !self.console_focused() {
            return false;
        }
        let c = &mut self.console;
        if c.state.input.line().is_composing() {
            if key.key == "escape" {
                let _ = c.state.input.edit().cancel_composition();
            }
            return true;
        }
        if let Some(shortcut) = key.console_shortcut() {
            c.revision = c.revision.wrapping_add(1);
            match shortcut {
                ConsoleShortcut::Clear => c.clear(),
                ConsoleShortcut::Previous => {
                    c.state.history_prev();
                }
                ConsoleShortcut::Next => {
                    c.state.history_next();
                }
            }
            return true;
        }
        if key.accel() && !key.alt && key.key == "v" {
            if let Some(target) = self.console_target() {
                tx.read_clipboard(move |s: &mut Browser, content, _| {
                    if s.console_target() == Some(target) && !content.text().is_empty() {
                        s.console.state.input.insert(content.text());
                        s.console.edited();
                    }
                });
            }
            return true;
        }
        match c.state.input.handle_typed_key(key, &mut Clipboard(tx)) {
            AddressKeyOutcome::Handled => c.edited(),
            AddressKeyOutcome::Submit(text) => {
                c.state.input.clear();
                c.edited();
                self.submit_console(&text);
                self.console.wake_for_deadline(tx);
            }
            AddressKeyOutcome::Cancel => {
                c.state.input.clear();
                c.edited();
                self.focus_page();
            }
            // 保留浏览器快捷键，普通未映射键不交给网页。
            AddressKeyOutcome::Propagate => {
                return self.model().desk_shortcut(key).is_none()
                    && key.window_shortcut(self.fullscreen).is_none()
                    && key.global_shortcut().is_none();
            }
        }
        true
    }

    pub(super) fn console_ime(&mut self, e: &Ime) -> bool {
        if !self.console_focused() {
            return false;
        }
        let c = &mut self.console;
        if line::compose(c.state.input.edit(), e) == LineUpdate::Changed {
            c.edited();
        } else {
            c.revision = c.revision.wrapping_add(1);
        }
        true
    }

    pub(super) fn console_line(&self) -> Option<&LineEditor> {
        self.console_focused()
            .then(|| self.console.state.input.line())
    }

    pub(super) fn select_console(&mut self, index: usize, extend: bool, clicks: usize) {
        let c = &mut self.console;
        c.state.input.edit().select_at(index, extend, clicks);
        c.revision = c.revision.wrapping_add(1);
    }

    pub(super) fn submit_console(&mut self, raw: &str) {
        let line = raw.trim();
        if line.is_empty() || self.is_little() || !self.window_active || self.tabs.is_empty() {
            return;
        }
        let profile = self.workspace.current().profile;
        let Some(log) = self.console.log_for(profile).cloned() else {
            return;
        };
        if self.current().meta.profile != profile {
            return;
        }
        self.console.state.push_history(line);
        if line.eq_ignore_ascii_case(":clear") {
            self.console.clear();
            return;
        }
        let tab_id = self.current().session.id();
        let tab_url = self.current().session.url().to_owned();
        if let Some(cmd) = line.strip_prefix(':') {
            log.emit_repl(Verdict::Info, "repl_in", tab_id, &tab_url, line);
            self.run_console_command(cmd.trim(), &log, tab_id, &tab_url);
        } else {
            log.emit_repl(
                Verdict::Info,
                "repl_in",
                tab_id,
                &tab_url,
                &format!("> {line}"),
            );
            let pending = PendingEval {
                tab_id,
                url: tab_url,
                eval: self.current().session.eval_console(line.to_owned(), None),
            };
            self.console.pending.push(pending);
        }
        self.console.snapshot();
    }

    fn run_console_command(&mut self, cmd: &str, log: &LocalConsole, tab_id: u64, tab_url: &str) {
        let out = |msg: &str| log.emit_repl(Verdict::Info, "repl_out", tab_id, tab_url, msg);
        let (head, arg) = match cmd.split_once(char::is_whitespace) {
            Some((h, rest)) => (h.to_ascii_lowercase(), rest.trim()),
            None => (cmd.to_ascii_lowercase(), ""),
        };
        match head.as_str() {
            "" | "help" => out(
                ":dock <left|bottom|top|right> · :dom · :net · :perf · :storage · :cache · :files · :ext · :mem · :tabs · :find <text> · :compact · :clear-cache · :clear",
            ),
            "dock" => {
                if let Some(dock) = ConsoleDock::parse(arg) {
                    self.set_console_dock(dock);
                    out(&format!("Docked console to {}.", dock.label()));
                } else {
                    out("Usage: :dock <left|bottom|top|right>");
                }
            }
            "find" => {
                self.console.state.search_query = arg.to_owned();
                self.console.follow();
                if arg.is_empty() {
                    out("Cleared log search filter.");
                } else {
                    out(&format!("Filtering Console logs by \"{arg}\"."));
                }
            }
            "dom" | "elements" | "net" | "network" | "storage" | "cache" | "files" => {
                self.switch_tab_from_command(&head, log, tab_id, tab_url);
            }
            "perf" | "performance" => self.select_console_tab(ConsoleTab::Performance),
            "mem" => self.emit_memory_summary(log, tab_id, tab_url),
            "tabs" => self.emit_tabs_summary(log, tab_id, tab_url),
            "ext" => self.emit_extension_summary(log, tab_id, tab_url),
            "compact" => {
                self.compact_console_extensions();
                out("Triggered GC compaction for enabled extension workers.");
            }
            "clear-cache" => {
                self.clear_console_data(ClearData::Cache);
                out("Clearing HTTP and JS code cache in background...");
            }
            _ => log.emit_repl(
                Verdict::Page,
                "repl_err",
                tab_id,
                tab_url,
                "Unknown local command. Try :help.",
            ),
        }
    }

    fn switch_tab_from_command(
        &mut self,
        head: &str,
        log: &LocalConsole,
        tab_id: u64,
        tab_url: &str,
    ) {
        let out = |msg: &str| log.emit_repl(Verdict::Info, "repl_out", tab_id, tab_url, msg);
        match head {
            "dom" | "elements" => {
                self.select_console_tab(ConsoleTab::Elements);
                out(&format!(
                    "Elements · {} DOM nodes captured",
                    self.console.dom_nodes().len()
                ));
            }
            "net" | "network" => {
                self.select_console_tab(ConsoleTab::Network);
                let rows = self.console.network_rows();
                let total: u64 = rows.iter().map(|r| r.transfer_bytes).sum();
                out(&format!(
                    "Network · {} requests · {} transferred",
                    rows.len(),
                    format_bytes(total)
                ));
            }
            "storage" => {
                self.select_console_tab(ConsoleTab::Storage);
                let st = &self.console.storage;
                out(&format!(
                    "Storage ({}) · cookies={} localStorage={} sessionStorage={} extensions={}",
                    st.origin,
                    st.cookies.len(),
                    st.local_storage.len(),
                    st.session_storage.len(),
                    st.extensions.len()
                ));
            }
            "cache" => {
                self.select_console_tab(ConsoleTab::Cache);
                let ca = &self.console.cache;
                out(&format!(
                    "Cache · HTTP {} ({} files) · JS code {} ({} files) · Extensions {}",
                    format_bytes(ca.http_disk_bytes),
                    ca.http_disk_files,
                    format_bytes(ca.code_cache_bytes),
                    ca.code_cache_files,
                    ca.extensions.len()
                ));
            }
            "files" => {
                self.select_console_tab(ConsoleTab::Files);
                let fi = &self.console.files;
                out(&format!(
                    "Files · page assets={} · extension files={} · data paths={}",
                    fi.page_resources.len(),
                    fi.extension_files.len(),
                    fi.browser_paths.len()
                ));
            }
            _ => {}
        }
    }

    fn emit_memory_summary(&self, log: &LocalConsole, tab_id: u64, tab_url: &str) {
        let proc_mb = diag::process_private_mb().or_else(|| {
            verve_extensions::sandbox::os::current_process_memory_bytes()
                .filter(|&b| b > 0)
                .map(|b| b as f64 / (1024.0 * 1024.0))
        });
        let proc_mem = proc_mb.map_or_else(
            || "Process RAM unavailable".to_owned(),
            |mb| format!("Process private RAM {mb:.1} MB"),
        );
        let ext_bytes: u64 = self
            .cookies
            .extensions()
            .manager()
            .memory_snapshots()
            .iter()
            .map(|s| s.total_bytes)
            .sum();
        log.emit_repl(
            Verdict::Info,
            "repl_out",
            tab_id,
            tab_url,
            &format!("{proc_mem} · Extensions {}", format_bytes(ext_bytes)),
        );
    }

    fn emit_tabs_summary(&self, log: &LocalConsole, tab_id: u64, tab_url: &str) {
        let scope = self.model();
        for (i, tab) in self
            .tabs
            .iter()
            .enumerate()
            .filter(|(i, _)| scope.tab_in_scope(*i))
        {
            let mark = if i == self.active { "*" } else { "" };
            let url = tab.session.url();
            log.emit_repl(
                Verdict::Info,
                "repl_out",
                tab_id,
                tab_url,
                &format!(
                    "{mark}tab={} {}",
                    tab.session.id(),
                    &url[..url.floor_char_boundary(512)]
                ),
            );
        }
    }

    fn emit_extension_summary(&self, log: &LocalConsole, tab_id: u64, tab_url: &str) {
        let mgr = self.cookies.extensions().manager();
        let list = mgr.list();
        if list.is_empty() {
            log.emit_repl(
                Verdict::Info,
                "repl_out",
                tab_id,
                tab_url,
                "No Chrome extensions loaded.",
            );
            return;
        }
        for ext in list {
            let state = if !ext.enabled {
                "disabled"
            } else if ext.worker_suspended {
                "idle"
            } else {
                "active"
            };
            log.emit_repl(
                Verdict::Info,
                "repl_out",
                tab_id,
                tab_url,
                &format!(
                    "{} v{} (MV{}) · {} / {} · {}",
                    ext.name,
                    ext.version,
                    ext.manifest_version as u32,
                    format_bytes(ext.memory_bytes),
                    format_bytes(ext.memory_limit_bytes),
                    state
                ),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use verve_browser::shell::console::{PANEL_HEIGHT, PANEL_HEIGHT_EXPANDED};

    #[test]
    fn uncollected_console_replies_do_not_survive_clear_close_or_profile_switch() {
        let mut browser = Browser::new(None, false, None).expect("browser");
        browser.open(verve_browser::url_bar::START_URL.into(), true);
        browser.open_console();
        browser.submit_console("1");
        let pending = &browser.console.pending[0];
        assert_eq!(pending.tab_id, browser.current().session.id());
        assert_eq!(pending.url, browser.current().session.url());
        browser.submit_console(":clear");
        assert!(browser.console.pending.is_empty());

        browser.submit_console("2");
        assert_eq!(browser.console.pending.len(), 1);
        browser.close_console();
        assert!(browser.console.pending.is_empty());
        browser.open_console();
        browser.submit_console("3");
        assert_eq!(browser.console.pending.len(), 1);
        let profile = browser.workspace.current().profile;
        browser.console.switch_profile(profile.wrapping_add(1));
        browser.console.switch_profile(profile);
        assert!(browser.console.pending.is_empty());
        assert!(browser.console.log.is_none());
    }

    #[test]
    fn switching_profiles_forgets_drafts_history_and_pending_paste_even_when_returning() {
        let mut console = Console::default();
        console.switch_profile(3);
        console.state.open = true;
        console.state.input.set_raw("draft");
        console.state.push_history("previous");
        let _ = console.state.input.edit().mark_utf16(None, "预编辑", None);
        console.focused = true;
        let ticket = console.revision;
        console.switch_profile(3);
        assert_eq!(console.state.input.text(), "draft预编辑");
        console.switch_profile(8);
        assert!(console.state.open);
        assert!(!console.focused);
        assert!(console.state.input.text().is_empty());
        assert!(!console.state.history_prev());
        console.switch_profile(3);
        assert_ne!(console.revision, ticket);
        assert!(!console.state.history_prev());
    }

    #[test]
    fn console_reserves_space_only_in_normal_window() {
        let mut console = Console::default();
        assert_eq!(console.height(800., false, false), 0.);
        console.state.open = true;
        assert_eq!(console.height(800., false, true), 0.);
        assert_eq!(console.height(800., true, false), 0.);
        assert_eq!(console.height(800., false, false), PANEL_HEIGHT);
        assert_eq!(console.height(400., false, false), 180.);
        console.state.expanded = true;
        assert_eq!(console.height(800., false, false), PANEL_HEIGHT_EXPANDED);
        console.state.open = false;
    }
}

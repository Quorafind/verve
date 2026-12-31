//! 仅用于当前普通窗口的底部本机控制台。输入只交给用户选中的活动页。

use rune::{El, Ime, Tx};
use std::sync::Arc;
use std::time::Instant;
use verve_browser::{
    address_bar::AddressKeyOutcome,
    diag::{self, DiagEntry, LocalConsole, Verdict},
    page_guest::ConsoleEval,
    shell::{
        console::{ConsoleState, PANEL_HEIGHT},
        keys::{ConsoleShortcut, KeyInput},
        line::{LineEditor, LineUpdate},
    },
};

use super::{browser::Browser, events::Clipboard, line};

mod view;
pub(super) fn panel(s: &Browser) -> Option<El> {
    let height = s.console_height();
    (height > 0.).then(|| view::panel(s, height))
}

// 与本地日志同寿命。收件时即使活动页已改变，结果仍属于提交时的页面。
struct PendingEval {
    tab_id: u64,
    url: String,
    eval: ConsoleEval,
}

#[derive(Default)]
pub(super) struct Console {
    profile: Option<u64>,
    log: Option<Arc<LocalConsole>>,
    pending: Vec<PendingEval>,
    state: ConsoleState,
    focused: bool,
    revision: u64,
    entries: Vec<DiagEntry>,
    browser_count: usize,
    page_count: usize,
    // 相对最新日志的偏移行数。
    offset: usize,
    wheel: f32,
}

impl Console {
    pub(super) fn log_for(&self, profile: u64) -> Option<&Arc<LocalConsole>> {
        self.log.as_ref().filter(|_| self.profile == Some(profile))
    }

    fn switch_profile(&mut self, profile: u64) {
        if self.profile == Some(profile) {
            return;
        }
        // 不复用旧环，也不把修订号归零。A → B → A 后，A 的旧粘贴回调仍然失效。
        let open = self.state.open;
        *self = Self {
            profile: Some(profile),
            revision: self.revision.wrapping_add(1),
            ..Self::default()
        };
        self.state.open = open;
    }

    fn height(&self, window_height: f32, little: bool, fullscreen: bool) -> f32 {
        if !self.state.open || fullscreen || little {
            return 0.;
        }
        (window_height * 0.45).min(PANEL_HEIGHT)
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

    fn follow(&mut self) {
        self.offset = 0;
        self.wheel = 0.;
    }

    fn clear(&mut self) {
        self.pending.clear();
        if let Some(log) = &self.log {
            log.clear();
        }
        self.snapshot();
    }

    fn wake_for_deadline(&self, tx: &mut Tx) {
        if let Some(due) = self.pending.iter().map(|p| p.eval.deadline()).min() {
            tx.wake_after(due.saturating_duration_since(Instant::now()));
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
    }

    pub(super) fn console_height(&self) -> f32 {
        if self.console.profile != Some(self.workspace.current().profile) {
            return 0.;
        }
        self.console
            .height(self.window_size.1, self.is_little(), self.fullscreen)
    }

    pub(super) fn console_focused(&self) -> bool {
        self.console.focused && self.console_height() > 0.
    }

    pub(super) fn blur_console(&mut self) {
        self.console.focused = false;
        let _ = self.console.state.input.edit().cancel_composition();
        self.console.revision = self.console.revision.wrapping_add(1);
    }

    fn focus_console(&mut self) {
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

    fn close_console(&mut self) {
        self.console.state.open = false;
        self.console.pending.clear();
        self.console.entries.clear();
        self.console.log = None;
        self.focus_page();
    }

    pub(super) fn poll_console(&mut self, tx: &mut Tx) -> bool {
        if self.fullscreen && self.console.focused {
            self.blur_console();
            self.sync_focus();
        }
        self.console.receive(self.workspace.current().profile, tx);
        if self.console_height() > 0.
            && self
                .console
                .log
                .as_ref()
                .is_some_and(|log| self.console.state.last_seq != log.latest_seq())
        {
            self.console.snapshot();
            return true;
        }
        false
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

    fn submit_console(&mut self, raw: &str) {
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
        let session = &self.current().session;
        let emit =
            |v, kind: &str, msg: &str| log.emit_repl(v, kind, session.id(), session.url(), msg);
        let output = |msg: &str| emit(Verdict::Info, "repl_out", msg);
        if let Some(cmd) = line.strip_prefix(':') {
            emit(Verdict::Info, "repl_in", line);
            match cmd.trim().to_ascii_lowercase().as_str() {
                "" | "help" => output(":tabs · :mem · :clear · :help"),
                "mem" => output(&diag::process_private_mb().map_or_else(
                    || "Process memory unavailable".to_owned(),
                    |mb| format!("Private memory {mb:.1} MB"),
                )),
                "tabs" => {
                    let scope = self.model();
                    for (i, tab) in self
                        .tabs
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| scope.tab_in_scope(*i))
                    {
                        let mark = if i == self.active { "*" } else { "" };
                        let url = tab.session.url();
                        output(&format!(
                            "{mark}tab={} {}",
                            tab.session.id(),
                            &url[..url.floor_char_boundary(512)]
                        ));
                    }
                }
                _ => emit(
                    Verdict::Page,
                    "repl_err",
                    "Unknown local command. Try :help.",
                ),
            }
        } else {
            emit(Verdict::Info, "repl_in", &format!("> {line}"));
            let pending = PendingEval {
                tab_id: session.id(),
                url: session.url().to_owned(),
                eval: session.eval_console(line.to_owned(), None),
            };
            self.console.pending.push(pending);
        }
        self.console.snapshot();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        console.state.open = false;
    }
}

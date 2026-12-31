//! 将命令与快捷键模型给出的动作转给当前窗口，异步历史查询保留独立的请求编号。

mod results;

use gpui::{Context, KeyDownEvent, Window};

use super::BrowserWindow;
use crate::page_guest::Opening;
use crate::shell::commands::{BrowserShortcut, CommandEvent, FEEDBACK_COPIED};
use crate::shell::journal::CopyKind;
use crate::shell::palette::PaletteEvent;
use crate::ui::theme::BrowserTheme;
use crate::url_bar::START_URL;
use crate::workspace::Tier;
use crate::zoom::{Step, notice};

pub(super) use crate::shell::commands::{Action, CommandBar, Mode, Name};

impl BrowserWindow {
    pub(super) fn interaction_blocked(&self) -> bool {
        self.switcher.state.is_open() || self.basic_interaction_blocked()
    }

    pub(super) fn basic_interaction_blocked(&self) -> bool {
        self.component_overlay_open()
            || self.dialogs.is_open()
            || self.page_menu.is_some()
            || self.sidebar_menu.is_some()
            || self.palette_open()
            || self.boosts_open()
            || self.snapshot_open()
            || self.dragging_resize()
    }

    pub(super) fn palette_open(&self) -> bool {
        self.commands.mode().is_some()
    }

    pub(super) fn history_open(&self) -> Option<bool> {
        if let Some(Mode::History(snapshots)) = self.commands.mode() {
            Some(snapshots)
        } else {
            None
        }
    }

    pub(super) fn command_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.prompt(Mode::Search, window, cx);
    }

    pub(super) fn prompt(&mut self, mode: Mode, window: &mut Window, cx: &mut Context<Self>) {
        if self.dom_fullscreen {
            self.exit_active_fullscreen(window, cx);
        }
        self.commands.open(mode);
        let space = self.workspace.current();
        let initial = match mode {
            Mode::Name(Name::Pinned(id)) => self.pin_name(id),
            _ => mode.initial(&self.workspace).to_owned(),
        };
        let theme = BrowserTheme::new(self.dark).tinted(space.color, self.dark);
        self.palette
            .update(cx, |p, cx| p.open(mode.hint(), &initial, theme, window, cx));
        self.refresh_choices(mode, &initial, cx);
        cx.notify();
    }

    fn refresh_choices(&mut self, mode: Mode, query: &str, cx: &mut Context<Self>) {
        if let Mode::History(snapshots) = mode {
            self.search_history(query, snapshots, cx);
            return;
        }
        let (rows, actions) = self.results(mode, query);
        self.commands.set_choices(actions);
        self.palette.update(cx, |p, cx| p.set_rows(rows, cx));
    }

    pub(super) fn close_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.commands = CommandBar::default();
        self.focus_active_page(window, cx);
        cx.notify();
    }

    pub(super) fn on_palette(
        &mut self,
        event: &PaletteEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.commands.on_event(event) {
            Some(CommandEvent::Cancel) => self.close_palette(window, cx),
            Some(CommandEvent::Refresh(mode, query)) => self.refresh_choices(mode, query, cx),
            Some(CommandEvent::Visit(index)) => self.choose_visit(index, window, cx),
            Some(CommandEvent::Execute(action, query)) => {
                if !matches!(action, Action::Mode(_)) {
                    self.close_palette(window, cx);
                }
                self.run_action(action, query, window, cx);
            }
            None => {}
        }
    }

    fn save_name(&mut self, target: Name, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Name::Pinned(id) = target {
            let name = crate::workspace::clean_name(name);
            if !name.is_empty() {
                self.set_pin_name(id, Some(name), cx);
            }
            return;
        }
        if let Some(action) = target.apply(&mut self.workspace, name) {
            self.run_action(action, "", window, cx);
        }
        self.persist_workspace();
        cx.notify();
    }

    fn set_reduce_motion(&mut self, reduce: bool, cx: &mut Context<Self>) {
        self.workspace.reduce_motion = reduce;
        for tab in &self.tabs {
            tab.session.borrow_mut().set_motion_on_next_load(reduce);
        }
        self.persist_workspace();
        self.toast(
            "Motion preference changed. Reload when ready to apply it.",
            cx,
        );
    }

    fn open_new_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.peek_parent().is_some() {
            return;
        }
        self.exit_active_fullscreen(window, cx);
        if !self.tab_scope().can_add_pane() {
            self.toast("Up to four pages fit in one split view.", cx);
            return;
        }
        let host = self.tabs[self.active].id;
        let tab = self.fresh_tab(START_URL.to_owned(), Tier::Today);
        let id = tab.id;
        self.push_tab(tab, false, Opening::default(), true, window, cx);
        self.split_with(host, id, false, window, cx);
        self.focus_address_bar(window, cx);
    }

    pub(super) fn run_action(
        &mut self,
        action: Action,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            Action::Go => self.open_tab_from(
                self.workspace.search_engine.normalize(text),
                true,
                Opening::direct(true),
                window,
                cx,
            ),
            Action::Mode(mode) => self.prompt(mode, window, cx),
            Action::Name(target) => self.save_name(target, text, window, cx),
            Action::Space(id) => self.switch_space(id, window, cx),
            Action::Profile(id) => self.switch_profile(id, window, cx),
            Action::Color(color) => {
                self.workspace.current_mut().color = color;
                self.sync_visibility(window, cx);
                self.persist_workspace();
                cx.notify();
            }
            Action::Tab(id) => self.jump_to_tab(id, window, cx),
            Action::Tier(id, tier) => self.change_tier(id, tier, cx),
            Action::MoveFolder(id, parent) => {
                if self.workspace.current_mut().move_folder(id, parent) {
                    self.reveal_tab = true;
                    self.persist_workspace();
                    cx.notify();
                }
            }
            Action::BackToPin(id) => self.return_to_pin(id, window, cx),
            Action::ReplacePin(id) => self.replace_pin(id, cx),
            Action::ResetTabName(id) => self.set_pin_name(id, None, cx),
            Action::Favorite(id) => self.favorite_tab(id, cx),
            Action::Launch(id) => self.select_favorite(id, window, cx),
            Action::Split(id) => self.split_with(self.tabs[self.active].id, id, false, window, cx),
            Action::NewPane => self.open_new_pane(window, cx),
            Action::DetachPane(id) => self.take_out_pane(id, window, cx),
            Action::StopSplit => self.end_split(window, cx),
            Action::Balance => self.balance_panes(window, cx),
            Action::Close(id) => {
                if let Some(i) = self.tab_index(id) {
                    self.close_tab(i, window, cx);
                }
            }
            Action::Freeze(id) => self.toggle_tab_freeze(id, cx),
            Action::Restore(id) => self.restore_archived(id, window, cx),
            Action::Expiry(expiry) => {
                self.workspace.archive_after = expiry;
                self.archive_check = None;
                self.check_archive(window, cx);
                self.persist_workspace();
                cx.notify();
            }
            Action::Sidebar => self.toggle_sidebar(window, cx),
            Action::Little => self.open_little(START_URL.into(), window, cx),
            Action::Boosts => self.open_boosts(window, cx),
            Action::Save => {
                if let Err(e) = self.save_snapshot(cx) {
                    self.toast(e, cx);
                }
            }
            Action::Elements => self.copy_page(CopyKind::Elements, cx),
            Action::CopyUrl => self.copy_active_url(cx),
            Action::CopyFeedbackReport => self.copy_feedback_report(cx),
            Action::Find => self.open_find(window, cx),
            Action::FindNext(forward) => self.find_next(forward, window, cx),
            Action::Zoom(step) => self.zoom_page(self.active, step, cx),
            Action::Settings(section) => self.open_settings(section, window, cx),
            Action::ShowExperiment(flag) => self.show_experiment(flag, window, cx),
            Action::ReduceMotion(reduce) => self.set_reduce_motion(reduce, cx),
            Action::Back => self.go_back(window, cx),
            Action::Forward => self.go_forward(window, cx),
            Action::Reload => self.reload_or_stop(window, cx),
            Action::Keep => self.keep_peek(window, cx),
            Action::Download(action) => self.run_download(action, window, cx),
        }
    }

    fn balance_panes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.workspace.current_mut().split.balance();
        self.sync_active_viewport(window, cx);
        self.persist_workspace();
        cx.notify();
    }

    fn toggle_tab_freeze(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(i) = self.tab_index(id)
            && self.tabs[i].session.borrow_mut().toggle_background_freeze()
        {
            cx.notify();
        }
    }

    fn copy_feedback_report(&mut self, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get(self.active) {
            let report = tab.session.borrow().feedback_report();
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(report));
            self.toast(FEEDBACK_COPIED, cx);
        }
    }

    /// 缩放第 `index` 个标签所在的网站，并让打开同一网站的其他可见标签跟上。
    pub(super) fn zoom_page(&mut self, index: usize, step: Step, cx: &mut Context<Self>) {
        let stepped = self.tabs[index].session.borrow_mut().step_zoom(step);
        for tab in &self.tabs {
            tab.session.borrow_mut().sync_zoom();
        }
        self.toast(notice(stepped), cx);
    }

    fn jump_to_tab(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.tab_index(id) else {
            return;
        };
        if !self.tab_in_scope(index) {
            self.switch_space(self.tabs[index].space, window, cx);
        }
        // 空间切换可能调整收藏和预览标签，需要重新定位。
        if let Some(index) = self.tab_index(id) {
            self.select_tab(index, window, cx);
        }
    }

    fn copy_active_url(&mut self, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        let url = crate::shell::navigation::copy_url(tab.session.borrow().url());
        let Some(url) = url else {
            self.toast("This address can't be copied.", cx);
            return;
        };
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(url));
        self.toast("URL copied", cx);
    }

    /// 在网页输入之前处理浏览器保留键，避免网页吞掉 Ctrl/Cmd+T。
    pub(super) fn capture_desk_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.little.is_some() {
            return false;
        }
        let shortcut = self.tab_scope().desk_shortcut(event.into());
        self.apply_shortcut(shortcut, window, cx)
    }

    pub(super) fn apply_shortcut(
        &mut self,
        shortcut: Option<BrowserShortcut>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        use BrowserShortcut::*;
        let Some(shortcut) = shortcut else {
            return false;
        };
        match shortcut {
            Command(action) => self.run_action(action, "", window, cx),
            DismissPeek => self.dismiss_peek(window, cx),
            KeepAndFocusAddress => {
                self.keep_peek(window, cx);
                self.focus_address_bar(window, cx);
            }
            FocusAddress => self.focus_address_bar(window, cx),
            ExitPageFullscreen => {
                self.exit_active_fullscreen(window, cx);
                cx.notify();
            }
            ToggleWindowFullscreen => {
                window.toggle_fullscreen();
                cx.notify();
            }
            StopLoading => {
                if let Some(tab) = self.tabs.get(self.active) {
                    let mut session = tab.session.borrow_mut();
                    if session.is_loading() {
                        session.stop();
                        cx.notify();
                    }
                }
                return false;
            }
            Consume => {}
        }
        cx.stop_propagation();
        true
    }
}

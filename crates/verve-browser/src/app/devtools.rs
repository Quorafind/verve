//! Embedded `Ctrl+Shift+I` / `F12` DevTools Console integration for [`BrowserWindow`].

#[cfg(feature = "devtools")]
mod enabled {
    use std::sync::atomic::{AtomicU64, Ordering};

    use gpui::{Context, KeyDownEvent, Window};

    use super::super::BrowserWindow;
    use crate::address_bar::AddressKeyOutcome;
    use crate::devtools::{ConsoleFilter, DevToolsActions, PANEL_HEIGHT, Prompt, render_panel};
    use crate::diag::Verdict;
    use crate::shell::keys::{ConsoleShortcut, KeyInput};
    use crate::shell::line::{LineEditor, LineUpdate};
    use crate::ui::line_input::LineHost;

    const HELP_TEXT: &str = "JS expressions evaluate in the active tab. Browser CLI commands: \
:tabs, :mem, :open <url>, :open-bg <url>, :select <idx>, :nav <url>, :close [idx], \
:reload, :back, :forward, :discard [idx], :devtools [on|off], :clear, :quit";

    // 诊断环由所有窗口共享，清空后忽略先前提交的表达式回显。
    static CLEAR_EPOCH: AtomicU64 = AtomicU64::new(0);

    fn emit_cli_reply(tab_id: u64, tab_url: &str, reply: &str) {
        for line in reply.lines() {
            let verdict = if line.starts_with("ERR ") {
                Verdict::Page
            } else {
                Verdict::Info
            };
            crate::diag::emit_repl(verdict, "repl_out", tab_id, tab_url, line);
        }
    }

    impl LineHost<Prompt> for BrowserWindow {
        fn line(&self, _: Prompt) -> &LineEditor {
            self.devtools.state.input.line()
        }

        fn edit_line(&mut self, _: Prompt) -> &mut LineEditor {
            self.devtools.state.input.edit()
        }

        fn line_updated(
            &mut self,
            _: Prompt,
            update: LineUpdate,
            _: &mut Window,
            cx: &mut Context<Self>,
        ) {
            if update == LineUpdate::Changed {
                self.devtools.state.reset_history_cursor();
            }
            cx.notify();
        }
    }

    impl BrowserWindow {
        /// Intercepts `Ctrl+Shift+I` / `Cmd+Shift+I` / `F12` in capture phase so web pages cannot
        /// swallow the DevTools toggle shortcut.
        pub(in crate::app) fn capture_devtools_key(
            &mut self,
            event: &KeyDownEvent,
            window: &mut Window,
            cx: &mut Context<Self>,
        ) -> bool {
            if KeyInput::from(event).toggles_devtools() {
                self.toggle_devtools(window, cx);
                cx.stop_propagation();
                true
            } else {
                false
            }
        }

        /// Opens, closes, or toggles (`None`) the embedded DevTools console panel.
        pub(in crate::app) fn set_devtools_open(
            &mut self,
            target: Option<bool>,
            window: &mut Window,
            cx: &mut Context<Self>,
        ) -> bool {
            let want = target.unwrap_or(!self.devtools.state.open);
            if want != self.devtools.state.open {
                self.toggle_devtools(window, cx);
            }
            self.devtools.state.open
        }

        /// Toggles the bottom-docked DevTools console panel (`Ctrl+Shift+I` / `F12`).
        pub(in crate::app) fn toggle_devtools(
            &mut self,
            window: &mut Window,
            cx: &mut Context<Self>,
        ) {
            let opening = !self.devtools.state.open;
            self.devtools.state.open = opening;
            if opening {
                crate::diag::enable_in_memory(self.wake_tx.clone());
                for tab in &self.tabs {
                    tab.session.borrow().ensure_diag_attached();
                }
                self.devtools.state.last_seq = crate::diag::latest_seq();
                self.devtools.scroll.scroll_to_bottom();
                window.focus(&self.devtools.focus, cx);
            } else {
                crate::diag::set_ui_wake(None);
                self.focus_active_page(window, cx);
            }
            self.sync_active_viewport(window, cx);
            cx.notify();
        }

        /// Returns the height currently reserved at the bottom of the window for the DevTools panel.
        pub(in crate::app) fn devtools_reserved_height(&self) -> f32 {
            if self.devtools.state.open && !self.dom_fullscreen {
                PANEL_HEIGHT
            } else {
                0.
            }
        }

        /// Polls whether new diagnostic/console entries arrived while the panel is open.
        pub(in crate::app) fn pump_devtools(&mut self) -> bool {
            if !self.devtools.state.open {
                return false;
            }
            let seq = crate::diag::latest_seq();
            if seq != self.devtools.state.last_seq {
                self.devtools.state.last_seq = seq;
                self.devtools.scroll.scroll_to_bottom();
                true
            } else {
                false
            }
        }

        /// Renders the bottom DevTools console panel when open and not in DOM fullscreen.
        pub(in crate::app) fn render_devtools(
            &self,
            window: &Window,
            cx: &mut Context<Self>,
        ) -> Option<gpui::AnyElement> {
            if !self.devtools.state.open || self.dom_fullscreen {
                return None;
            }
            let (_seq, browser_count, page_count, entries) = crate::diag::snapshot();
            Some(render_panel(
                &self.devtools,
                &entries,
                browser_count,
                page_count,
                DevToolsActions {
                    on_filter: Box::new(|this: &mut Self, filter, _, cx| {
                        this.set_devtools_filter(filter, cx);
                    }),
                    on_clear: Box::new(|this: &mut Self, _, cx| {
                        this.clear_devtools(cx);
                    }),
                    on_quick_cmd: Box::new(|this: &mut Self, cmd, window, cx| {
                        this.submit_devtools_input(cmd.to_owned(), window, cx);
                    }),
                    on_close: Box::new(|this: &mut Self, window, cx| {
                        if this.devtools.state.open {
                            this.toggle_devtools(window, cx);
                        }
                    }),
                    on_focus_input: Box::new(|this: &mut Self, window, cx| {
                        window.focus(&this.devtools.focus, cx);
                        cx.notify();
                    }),
                    on_key: Box::new(|this: &mut Self, event, window, cx| {
                        this.on_devtools_key(event, window, cx);
                    }),
                },
                window,
                cx,
            ))
        }

        fn set_devtools_filter(&mut self, filter: ConsoleFilter, cx: &mut Context<Self>) {
            self.devtools.state.filter = filter;
            self.devtools.scroll.scroll_to_bottom();
            cx.notify();
        }

        fn clear_devtools(&mut self, cx: &mut Context<Self>) {
            CLEAR_EPOCH.fetch_add(1, Ordering::Relaxed);
            crate::diag::clear_ring();
            self.devtools.state.last_seq = crate::diag::latest_seq();
            cx.notify();
        }

        fn on_devtools_key(
            &mut self,
            event: &KeyDownEvent,
            window: &mut Window,
            cx: &mut Context<Self>,
        ) {
            let input = KeyInput::from(event);
            if let Some(shortcut) = input.console_shortcut() {
                cx.stop_propagation();
                let changed = match shortcut {
                    ConsoleShortcut::Clear => return self.clear_devtools(cx),
                    ConsoleShortcut::Previous => self.devtools.state.history_prev(),
                    ConsoleShortcut::Next => self.devtools.state.history_next(),
                };
                if changed {
                    cx.notify();
                }
                return;
            }
            match self.devtools.state.input.handle_key(input, cx) {
                AddressKeyOutcome::Handled => {
                    self.devtools.state.reset_history_cursor();
                    cx.stop_propagation();
                    cx.notify();
                }
                AddressKeyOutcome::Submit(text) => {
                    self.devtools.state.input.clear();
                    cx.stop_propagation();
                    self.submit_devtools_input(text, window, cx);
                }
                AddressKeyOutcome::Cancel => {
                    self.devtools.state.input.clear();
                    self.focus_active_page(window, cx);
                    cx.stop_propagation();
                    cx.notify();
                }
                AddressKeyOutcome::Propagate => {}
            }
        }

        pub(in crate::app) fn submit_devtools_input(
            &mut self,
            raw: String,
            window: &mut Window,
            cx: &mut Context<Self>,
        ) {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return;
            }
            self.devtools.state.push_history(trimmed);
            let (tab_id, tab_url) = self.active_tab_identity();
            if let Some(cmd_text) = trimmed.strip_prefix(':') {
                self.run_devtools_cli(cmd_text.trim(), tab_id, &tab_url, window, cx);
            } else {
                crate::diag::emit_repl(
                    Verdict::Info,
                    "repl_in",
                    tab_id,
                    &tab_url,
                    &format!("> {trimmed}"),
                );
                self.eval_devtools(trimmed.to_owned(), tab_id, tab_url, false, cx);
            }
            self.devtools.state.last_seq = crate::diag::latest_seq();
            self.devtools.scroll.scroll_to_bottom();
            cx.notify();
        }

        fn eval_devtools(
            &self,
            script: String,
            tab_id: u64,
            tab_url: String,
            cli: bool,
            cx: &mut Context<Self>,
        ) {
            let epoch = CLEAR_EPOCH.load(Ordering::Relaxed);
            let generation = self
                .tabs
                .get(self.active)
                .map(|tab| tab.session.borrow().generation());
            let response = self.console_eval_reply(script, None, cx);
            cx.spawn(async move |this, cx| {
                let reply = response.await;
                let _ = this.update(cx, |browser, cx| {
                    if CLEAR_EPOCH.load(Ordering::Relaxed) != epoch {
                        return;
                    }
                    // 切换标签保留原归属，原文档已关闭或替换则丢弃回显。
                    if let Some(generation) = generation
                        && !browser.tabs.iter().any(|tab| {
                            let session = tab.session.borrow();
                            session.id() == tab_id && session.generation() == generation
                        })
                    {
                        return;
                    }
                    if cli {
                        emit_cli_reply(tab_id, &tab_url, &reply);
                    } else {
                        let (verdict, kind, body) = match reply.strip_prefix("OK ") {
                            Some(ok) => (Verdict::Info, "repl_out", format!("<- {ok}")),
                            None => (Verdict::Page, "repl_err", reply),
                        };
                        crate::diag::emit_repl(verdict, kind, tab_id, &tab_url, &body);
                    }
                    if browser.pump_devtools() {
                        cx.notify();
                    }
                });
            })
            .detach();
        }

        fn run_devtools_cli(
            &mut self,
            cmd_text: &str,
            tab_id: u64,
            tab_url: &str,
            window: &mut Window,
            cx: &mut Context<Self>,
        ) {
            if cmd_text.eq_ignore_ascii_case("clear") {
                self.clear_devtools(cx);
                return;
            }
            crate::diag::emit_repl(
                Verdict::Info,
                "repl_in",
                tab_id,
                tab_url,
                &format!(":{cmd_text}"),
            );
            if cmd_text.is_empty() || cmd_text.eq_ignore_ascii_case("help") {
                crate::diag::emit_repl(Verdict::Info, "repl_out", tab_id, tab_url, HELP_TEXT);
                return;
            }
            match crate::ctl::parse_command(cmd_text) {
                Ok(crate::ctl::ControlCommand::Eval(script)) => {
                    self.eval_devtools(script, tab_id, tab_url.to_owned(), true, cx);
                }
                Ok(cmd) => {
                    let (reply, mutated) = self.exec_control_command(cmd, window, cx);
                    emit_cli_reply(tab_id, tab_url, &reply);
                    if mutated {
                        self.sync_window_meta(window);
                    }
                }
                Err(err) => {
                    crate::diag::emit_repl(
                        Verdict::Page,
                        "repl_err",
                        tab_id,
                        tab_url,
                        &format!("ERR {err}"),
                    );
                }
            }
        }

        fn active_tab_identity(&self) -> (u64, String) {
            self.tabs
                .get(self.active)
                .map(|t| {
                    let s = t.session.borrow();
                    (s.id(), s.url().to_owned())
                })
                .unwrap_or_else(|| (0, String::new()))
        }
    }
}

#[cfg(not(feature = "devtools"))]
mod disabled {
    use gpui::{Context, KeyDownEvent, Window};

    use super::super::BrowserWindow;

    impl BrowserWindow {
        #[inline(always)]
        pub(in crate::app) fn drain_control_requests(
            &mut self,
            _window: &mut Window,
            _cx: &mut Context<Self>,
        ) -> bool {
            false
        }

        #[inline(always)]
        pub(in crate::app) fn capture_devtools_key(
            &mut self,
            _event: &KeyDownEvent,
            _window: &mut Window,
            _cx: &mut Context<Self>,
        ) -> bool {
            false
        }

        #[inline(always)]
        pub(in crate::app) fn devtools_reserved_height(&self) -> f32 {
            0.
        }

        #[inline(always)]
        pub(in crate::app) fn pump_devtools(&mut self) -> bool {
            false
        }

        #[inline(always)]
        pub(in crate::app) fn render_devtools(
            &self,
            _window: &Window,
            _cx: &mut Context<Self>,
        ) -> Option<gpui::AnyElement> {
            None
        }
    }
}

impl super::BrowserWindow {
    pub(super) fn dump_ui_memory_if_enabled(&self, cx: &gpui::Context<Self>) {
        if !crate::page_guest::mem_dump_enabled() {
            return;
        }
        let pic = self
            .tabs
            .get(self.active)
            .map(|t| t.view.read(cx).memory())
            .unwrap_or_default();
        let txt = self.gpui_measurer.memory();
        let get = |list: &[(&str, u64)], key: &str| -> u64 {
            list.iter()
                .find_map(|(k, v)| (*k == key).then_some(*v))
                .unwrap_or(0)
        };
        let mb = |b: u64| b as f64 / (1024.0 * 1024.0);
        eprintln!(
            "[mem-ui] tabs={} pic_page={:.1}MB({}) pic_video={:.1}MB({}) pic_mask={:.1}MB({}) pic_vec={:.1}MB retired={:.1}MB txt_runs={:.1}MB txt_shaped={:.1}MB fonts={}/{}",
            self.tabs.len(),
            mb(get(&pic, "page_bytes")),
            get(&pic, "pages"),
            mb(get(&pic, "video_bytes")),
            get(&pic, "videos"),
            mb(get(&pic, "mask_bytes")),
            get(&pic, "masks"),
            mb(get(&pic, "vector_bytes")),
            mb(get(&pic, "retired_bytes")),
            mb(get(&txt, "run_bytes")),
            mb(get(&txt, "shaped_bytes")),
            get(&txt, "fonts"),
            get(&txt, "added_fonts"),
        );
        #[cfg(all(
            feature = "alloc-trace",
            any(target_os = "windows", target_os = "macos")
        ))]
        crate::alloc_trace::dump_summary();
    }
}

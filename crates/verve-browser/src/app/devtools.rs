//! Embedded `Ctrl+Shift+I` / `F12` DevTools Console integration for [`BrowserWindow`].

#[cfg(feature = "devtools")]
mod enabled {
    use gpui::{Context, KeyDownEvent, Window};

    use super::super::BrowserWindow;
    use crate::address_bar::{AddressKeyOutcome, handle_key};
    use crate::devtools::{ConsoleFilter, DevToolsActions, PANEL_HEIGHT, render_panel};
    use crate::diag::Verdict;

    const HELP_TEXT: &str = "JS expressions evaluate in the active tab. Browser CLI commands: \
:tabs, :mem, :open <url>, :open-bg <url>, :select <idx>, :nav <url>, :close [idx], \
:reload, :back, :forward, :discard [idx], :devtools [on|off], :clear, :quit";

    impl BrowserWindow {
        /// Intercepts `Ctrl+Shift+I` / `Cmd+Shift+I` / `F12` in capture phase so web pages cannot
        /// swallow the DevTools toggle shortcut.
        pub(in crate::app) fn capture_devtools_key(
            &mut self,
            event: &KeyDownEvent,
            window: &mut Window,
            cx: &mut Context<Self>,
        ) -> bool {
            let ks = &event.keystroke;
            let accel = ks.modifiers.control || ks.modifiers.platform;
            let toggle = (accel
                && ks.modifiers.shift
                && !ks.modifiers.alt
                && ks.key.eq_ignore_ascii_case("i"))
                || (ks.key == "f12" && !accel && !ks.modifiers.alt && !ks.modifiers.shift);
            if toggle {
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
            let ks = &event.keystroke;
            let accel = ks.modifiers.control || ks.modifiers.platform;
            if accel && !ks.modifiers.shift && !ks.modifiers.alt && ks.key == "l" {
                self.clear_devtools(cx);
                cx.stop_propagation();
                return;
            }
            if !accel && !ks.modifiers.alt {
                match ks.key.as_str() {
                    "up" => {
                        if self.devtools.state.history_prev() {
                            cx.notify();
                        }
                        cx.stop_propagation();
                        return;
                    }
                    "down" => {
                        if self.devtools.state.history_next() {
                            cx.notify();
                        }
                        cx.stop_propagation();
                        return;
                    }
                    _ => {}
                }
            }
            match handle_key(&mut self.devtools.state.input, event, cx) {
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

        fn submit_devtools_input(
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
                let (reply, _) = self.exec_control_command(
                    crate::ctl::ControlCommand::Eval(trimmed.to_owned()),
                    window,
                    cx,
                );
                let (verdict, kind, body) = match reply.strip_prefix("OK ") {
                    Some(ok) => (Verdict::Info, "repl_out", format!("<- {ok}")),
                    None => (Verdict::Page, "repl_err", reply),
                };
                crate::diag::emit_repl(verdict, kind, tab_id, &tab_url, &body);
            }
            self.devtools.state.last_seq = crate::diag::latest_seq();
            self.devtools.scroll.scroll_to_bottom();
            cx.notify();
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
                Ok(cmd) => {
                    let (reply, mutated) = self.exec_control_command(cmd, window, cx);
                    for line in reply.lines() {
                        let verdict = if line.starts_with("ERR ") {
                            Verdict::Page
                        } else {
                            Verdict::Info
                        };
                        crate::diag::emit_repl(verdict, "repl_out", tab_id, tab_url, line);
                    }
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

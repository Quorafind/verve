//! Loopback CLI control command handlers for [`BrowserWindow`].

use std::time::Duration;

use gpui::{Context, Window};

use super::BrowserWindow;
use crate::ctl::ControlCommand;
use crate::url_bar::normalize_input;

impl BrowserWindow {
    pub(super) fn drain_control_requests(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut pending = Vec::new();
        if let Some(rx) = &self.ctl_rx {
            while let Ok(req) = rx.try_recv() {
                pending.push(req);
            }
        }
        if pending.is_empty() {
            return false;
        }
        let mut changed = false;
        for req in pending {
            let (reply, mutated) = self.exec_control_command(req.command.clone(), window, cx);
            changed |= mutated;
            req.respond(reply);
            if self.tabs.is_empty() {
                break;
            }
        }
        changed
    }

    pub(super) fn exec_control_command(
        &mut self,
        cmd: ControlCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (String, bool) {
        match cmd {
            ControlCommand::Tabs => (self.format_tabs_report(), false),
            ControlCommand::Open { url, activate } => {
                let target = normalize_input(&url);
                self.open_tab_with_activation(target.clone(), activate, activate, window, cx);
                let idx = self.tabs.len().saturating_sub(1);
                (
                    format!(
                        "OK opened tab[{idx}] activate={activate} url={target} total_tabs={}",
                        self.tabs.len()
                    ),
                    true,
                )
            }
            ControlCommand::Select(idx) => self.exec_select_command(idx, window, cx),
            ControlCommand::Navigate(url) => self.exec_navigate_command(&url, window, cx),
            ControlCommand::Close(target) => self.exec_close_command(target, window, cx),
            ControlCommand::Reload => {
                self.reload_or_stop(window, cx);
                (format!("OK reload active={}", self.active), true)
            }
            ControlCommand::Back => {
                self.go_back(window, cx);
                (format!("OK back active={}", self.active), true)
            }
            ControlCommand::Forward => {
                self.go_forward(window, cx);
                (format!("OK forward active={}", self.active), true)
            }
            ControlCommand::Discard(target) => self.exec_discard_command(target, window, cx),
            ControlCommand::Freeze(idx) => self.exec_freeze_command(idx, true),
            ControlCommand::Resume(idx) => self.exec_freeze_command(idx, false),
            ControlCommand::Eval(script) => self.exec_eval_command(script),
            ControlCommand::Mem => (self.format_mem_report(cx), false),
            ControlCommand::DevTools(target) => {
                let open = self.set_devtools_open(target, window, cx);
                (format!("OK devtools open={open}"), true)
            }
            ControlCommand::Quit => {
                window.remove_window();
                cx.quit();
                ("OK quitting".into(), true)
            }
        }
    }

    fn exec_freeze_command(&mut self, idx: usize, frozen: bool) -> (String, bool) {
        if idx >= self.tabs.len() {
            return (
                format!("ERR tab index {idx} out of range (0..{})", self.tabs.len()),
                false,
            );
        }
        if idx == self.active {
            return (
                "ERR cannot change freeze state of the active foreground tab".into(),
                false,
            );
        }
        let action = if frozen { "freeze" } else { "resume" };
        let mut session = self.tabs[idx].session.borrow_mut();
        if session.is_discarded() {
            return (format!("ERR cannot {action} a discarded tab"), false);
        }
        if !session.request_manual_background_freeze(frozen) {
            return (
                format!("ERR cannot {action} tab[{idx}]: not eligible or request pending"),
                false,
            );
        }
        (
            format!("OK {action} tab[{idx}] queued; use tabs for actual state"),
            true,
        )
    }

    fn exec_select_command(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (String, bool) {
        if idx >= self.tabs.len() {
            return (
                format!("ERR tab index {idx} out of range (0..{})", self.tabs.len()),
                false,
            );
        }
        self.select_tab(idx, window, cx);
        let url = self.tabs[self.active].session.borrow().url().to_owned();
        (format!("OK active={idx} url={url}"), true)
    }

    fn exec_navigate_command(
        &mut self,
        url: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (String, bool) {
        self.navigate_active(url, window, cx);
        let active_url = self
            .tabs
            .get(self.active)
            .map(|t| t.session.borrow().url().to_owned())
            .unwrap_or_default();
        (
            format!("OK navigated active={} url={active_url}", self.active),
            true,
        )
    }

    fn exec_close_command(
        &mut self,
        target: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (String, bool) {
        let idx = target.unwrap_or(self.active);
        if idx >= self.tabs.len() {
            return (
                format!("ERR tab index {idx} out of range (0..{})", self.tabs.len()),
                false,
            );
        }
        self.close_tab(idx, window, cx);
        (
            format!(
                "OK closed tab[{idx}] remaining={} active={}",
                self.tabs.len(),
                self.active
            ),
            true,
        )
    }

    fn exec_discard_command(
        &mut self,
        target: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (String, bool) {
        let Some(idx) = target else {
            let did = self.discard_background_tabs(window, cx);
            return (format!("OK discard_sweep discarded={did}"), did);
        };
        if idx >= self.tabs.len() {
            return (
                format!("ERR tab index {idx} out of range (0..{})", self.tabs.len()),
                false,
            );
        }
        if idx == self.active {
            return ("ERR cannot discard the active foreground tab".into(), false);
        }
        let did = self.tabs[idx].session.borrow_mut().discard_duplicate();
        if did {
            self.tabs[idx].surface_released = true;
            self.tabs[idx]
                .view
                .update(cx, |v, _| v.release_surface(window));
            verve_page::allocator::purge();
            self.schedule_deferred_purge(cx);
        }
        (format!("OK discard tab[{idx}] discarded={did}"), did)
    }

    fn exec_eval_command(&self, script: String) -> (String, bool) {
        let Some(tab) = self.tabs.get(self.active) else {
            return ("ERR no active tab".into(), false);
        };
        match tab
            .session
            .borrow()
            .eval_blocking(script, Duration::from_secs(5))
        {
            Ok(val) => (format!("OK {val}"), false),
            Err(err) => (format!("ERR {err}"), false),
        }
    }

    fn format_tabs_report(&self) -> String {
        let mut out = String::new();
        let mem = crate::diag::process_private_mb()
            .map(|mb| format!("{mb:.1}MB"))
            .unwrap_or_else(|| "n/a".into());
        out.push_str(&format!(
            "tabs={} active={} priv_commit={mem}\n",
            self.tabs.len(),
            self.active
        ));
        for (i, tab) in self.tabs.iter().enumerate() {
            let s = tab.session.borrow();
            let marker = if i == self.active { "*" } else { " " };
            let state = if s.is_discarded() {
                "discarded"
            } else if s.is_frozen() {
                "frozen"
            } else if s.is_keep_alive() {
                "audible"
            } else if s.is_loading() {
                "loading"
            } else {
                "live"
            };
            out.push_str(&format!(
                "{marker}[{i}] id={} state={:<9} url={} title={:?}\n",
                s.id(),
                state,
                s.url(),
                s.title()
            ));
        }
        out
    }

    fn format_mem_report(&self, cx: &Context<Self>) -> String {
        let mem = crate::diag::process_private_mb()
            .map(|mb| format!("{mb:.1}MB"))
            .unwrap_or_else(|| "n/a".into());
        let txt = self.gpui_measurer.memory();
        let get = |m: &[(&str, u64)], k: &str| {
            m.iter()
                .find_map(|(kk, v)| (*kk == k).then_some(*v))
                .unwrap_or(0)
        };
        let live_tabs = self
            .tabs
            .iter()
            .filter(|t| !t.session.borrow().is_discarded())
            .count();
        let mut pic_bytes = 0u64;
        if let Some(tab) = self.tabs.get(self.active) {
            let pic = tab.view.read(cx).memory();
            pic_bytes = get(&pic, "page_bytes")
                + get(&pic, "video_bytes")
                + get(&pic, "mask_bytes")
                + get(&pic, "vector_bytes");
        }
        format!(
            "priv_commit={mem} tabs={} live={} discarded={} active_pic={:.1}MB txt_runs={:.1}MB fonts={}/{}\n",
            self.tabs.len(),
            live_tabs,
            self.tabs.len().saturating_sub(live_tabs),
            pic_bytes as f64 / 1_048_576.0,
            get(&txt, "run_bytes") as f64 / 1_048_576.0,
            get(&txt, "fonts"),
            get(&txt, "added_fonts"),
        )
    }
}

//! Loopback CLI control command handlers for [`BrowserWindow`].

use std::time::Instant;

use gpui::{Context, Window};

use super::{BrowserTab, BrowserWindow};
use crate::ctl::{ControlCommand, ControlRequest};
use crate::geometry;
use crate::page_guest::Opening;

#[cfg(test)]
mod tests;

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
            if Instant::now() >= req.deadline() {
                req.respond("ERR command expired".into());
                continue;
            }
            match req.command {
                ControlCommand::Eval(ref script) => {
                    let reply = self.console_eval_reply(script.clone(), Some(req.deadline()), cx);
                    cx.background_executor()
                        .spawn(async move {
                            req.respond(reply.await);
                        })
                        .detach();
                }
                ControlCommand::Elements => self.control_elements(req, cx),
                ControlCommand::Click { .. } => {
                    changed |= self.control_click(req, window, cx);
                }
                _ => {
                    let (reply, mutated) =
                        self.exec_control_command(req.command.clone(), window, cx);
                    changed |= mutated;
                    req.respond(reply);
                }
            }
            if self.tabs.is_empty() {
                break;
            }
        }
        changed
    }

    // CLI 的下标只在当前空间内计数，不能用其他空间的下标读取或操作隐藏会话。
    fn control_indices(&self) -> impl Iterator<Item = usize> + '_ {
        (0..self.tabs.len()).filter(|&i| self.tab_in_scope(i))
    }

    fn control_active(&self) -> usize {
        self.control_indices()
            .take_while(|&i| i < self.active)
            .count()
    }

    fn control_page(
        &self,
        cx: &Context<Self>,
        document: Option<(u64, u64)>,
    ) -> Result<&BrowserTab, &'static str> {
        if self.interaction_blocked()
            || self.sidebar_hover.visible
            || cx.has_active_drag()
            || self.fullscreen_transition.is_some()
        {
            return Err("ERR page is covered or the window is changing");
        }
        let Some(tab) = self.tabs.get(self.active) else {
            return Err("ERR no active tab");
        };
        if !self.tab_in_scope(self.active) || !self.tab_visible(self.active) {
            return Err("ERR page is not visible in the current space");
        }
        if tab.settings.is_some() {
            return Err("ERR browser settings have no web page");
        }
        // 跨页面的坐标必须作废，不能误报成等待重绘后可以重试的请求。
        if let Some(expected) = document {
            let session = tab.session.borrow();
            if expected != (session.id(), session.generation()) {
                return Err("ERR active document changed; refresh elements");
            }
        }
        if !tab.layout_ready(self.scale, cx) {
            return Err("ERR waiting for the current page to paint");
        }
        Ok(tab)
    }

    fn control_elements(&self, req: ControlRequest, cx: &Context<Self>) {
        let tab = match self.control_page(cx, None) {
            Ok(tab) => tab,
            Err(err) => return req.respond(err.into()),
        };
        let session = tab.session.borrow();
        let Some(frame) = geometry::Frame::read(
            tab.view.read(cx),
            session.id(),
            session.generation(),
            self.scale,
        ) else {
            return req.respond("ERR waiting for the current page to paint".into());
        };
        // 只在 UI 线程固定当前帧，遍历元素和编码 JSON 均在后台进行。
        cx.background_executor()
            .spawn(async move {
                let json = serde_json::to_string(&frame.geometry())
                    .unwrap_or_else(|err| format!("ERR element export failed: {err}"));
                req.respond(json);
            })
            .detach();
    }

    fn control_click(
        &self,
        req: ControlRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let ControlCommand::Click {
            tab_id,
            generation,
            node,
            window_point,
        } = req.command
        else {
            return false;
        };
        let tab = match self.control_page(cx, Some((tab_id, generation))) {
            Ok(tab) => tab,
            Err(err) => {
                req.respond(err.into());
                return false;
            }
        };
        let session = tab.session.borrow();
        let view = tab.view.read(cx);
        let hit = match window_point {
            Some(at) => geometry::click_at(view, node, at),
            None => geometry::click_point(view, node),
        };
        let Some((target, [x, y])) = hit else {
            req.respond("ERR node is not hittable here; refresh elements".into());
            return false;
        };
        let Some(hitbox) = view.read_handle().hit_test(x, y) else {
            req.respond("ERR no hitbox at the requested point".into());
            return false;
        };
        // 页面线程直接回复 CLI 的单次通道，避免跨线程唤醒 GPUI 或留下等待任务。
        let deadline = req.deadline();
        session.send_control_click(target, hitbox, [x, y], deadline, move |dispatched| {
            req.respond(if dispatched {
                format!("OK clicked tab_id={tab_id} generation={generation} node={node}")
            } else if Instant::now() >= deadline {
                "ERR command expired".into()
            } else {
                "ERR target changed before dispatch; refresh elements".into()
            });
        });
        drop(session);
        self.focus_active_page(window, cx);
        true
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
                let target = self.workspace.search_engine.normalize(&url);
                let opening = Opening::direct(activate);
                self.open_tab_from(target.clone(), activate, opening, window, cx);
                let total = self.control_indices().count();
                // 前台打开可能唤回已有的设置页，只有后台打开保证追加在末尾。
                let idx = if activate {
                    self.control_active()
                } else {
                    total.saturating_sub(1)
                };
                (
                    format!(
                        "OK opened tab[{idx}] activate={activate} url={target} total_tabs={total}"
                    ),
                    true,
                )
            }
            ControlCommand::Select(idx) => self.exec_select_command(idx, window, cx),
            ControlCommand::Navigate(url) => self.exec_navigate_command(&url, window, cx),
            ControlCommand::Close(target) => self.exec_close_command(target, window, cx),
            ControlCommand::Reload => {
                self.reload_or_stop(window, cx);
                (format!("OK reload active={}", self.control_active()), true)
            }
            ControlCommand::Back => {
                self.go_back(window, cx);
                (format!("OK back active={}", self.control_active()), true)
            }
            ControlCommand::Forward => {
                self.go_forward(window, cx);
                (format!("OK forward active={}", self.control_active()), true)
            }
            ControlCommand::Discard(target) => self.exec_discard_command(target, window, cx),
            ControlCommand::Freeze(idx) => self.exec_freeze_command(idx, true),
            ControlCommand::Resume(idx) => self.exec_freeze_command(idx, false),
            ControlCommand::Eval(_) => ("ERR eval requires asynchronous dispatch".into(), false),
            // 内嵌 DevTools 会把响应写入诊断日志；元素内容只交给显式控制通道。
            ControlCommand::Elements | ControlCommand::Click { .. } => (
                "ERR use verve-console --ctl <ctl_file> for page automation".into(),
                false,
            ),
            ControlCommand::Snapshot => {
                if let Err(err) = self.control_page(cx, None) {
                    return (err.into(), false);
                }
                match self.save_snapshot(cx) {
                    Ok(()) => ("OK snapshot queued".into(), true),
                    Err(err) => (format!("ERR {err}"), false),
                }
            }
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

    fn control_index_error(&self, index: usize) -> (String, bool) {
        let total = self.control_indices().count();
        (
            format!("ERR tab index {index} out of range (0..{total})"),
            false,
        )
    }

    fn exec_freeze_command(&mut self, index: usize, frozen: bool) -> (String, bool) {
        let Some(idx) = self.control_indices().nth(index) else {
            return self.control_index_error(index);
        };
        if self.tab_visible(idx) {
            return (
                "ERR cannot change freeze state of a foreground tab".into(),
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
                format!("ERR cannot {action} tab[{index}]: not eligible or request pending"),
                false,
            );
        }
        (
            format!("OK {action} tab[{index}] queued; use tabs for actual state"),
            true,
        )
    }

    fn exec_select_command(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (String, bool) {
        let Some(idx) = self.control_indices().nth(index) else {
            return self.control_index_error(index);
        };
        self.select_tab(idx, window, cx);
        let url = self.tabs[self.active].session.borrow().url().to_owned();
        (
            format!("OK active={} url={url}", self.control_active()),
            true,
        )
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
            format!(
                "OK navigated active={} url={active_url}",
                self.control_active()
            ),
            true,
        )
    }

    fn exec_close_command(
        &mut self,
        target: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (String, bool) {
        let index = target.unwrap_or_else(|| self.control_active());
        let Some(idx) = self.control_indices().nth(index) else {
            return self.control_index_error(index);
        };
        self.close_tab(idx, window, cx);
        (
            format!(
                "OK closed tab[{index}] remaining={} active={}",
                self.control_indices().count(),
                self.control_active()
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
        let Some(index) = target else {
            let did = self.discard_background_tabs(window, cx);
            return (format!("OK discard_sweep discarded={did}"), did);
        };
        let Some(idx) = self.control_indices().nth(index) else {
            return self.control_index_error(index);
        };
        if self.tab_visible(idx) {
            return ("ERR cannot discard a foreground tab".into(), false);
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
        (format!("OK discard tab[{index}] discarded={did}"), did)
    }

    // 同步入队以固定目标文档和命令顺序，等待期间不持有页面或窗口的借用。
    pub(super) fn console_eval_reply(
        &self,
        script: String,
        limit: Option<Instant>,
        cx: &Context<Self>,
    ) -> impl Future<Output = String> + Send + 'static + use<> {
        let job = self.tabs.get(self.active).map(|tab| {
            let pending = tab.session.borrow().eval_console(script, limit);
            let timer = cx
                .background_executor()
                .timer(pending.deadline().saturating_duration_since(Instant::now()));
            (pending, timer)
        });
        async move {
            let Some((pending, timer)) = job else {
                return "ERR no active tab".into();
            };
            match pending.wait(timer).await {
                Ok(val) => format!("OK {val}"),
                Err(err) => format!("ERR {err}"),
            }
        }
    }

    fn format_tabs_report(&self) -> String {
        let mut out = String::new();
        let mem = crate::diag::process_private_mb()
            .map(|mb| format!("{mb:.1}MB"))
            .unwrap_or_else(|| "n/a".into());
        out.push_str(&format!(
            "tabs={} active={} priv_commit={mem}\n",
            self.control_indices().count(),
            self.control_active()
        ));
        for (i, idx) in self.control_indices().enumerate() {
            let tab = &self.tabs[idx];
            let s = tab.session.borrow();
            let marker = if idx == self.active { "*" } else { " " };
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
        let total = self.control_indices().count();
        let live_tabs = self
            .control_indices()
            .filter(|&i| !self.tabs[i].session.borrow().is_discarded())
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
            total,
            live_tabs,
            total - live_tabs,
            pic_bytes as f64 / 1_048_576.0,
            get(&txt, "run_bytes") as f64 / 1_048_576.0,
            get(&txt, "fonts"),
            get(&txt, "added_fonts"),
        )
    }
}

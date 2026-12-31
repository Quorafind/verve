//! Performance 只读宿主快照。复制与显示使用同一份原文，不等待页面或启动采样器。
use std::time::Instant;

use rune::{ClipboardContent, Color, El, col, el, row};
use verve_browser::shell::commands::FEEDBACK_COPIED;

use super::super::view::label;
use super::Browser;
use super::tabs_view::{ROW_H, action_btn, apply_scroll, badge, empty_hint};
use super::view::{
    AMBER, BG, BG_ALT, BLUE, CARD_BG, CYAN, FG, MUTED, ROSE, SELECT_BG, SUBBAR, SUBBAR_COLOR,
    divider, mono,
};

type Target = (u64, u64, u64);

pub(super) struct Snapshot {
    target: Target,
    captured: Instant,
    report: String,
    scroll: usize,
}

impl Browser {
    fn performance_target(&self) -> Option<Target> {
        let tab = self.tabs.get(self.active)?;
        let profile = self.workspace.current().profile;
        (profile == tab.meta.profile).then(|| (profile, tab.session.id(), tab.session.generation()))
    }

    fn performance_snapshot(&self) -> Option<&Snapshot> {
        let snapshot = self.console.performance.as_ref()?;
        (Some(snapshot.target) == self.performance_target()).then_some(snapshot)
    }

    pub(super) fn refresh_performance(&mut self) {
        self.console.performance = self.performance_target().map(|target| Snapshot {
            target,
            captured: Instant::now(),
            report: self.current().session.feedback_report(),
            scroll: 0,
        });
        self.console.tab_wheel = 0.;
    }

    pub(super) fn sync_performance(&mut self) -> bool {
        if self.console.performance.as_ref().map(|s| s.target) == self.performance_target() {
            return false;
        }
        self.refresh_performance();
        true
    }

    fn copy_performance(&mut self) {
        // 导航可能发生在绘制和按键派发之间。不要把上一页的快照复制出去。
        if let Some(snapshot) = self.performance_snapshot() {
            self.pending_clipboard = Some(ClipboardContent::new(snapshot.report.clone()));
            self.toast(FEEDBACK_COPIED);
        } else {
            self.toast("Page changed. Refresh the snapshot before copying.");
        }
    }
}

pub(super) fn panel(s: &Browser, height: f32, width: f32) -> El {
    let snapshot = s.performance_snapshot();
    let version = (
        snapshot.map(|snap| (snap.target, snap.captured, snap.scroll)),
        width.to_bits(),
        height.to_bits(),
    );
    rune::memo("devtools-performance-panel", version, || {
        let mut panel = col()
            .w_full()
            .h(height)
            .child(toolbar(width))
            .child(divider());
        let Some(snapshot) = snapshot else {
            return panel.child(empty_hint("No active page snapshot."));
        };
        let list_h = (height - SUBBAR - 1.).max(0.);
        let visible = (list_h / ROW_H).floor().max(1.) as usize;
        let rows = report_rows(&snapshot.report, width);
        let max_scroll = rows.len().saturating_sub(visible);
        let offset = snapshot.scroll.min(max_scroll);
        let list = col()
            .key("devtools-performance-list")
            .w_full()
            .h(list_h)
            .clip_y()
            .on_wheel(move |s: &mut Browser, e, tx| {
                let c = &mut s.console;
                if !e.cancelled
                    && let Some(snap) = &mut c.performance
                {
                    apply_scroll(&mut snap.scroll, &mut c.tab_wheel, e.dy, max_scroll);
                    tx.instant();
                }
                true
            });
        panel = panel.child(
            list.children(rows.into_iter().enumerate().skip(offset).take(visible).map(
                |(i, (line, color))| {
                    let bg = if i == 0 {
                        SELECT_BG
                    } else if i % 2 == 0 {
                        BG_ALT
                    } else {
                        BG
                    };
                    row()
                        .w_full()
                        .h(ROW_H)
                        .center_y()
                        .px(10.)
                        .fill(Color::srgb(bg))
                        .child(mono(line, 11.5, 500., color))
                },
            )),
        );
        panel
    })
}

fn toolbar(width: f32) -> El {
    let mut bar = row()
        .w_full()
        .h(SUBBAR)
        .px(8.)
        .center_y()
        .gap(6.)
        .fill(Color::srgb(SUBBAR_COLOR));
    if width >= 255. {
        bar = bar.child(badge("Local snapshot", SELECT_BG, BLUE));
    }
    if width >= 510. {
        bar = bar.child(label(
            "Refresh to capture the current tab.",
            11.,
            500.,
            MUTED,
        ));
    }
    bar.child(el().grow(1.))
        .child(
            action_btn("devtools-performance-refresh", "Refresh", CARD_BG, FG)
                .on_press(Browser::refresh_performance),
        )
        .child(
            action_btn("devtools-performance-copy", "Copy report", SELECT_BG, BLUE)
                .on_press(Browser::copy_performance),
        )
}

// 在字段之间换行。长字段也可分段，复制时仍保留原始格式。
fn wrap<'a>(rows: &mut Vec<(&'a str, u32)>, mut line: &'a str, color: u32, columns: usize) {
    while line.len() > columns {
        let end = line.floor_char_boundary(columns);
        let split = line[..end].rfind(' ').filter(|i| *i > 0).unwrap_or(end);
        rows.push((&line[..split], color));
        line = line[split..].trim_start();
    }
    if !line.is_empty() {
        rows.push((line, color));
    }
}

fn report_rows(report: &str, width: f32) -> Vec<(&str, u32)> {
    let columns = ((width - 24.) / 7.5).max(8.) as usize;
    let mut rows = Vec::new();
    wrap(&mut rows, "Completed phases ≥ 50 ms", CYAN, columns);
    // 先列出已完成的慢阶段，再显示宿主记录。未完成的工作不能据此判定耗时。
    let (details, slow) = report
        .split_once("completed_slow_phases ")
        .unwrap_or((report, ""));
    for line in slow.lines() {
        wrap(&mut rows, line, AMBER, columns);
    }
    for line in details.lines() {
        let color = if line.starts_with("state=renderer_exited") {
            ROSE
        } else if line.starts_with("state=") || line.starts_with("Verve Browser") {
            CYAN
        } else {
            FG
        };
        wrap(&mut rows, line, color, columns);
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use verve_browser::shell::console::ConsoleTab;

    #[test]
    fn performance_snapshot_tracks_the_page_and_copies_the_displayed_report() {
        let mut b = Browser::new(None, false, None).unwrap();
        b.open("about:blank".into(), true);
        b.open_console();
        b.submit_console(":perf");
        assert_eq!(b.console.state.tab, ConsoleTab::Performance);
        assert!(b.console.inspect_pending.is_none());
        assert!(b.console.pending.is_empty());
        let first = b.performance_snapshot().unwrap().report.clone();
        assert!(first.starts_with("Verve Browser feedback v1"));
        assert!(!b.sync_performance());
        b.copy_performance();
        assert_eq!(b.pending_clipboard.take().unwrap().text(), first);
        b.open("about:blank".into(), true);
        b.copy_performance();
        assert!(b.pending_clipboard.is_none());
        assert!(b.sync_performance());
        let active = b.active;
        b.tabs[active].session.reload();
        assert!(b.sync_performance());
        b.close_console();
        assert!(b.console.performance.is_none());
    }

    #[test]
    fn performance_wraps_long_fields_and_prioritizes_slow_phases() {
        let report = "state=renderer_exited\nrenderer=process ipc_state=stopped\ncompleted_slow_phases threshold_ms=50 longest=layout peak_ms=90\n  layout count=1 max_ms=90";
        let rows = report_rows(report, 180.);
        assert!(rows.iter().all(|(line, _)| line.len() <= 20));
        let first = rows.iter().position(|(_, color)| *color == AMBER).unwrap();
        let exit = rows.iter().position(|(_, color)| *color == ROSE).unwrap();
        assert!(first < exit);
        assert_eq!(rows.last().unwrap().0, "ipc_state=stopped");
    }
}

use rune::{Color, El, col, el, row};
use verve_browser::{
    diag::DiagEntry,
    shell::console::{ConsoleFilter, ConsoleTab, LogStyle},
};

use super::super::line::{self, Line, Look};
use super::super::view::label;
use super::{Browser, Console, tabs_view};

pub(super) const BAR: f32 = 30.;
pub(super) const SUBBAR: f32 = 26.;
pub(super) const LINE: f32 = 20.;
pub(super) const BG: u32 = 0x14171d;
pub(super) const BAR_COLOR: u32 = 0x1e222a;
pub(super) const SUBBAR_COLOR: u32 = 0x181c23;
pub(super) const BORDER: u32 = 0x2a313d;
pub(super) const FG: u32 = 0xe2e8f0;
pub(super) const MUTED: u32 = 0x94a3b8;
pub(super) const BLUE: u32 = 0x79c0ff;
pub(super) const GREEN: u32 = 0x7ee787;
pub(super) const AMBER: u32 = 0xffab70;
pub(super) const ROSE: u32 = 0xf97583;

pub(super) fn chip(key: &str, title: &str, active: bool) -> El {
    row()
        .key(key.to_owned())
        .role("button")
        .label(title.to_owned())
        .center_y()
        .h(21.)
        .px(6.)
        .radius(4.)
        .shrink()
        .min_w(0.)
        .fill(Color::srgb(if active { 0x334155 } else { BAR_COLOR }))
        .hover(Color::srgb(0x2d3748))
        .preserve_focus_on_press(true)
        .child(label(title, 11., 500., if active { FG } else { MUTED }))
}

fn tab_button(tab: ConsoleTab, active: bool, count: Option<usize>) -> El {
    let text = match count {
        Some(n) if n > 0 => format!("{} ({n})", tab.label()),
        _ => tab.label().to_owned(),
    };
    let indicator = Color::srgb(if active { BLUE } else { BAR_COLOR });
    col()
        .key(format!("devtools-tab-{}", tab.label()))
        .role("tab")
        .label(tab.label())
        .h(BAR)
        .px(8.)
        .fill(Color::srgb(if active { 0x252b36 } else { BAR_COLOR }))
        .hover(Color::srgb(0x2a313e))
        .preserve_focus_on_press(true)
        .on_press(move |s: &mut Browser| s.select_console_tab(tab))
        .child(row().grow(1.).center_y().child(label(
            text,
            11.5,
            if active { 600. } else { 500. },
            if active { FG } else { MUTED },
        )))
        .child(el().w_full().h(2.).fill(indicator))
}

fn header(s: &Browser, c: &Console, width: f32) -> El {
    let mut bar = row()
        .w_full()
        .h(BAR)
        .px(6.)
        .center_y()
        .gap(2.)
        .fill(Color::srgb(BAR_COLOR));

    let storage_total = c.storage.cookies.len()
        + c.storage.local_storage.len()
        + c.storage.session_storage.len()
        + c.storage.extensions.len();
    let files_total = c.files.page_resources.len() + c.files.extension_files.len();

    for tab in ConsoleTab::ALL {
        let count = match tab {
            ConsoleTab::Storage => Some(storage_total),
            ConsoleTab::Files => Some(files_total),
            _ => None,
        };
        bar = bar.child(tab_button(tab, c.state.tab == tab, count));
    }

    bar = bar.child(el().grow(1.));
    if width >= 760.
        && let Some(active_tab) = s.tabs.get(s.active)
    {
        let raw = active_tab.session.url();
        let brief = &raw[..raw.floor_char_boundary(48)];
        bar = bar.child(label(brief, 10.5, 400., MUTED).max_w(220.));
    }
    if width >= 620. {
        bar = bar
            .child(label(format!("BR {}", c.browser_count), 10., 600., ROSE))
            .child(label(format!("PG {}", c.page_count), 10., 600., AMBER));
    }
    if c.state.tab != ConsoleTab::Console {
        bar = bar.child(
            chip("devtools-btn-refresh", "Refresh", false)
                .on_press(|b: &mut Browser| b.refresh_console_inspector(true)),
        );
    }
    let expand_title = if c.state.expanded {
        "Compact"
    } else {
        "Expand"
    };
    bar.child(
        chip("devtools-btn-expand", expand_title, c.state.expanded)
            .on_press(Browser::toggle_console_expand),
    )
    .child(
        chip("devtools-close", "×", false)
            .label("Close console")
            .on_press(Browser::close_console),
    )
}

fn console_toolbar(c: &Console, width: f32) -> El {
    let mut bar = row()
        .w_full()
        .h(SUBBAR)
        .px(8.)
        .center_y()
        .gap(4.)
        .fill(Color::srgb(SUBBAR_COLOR));

    for filter in ConsoleFilter::ALL {
        let name = filter.label();
        let count = c.filter_count(filter);
        let text = if count > 0 && width >= 540. {
            format!("{name} ({count})")
        } else {
            name.to_owned()
        };
        bar = bar.child(
            chip(
                &format!("devtools-filter-{name}"),
                &text,
                c.state.filter == filter,
            )
            .on_press(move |s: &mut Browser| {
                s.console.state.filter = filter;
                s.console.follow();
            }),
        );
    }

    bar = bar.child(el().grow(1.));
    if c.offset > 0 {
        bar = bar.child(
            chip("devtools-btn-follow", &format!("↓ {} new", c.offset), true)
                .on_press(|s: &mut Browser| s.console.follow()),
        );
    }
    if width >= 440. {
        for (key, name, command) in [
            ("devtools-btn-mem", "Mem", ":mem"),
            ("devtools-btn-tabs", "Tabs", ":tabs"),
            ("devtools-btn-ext", "Ext", ":ext"),
        ] {
            bar = bar.child(
                chip(key, name, false).on_press(move |s: &mut Browser| s.submit_console(command)),
            );
        }
        bar = bar
            .child(chip("devtools-btn-copy", "Copy", false).on_press(Browser::copy_console_logs));
    }
    bar.child(
        chip("devtools-btn-clear", "Clear", false).on_press(|s: &mut Browser| s.console.clear()),
    )
}

fn entry_line(entry: &DiagEntry, frame: usize, width: f32) -> El {
    let mut bar = row().h(LINE).w_full().center_y().gap(6.);
    if frame > 0 {
        let text = &entry.stack[frame - 1];
        return bar.pl(22.).child(label(
            format!("at {}", &text[..text.floor_char_boundary(512)]),
            11.,
            400.,
            MUTED,
        ));
    }
    let style = LogStyle::for_entry(entry);
    bar = bar.child(
        row()
            .center_y()
            .px(4.)
            .radius(3.)
            .fill(Color::srgb(style.badge_bg))
            .child(label(entry.verdict.as_str(), 10., 600., style.badge_fg)),
    );
    if width >= 530. {
        bar = bar.child(label(style.meta, 11., 400., MUTED).max_w(width * 0.43));
    } else {
        bar = bar.child(label(format!("#{}", entry.tab_id), 11., 400., MUTED));
    }
    let msg = &entry.message;
    bar.child(
        label(
            &msg[..msg.floor_char_boundary(1024)],
            12.,
            400.,
            style.msg_fg,
        )
        .min_w(0.)
        .grow(1.),
    )
}

fn logs(c: &Console, height: f32, width: f32) -> El {
    let visible = (height / LINE).floor() as usize;
    let entries = c
        .entries
        .iter()
        .filter(|entry| c.state.filter.matches(entry));
    let count: usize = entries.clone().map(|e| 1 + e.stack.len()).sum();
    let max_offset = count.saturating_sub(visible);
    let mut list = col()
        .key("devtools-logs")
        .w_full()
        .h(height)
        .px(8.)
        .clip_y()
        .on_wheel(move |s: &mut Browser, e, tx| {
            if !e.cancelled {
                let c = &mut s.console;
                c.wheel += e.dy;
                let delta = (c.wheel / LINE).trunc() as isize;
                c.wheel %= LINE;
                c.offset = c.offset.saturating_add_signed(delta).min(max_offset);
                tx.instant();
            }
            true
        });
    if count == 0 {
        return list.pt(6.).child(label(
            "Evaluate JavaScript in the active tab or type :help (:storage, :cache, :files, :ext).",
            12.,
            400.,
            MUTED,
        ));
    }
    list = list.children(
        entries
            .flat_map(|e| (0..=e.stack.len()).map(move |frame| (e, frame)))
            .skip(max_offset.saturating_sub(c.offset))
            .take(visible)
            .map(|(e, frame)| entry_line(e, frame, width)),
    );
    list
}

fn prompt(c: &Console, focused: bool) -> El {
    const HINT: &str = "JavaScript or :help (:storage · :cache · :files · :ext)";
    let input = row()
        .key("devtools-input")
        .role("textbox")
        .label("Evaluate JavaScript")
        .w_full()
        .h(BAR)
        .px(9.)
        .center_y()
        .clip_x()
        .fill(Color::srgb(BAR_COLOR))
        .child(label("›  ", 15., 600., BLUE));
    let line = c.state.input.line();
    if focused {
        let look = Look {
            size: 12.,
            height: 15.,
            text: FG,
            muted: MUTED,
            accent: BLUE,
            focused: true,
        };
        return input.child(line::field(line, Line::Console, &look, HINT));
    }
    let (text, color) = match c.state.input.preview() {
        Some(text) => (text, FG),
        None => (HINT, MUTED),
    };
    input
        .on_press(Browser::focus_console)
        .child(label(text, 12., 400., color))
}

pub(super) fn panel(s: &Browser, height: f32) -> El {
    let width = s.window_layout().content_size(s.window_size).0 + 2.;
    let c = &s.console;
    let body_h = (height - BAR).max(0.);
    let mut root = col()
        .key("devtools-panel")
        .size(width, height)
        .clip_rounded(8.)
        .radius(8.)
        .fill(Color::srgb(BG))
        .child(header(s, c, width));

    match c.state.tab {
        ConsoleTab::Console => {
            let log_h = (body_h - SUBBAR - BAR).max(0.);
            root = root
                .child(console_toolbar(c, width))
                .child(logs(c, log_h, width))
                .child(prompt(
                    c,
                    s.console_focused()
                        && s.window_active
                        && !s.basic_interaction_blocked()
                        && !s.switcher_open(),
                ));
        }
        ConsoleTab::Storage => {
            root = root.child(tabs_view::storage_panel(c, body_h, width));
        }
        ConsoleTab::Cache => {
            root = root.child(tabs_view::cache_panel(c, body_h, width));
        }
        ConsoleTab::Files => {
            root = root.child(tabs_view::files_panel(c, body_h, width));
        }
    }
    root
}

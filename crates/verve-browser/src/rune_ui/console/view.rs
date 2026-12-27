use rune::{Color, El, col, el, row};
use verve_browser::{
    address_bar::AddressContent,
    diag::DiagEntry,
    shell::console::{ConsoleFilter, LogStyle},
};

use super::super::view::label;
use super::{Browser, Console};

const BAR: f32 = 30.;
const LINE: f32 = 20.;
const FG: u32 = 0xe2e8f0;
const MUTED: u32 = 0x94a3b8;
const BLUE: u32 = 0x79c0ff;
const BAR_COLOR: u32 = 0x1e222a;

fn chip(key: &str, title: &str, active: bool) -> El {
    row()
        .key(key.to_owned())
        .role("button")
        .label(title.to_owned())
        .center_y()
        .h(21.)
        .px(5.)
        .radius(4.)
        .shrink()
        .min_w(0.)
        .fill(Color::srgb(if active { 0x334155 } else { BAR_COLOR }))
        .hover(Color::srgb(0x2d3748))
        .preserve_focus_on_press(true)
        .child(label(title, 11., 500., if active { FG } else { MUTED }))
}

fn header(c: &Console, width: f32) -> El {
    let mut bar = row()
        .w_full()
        .h(BAR)
        .px(7.)
        .center_y()
        .gap(4.)
        .fill(Color::srgb(BAR_COLOR));
    if width >= 675. {
        bar = bar.child(label("Verve Console", 12., 500., FG));
    }
    for filter in ConsoleFilter::ALL {
        let name = filter.label();
        bar = bar.child(
            chip(
                &format!("devtools-filter-{name}"),
                name,
                c.state.filter == filter,
            )
            .on_press(move |s: &mut Browser| {
                s.console.state.filter = filter;
                s.console.follow();
            }),
        );
    }
    bar = bar.child(el().grow(1.));
    if width >= 675. {
        bar = bar
            .child(label(
                format!("BROWSER {}", c.browser_count),
                10.,
                500.,
                0xf97583,
            ))
            .child(label(format!("PAGE {}", c.page_count), 10., 500., 0xffab70));
    }
    if width >= 410. {
        for (key, name, command) in [
            ("devtools-btn-mem", "Mem", ":mem"),
            ("devtools-btn-tabs", "Tabs", ":tabs"),
        ] {
            bar = bar.child(
                chip(key, name, false).on_press(move |s: &mut Browser| s.submit_console(command)),
            );
        }
    }
    bar.child(
        chip("devtools-btn-clear", "Clear", false).on_press(|s: &mut Browser| s.console.clear()),
    )
    .child(
        chip("devtools-close", "×", false)
            .label("Close console")
            .on_press(Browser::close_console),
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
        return list.child(label(
            "Evaluate JavaScript in the active tab or type :help for local commands.",
            12.,
            400.,
            MUTED,
        ));
    }
    // 诊断环最多保留 500 条记录，只构造当前看得见的行和调用栈。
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
    let mut input = row()
        .key("devtools-input")
        .role("textbox")
        .label("Evaluate JavaScript")
        .w_full()
        .h(BAR)
        .px(9.)
        .center_y()
        .clip_x()
        .fill(Color::srgb(BAR_COLOR))
        .on_press(Browser::focus_console)
        .child(label("›  ", 15., 600., BLUE));
    let cursor = el().size(1.5, 15.).fill(Color::srgb(BLUE)).ime_cursor();
    match c.state.input.content(true, &c.preedit) {
        AddressContent::Placeholder => {
            if focused {
                input = input.child(cursor);
            }
            input.child(label(" JavaScript or :help", 12., 400., MUTED))
        }
        AddressContent::Selected(text) if focused => input
            .child(label(text, 12., 400., FG).fill(Color::srgb(0x335078)))
            .child(cursor),
        AddressContent::Selected(text) | AddressContent::Text(text) => {
            input.child(label(text, 12., 400., FG))
        }
        AddressContent::Editing {
            before,
            preedit,
            after,
        } => {
            if !before.is_empty() {
                input = input.child(label(before, 12., 400., FG).truncate_head());
            }
            if !preedit.is_empty() {
                input = input.child(label(preedit, 12., 400., BLUE).truncate_head());
            }
            if focused {
                input = input.child(cursor);
            }
            if !after.is_empty() {
                input = input.child(label(after, 12., 400., FG));
            }
            input
        }
    }
}

pub(super) fn panel(s: &Browser, height: f32) -> El {
    let width = s.window_layout().content_size(s.window_size).0 + 2.;
    let c = &s.console;
    col()
        .key("devtools-panel")
        .size(width, height)
        .clip_rounded(8.)
        .radius(8.)
        .fill(Color::srgb(0x14171d))
        .child(header(c, width))
        .child(logs(c, (height - 2. * BAR).max(0.), width))
        .child(prompt(
            c,
            s.console_focused()
                && s.window_active
                && !s.basic_interaction_blocked()
                && !s.switcher_open(),
        ))
}

//! Modern dark-studio DevTools chrome, drag-resize handle, SVG icon tab bar, and Console view.

use rune::{Color, Cursor, El, TextStyle, col, el, row, text};
use verve_browser::{
    diag::{DiagEntry, Verdict},
    shell::{
        console::{ConsoleDock, ConsoleFilter, ConsoleTab, LogStyle},
        icons::ChromeIcon as Icon,
        layout::FRAME_RADIUS,
    },
};

use super::super::icons::icon;
use super::super::line::{self, Line, Look};
use super::super::view::label;
use super::{Browser, Console, inspect_view, performance, tabs_view};

pub(super) const HANDLE_H: f32 = 6.;
pub(super) const HANDLE_W: f32 = 6.;
pub(super) const BAR: f32 = 32.;
const COMPACT_ROW: f32 = 28.;
pub(super) const SUBBAR: f32 = 28.;
pub(super) const PROMPT_H: f32 = 34.;
pub(super) const LINE: f32 = 22.;

// Cohesive dark-studio DevTools palette (high-contrast, balanced slate tones).
pub(super) const BG: u32 = 0x0e1117;
pub(super) const BG_ALT: u32 = 0x121620;
pub(super) const BAR_COLOR: u32 = 0x161b24;
pub(super) const SUBBAR_COLOR: u32 = 0x12161f;
pub(super) const CARD_BG: u32 = 0x171d28;
pub(super) const HOVER_BG: u32 = 0x1e2738;
pub(super) const SELECT_BG: u32 = 0x1b2c47;
pub(super) const BORDER: u32 = 0x242e3f;
pub(super) const BORDER_SUBTLE: u32 = 0x1b2230;
pub(super) const FG: u32 = 0xe6edf3;
pub(super) const MUTED: u32 = 0x8b98ac;
pub(super) const DIM: u32 = 0x5c687c;
pub(super) const BLUE: u32 = 0x60a5fa;
pub(super) const CYAN: u32 = 0x38bdf8;
pub(super) const GREEN: u32 = 0x4ade80;
pub(super) const AMBER: u32 = 0xfbbf24;
pub(super) const ROSE: u32 = 0xfb7185;
pub(super) const PURPLE: u32 = 0xc084fc;

/// Monospace truncated label for code, logs, keys, URLs, timings, and numbers.
pub(super) fn mono(value: impl Into<String>, size: f32, weight: f32, color: u32) -> El {
    text(value.into())
        .font(TextStyle::new(size, weight).mono())
        .color(Color::srgb(color))
        .truncate()
}

pub(super) fn divider() -> El {
    el().w_full().h(1.).fill(Color::srgb(BORDER))
}

pub(super) fn chip(key: &str, title: &str, active: bool) -> El {
    let bg = if active { 0x1f324d } else { 0x1a202c };
    let border = if active { 0x3b82f6 } else { BORDER };
    row()
        .key(key.to_owned())
        .role("button")
        .label(title.to_owned())
        .center_y()
        .h(22.)
        .px(7.)
        .gap(4.)
        .radius(5.)
        .shrink()
        .min_w(0.)
        .cursor(Cursor::Pointer)
        .border(1., Color::srgb(border))
        .fill(Color::srgb(bg))
        .hover(Color::srgb(if active { 0x263f61 } else { HOVER_BG }))
        .preserve_focus_on_press(true)
        .child(label(title, 11., 500., if active { FG } else { MUTED }))
}

pub(super) fn icon_chip(key: &str, title: &str, img: Icon, active: bool) -> El {
    let bg = if active { 0x1f324d } else { 0x1a202c };
    let border = if active { 0x3b82f6 } else { BORDER };
    let fg = if active { FG } else { MUTED };
    row()
        .key(key.to_owned())
        .role("button")
        .label(title.to_owned())
        .center_y()
        .h(22.)
        .px(7.)
        .gap(4.)
        .radius(5.)
        .shrink()
        .min_w(0.)
        .cursor(Cursor::Pointer)
        .border(1., Color::srgb(border))
        .fill(Color::srgb(bg))
        .hover(Color::srgb(if active { 0x263f61 } else { HOVER_BG }))
        .preserve_focus_on_press(true)
        .child(icon(
            img,
            11.,
            Color::srgb(if active { BLUE } else { MUTED }),
        ))
        .child(label(title, 11., 500., fg))
}

fn tab_icon(tab: ConsoleTab) -> Icon {
    match tab {
        ConsoleTab::Console => Icon::Terminal,
        ConsoleTab::Elements => Icon::Layers,
        ConsoleTab::Network => Icon::Globe,
        ConsoleTab::Performance => Icon::History,
        ConsoleTab::Storage => Icon::Archive,
        ConsoleTab::Cache => Icon::Clock,
        ConsoleTab::Files => Icon::Folder,
    }
}

fn tab_short_label(tab: ConsoleTab) -> &'static str {
    match tab {
        ConsoleTab::Console => "Console",
        ConsoleTab::Elements => "DOM",
        ConsoleTab::Network => "Net",
        ConsoleTab::Performance => "Perf",
        ConsoleTab::Storage => "Store",
        ConsoleTab::Cache => "Cache",
        ConsoleTab::Files => "Files",
    }
}

fn dock_icon(dock: ConsoleDock) -> Icon {
    match dock {
        ConsoleDock::Left => Icon::DockLeft,
        ConsoleDock::Bottom => Icon::DockBottom,
        ConsoleDock::Top => Icon::DockTop,
        ConsoleDock::Right => Icon::DockRight,
    }
}

fn dock_key(dock: ConsoleDock) -> &'static str {
    match dock {
        ConsoleDock::Left => "devtools-dock-left",
        ConsoleDock::Bottom => "devtools-dock-bottom",
        ConsoleDock::Top => "devtools-dock-top",
        ConsoleDock::Right => "devtools-dock-right",
    }
}

fn dock_switcher(active: ConsoleDock) -> El {
    let mut group = row()
        .key("devtools-dock-switcher")
        .h(22.)
        .px(2.)
        .center_y()
        .gap(1.)
        .radius(5.)
        .fill(Color::srgb(0x12161f))
        .border(1., Color::srgb(BORDER));
    for dock in ConsoleDock::ALL {
        let is_active = dock == active;
        group = group.child(
            row()
                .key(dock_key(dock))
                .role("button")
                .label(format!("Dock {}", dock.label()))
                .size(18., 18.)
                .center()
                .radius(3.5)
                .cursor(Cursor::Pointer)
                .fill(Color::srgb(if is_active { 0x1b2c47 } else { 0x12161f }))
                .hover(Color::srgb(if is_active { 0x223859 } else { HOVER_BG }))
                .preserve_focus_on_press(true)
                .on_press(move |b: &mut Browser| b.set_console_dock(dock))
                .child(icon(
                    dock_icon(dock),
                    11.,
                    Color::srgb(if is_active { BLUE } else { MUTED }),
                )),
        );
    }
    group
}

fn tab_button(tab: ConsoleTab, active: bool, count: Option<usize>) -> El {
    let indicator = Color::srgb(if active { BLUE } else { BAR_COLOR });
    let mut inner = row()
        .grow(1.)
        .center_y()
        .gap(5.)
        .child(icon(
            tab_icon(tab),
            12.,
            Color::srgb(if active { BLUE } else { MUTED }),
        ))
        .child(label(
            tab.label(),
            11.5,
            if active { 600. } else { 500. },
            if active { FG } else { MUTED },
        ));
    if let Some(n) = count
        && n > 0
    {
        inner = inner.child(
            row()
                .h(15.)
                .px(5.)
                .center_y()
                .radius(8.)
                .fill(Color::srgb(if active { 0x1d3557 } else { 0x202736 }))
                .child(mono(
                    n.to_string(),
                    9.5,
                    600.,
                    if active { BLUE } else { MUTED },
                )),
        );
    }
    col()
        .key(format!("devtools-tab-{}", tab.label()))
        .role("tab")
        .label(tab.label())
        .h(BAR)
        .px(9.)
        .cursor(Cursor::Pointer)
        .fill(Color::srgb(if active { 0x1d2432 } else { BAR_COLOR }))
        .hover(Color::srgb(0x222a3a))
        .preserve_focus_on_press(true)
        .on_press(move |s: &mut Browser| s.select_console_tab(tab))
        .child(inner)
        .child(el().w_full().h(2.).fill(indicator))
}

fn compact_tab_button(tab: ConsoleTab, active: bool, width: f32) -> El {
    let indicator = Color::srgb(if active { BLUE } else { BAR_COLOR });
    let show_text = width >= 440. || active || tab == ConsoleTab::Performance;
    let text = if width >= 620. {
        tab.label()
    } else {
        tab_short_label(tab)
    };
    let mut inner = row().grow(1.).center().gap(4.).child(icon(
        tab_icon(tab),
        11.5,
        Color::srgb(if active { BLUE } else { MUTED }),
    ));
    if show_text {
        inner = inner.child(label(
            text,
            10.5,
            if active { 600. } else { 500. },
            if active { FG } else { MUTED },
        ));
    }
    col()
        .key(format!("devtools-tab-{}", tab.label()))
        .role("tab")
        .label(tab.label())
        .h(COMPACT_ROW)
        .px(if show_text { 6. } else { 5. })
        .grow(if show_text { 1. } else { 0. })
        .cursor(Cursor::Pointer)
        .fill(Color::srgb(if active { 0x1d2432 } else { BAR_COLOR }))
        .hover(Color::srgb(0x222a3a))
        .preserve_focus_on_press(true)
        .on_press(move |s: &mut Browser| s.select_console_tab(tab))
        .child(inner)
        .child(el().w_full().h(2.).fill(indicator))
}

fn horizontal_resize_handle() -> El {
    row()
        .key("devtools-resize-handle")
        .role("separator")
        .label("Resize console panel")
        .w_full()
        .h(HANDLE_H)
        .center()
        .hit()
        .cursor(Cursor::ResizeRow)
        .fill(Color::srgb(BAR_COLOR))
        .hover(Color::srgb(0x1f293b))
        .on_drag(|b: &mut Browser, drag, _| b.resize_console_drag(drag))
        .child(el().size(40., 2.5).radius(2.).fill(Color::srgb(0x3a475e)))
}

fn vertical_resize_handle() -> El {
    col()
        .key("devtools-resize-handle")
        .role("separator")
        .label("Resize console panel")
        .w(HANDLE_W)
        .h_full()
        .center()
        .hit()
        .cursor(Cursor::ResizeColumn)
        .fill(Color::srgb(BAR_COLOR))
        .hover(Color::srgb(0x1f293b))
        .on_drag(|b: &mut Browser, drag, _| b.resize_console_drag(drag))
        .child(el().size(2.5, 40.).radius(2.).fill(Color::srgb(0x3a475e)))
}

fn header_icon_btn(key: &str, label_txt: &str, img: Icon, hover_bg: u32) -> El {
    row()
        .key(key.to_owned())
        .role("button")
        .label(label_txt.to_owned())
        .size(22., 22.)
        .center()
        .radius(5.)
        .cursor(Cursor::Pointer)
        .fill(Color::srgb(0x1a202c))
        .hover(Color::srgb(hover_bg))
        .border(1., Color::srgb(BORDER))
        .preserve_focus_on_press(true)
        .child(icon(img, 11., Color::srgb(MUTED)))
}

fn counts_badge(c: &Console) -> El {
    row()
        .h(21.)
        .px(6.)
        .center_y()
        .gap(6.)
        .radius(4.)
        .fill(Color::srgb(0x12161f))
        .border(1., Color::srgb(BORDER_SUBTLE))
        .child(mono(
            format!("BR {}", c.browser_count),
            10.,
            600.,
            if c.browser_count > 0 { ROSE } else { DIM },
        ))
        .child(mono(
            format!("PG {}", c.page_count),
            10.,
            600.,
            if c.page_count > 0 { AMBER } else { DIM },
        ))
}

fn header_controls(s: &Browser, c: &Console, width: f32, compact: bool) -> El {
    let mut controls = row().center_y().gap(4.);
    if !compact
        && width >= 1220.
        && c.state.tab != ConsoleTab::Performance
        && let Some(active_tab) = s.tabs.get(s.active)
    {
        let raw = active_tab.session.url();
        let brief = &raw[..raw.floor_char_boundary(36)];
        controls = controls.child(
            row()
                .h(21.)
                .px(6.)
                .center_y()
                .radius(4.)
                .fill(Color::srgb(0x12161f))
                .border(1., Color::srgb(BORDER_SUBTLE))
                .child(mono(brief, 10., 400., MUTED).max_w(180.)),
        );
    }
    let show_counts = if compact {
        width >= 390. || c.browser_count > 0 || c.page_count > 0
    } else {
        width >= 960. || c.browser_count > 0 || c.page_count > 0
    };
    if show_counts && c.state.tab != ConsoleTab::Performance {
        controls = controls.child(counts_badge(c));
    }
    if !matches!(c.state.tab, ConsoleTab::Console | ConsoleTab::Performance) {
        controls = controls.child(
            header_icon_btn(
                "devtools-btn-refresh",
                "Refresh inspector",
                Icon::Reload,
                HOVER_BG,
            )
            .on_press(|b: &mut Browser| b.refresh_console_inspector(true)),
        );
    }
    controls = controls.child(dock_switcher(c.state.dock));
    let (expand_title, expand_icon) = if c.state.expanded {
        ("Compact", Icon::ChevronDown)
    } else {
        ("Expand", Icon::ChevronUp)
    };
    let expand_btn = if compact {
        header_icon_btn("devtools-btn-expand", expand_title, expand_icon, HOVER_BG)
            .on_press(Browser::toggle_console_expand)
    } else {
        icon_chip(
            "devtools-btn-expand",
            expand_title,
            expand_icon,
            c.state.expanded,
        )
        .on_press(Browser::toggle_console_expand)
    };
    controls.child(expand_btn).child(
        header_icon_btn("devtools-close", "Close console", Icon::TabClose, 0x3b1d24)
            .on_press(Browser::close_console),
    )
}

fn header(s: &Browser, c: &Console, width: f32) -> (El, f32) {
    if width >= 960. {
        let mut bar = row()
            .w_full()
            .h(BAR)
            .px(6.)
            .center_y()
            .gap(2.)
            .fill(Color::srgb(BAR_COLOR));
        let dom_total = c.dom_nodes().len();
        let net_total = c.network_rows().len();
        let storage_total = c.storage.cookies.len()
            + c.storage.local_storage.len()
            + c.storage.session_storage.len()
            + c.storage.extensions.len();
        let files_total = c.files.page_resources.len() + c.files.extension_files.len();
        for tab in ConsoleTab::ALL {
            let count = match tab {
                ConsoleTab::Elements => Some(dom_total),
                ConsoleTab::Network => Some(net_total),
                ConsoleTab::Storage => Some(storage_total),
                ConsoleTab::Files => Some(files_total),
                _ => None,
            };
            bar = bar.child(tab_button(tab, c.state.tab == tab, count));
        }
        return (
            bar.child(el().grow(1.))
                .child(header_controls(s, c, width, false)),
            BAR,
        );
    }

    let top = row()
        .w_full()
        .h(COMPACT_ROW)
        .px(8.)
        .center_y()
        .gap(6.)
        .fill(Color::srgb(BAR_COLOR))
        .child(icon(tab_icon(c.state.tab), 12., Color::srgb(BLUE)))
        .child(label(c.state.tab.label(), 11.5, 600., FG))
        .child(el().grow(1.))
        .child(header_controls(s, c, width, true));
    let mut tabs_row = row()
        .w_full()
        .h(COMPACT_ROW)
        .px(4.)
        .center_y()
        .gap(1.)
        .fill(Color::srgb(BAR_COLOR));
    for tab in ConsoleTab::ALL {
        tabs_row = tabs_row.child(compact_tab_button(tab, c.state.tab == tab, width));
    }
    let stack = col()
        .w_full()
        .child(top)
        .child(el().w_full().h(1.).fill(Color::srgb(BORDER_SUBTLE)))
        .child(tabs_row);
    (stack, COMPACT_ROW * 2. + 1.)
}

fn console_toolbar(c: &Console, width: f32) -> El {
    let mut bar = row()
        .w_full()
        .h(SUBBAR)
        .px(8.)
        .center_y()
        .gap(5.)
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

    if !c.state.search_query.trim().is_empty() {
        let label_text = format!("find: \"{}\" ×", c.state.search_query.trim());
        bar = bar.child(
            icon_chip("devtools-search-active", &label_text, Icon::Search, true)
                .on_press(Browser::clear_console_search),
        );
    }

    bar = bar.child(el().grow(1.));
    if c.has_pending_eval() {
        bar = bar.child(mono("Evaluating…", 10.5, 500., CYAN));
    }
    if c.offset > 0 {
        bar = bar.child(
            chip("devtools-btn-follow", &format!("↓ {} new", c.offset), true)
                .on_press(|s: &mut Browser| s.console.follow()),
        );
    }
    if width >= 460. {
        for (key, name, command) in [
            ("devtools-btn-mem", "Mem", ":mem"),
            ("devtools-btn-tabs", "Tabs", ":tabs"),
            ("devtools-btn-ext", "Ext", ":ext"),
        ] {
            bar = bar.child(
                chip(key, name, false).on_press(move |s: &mut Browser| s.submit_console(command)),
            );
        }
        bar = bar.child(
            icon_chip("devtools-btn-copy", "Copy", Icon::Copy, false)
                .on_press(Browser::copy_console_logs),
        );
    }
    bar.child(
        chip("devtools-btn-clear", "Clear", false).on_press(|s: &mut Browser| s.console.clear()),
    )
}

fn entry_accent(entry: &DiagEntry) -> u32 {
    match (entry.verdict, entry.kind.as_str()) {
        (Verdict::Browser, _) => ROSE,
        (Verdict::Page, _) => AMBER,
        (_, "repl_in") => BLUE,
        (_, "repl_out") => GREEN,
        _ => BORDER,
    }
}

fn entry_line(row_idx: usize, entry: &DiagEntry, frame: usize, width: f32) -> El {
    let key = format!("devtools-log-{}-{frame}", entry.seq);
    if frame > 0 {
        let text = &entry.stack[frame - 1];
        return row()
            .key(key)
            .h(LINE)
            .w_full()
            .pl(28.)
            .pr(8.)
            .center_y()
            .fill(Color::srgb(BG_ALT))
            .child(mono(
                format!("at {}", &text[..text.floor_char_boundary(512)]),
                11.,
                400.,
                DIM,
            ));
    }
    let style = LogStyle::for_entry(entry);
    let accent = entry_accent(entry);
    let row_bg = match entry.verdict {
        Verdict::Browser => 0x1b1218,
        Verdict::Page => 0x1a1712,
        Verdict::Info if !row_idx.is_multiple_of(2) => BG_ALT,
        Verdict::Info => BG,
    };
    let copy_text = entry.message.clone();
    let mut bar = row()
        .key(key)
        .role("button")
        .label("Copy log entry")
        .h(LINE)
        .w_full()
        .pr(8.)
        .center_y()
        .gap(7.)
        .cursor(Cursor::Pointer)
        .fill(Color::srgb(row_bg))
        .hover(Color::srgb(HOVER_BG))
        .preserve_focus_on_press(true)
        .on_press(move |b: &mut Browser| b.copy_console_text(copy_text.clone(), "log entry"))
        .child(el().w(2.5).h_full().fill(Color::srgb(accent)))
        .child(
            row()
                .h(16.)
                .px(5.)
                .center_y()
                .radius(3.)
                .fill(Color::srgb(style.badge_bg))
                .child(mono(entry.verdict.as_str(), 9.5, 600., style.badge_fg)),
        );
    if width >= 560. {
        bar = bar.child(mono(style.meta, 10.5, 400., DIM).max_w(width * 0.36));
    } else {
        bar = bar.child(mono(format!("#{}", entry.tab_id), 10.5, 400., DIM));
    }
    let msg = &entry.message;
    bar.child(
        mono(
            &msg[..msg.floor_char_boundary(1024)],
            11.5,
            400.,
            style.msg_fg,
        )
        .min_w(0.)
        .grow(1.),
    )
}

fn logs(c: &Console, height: f32, width: f32) -> El {
    let visible = (height / LINE).floor().max(1.) as usize;
    let entries = c
        .entries
        .iter()
        .filter(|entry| c.state.matches_entry(entry));
    let count: usize = entries.clone().map(|e| 1 + e.stack.len()).sum();
    let max_offset = count.saturating_sub(visible);
    let mut list = col()
        .key("devtools-logs")
        .w_full()
        .h(height)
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
        let msg = if c.state.search_query.trim().is_empty() {
            "Evaluate JavaScript in the active tab or run :help (:dom · :net · :storage · :cache · :files · :ext)."
        } else {
            "No log entries match the active :find query. Click the search chip above or run :find to clear."
        };
        return list.px(12.).pt(12.).child(
            row()
                .key("devtools-logs-empty")
                .center_y()
                .gap(7.)
                .child(icon(Icon::Terminal, 13., Color::srgb(DIM)))
                .child(mono(msg, 11.5, 400., MUTED)),
        );
    }
    list = list.children(
        entries
            .flat_map(|e| (0..=e.stack.len()).map(move |frame| (e, frame)))
            .skip(max_offset.saturating_sub(c.offset))
            .take(visible)
            .enumerate()
            .map(|(i, (e, frame))| entry_line(i, e, frame, width)),
    );
    list
}

fn prompt(c: &Console, focused: bool) -> El {
    const HINT: &str =
        "Evaluate JavaScript or :help (:dom · :net · :perf · :storage · :cache · :files · :find)";
    let border_color = if focused { 0x3b82f6 } else { BORDER };
    let input = row()
        .key("devtools-input")
        .role("textbox")
        .label("Evaluate JavaScript")
        .w_full()
        .h(PROMPT_H - 6.)
        .px(10.)
        .center_y()
        .gap(6.)
        .radius(6.)
        .clip_x()
        .border(1., Color::srgb(border_color))
        .fill(Color::srgb(if focused { 0x0b0e14 } else { 0x11151e }))
        .child(mono("›", 14., 700., if focused { BLUE } else { MUTED }));
    let line = c.state.input.line();
    let field_box = if focused {
        let look = Look {
            size: 12.,
            height: 16.,
            text: FG,
            muted: DIM,
            accent: BLUE,
            focused: true,
        };
        input.child(line::field(line, Line::Console, &look, HINT))
    } else {
        let (text, color) = match c.state.input.preview() {
            Some(text) => (text, FG),
            None => (HINT, DIM),
        };
        input
            .cursor(Cursor::Text)
            .on_press(Browser::focus_console)
            .child(mono(text, 11.5, 400., color))
    };
    row()
        .w_full()
        .h(PROMPT_H)
        .px(8.)
        .center_y()
        .fill(Color::srgb(BAR_COLOR))
        .child(field_box)
}

pub(super) fn panel(s: &Browser, width: f32, height: f32, dock: ConsoleDock) -> El {
    let c = &s.console;
    let corners = match dock {
        ConsoleDock::Bottom => [0., 0., FRAME_RADIUS, FRAME_RADIUS],
        ConsoleDock::Top => [FRAME_RADIUS, FRAME_RADIUS, 0., 0.],
        ConsoleDock::Right => [0., FRAME_RADIUS, FRAME_RADIUS, 0.],
        ConsoleDock::Left => [FRAME_RADIUS, 0., 0., FRAME_RADIUS],
    };
    let (inner_w, inner_h) = if dock.is_horizontal() {
        ((width - HANDLE_W).max(0.), height)
    } else {
        (width, (height - HANDLE_H).max(0.))
    };
    let (hdr, hdr_h) = header(s, c, inner_w);
    let body_h = (inner_h - hdr_h - 1.).max(0.);
    let mut content = col().size(inner_w, inner_h).child(hdr).child(divider());

    match c.state.tab {
        ConsoleTab::Console => {
            let log_h = (body_h - SUBBAR - 1. - PROMPT_H - 1.).max(0.);
            content = content
                .child(console_toolbar(c, inner_w))
                .child(divider())
                .child(logs(c, log_h, inner_w))
                .child(divider())
                .child(prompt(
                    c,
                    s.console_focused()
                        && s.window_active
                        && !s.basic_interaction_blocked()
                        && !s.switcher_open(),
                ));
        }
        ConsoleTab::Elements => {
            content = content.child(inspect_view::elements_panel(c, body_h, inner_w));
        }
        ConsoleTab::Network => {
            content = content.child(inspect_view::network_panel(c, body_h, inner_w));
        }
        ConsoleTab::Performance => {
            content = content.child(performance::panel(s, body_h, inner_w));
        }
        ConsoleTab::Storage => {
            content = content.child(tabs_view::storage_panel(c, body_h, inner_w));
        }
        ConsoleTab::Cache => {
            content = content.child(tabs_view::cache_panel(c, body_h, inner_w));
        }
        ConsoleTab::Files => {
            content = content.child(tabs_view::files_panel(c, body_h, inner_w));
        }
    }

    let root = match dock {
        ConsoleDock::Bottom => col().child(horizontal_resize_handle()).child(content),
        ConsoleDock::Top => col().child(content).child(horizontal_resize_handle()),
        ConsoleDock::Right => row().child(vertical_resize_handle()).child(content),
        ConsoleDock::Left => row().child(content).child(vertical_resize_handle()),
    };
    root.key("devtools-panel")
        .size(width, height)
        .clip_corners(corners)
        .corners(corners)
        .border(1., Color::srgb(BORDER))
        .fill(Color::srgb(BG))
}

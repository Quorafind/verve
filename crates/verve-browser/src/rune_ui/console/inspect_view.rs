//! DevTools **Elements** (DOM Tree + visual CSS Box Model + Computed Styles with color swatches)
//! and **Network** (filterable request table + proportional Waterfall Timeline + Request Inspector).

use rune::{Color, Cursor, El, col, el, row};
use verve_browser::shell::{
    console::NetworkFilter,
    console_inspect::{
        BoxModel, ComputedStyleRow, DomNodeRow, NetworkRow, format_bytes, format_duration_ms,
        parse_css_rgb,
    },
    icons::ChromeIcon as Icon,
};

use super::super::icons::icon;
use super::super::view::label;
use super::tabs_view::{ROW_H, action_btn, apply_scroll, badge, empty_hint};
use super::view::{
    AMBER, BG, BG_ALT, BLUE, BORDER, BORDER_SUBTLE, CARD_BG, CYAN, DIM, FG, GREEN, HOVER_BG, MUTED,
    PURPLE, ROSE, SELECT_BG, SUBBAR, SUBBAR_COLOR, chip, divider, mono,
};
use super::{Browser, Console};

// ---------------------------------------------------------------------------
// Elements Tab (DOM Tree + Box Model + Computed Styles)
// ---------------------------------------------------------------------------

pub(super) fn elements_panel(c: &Console, height: f32, width: f32) -> El {
    let body_h = (height - SUBBAR - 1.).max(0.);
    col()
        .key("devtools-elements-panel")
        .w_full()
        .h(height)
        .child(elements_toolbar(c, width))
        .child(divider())
        .child(elements_body(c, body_h, width))
}

fn elements_toolbar(c: &Console, width: f32) -> El {
    let nodes = c.dom_nodes();
    let selected = c.selected_dom_node();
    let mut bar = row()
        .w_full()
        .h(SUBBAR)
        .px(8.)
        .center_y()
        .gap(6.)
        .fill(Color::srgb(SUBBAR_COLOR))
        .child(icon(Icon::Layers, 11.5, Color::srgb(BLUE)))
        .child(label(format!("DOM Tree ({})", nodes.len()), 11., 600., FG));
    if let Some(node) = selected
        && width >= 560.
    {
        bar = bar.child(
            row()
                .h(19.)
                .px(6.)
                .center_y()
                .radius(4.)
                .fill(Color::srgb(0x182130))
                .border(1., Color::srgb(BORDER))
                .child(mono(&node.selector, 10.5, 500., CYAN).max_w(260.)),
        );
    }
    bar = bar.child(el().grow(1.));
    if let Some(node) = selected {
        let sel_scroll = node.selector.clone();
        let sel_copy = node.selector.clone();
        let sel_log = node.selector.clone();
        let compact = width < 460.;
        bar = bar
            .child(
                action_btn(
                    "devtools-dom-scroll",
                    if compact { "Focus" } else { "Highlight" },
                    0x1b2b44,
                    BLUE,
                )
                .on_press(move |b: &mut Browser| b.highlight_console_dom_node(sel_scroll.clone())),
            )
            .child(
                action_btn(
                    "devtools-dom-copy-sel",
                    if compact { "Copy" } else { "Copy Selector" },
                    0x1e2533,
                    FG,
                )
                .on_press(move |b: &mut Browser| {
                    b.copy_console_text(sel_copy.clone(), "CSS selector");
                }),
            )
            .child(
                action_btn(
                    "devtools-dom-log",
                    if compact { "$0" } else { "Log $0" },
                    0x183329,
                    GREEN,
                )
                .on_press(move |b: &mut Browser| {
                    b.select_console_tab(verve_browser::shell::console::ConsoleTab::Console);
                    let encoded =
                        serde_json::to_string(&sel_log).unwrap_or_else(|_| "\"body\"".into());
                    b.submit_console(&format!(
                        "globalThis.$0 = document.querySelector({encoded}); $0 ? $0.outerHTML.slice(0, 220) : null"
                    ));
                }),
            );
    }
    bar
}

fn elements_body(c: &Console, height: f32, width: f32) -> El {
    let nodes = c.dom_nodes();
    if nodes.is_empty() {
        return empty_hint(
            "No DOM elements captured yet. Click Refresh on any web page to inspect its live DOM tree.",
        );
    }
    if width >= 660. {
        let tree_w = (width * 0.54).floor();
        let insp_w = (width - tree_w - 1.).max(0.);
        return row()
            .w_full()
            .h(height)
            .child(dom_tree_list(c, nodes, height, tree_w))
            .child(el().w(1.).h_full().fill(Color::srgb(BORDER)))
            .child(dom_inspector_pane(c, height, insp_w));
    }
    if height >= 360. {
        let tree_h = (height * 0.52).floor();
        let insp_h = (height - tree_h - 1.).max(0.);
        return col()
            .w_full()
            .h(height)
            .child(dom_tree_list(c, nodes, tree_h, width))
            .child(divider())
            .child(dom_inspector_pane(c, insp_h, width));
    }
    dom_tree_list(c, nodes, height, width)
}

fn dom_tree_list(c: &Console, nodes: &[DomNodeRow], height: f32, width: f32) -> El {
    let visible = (height / ROW_H).floor().max(1.) as usize;
    let total = nodes.len();
    let max_scroll = total.saturating_sub(visible);
    let offset = c.elements_scroll.min(max_scroll);

    let mut list = col()
        .key("devtools-dom-tree")
        .w(width)
        .h(height)
        .clip_y()
        .on_wheel(move |s: &mut Browser, e, tx| {
            if !e.cancelled {
                let c = &mut s.console;
                apply_scroll(&mut c.elements_scroll, &mut c.tab_wheel, e.dy, max_scroll);
                tx.instant();
            }
            true
        });

    for (i, node) in nodes.iter().skip(offset).take(visible).enumerate() {
        let idx = offset + i;
        let selected = c.selected_dom == idx;
        list = list.child(dom_tree_row(idx, node, selected));
    }
    list
}

fn dom_tree_row(idx: usize, node: &DomNodeRow, selected: bool) -> El {
    let indent = (node.depth as f32 * 13.).min(130.);
    let row_bg = if selected {
        SELECT_BG
    } else if idx.is_multiple_of(2) {
        BG
    } else {
        BG_ALT
    };
    let chevron = if node.child_count > 0 { "▾" } else { "·" };
    let mut r = row()
        .key(format!("devtools-dom-node-{idx}"))
        .role("button")
        .label(node.selector.clone())
        .w_full()
        .h(ROW_H)
        .pr(8.)
        .center_y()
        .gap(3.)
        .cursor(Cursor::Pointer)
        .fill(Color::srgb(row_bg))
        .hover(Color::srgb(if selected { SELECT_BG } else { HOVER_BG }))
        .preserve_focus_on_press(true)
        .on_press(move |b: &mut Browser| b.select_console_dom_node(idx))
        .child(
            el().w(2.5)
                .h_full()
                .fill(Color::srgb(if selected { BLUE } else { row_bg })),
        )
        .child(el().w(indent + 4.))
        .child(
            mono(
                chevron,
                10.,
                600.,
                if node.child_count > 0 { MUTED } else { DIM },
            )
            .w(9.),
        )
        .child(mono(format!("<{}", node.tag), 11.5, 600., BLUE));

    if !node.id.is_empty() {
        r = r.child(mono(format!("#{}", node.id), 11., 500., AMBER));
    }
    if !node.classes.is_empty() {
        let cls = format!(".{}", node.classes.join("."));
        r = r.child(mono(cls, 11., 400., CYAN).max_w(160.));
    }
    if !node.attrs.is_empty() {
        r = r.child(mono(&node.attrs, 10.5, 400., PURPLE).max_w(130.));
    }
    r = r.child(mono(">", 11.5, 500., DIM));
    if !node.text.is_empty() {
        r = r.child(mono(&node.text, 10.5, 400., MUTED).min_w(0.).grow(1.));
    } else if node.box_model.width > 0. && node.box_model.height > 0. {
        r = r.child(el().grow(1.)).child(mono(
            format!("{:.0}×{:.0}", node.box_model.width, node.box_model.height),
            9.5,
            400.,
            DIM,
        ));
    }
    r
}

fn dom_inspector_pane(c: &Console, height: f32, width: f32) -> El {
    let Some(node) = c.selected_dom_node() else {
        return col()
            .key("devtools-dom-inspector")
            .w(width)
            .h(height)
            .child(empty_hint(
                "Select a DOM element on the left to inspect its Box Model & Computed Styles.",
            ));
    };
    let box_h = 118.;
    let styles_h = (height - box_h - 24.).max(0.);
    col()
        .key("devtools-dom-inspector")
        .w(width)
        .h(height)
        .fill(Color::srgb(0x0c0f15))
        .child(box_model_section(&node.box_model, box_h))
        .child(divider())
        .child(
            row()
                .w_full()
                .h(23.)
                .px(10.)
                .center_y()
                .fill(Color::srgb(SUBBAR_COLOR))
                .child(label(
                    format!("Computed Styles ({})", node.styles.len()),
                    10.5,
                    600.,
                    MUTED,
                )),
        )
        .child(computed_styles_list(c, &node.styles, styles_h))
}

fn fmt_side(v: f32) -> String {
    if v.abs() < 0.05 {
        "—".to_owned()
    } else {
        format!("{v:.0}")
    }
}

fn box_model_section(bm: &BoxModel, height: f32) -> El {
    let content_label = format!("{:.0} × {:.0}", bm.width, bm.height);
    let content_box = row()
        .px(10.)
        .h(24.)
        .center()
        .radius(3.)
        .border(1., Color::srgb(0x3b82f6))
        .fill(Color::srgb(0x1a3154))
        .child(mono(content_label, 10.5, 600., FG));

    let padding_box = col()
        .px(10.)
        .py(3.)
        .center()
        .radius(4.)
        .border(1., Color::srgb(0x2f6b47))
        .fill(Color::srgb(0x142c20))
        .child(mono(fmt_side(bm.padding[0]), 9., 500., GREEN))
        .child(
            row()
                .center_y()
                .gap(8.)
                .child(mono(fmt_side(bm.padding[3]), 9., 500., GREEN))
                .child(content_box)
                .child(mono(fmt_side(bm.padding[1]), 9., 500., GREEN)),
        )
        .child(mono(fmt_side(bm.padding[2]), 9., 500., GREEN));

    let margin_box = col()
        .px(12.)
        .py(3.)
        .center()
        .radius(5.)
        .border(1., Color::srgb(0x6b4e24))
        .fill(Color::srgb(0x241c12))
        .child(
            row()
                .gap(10.)
                .center_y()
                .child(mono("margin", 8.5, 600., AMBER))
                .child(mono(fmt_side(bm.margin[0]), 9., 500., AMBER)),
        )
        .child(
            row()
                .center_y()
                .gap(8.)
                .child(mono(fmt_side(bm.margin[3]), 9., 500., AMBER))
                .child(padding_box)
                .child(mono(fmt_side(bm.margin[1]), 9., 500., AMBER)),
        )
        .child(mono(fmt_side(bm.margin[2]), 9., 500., AMBER));

    col()
        .key("devtools-box-model")
        .w_full()
        .h(height)
        .px(10.)
        .py(6.)
        .center()
        .child(margin_box)
}

fn computed_styles_list(c: &Console, styles: &[ComputedStyleRow], height: f32) -> El {
    let visible = (height / 21.).floor().max(1.) as usize;
    let total = styles.len();
    let max_scroll = total.saturating_sub(visible);
    let offset = c.styles_scroll.min(max_scroll);

    let mut list = col()
        .key("devtools-computed-styles")
        .w_full()
        .h(height)
        .clip_y()
        .on_wheel(move |s: &mut Browser, e, tx| {
            if !e.cancelled {
                let c = &mut s.console;
                apply_scroll(&mut c.styles_scroll, &mut c.tab_wheel, e.dy, max_scroll);
                tx.instant();
            }
            true
        });

    if styles.is_empty() {
        return list.child(empty_hint("No non-default computed styles reported."));
    }
    for (i, st) in styles.iter().skip(offset).take(visible).enumerate() {
        let idx = offset + i;
        let swatch = parse_css_rgb(&st.value);
        let row_bg = if idx.is_multiple_of(2) {
            0x0c0f15
        } else {
            0x11151e
        };
        let mut r = row()
            .key(format!("devtools-style-row-{idx}"))
            .w_full()
            .h(21.)
            .px(10.)
            .center_y()
            .gap(6.)
            .fill(Color::srgb(row_bg))
            .child(mono(&st.name, 10.5, 500., PURPLE).w(128.));
        if let Some(rgb) = swatch {
            r = r.child(
                el().size(10., 10.)
                    .radius(2.)
                    .border(1., Color::srgb(0x475569))
                    .fill(Color::srgb(rgb)),
            );
        }
        r = r.child(mono(&st.value, 10.5, 400., FG).min_w(0.).grow(1.));
        list = list.child(r);
    }
    list
}

// ---------------------------------------------------------------------------
// Network Tab (Resource Timing Waterfall + Request Inspector)
// ---------------------------------------------------------------------------

pub(super) fn network_panel(c: &Console, height: f32, width: f32) -> El {
    let all = c.network_rows();
    let filtered: Vec<(usize, &NetworkRow)> = all
        .iter()
        .enumerate()
        .filter(|(_, r)| c.state.network_filter.matches_kind(&r.kind))
        .collect();
    let selected = c
        .selected_network
        .and_then(|idx| all.get(idx))
        .filter(|r| c.state.network_filter.matches_kind(&r.kind));
    let detail_h = if selected.is_some() { 54. } else { 0. };
    let list_h = (height - SUBBAR - 1. - 22. - detail_h).max(0.);
    let mut panel = col()
        .key("devtools-network-panel")
        .w_full()
        .h(height)
        .child(network_toolbar(c, &filtered, width))
        .child(divider())
        .child(network_header(width))
        .child(network_rows(c, &filtered, list_h, width));
    if let Some(req) = selected {
        panel = panel
            .child(divider())
            .child(network_detail_bar(req, detail_h - 1.));
    }
    panel
}

fn network_toolbar(c: &Console, filtered: &[(usize, &NetworkRow)], width: f32) -> El {
    let total_bytes: u64 = filtered.iter().map(|(_, r)| r.transfer_bytes).sum();
    let finish_ms = filtered
        .iter()
        .map(|(_, r)| r.start_ms + r.duration_ms)
        .fold(0.0_f64, f64::max);

    let mut bar = row()
        .w_full()
        .h(SUBBAR)
        .px(8.)
        .center_y()
        .gap(4.)
        .fill(Color::srgb(SUBBAR_COLOR));
    for filter in NetworkFilter::ALL {
        bar = bar.child(
            chip(
                &format!("devtools-net-{}", filter.label()),
                filter.label(),
                c.state.network_filter == filter,
            )
            .on_press(move |b: &mut Browser| b.select_network_filter(filter)),
        );
    }
    bar = bar.child(el().grow(1.));
    if width >= 540. {
        bar = bar.child(mono(
            format!(
                "{} req · {} · {}",
                filtered.len(),
                format_bytes(total_bytes),
                format_duration_ms(finish_ms)
            ),
            10.5,
            500.,
            MUTED,
        ));
    }
    bar
}

fn network_header(width: f32) -> El {
    let mut hdr = row()
        .w_full()
        .h(22.)
        .px(10.)
        .center_y()
        .gap(8.)
        .fill(Color::srgb(0x131822))
        .child(label("Status", 10., 600., DIM).w(46.))
        .child(label("Type", 10., 600., DIM).w(48.))
        .child(label("Name", 10., 600., DIM).min_w(0.).grow(1.))
        .child(label("Size", 10., 600., DIM).w(66.))
        .child(label("Time", 10., 600., DIM).w(58.));
    if width >= 660. {
        hdr = hdr.child(label("Waterfall", 10., 600., DIM).w(180.));
    }
    hdr
}

fn network_rows(c: &Console, filtered: &[(usize, &NetworkRow)], height: f32, width: f32) -> El {
    let visible = (height / ROW_H).floor().max(1.) as usize;
    let total = filtered.len();
    let max_scroll = total.saturating_sub(visible);
    let offset = c.network_scroll.min(max_scroll);

    let mut list = col()
        .key("devtools-network-list")
        .w_full()
        .h(height)
        .clip_y()
        .on_wheel(move |s: &mut Browser, e, tx| {
            if !e.cancelled {
                let c = &mut s.console;
                apply_scroll(&mut c.network_scroll, &mut c.tab_wheel, e.dy, max_scroll);
                tx.instant();
            }
            true
        });

    if total == 0 {
        return list.child(empty_hint(
            "No matching network requests captured. Reload or click Refresh to inspect timings.",
        ));
    }

    let max_end = filtered
        .iter()
        .map(|(_, r)| r.start_ms + r.duration_ms)
        .fold(1.0_f64, f64::max);

    for (vis_idx, &(orig_idx, req)) in filtered.iter().skip(offset).take(visible).enumerate() {
        let selected = c.selected_network == Some(orig_idx);
        list = list.child(network_row(
            offset + vis_idx,
            orig_idx,
            req,
            max_end,
            selected,
            width >= 660.,
        ));
    }
    list
}

fn network_row(
    vis_idx: usize,
    orig_idx: usize,
    req: &NetworkRow,
    max_end: f64,
    selected: bool,
    show_waterfall: bool,
) -> El {
    let (st_bg, st_fg, st_txt) = match req.status {
        200..=299 => (0x163326, GREEN, req.status.to_string()),
        300..=399 => (0x1b2b44, BLUE, req.status.to_string()),
        400..=499 => (0x3b2d18, AMBER, req.status.to_string()),
        500..=599 => (0x3b1d24, ROSE, req.status.to_string()),
        _ => (0x242b36, MUTED, "MEM".to_owned()),
    };
    let (k_bg, k_fg) = match req.kind.as_str() {
        "DOC" => (0x1b2a3d, BLUE),
        "CSS" => (0x281e42, PURPLE),
        "JS" => (0x3b2d18, AMBER),
        "FETCH" | "XHR" => (0x16332e, CYAN),
        "IMG" => (0x163326, GREEN),
        _ => (0x242b36, MUTED),
    };
    let row_bg = if selected {
        SELECT_BG
    } else if vis_idx.is_multiple_of(2) {
        BG
    } else {
        BG_ALT
    };
    let size_txt = if req.transfer_bytes > 0 {
        format_bytes(req.transfer_bytes)
    } else if req.decoded_bytes > 0 {
        format_bytes(req.decoded_bytes)
    } else {
        "cached".to_owned()
    };
    let mut r = row()
        .key(format!("devtools-net-row-{orig_idx}"))
        .role("button")
        .label(req.short_name.clone())
        .w_full()
        .h(ROW_H)
        .px(10.)
        .center_y()
        .gap(8.)
        .cursor(Cursor::Pointer)
        .fill(Color::srgb(row_bg))
        .hover(Color::srgb(if selected { SELECT_BG } else { HOVER_BG }))
        .preserve_focus_on_press(true)
        .on_press(move |b: &mut Browser| b.select_console_network_row(orig_idx))
        .child(row().w(46.).child(badge(&st_txt, st_bg, st_fg)))
        .child(row().w(48.).child(badge(&req.kind, k_bg, k_fg)))
        .child(mono(&req.short_name, 11.5, 500., FG).min_w(0.).grow(1.))
        .child(mono(size_txt, 10.5, 400., MUTED).w(66.))
        .child(mono(format_duration_ms(req.duration_ms), 10.5, 500., CYAN).w(58.));

    if show_waterfall {
        let start_frac = (req.start_ms / max_end).clamp(0.0, 0.94) as f32;
        let dur_frac = (req.duration_ms / max_end).clamp(0.04, 1.0 - start_frac as f64) as f32;
        let tail_frac = (1.0 - start_frac - dur_frac).max(0.0);
        r = r.child(
            row()
                .w(180.)
                .h(10.)
                .px(2.)
                .center_y()
                .radius(3.)
                .fill(Color::srgb(0x131924))
                .border(1., Color::srgb(BORDER_SUBTLE))
                .child(el().h_full().grow(start_frac))
                .child(el().h(6.).radius(2.).grow(dur_frac).fill(Color::srgb(k_fg)))
                .child(el().h_full().grow(tail_frac)),
        );
    }
    r
}

fn network_detail_bar(req: &NetworkRow, height: f32) -> El {
    let url_copy = req.name.clone();
    col()
        .key("devtools-net-detail")
        .w_full()
        .h(height)
        .px(10.)
        .py(6.)
        .gap(4.)
        .fill(Color::srgb(CARD_BG))
        .child(
            row()
                .w_full()
                .center_y()
                .gap(8.)
                .child(badge(&req.kind, 0x1b2a3d, BLUE))
                .child(mono(&req.name, 11., 500., FG).min_w(0.).grow(1.))
                .child(
                    action_btn("devtools-net-copy-url", "Copy URL", 0x1e2533, FG).on_press(
                        move |b: &mut Browser| b.copy_console_text(url_copy.clone(), "request URL"),
                    ),
                ),
        )
        .child(
            row()
                .w_full()
                .center_y()
                .gap(14.)
                .child(mono(format!("status {}", req.status), 10., 500., GREEN))
                .child(mono(
                    format!("initiator {}", req.initiator),
                    10.,
                    400.,
                    MUTED,
                ))
                .child(mono(
                    format!(
                        "transfer {} · decoded {}",
                        format_bytes(req.transfer_bytes),
                        format_bytes(req.decoded_bytes)
                    ),
                    10.,
                    400.,
                    MUTED,
                ))
                .child(mono(
                    format!(
                        "start {} · duration {}",
                        format_duration_ms(req.start_ms),
                        format_duration_ms(req.duration_ms)
                    ),
                    10.,
                    500.,
                    CYAN,
                )),
        )
}

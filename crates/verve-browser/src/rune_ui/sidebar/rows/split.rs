//! 分屏是单个滚动项。每个成员独立命中，侧栏宽度不受网页分隔条影响。
use super::{Browser, ITEM_HEIGHT, Theme, drag, label, leading, tab_actions};
use rune::{Color, El, el, row};
use verve_browser::shell::sidebar::SplitRow;

pub(super) fn render(s: &Browser, t: Theme, group: SplitRow, width: f32) -> El {
    let mut strip = row()
        .key("split-row")
        .role("group")
        .label("Split view")
        .grow(1.)
        .min_w(0.)
        .h(ITEM_HEIGHT)
        .px(2.)
        .center_y()
        .radius(10.);
    strip = if group.active(&s.model()) {
        strip
            .fill(Color::srgb(t.tab_active))
            .shadow(1., 3., Color::BLACK.alpha(0.07))
    } else {
        strip.fill(Color::srgb(t.text).alpha(0.065))
    };
    for (at, &i) in group.members().iter().enumerate() {
        if at > 0 {
            strip = strip.child(el().size(1., 16.).fill(Color::srgb(t.muted).alpha(0.22)));
        }
        strip = strip.child(cell(s, t, i, group, width));
    }
    row().w_full().pl(group.indent()).child(strip)
}

fn cell(s: &Browser, t: Theme, i: usize, group: SplitRow, panel_width: f32) -> El {
    let tab = &s.tabs[i];
    let id = tab.meta.id;
    let active = s.model().sidebar_active(i);
    let full_title = tab.display_title(&s.workspace);
    let help = &full_title[..full_title.floor_char_boundary(1024)];
    let width = group.cell_width(panel_width);
    let icon_only = width < 38.;
    let mut line = tab_actions(row(), s, i, help)
        .key(format!("tab-{id}"))
        .role("button")
        .help(help.to_owned())
        .w(width)
        .min_w(0.)
        .h(ITEM_HEIGHT - 4.)
        .center_y()
        .px(5.)
        .gap(4.)
        .radius(8.)
        .hover(Color::srgb(t.accent).alpha(0.17));
    if active {
        line = line.fill(Color::srgb(t.accent).alpha(0.13));
    }
    if icon_only {
        line = line.center();
    }
    if icon_only || group.show_icon(panel_width) {
        line = line.child(leading(s, t, i, active, false));
    }
    if !icon_only {
        // 宽度不足时保留首尾，同一站点的不同文档编号仍可区分。
        line = line.child(
            label(help, 12.5, if active { 550. } else { 440. }, t.text)
                .key(format!("split-title-{id}"))
                .truncate_middle(),
        );
    }
    drag::segment(
        drag::source(line, t, id, panel_width - 2. * super::GUTTER),
        s,
        t,
        id,
        width,
    )
}

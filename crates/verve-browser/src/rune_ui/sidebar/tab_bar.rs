//! 展示当前空间全部可切换标签。横向虚拟列表只借用会话元数据，激活和拖分屏
//! 沿用普通标签的命令和窗口作用域，不创建第二个页面实例。
use std::rc::Rc;

use rune::{Color, El, row};
use verve_browser::shell::layout::truncate_title;

use super::{Action, Browser, Icon, Mode, TOP_ROW_HEIGHT, Theme, action_button, drag, label, rows};

const GAP: f32 = 4.;
const PADDING: f32 = 6.;
const NEW_SIZE: f32 = 26.;

fn tab_width(width: f32, count: usize) -> f32 {
    ((width - 2. * PADDING - NEW_SIZE) / count.max(1) as f32 - GAP).clamp(110., 224.)
}

fn item(s: &Browser, t: Theme, index: usize, width: f32) -> El {
    let tab = &s.tabs[index];
    let id = tab.meta.id;
    let active = s.model().sidebar_active(index);
    let title = truncate_title(tab.display_title(&s.workspace), 256);
    let mut line = rows::tab_actions(row(), s, index, &title)
        .key(format!("tabBar-tab-{id}"))
        .role("tab")
        .focus_selected(active)
        .help(title.clone())
        .size(width, 32.)
        .center_y()
        .radius(9.)
        .pl(10.)
        .pr(6.)
        .gap(6.)
        .child(rows::leading(s, t, index, active, false))
        .child(
            label(title, 13., if active { 510. } else { 440. }, t.text)
                .min_w(0.)
                .grow(1.)
                .shrink(),
        )
        .child(
            action_button(
                t,
                format!("tabBar-close-{id}"),
                "Close tab",
                Icon::TabClose,
                Action::Close(id),
            )
            .size(20., 20.),
        );
    if active {
        line = line
            .fill(Color::srgb(t.tab_active))
            .shadow(1., 3., Color::BLACK.alpha(0.07));
    } else {
        line = line.hover(Color::srgb(t.tab_hover));
    }
    row()
        .size(width, TOP_ROW_HEIGHT)
        .center_y()
        .child(drag::source(line, t, id, width))
}

pub(super) fn horizontal(s: &Browser, t: Theme, width: f32) -> El {
    let model = s.model();
    let indices = Rc::new(model.current_indices());
    let cell = tab_width(width, indices.len());
    let selected = indices
        .iter()
        .find(|&&i| model.sidebar_active(i))
        .map(|&i| format!("tabBar-item-{}", s.tabs[i].meta.id));
    let keys = Rc::clone(&indices);
    let list = row()
        .key("tab-list")
        .role("tablist")
        .label("Open tabs")
        .w(0.)
        .grow(1.)
        .min_w(0.)
        .h_full()
        .scroll_x()
        .child(
            row()
                .key("tab-columns")
                .gap(GAP)
                .h_full()
                .virtual_cols(
                    indices.len(),
                    cell,
                    move |s: &Browser, i| format!("tabBar-item-{}", s.tabs[keys[i]].meta.id).into(),
                    move |s: &Browser, i| item(s, t, indices[i], cell),
                )
                .reveal_selected(true)
                .virtual_selected_row(selected.as_deref()),
        );
    row()
        .w_full()
        .h(TOP_ROW_HEIGHT)
        .px(PADDING)
        .center_y()
        .gap(GAP)
        .child(list)
        .child(action_button(
            t,
            "tabBar-new",
            "New tab",
            Icon::Plus,
            Action::Mode(Mode::Search),
        ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_tabs_scroll_and_keep_the_new_tab_button_outside() {
        let width = 196.;
        let cell = tab_width(width, 2);
        assert_eq!(cell, 110.);
        assert!(cell + NEW_SIZE + GAP + 2. * PADDING <= width);
        assert_eq!(tab_width(1200., 0), 224.);
        assert_eq!(tab_width(1200., 1), 224.);
        assert_eq!(tab_width(1200., 5000), 110.);
        let all = 6. * (tab_width(1200., 6) + GAP) + NEW_SIZE + 2. * PADDING;
        assert!((all - 1200.).abs() < 0.01);
    }
}

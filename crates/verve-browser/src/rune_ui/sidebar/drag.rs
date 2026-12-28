//! Rune 可跨窗口拖动，但标签 ID 的作用域仅限当前窗口。
use std::sync::Arc;

use super::{Action, Browser, Icon, Section, Theme, icon, label};
use rune::{Color, DragPayload, El, PointerEvent, el, row};
use verve_browser::shell::{
    layout::{TitlebarStyle as Bar, truncate_title},
    sidebar::{ITEM_HEIGHT, TabDrop, tab_drop},
    tabs::{TabInfo, move_tab_to_slot},
};
use verve_browser::workspace::Tier;

#[derive(Default)]
pub(crate) struct Sidebar {
    window: Arc<()>,
    highlight: Option<Highlight>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Highlight {
    Section(Section, Option<u64>),
    Tab(u64, TabDrop),
}

struct Dragged {
    window: Arc<()>,
    space: u64,
    profile: u64,
    id: u64,
}

fn scoped_index(s: &Browser, id: u64) -> Option<usize> {
    s.model()
        .scoped_index(id)
        .filter(|&i| !matches!(s.tabs[i].meta().tier, Tier::Peek { .. }))
}

pub(crate) fn dragged_tab(s: &Browser, payload: &DragPayload) -> Option<u64> {
    let drag = payload.downcast_ref::<Dragged>()?;
    let space = s.workspace.current();
    if !Arc::ptr_eq(&drag.window, &s.sidebar.window)
        || drag.space != space.id
        || drag.profile != space.profile
    {
        return None;
    }
    scoped_index(s, drag.id).map(|_| drag.id)
}

pub(super) fn source(line: El, t: Theme, id: u64, width: f32) -> El {
    line.on_drag_payload(move |s: &Browser| {
        scoped_index(s, id)?;
        let space = s.workspace.current();
        Some(DragPayload::new(Dragged {
            window: s.sidebar.window.clone(),
            space: space.id,
            profile: space.profile,
            id,
        }))
    })
    .drag_preview(move |s: &Browser| {
        let Some(i) = scoped_index(s, id) else {
            return el();
        };
        let name = truncate_title(s.tabs[i].display_title(&s.workspace), Bar::MAX_TITLE_CHARS);
        row()
            .w(width)
            .h(ITEM_HEIGHT)
            .center_y()
            .gap(7.)
            .px(9.)
            .radius(8.)
            .fill(Color::srgb(t.tab_active))
            .shadow(2., 6., Color::BLACK.alpha(0.15))
            .child(icon(Icon::Globe, 15., Color::srgb(t.accent)))
            .child(label(name, 13., 500., t.text).min_w(0.).shrink())
    })
    .on_payload_drag_end(|b: &mut Browser, _, _| {
        b.sidebar.highlight = None;
        b.panes.clear_drop();
    })
}

pub(super) fn section(
    mut line: El,
    s: &Browser,
    t: Theme,
    section: Section,
    folder: Option<u64>,
) -> El {
    let highlight = Highlight::Section(section, folder);
    if s.sidebar.highlight == Some(highlight) {
        line = line.fill(Color::srgb(t.tab_hover));
    }
    line.accepts_payload(|s: &Browser, payload| dragged_tab(s, payload).is_some())
        .on_payload_hover(move |b: &mut Browser, e, _| {
            if e.point().is_some() {
                b.sidebar.highlight = Some(highlight);
            } else if b.sidebar.highlight == Some(highlight) {
                b.sidebar.highlight = None;
            }
        })
        .on_payload_drop(move |b: &mut Browser, payload, _, _| {
            b.sidebar.highlight = None;
            let Some(id) = dragged_tab(b, payload) else {
                return;
            };
            if let Some(action) = b.model().section_drop(id, section, folder) {
                b.command(action);
            }
        })
}

fn placement(s: &Browser, p: PointerEvent, segment: bool) -> TabDrop {
    if segment {
        // 一段内上下边缘也用于分屏重排，不能误改成员的文件夹或固定状态。
        return TabDrop::Split {
            left: p.x < p.w * 0.5,
        };
    }
    tab_drop(
        [p.x, p.y],
        [p.w, p.h],
        s.model().peek_parent().is_none() && !s.fullscreen && !s.is_little(),
    )
}

pub(super) fn tab(line: El, s: &Browser, t: Theme, id: u64, width: f32) -> El {
    target(line, s, t, id, width, false)
}

pub(super) fn segment(line: El, s: &Browser, t: Theme, id: u64, width: f32) -> El {
    target(line, s, t, id, width, true)
}

fn highlight_target(mut line: El, s: &Browser, t: Theme, id: u64, width: f32, segment: bool) -> El {
    if let Some(Highlight::Tab(host, position)) = s.sidebar.highlight
        && host == id
    {
        let height = if segment {
            ITEM_HEIGHT - 4.
        } else {
            ITEM_HEIGHT
        };
        let marker = match position {
            TabDrop::Split { left } if segment => {
                line = line.fill(Color::srgb(t.tab_hover));
                el().absolute(if left { 0. } else { width - 3. }, 1.)
                    .size(3., height - 2.)
            }
            TabDrop::Split { left } => {
                let x = if left { 0. } else { width - 3. };
                line = line.fill(Color::srgb(t.tab_hover)).child(
                    el().absolute(
                        if left { 6. } else { width - 24. },
                        (ITEM_HEIGHT - 18.) / 2.,
                    )
                    .size(18., 18.)
                    .center()
                    .radius(4.)
                    .fill(Color::srgb(t.tab_active))
                    .child(icon(Icon::Split, 14., Color::srgb(t.accent))),
                );
                el().absolute(x, 1.).size(3., ITEM_HEIGHT - 2.)
            }
            TabDrop::Before => el().absolute(0., 0.).size(width, 2.),
            TabDrop::After => el().absolute(0., ITEM_HEIGHT - 2.).size(width, 2.),
        };
        line = line.child(marker.radius(1.).fill(Color::srgb(t.accent)));
    }
    line
}

fn target(line: El, s: &Browser, t: Theme, id: u64, width: f32, segment: bool) -> El {
    let line = highlight_target(line, s, t, id, width, segment);
    line.accepts_payload(move |s: &Browser, payload| {
        dragged_tab(s, payload).is_some_and(|src| {
            if segment {
                !s.is_little() && s.model().can_drop_on_pane(id, src)
            } else {
                src != id
            }
        })
    })
    .on_payload_hover(move |b: &mut Browser, e, _| {
        if let Some(p) = e.point() {
            b.sidebar.highlight = Some(Highlight::Tab(id, placement(b, p, segment)));
        } else if matches!(b.sidebar.highlight, Some(Highlight::Tab(host, _)) if host == id) {
            b.sidebar.highlight = None;
        }
    })
    .on_payload_drop(move |b: &mut Browser, payload, p, tx| {
        b.sidebar.highlight = None;
        let Some(src) = dragged_tab(b, payload).filter(|&src| src != id) else {
            return;
        };
        let Some(host) = scoped_index(b, id) else {
            return;
        };
        if segment && !b.model().can_drop_on_pane(id, src) {
            return;
        }
        let position = placement(b, p, segment);
        if let TabDrop::Split { left } = position {
            // 网页事件按最终视口分发。窗口重排不能在松手后继续滑过相邻窗格。
            tx.instant();
            b.split_with(id, src, left);
            return;
        }
        let tier = b.tabs[host].meta().tier;
        b.command(Action::Tier(src, tier));
        // 改变层级时可能关闭 Peek 或取消收藏，重新校验索引与目标层级。
        if let (Some(from), Some(to)) = (scoped_index(b, src), scoped_index(b, id))
            && b.tabs[from].meta().tier == tier
            && b.tabs[to].meta().tier == tier
            && move_tab_to_slot(
                &mut b.tabs,
                &mut b.active,
                from,
                to + usize::from(position == TabDrop::After),
            )
        {
            b.persist_workspace();
        }
    })
}

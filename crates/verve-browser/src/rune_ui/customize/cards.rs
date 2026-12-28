//! 卡片和追加区分别命中，滚动到末尾之前也能将组件移至列尾。
use super::*;

fn dots(t: Theme) -> El {
    let mut grip = el().size(7., 12.);
    for x in [0., 4.] {
        for y in [0., 5., 10.] {
            grip = grip.child(
                el().absolute(x, y)
                    .size(2., 2.)
                    .radius(1.)
                    .fill(Color::srgb(t.muted)),
            );
        }
    }
    grip
}

fn source(s: &Browser, payload: &DragPayload) -> Option<Source> {
    if s.layout_editor.menu.is_some() || !s.layout_editor.editing() {
        return None;
    }
    s.layout_ui.source(payload)
}

fn draggable(node: El, t: Theme, item: Source) -> El {
    let (title, image) = match item {
        Source::Card(c) => (c.label(), Icon::for_component(c)),
        Source::Sidebar(Dock::Right) => (Dock::Right.label(), Icon::SidebarRight),
        Source::Sidebar(side) => (side.label(), Icon::Sidebar),
    };
    let accent = Color::srgb(t.accent);
    node.cursor(Cursor::Grab)
        .on_drag_payload(move |s: &Browser| {
            (s.layout_editor.editing() && s.layout_editor.menu.is_none())
                .then(|| s.layout_ui.payload(item))
        })
        .drag_preview(move |_: &Browser| {
            row()
                .size(146., CARD_HEIGHT)
                .px(10.)
                .gap(8.)
                .center_y()
                .radius(8.)
                .fill(Color::srgb(t.toolbar))
                .border(1., accent)
                .shadow(3., 10., Color::BLACK.alpha(0.18))
                .child(icon(image, 15., accent))
                .child(label(title, 13., 520., t.text))
        })
        .on_payload_drag_end(|b: &mut Browser, _, _| b.layout_ui.highlight = None)
}

// 卡片和追加区对整栏载荷返回 false，Rune 会继续向上查找到本列。
// 因此标题、子卡片、滚动区和留白都命中相同的交换动作。
fn sidebar_target(mut panel: El, s: &Browser, side: Dock, t: Theme) -> El {
    let marker = Highlight::Sidebar(side);
    if s.layout_ui.highlight == Some(marker) {
        let accent = Color::srgb(t.accent);
        panel = panel.border(1., accent).fill(accent.alpha(0.14));
    }
    panel
        .accepts_payload(move |s: &Browser, payload| {
            source(s, payload)
                .and_then(|item| item.swap(side))
                .is_some()
        })
        .on_payload_hover(move |b: &mut Browser, event, _| {
            if event.point().is_some() {
                b.layout_ui.highlight = Some(marker);
            } else if b.layout_ui.highlight == Some(marker) {
                b.layout_ui.highlight = None;
            }
        })
        .on_payload_drop(move |b: &mut Browser, payload, _, tx| {
            b.layout_ui.highlight = None;
            if let Some(edit) = source(b, payload).and_then(|item| item.swap(side)) {
                tx.instant();
                b.apply_layout(edit);
            }
        })
}

fn target(node: El, dest: Target) -> El {
    node.accepts_payload(move |s: &Browser, payload| {
        let Some(Source::Card(c)) = source(s, payload) else {
            return false;
        };
        dest.anchor != Some(c)
    })
    .on_payload_hover(move |b: &mut Browser, event, _| {
        if let Some(p) = event.point() {
            b.layout_ui.highlight = Some(Highlight::Slot(dest, dest.after(p.y, p.h)));
        } else if matches!(b.layout_ui.highlight, Some(Highlight::Slot(previous, _)) if previous == dest) {
            b.layout_ui.highlight = None;
        }
    })
    .on_payload_drop(move |b: &mut Browser, payload, p, tx| {
        b.layout_ui.highlight = None;
        if let Some(Source::Card(c)) = source(b, payload)
            && let Some(draft) = &b.layout_editor.draft
            && let Some(edit) = draft.drop_edit(c, dest.dock, dest.anchor, dest.after(p.y, p.h))
        {
            tx.instant();
            b.apply_layout(edit);
            tx.scroll_into_view(format!("layout-card-{}", c.id()));
        }
    })
}

fn card(s: &Browser, t: Theme, c: Component, dock: Option<Dock>, compact: bool) -> El {
    let accent = Color::srgb(t.accent);
    let selected = s.layout_editor.selected() == Some(c);
    let mut tile = row()
        .key(format!("layout-card-{}", c.id()))
        .role("button")
        .label(c.label())
        .help("Drag to move. Right-click for options.")
        .w_full()
        .h(CARD_HEIGHT)
        .px(if compact { 6. } else { 9. })
        .gap(7.)
        .radius(8.)
        .center_y()
        .fill(Color::srgb(t.toolbar))
        .border(
            1.,
            if selected {
                accent
            } else {
                Color::srgb(t.border)
            },
        )
        .hover(Color::srgb(t.tab_hover))
        .on_press(move |b: &mut Browser| b.apply_layout(Edit::Select(c)));
    if !compact {
        tile = tile
            .child(dots(t))
            .child(icon(Icon::for_component(c), 15., accent));
    }
    tile = tile.child(
        label(c.label(), if compact { 12. } else { 13. }, 500., t.text)
            .min_w(0.)
            .shrink(),
    );
    let dest = Target {
        dock,
        anchor: Some(c),
    };
    if let Some(Highlight::Slot(at, after)) = s.layout_ui.highlight
        && at == dest
    {
        tile = tile.child(
            el().absolute(0., if after { CARD_HEIGHT - 2. } else { 0. })
                .w_full()
                .h(2.)
                .radius(1.)
                .fill(accent),
        );
    }
    target(draggable(context(tile, c), t, Source::Card(c)), dest)
}

fn end(s: &Browser, t: Theme, dock: Option<Dock>, empty: bool) -> El {
    let dest = Target { dock, anchor: None };
    let active = s.layout_ui.highlight == Some(Highlight::Slot(dest, false));
    let ink = if active { t.accent } else { t.muted };
    let mut slot = row()
        .key(format!("layout-drop-{}", dock.map_or("hidden", Dock::id)))
        .label(if dock.is_some() {
            "Move here"
        } else {
            "Hide here"
        })
        .w_full()
        .grow(1.)
        .min_h(30.)
        .radius(8.)
        .center()
        .gap(5.);
    if active {
        let accent = Color::srgb(t.accent);
        slot = slot.border(1., accent).fill(accent.alpha(0.1));
    }
    if active || empty {
        slot = slot.child(label("Drop here", 12., 490., ink));
    }
    target(slot, dest)
}

fn heading(t: Theme, draft: &Config, dock: Option<Dock>, count: usize, compact: bool) -> El {
    let title = match (dock, compact) {
        (None, _) => "Hidden",
        (Some(Dock::Left), true) => "Left",
        (Some(Dock::Right), true) => "Right",
        (Some(side), _) => side.label(),
    };
    let mut header = row().w_full().h(26.).px(4.).center_y().gap(6.);
    let collapsed = match dock {
        Some(Dock::Left) => !draft.left_open,
        Some(Dock::Right) => !draft.right_open,
        _ => false,
    };
    if let Some(side @ (Dock::Left | Dock::Right)) = dock {
        let hint = if count == 0 {
            "Drag to swap sides."
        } else if collapsed {
            "Drag to swap sides. Click to show sidebar."
        } else {
            "Drag to swap sides. Click to collapse sidebar."
        };
        header = header
            .child(dots(t))
            .key(format!("layout-heading-{}", side.id()))
            .role("button")
            .label(format!("{title} · {hint}"))
            .help(hint)
            .radius(7.)
            .hover(Color::srgb(t.tab_hover));
        if count != 0 {
            header = header.on_press(move |b: &mut Browser| b.apply_layout(Edit::Toggle(side)));
        }
        header = draggable(header, t, Source::Sidebar(side));
    }
    let status = if collapsed && count != 0 {
        "Off".to_owned()
    } else {
        count.to_string()
    };
    header
        .child(label(title, 13., 600., t.text).grow(1.).min_w(0.).shrink())
        .child(label(status, 12., 530., t.muted))
}

pub(super) fn column(s: &Browser, t: Theme, draft: &Config, dock: Option<Dock>, m: &Metrics) -> El {
    let content = match dock {
        None => draft.hidden_items().collect::<Vec<_>>(),
        Some(side) => draft.visible(side).collect(),
    };
    let pad = if m.compact { 4. } else { 7. };
    let ink = if dock.is_some() { t.accent } else { t.muted };
    let mut panel = col()
        .key(format!("layout-column-{}", dock.map_or("hidden", Dock::id)))
        .size(m.column_width(), m.column_height())
        .radius(12.)
        .padding(pad)
        .gap(4.)
        .fill(Color::srgb(ink).alpha(0.055))
        .child(heading(t, draft, dock, content.len(), m.compact));
    if !content.is_empty() {
        let mut cards = col().w_full().gap(4.);
        for &c in &content {
            cards = cards.child(card(s, t, c, dock, m.compact));
        }
        let natural = (CARD_HEIGHT + 4.) * content.len() as f32 - 4.;
        // 标题、追加区和上下间距固定，只有中央卡片列表滚动。
        let room = (m.column_height() - pad * 2. - 26. - 30. - 8.).max(1.);
        panel = panel.child(
            col()
                .w_full()
                .h(natural.min(room))
                .scroll(ScrollSpec::default())
                .child(cards),
        );
    }
    let panel = panel.child(end(s, t, dock, content.is_empty()));
    match dock {
        Some(side @ (Dock::Left | Dock::Right)) => sidebar_target(panel, s, side, t),
        _ => panel,
    }
}

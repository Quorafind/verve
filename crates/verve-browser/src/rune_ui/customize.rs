//! 组件布局编辑器。草稿与菜单由共享 Editor 管理，窗口只持有本轮拖放状态。
mod cards;
#[cfg(test)]
mod tests;

use rune::{Color, Cursor, Cx, DragPayload, El, ScrollSpec, Transition, col, el, row};
use std::sync::Arc;
use verve_browser::shell::{
    components::{Component, Config, Dock, Edit, Menu},
    icons::ChromeIcon as Icon,
    layout::TOP_FRAME_HEIGHT,
    theme::BrowserTheme as Theme,
};

use super::{browser::Browser, icons::icon, view::label};

const CARD_HEIGHT: f32 = 34.;
const HEADER: f32 = 54.;
const FOOTER: f32 = 46.;

#[derive(Default)]
pub(super) struct State {
    // 载荷只能在同一窗口的同一轮编辑时使用。取消后重新进入也不能接收旧载荷。
    session: Arc<()>,
    highlight: Option<Highlight>,
    // 直到松开为止，关闭弹层的按键仍属于布局控件。
    pub(super) consumed_key: Option<rune::Key>,
}

struct Dragged {
    session: Arc<()>,
    source: Source,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Card(Component),
    Sidebar(Dock),
}

impl Source {
    fn swap(self, dest: Dock) -> Option<Edit> {
        match self {
            Self::Card(_) => None,
            Self::Sidebar(side) => side.swap_on_drop(Some(dest)),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Highlight {
    Slot(Target, bool),
    Sidebar(Dock),
}

impl State {
    fn payload(&self, source: Source) -> DragPayload {
        DragPayload::new(Dragged {
            session: self.session.clone(),
            source,
        })
    }

    fn source(&self, payload: &DragPayload) -> Option<Source> {
        let item = payload.downcast_ref::<Dragged>()?;
        Arc::ptr_eq(&item.session, &self.session).then_some(item.source)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Target {
    // 分区和锚点均取自同一轮绘制，落点失效由共享模型复核。
    dock: Option<Dock>,
    anchor: Option<Component>,
}

impl Target {
    fn after(self, y: f32, height: f32) -> bool {
        // 落到卡片中心时前插。隐藏区与追加区没有排序方向。
        self.dock.is_some() && self.anchor.is_some() && y > height * 0.5
    }
}

pub(super) fn context(node: El, c: Component) -> El {
    node.on_secondary_press(move |b: &mut Browser, p, _| {
        b.open_layout_menu(Some(c), (p.x, p.y));
    })
}

pub(super) fn component(node: El, c: Component) -> El {
    context(node.key(format!("component-{}", c.id())), c)
}

pub(super) fn handle(t: Theme) -> El {
    el().key("layout-handle")
        .role("button")
        .label("Customize layout")
        .help(if cfg!(target_os = "macos") {
            "Customize layout  ⌘⇧U"
        } else {
            "Customize layout  Ctrl+Shift+U"
        })
        .no_window_drag()
        .cursor(Cursor::Pointer)
        .size(26., 26.)
        .center()
        .radius(7.)
        .hover(Color::srgb(t.tab_hover))
        .child(icon(Icon::Layout, 15., Color::srgb(t.text)))
        .on_press(|b: &mut Browser| b.apply_layout(Edit::Start))
        .on_secondary_press(|b: &mut Browser, p, _| b.open_layout_menu(None, (p.x, p.y)))
}

struct OverlayArea {
    size: (f32, f32),
    leading: f32,
    trailing: f32,
}

impl OverlayArea {
    /// Rune 在应用界面最上层绘制窗口按钮。只为与它们横向相交的弹层让出标题栏。
    fn below_caption(&self, [x, y, w, h]: [f32; 4], margin: f32) -> [f32; 4] {
        if x >= self.leading && x + w <= self.size.0 - self.trailing {
            return [x, y, w, h];
        }
        let bottom = (self.size.1 - margin).max(1.);
        let y = y.max(TOP_FRAME_HEIGHT + 4.).min(bottom - 1.);
        [x, y, w, h.min(bottom - y)]
    }
}

struct Metrics {
    width: f32,
    height: f32,
    pad: f32,
    gap: f32,
    compact: bool,
}

impl Metrics {
    fn new((w, h): (f32, f32)) -> Self {
        let width = (w - 24.).clamp(1., 876.);
        let compact = width < 700.;
        Self {
            width,
            height: (h - 24.).clamp(1., 510.),
            pad: if compact { 8. } else { 18. },
            gap: if compact { 5. } else { 10. },
            compact,
        }
    }

    fn column_width(&self) -> f32 {
        ((self.width - 2. * self.pad - 3. * self.gap) / 4.)
            .floor()
            .max(1.)
    }

    fn column_height(&self) -> f32 {
        (self.height - 2. * self.pad - HEADER - FOOTER).max(1.)
    }
}

fn footer(t: Theme, compact: bool, menu_open: bool) -> El {
    let button = |id: &'static str, title: &'static str, edit| {
        let key = if menu_open {
            format!("dialog-{id}")
        } else {
            id.to_owned()
        };
        let btn = row()
            .key(key)
            .role("button")
            .label(title)
            .cursor(Cursor::Pointer)
            .h(30.)
            .px(if compact { 10. } else { 13. })
            .radius(8.)
            .center()
            .on_press(move |b: &mut Browser| b.apply_layout(edit));
        if edit == Edit::Done {
            btn.fill(Color::srgb(t.accent))
                .hover(Color::srgb(t.accent).alpha(0.85))
                .child(label(title, 13., 600., t.toolbar))
        } else {
            btn.hover(Color::srgb(t.tab_hover))
                .child(label(title, 13., 500., t.text))
        }
    };
    row()
        .key("layout-footer")
        .w_full()
        .h(FOOTER)
        .pt(16.)
        .center_y()
        .gap(6.)
        .child(button(
            "layout-reset",
            if compact { "Reset" } else { "Restore defaults" },
            Edit::Reset,
        ))
        .child(button(
            "layout-swap",
            if compact { "Swap" } else { "Swap sides" },
            Edit::SwapSides,
        ))
        .child(el().grow(1.))
        .child(button("layout-cancel", "Cancel", Edit::Cancel))
        .child(button("layout-done", "Done", Edit::Done))
}

fn dialog(s: &Browser, t: Theme, draft: &Config, area: &OverlayArea) -> El {
    let mut m = Metrics::new(area.size);
    let x = (area.size.0 - m.width) * 0.5;
    let y = (area.size.1 - m.height) * 0.5;
    let [_, y, _, height] = area.below_caption([x, y, m.width, m.height], 12.);
    m.height = height;
    let mut columns = row()
        .key("layout-columns")
        .w_full()
        .h(m.column_height())
        .gap(m.gap);
    for dock in Dock::ALL.map(Some).into_iter().chain([None]) {
        columns = columns.child(cards::column(s, t, draft, dock, &m));
    }
    let caption = if m.compact {
        "Drag panels to move them or sidebar titles to swap sides."
    } else {
        "Drag panels to move them or sidebar titles to swap sides. Tab to select, arrows to move, Space to hide or show."
    };
    col()
        .key("layout-editor")
        .role("dialog")
        .label("Customize layout")
        .absolute(x, y)
        .size(m.width, m.height)
        .radius(16.)
        .padding(m.pad)
        .fill(Color::srgb(t.toolbar))
        .border(1., Color::srgb(t.border))
        .shadow(6., 24., Color::BLACK.alpha(0.22))
        .no_window_drag()
        .hit()
        .on_background_press(|_: &mut Browser| {})
        .on_secondary_press(|b: &mut Browser, p, _| b.open_layout_menu(None, (p.x, p.y)))
        .child(
            col()
                .w_full()
                .h(HEADER)
                .gap(4.)
                .child(label("Customize layout", 17., 600., t.text))
                .child(label(caption, 13., 440., t.muted).min_w(0.).shrink()),
        )
        .child(columns)
        .child(footer(t, m.compact, s.layout_editor.menu.is_some()))
}

fn menu(t: Theme, menu: &Menu, area: &OverlayArea) -> El {
    let [x, y, w, h] = area.below_caption(menu.bounds(area.size), 6.);
    let mut entries = col().w_full().padding(6.);
    for (i, item) in menu.entries.iter().enumerate() {
        if item.divider {
            entries = entries.child(
                row()
                    .w_full()
                    .h(Menu::DIVIDER_HEIGHT)
                    .center_y()
                    .px(7.)
                    .child(el().w_full().h(1.).fill(Color::srgb(t.border))),
            );
        }
        let action = item.action;
        let id = item.id;
        let mut line = row()
            .key(id)
            .role("menuitem")
            .label(item.label.clone())
            .w_full()
            .h(Menu::ROW_HEIGHT)
            .px(8.)
            .gap(6.)
            .center_y()
            .radius(6.)
            .cursor(Cursor::Pointer)
            .on_hover(move |b: &mut Browser| {
                if let Some(m) = &mut b.layout_editor.menu
                    && m.entries.get(i).is_some_and(|entry| entry.id == id)
                {
                    m.selected = i;
                }
            })
            .on_press(move |b: &mut Browser, tx: &mut rune::Tx| {
                b.choose_layout_item(action, tx);
                if let Some(c) = b.layout_editor.selected() {
                    tx.scroll_into_view(format!("layout-card-{}", c.id()));
                }
            });
        if i == menu.selected {
            line = line.fill(Color::srgb(t.accent).alpha(0.14));
        }
        let check = if item.checked == Some(true) {
            icon(Icon::Check, 14., Color::srgb(t.accent))
        } else {
            el().size(14., 14.)
        };
        entries = entries.child(
            line.child(check)
                .child(label(&item.label, 13., 480., t.text).min_w(0.).shrink()),
        );
    }
    col()
        .key("layout-menu")
        .role("menu")
        .label("Layout")
        .absolute(x, y)
        .size(w, h)
        .radius(12.)
        .fill(Color::srgb(t.toolbar))
        .border(1., Color::srgb(t.border))
        .shadow(5., 19., Color::BLACK.alpha(0.17))
        .hit()
        .on_background_press(|_: &mut Browser| {})
        .on_secondary_press(|_: &mut Browser, _, _| {})
        .scroll(ScrollSpec::default())
        .child(entries)
}

fn backdrop() -> El {
    el().absolute(0., 0.)
        .w_full()
        .h_full()
        .no_window_drag()
        .hit()
        .on_wheel(|_: &mut Browser, _, _| true)
        .preserve_focus_on_press(true)
}

pub(super) fn overlay(s: &Browser, t: Theme, cx: &Cx<Browser>) -> Option<El> {
    if !s.layout_open() {
        return None;
    }
    let editor = &s.layout_editor;
    let insets = cx.chrome_insets();
    let area = OverlayArea {
        size: cx.window_size(),
        leading: insets.leading,
        trailing: insets.trailing,
    };
    let mut root = el()
        .key("layout-overlay")
        .transition(Transition::none())
        .absolute(0., 0.)
        .w_full()
        .h_full();
    if let Some(draft) = &editor.draft {
        root = root
            .child(
                backdrop()
                    .key("layout-backdrop")
                    .fill(Color::srgb(0x11152a).alpha(0.4))
                    .on_background_press(|_: &mut Browser| {})
                    .on_middle_press(|_: &mut Browser| {})
                    .on_secondary_press(|b: &mut Browser, p, _| {
                        b.open_layout_menu(None, (p.x, p.y))
                    }),
            )
            .child(dialog(s, t, draft, &area));
    }
    if let Some(m) = &editor.menu {
        // 菜单与草稿各有一层遮罩。关闭菜单的点击不能同时提交下层卡片。
        let dismiss = backdrop()
            .key("dismiss-layout-menu")
            .on_background_press(|b: &mut Browser| b.apply_layout(Edit::CloseMenu))
            .on_secondary_press(|b: &mut Browser, _, _| b.apply_layout(Edit::CloseMenu))
            .on_middle_press(|b: &mut Browser| b.apply_layout(Edit::CloseMenu));
        root = root.child(dismiss).child(menu(t, m, &area));
    }
    Some(root)
}

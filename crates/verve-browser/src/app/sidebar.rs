//! 原生侧栏只构建可见行。导航、命令入口与空间切换始终留在滚动区外。
#[cfg(test)]
mod hover_tests;
mod rows;

use gpui::prelude::*;
use gpui::{
    AnyElement, ClickEvent, Context, Div, FontWeight, Role, ScrollStrategy, SharedString, Stateful,
    Window, div, px, rgb, uniform_list,
};

use super::{
    BrowserWindow,
    commands::{Action, Mode, Name},
    settings::Section,
};
use crate::shell::layout::TitlebarStyle;
use crate::ui::chrome::{DraggedTab, NavButtons, render_sidebar_header};
use crate::ui::icons::{ChromeIcon as Icon, render_icon};
use crate::ui::theme::BrowserTheme;

#[derive(Default)]
pub(super) struct Hover {
    pub(super) visible: bool,
    pending: Option<gpui::Task<()>>,
}

impl BrowserWindow {
    pub(super) fn can_reveal_sidebar(&self) -> bool {
        self.workspace.experiments.hover_sidebar
            && !self.sidebar_open
            && !self.dom_fullscreen
            && self.little.is_none()
            && self.peek_parent().is_none()
            && !self.interaction_blocked()
    }

    pub(super) fn drag_sidebar(
        &mut self,
        event: &gpui::DragMoveEvent<DraggedTab>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.bounds.contains(&event.event.position) {
            // 捕获阶段先清除上一行的落点，随后由命中的子行指定新落点。
            self.set_tab_drop_slot(None, cx);
        } else {
            self.sidebar_hover = Hover::default();
            cx.notify();
        }
    }

    pub(super) fn hover_sidebar(
        &mut self,
        entered: &bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !*entered {
            // GPUI 启动拖动也会报告悬停结束。此时由浮层的拖动监听器检测真正离开。
            if self.sidebar_hover.visible
                && cx.has_active_drag()
                && window.mouse_position().x < px(self.sidebar_width)
            {
                return;
            }
            // 丢弃计时任务即可取消尚未触发的展开，不留下过期的延时回调。
            let redraw = self.sidebar_hover.visible;
            self.sidebar_hover = Hover::default();
            if redraw {
                cx.notify();
            }
        } else if self.can_reveal_sidebar()
            && !self.sidebar_hover.visible
            && self.sidebar_hover.pending.is_none()
            && !cx.has_active_drag()
        {
            let timer = cx
                .background_executor()
                .timer(std::time::Duration::from_millis(150));
            self.sidebar_hover.pending = Some(cx.spawn(async move |this, cx| {
                timer.await;
                let _ = this.update(cx, |browser, cx| {
                    if browser.can_reveal_sidebar() && !cx.has_active_drag() {
                        browser.sidebar_hover.visible = true;
                        browser.reveal_tab = true;
                        cx.notify();
                    }
                });
            }));
        }
    }
}

const NEW_TAB: &str = if cfg!(target_os = "macos") {
    "⌘ T"
} else {
    "Ctrl T"
};

struct Hint(SharedString, BrowserTheme);

impl Render for Hint {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let theme = self.1;
        div()
            .max_w(px(350.))
            .px(px(9.))
            .py(px(5.))
            .rounded(px(6.))
            .bg(rgb(theme.toolbar))
            .border_1()
            .border_color(rgb(theme.border))
            .shadow_sm()
            .text_color(rgb(theme.text))
            .text_size(px(12.))
            .child(self.0.clone())
    }
}

pub(super) fn hint(
    element: Stateful<Div>,
    text: impl Into<SharedString>,
    theme: BrowserTheme,
) -> Stateful<Div> {
    let text = text.into();
    element
        .aria_label(text.clone())
        .tooltip(move |_, cx| cx.new(|_| Hint(text.clone(), theme)).into())
}

fn button(
    key: &'static str,
    title: &'static str,
    icon: Icon,
    action: Action,
    theme: BrowserTheme,
    cx: &mut Context<BrowserWindow>,
) -> Stateful<Div> {
    hint(
        div()
            .id(key)
            .role(Role::Button)
            .debug_selector(|| key.to_owned()),
        title,
        theme,
    )
    .size(px(26.))
    .flex_shrink_0()
    .rounded(px(7.))
    .cursor_pointer()
    .flex()
    .items_center()
    .justify_center()
    .hover(move |s| s.bg(rgb(theme.tab_hover)))
    .child(render_icon(icon, 15., theme.text))
    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
        cx.stop_propagation();
        this.run_action(action, "", window, cx);
    }))
}

fn clip() -> Div {
    div().min_w(px(0.)).flex_1().truncate()
}

impl BrowserWindow {
    pub(super) fn window_tools(
        &self,
        window: &Window,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let width = f32::from(window.viewport_size().width)
            - if self.sidebar_open {
                self.sidebar_width
            } else {
                350.
            };
        let split = self.split_active();
        let mut tools = div().flex().items_center().flex_shrink_0().gap(px(3.));
        if !self.sidebar_open && width > 228. {
            tools = tools.child(button(
                "new-tab",
                "Search or new tab",
                Icon::Plus,
                Action::Mode(Mode::Search),
                theme,
                cx,
            ));
        }
        if width > 340.
            && self
                .tabs
                .get(self.active)
                .is_some_and(|t| t.settings.is_none())
        {
            tools = tools
                .child(button(
                    "save-snapshot",
                    "Save a snapshot of this view",
                    Icon::Camera,
                    Action::Save,
                    theme,
                    cx,
                ))
                .child(button(
                    "edit-boost",
                    "Customize this site",
                    Icon::Brush,
                    Action::Boosts,
                    theme,
                    cx,
                ));
        }
        if width > 242. {
            tools = tools.child(
                button(
                    "split-view",
                    "Split view",
                    Icon::Split,
                    Action::Mode(Mode::Split),
                    theme,
                    cx,
                )
                .when(split, |b| b.bg(rgb(theme.tab_active))),
            );
        }
        tools
            .child(self.shield_button(width, theme, cx))
            .into_any_element()
    }

    fn shield_button(
        &self,
        width: f32,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let count = self.cookies.protection().counts().total();
        let shield = button(
            "privacy-shield",
            TitlebarStyle::SHIELD_LABEL,
            Icon::Shield,
            Action::Settings(Section::Protection),
            theme,
            cx,
        );
        if let Some(badge) = TitlebarStyle::shield_count(count, width) {
            hint(shield, badge.hint, theme)
                .w_auto()
                .px(px(6.))
                .gap(px(4.))
                .text_size(px(11.))
                .text_color(rgb(theme.text))
                .child(badge.text)
        } else {
            shield
        }
    }

    pub(super) fn render_sidebar_panel(
        &mut self,
        nav: NavButtons,
        address: AnyElement,
        loading: bool,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let header = render_sidebar_header(
            Box::new(|this: &mut Self, window, cx| {
                this.toggle_sidebar(window, cx);
            }),
            nav,
            crate::shell::brand::Logo::for_load(loading, self.workspace.reduce_motion),
            theme,
            cx,
        );
        let new_tab = Self::new_tab_button(theme, cx);
        let list = self.sidebar_tab_list(theme, cx);
        let panel = div()
            .id("workspace-sidebar")
            .w(px(self.sidebar_width))
            .flex_shrink_0()
            .h_full()
            .flex()
            .flex_col()
            .bg(rgb(theme.chrome));
        #[cfg(target_os = "macos")]
        let panel = panel.child(
            div()
                .w_full()
                .h(px(28.))
                .flex_shrink_0()
                .window_control_area(gpui::WindowControlArea::Drag),
        );
        panel
            .child(header)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_shrink_0()
                    .gap(px(6.))
                    .px(px(8.))
                    .pt(px(4.))
                    .child(
                        div()
                            .relative()
                            .flex()
                            .w_full()
                            .items_center()
                            .child(address)
                            .when(loading, |bar| {
                                bar.child(
                                    div()
                                        .absolute()
                                        .bottom_0()
                                        .left(px(8.))
                                        .right(px(8.))
                                        .h(px(2.))
                                        .rounded_full()
                                        .bg(rgb(theme.accent)),
                                )
                            }),
                    )
                    .child(new_tab),
            )
            .child(list)
            .child(self.space_bar(theme, cx))
    }

    fn new_tab_button(theme: BrowserTheme, cx: &mut Context<Self>) -> Stateful<Div> {
        button(
            "new-tab",
            "Search or new tab",
            Icon::Plus,
            Action::Mode(Mode::Search),
            theme,
            cx,
        )
        .w_full()
        .h(px(32.))
        .px(px(9.))
        .gap(px(8.))
        .text_size(px(13.))
        .child(clip().child("New tab"))
        .child(
            div()
                .text_color(rgb(theme.muted))
                .text_size(px(11.))
                .child(NEW_TAB),
        )
    }

    fn sidebar_tab_list(
        &mut self,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let rows = self.sidebar_rows();
        if std::mem::take(&mut self.reveal_tab)
            && let Some(i) = rows.iter().position(|r| r.is_active(&self.tab_scope()))
        {
            self.sidebar_scroll
                .scroll_to_item(i, ScrollStrategy::Nearest);
        }
        uniform_list(
            "workspace-tabs",
            rows.len(),
            cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                rows[range]
                    .iter()
                    .map(|row| this.sidebar_row(*row, theme, cx))
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(&self.sidebar_scroll)
        .w_full()
        .flex_1()
        .min_h(px(0.))
    }

    fn space_switcher(&self, theme: BrowserTheme, cx: &mut Context<Self>) -> Div {
        let space = self.workspace.current();
        let mut switcher = div()
            .flex()
            .items_center()
            .gap(px(3.))
            .flex_1()
            .min_w(px(0.));
        let size = ((self.sidebar_width - 20. - 4. * 28.) / 21.)
            .floor()
            .max(2.) as usize;
        let index = self
            .workspace
            .spaces
            .iter()
            .position(|s| s.id == space.id)
            .unwrap_or_default();
        let first = index
            .saturating_sub(size / 2)
            .min(self.workspace.spaces.len().saturating_sub(size));
        for next in self.workspace.spaces.iter().skip(first).take(size) {
            let id = next.id;
            let active = space.id == id;
            let dot = hint(
                div().id(("switch-space", id)).role(Role::Button),
                next.name.clone(),
                theme,
            )
            .w(px(18.))
            .h(px(23.))
            .rounded(px(6.))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(move |s| s.bg(rgb(theme.tab_hover)))
            .child(
                div()
                    .rounded_full()
                    .size(px(if active { 10. } else { 6. }))
                    .bg(rgb(next.color.accent(self.dark)))
                    .opacity(if active { 1. } else { 0.55 }),
            )
            .on_click(cx.listener(move |this, _, window, cx| this.switch_space(id, window, cx)));
            switcher = switcher.child(dot);
        }
        switcher
    }

    fn space_identity(&self, theme: BrowserTheme, cx: &mut Context<Self>) -> Div {
        let space = self.workspace.current();
        let name = self.workspace.profile_name(space.profile).to_owned();
        let title = button(
            "manage-spaces",
            "Switch space or change theme",
            Icon::Spaces,
            Action::Mode(Mode::Spaces),
            theme,
            cx,
        )
        .flex_1()
        .min_w(px(0.))
        .h(px(30.))
        .px(px(6.))
        .gap(px(7.))
        .child(
            clip()
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .child(space.name.clone()),
        )
        .child(render_icon(Icon::ChevronDown, 12., theme.muted));
        let profile = button(
            "manage-profiles",
            "Change the profile for this space",
            Icon::Profile,
            Action::Mode(Mode::Profiles),
            theme,
            cx,
        )
        .w_auto()
        .max_w(px(self.sidebar_width * 0.41))
        .min_w(px(30.))
        .px(px(6.))
        .gap(px(5.))
        .bg(rgb(theme.address))
        .child(
            div()
                .min_w(px(0.))
                .text_size(px(11.))
                .truncate()
                .child(name),
        );
        div()
            .flex()
            .items_center()
            .gap(px(3.))
            .child(title)
            .child(profile)
    }

    fn space_bar(&self, theme: BrowserTheme, cx: &mut Context<Self>) -> Div {
        div()
            .flex()
            .flex_col()
            .gap(px(3.))
            .pt(px(6.))
            .pb(px(8.))
            .mx(px(8.))
            .flex_shrink_0()
            .border_t_1()
            .border_color(rgb(theme.border))
            .child(self.space_identity(theme, cx))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .child(self.space_switcher(theme, cx))
                    .child(button(
                        "new-space",
                        "New space",
                        Icon::Plus,
                        Action::Mode(Mode::Name(Name::NewSpace)),
                        theme,
                        cx,
                    ))
                    .child(button(
                        "archive",
                        "Archived tabs",
                        Icon::Archive,
                        Action::Mode(Mode::Archive),
                        theme,
                        cx,
                    ))
                    .child(button(
                        "history",
                        "Browsing history",
                        Icon::History,
                        Action::Mode(Mode::History(false)),
                        theme,
                        cx,
                    ))
                    .child(button(
                        "settings",
                        "Settings",
                        Icon::Settings,
                        Action::Settings(Section::Settings),
                        theme,
                        cx,
                    )),
            )
    }
}

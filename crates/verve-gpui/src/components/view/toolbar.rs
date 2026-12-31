use gpui::{Div, Role, Stateful};
use verve_browser::shell::brand::Logo;
use verve_browser::shell::components::Control;
use verve_browser::shell::layout::truncate_title;
use verve_browser::ui::address_bar;
use verve_browser::ui::chrome::nav_button;
use verve_browser::ui::icons::{ChromeIcon as Icon, logo};

use super::*;

impl Panels<'_> {
    pub(super) fn toolbar(
        &self,
        item: Component,
        dock: Dock,
        window: &Window,
        cx: &mut Context<ChromeRoot>,
    ) -> AnyElement {
        let bar = components::panel(item, cx)
            .flex()
            .items_center()
            .h(px(TOP_ROW_HEIGHT))
            .w_full()
            .min_w(px(0.))
            .px(px(8.))
            .gap(px(3.))
            .flex_shrink_0()
            .overflow_hidden();
        let bar = match item {
            Component::Navigation => self.navigation(bar, cx),
            Component::Address => bar.child(address_bar::render(
                &self.root.url_editor,
                &self.root.page_info.url,
                self.root.page_info.loading && !self.navigation,
                &self.root.address_focus,
                window,
                self.theme,
                None,
                |root: &mut ChromeRoot, window, cx| root.focus_address(window, cx),
                ChromeRoot::address_key,
                cx,
            )),
            Component::Spaces => self.spaces(bar, cx),
            Component::Tools => self.tools(bar, dock, cx),
            _ => unreachable!("tab panels render their own header"),
        };
        bar.when(self.handle == Some(item), |bar| {
            bar.child(components::handle(self.theme, cx))
        })
        .into_any_element()
    }

    fn button(
        &self,
        key: &'static str,
        label: &'static str,
        icon: Icon,
        action: Option<Action>,
        cx: &mut Context<ChromeRoot>,
    ) -> Stateful<Div> {
        let theme = self.theme;
        components::hint(
            div().id(key).debug_selector(move || key.into()),
            label,
            theme,
        )
        .size(px(26.))
        .flex_shrink_0()
        .role(Role::Button)
        .aria_disabled(action.is_none())
        .child(nav_button(
            key,
            icon,
            action.is_some(),
            theme,
            move |root: &mut ChromeRoot, _, window, cx| {
                cx.stop_propagation();
                if let Some(action) = &action {
                    root.focus_page(window, cx);
                    root.send(action.clone());
                }
            },
            cx,
        ))
    }

    fn navigation(&self, row: Stateful<Div>, cx: &mut Context<ChromeRoot>) -> Stateful<Div> {
        let page = &self.root.page_info;
        let mut row = row
            .child(logo(
                Logo::for_load(page.loading, false),
                self.theme.brand(),
                22.,
            ))
            .child(div().flex_1());
        for (control, key, label, icon, action) in [
            (
                Control::Back,
                "nav-back",
                "Back",
                Icon::Back,
                page.can_go_back.then_some(Action::Back),
            ),
            (
                Control::Forward,
                "nav-forward",
                "Forward",
                Icon::Forward,
                page.can_go_forward.then_some(Action::Forward),
            ),
            (
                Control::Reload,
                "nav-reload",
                "Reload",
                Icon::Reload,
                Some(Action::Reload),
            ),
            (
                Control::Home,
                "nav-home",
                "Home",
                Icon::Home,
                Some(Action::Command("home".into())),
            ),
        ] {
            if self.config.control_visible(control) {
                row = row.child(self.button(key, label, icon, action, cx));
            }
        }
        row
    }

    fn tools(
        &self,
        mut row: Stateful<Div>,
        dock: Dock,
        cx: &mut Context<ChromeRoot>,
    ) -> Stateful<Div> {
        if dock == Dock::Top {
            let title = truncate_title(&self.root.page_info.title, 72);
            row = row.child(
                div()
                    .min_w(px(0.))
                    .flex_1()
                    .truncate()
                    .text_size(px(12.))
                    .text_color(rgb(self.theme.muted))
                    .child(title),
            );
        } else {
            row = row.justify_between();
        }
        for (control, key, label, icon) in [
            (
                Control::SaveSnapshot,
                "save-snapshot",
                "Save a snapshot",
                Icon::Camera,
            ),
            (
                Control::EditBoost,
                "edit-boost",
                "Customize this site",
                Icon::Brush,
            ),
            (Control::SplitView, "split-view", "Split view", Icon::Split),
            (
                Control::PrivacyShield,
                "privacy-shield",
                "Ad and tracking protection",
                Icon::Shield,
            ),
        ] {
            if self.config.control_visible(control) {
                row =
                    row.child(self.button(key, label, icon, Some(Action::Command(key.into())), cx));
            }
        }
        row
    }

    fn spaces(&self, row: Stateful<Div>, cx: &mut Context<ChromeRoot>) -> Stateful<Div> {
        row.when(self.config.control_visible(Control::Library), |row| {
            row.child(self.button(
                "sidebar-library",
                "Library",
                Icon::Layers,
                Some(Action::Command("library".into())),
                cx,
            ))
        })
        .child(div().flex_1())
        .child(self.button(
            "manage-spaces",
            "Spaces",
            Icon::Spaces,
            Some(Action::Command("spaces".into())),
            cx,
        ))
        .child(div().flex_1())
        .when(self.config.control_visible(Control::Create), |row| {
            row.child(self.button(
                "sidebar-create",
                "Create",
                Icon::Plus,
                Some(Action::Command("create".into())),
                cx,
            ))
        })
    }
}

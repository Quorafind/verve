use super::{BrowserWindow, Visit, preview, timestamp, web_url};
use crate::ui::{
    icons::{ChromeIcon, render_icon},
    palette::modal_shield,
    theme::BrowserTheme,
};
use gpui::prelude::*;
use gpui::{
    AnyElement, ClickEvent, ClipboardItem, Context, Entity, FocusHandle, KeyDownEvent, ObjectFit,
    RetainAllImageCache, StyledImage, Window, div, img, px, relative, rgb, rgba,
};
use std::path::PathBuf;

pub(super) struct Snapshot {
    visit: Visit,
    can_open: bool,
    path: PathBuf,
    focus: FocusHandle,
    // 独立缓存随查看器释放，避免浏览大量快照后长期持有全部图片。
    images: Entity<RetainAllImageCache>,
}

#[derive(Clone, Copy)]
enum Action {
    Live,
    Copy,
    Reveal,
    Close,
}

impl BrowserWindow {
    pub(super) fn show_snapshot(
        &mut self,
        visit: Visit,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        self.journal.snapshot = Some(Snapshot {
            can_open: web_url(&visit.url),
            visit,
            path,
            focus,
            images: RetainAllImageCache::new(cx),
        });
        cx.notify();
    }

    pub(in crate::app) fn snapshot_open(&self) -> bool {
        self.journal
            .snapshot
            .as_ref()
            .is_some_and(|s| s.visit.profile == self.active_profile())
    }

    pub(in crate::app) fn close_snapshot(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.journal.snapshot.take().is_some() {
            self.focus_active_page(window, cx);
            cx.notify();
        }
    }

    fn snapshot_action(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        let Some(snapshot) = &self.journal.snapshot else {
            return;
        };
        if snapshot.visit.profile != self.active_profile() {
            self.close_snapshot(window, cx);
            return;
        }
        match action {
            Action::Live if snapshot.can_open => {
                let url = snapshot.visit.url.clone();
                self.close_snapshot(window, cx);
                self.open_tab(url, true, window, cx);
            }
            Action::Live => self.toast("No web address for this snapshot", cx),
            Action::Copy => {
                cx.write_to_clipboard(ClipboardItem::new_string(
                    snapshot.path.to_string_lossy().into_owned(),
                ));
                self.toast("Snapshot path copied", cx);
            }
            Action::Reveal => cx.reveal_path(&snapshot.path),
            Action::Close => self.close_snapshot(window, cx),
        }
    }

    fn snapshot_button(action: Action, theme: BrowserTheme, cx: &Context<Self>) -> AnyElement {
        let (id, icon, text) = match action {
            Action::Live => ("snapshot-open", ChromeIcon::External, "Open page"),
            Action::Reveal => ("snapshot-files", ChromeIcon::FolderOpen, "Show in folder"),
            Action::Copy => ("snapshot-copy", ChromeIcon::Copy, "Copy path"),
            Action::Close => ("snapshot-close", ChromeIcon::TabClose, "Close"),
        };
        div()
            .id(id)
            .role(gpui::Role::Button)
            .aria_label(text)
            .flex()
            .items_center()
            .gap(px(6.))
            .rounded_md()
            .px(px(10.))
            .py(px(6.))
            .cursor_pointer()
            .hover(move |s| s.bg(rgb(theme.tab_hover)))
            .child(render_icon(icon, 15., theme.text))
            .when(!matches!(action, Action::Close), |b| b.child(text))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.snapshot_action(action, window, cx);
                cx.stop_propagation();
            }))
            .into_any_element()
    }

    fn snapshot_header(visit: &Visit, theme: BrowserTheme, cx: &Context<Self>) -> AnyElement {
        let title = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.))
            .child(
                div()
                    .truncate()
                    .text_size(px(14.))
                    .child(preview(&visit.title).to_owned()),
            )
            .child(div().truncate().text_color(rgb(theme.muted)).child(format!(
                "Offline snapshot · {} · {}",
                timestamp(visit.unix_ms),
                preview(&visit.url)
            )));
        div()
            .flex()
            .items_center()
            .gap(px(12.))
            .px(px(16.))
            .py(px(10.))
            .flex_none()
            .child(render_icon(ChromeIcon::Camera, 20., theme.accent))
            .child(title)
            .child(Self::snapshot_button(Action::Close, theme, cx))
            .into_any_element()
    }

    fn snapshot_panel(snapshot: &Snapshot, theme: BrowserTheme, cx: &Context<Self>) -> AnyElement {
        let button = |action| Self::snapshot_button(action, theme, cx);
        let image = img(snapshot.path.clone())
            .image_cache(&snapshot.images)
            .id("snapshot-image")
            .size_full()
            .object_fit(ObjectFit::Contain)
            .with_loading(|| div().child("Loading snapshot…").into_any_element())
            .with_fallback(|| {
                div()
                    .child("This snapshot is missing or unreadable.")
                    .into_any_element()
            });
        div()
            .id("snapshot-viewer")
            .track_focus(&snapshot.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let key = &event.keystroke;
                let action = match key.key.as_str() {
                    "escape" => Some(Action::Close),
                    "enter" => Some(Action::Live),
                    "c" if key.modifiers.control || key.modifiers.platform => Some(Action::Copy),
                    _ => None,
                };
                if let Some(action) = action {
                    this.snapshot_action(action, window, cx);
                }
                cx.stop_propagation();
            }))
            .occlude()
            .flex()
            .flex_col()
            .w(relative(0.94))
            .h(relative(0.93))
            .rounded_xl()
            .overflow_hidden()
            .border_1()
            .border_color(rgb(theme.border))
            .shadow_lg()
            .bg(rgb(theme.toolbar))
            .text_color(rgb(theme.text))
            .text_size(px(12.))
            .child(Self::snapshot_header(&snapshot.visit, theme, cx))
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.))
                    .overflow_hidden()
                    .bg(rgb(theme.chrome))
                    .child(image),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_end()
                    .gap(px(6.))
                    .p(px(8.))
                    .flex_none()
                    .child(button(Action::Reveal))
                    .child(button(Action::Copy))
                    .when(snapshot.can_open, |bar| bar.child(button(Action::Live))),
            )
            .into_any_element()
    }

    pub(in crate::app) fn render_snapshot(
        &self,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let snapshot = self
            .journal
            .snapshot
            .as_ref()
            .filter(|s| s.visit.profile == self.active_profile())?;
        let panel = Self::snapshot_panel(snapshot, theme, cx);
        Some(
            div()
                .absolute()
                .top(px(0.))
                .left(px(0.))
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .child(modal_shield())
                .child(
                    div()
                        .id("snapshot-scrim")
                        .absolute()
                        .size_full()
                        .occlude()
                        .bg(rgba(0x0a0b_2070))
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.close_snapshot(window, cx);
                            cx.stop_propagation();
                        })),
                )
                .child(panel)
                .into_any_element(),
        )
    }

    pub(in crate::app) fn render_notice(
        &self,
        theme: BrowserTheme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let notice = self.notice.as_ref()?;
        let has_snapshot = notice.snapshot.is_some();
        let mut pill = div()
            .flex()
            .items_center()
            .gap(px(10.))
            .rounded_lg()
            .shadow_md()
            .bg(rgb(theme.text))
            .text_color(rgb(theme.toolbar))
            .text_size(px(13.))
            .max_w(relative(0.88))
            .px(px(14.))
            .py(px(8.))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .child(notice.text.clone()),
            );
        if has_snapshot {
            pill = pill
                .child(
                    div()
                        .id("notice-snapshot-view")
                        .role(gpui::Role::Button)
                        .flex_none()
                        .rounded_md()
                        .border_1()
                        .border_color(rgb(theme.muted))
                        .px(px(9.))
                        .py(px(3.))
                        .text_size(px(12.))
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(theme.muted)).text_color(rgb(theme.text)))
                        .child("View")
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.open_notice_snapshot(window, cx);
                            cx.stop_propagation();
                        })),
                )
                .child(
                    div()
                        .id("notice-snapshot-reveal")
                        .role(gpui::Role::Button)
                        .flex_none()
                        .rounded_md()
                        .border_1()
                        .border_color(rgb(theme.muted))
                        .px(px(9.))
                        .py(px(3.))
                        .text_size(px(12.))
                        .cursor_pointer()
                        .hover(move |s| s.bg(rgb(theme.muted)).text_color(rgb(theme.text)))
                        .child("Show in folder")
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.reveal_notice_snapshot(cx);
                            cx.stop_propagation();
                        })),
                );
        }
        Some(
            div()
                .absolute()
                .bottom(px(24.))
                .left(px(0.))
                .w_full()
                .flex()
                .justify_center()
                .child(pill)
                .into_any_element(),
        )
    }
}

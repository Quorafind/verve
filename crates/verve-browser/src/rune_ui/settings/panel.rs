//! 与 GPUI 共用控件描述和顺序。所有尺寸按所在分栏计算，窄栏将操作放到说明下方。

use rune::{Color, El, ScrollSpec, TextStyle, Tx, col, el, row, text};
use verve_browser::shell::icons::ChromeIcon as Icon;
use verve_browser::shell::preferences::{Action, Change, Control, ControlKind, Row};
use verve_browser::shell::theme::BrowserTheme as Theme;
use verve_browser::url_bar::InternalPage as Section;

use super::super::{icons::icon, view::label};
use super::{Browser, Document, Page};

struct View<'a> {
    doc: Document,
    page: Option<&'a Page>,
    busy: bool,
    active: bool,
    width: f32,
    theme: Theme,
}

pub(crate) fn page(s: &Browser, index: usize, t: Theme, route: Section) -> El {
    let tab = &s.tabs[index];
    let doc = Document::for_tab(tab, route);
    let width = tab.viewport.0;
    let active = index == s.active;
    let view = View {
        page: s.settings.page(&doc),
        doc,
        busy: s.settings.pending.is_some(),
        active,
        width,
        theme: t,
    };
    let wide = width >= 820.;
    let pad: f32 = if wide {
        32.
    } else if width >= 450. {
        18.
    } else {
        8.
    };
    let mut body = col()
        .min_w(0.)
        .min_h(0.)
        .grow(1.)
        .child(view.heading(s, wide))
        .child(view.list(s.preferences(&view.doc).rows(route)));
    if let Some(footer) = view.footer() {
        body = body.child(footer);
    }
    let content = if wide { row().gap(30.) } else { col() }
        .w_full()
        .max_w(1060.)
        .h_full()
        .min_h(0.)
        .px(pad)
        .pt(if wide { 26. } else { pad.min(12.) })
        .child(view.navigation(wide))
        .child(body);
    let key = format!("settings-page-{}", view.doc.id);
    let doc = view.doc;
    row()
        .key(key)
        .role("main")
        .label(route.name())
        .w_full()
        .h_full()
        .min_h(0.)
        .justify_center()
        .fill(Color::srgb(t.page))
        .on_background_press(move |b: &mut Browser| {
            b.focus_settings(&doc);
        })
        .child(content)
}

impl View<'_> {
    fn key(&self, key: String) -> String {
        if self.active {
            key
        } else {
            format!("{}-{key}", self.doc.id)
        }
    }

    fn heading(&self, s: &Browser, wide: bool) -> El {
        let t = self.theme;
        let section = self.doc.section;
        let mut heading = row()
            .w_full()
            .h(if wide { 64. } else { 44. })
            .center_y()
            .px(4.)
            .gap(8.)
            .child(label(section.name(), if wide { 25. } else { 18. }, 630., t.text).grow(1.));
        if self.width >= 280. {
            let (img, scope) = match section {
                Section::Settings | Section::Flags => (Icon::Spaces, "Workspace"),
                _ => (Icon::Profile, s.workspace.profile_name(self.doc.profile)),
            };
            heading = heading
                .child(icon(img, 15., Color::srgb(t.muted)))
                .child(label(scope, 12., 450., t.muted).max_w((0.36 * self.width).min(230.)));
        }
        if section == Section::Settings {
            // 保留 Rune 原有的窗口外观入口，不改变共享偏好的键盘顺序。
            let doc = self.doc.clone();
            heading = heading.child(
                el().key(self.key("settings-theme".into()))
                    .role("button")
                    .label("Toggle appearance")
                    .size(30., 30.)
                    .radius(8.)
                    .center()
                    .hover(Color::srgb(t.tab_hover))
                    .child(icon(
                        if s.dark { Icon::Sun } else { Icon::Moon },
                        16.,
                        Color::srgb(t.text),
                    ))
                    .on_press(move |s: &mut Browser| {
                        if s.focus_settings(&doc) {
                            s.toggle_dark();
                        }
                    }),
            );
        }
        heading
    }

    fn navigation(&self, wide: bool) -> El {
        let t = self.theme;
        let nav = if wide {
            col()
                .w(182.)
                .h_full()
                .min_h(0.)
                .scroll(ScrollSpec::default())
                .child(
                    row()
                        .h(64.)
                        .px(10.)
                        .gap(8.)
                        .center_y()
                        .child(icon(Icon::Settings, 20., Color::srgb(t.accent)))
                        .child(label("Settings", 17., 630., t.text)),
                )
        } else {
            let strip = row()
                .w_full()
                .h(40.)
                .padding(3.)
                .radius(12.)
                .fill(Color::srgb(t.toolbar));
            if self.width < 180. {
                strip.scroll_x()
            } else {
                strip
            }
        };
        nav.role("tablist")
            .label("Settings")
            .gap(3.)
            .children(Section::ALL.map(|section| self.nav_item(wide, section)))
    }

    fn nav_item(&self, wide: bool, section: Section) -> El {
        let t = self.theme;
        let image = match section {
            Section::Settings => Icon::Home,
            Section::Protection => Icon::Shield,
            Section::Extensions => Icon::Layers,
            Section::Storage => Icon::Folder,
            Section::Flags => Icon::Sparkles,
        };
        let active = section == self.doc.section;
        let color = if active { t.accent } else { t.muted };
        let doc = self.doc.clone();
        let mut item = row()
            .key(self.key(format!("section-{}", section.name())))
            .role("tab")
            .checked(active)
            .label(section.name())
            .radius(9.)
            .center_y()
            .gap(if wide { 10. } else { 5. })
            .child(icon(image, 16., Color::srgb(color)))
            .on_press(move |b: &mut Browser| {
                if b.focus_settings(&doc) {
                    b.open_internal(section);
                }
            });
        item = if wide {
            item.h(40.).w_full().px(12.)
        } else {
            item.h(34.).grow(1.).min_w(28.).justify_center()
        };
        item = if active {
            item.fill(Color::srgb(t.chrome))
        } else {
            item.hover(Color::srgb(t.tab_hover))
        };
        if self.width >= 650. {
            item = item.child(label(
                section.name(),
                if wide { 13. } else { 12. },
                if active { 620. } else { 480. },
                t.text,
            ));
        }
        if wide && section == Section::Flags && !active {
            item = item
                .child(el().grow(1.))
                .child(icon(Icon::External, 13., Color::srgb(t.muted)));
        }
        item
    }

    fn list(&self, rows: Vec<Row>) -> El {
        let mut next_control = 0;
        let rows = rows.iter().enumerate().map(|(index, item)| {
            let controls = item.controls.iter().map(|control| {
                let button = self.control(item, control, next_control);
                next_control += usize::from(control.action.is_some());
                button
            });
            let stacked = self.width < 450.
                || (item.controls.len() > 1 && self.width < 650.)
                || item.controls.len() > 3;
            let mut card = self.card(item, stacked).key(self.doc.row_key(index));
            if !item.controls.is_empty() {
                let buttons = row().gap(5.).flex_wrap().center_y();
                let buttons = if stacked { buttons.w_full() } else { buttons };
                card = card.child(buttons.children(controls));
            }
            card
        });
        col()
            .key(format!(
                "settings-list-{}-{}",
                self.doc.id, self.doc.generation
            ))
            .w_full()
            .grow(1.)
            .min_h(0.)
            .scroll(ScrollSpec::default())
            .child(col().w_full().gap(4.).pb(12.).children(rows))
    }

    fn card(&self, item: &Row, stacked: bool) -> El {
        let t = self.theme;
        let mut left = row().gap(12.).min_w(0.);
        left = if stacked {
            left.w_full()
        } else {
            left.grow(1.)
        };
        if self.width >= 330. {
            let color = if item.highlight { t.accent } else { t.muted };
            left = left.child(el().pt(2.).child(icon(item.icon, 17., Color::srgb(color))));
        }
        let title = text(item.title.clone())
            .font(TextStyle::new(14., 620.).lh(19.))
            .color(Color::srgb(t.text))
            .wrap_anywhere()
            .max_lines(2);
        let mut detail = text(item.detail.clone())
            .font(TextStyle::new(12., 420.).lh(17.))
            .color(Color::srgb(t.muted))
            .wrap_anywhere();
        if item
            .controls
            .iter()
            .any(|c| matches!(c.action, Some(Action::Copy(_))))
        {
            detail = detail.max_lines(3);
        }
        let content = left.child(col().grow(1.).min_w(0.).gap(4.).child(title).child(detail));
        let card = if stacked {
            col().gap(12.).items_start()
        } else {
            row().gap(8.).center_y()
        };
        card.w_full()
            .px(if self.width < 330. { 9. } else { 16. })
            .py(14.)
            .radius(13.)
            .fill(Color::srgb(if item.highlight {
                t.chrome
            } else {
                t.toolbar
            }))
            .child(content)
    }

    fn control(&self, item: &Row, control: &Control, index: usize) -> El {
        let t = self.theme;
        let disabled = control.action.is_none() || self.busy;
        let remove = matches!(control.action, Some(Action::Rule(Change::Remove(_))));
        let selection = self.page.and_then(|p| p.selected);
        let accent = if remove { t.negative } else { t.accent };
        let prefix = if control.action.is_some() {
            "settings-control"
        } else {
            "settings-unavailable"
        };
        let mut button = row()
            .key(self.key(format!("{prefix}-{index}")))
            .role("button")
            .label(format!("{} · {}", control.label, item.title))
            .disabled(disabled)
            .h(30.)
            .px(10.)
            .radius(8.)
            .center()
            .gap(4.);
        let selected = selection == Some(index) && control.action.is_some();
        button = button.border(
            1.,
            Color::srgb(t.accent).alpha(if selected { 1. } else { 0. }),
        );
        if disabled {
            button = button.opacity(0.52);
        } else if let Some(action) = control.action.clone() {
            let doc = self.doc.clone();
            button = button.hover_border(Color::srgb(accent)).on_press(
                move |s: &mut Browser, tx: &mut Tx| {
                    if s.focus_settings(&doc) {
                        s.settings_page_mut(&doc).selected = None;
                        s.settings_action(&doc, action.clone(), tx);
                    }
                },
            );
        }
        self.control_content(
            button,
            item,
            control,
            if remove || item.highlight {
                accent
            } else {
                t.text
            },
        )
    }

    fn control_content(&self, mut button: El, item: &Row, control: &Control, color: u32) -> El {
        let t = self.theme;
        match control.kind {
            ControlKind::Switch(on) => {
                let mut track = row()
                    .size(32., 18.)
                    .center_y()
                    .px(3.)
                    .radius(9.)
                    .fill(Color::srgb(if on { t.accent } else { t.border }));
                if on {
                    track = track.justify_end();
                }
                button
                    .role("switch")
                    .checked(on)
                    .label(item.title.clone())
                    .px(5.)
                    .gap(6.)
                    .child(label(control.label, 11., 480., t.muted))
                    .child(
                        track.child(el().size(12., 12.).radius(6.).fill(Color::srgb(if on {
                            t.tab_active
                        } else {
                            t.muted
                        }))),
                    )
            }
            ControlKind::Choice(chosen) => {
                if chosen {
                    button = button.child(icon(Icon::Check, 13., Color::srgb(t.accent)));
                }
                button
                    .role("radio")
                    .checked(chosen)
                    .fill(Color::srgb(if chosen { t.chrome } else { t.page }))
                    .child(label(
                        control.label,
                        12.,
                        if chosen { 600. } else { 500. },
                        t.text,
                    ))
            }
            ControlKind::Button => button
                .fill(Color::srgb(if item.highlight {
                    t.tab_active
                } else {
                    t.address
                }))
                .child(label(control.label, 12., 500., color)),
        }
    }

    fn footer(&self) -> Option<El> {
        let t = self.theme;
        let (message, ink) = match (self.busy, self.page.and_then(|p| p.note.as_ref())) {
            (true, _) => ("Updating settings…", t.muted),
            (_, Some(Ok(message))) => (*message, t.text),
            (_, Some(Err(error))) => (error.as_str(), t.negative),
            _ if self.width >= 540. => (
                "← →  Sections       ↑ ↓  Navigate       Enter  Select",
                t.muted,
            ),
            _ => return None,
        };
        Some(
            col()
                .w_full()
                .gap(10.)
                .pb(10.)
                .child(el().w_full().h(1.).fill(Color::srgb(t.border)))
                .child(
                    text(message.to_owned())
                        .font(TextStyle::new(11., 450.).lh(15.))
                        .color(Color::srgb(ink))
                        .wrap_anywhere()
                        .max_lines(3),
                ),
        )
    }
}

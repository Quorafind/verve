//! 预览时保持页面左侧可见。脚本确认不沿用保存按钮的位置，也不绑定回车。

use rune::{
    Color, El, Family, ScrollSpec, TextEdit, TextStyle, Tx, col, edit_access_opt, el, row, text,
    text_input,
};
use verve_browser::boosts::{Action, Field, Palette, Section, Typeface};
use verve_browser::shell::{icons::ChromeIcon, theme::BrowserTheme as Theme};

use super::super::{icons::icon, view::label};
use super::{Browser, EDITOR, Edit};

fn line() -> El {
    row().w_full().center_y().gap(6.)
}

fn note(value: impl Into<String>, color: u32) -> El {
    text(value.into())
        .font(TextStyle::new(13., 450.).lh(19.))
        .w_full()
        .wrap()
        .color(Color::srgb(color))
}

fn button(t: Theme, key: impl Into<String>, title: &str, action: Action, active: bool) -> El {
    let (bg, fg) = match action {
        Action::Save => (t.accent, 0xffffff),
        Action::Palette(p) => p
            .colors()
            .map(|(bg, fg, _)| (bg, fg))
            .unwrap_or((t.page, t.text)),
        _ if active => (t.tab_active, t.accent),
        _ => (t.address, t.text),
    };
    let name = match action {
        Action::Palette(p) => format!("{p:?} palette"),
        Action::Toggle => format!("Enable Boost, {title}"),
        Action::RunScript => format!("Run script on page load, {title}"),
        Action::Cancel if title == "×" => "Close Boosts".to_owned(),
        _ => title.to_owned(),
    };
    let key: String = key.into();
    let mut control = el()
        .key(key)
        .role("button")
        .label(name)
        .no_window_drag()
        .center()
        .h(30.)
        .px(8.)
        .radius(8.)
        .fill(Color::srgb(bg))
        .preserve_focus_on_press(true)
        .on_press(move |s: &mut Browser, tx: &mut Tx| s.boost_action(action, tx));
    if active {
        control = control.border(1.5, Color::srgb(t.accent));
    }
    if matches!(action, Action::Palette(_)) {
        control = control.h(42.);
    } else {
        control = control.hover(Color::srgb(if action == Action::Save {
            t.accent
        } else {
            t.tab_hover
        }));
    }
    let family = match action {
        Action::Font(Typeface::Serif) => Family::Named("Georgia"),
        Action::Font(Typeface::Mono) => Family::SystemMono,
        _ => Family::Sans,
    };
    let size = if title == "Aa" { 16. } else { 12. };
    control.child(label(title, size, 600., fg).font(TextStyle::new(size, 600.).family(family)))
}

fn design(edit: &Edit, t: Theme) -> El {
    let rule = edit.model.draft();
    let custom = rule.custom_colors != [None; 3];
    let mut colors = line();
    for (i, p) in Palette::ALL.into_iter().enumerate() {
        colors = colors.child(
            button(
                t,
                format!("boosts-palette-{i}"),
                if i == 0 { "Site" } else { "Aa" },
                Action::Palette(p),
                !custom && p == rule.palette,
            )
            .grow(1.),
        );
    }
    let mut fonts = line();
    for (i, font) in Typeface::ALL.into_iter().enumerate() {
        fonts = fonts.child(
            button(
                t,
                format!("boosts-font-{i}"),
                &format!("{font:?}"),
                Action::Font(font),
                rule.font == font && rule.custom_font.is_empty(),
            )
            .grow(1.),
        );
    }
    let font = if rule.custom_font.is_empty() {
        "Typeface".into()
    } else {
        format!("Typeface · {}", rule.custom_font)
    };
    let size = rule
        .size
        .map_or_else(|| "Site".to_owned(), |px| format!("{px} px"));
    let mut hidden =
        line().child(label(format!("{} hidden", rule.hidden.len()), 13., 500., t.muted).grow(1.));
    if !rule.hidden.is_empty() {
        hidden = hidden.child(button(t, "boosts-undo", "Undo hide", Action::Undo, false));
    }
    col()
        .w_full()
        .gap(10.)
        .child(label(
            if custom {
                "Palette · Custom colors"
            } else {
                "Palette"
            },
            13.,
            500.,
            t.muted,
        ))
        .child(colors)
        .child(label(font, 13., 500., t.muted))
        .child(fonts)
        .child(
            line()
                .child(label("Text size", 13., 500., t.muted).grow(1.))
                .child(button(t, "boosts-smaller", "−", Action::Size(-1), false))
                .child(label(size, 13., 500., t.text))
                .child(button(t, "boosts-larger", "+", Action::Size(1), false))
                .child(button(
                    t,
                    "boosts-site-size",
                    "Default",
                    Action::Size(0),
                    false,
                )),
        )
        .child(hidden.child(button(
            t,
            "boosts-zap",
            "Eraser",
            Action::Section(Section::Picker),
            false,
        )))
}

// 捕获该次编辑器的代次。面板关闭、换字段或导航后丢弃延迟到达的编辑事件。
fn field_at(s: &mut Browser, epoch: u64) -> Option<&mut TextEdit> {
    if s.boosts.field_epoch != epoch {
        return None;
    }
    s.current_edit()?;
    s.boosts.edit.as_mut()?.field.as_mut()
}

fn editor(edit: &Edit, t: Theme, epoch: u64) -> El {
    let Some(field) = &edit.field else {
        return el();
    };
    let mut input = text_input(field, TextStyle::new(13., 400.).mono().lh(19.))
        .key(EDITOR)
        .label(match edit.model.section() {
            Section::Custom(f) => f.label(),
            Section::Css => "CSS",
            _ => "JavaScript",
        })
        .color(Color::srgb(t.text))
        .w_full()
        .padding(10.)
        .radius(8.)
        .fill(Color::srgb(t.page))
        .border(1., Color::srgb(t.border))
        .on_edit_opt(edit_access_opt(move |s: &mut Browser| field_at(s, epoch)));
    if matches!(edit.model.section(), Section::Custom(_)) {
        input = input.single_line();
    } else {
        input = input.min_h(198.).on_submit(move |s: &mut Browser, _| {
            if let Some(field) = field_at(s, epoch) {
                field.insert("\n");
            }
        });
    }
    input
}

fn custom(edit: &Edit, t: Theme, field: Field, epoch: u64) -> El {
    let [paper, ink, link] = edit.model.draft().colors();
    let sample = TextStyle::new(14., 500.).family(Family::intern(&edit.model.draft().custom_font));
    let mut fields = line();
    for (i, option) in Field::ALL.into_iter().enumerate() {
        fields = fields.child(
            button(
                t,
                format!("boosts-field-{i}"),
                option.label(),
                Action::Section(Section::Custom(option)),
                field == option,
            )
            .grow(1.),
        );
    }
    col()
        .w_full()
        .gap(10.)
        .child(
            row()
                .center_y()
                .gap(8.)
                .w_full()
                .padding(12.)
                .radius(8.)
                .fill(Color::srgb(paper.unwrap_or(t.page)))
                .child(
                    label("The quick brown fox", 14., 500., ink.unwrap_or(t.text))
                        .font(sample)
                        .shrink()
                        .min_w(0.),
                )
                .child(label("Learn more", 14., 500., link.unwrap_or(t.accent)).font(sample)),
        )
        .child(fields)
        .child(note(
            if field == Field::Font {
                "Type the name of an installed font, such as Georgia."
            } else {
                "Enter a hex color such as #243658 or #369."
            },
            t.muted,
        ))
        .child(editor(edit, t, epoch))
        .child(
            line()
                .child(button(
                    t,
                    "boosts-clear",
                    "Clear",
                    Action::ClearField,
                    false,
                ))
                .child(el().grow(1.))
                .child(button(
                    t,
                    "boosts-apply",
                    "Apply & preview",
                    Action::Section(Section::Design),
                    true,
                )),
        )
}

fn code(edit: &Edit, t: Theme, epoch: u64) -> El {
    let controls = if edit.model.section() == Section::Css {
        line()
            .child(
                label("Use !important to override site rules.", 12., 500., t.muted)
                    .min_w(0.)
                    .shrink()
                    .grow(1.),
            )
            .child(button(
                t,
                "boosts-preview",
                "Preview",
                Action::Preview,
                false,
            ))
    } else {
        let active = edit.model.draft().run_script;
        line()
            .child(label("Run on page load", 13., 500., t.muted).grow(1.))
            .child(button(
                t,
                "boosts-script",
                if active { "On" } else { "Off" },
                Action::RunScript,
                active,
            ))
    };
    col()
        .w_full()
        .gap(10.)
        .child(controls)
        .child(editor(edit, t, epoch))
}

fn confirm(edit: &Edit, t: Theme, profile: &str) -> El {
    // 完整展示规范化后的源，避免长子域掩盖真实域名或端口。
    let site = edit
        .model
        .site()
        .as_bytes()
        .chunks(32)
        .map(String::from_utf8_lossy)
        .collect::<Vec<_>>()
        .join("\n");
    col().w_full().gap(12.)
        .child(icon(ChromeIcon::Lock,22.,Color::srgb(t.accent)))
        .child(label("Trust this script?",16.,600.,t.text))
        .child(note(format!("It will run now and on future visits in the {profile} profile."),t.text))
        .child(note(site,t.accent))
        .child(note("It can read and change page data and make requests as you. Only run code you understand.", t.text))
}

fn footer(t: Theme, confirming: bool) -> El {
    if confirming {
        return line()
            .child(button(
                t,
                "boosts-trust",
                "Trust & run",
                Action::Trust,
                true,
            ))
            .child(el().grow(1.))
            .child(button(
                t,
                "boosts-review",
                "Review script",
                Action::Section(Section::Javascript),
                false,
            ));
    }
    line()
        .child(button(t, "boosts-reset", "Reset", Action::Reset, false))
        .child(el().grow(1.))
        .child(button(t, "boosts-cancel", "Cancel", Action::Cancel, false))
        .child(button(t, "boosts-save", "Save Boost", Action::Save, false))
}

fn picker_hint(t: Theme, w: f32) -> El {
    row()
        .absolute((w * 0.26).min((w - 284.).max(0.)), 3.)
        .center_y()
        .gap(12.)
        .hit()
        .no_window_drag()
        .px(10.)
        .radius(10.)
        .fill(Color::srgb(t.toolbar))
        .shadow(2., 6., Color::BLACK.alpha(0.12))
        .child(label("Click an element to hide it", 12., 500., t.text))
        .child(button(
            t,
            "boosts-picker-cancel",
            "Cancel  Esc",
            Action::Section(Section::Design),
            false,
        ))
}

fn header(edit: &Edit, t: Theme, profile: &str) -> El {
    let mut header = line().child(
        col()
            .grow(1.)
            .min_w(0.)
            .shrink()
            .gap(3.)
            .child(label(format!("Boosts · {profile}"), 15., 600., t.text))
            .child(label(edit.model.site(), 12., 450., t.muted)),
    );
    if edit.model.section() != Section::Confirm {
        let enabled = edit.model.draft().enabled;
        header = header.child(button(
            t,
            "boosts-toggle",
            if enabled { "On" } else { "Off" },
            Action::Toggle,
            enabled,
        ));
    }
    header.child(button(t, "boosts-close", "×", Action::Cancel, false))
}

fn sections(t: Theme, section: Section) -> El {
    let mut sections = line();
    for (key, title, target) in [
        ("boosts-design", "Design", Section::Design),
        (
            "boosts-custom",
            "Custom",
            Section::Custom(Field::Background),
        ),
        ("boosts-css", "CSS", Section::Css),
        ("boosts-javascript", "JavaScript", Section::Javascript),
    ] {
        let on = section == target
            || matches!((section, target), (Section::Custom(_), Section::Custom(_)));
        sections = sections.child(button(t, key, title, Action::Section(target), on).grow(1.));
    }
    sections
}

pub(crate) fn overlay(s: &Browser, t: Theme, (w, h): (f32, f32)) -> Option<El> {
    let edit = s.current_edit()?;
    let section = edit.model.section();
    if section == Section::Picker {
        return Some(picker_hint(t, w));
    }
    let profile = s.workspace.profile_name(edit.model.profile());
    let confirming = section == Section::Confirm;
    let epoch = s.boosts.field_epoch;
    let width = (w * 0.92).min(406.);
    let height = (h * 0.86).min(456.);
    let mut panel = col()
        .key("boosts-panel")
        .role("dialog")
        .label(format!("Boosts for {}", edit.model.site()))
        .absolute((w - width - 18.).max(0.), 46f32.min(h - height))
        .size(width, height)
        .padding(18.)
        .gap(14.)
        .radius(16.)
        .hit()
        .no_window_drag()
        .fill(Color::srgb(t.toolbar))
        .border(1., Color::srgb(t.border))
        .shadow(6., 24., Color::BLACK.alpha(0.18))
        .preserve_focus_on_press(true)
        .on_background_press(|_: &mut Browser| {})
        .child(header(edit, t, profile));
    if !confirming {
        panel = panel.child(sections(t, section));
    }
    let body = match section {
        Section::Confirm => confirm(edit, t, profile),
        Section::Design => design(edit, t),
        Section::Custom(field) => custom(edit, t, field, epoch),
        Section::Css | Section::Javascript => code(edit, t, epoch),
        Section::Picker => return None,
    };
    panel = panel
        .child(
            col()
                // Rune 的异步粘贴核对焦点路径。切换编辑区时同时更换父路径并重置滚动。
                .key(format!("boosts-body-{epoch}"))
                .grow(1.)
                .min_h(0.)
                .w_full()
                .scroll(ScrollSpec::default())
                .child(body),
        )
        .child(footer(t, confirming));
    let scrim = el()
        .key("boosts-scrim")
        .absolute(0., 0.)
        .w_full()
        .h_full()
        .hit()
        .no_window_drag()
        .fill(Color::srgb(0x10152a).alpha(0.08))
        .on_background_press(|s: &mut Browser, tx: &mut Tx| s.boost_action(Action::Cancel, tx));
    Some(
        el().absolute(0., 0.)
            .w_full()
            .h_full()
            .child(scrim)
            .child(panel),
    )
}

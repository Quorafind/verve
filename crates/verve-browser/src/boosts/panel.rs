//! Boosts 面板的内容。两种窗口按同一份描述绘制，按钮的动作交回 [`BoostEditor`] 处理。
//! 文案、可用的操作和读屏名称只在这里维护，窗口决定字体、间距和主题颜色。

use super::{Action, BoostEditor, Field, Palette, Part, Pick, Property, Section, Typeface};
use crate::shell::components::chord;
use crate::shell::icons::ChromeIcon as Icon;

/// 按钮的画法。除色板外，颜色都由窗口的主题决定。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Look {
    Plain,
    /// 没有底色，用于取消和关闭。
    Quiet,
    /// 面板里唯一的主操作。
    Primary,
    /// 描边强调。
    Accent,
    /// 分区标签。
    Tab,
    /// 带状态点的开关。
    Toggle,
    /// 元素路径，等宽小字。
    Crumb,
    /// 网站配色，依次为背景和文字。`None` 沿用网站。
    Palette(Option<(u32, u32)>),
    Swatch(u32),
    Font(Typeface),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Button {
    pub key: String,
    pub title: String,
    /// 读屏名称。
    pub name: String,
    pub icon: Option<Icon>,
    pub action: Action,
    pub look: Look,
    pub on: bool,
    /// 平分所在行的剩余宽度。
    pub wide: bool,
    pub height: u16,
}

impl Button {
    fn new(key: impl Into<String>, title: impl Into<String>, action: Action) -> Self {
        let title = title.into();
        Self {
            key: key.into(),
            name: title.clone(),
            title,
            icon: None,
            action,
            look: Look::Plain,
            on: false,
            wide: false,
            height: 30,
        }
    }

    fn look(self, look: Look) -> Self {
        Self { look, ..self }
    }

    fn named(self, name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..self
        }
    }

    fn icon(self, icon: Icon) -> Self {
        Self {
            icon: Some(icon),
            ..self
        }
    }

    fn on(self, on: bool) -> Self {
        Self { on, ..self }
    }

    fn wide(self) -> Self {
        Self { wide: true, ..self }
    }

    fn height(self, height: u16) -> Self {
        Self { height, ..self }
    }
}

/// 一行中的一格。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Cell {
    Button(Button),
    /// 占满剩余宽度的说明，过长时截断。
    Caption(String),
    /// 居中显示的当前数值。
    Value(String),
    Space,
    /// 元素路径的分隔箭头。
    Arrow,
}

impl From<Button> for Cell {
    fn from(button: Button) -> Self {
        Self::Button(button)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub key: String,
    /// 元素的选择器，等宽显示。
    pub title: String,
    pub detail: String,
    /// 点按整行执行的动作。
    pub open: Option<Action>,
    pub remove: Button,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
    Caption(String),
    /// 可以换行的说明。
    Note(String),
    Row(Vec<Cell>),
    /// 放不下时换行。
    Wrap(Vec<Cell>),
    Divider,
    /// 用当前配色和字体显示的例句。
    Sample {
        paper: Option<u32>,
        ink: Option<u32>,
        link: Option<u32>,
        font: String,
    },
    /// 当前分区的文本框，内容来自 [`BoostEditor::text`]。
    Editor {
        name: &'static str,
        single: bool,
    },
    Entry(Entry),
    /// 确认运行脚本时的图标和标题。
    Alert(&'static str),
    Text(String),
    /// 需要用户核对的网站地址。
    Site(String),
}

pub const SAMPLE: (&str, &str) = ("The quick brown fox", "Learn more");

/// 面板从上到下的内容。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Panel {
    pub title: String,
    pub site: String,
    pub toggle: Option<Button>,
    pub close: Button,
    pub sections: Vec<Button>,
    pub body: Vec<Block>,
    pub footer: Vec<Cell>,
}

/// 选取元素时页面上方的提示和取消按钮。
pub fn picker(pick: Pick) -> (&'static str, Button) {
    let hint = match pick {
        Pick::Hide => "Click an element to hide it",
        Pick::Style => "Click an element to style it",
    };
    let cancel = Button::new(
        "boosts-picker-cancel",
        format!("Cancel  {}", chord("Esc")),
        Action::Section(Section::Elements),
    );
    (hint, cancel)
}

fn state(on: bool) -> &'static str {
    if on { "On" } else { "Off" }
}

fn pick(key: &'static str, title: &'static str, pick: Pick) -> Button {
    Button::new(key, title, Action::Section(Section::Picker(pick)))
}

impl Panel {
    pub fn new(model: &BoostEditor, profile: &str) -> Self {
        let section = model.section();
        let confirming = section == Section::Confirm;
        let enabled = model.draft().enabled;
        let toggle = Button::new("boosts-toggle", state(enabled), Action::Toggle)
            .named(format!("Enable Boost, {}", state(enabled)))
            .look(Look::Toggle)
            .on(enabled);
        Self {
            title: format!("Boosts · {profile}"),
            site: model.site().to_owned(),
            toggle: (!confirming).then_some(toggle),
            close: Button::new("boosts-close", "", Action::Cancel)
                .named("Close Boosts")
                .icon(Icon::TabClose)
                .look(Look::Quiet),
            sections: if confirming {
                Vec::new()
            } else {
                sections(section)
            },
            body: match section {
                Section::Design => design(model),
                Section::Custom(field) => custom(model, field),
                Section::Elements => elements(model),
                Section::Element(part) => element(model, part),
                Section::Css | Section::Javascript => code(model),
                Section::Confirm => confirm(model, profile),
                Section::Picker(_) => Vec::new(),
            },
            footer: footer(confirming),
        }
    }
}

fn sections(section: Section) -> Vec<Button> {
    [
        ("boosts-design", "Design", Section::Design),
        (
            "boosts-custom",
            "Custom",
            Section::Custom(Field::Background),
        ),
        ("boosts-elements", "Elements", Section::Elements),
        ("boosts-css", "CSS", Section::Css),
        ("boosts-javascript", "JavaScript", Section::Javascript),
    ]
    .into_iter()
    .map(|(key, title, target)| {
        let on = section == target
            || matches!(
                (section, target),
                (Section::Custom(_), Section::Custom(_)) | (Section::Element(_), Section::Elements)
            );
        Button::new(key, title, Action::Section(target))
            .look(Look::Tab)
            .on(on)
            .wide()
    })
    .collect()
}

fn design(model: &BoostEditor) -> Vec<Block> {
    let rule = model.draft();
    let custom = rule.custom_colors != [None; 3];
    let palettes = Palette::ALL.into_iter().enumerate().map(|(i, palette)| {
        let colors = palette.colors().map(|(paper, ink, _)| (paper, ink));
        let title = if colors.is_some() { "Aa" } else { "Site" };
        Button::new(
            format!("boosts-palette-{i}"),
            title,
            Action::Palette(palette),
        )
        .named(format!("{palette:?} palette"))
        .look(Look::Palette(colors))
        .on(!custom && rule.palette == palette)
        .height(42)
        .wide()
        .into()
    });
    let fonts = Typeface::ALL.into_iter().enumerate().map(|(i, font)| {
        Button::new(
            format!("boosts-font-{i}"),
            format!("{font:?}"),
            Action::Font(font),
        )
        .look(Look::Font(font))
        .on(rule.font == font && rule.custom_font.is_empty())
        .wide()
        .into()
    });
    let size = rule
        .size
        .map_or_else(|| "Site".to_owned(), |px| format!("{px} px"));
    let mut changes = vec![Cell::Caption(format!(
        "{} hidden · {} styled",
        rule.hidden.len(),
        rule.styles.len()
    ))];
    if !rule.hidden.is_empty() {
        changes.push(Button::new("boosts-undo", "Undo hide", Action::Undo).into());
    }
    // 关闭的 Boost 不会应用到网页，此时选取元素看不到效果。
    if rule.enabled {
        changes.push(pick("boosts-zap", "Eraser", Pick::Hide).into());
        changes.push(pick("boosts-pick", "Style", Pick::Style).into());
    }
    vec![
        Block::Caption(if custom {
            "Palette · Custom colors".to_owned()
        } else {
            "Palette".to_owned()
        }),
        Block::Row(palettes.collect()),
        Block::Caption(if rule.custom_font.is_empty() {
            "Typeface".to_owned()
        } else {
            format!("Typeface · {}", rule.custom_font)
        }),
        Block::Row(fonts.collect()),
        Block::Row(vec![
            Cell::Caption("Text size".to_owned()),
            Button::new("boosts-smaller", "−", Action::Size(-1))
                .named("Smaller text")
                .into(),
            Cell::Value(size),
            Button::new("boosts-larger", "+", Action::Size(1))
                .named("Larger text")
                .into(),
            Button::new("boosts-site-size", "Default", Action::Size(0))
                .named("Default text size")
                .into(),
        ]),
        Block::Divider,
        Block::Row(changes),
    ]
}

fn custom(model: &BoostEditor, field: Field) -> Vec<Block> {
    let rule = model.draft();
    let fields = Field::ALL.into_iter().enumerate().map(|(i, option)| {
        Button::new(
            format!("boosts-field-{i}"),
            option.label(),
            Action::Section(Section::Custom(option)),
        )
        .on(option == field)
        .wide()
        .into()
    });
    let [paper, ink, link] = rule.colors();
    let hint = if field == Field::Font {
        "Type the name of an installed font, such as Georgia."
    } else {
        "Enter a hex color such as #243658 or #369."
    };
    vec![
        Block::Sample {
            paper,
            ink,
            link,
            font: rule.custom_font.clone(),
        },
        Block::Row(fields.collect()),
        Block::Note(hint.to_owned()),
        Block::Editor {
            name: field.label(),
            single: true,
        },
        Block::Row(vec![
            Button::new("boosts-clear", "Clear", Action::ClearField).into(),
            Cell::Space,
            Button::new(
                "boosts-apply",
                "Apply & preview",
                Action::Section(Section::Design),
            )
            .into(),
        ]),
    ]
}

fn elements(model: &BoostEditor) -> Vec<Block> {
    let rule = model.draft();
    if !rule.enabled {
        return vec![Block::Note(
            "Turn this Boost on to change elements.".to_owned(),
        )];
    }
    let mut list = vec![Block::Row(vec![
        pick("boosts-pick", "Style an element", Pick::Style)
            .icon(Icon::Brush)
            .look(Look::Accent)
            .height(36)
            .wide()
            .into(),
        pick("boosts-zap", "Hide an element", Pick::Hide)
            .height(36)
            .wide()
            .into(),
    ])];
    if rule.styles.is_empty() && rule.hidden.is_empty() {
        list.push(Block::Note(
            "Pick anything on the page to recolor, resize or hide it.".to_owned(),
        ));
        return list;
    }
    let entry = |key: String, title: &str, detail, open, help: &str, remove| {
        Block::Entry(Entry {
            remove: Button::new(format!("{key}-remove"), "", remove)
                .named(format!("{help} {title}"))
                .icon(Icon::TabClose)
                .look(Look::Quiet),
            key,
            title: title.to_owned(),
            detail,
            open,
        })
    };
    list.extend(rule.styles.iter().enumerate().map(|(i, style)| {
        entry(
            format!("boosts-style-{i}"),
            &style.selector,
            style.summary(),
            Some(Action::EditStyle(i)),
            "Remove style for",
            Action::RemoveStyle(i),
        )
    }));
    list.extend(rule.hidden.iter().enumerate().map(|(i, selector)| {
        entry(
            format!("boosts-hidden-{i}"),
            selector,
            "Hidden".to_owned(),
            None,
            "Show",
            Action::Restore(i),
        )
    }));
    list
}

/// 选中元素到根元素的路径，从外到内排列，与页面结构一致。
fn path(model: &BoostEditor) -> Option<Block> {
    let element = model.element()?;
    let mut path = Vec::new();
    for (i, target) in element.targets().iter().enumerate().rev() {
        path.push(
            Button::new(
                format!("boosts-target-{i}"),
                target.label.clone(),
                Action::Target(i),
            )
            .look(Look::Crumb)
            .on(i == element.at())
            .height(24)
            .into(),
        );
        if i != 0 {
            path.push(Cell::Arrow);
        }
    }
    (!path.is_empty()).then_some(Block::Wrap(path))
}

fn scope(model: &BoostEditor) -> Option<Block> {
    let (all, count) = model.element()?.similar()?;
    let choice = |key: &str, title: String, similar| {
        Button::new(key, title, Action::Similar(similar))
            .on(all == similar)
            .wide()
            .into()
    };
    Some(Block::Row(vec![
        choice("boosts-only", "Only this one".to_owned(), false),
        choice("boosts-similar", format!("All {count} like it"), true),
    ]))
}

fn presets(model: &BoostEditor, property: Property) -> Block {
    let current = model.value(property);
    let mut row: Vec<Cell> = property
        .presets()
        .iter()
        .copied()
        .enumerate()
        .map(|(i, value)| {
            let key = format!("boosts-preset-{i}");
            let (action, on) = (Action::Value(value), current == Some(value));
            if property.is_color() {
                Button::new(key, "", action)
                    .named(property.format(value))
                    .look(Look::Swatch(value))
                    .on(on)
                    .height(26)
                    .into()
            } else {
                Button::new(key, property.format(value), action)
                    .on(on)
                    .wide()
                    .into()
            }
        })
        .collect();
    if !property.is_color() {
        let name = property.label();
        row.push(
            Button::new("boosts-less", "−", Action::Step(-1))
                .named(format!("Decrease {name}"))
                .into(),
        );
        row.push(
            Button::new("boosts-more", "+", Action::Step(1))
                .named(format!("Increase {name}"))
                .into(),
        );
    }
    Block::Row(row)
}

fn element(model: &BoostEditor, part: Part) -> Vec<Block> {
    let all = std::iter::once(Part::Selector).chain(Property::ALL.map(Part::Property));
    let parts = all.enumerate().map(|(i, option)| {
        let label = option.label();
        // 已经设置过的属性带一个圆点，不必逐项点开查看。
        let set = matches!(option, Part::Property(p) if model.value(p).is_some());
        let (title, name) = if set {
            (format!("{label} •"), format!("{label}, changed"))
        } else {
            (label.to_owned(), label.to_owned())
        };
        Button::new(
            format!("boosts-part-{i}"),
            title,
            Action::Section(Section::Element(option)),
        )
        .named(name)
        .on(option == part)
        .height(28)
        .wide()
        .into()
    });
    let mut body: Vec<Block> = path(model).into_iter().chain(scope(model)).collect();
    body.push(Block::Wrap(parts.collect()));
    let hint = match part {
        Part::Selector => "Every element matching this selector changes.".to_owned(),
        Part::Property(property) => {
            body.push(presets(model, property));
            model.site_value(property).map_or_else(
                || "Leave empty to keep the site's own value.".to_owned(),
                |value| format!("The site uses {}.", property.format(value)),
            )
        }
    };
    body.push(Block::Editor {
        name: part.label(),
        single: true,
    });
    body.push(Block::Note(hint));
    let mut actions = vec![
        Button::new(
            "boosts-element-done",
            "Done",
            Action::Section(Section::Elements),
        )
        .into(),
        Cell::Space,
    ];
    if matches!(part, Part::Property(_)) {
        actions.push(Button::new("boosts-clear", "Use site value", Action::ClearField).into());
    }
    actions.push(Button::new("boosts-hide-element", "Hide", Action::HideElement).into());
    body.push(Block::Row(actions));
    body
}

fn code(model: &BoostEditor) -> Vec<Block> {
    let css = model.section() == Section::Css;
    let controls = if css {
        vec![
            Cell::Caption("Use !important to override site rules.".to_owned()),
            Button::new("boosts-preview", "Preview", Action::Preview).into(),
        ]
    } else {
        let active = model.draft().run_script;
        vec![
            Cell::Caption("Run on page load".to_owned()),
            Button::new("boosts-script", state(active), Action::RunScript)
                .named(format!("Run script on page load, {}", state(active)))
                .look(Look::Toggle)
                .on(active)
                .into(),
        ]
    };
    vec![
        Block::Row(controls),
        Block::Editor {
            name: if css { "CSS" } else { "JavaScript" },
            single: false,
        },
    ]
}

fn confirm(model: &BoostEditor, profile: &str) -> Vec<Block> {
    // 源经过 URL 规范化。分行完整展示，避免长子域掩盖真实域名或端口。
    let site = model
        .site()
        .as_bytes()
        .chunks(32)
        .map(String::from_utf8_lossy)
        .collect::<Vec<_>>()
        .join("\n");
    vec![
        Block::Alert("Trust this script?"),
        Block::Text(format!(
            "It will run now and on future visits in the {profile} profile."
        )),
        Block::Site(site),
        Block::Text(
            "It can read and change page data and make requests as you. Only run code you understand."
                .to_owned(),
        ),
    ]
}

fn footer(confirming: bool) -> Vec<Cell> {
    if confirming {
        // 确认动作放在保存按钮的另一端，避免连续点击误授信。
        return vec![
            Button::new("boosts-trust", "Trust & run", Action::Trust)
                .look(Look::Accent)
                .into(),
            Cell::Space,
            Button::new(
                "boosts-review",
                "Review script",
                Action::Section(Section::Javascript),
            )
            .into(),
        ];
    }
    vec![
        Button::new("boosts-reset", "Reset", Action::Reset).into(),
        Cell::Space,
        Button::new("boosts-cancel", "Cancel", Action::Cancel)
            .look(Look::Quiet)
            .into(),
        Button::new("boosts-save", "Save Boost", Action::Save)
            .look(Look::Primary)
            .height(34)
            .into(),
    ]
}

#[cfg(test)]
mod tests;

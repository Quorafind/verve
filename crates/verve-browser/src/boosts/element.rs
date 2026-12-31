//! 单个元素或一组同类元素的外观。属性值带类型保存，生成 CSS 时不拼接任意文本。

use std::collections::BTreeMap;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};
use verve_dom::css::SelectorList;

use super::fields::parse_color;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Property {
    Color,
    Background,
    Size,
    Weight,
    Padding,
    Margin,
    Corners,
    Width,
    Opacity,
}

struct Range {
    min: u32,
    max: u32,
    step: u32,
    /// 站点没有给出可用的数值时，加减从这里开始。
    start: u32,
    unit: &'static str,
    error: &'static str,
}

impl Property {
    pub const ALL: [Self; 9] = [
        Self::Color,
        Self::Background,
        Self::Size,
        Self::Weight,
        Self::Padding,
        Self::Margin,
        Self::Corners,
        Self::Width,
        Self::Opacity,
    ];
    pub(super) const COUNT: usize = Self::ALL.len();

    pub fn label(self) -> &'static str {
        match self {
            Self::Color => "Text",
            Self::Background => "Background",
            Self::Size => "Size",
            Self::Weight => "Weight",
            Self::Padding => "Padding",
            Self::Margin => "Margin",
            Self::Corners => "Corners",
            Self::Width => "Max width",
            Self::Opacity => "Opacity",
        }
    }

    pub fn is_color(self) -> bool {
        matches!(self, Self::Color | Self::Background)
    }

    /// 常用取值。颜色是 0xRRGGBB，其余使用属性自己的单位。
    pub fn presets(self) -> &'static [u32] {
        match self {
            Self::Color => &[
                0x1b2028, 0x5b6475, 0xffffff, 0xc2362f, 0xb4690e, 0x15724f, 0x2459c4, 0x7a3fc4,
            ],
            Self::Background => &[
                0xffffff, 0xfff6e5, 0xffe9e7, 0xe2efe5, 0xeaf2ff, 0xf3eaff, 0x30253e, 0x1b2028,
            ],
            Self::Size => &[13, 16, 20, 28],
            Self::Weight => &[300, 400, 600, 800],
            Self::Padding | Self::Margin => &[0, 8, 16, 32],
            Self::Corners => &[0, 6, 12, 24],
            Self::Width => &[480, 640, 760, 960],
            Self::Opacity => &[25, 50, 75, 100],
        }
    }

    fn range(self) -> Option<Range> {
        let (min, max, step, start, unit, error) = match self {
            Self::Color | Self::Background => return None,
            Self::Size => (6, 200, 1, 16, "px", "Enter a size from 6 to 200."),
            Self::Weight => (100, 900, 100, 400, "", "Enter a weight from 100 to 900."),
            Self::Padding => (0, 200, 2, 0, "px", "Enter a padding from 0 to 200."),
            Self::Margin => (0, 200, 2, 0, "px", "Enter a margin from 0 to 200."),
            Self::Corners => (0, 200, 2, 0, "px", "Enter a radius from 0 to 200."),
            Self::Width => (40, 4000, 20, 640, "px", "Enter a width from 40 to 4000."),
            Self::Opacity => (0, 100, 5, 100, "%", "Enter an opacity from 0 to 100."),
        };
        Some(Range {
            min,
            max,
            step,
            start,
            unit,
            error,
        })
    }

    /// 磁盘和渲染进程给出的数值都先收进允许范围。
    pub(super) fn clamp(self, value: u32) -> u32 {
        self.range()
            .map_or(value & 0xff_ffff, |r| value.clamp(r.min, r.max))
    }

    pub fn format(self, value: u32) -> String {
        match self.range() {
            None => format!("#{value:06X}"),
            Some(range) => format!("{value}{}", range.unit),
        }
    }

    /// 空文本表示沿用站点的取值。
    pub(super) fn parse(self, text: &str) -> Result<Option<u32>, &'static str> {
        let Some(range) = self.range() else {
            return parse_color(text);
        };
        let text = text.trim();
        if text.is_empty() {
            return Ok(None);
        }
        text.strip_suffix(range.unit)
            .unwrap_or(text)
            .trim_end()
            .parse()
            .ok()
            .filter(|value| (range.min..=range.max).contains(value))
            .map(Some)
            .ok_or(range.error)
    }

    /// 按步长对齐，17 减一步得到 16 而不是 15。
    pub(super) fn step(self, value: Option<u32>, delta: i8) -> Option<u32> {
        let range = self.range()?;
        let value = value.unwrap_or(range.start);
        let next = if delta < 0 {
            value.saturating_sub(1) / range.step * range.step
        } else {
            (value / range.step + 1) * range.step
        };
        Some(next.clamp(range.min, range.max))
    }

    /// 选取时读取的计算值。`auto`、`none` 等没有对应数值的写法返回空。
    pub(super) fn read<'a>(self, style: impl Fn(&str) -> Option<&'a str>) -> Option<u32> {
        let name = match self {
            Self::Color => "color",
            Self::Background => "background-color",
            Self::Size => "font-size",
            Self::Weight => "font-weight",
            Self::Padding => "padding-top",
            Self::Margin => "margin-top",
            Self::Corners => "border-top-left-radius",
            Self::Width => "max-width",
            Self::Opacity => "opacity",
        };
        let text = style(name)?;
        if self.is_color() {
            let [r, g, b, a] = verve_dom::css::color(text)?;
            let channel = |v: f32| (v.clamp(0., 1.) * 255.).round() as u32;
            return (a > 0.).then(|| channel(r) << 16 | channel(g) << 8 | channel(b));
        }
        let number: f32 = match text {
            "normal" => 400.,
            "bold" => 700.,
            _ => text.strip_suffix("px").unwrap_or(text).parse().ok()?,
        };
        let number = if self == Self::Opacity {
            number * 100.
        } else {
            number
        };
        (0. ..=1e6).contains(&number).then(|| number.round() as u32)
    }

    fn write(self, value: u32, css: &mut String) {
        let value = self.clamp(value);
        let _ = match self {
            Self::Color => write!(css, " color: #{value:06x} !important;"),
            // 站点常用渐变或图片铺底，只改 background-color 会被它们盖住。
            Self::Background => write!(css, " background: #{value:06x} !important;"),
            Self::Size => write!(css, " font-size: {value}px !important;"),
            Self::Weight => write!(css, " font-weight: {value} !important;"),
            Self::Padding => write!(css, " padding: {value}px !important;"),
            Self::Margin => write!(css, " margin: {value}px !important;"),
            Self::Corners => write!(css, " border-radius: {value}px !important;"),
            Self::Width => write!(css, " max-width: {value}px !important;"),
            Self::Opacity => write!(
                css,
                " opacity: {}.{:02} !important;",
                value / 100,
                value % 100
            ),
        };
    }
}

/// 以选择器为键的一条外观规则。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ElementStyle {
    pub selector: String,
    pub values: BTreeMap<Property, u32>,
}

impl ElementStyle {
    pub(super) fn write(&self, css: &mut String) {
        if self.values.is_empty() || check_selector(&self.selector).is_err() {
            return;
        }
        let _ = write!(css, "{} {{", self.selector);
        for (property, value) in &self.values {
            property.write(*value, css);
        }
        css.push_str(" }\n");
    }

    /// 列表中的概要，例如 `Text #C2362F · Size 20px`。
    pub fn summary(&self) -> String {
        let mut text = String::new();
        for (property, value) in &self.values {
            if !text.is_empty() {
                text.push_str(" · ");
            }
            let _ = write!(text, "{} {}", property.label(), property.format(*value));
        }
        text
    }
}

/// 选择器写入用户样式表前必须能独立解析，且不含会结束当前规则的字符。
pub(super) fn check_selector(text: &str) -> Result<&str, &'static str> {
    const ERROR: &str = "Enter a CSS selector such as .card or nav > a.";
    let text = text.trim();
    let unsafe_text = text.len() > 1024
        || text.contains(['{', '}', ';', '@', '<'])
        || text.contains("/*")
        || text.chars().any(char::is_control);
    if text.is_empty() || unsafe_text || SelectorList::parse(text).is_err() {
        return Err(ERROR);
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_keep_their_type_and_range() {
        for (property, text, value) in [
            (Property::Size, "20", 20),
            (Property::Size, " 20 px ", 20),
            (Property::Opacity, "50%", 50),
            (Property::Weight, "600", 600),
            (Property::Color, "#36a", 0x3366aa),
        ] {
            assert_eq!(property.parse(text), Ok(Some(value)), "{text}");
            assert_eq!(property.parse(&property.format(value)), Ok(Some(value)));
        }
        for (property, text) in [
            (Property::Size, "20px; color: red"),
            (Property::Size, "900"),
            (Property::Width, "-1"),
            (Property::Color, "red"),
        ] {
            assert!(property.parse(text).is_err(), "{text}");
        }
        for property in Property::ALL {
            assert_eq!(property.parse("  "), Ok(None));
            for preset in property.presets() {
                assert_eq!(property.clamp(*preset), *preset);
            }
        }
        assert_eq!(Property::Weight.step(None, 1), Some(500));
        assert_eq!(Property::Padding.step(Some(17), -1), Some(16));
        assert_eq!(Property::Opacity.step(Some(0), -1), Some(0));
        assert_eq!(Property::Color.step(Some(1), 1), None);
    }

    #[test]
    fn a_rule_cannot_leave_its_own_block() {
        for bad in [
            "",
            "a{}body",
            "a; b",
            "a /* b",
            "@media print",
            "p >",
            "</style>",
        ] {
            assert!(check_selector(bad).is_err(), "{bad}");
        }
        assert_eq!(check_selector(" .card > a:hover "), Ok(".card > a:hover"));
        let mut rule = ElementStyle {
            selector: ".card".into(),
            values: BTreeMap::from([(Property::Size, 9000), (Property::Opacity, 5)]),
        };
        let mut css = String::new();
        rule.write(&mut css);
        assert_eq!(
            css,
            ".card { font-size: 200px !important; opacity: 0.05 !important; }\n"
        );
        css.clear();
        rule.selector = "a{}body".into();
        rule.write(&mut css);
        assert!(css.is_empty());
    }
}

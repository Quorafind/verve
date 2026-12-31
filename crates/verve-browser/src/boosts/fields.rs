//! 单项调整可叠加在配色预设上，空值恢复该项默认值。

use crate::boosts::Boost;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Field {
    Background,
    Text,
    Links,
    Font,
}

impl Field {
    pub const ALL: [Self; 4] = [Self::Background, Self::Text, Self::Links, Self::Font];

    pub fn label(self) -> &'static str {
        match self {
            Self::Background => "Background",
            Self::Text => "Text",
            Self::Links => "Links",
            Self::Font => "Font",
        }
    }

    pub fn value(self, rule: &Boost) -> String {
        if self == Self::Font {
            return rule.custom_font.clone();
        }
        rule.colors()[self as usize].map_or_else(String::new, |color| format!("#{color:06X}"))
    }

    pub(super) fn apply(self, rule: &mut Boost, value: &str) -> Result<(), &'static str> {
        let value = value.trim();
        if self == Self::Font {
            if value.len() > 256 || value.chars().any(char::is_control) {
                return Err("Enter one font name, without line breaks.");
            }
            rule.custom_font = value.to_owned();
            return Ok(());
        }
        let color = parse_color(value)?;
        // 仅浏览预设时不应固化覆盖值，否则之后切换预设不会生效。
        let i = self as usize;
        if color.is_none() || color != rule.colors()[i] {
            rule.custom_colors[i] = color;
        }
        Ok(())
    }
}

/// 十六进制颜色，接受省略井号和三位的写法。空文本表示不指定。
pub(super) fn parse_color(value: &str) -> Result<Option<u32>, &'static str> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    let hex = value.strip_prefix('#').unwrap_or(value);
    let error = "Enter a hex color like #3670AC or #369.";
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) || !matches!(hex.len(), 3 | 6) {
        return Err(error);
    }
    let raw = u32::from_str_radix(hex, 16).map_err(|_| error)?;
    Ok(Some(if hex.len() == 3 {
        ((raw & 0xf00) << 8 | (raw & 0x0f0) << 4 | raw & 0xf) * 17
    } else {
        raw
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boosts::Palette;

    #[test]
    fn editing_one_color_leaves_the_other_site_colors_alone() {
        let mut rule = Boost::default();
        Field::Links.apply(&mut rule, "#A3e").expect("short RGB");
        assert_eq!(rule.colors(), [None, None, Some(0xaa33ee)]);
        assert!(!rule.stylesheet().contains("background-color"));
        assert!(Field::Links.apply(&mut rule, "red;}").is_err());
        assert_eq!(Field::Links.value(&rule), "#AA33EE");
        Field::Links.apply(&mut rule, "").expect("clear");
        assert_eq!(rule, Boost::default());
        rule.palette = Palette::Ink;
        let paper = Field::Background.value(&rule);
        Field::Background
            .apply(&mut rule, &paper)
            .expect("unchanged");
        assert_eq!(rule.custom_colors, [None; 3]);
        Field::Font.apply(&mut rule, "思源黑体").expect("font name");
        assert!(
            rule.stylesheet()
                .contains("font-family: \"思源黑体\" !important")
        );
        assert!(Field::Font.apply(&mut rule, "name\nfont").is_err());
    }
}

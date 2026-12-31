//! 网页的字体列表常以未安装的字体开头。CoreText 按名称查找时不会报错，只会换成替补字体，
//! 所以要核对得到的字体，跳过未安装的名字，选中列表里第一个真正可用的字体。

use rune::text::SystemFontFamily;

use super::{RuneFonts, Style};

/// 网页可以列出任意多个名字，只检查靠前的一部分。
const TRIED: usize = 16;

impl RuneFonts {
    pub(super) fn first_installed<'a>(
        &self,
        names: impl Iterator<Item = &'a str>,
    ) -> Option<&'a str> {
        let mut names = names.take(TRIED).peekable();
        let first = names.next()?;
        // 没有其他选择时不必查询。
        if names.peek().is_none() || self.installed(first) {
            return Some(first);
        }
        names.find(|name| self.installed(name)).or(Some(first))
    }

    fn installed(&self, name: &str) -> bool {
        let style = Style {
            family: name.to_ascii_lowercase(),
            weight: 400,
            italic: false,
        };
        // 通用名称由系统接口解析，总有对应的字体。
        let SystemFontFamily::Named(family) = style.at(16.).family else {
            return true;
        };
        if let Some(found) = self.cache().installed.get(family) {
            return *found;
        }
        let found = verve_browser::mac_text::is_installed(family);
        let mut cache = self.cache();
        if cache.installed.len() >= 1024 {
            cache.installed.clear();
        }
        cache.installed.insert(family.to_owned(), found);
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_families_are_skipped_in_favor_of_the_next_installed_one() {
        let fonts = RuneFonts::new().expect("system fonts");
        for (list, chosen) in [
            (vec!["Verve Missing", "Georgia", "Times"], "Georgia"),
            (vec!["Verve Missing", ".SystemUIFont"], ".SystemUIFont"),
            (vec!["Verve Missing", "Helvetica", "Arial"], "Helvetica"),
            (
                vec!["Verve Missing", "Helvetica-Bold", "Arial"],
                "Helvetica-Bold",
            ),
            (vec!["Verve Missing", "serif"], "serif"),
            (vec!["Menlo", "Georgia"], "Menlo"),
            (vec!["Verve Missing", "Also Missing"], "Verve Missing"),
            (vec!["Verve Missing"], "Verve Missing"),
        ] {
            let found = fonts.first_installed(list.iter().copied());
            assert_eq!(found, Some(chosen), "{list:?}");
        }
    }
}

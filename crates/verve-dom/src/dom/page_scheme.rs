//! `<meta name="color-scheme">`：网页在样式表到达之前就声明自己支持的配色。
//! 它相当于根元素上优先级低于作者样式的 `color-scheme`。

use super::{Dom, NodeId};

/// 每个文档根元素从 `<meta>` 得到的配色，没有声明的文档不占条目。
pub(super) type PageSchemes = std::collections::HashMap<NodeId, String>;

/// `normal | [ light | dark | <custom-ident> ]+ && only?`
fn is_color_scheme(value: &str) -> bool {
    let words: Vec<String> = (value.split_ascii_whitespace())
        .map(str::to_ascii_lowercase)
        .collect();
    let schemes = match words.as_slice() {
        [one] if one == "normal" => return true,
        [first, rest @ ..] if first == "only" => rest,
        [rest @ .., last] if last == "only" => rest,
        all => all,
    };
    let reserved = |word: &str| {
        matches!(
            word,
            "normal"
                | "only"
                | "default"
                | "inherit"
                | "initial"
                | "unset"
                | "revert"
                | "revert-layer"
        )
    };
    let is_name = |word: &str| {
        word.starts_with(|c: char| c.is_alphabetic() || matches!(c, '-' | '_'))
            && word
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_'))
    };
    !schemes.is_empty() && schemes.iter().all(|word| is_name(word) && !reserved(word))
}

impl Dom {
    /// `<html>` 元素 `root` 所在文档用 `<meta>` 声明的配色。
    pub(crate) fn page_scheme(&self, root: NodeId) -> Option<&str> {
        self.page_schemes.get(&root).map(String::as_str)
    }

    /// 按尚未处理的变更更新声明。只有结果不同时才标记根元素，向 `<head>` 插入其他标签
    /// 不会让整页重算样式。
    pub(crate) fn sync_page_schemes(&mut self) {
        let mut roots: Vec<NodeId> = (self.changed.iter())
            .filter_map(|&id| match self.html_tag(id)? {
                "head" => self.parent(id),
                "meta" => self.parent(self.parent(id)?),
                _ => None,
            })
            .filter(|&root| self.html_tag(root) == Some("html"))
            .collect();
        roots.sort_unstable();
        roots.dedup();
        for root in roots {
            let declared = self.declared_scheme(root);
            if declared.as_deref() == self.page_scheme(root) {
                continue;
            }
            match declared {
                Some(scheme) => self.page_schemes.insert(root, scheme),
                None => self.page_schemes.remove(&root),
            };
            self.mark(root);
        }
    }

    fn html_tag(&self, id: NodeId) -> Option<&str> {
        self.get(id)
            .filter(|node| node.namespace == super::Namespace::Html)?
            .tag()
    }

    /// 按文档顺序取第一个有效的声明，内容无效的标签会被跳过。
    fn declared_scheme(&self, root: NodeId) -> Option<String> {
        let head = (self.children(root).iter().copied())
            .find(|&child| self.html_tag(child) == Some("head"))?;
        self.children(head).iter().find_map(|&child| {
            if self.html_tag(child) != Some("meta") {
                return None;
            }
            let meta = self.get(child)?;
            let named = |name: &str| name.trim().eq_ignore_ascii_case("color-scheme");
            meta.attr("name").filter(|name| named(name))?;
            let scheme = meta.attr("content")?.trim();
            is_color_scheme(scheme).then(|| scheme.to_ascii_lowercase())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_different_answer_restyles_the_root() {
        let mut dom = Dom::new();
        let (html, head) = (dom.html, dom.head);
        let mut add = |tag: &str, name: &str, content: &str| {
            let meta = dom.create_element(tag);
            dom.set_attr(meta, "name", name);
            dom.set_attr(meta, "content", content);
            dom.append(head, meta);
            dom.sync_page_schemes();
            let restyled = dom.take_changes().nodes.contains(&html);
            (restyled, dom.page_scheme(html).map(str::to_owned))
        };
        let dark = Some("dark".to_owned());
        assert_eq!(add("meta", "description", "dark"), (false, None));
        assert_eq!(add("meta", "color-scheme", "dark normal"), (false, None));
        assert_eq!(add("meta", "color-scheme", "Dark"), (true, dark.clone()));
        assert_eq!(add("meta", "viewport", "width=1"), (false, dark.clone()));
        assert_eq!(add("meta", "color-scheme", "light"), (false, dark));
    }

    #[test]
    fn the_declaration_follows_the_property_grammar() {
        for valid in [
            "normal",
            "light",
            "dark only",
            "only light",
            "light dark sepia",
        ] {
            assert!(is_color_scheme(valid), "{valid}");
        }
        for invalid in [
            "",
            "only",
            "normal dark",
            "light only dark",
            "inherit",
            "1dark",
            "a,b",
        ] {
            assert!(!is_color_scheme(invalid), "{invalid}");
        }
    }
}

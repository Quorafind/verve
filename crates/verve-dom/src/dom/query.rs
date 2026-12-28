//! Fast `querySelector` / `querySelectorAll` execution:
//!
//! 1. Single simple selectors (`#id`, `.class`, `tag`, `*`) bypass full selector parsing and
//!    `MatchMemo` setup, with `#id` using [`Dom::element_by_id`] in O(1).
//! 2. General selectors share a thread-local 64-entry LRU cache of parsed [`SelectorList`]s.
//! 3. Traversal streams element descendants lazily so `querySelector` stops at the first match
//!    without allocating a full-tree `Vec<NodeId>`.

use std::cell::RefCell;
use std::sync::Arc;

use super::{Dom, Node, NodeId, NodeKind};
use crate::css::{SelectorError, SelectorList};

const SELECTOR_CACHE_CAP: usize = 64;

thread_local! {
    static SELECTOR_CACHE: RefCell<Vec<(Box<str>, Arc<SelectorList>)>> =
        const { RefCell::new(Vec::new()) };
}

pub(crate) fn release_selector_cache() {
    SELECTOR_CACHE.take();
}

/// Parses `selector`, reusing a thread-local LRU cache of recently parsed selector lists.
pub(crate) fn parse_selector_cached(selector: &str) -> Result<Arc<SelectorList>, SelectorError> {
    if let Some(hit) = SELECTOR_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        let pos = cache.iter().position(|(key, _)| key.as_ref() == selector)?;
        let entry = if pos + 1 == cache.len() {
            Arc::clone(&cache[pos].1)
        } else {
            let item = cache.remove(pos);
            let value = Arc::clone(&item.1);
            cache.push(item);
            value
        };
        Some(entry)
    }) {
        return Ok(hit);
    }

    let parsed = Arc::new(SelectorList::parse(selector)?);
    SELECTOR_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.is_empty() {
            cache.reserve(SELECTOR_CACHE_CAP);
        } else if cache.len() >= SELECTOR_CACHE_CAP {
            cache.remove(0);
        }
        cache.push((selector.into(), Arc::clone(&parsed)));
    });
    Ok(parsed)
}

/// Simple single-compound or two-class descendant selector shapes that require neither full
/// parsing nor `MatchMemo`.
enum SimpleSelector<'a> {
    Id(&'a str),
    Class(&'a str),
    DescendantClass(&'a str, &'a str),
    Tag(&'a str),
    Universal,
}

/// Strict ASCII subset of a CSS `<ident-token>` without escapes.
fn is_simple_css_ident(s: &str) -> bool {
    let bytes = s.as_bytes();
    let Some(&first) = bytes.first() else {
        return false;
    };
    let valid_start = first.is_ascii_alphabetic()
        || first == b'_'
        || (first == b'-'
            && bytes
                .get(1)
                .is_some_and(|&b| b.is_ascii_alphabetic() || b == b'_' || b == b'-'));
    if !valid_start {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|&b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn classify_simple_selector(selector: &str) -> Option<SimpleSelector<'_>> {
    let trimmed = selector.trim_ascii();
    if trimmed == "*" {
        return Some(SimpleSelector::Universal);
    }
    if let Some(id) = trimmed.strip_prefix('#') {
        return is_simple_css_ident(id).then_some(SimpleSelector::Id(id));
    }
    if let Some(rest) = trimmed.strip_prefix('.') {
        if is_simple_css_ident(rest) {
            return Some(SimpleSelector::Class(rest));
        }
        if let Some(ws) = rest.find(|c: char| c.is_ascii_whitespace()) {
            let anc = &rest[..ws];
            let tail = rest[ws..].trim_ascii_start();
            if is_simple_css_ident(anc)
                && let Some(desc) = tail.strip_prefix('.')
                && is_simple_css_ident(desc)
            {
                return Some(SimpleSelector::DescendantClass(anc, desc));
            }
        }
        return None;
    }
    is_simple_css_ident(trimmed).then_some(SimpleSelector::Tag(trimmed))
}

#[inline]
fn has_ancestor_class(dom: &Dom, id: NodeId, class: &str) -> bool {
    let mut cur = dom.parent(id);
    while let Some(anc) = cur {
        let Some(node) = dom.get(anc) else {
            break;
        };
        if node.is_element() && node.has_class(class) {
            return true;
        }
        cur = node.parent();
    }
    false
}

/// Lazy pre-order DFS iterator yielding element descendants under `root` (`root` excluded).
struct DescendantElements<'a> {
    dom: &'a Dom,
    stack: Vec<NodeId>,
}

impl<'a> DescendantElements<'a> {
    fn new(dom: &'a Dom, root: NodeId) -> Self {
        let children = dom.children(root);
        let mut stack = Vec::with_capacity(children.len().max(16));
        stack.extend(children.iter().rev().copied());
        Self { dom, stack }
    }
}

impl Iterator for DescendantElements<'_> {
    type Item = NodeId;

    #[inline]
    fn next(&mut self) -> Option<NodeId> {
        while let Some(id) = self.stack.pop() {
            let Some(node) = self.dom.get(id) else {
                continue;
            };
            let children = node.children();
            if !children.is_empty() {
                self.stack.extend(children.iter().rev().copied());
            }
            if node.is_element() {
                return Some(id);
            }
        }
        None
    }
}

fn element_matches_tag(node: &Node, wanted: &str) -> bool {
    matches!(&node.kind, NodeKind::Element(tag) if wanted.eq_ignore_ascii_case(tag))
}

impl Dom {
    /// 1-based element index and total element sibling count for `id` among its parent's element
    /// children (CSS Values 5 `sibling-index()` / `sibling-count()`). Returns `(1, 1)` when `id`
    /// has no parent or is not an element child of its parent.
    pub(crate) fn sibling_position(&self, id: NodeId) -> (u32, u32) {
        let Some(parent) = self.parent(id) else {
            return (1, 1);
        };
        let mut index = 0u32;
        let mut count = 0u32;
        for &child in self.children(parent) {
            if self.get(child).is_some_and(|node| node.is_element()) {
                count += 1;
                if child == id {
                    index = count;
                }
            }
        }
        if index == 0 {
            (1, count.max(1))
        } else {
            (index, count)
        }
    }

    /// First element under `root` matching `selector`, returning a parse error for invalid syntax.
    pub(crate) fn query_checked(
        &self,
        root: NodeId,
        selector: &str,
    ) -> Result<Option<NodeId>, SelectorError> {
        if let Some(simple) = classify_simple_selector(selector) {
            return Ok(match simple {
                SimpleSelector::Id(id) => self.element_by_id(root, id),
                SimpleSelector::Class(class) => DescendantElements::new(self, root)
                    .find(|&id| self.get(id).is_some_and(|n| n.has_class(class))),
                SimpleSelector::DescendantClass(anc, desc) => DescendantElements::new(self, root)
                    .find(|&id| {
                        self.get(id).is_some_and(|n| n.has_class(desc))
                            && has_ancestor_class(self, id, anc)
                    }),
                SimpleSelector::Tag(tag) => DescendantElements::new(self, root)
                    .find(|&id| self.get(id).is_some_and(|n| element_matches_tag(n, tag))),
                SimpleSelector::Universal => DescendantElements::new(self, root).next(),
            });
        }
        let parsed = parse_selector_cached(selector)?;
        let scope = self.scope_of(root);
        Ok(parsed
            .select(self, DescendantElements::new(self, root), Some(scope), true)
            .into_iter()
            .next())
    }

    /// All elements under `root` matching `selector`, returning a parse error for invalid syntax.
    pub(crate) fn query_all_checked(
        &self,
        root: NodeId,
        selector: &str,
    ) -> Result<Vec<NodeId>, SelectorError> {
        if let Some(simple) = classify_simple_selector(selector) {
            return Ok(match simple {
                SimpleSelector::Id(id) => self.elements_by_id(root, id),
                SimpleSelector::Class(class) => DescendantElements::new(self, root)
                    .filter(|&id| self.get(id).is_some_and(|n| n.has_class(class)))
                    .collect(),
                SimpleSelector::DescendantClass(anc, desc) => DescendantElements::new(self, root)
                    .filter(|&id| {
                        self.get(id).is_some_and(|n| n.has_class(desc))
                            && has_ancestor_class(self, id, anc)
                    })
                    .collect(),
                SimpleSelector::Tag(tag) => DescendantElements::new(self, root)
                    .filter(|&id| self.get(id).is_some_and(|n| element_matches_tag(n, tag)))
                    .collect(),
                SimpleSelector::Universal => DescendantElements::new(self, root).collect(),
            });
        }
        let parsed = parse_selector_cached(selector)?;
        let scope = self.scope_of(root);
        Ok(parsed.select(
            self,
            DescendantElements::new(self, root),
            Some(scope),
            false,
        ))
    }
}

#[cfg(test)]
mod tests {
    use crate::dom::Dom;

    #[test]
    fn fast_and_general_queries_agree_and_reject_invalid_syntax() {
        let mut dom = Dom::new();
        let wrap = dom.create_element("section");
        let a = dom.create_element("div");
        let b = dom.create_element("SPAN");
        dom.set_attr(a, "id", "hero");
        dom.set_attr(a, "class", "card active");
        dom.set_attr(b, "class", "card");
        dom.append(dom.body, wrap);
        dom.append(wrap, a);
        dom.append(wrap, b);

        assert_eq!(dom.query(dom.document, "#hero"), Some(a));
        assert_eq!(dom.query(dom.document, "  #hero  "), Some(a));
        assert_eq!(dom.query(dom.document, ".card"), Some(a));
        assert_eq!(dom.query_all(dom.document, ".card"), vec![a, b]);
        dom.set_attr(wrap, "class", "outer");
        assert_eq!(dom.query(dom.document, ".outer .card"), Some(a));
        assert_eq!(dom.query_all(dom.document, ".outer .card"), vec![a, b]);
        assert_eq!(dom.query(wrap, ".outer .card"), Some(a));
        assert_eq!(dom.query(dom.document, ".missing .card"), None);
        assert_eq!(dom.query(dom.document, "span"), Some(b));
        assert_eq!(dom.query(dom.document, "SPAN"), Some(b));
        assert_eq!(dom.query(wrap, "*"), Some(a));
        assert_eq!(dom.query_all(wrap, "*"), vec![a, b]);
        assert_eq!(dom.query(dom.document, "section > .card"), Some(a));
        assert_eq!(dom.query_all(dom.document, "section > .card"), vec![a, b]);

        // Invalid syntax must still report a parse error via the full parser.
        assert!(dom.query_checked(dom.document, "#").is_err());
        assert!(dom.query_checked(dom.document, ".").is_err());
        assert!(dom.query_checked(dom.document, "div >").is_err());
        assert!(dom.query_checked(dom.document, "").is_err());
    }
}

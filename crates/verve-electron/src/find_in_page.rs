//! In-page text search for `webContents.findInPage` / `stopFindInPage`.
//!
//! Walks visible text nodes under `document.body` (skipping `<script>`, `<style>`, `<noscript>`,
//! and `<template>`), finds all non-overlapping matches, and tracks the active 1-based ordinal
//! across `findNext` forward/backward requests.

use verve_dom::{Dom, NodeId, NodeKind};

/// Per-renderer find-in-page search state.
#[derive(Default)]
pub(crate) struct FindState {
    query: String,
    match_case: bool,
    matches: Vec<(NodeId, usize, usize)>,
    active: Option<usize>,
}

impl FindState {
    /// Runs a search (or advances to the next/previous match when `find_next` is true) and
    /// returns `(active_match_ordinal, total_matches)` where `active_match_ordinal` is 1-based
    /// (or `0` when no match was found).
    pub(crate) fn search(
        &mut self,
        dom: &Dom,
        text: &str,
        forward: bool,
        find_next: bool,
        match_case: bool,
    ) -> (u32, u32) {
        if text.is_empty() {
            self.clear();
            return (0, 0);
        }
        let same_query = find_next && self.query == text && self.match_case == match_case;
        let matches = collect_matches(dom, text, match_case);
        let total = matches.len();
        if total == 0 {
            self.query = text.to_owned();
            self.match_case = match_case;
            self.matches = matches;
            self.active = None;
            return (0, 0);
        }
        let next = if same_query {
            match self.active {
                Some(current) => {
                    let clamped = current.min(total - 1);
                    if forward {
                        (clamped + 1) % total
                    } else if clamped == 0 {
                        total - 1
                    } else {
                        clamped - 1
                    }
                }
                None if forward => 0,
                None => total - 1,
            }
        } else if forward {
            0
        } else {
            total - 1
        };
        self.query = text.to_owned();
        self.match_case = match_case;
        self.matches = matches;
        self.active = Some(next);
        ((next + 1) as u32, total as u32)
    }

    /// Resets the current find-in-page session (`stopFindInPage`).
    pub(crate) fn clear(&mut self) {
        self.query.clear();
        self.match_case = false;
        self.matches.clear();
        self.active = None;
    }
}

/// Collects all non-overlapping matches of `needle` across visible text nodes in document order.
fn collect_matches(dom: &Dom, needle: &str, match_case: bool) -> Vec<(NodeId, usize, usize)> {
    let mut out = Vec::new();
    let root = if dom.get(dom.body).is_some() {
        dom.body
    } else {
        dom.document
    };
    let folded_needle = (!match_case).then(|| needle.to_lowercase());
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        let Some(node) = dom.get(id) else {
            continue;
        };
        match &node.kind {
            NodeKind::Text(text) => {
                find_in_text(id, text, needle, folded_needle.as_deref(), &mut out);
            }
            NodeKind::Element(tag) => {
                if matches!(
                    &**tag,
                    "script" | "style" | "noscript" | "template" | "head"
                ) {
                    continue;
                }
                stack.extend(node.children().iter().rev());
            }
            NodeKind::Document | NodeKind::Fragment => {
                stack.extend(node.children().iter().rev());
            }
            _ => {}
        }
    }
    out
}

fn find_in_text(
    id: NodeId,
    text: &str,
    needle: &str,
    folded_needle: Option<&str>,
    out: &mut Vec<(NodeId, usize, usize)>,
) {
    if let Some(target) = folded_needle {
        if target.is_empty() {
            return;
        }
        let haystack = text.to_lowercase();
        let mut start = 0;
        while let Some(pos) = haystack[start..].find(target) {
            let begin = start + pos;
            let end = begin + target.len();
            out.push((id, begin, end));
            start = end;
        }
    } else {
        let mut start = 0;
        while let Some(pos) = text[start..].find(needle) {
            let begin = start + pos;
            let end = begin + needle.len();
            out.push((id, begin, end));
            start = end;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc_with(html: &str) -> (verve::Runtime, verve_dom::Document) {
        let mut rt = verve::Runtime::new();
        let doc = verve_dom::install(&mut rt, verve_dom::Options::default()).expect("install dom");
        let code = format!(
            "document.body.innerHTML = {};",
            serde_json::to_string(html).expect("json")
        );
        rt.eval(&code).expect("set html");
        (rt, doc)
    }

    #[test]
    fn finds_matches_in_document_order_skips_scripts_and_wraps_on_find_next() {
        let (_rt, doc) = doc_with(
            "<p>Hello world</p><script>const x = 'hello';</script><div>HELLO again, hello!</div>",
        );
        let dom = doc.dom();
        let mut state = FindState::default();

        // Case-insensitive search finds all 3 visible occurrences (skips <script>).
        assert_eq!(state.search(&dom, "hello", true, false, false), (1, 3));
        assert_eq!(state.search(&dom, "hello", true, true, false), (2, 3));
        assert_eq!(state.search(&dom, "hello", true, true, false), (3, 3));
        // Wraps back to 1.
        assert_eq!(state.search(&dom, "hello", true, true, false), (1, 3));
        // Backward wraps to 3.
        assert_eq!(state.search(&dom, "hello", false, true, false), (3, 3));

        // Case-sensitive search only matches exact casing.
        assert_eq!(state.search(&dom, "HELLO", true, false, true), (1, 1));
        assert_eq!(state.search(&dom, "missing", true, false, false), (0, 0));

        state.clear();
        assert_eq!(state.search(&dom, "hello", false, false, false), (3, 3));
    }
}

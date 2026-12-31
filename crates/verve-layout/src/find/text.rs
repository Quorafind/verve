//! 把每个块的行拼回连续文字，并记住每个字符来自哪个节点。

use std::ops::Range;

use verve_dom::{NodeId, Snapshot};

use super::{MAX_MATCHES, TextMatch, is_drawn};
use crate::inline::query::{self, View};
use crate::inline::{Fragment, TextFragment};
use crate::tree::BoxTree;

/// 图片等行内盒在文字里的占位，查询内容不会包含它，因此匹配不会跨过去。
const BARRIER: char = '\u{fffc}';

/// 规范化后的文字，以及每个字符在规范化文字中的起点和来源。
#[derive(Default)]
struct Folded {
    text: String,
    from: Vec<(u32, NodeId, Range<u32>)>,
}

impl Folded {
    fn push(&mut self, char: char, node: NodeId, range: Range<u32>) {
        self.from.push((self.text.len() as u32, node, range));
        self.text.push(char);
    }

    fn space(&mut self, node: NodeId, range: Range<u32>) {
        if !self.text.ends_with(' ') {
            self.push(' ', node, range);
        }
    }

    /// 大小写、弯引号和不换行空格按用户通常的输入统一，软连字符不参与匹配。
    fn add(&mut self, source: &str, node: NodeId, start: u32, match_case: bool) {
        for (at, char) in source.char_indices() {
            let begin = start + at as u32;
            let range = begin..begin + char.len_utf8() as u32;
            match char {
                '\u{ad}' | '\u{200b}' => {}
                _ if char.is_whitespace() => self.space(node, range),
                '\u{2018}' | '\u{2019}' => self.push('\'', node, range),
                '\u{201c}' | '\u{201d}' => self.push('"', node, range),
                _ if match_case => self.push(char, node, range),
                _ => {
                    for lower in char.to_lowercase() {
                        self.push(lower, node, range.clone());
                    }
                }
            }
        }
    }

    /// 从规范化文字的字节位置取得所在字符的来源。
    fn source(&self, byte: usize) -> (NodeId, Range<u32>) {
        let at = self
            .from
            .partition_point(|(start, ..)| *start as usize <= byte)
            .saturating_sub(1);
        let (_, node, range) = &self.from[at];
        (*node, range.clone())
    }

    fn matches(&self, needle: &str) -> impl Iterator<Item = TextMatch> {
        self.text.match_indices(needle).map(|(at, found)| {
            let (first, from) = self.source(at);
            let (last, to) = self.source(at + found.len() - 1);
            TextMatch {
                start: (first, from.start),
                end: (last, to.end),
            }
        })
    }
}

/// 一行里的一段内容，按文档顺序排列。双向文字的显示顺序和文档顺序不同。
enum Piece<'a> {
    Text(&'a TextFragment),
    Barrier,
}

pub(super) fn collect(
    view: &View,
    tree: &BoxTree,
    query: &str,
    match_case: bool,
) -> Vec<TextMatch> {
    let mut needle = Folded::default();
    needle.add(query, 0, 0, match_case);
    let needle = needle.text;
    if needle.is_empty() {
        return Vec::new();
    }
    let ranks = query::ranks(view);
    let rank = |node: NodeId| ranks.get(&node).copied().unwrap_or(usize::MAX);
    let dom = &view.snapshot.dom;
    // `<br>` 不产生行内内容，却隔开了前后的文字。
    let mut breaks: Vec<usize> = ranks
        .iter()
        .filter(|(node, _)| dom.get(**node).and_then(|n| n.tag()) == Some("br"))
        .map(|(_, rank)| *rank)
        .collect();
    breaks.sort_unstable();

    let mut found: Vec<(usize, TextMatch)> = Vec::new();
    for block in view.blocks {
        if !is_drawn(tree, block.holder) {
            continue;
        }
        let mut pieces: Vec<((usize, u32), Piece)> = Vec::new();
        for fragment in block.layout.lines.iter().flat_map(|line| &line.fragments) {
            match fragment {
                Fragment::Text(text) if !text.generated && !text.is_marker() => {
                    pieces.push(((rank(text.node), text.range.start), Piece::Text(text)));
                }
                Fragment::Text(_) => {}
                Fragment::Atomic { node, .. } => pieces.push(((rank(*node), 0), Piece::Barrier)),
            }
        }
        pieces.sort_by_key(|(at, _)| *at);
        let text = joined(view.snapshot, &pieces, &breaks, match_case);
        found.extend(text.matches(&needle).map(|m| (rank(m.start.0), m)));
    }
    // 浮动和绝对定位的内容不按文档顺序出现在块列表里。
    found.sort_by_key(|(rank, found)| (*rank, found.start.1));
    found.truncate(MAX_MATCHES);
    found.into_iter().map(|(_, found)| found).collect()
}

fn joined(
    snapshot: &Snapshot,
    pieces: &[((usize, u32), Piece)],
    breaks: &[usize],
    match_case: bool,
) -> Folded {
    let mut out = Folded::default();
    let mut before: Option<(usize, NodeId, u32)> = None;
    let mut shown: Option<(NodeId, bool)> = None;
    for ((rank, _), piece) in pieces {
        let Piece::Text(text) = piece else {
            out.push(BARRIER, 0, 0..0);
            before = None;
            continue;
        };
        let node = text.node;
        if shown.is_none_or(|(last, _)| last != node) {
            shown = Some((node, is_visible(snapshot, node)));
        }
        if shown == Some((node, false)) {
            out.push(BARRIER, 0, 0..0);
            before = None;
            continue;
        }
        let Some(source) = snapshot.dom.get(node).and_then(|n| n.data()) else {
            continue;
        };
        let Range { start, end } = text.range;
        // 折行和相邻元素之间的空白不在任何一段里，按原文补回一个空格。
        if let Some((last_rank, last, last_end)) = before {
            let blank = |node: NodeId, source: &str, range: Range<u32>| {
                source
                    .get(range.start as usize..range.end as usize)
                    .is_some_and(|gap| gap.contains(char::is_whitespace))
                    .then_some((node, range))
            };
            let gap = if last == node {
                blank(node, source, last_end..start)
            } else {
                let first_break = breaks.partition_point(|at| *at < last_rank);
                if breaks.get(first_break).is_some_and(|at| at < rank) {
                    Some((node, start..start))
                } else {
                    let tail = snapshot.dom.get(last).and_then(|n| n.data()).unwrap_or("");
                    blank(last, tail, last_end..tail.len() as u32)
                        .or_else(|| blank(node, source, 0..start))
                }
            };
            if let Some((node, range)) = gap {
                out.space(node, range);
            }
        }
        if let Some(piece) = source.get(start as usize..end as usize) {
            out.add(piece, node, start, match_case);
        }
        before = Some((*rank, node, end));
    }
    out
}

fn is_visible(snapshot: &Snapshot, text: NodeId) -> bool {
    snapshot
        .parent_of(text)
        .and_then(|element| snapshot.style(element, "visibility"))
        .is_none_or(|value| value.trim() == "visible")
}

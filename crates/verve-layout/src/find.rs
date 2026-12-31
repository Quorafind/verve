//! 页内查找。在排好的行里匹配，用户看不到的内容没有行，也就不会被找到。

use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, OnceLock};

use verve_dom::{NodeId, Rect, Snapshot};

use crate::engine::LayoutEngine;
use crate::inline::Fragment;
use crate::inline::query::{self, Placement, View};
use crate::tree::BoxTree;

mod text;

/// 最多返回的匹配数。单个字母可能在长文档里出现几十万次，再多的结果也没有查看的意义。
pub const MAX_MATCHES: usize = 9_999;

/// 一处匹配的首尾，各是一个文本节点和其中的字节偏移。匹配可以跨越行内元素。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextMatch {
    pub start: (NodeId, u32),
    pub end: (NodeId, u32),
}

/// 正在显示的结果。
#[derive(Clone, Default)]
pub(crate) struct Found {
    matches: Arc<[TextMatch]>,
    active: Option<usize>,
}

/// 一行里被匹配覆盖的部分，相对所在块的内容原点。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FoundBox {
    pub rect: Rect,
    pub active: bool,
}

/// 文字背后的底色，按所在的盒索引。
#[derive(Default)]
pub(crate) struct Highlights {
    pub selected: HashMap<usize, Vec<Rect>>,
    pub found: HashMap<usize, Vec<FoundBox>>,
}

type Ranks = OnceLock<HashMap<NodeId, usize>>;

impl LayoutEngine {
    /// 按文档顺序列出 `query` 在可见文字中的位置，连续空白视为一个空格。
    /// 应在布局更新之后调用。
    pub fn find_text(&self, query: &str, match_case: bool) -> Vec<TextMatch> {
        self.state.as_ref().map_or_else(Vec::new, |state| {
            text::collect(&self.view(state), &state.tree, query, match_case)
        })
    }

    /// 页面内容的版本。与查找时不同，说明结果可能已经过期。
    pub fn content_revision(&self) -> u64 {
        self.state.as_ref().map_or(0, |state| state.key.0)
    }

    /// 各处匹配第一段文字的位置，视口坐标。文字已不在页面上时为 `None`。
    pub fn match_rects(&self, matches: &[TextMatch]) -> Vec<Option<Rect>> {
        let mut rects = vec![None; matches.len()];
        let Some(state) = self.state.as_ref() else {
            return rects;
        };
        let view = self.view(state);
        each_part(&view, matches, |at, block, _, text, (x0, x1)| {
            rects[at].get_or_insert_with(|| block.letters(&view, text, (x0, x1)));
        });
        rects
    }

    /// 设置要高亮的匹配，返回绘制清单是否需要更新。
    pub fn show_matches(&mut self, matches: Arc<[TextMatch]>, active: Option<usize>) -> bool {
        let same = self.found.active == active && self.found.matches == matches;
        let quiet = self.found.matches.is_empty() && matches.is_empty();
        self.found = Found { matches, active };
        if same || quiet {
            return false;
        }
        match &self.state {
            Some(state) if state.list.is_none() => true,
            _ => self.replace(),
        }
    }

    /// 是否有文字需要衬底色。局部重绘不处理底色，此时须重新生成整份清单。
    pub(crate) fn highlights_text(&self) -> bool {
        self.selection.is_some_and(|(from, to)| from != to) || !self.found.matches.is_empty()
    }

    pub(crate) fn highlights(
        &self,
        snapshot: &Snapshot,
        blocks: &[Placement],
        ranks: &Ranks,
    ) -> Highlights {
        let mut found: HashMap<usize, Vec<FoundBox>> = HashMap::new();
        if !self.found.matches.is_empty() {
            let view = View {
                snapshot,
                measurer: &*self.measurer,
                blocks,
                ranks,
            };
            each_part(
                &view,
                &self.found.matches,
                |at, block, line, _, (x0, x1)| {
                    found.entry(block.holder).or_default().push(FoundBox {
                        rect: Rect::new(x0, line.y, x1 - x0, line.height),
                        active: self.found.active == Some(at),
                    });
                },
            );
        }
        Highlights {
            selected: self.selection_boxes(snapshot, blocks, ranks),
            found,
        }
    }
}

/// 逐一给出每处匹配在各行上的部分。匹配按文档顺序排列且互不重叠，每段文字只需查找一次。
fn each_part(
    view: &View,
    matches: &[TextMatch],
    mut part: impl FnMut(usize, &Placement, Rect, &crate::inline::TextFragment, (f32, f32)),
) {
    let ranks = query::ranks(view);
    // 节点移除后其余匹配仍然有效。保留原下标，跳过已找不到的。
    let spans: Vec<_> = matches
        .iter()
        .enumerate()
        .filter_map(|(at, found)| {
            let start = (*ranks.get(&found.start.0)?, found.start.1);
            let end = (*ranks.get(&found.end.0)?, found.end.1);
            (start < end).then_some((at, start, end))
        })
        .collect();
    if spans.is_empty() {
        return;
    }
    for block in view.blocks {
        for line in &block.layout.lines {
            for fragment in &line.fragments {
                let Fragment::Text(text) = fragment else {
                    continue;
                };
                if text.generated || text.is_marker() {
                    continue;
                }
                let Some(&rank) = ranks.get(&text.node) else {
                    continue;
                };
                let Range { start, end } = text.range;
                let first = spans.partition_point(|(_, _, to)| *to <= (rank, start));
                for (at, from, to) in &spans[first..] {
                    if *from >= (rank, end) {
                        break;
                    }
                    let low = if *from > (rank, start) { from.1 } else { start };
                    let high = if *to < (rank, end) { to.1 } else { end };
                    let x0 = text.x + query::x_at(text, low as usize);
                    let x1 = text.x + query::x_at(text, high as usize);
                    let (x0, x1) = (x0.min(x1), x0.max(x1));
                    if x1 > x0 {
                        part(*at, block, line.rect, text, (x0, x1));
                    }
                }
            }
        }
    }
}

/// 文字所在的盒会不会画出来。
fn is_drawn(tree: &BoxTree, holder: usize) -> bool {
    let node = &tree.boxes[holder];
    let owner = if node.anonymous {
        node.parent().unwrap_or(holder)
    } else {
        holder
    };
    !tree.boxes[owner].props.hides_content()
}

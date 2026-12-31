//! 可编辑区域里光标的上下移动和行首、行尾。行的位置来自排版结果，自动换行也算一行。

use verve_dom::{LineStep, NodeId, Rect, utf8_offset_to_utf16, utf16_offset_to_utf8};

use super::query::{View, nearest_fragment, nearest_stop, node_text, text_position, x_at};

use super::{Fragment, LineBox, TextFragment};

type Boundary = (NodeId, usize);

/// 可编辑区域里能放下光标的一行。
struct Row<'a> {
    line: &'a LineBox,
    /// 在视口中的位置。
    rect: Rect,
    left: f32,
    /// 没有文字的空行，光标位于这个边界。
    empty: Option<Boundary>,
}

impl Row<'_> {
    fn middle(&self) -> f32 {
        self.rect.y + self.rect.height * 0.5
    }

    fn texts(&self) -> impl Iterator<Item = &TextFragment> {
        texts(self.line)
    }

    /// 与横坐标 `x` 的水平距离，用于在并排的单元格或分栏之间选择。
    fn away_from(&self, x: f32) -> f32 {
        let gap = |from: f32, to: f32| (from - x).max(x - to).max(0.);
        self.texts()
            .map(|text| gap(self.left + text.x, self.left + text.x + text.width))
            .reduce(f32::min)
            .unwrap_or_else(|| gap(self.rect.x, self.rect.x + self.rect.width))
    }
}

fn texts(line: &LineBox) -> impl Iterator<Item = &TextFragment> {
    line.fragments.iter().filter_map(|fragment| match fragment {
        Fragment::Text(text) if !text.generated => Some(text),
        _ => None,
    })
}

/// 从 `from` 出发移动一步。返回目标位置和使用的横坐标，朝该方向没有更多行时位置为 `None`。
/// 整体为 `None` 表示排版无法回答，例如竖排文字。
pub(crate) fn line_step(
    view: &View,
    node_of: &dyn Fn(usize) -> NodeId,
    host: NodeId,
    from: Boundary,
    step: LineStep,
    x: Option<f32>,
) -> Option<(Option<Boundary>, f32)> {
    let rows = rows(view, node_of, host)?;
    let (at, caret) = locate(view, &rows, from)?;
    let x = x.unwrap_or(caret);
    let here = &rows[at];
    let middle = here.middle();
    let next = match step {
        LineStep::Start | LineStep::End => Some(at),
        LineStep::Up => nearest(&rows, x, |row| row.middle() < here.rect.y, middle),
        LineStep::Down => {
            let below = here.rect.y + here.rect.height;
            nearest(&rows, x, |row| row.middle() > below, middle)
        }
    };
    let Some(next) = next else {
        return Some((None, x));
    };
    let row = &rows[next];
    if let Some(boundary) = row.empty {
        return Some((Some(boundary), x));
    }
    let to = match step {
        LineStep::Start => {
            let first = row.texts().min_by(|a, b| a.x.total_cmp(&b.x))?;
            (first.node, first.range.start)
        }
        LineStep::End => {
            let last = row
                .texts()
                .max_by(|a, b| (a.x + a.width).total_cmp(&(b.x + b.width)))?;
            (last.node, last.range.end)
        }
        LineStep::Up | LineStep::Down => {
            let text = nearest_fragment(row.line, x - row.left)?;
            (text.node, nearest_stop(text, x - row.left)?)
        }
    };
    let source = node_text(view.snapshot, to.0)?;
    let mut byte = to.1 as usize;
    let wraps = |byte: usize| {
        let place = (to.0, utf8_offset_to_utf16(source, byte));
        locate(view, &rows, place).is_some_and(|(row, _)| row > next)
    };
    if step != LineStep::Start && wraps(byte) {
        // 自动换行处的位置属于下一行，退到行末的空格之前。
        let last = source.get(..byte).and_then(|head| head.chars().next_back());
        if let Some(last) = last.filter(|last| last.is_whitespace() || step != LineStep::End) {
            byte -= last.len_utf8();
        }
    }
    Some((Some((to.0, utf8_offset_to_utf16(source, byte))), x))
}

/// 满足 `on_side` 的行中，竖直方向最近的一排里离 `x` 最近的一行。
fn nearest(rows: &[Row], x: f32, on_side: impl Fn(&Row) -> bool, middle: f32) -> Option<usize> {
    let gap = |row: &Row| (row.middle() - middle).abs();
    let side: Vec<usize> = (0..rows.len()).filter(|&at| on_side(&rows[at])).collect();
    let closest = side.iter().map(|&at| gap(&rows[at])).reduce(f32::min)?;
    side.into_iter()
        .filter(|&at| gap(&rows[at]) < closest + rows[at].rect.height * 0.5)
        .min_by(|&a, &b| rows[a].away_from(x).total_cmp(&rows[b].away_from(x)))
}

/// `host` 内所有能放下光标的行。
fn rows<'a>(
    view: &View<'a>,
    node_of: &dyn Fn(usize) -> NodeId,
    host: NodeId,
) -> Option<Vec<Row<'a>>> {
    let dom = &view.snapshot.dom;
    let mut rows = Vec::new();
    for block in view.blocks {
        let holder = node_of(block.holder);
        if holder != host && !dom.contains(host, holder) {
            continue;
        }
        if block.axes.mode.is_vertical() {
            return None;
        }
        let mut breaks = dom.empty_lines(holder).into_iter();
        // 上一处文字结束的位置，保留换行的文本靠它确定空行。
        let mut end: Option<(NodeId, usize)> = None;
        for line in &block.layout.lines {
            let last = texts(line).max_by_key(|text| text.range.end);
            let empty = if let Some(text) = last {
                end = Some((text.node, text.range.end as usize));
                None
            } else if line.fragments.is_empty() {
                let kept = end.and_then(|(node, at)| {
                    let source = node_text(view.snapshot, node)?;
                    source
                        .get(at..)?
                        .starts_with('\n')
                        .then_some((node, at + 1))
                });
                end = kept.or(end);
                let boundary = match kept {
                    Some((node, at)) => {
                        let source = node_text(view.snapshot, node)?;
                        Some((node, utf8_offset_to_utf16(source, at)))
                    }
                    None => breaks.next().and_then(|br| dom.before_node(br)),
                };
                if boundary.is_none() {
                    continue;
                }
                boundary
            } else {
                continue;
            };
            rows.push(Row {
                line,
                rect: Rect::new(
                    line.rect.x + block.origin[0],
                    line.rect.y + block.origin[1],
                    line.rect.width,
                    line.rect.height,
                ),
                left: block.origin[0],
                empty,
            });
        }
    }
    Some(rows)
}

/// 光标所在的行和横坐标。与绘制光标的规则相同：先取包含它的文字，再取在它这里结束的最后一处。
fn locate(view: &View, rows: &[Row], from: Boundary) -> Option<(usize, f32)> {
    let empty = |from: Boundary| {
        rows.iter()
            .position(|row| row.empty == Some(from))
            .map(|at| (at, rows[at].rect.x))
    };
    if let Some(found) = empty(from) {
        return Some(found);
    }
    let (node, offset) = text_position(view.snapshot, from, true)
        .or_else(|| text_position(view.snapshot, from, false))?;
    let byte = utf16_offset_to_utf8(node_text(view.snapshot, node)?, offset) as u32;
    let mut ended = None;
    for (at, row) in rows.iter().enumerate() {
        for text in row.texts().filter(|text| text.node == node) {
            let place = (at, row.left + text.x + x_at(text, byte as usize));
            if text.range.contains(&byte) {
                return Some(place);
            }
            if text.range.end == byte {
                ended = Some(place);
            }
        }
    }
    ended
}

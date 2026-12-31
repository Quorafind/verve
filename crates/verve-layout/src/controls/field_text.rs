//! 文本框里的文字与光标：点中了哪个字符、光标和选区画在哪里、一行的上下左右是什么。

use verve_dom::{LineStep, NodeId, Rect, Snapshot};

use super::{BULLET, Sort, font_size, line_height, sort_of};
use crate::inline::query::x_at;
use crate::inline::{Fragment, InlineLayout, LineBox, TextFragment};
use crate::measure::TextMeasurer;

/// The boxes of the selected text of the field `node`, from the left and top of its content: one
/// to a line and piece, as high as the line. Empty unless the field has the focus.
pub(crate) fn field_selection(
    snapshot: &Snapshot,
    measurer: &dyn TextMeasurer,
    node: NodeId,
    lines: &InlineLayout,
) -> Vec<Rect> {
    let dom = &snapshot.dom;
    let Some(draft) = dom.get(node).and_then(|found| found.draft()) else {
        return Vec::new();
    };
    let selection = draft.selection();
    if dom.focused != Some(node) || selection.is_empty() {
        return Vec::new();
    }
    Field::of(snapshot, measurer, node, Some(lines), draft.text())
        .span(selection.start, selection.end)
}

/// The bytes of the value of the field `node` that the point `(x, y)` (from the left and top of
/// its content, scroll included) is nearest to and over.
pub(crate) fn field_hit(
    snapshot: &Snapshot,
    measurer: &dyn TextMeasurer,
    node: NodeId,
    lines: &InlineLayout,
    (x, y): (f32, f32),
) -> Option<(usize, usize)> {
    let draft = snapshot.dom.get(node)?.draft()?;
    Some(Field::of(snapshot, measurer, node, Some(lines), draft.text()).hit(x, y))
}

/// Where the caret of the focused field `node` stands, from the left and top of its content: a
/// zero-width box. A selection has the caret at its moving end.
pub(crate) fn caret_spot(
    snapshot: &Snapshot,
    measurer: &dyn TextMeasurer,
    node: NodeId,
    lines: Option<&InlineLayout>,
) -> Option<Rect> {
    let dom = &snapshot.dom;
    let draft = dom.get(node)?.draft()?;
    if dom.focused != Some(node) {
        return None;
    }
    let spot = Field::of(snapshot, measurer, node, lines, draft.text()).caret(draft.caret());
    Some(Rect::new(spot.x, spot.top, 0., spot.height))
}

/// 从 `byte` 移动到所在视觉行的行首、行尾或相邻行，返回目标字节和使用的横坐标。
/// 没有相邻行时字节为 `None`。
pub(crate) fn field_line_step(
    snapshot: &Snapshot,
    measurer: &dyn TextMeasurer,
    node: NodeId,
    lines: &InlineLayout,
    byte: usize,
    step: LineStep,
    x: Option<f32>,
) -> Option<(Option<usize>, f32)> {
    let draft = snapshot.dom.get(node)?.draft()?;
    let field = Field::of(snapshot, measurer, node, Some(lines), draft.text());
    let x = x.unwrap_or_else(|| field.caret(byte).x);
    Some((field.step(byte, step, x), x))
}

/// The text a field shows, laid out, and how the bytes of its value map to that text.
pub(super) struct Field<'a> {
    lines: Option<&'a InlineLayout>,
    owner: NodeId,
    /// What is shown: the value, or a bullet for each character of a password.
    shown: String,
    password: bool,
    /// Whether it is an `<input>`: one row, wherever a point is vertically.
    single: bool,
    value: &'a str,
    /// The height of a line when there is none yet.
    fallback: f32,
}

/// Where a caret stands, from the top left of the field's content.
pub(super) struct Spot {
    pub(super) x: f32,
    pub(super) top: f32,
    pub(super) height: f32,
}

impl<'a> Field<'a> {
    pub(super) fn of(
        snapshot: &Snapshot,
        measurer: &dyn TextMeasurer,
        node: NodeId,
        lines: Option<&'a InlineLayout>,
        value: &'a str,
    ) -> Self {
        let password = matches!(sort_of(snapshot, node), Some(Sort::Text { password: true }));
        let single = matches!(sort_of(snapshot, node), Some(Sort::Text { .. }));
        let shown = if password {
            BULLET.to_string().repeat(value.chars().count())
        } else {
            value.to_owned()
        };
        Self {
            lines,
            owner: node,
            shown,
            password,
            single,
            value,
            fallback: line_height(snapshot, measurer, node, font_size(snapshot, node)),
        }
    }

    /// The byte of the shown text that byte `byte` of the value stands for: a character of a
    /// password is one bullet of three bytes.
    fn shown_byte(&self, byte: usize) -> usize {
        if self.password {
            self.value
                .get(..byte)
                .map_or(0, |head| head.chars().count() * BULLET.len_utf8())
        } else {
            byte
        }
    }

    /// The text of the field on each line: the line and the piece of its text.
    fn pieces(&self) -> impl Iterator<Item = (usize, &'a LineBox, &'a TextFragment)> + use<'a, '_> {
        let owner = self.owner;
        // An empty field lays out its placeholder as generated text; those stops belong to the
        // placeholder, not to the value.
        (!self.shown.is_empty())
            .then_some(self.lines)
            .flatten()
            .into_iter()
            .flat_map(|layout| layout.lines.iter().enumerate())
            .flat_map(move |(at, line)| {
                line.fragments
                    .iter()
                    .filter_map(move |fragment| match fragment {
                        // The ellipsis of `text-overflow` is generated text of the field too;
                        // skip synthesized markers that do not map to value characters.
                        Fragment::Text(text)
                            if text.generated && text.node == owner && !text.is_marker() =>
                        {
                            Some((at, line, text))
                        }
                        _ => None,
                    })
            })
    }

    /// The caret before byte `byte` of the value.
    pub(super) fn caret(&self, byte: usize) -> Spot {
        let at = self.shown_byte(byte);
        let lines = self.lines.map_or(&[][..], |layout| &layout.lines[..]);
        // The last piece that ends at or before the caret, with the line it is on.
        let mut before: Option<(usize, usize, Spot)> = None;
        for (index, line, piece) in self.pieces() {
            let (Some(first), Some(last)) = (piece.first_stop(), piece.last_stop()) else {
                continue;
            };
            let (first, last) = (first.byte as usize, last.byte as usize);
            let spot_at = |at: usize| Spot {
                x: piece.x + x_at(piece, at),
                top: line.rect.y,
                height: line.rect.height,
            };
            if (first..last).contains(&at) {
                return spot_at(at);
            }
            if last <= at {
                before = Some((index, last, spot_at(last)));
            }
        }
        let (index, end, spot) = before.unwrap_or_else(|| {
            let first = lines.first();
            let spot = Spot {
                x: 0.,
                top: first.map_or(0., |line| line.rect.y),
                height: first.map_or(self.fallback, |line| line.rect.height),
            };
            (0, 0, spot)
        });
        // Each line break between the piece and the caret moves it a line down: to an empty
        // line, or to the one a trailing break leaves under the last.
        let breaks = self
            .shown
            .get(end..at)
            .map_or(0, |between| between.matches('\n').count());
        if breaks == 0 {
            return spot;
        }
        match lines.get(index + breaks) {
            Some(line) => Spot {
                x: 0.,
                top: line.rect.y,
                height: line.rect.height,
            },
            None => {
                let (top, height) = lines
                    .last()
                    .map_or((spot.top, spot.height), |l| (l.rect.y, l.rect.height));
                let past = (index + breaks + 1).saturating_sub(lines.len().max(1));
                Spot {
                    x: 0.,
                    top: top + height * past as f32,
                    height,
                }
            }
        }
    }

    /// The value byte nearest the point `(x, y)` (from the content's origin) and the value byte
    /// of the character the point is over, which a double click selects the word of. A point
    /// above the first line is on it and a point beyond the end of a line is at its end. A
    /// single-line field has one row, whatever `y` is; a text area takes a `y` below its last line
    /// as that line, and goes by `x` (Electron 39.8.10, `p32c-review/fld-out.json`), but a point
    /// under the empty line a trailing break leaves is at the end of the text.
    fn hit(&self, x: f32, y: f32) -> (usize, usize) {
        if self.value.is_empty() {
            return (0, 0);
        }
        let lines = self.lines.map_or(&[][..], |layout| &layout.lines[..]);
        let end = self.value.len();
        let row = if self.single {
            0
        } else {
            match lines
                .iter()
                .position(|line| y < line.rect.y + line.rect.height)
            {
                Some(row) => row,
                None if self.shown.ends_with('\n') => return (end, self.under_end()),
                None => lines.len().saturating_sub(1),
            }
        };
        let pieces: Vec<_> = self.pieces().collect();
        let on_row = pieces.iter().filter(|(at, ..)| *at == row);
        let near = on_row.min_by(|a, b| {
            let gap = |piece: &TextFragment| (piece.x - x).max(x - piece.x - piece.width).max(0.);
            gap(a.2).total_cmp(&gap(b.2))
        });
        let Some(&(_, _, piece)) = near else {
            let behind = pieces.iter().rev().find(|(at, ..)| *at < row);
            let from = behind.map_or((0, row), |(at, _, p)| {
                (p.last_stop().map_or(0, |s| s.byte as usize), row - at)
            });
            let spot = self.after_breaks(from.0, from.1);
            return (self.value_byte(spot), self.value_byte(spot));
        };
        let local = x - piece.x;
        let nearest = (piece.stops())
            .min_by(|a, b| (a.x - local).abs().total_cmp(&(b.x - local).abs()))
            .map_or(0, |stop| stop.byte as usize);
        let last = piece.last_stop().map_or(0, |stop| stop.byte as usize);
        // A line that ends in a break: its end is before the break, not after it.
        let nearest = if nearest == last
            && last > 0
            && self
                .shown
                .get(..last)
                .is_some_and(|head| head.ends_with('\n'))
        {
            last - 1
        } else {
            nearest
        };
        let before = piece.stops().rev().find(|stop| stop.x <= local);
        let mut under = before.map_or(0, |stop| stop.byte as usize);
        if under >= last {
            under = if self
                .shown
                .get(last..)
                .is_some_and(|tail| tail.starts_with('\n'))
            {
                last
            } else {
                piece.stops().rev().nth(1).map_or(0, |s| s.byte as usize)
            };
        }
        (self.value_byte(nearest), self.value_byte(under))
    }

    /// The character at the end of the text: the last one.
    fn under_end(&self) -> usize {
        self.value
            .char_indices()
            .next_back()
            .map_or(0, |(at, _)| at)
    }

    /// The byte after the `count`th line break at or after `from` of the shown text: where an
    /// empty line is.
    fn after_breaks(&self, from: usize, count: usize) -> usize {
        if count == 0 {
            return from;
        }
        let tail = self.shown.get(from..).unwrap_or("");
        let mut seen = 0;
        for (at, character) in tail.char_indices() {
            if character == '\n' {
                seen += 1;
                if seen == count {
                    return from + at + 1;
                }
            }
        }
        self.shown.len()
    }

    /// The byte of the value that byte `byte` of the shown text stands for.
    fn value_byte(&self, byte: usize) -> usize {
        if self.password {
            self.value
                .char_indices()
                .nth(byte / BULLET.len_utf8())
                .map_or(self.value.len(), |(at, _)| at)
        } else {
            let mut clamped = byte.min(self.value.len());
            while clamped > 0 && !self.value.is_char_boundary(clamped) {
                clamped -= 1;
            }
            clamped
        }
    }

    /// The boxes of the text from byte `from` to `to` of the value, from the content's origin.
    pub(super) fn span(&self, from: usize, to: usize) -> Vec<Rect> {
        let (from, to) = (self.shown_byte(from), self.shown_byte(to));
        self.pieces()
            .filter_map(|(_, line, piece)| {
                let (first, last) = (piece.first_stop()?, piece.last_stop()?);
                let (low, high) = (from.max(first.byte as usize), to.min(last.byte as usize));
                (high > low).then(|| {
                    let (x0, x1) = (piece.x + x_at(piece, low), piece.x + x_at(piece, high));
                    Rect::new(x0, line.rect.y, (x1 - x0).max(0.), line.rect.height)
                })
            })
            .collect()
    }

    /// 从 `byte` 所在的视觉行出发，`x` 是上下移动时要保持的横坐标。
    fn step(&self, byte: usize, step: LineStep, x: f32) -> Option<usize> {
        const FAR: f32 = 1e7;
        let lines = self.lines.map_or(&[][..], |layout| &layout.lines[..]);
        let middle = |line: &LineBox| line.rect.y + line.rect.height * 0.5;
        let spot = self.caret(byte);
        let here = spot.top + spot.height * 0.5;
        match step {
            LineStep::Start => Some(self.hit(-FAR, here).0),
            LineStep::End => Some(self.before_wrap(self.hit(FAR, here).0, spot.top, false)),
            LineStep::Up => lines
                .iter()
                .rev()
                .find(|line| middle(line) < spot.top)
                .map(|line| self.before_wrap(self.hit(x, middle(line)).0, line.rect.y, true)),
            LineStep::Down => {
                let below = spot.top + spot.height;
                lines
                    .iter()
                    .find(|line| middle(line) > below)
                    .map(|line| self.before_wrap(self.hit(x, middle(line)).0, line.rect.y, true))
                    // 末尾的换行之后还有一行，但排版没有为它生成行框。
                    .or_else(|| {
                        let end = self.value.len();
                        (byte < end && self.value.ends_with('\n')).then_some(end)
                    })
            }
        }
    }

    /// 自动换行处的字节属于下一行。要停在 `top` 这一行时退到行末的空格之前，没有空格时，
    /// `inside` 决定是否退到最后一个字符之前。
    fn before_wrap(&self, at: usize, top: f32, inside: bool) -> usize {
        if self.caret(at).top <= top + 0.5 {
            return at;
        }
        let last = self
            .value
            .get(..at)
            .and_then(|head| head.chars().next_back());
        match last {
            Some(last) if inside || last.is_whitespace() => at - last.len_utf8(),
            _ => at,
        }
    }
}

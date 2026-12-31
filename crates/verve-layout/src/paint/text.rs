//! The inline content of a block, as paint items: the backgrounds and borders of inline elements,
//! the selection, the glyphs of each piece of text and the lines drawn through them.
//!
//! Everything is placed from the block's content origin, in the space of the frames the block's
//! content is in (which, for a block that scrolls, includes its own frame).

use verve_dom::css::{PseudoElement, color_with};
use verve_dom::{NodeId, Rect, Snapshot};

use super::{Effect, Painter};
use crate::controls::{self, ControlKind, ControlLook, shifted};
use crate::display_list::{
    Border, BoxItem, ControlItem, DecorationKind, GlyphOrientation, PaintItem, Rgba,
};
use crate::find::Highlights;
use crate::inline::{Fragment, LineAxes, LineBox, SpanBox, SpanPaint, TextFragment};
use crate::measure::{Glyphs, TextMeasurer};
use crate::paint_style::Outline;
use crate::place::{Around, clips_in_frame, padding_box};

/// A collapsed caret painted inside a focused `contenteditable` editing host.
#[derive(Copy, Clone, Debug, PartialEq)]
pub(crate) struct EditableCaret {
    /// Box holding the line (or empty block) where the caret sits.
    pub box_index: usize,
    /// Focused node that owns the caret (matches `DisplayList::caret_of`).
    pub node: NodeId,
    /// Zero-width caret rectangle relative to `box_index`'s content origin.
    pub rect: Rect,
    /// Resolved `caret-color` (or text `color`).
    pub color: Rgba,
}

/// What painting text needs besides the boxes.
pub(crate) struct Text<'a> {
    pub measurer: &'a dyn TextMeasurer,
    /// The document being painted, which the form controls are read from.
    pub snapshot: &'a verve_dom::Snapshot,
    /// 选区和页内查找覆盖的部分，按盒索引，相对块的内容原点。
    pub selection: &'a Highlights,
    /// The collapsed caret of a focused `contenteditable` host, if one is visible.
    pub caret: Option<EditableCaret>,
}

/// What a selection is drawn in: Chromium's highlight blue, half see-through so the text shows.
pub(crate) const SELECTION: Rgba = [0.2, 0.565, 1., 0.45];
/// 页内查找的底色，依次为普通匹配和当前匹配。文字一律画成黑色，深色页面上也能看清。
pub(crate) const FOUND: Rgba = [1., 0.918, 0.2, 1.];
pub(crate) const FOUND_ACTIVE: Rgba = [1., 0.588, 0.196, 1.];
const FOUND_TEXT: Rgba = [0., 0., 0., 1.];

/// 一行里换了颜色的文字，起止位置沿行的方向。
type Tint = (f32, f32, Rgba);

impl Painter<'_> {
    /// The items for the inline content of box `index`, if it holds any.
    pub(super) fn inline_content(&mut self, index: usize) {
        let tree = self.tree;
        let Some(layout) = tree.inline[index].as_deref() else {
            self.editable_caret(index, None);
            return;
        };
        let node = &tree.boxes[index];
        let owner = if node.anonymous {
            node.parent().unwrap_or(index)
        } else {
            index
        };
        if !tree.boxes[owner].props.input.visible || tree.boxes[owner].props.hides_content() {
            return;
        }
        let use_cached = self.fill_content_around(index);
        let paint = self.placed.paint_rect[index];
        let [top, _, _, left] = self.laid.around_lines(index);
        let origin = [paint.x + left, paint.y + top];
        let axes = crate::layout::line_axes(tree, self.laid, index);
        let mut wanted = std::mem::take(&mut self.wanted_buf);
        self.fill_wanted_from_current(use_cached, &mut wanted);
        let own = controls::draws_itself(self.text.snapshot, tree.boxes[owner].node).then(|| {
            controls::field_selection(
                self.text.snapshot,
                self.text.measurer,
                tree.boxes[owner].node,
                layout,
            )
        });
        let selected = own
            .as_ref()
            .or_else(|| self.text.selection.selected.get(&index))
            .map_or(&[][..], Vec::as_slice);
        let found = self
            .text
            .selection
            .found
            .get(&index)
            .map_or(&[][..], Vec::as_slice);
        let mut text_clip = self.text_clip_item(owner);
        let mut opened = false;
        let mut pushed_text_clip = false;
        let around_slice = if use_cached {
            self.cached_parent_around.as_slice()
        } else {
            self.around_buf.as_slice()
        };
        let clipped = clips_in_frame(around_slice).next().is_some();
        for line in &layout.lines {
            let around_slice = if use_cached {
                self.cached_parent_around.as_slice()
            } else {
                self.around_buf.as_slice()
            };
            if clipped && !reaches(line, origin, &axes, around_slice) {
                continue;
            }
            if !opened {
                self.enter(&wanted);
                opened = true;
                if let Some(item) = text_clip.take() {
                    self.items.push(item);
                    pushed_text_clip = true;
                }
            }
            self.paint_inline_line(line, origin, &axes, tree.boxes[owner].node, selected, found);
        }
        if pushed_text_clip {
            self.items.push(PaintItem::PopTextClip);
        }
        // 普通文本已在查询选区时排除表单控件。匿名盒与选区所属盒不同，需独立判断。
        if own.is_some() || owner != index {
            self.text_field(index, &wanted);
        }
        self.editable_caret(index, Some(&wanted));
        self.wanted_buf = wanted;
    }

    fn text_clip_item(&mut self, owner: usize) -> Option<PaintItem> {
        let owner_paint = &self.tree.boxes[owner].props.paint;
        if owner_paint.clip_text {
            let owner_rect = self.placed.paint_rect[owner];
            let fills = owner_paint.fills(
                [owner_rect.width, owner_rect.height],
                self.laid.padding[owner],
                self.tree.viewport,
                &mut self.rasters,
            );
            (!fills.is_empty()).then_some(PaintItem::PushTextClip {
                bounds: owner_rect,
                fills,
            })
        } else {
            None
        }
    }

    fn paint_inline_line(
        &mut self,
        line: &LineBox,
        origin: [f32; 2],
        axes: &LineAxes,
        owner_node: NodeId,
        selected: &[Rect],
        found: &[crate::find::FoundBox],
    ) {
        for span in &line.spans {
            if let Some(paint) = &span.paint
                && let Some(item) = span_box(span, paint, origin, axes)
            {
                self.items.push(item);
            }
        }
        let on_line = |part: &Rect| {
            part.y >= line.rect.y - 0.01 && part.y < line.rect.y + line.rect.height - 0.01
        };
        let line_parts: Vec<Rect> = selected
            .iter()
            .filter(|part| on_line(part))
            .copied()
            .collect();
        for part in &line_parts {
            let target = line
                .fragments
                .iter()
                .find_map(|f| match f {
                    Fragment::Text(t)
                        if t.x + t.width > part.x + 0.01 && t.x < part.x + part.width - 0.01 =>
                    {
                        Some(selection_host(self.text.snapshot, t.node, owner_node))
                    }
                    _ => None,
                })
                .unwrap_or(owner_node);
            let (sel_bg, _) = selection_colors(self.text.snapshot, target);
            self.selection(
                shifted(axes.on_page(*part), origin),
                sel_bg.unwrap_or(SELECTION),
            );
        }
        let mut found_tints: Vec<Tint> = Vec::new();
        for part in found.iter().filter(|p| on_line(&p.rect)) {
            let color = if part.active { FOUND_ACTIVE } else { FOUND };
            self.selection(
                whole_pixels(shifted(axes.on_page(part.rect), origin)),
                color,
            );
            let Rect { x, width, .. } = part.rect;
            found_tints.push((x, x + width, FOUND_TEXT));
        }
        for fragment in &line.fragments {
            if let Fragment::Text(text) = fragment {
                let tints = self.tints(text, &line_parts, &found_tints, owner_node);
                let orientation = glyph_orientation(axes.mode, text.sideways);
                self.glyphs_in_line(text, origin, axes, orientation, line, &tints);
            }
        }
        for span in &line.spans {
            if let Some(paint) = &span.paint
                && let Some(outline) = &paint.outline
            {
                self.items
                    .push(span_outline(span, paint, outline, origin, axes));
            }
        }
    }

    /// Emits a native blinking caret item for a focused `contenteditable` host when its collapsed
    /// selection falls inside box `index`.
    fn editable_caret(&mut self, index: usize, wanted: Option<&[Effect]>) {
        let Some(caret) = self.text.caret else {
            return;
        };
        if caret.box_index != index {
            return;
        }
        let tree = self.tree;
        let node = &tree.boxes[index];
        let owner = if node.anonymous {
            node.parent().unwrap_or(index)
        } else {
            index
        };
        if !tree.boxes[owner].props.input.visible || tree.boxes[owner].props.hides_content() {
            return;
        }
        let paint = self.placed.paint_rect[index];
        let [top, _, _, left] = self.laid.around_lines(index);
        let origin = [paint.x + left, paint.y + top];
        let rect = shifted(caret.rect, origin);
        if let Some(wanted) = wanted {
            self.enter(wanted);
        } else {
            let around = self.content_around(index);
            let owned = self.wanted(&around);
            self.enter(&owned);
        }
        self.items.push(PaintItem::Control(Box::new(ControlItem {
            node: caret.node,
            bounds: rect,
            kind: ControlKind::TextField {
                caret: Some(rect),
                marked: Vec::new(),
                multiline: true,
                focused: true,
            },
            look: ControlLook {
                accent: [0.; 4],
                color: caret.color,
                caret: caret.color,
                disabled: false,
                dark: crate::paint_style::is_dark_color_scheme(self.text.snapshot, caret.node),
            },
        })));
    }

    /// Populates either `cached_parent_around` (returns `true`) or `around_buf` (returns `false`)
    /// with what the content of box `index` is painted inside.
    fn fill_content_around(&mut self, index: usize) -> bool {
        let use_cached = self.fill_around_of(index);
        let tree = self.tree;
        let node = &tree.boxes[index];
        if node.anonymous {
            return use_cached;
        }
        let extra_scroll = Some(index) == tree.html && self.placed.is_frame(index);
        let extra_clip = Some(index) != tree.html && node.props.clips();
        if !extra_scroll && !extra_clip {
            return use_cached;
        }
        if use_cached {
            self.around_buf.clear();
            self.around_buf
                .extend_from_slice(&self.cached_parent_around);
        }
        if extra_scroll {
            self.around_buf.push(Around::Scroll(node.node));
        } else if extra_clip {
            let (inner, radii) = padding_box(tree, self.laid, self.placed.paint_rect[index], index);
            self.around_buf.push(Around::Clip(inner, radii));
            if self.placed.is_frame(index) {
                self.around_buf.push(Around::Scroll(node.node));
            }
        }
        false
    }

    fn fill_wanted_from_current(&self, use_cached: bool, wanted: &mut Vec<Effect>) {
        wanted.clear();
        wanted.extend(self.groups.iter().cloned());
        let src = if use_cached {
            self.cached_parent_around.as_slice()
        } else {
            self.around_buf.as_slice()
        };
        wanted.extend(src.iter().map(|entry| match entry {
            Around::Clip(rect, radii) => Effect::Clip(*rect, *radii),
            Around::Scroll(node) => Effect::Scroll(*node),
            Around::Sticky(spec) => Effect::Sticky(spec.clone()),
        }));
    }

    /// What the content of box `index` is painted inside: what the box itself is, and its own
    /// clip and scroll frame when it has them.
    pub(super) fn content_around(&self, index: usize) -> Vec<Around> {
        let tree = self.tree;
        let node = &tree.boxes[index];
        let mut around = crate::place::around(tree, self.laid, self.placed, index);
        if node.anonymous {
            return around;
        }
        if Some(index) == tree.html {
            if self.placed.is_frame(index) {
                around.push(Around::Scroll(node.node));
            }
        } else if node.props.clips() {
            let (inner, radii) = padding_box(tree, self.laid, self.placed.paint_rect[index], index);
            around.push(Around::Clip(inner, radii));
            if self.placed.is_frame(index) {
                around.push(Around::Scroll(node.node));
            }
        }
        around
    }

    /// The effects to have open around `around`: the opacity groups being painted, then it.
    fn wanted(&self, around: &[Around]) -> Vec<Effect> {
        let mut wanted = self.groups.clone();
        wanted.extend(around.iter().map(|entry| match entry {
            Around::Clip(rect, radii) => Effect::Clip(*rect, *radii),
            Around::Scroll(node) => Effect::Scroll(*node),
            Around::Sticky(spec) => Effect::Sticky(spec.clone()),
        }));
        wanted
    }

    fn selection(&mut self, bounds: Rect, color: Rgba) {
        if bounds.width <= 0. || bounds.height <= 0. || color[3] <= 0. {
            return;
        }
        self.items.push(PaintItem::Box(Box::new(BoxItem::solid(
            0, bounds, [0.; 4], color,
        ))));
    }

    /// `text` 中需要换色的部分，从左到右且互不重叠。查找结果盖在选区之上。
    fn tints(
        &self,
        text: &TextFragment,
        selected: &[Rect],
        found: &[Tint],
        owner_node: NodeId,
    ) -> Vec<Tint> {
        if (selected.is_empty() && found.is_empty())
            || text.bullet().is_some()
            || text.glyphs.is_empty()
        {
            return Vec::new();
        }
        let (left, right) = (text.x, text.x + text.width);
        let within = |(from, to, color): Tint| {
            let (from, to) = (from.max(left), to.min(right));
            (to > from + 0.01).then_some((from, to, color))
        };
        let mut tints: Vec<Tint> = found.iter().copied().filter_map(within).collect();
        tints.sort_by(|a, b| a.0.total_cmp(&b.0));
        if selected.is_empty() {
            return tints;
        }
        let host = selection_host(self.text.snapshot, text.node, owner_node);
        let (_, authored) = selection_colors(self.text.snapshot, host);
        let Some(color) = authored.filter(|&c| c != text.paint.color) else {
            return tints;
        };
        let covered = tints.clone();
        for part in selected {
            let mut from = part.x;
            let end = part.x + part.width;
            for (start, stop, _) in &covered {
                tints.extend(within((from, end.min(*start), color)));
                from = from.max(*stop);
            }
            tints.extend(within((from, end, color)));
        }
        tints.sort_by(|a, b| a.0.total_cmp(&b.0));
        tints
    }

    /// Paints `text`, with the parts of it in `tints` in their own colours.
    fn glyphs_in_line(
        &mut self,
        text: &TextFragment,
        origin: [f32; 2],
        axes: &LineAxes,
        orientation: GlyphOrientation,
        line: &LineBox,
        tints: &[Tint],
    ) {
        let left = text.x;
        let right = text.x + text.width;
        match tints {
            [] => {
                self.glyphs(text, origin, axes, orientation, text.paint.color);
                return;
            }
            [(from, to, color)] if *from <= left + 0.5 && *to >= right - 0.5 => {
                self.glyphs(text, origin, axes, orientation, *color);
                return;
            }
            _ => {}
        }
        // Partial selection: clip each unselected/selected inline span so colors never bleed.
        let clip_local_y = line.rect.y - text.size;
        let clip_local_h = line.rect.height + 2. * text.size;
        let mut span = |a: f32, b: f32, color: Rgba| {
            if b <= a + 0.01 {
                return;
            }
            self.items.push(PaintItem::PushClip {
                bounds: shifted(
                    axes.on_page(Rect::new(a, clip_local_y, b - a, clip_local_h)),
                    origin,
                ),
                radii: [0.; 4],
            });
            self.glyphs(text, origin, axes, orientation, color);
            self.items.push(PaintItem::PopClip);
        };
        let mut cursor = left;
        for (from, to, color) in tints {
            span(cursor, *from, text.paint.color);
            span(*from, *to, *color);
            cursor = cursor.max(*to);
        }
        span(cursor, right, text.paint.color);
    }

    /// One piece of text: its shadow, its glyphs, then the lines drawn through it.
    fn glyphs(
        &mut self,
        text: &TextFragment,
        origin: [f32; 2],
        axes: &LineAxes,
        orientation: GlyphOrientation,
        glyph_color: Rgba,
    ) {
        if let Some(bullet) = text.bullet() {
            // The bullet of an `inside` list marker is a dot, not glyphs.
            let x = bullet.inside_at(origin[0] + text.x, text.width);
            self.items
                .extend(bullet.items(text.node, glyph_color, x, origin[1] + text.baseline));
            return;
        }
        if text.glyphs.is_empty() {
            return;
        }
        let at = if axes.mode.is_vertical() {
            let mut line_x = if axes.mode.is_block_rtl() {
                origin[0] + axes.room[0] - text.baseline
            } else {
                origin[0] + text.baseline
            };
            if axes.mode.has_central_baseline() && orientation == GlyphOrientation::VerticalSideways
            {
                let metrics = self.text.measurer.metrics(text.font, text.size);
                let (central, _) = crate::inline::vertical::letters(&metrics, axes.mode);
                line_x -= metrics.ascent - central;
            }
            let run_y = if axes.mode == taffy::WritingMode::SidewaysLr {
                origin[1] + axes.room[1] - text.x
            } else {
                origin[1] + text.x
            };
            [line_x, run_y]
        } else {
            [origin[0] + text.x, origin[1] + text.baseline]
        };
        let glyphs = &text.glyphs;
        if !text.paint.shadows.is_empty() {
            // A shadow is the text's shape in one colour: an emoji has none of its own.
            let shaped: Glyphs = if glyphs.has_emoji() {
                glyphs.iter().filter(|glyph| !glyph.is_emoji).collect()
            } else {
                glyphs.clone()
            };
            // CSS Text Decoration 3: first shadow in the list paints on top, so emit in reverse.
            for shadow in text.paint.shadows.iter().rev() {
                self.items.push(PaintItem::Glyphs {
                    node: text.node,
                    origin: [at[0] + shadow.offset[0], at[1] + shadow.offset[1]],
                    font: text.font,
                    size: text.size,
                    color: shadow.color,
                    glyphs: shaped.clone(),
                    orientation,
                });
            }
        }
        // Underlines and overlines go under the glyphs, a line through them over (CSS 2.1
        // Appendix E, 7.2.1.4.1).
        self.decorations(text, at, axes, true);
        self.items.push(PaintItem::Glyphs {
            node: text.node,
            origin: at,
            font: text.font,
            size: text.size,
            color: glyph_color,
            glyphs: glyphs.clone(),
            orientation,
        });
        self.decorations(text, at, axes, false);
    }

    /// The decorations of `text` that go under its glyphs (`under`) or over them.
    fn decorations(&mut self, text: &TextFragment, at: [f32; 2], axes: &LineAxes, under: bool) {
        let size = text.size;
        let metrics = self.text.measurer.metrics(text.font, size);
        for decoration in &text.paint.decorations {
            let below = decoration.kind != DecorationKind::LineThrough;
            if decoration.color[3] <= 0. || below != under {
                continue;
            }
            let thickness = decoration
                .thickness
                .unwrap_or_else(|| (size / 16.).max(1.))
                .max(0.5);
            let bounds = if axes.mode.is_vertical() {
                let y = if axes.mode == taffy::WritingMode::SidewaysLr {
                    at[1] - text.width
                } else {
                    at[1]
                };
                let x = match decoration.kind {
                    DecorationKind::Underline => {
                        let off = size * 0.5 + decoration.offset.unwrap_or(0.);
                        if axes.mode == taffy::WritingMode::SidewaysLr {
                            at[0] + off
                        } else {
                            at[0] - off - thickness
                        }
                    }
                    DecorationKind::Overline => {
                        if axes.mode == taffy::WritingMode::SidewaysLr {
                            at[0] - size * 0.5 - thickness
                        } else {
                            at[0] + size * 0.5
                        }
                    }
                    DecorationKind::LineThrough => at[0] - thickness / 2.,
                };
                Rect::new(x, y, thickness, text.width)
            } else {
                let top = match decoration.kind {
                    DecorationKind::Underline => {
                        at[1] + size * 0.1 + decoration.offset.unwrap_or(0.)
                    }
                    DecorationKind::Overline => at[1] - metrics.ascent,
                    DecorationKind::LineThrough => at[1] - metrics.x_height * 0.5 - thickness / 2.,
                };
                Rect::new(at[0], top, text.width, thickness)
            };
            self.items.push(PaintItem::Decoration {
                kind: decoration.kind,
                bounds,
                color: decoration.color,
                style: decoration.style,
            });
        }
    }
}

fn glyph_orientation(mode: taffy::WritingMode, sideways: bool) -> GlyphOrientation {
    match mode {
        taffy::WritingMode::HorizontalTb => GlyphOrientation::Horizontal,
        taffy::WritingMode::VerticalRl | taffy::WritingMode::VerticalLr => {
            if sideways {
                GlyphOrientation::VerticalSideways
            } else {
                GlyphOrientation::VerticalUpright
            }
        }
        taffy::WritingMode::SidewaysRl | taffy::WritingMode::TurnedLr => {
            GlyphOrientation::VerticalSideways
        }
        taffy::WritingMode::SidewaysLr => GlyphOrientation::SidewaysLr,
    }
}

/// Whether anything of `line` can show through the clips it is in: its box, its inline boxes or
/// the ink of its text, which overflows a line box that is short (`line-height: 0`) or narrow.
/// The test is a plain intersection, so a box with no area still counts.
fn reaches(line: &LineBox, origin: [f32; 2], axes: &LineAxes, around: &[Around]) -> bool {
    let shows =
        |rect: Rect| clips_in_frame(around).all(|(clip, _)| rect.intersection(&clip).is_some());
    shows(shifted(axes.on_page(line.rect), origin))
        || line
            .spans
            .iter()
            .any(|span| shows(shifted(axes.on_page(span.rect), origin)))
        || line.fragments.iter().any(|fragment| match fragment {
            Fragment::Text(text) => shows(ink(text, origin, axes)),
            Fragment::Atomic { .. } => false,
        })
}

/// Where the glyphs and decorations of `text` can reach: from about 1.2 em above the baseline to
/// 0.6 em below it, and the shadow's offset on top of that.
fn ink(text: &TextFragment, origin: [f32; 2], axes: &LineAxes) -> Rect {
    let size = text.size;
    let (mut min_dx, mut max_dx, mut min_dy, mut max_dy) = (0_f32, 0_f32, 0_f32, 0_f32);
    for shadow in &text.paint.shadows {
        min_dx = min_dx.min(shadow.offset[0] - shadow.blur);
        max_dx = max_dx.max(shadow.offset[0] + shadow.blur);
        min_dy = min_dy.min(shadow.offset[1] - shadow.blur);
        max_dy = max_dy.max(shadow.offset[1] + shadow.blur);
    }
    let local = Rect::new(text.x, text.baseline - 1.2 * size, text.width, 1.8 * size);
    let page = shifted(axes.on_page(local), origin);
    Rect::new(
        page.x + min_dx,
        page.y + min_dy,
        page.width + (max_dx - min_dx),
        page.height + (max_dy - min_dy),
    )
}

/// The box of an inline element on one line: with `box-decoration-break: slice` (default), a side
/// belonging to another line has no border or rounded corners; with `clone`, every line keeps them.
fn span_box(
    span: &SpanBox,
    paint: &SpanPaint,
    origin: [f32; 2],
    axes: &LineAxes,
) -> Option<PaintItem> {
    if paint.background[3] <= 0. && !paint.border.is_visible() {
        return None;
    }
    let mut border = paint.border.clone();
    let mut radii = paint.radii;
    if !paint.clone_decoration {
        if !span.starts {
            border.widths[3] = 0.;
            radii[0] = 0.;
            radii[3] = 0.;
        }
        if !span.ends {
            border.widths[1] = 0.;
            radii[1] = 0.;
            radii[2] = 0.;
        }
    }
    let background_color = if paint.background[3] > 0. {
        paint.background
    } else {
        [0.; 4]
    };
    Some(PaintItem::Box(Box::new(BoxItem::from_solid_and_parts(
        span.node,
        shifted(axes.on_page(span.rect), origin),
        radii,
        None,
        background_color,
        Vec::new(),
        Vec::new(),
        border,
        Vec::new(),
    ))))
}

/// Outline box for an inline span (`outline` or `:focus-visible` focus ring).
fn span_outline(
    span: &SpanBox,
    paint: &SpanPaint,
    outline: &Outline,
    origin: [f32; 2],
    axes: &LineAxes,
) -> PaintItem {
    let rect = shifted(axes.on_page(span.rect), origin);
    let grow = outline.offset + outline.width;
    let radii = paint.radii.map(|radius| {
        if radius > 0. {
            radius + grow
        } else if outline.auto {
            2.
        } else {
            0.
        }
    });
    PaintItem::Box(Box::new(BoxItem::from_solid_and_parts(
        span.node,
        Rect::new(
            rect.x - grow,
            rect.y - grow,
            rect.width + 2. * grow,
            rect.height + 2. * grow,
        ),
        radii,
        None,
        [0.; 4],
        Vec::new(),
        Vec::new(),
        Border {
            widths: [outline.width; 4],
            colors: [outline.color; 4],
            styles: [outline.line; 4],
        },
        Vec::new(),
    )))
}

/// 四边对齐到整像素。跨元素的一处匹配由几块相接的底色组成，边缘抗锯齿会在中间留下细缝。
fn whole_pixels(rect: Rect) -> Rect {
    let (left, top) = (rect.x.round(), rect.y.round());
    Rect {
        x: left,
        y: top,
        width: (rect.x + rect.width).round() - left,
        height: (rect.y + rect.height).round() - top,
    }
}

/// The element that owns `::selection` for a text fragment (`text_node` may be a text node whose
/// parent is the element, or a generated text node whose id is already the host element).
fn selection_host(snapshot: &Snapshot, text_node: NodeId, fallback: NodeId) -> NodeId {
    if snapshot.dom.get(text_node).is_some_and(|n| n.is_element()) {
        text_node
    } else {
        snapshot.parent_of(text_node).unwrap_or(fallback)
    }
}

/// Resolves authored `::selection` `(background-color, color)` for `element`, walking up
/// ancestors when a closer `::selection` omits one of the properties.
fn selection_colors(snapshot: &Snapshot, element: NodeId) -> (Option<Rgba>, Option<Rgba>) {
    let mut bg = None;
    let mut fg = None;
    let mut cur = Some(element);
    while let Some(node) = cur {
        if let Some(pseudo) = snapshot.pseudo.get(&(node, PseudoElement::Selection)) {
            let host_color = snapshot
                .style(node, "color")
                .and_then(|v| color_with(v, [0., 0., 0., 1.]))
                .unwrap_or([0., 0., 0., 1.]);
            let sel_color = pseudo
                .style
                .get("color")
                .and_then(|v| color_with(v, host_color));
            if fg.is_none()
                && let Some(c) = sel_color
                && (node == element
                    || pseudo.style.get("color").map(String::as_str)
                        != snapshot.style(node, "color"))
            {
                fg = Some(c);
            }
            if bg.is_none()
                && let Some(raw_bg) = pseudo.style.get("background-color")
                && let Some(c) = color_with(raw_bg, sel_color.unwrap_or(host_color))
            {
                bg = Some(c);
            }
            if bg.is_some() && fg.is_some() {
                break;
            }
        }
        cur = snapshot.parent_of(node);
    }
    (bg, fg)
}

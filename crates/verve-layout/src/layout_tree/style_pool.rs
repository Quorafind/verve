//! Interning `taffy::Style`s: the pool that lets boxes with equal styles share one `Rc`,
//! and the hash over every field of a style that it sorts them by.

use std::hash::{Hash, Hasher};
use std::rc::{Rc, Weak};

use verve_dom::fxhash::FxHashMap;

use crate::calc_expr::decode_calc_handle;

use taffy::{
    AlignContent, AlignItems, BoxSizing, Clear, CompactLength, Dimension, Direction, Display,
    FlexDirection, FlexWrap, Float, GridAutoFlow, GridPlacement, GridTemplateComponent,
    LengthPercentage, LengthPercentageAuto, Line, Overflow, Point, Position, Rect, RepetitionCount,
    Size, Style, TextAlign, TrackSizingFunction,
};

pub(super) fn remap_track(track: &mut TrackSizingFunction, mapped: &[*const ()]) {
    let remap = |raw: CompactLength| {
        let index = decode_calc_handle(raw.calc_value())?;
        Some(LengthPercentage::calc(*mapped.get(index)?))
    };
    let min = track.min.into_raw();
    if min.is_calc()
        && let Some(value) = remap(min)
    {
        track.min = value.into();
    }
    let max = track.max.into_raw();
    let fit_content = max.tag() == CompactLength::FIT_CONTENT_CALC_TAG;
    if (max.is_calc() || fit_content)
        && let Some(value) = remap(max)
    {
        track.max = if fit_content {
            taffy::style_helpers::fit_content(value)
        } else {
            value.into()
        };
    }
}

/// Content-deduplicating pool for `Rc<Style>`, used transiently while building a [`LayoutTree`].
#[derive(Default)]
pub(crate) struct StylePool {
    /// Fast pointer-identity memo for externally shared `Rc<Style>` handles; each entry holds a
    /// [`Weak<Style>`] keeping the original `RcBox` allocation pinned until the pool drops so
    /// allocator address reuse (ABA) can never alias a freed temporary `Rc` onto a newer style.
    by_ptr: FxHashMap<usize, (Weak<Style>, Rc<Style>)>,
    by_hash: FxHashMap<u64, Vec<Rc<Style>>>,
}

impl StylePool {
    /// Interns `style` by value, reusing an existing `Rc<Style>` when all fields match.
    #[cfg(test)]
    pub(crate) fn intern_ref(&mut self, style: &Style) -> Rc<Style> {
        let h = hash_style(style);
        let bucket = self.by_hash.entry(h).or_default();
        if let Some(existing) = bucket.iter().find(|candidate| candidate.as_ref() == style) {
            return Rc::clone(existing);
        }
        let rc = Rc::new(style.clone());
        bucket.push(Rc::clone(&rc));
        rc
    }

    /// Interns an owned freshly-materialized `Style` by value without allocating a throwaway `Rc`
    /// when an identical canonical style already exists in the pool.
    pub(crate) fn intern_owned(&mut self, style: Style) -> Rc<Style> {
        let h = hash_style(&style);
        let bucket = self.by_hash.entry(h).or_default();
        if let Some(existing) = bucket.iter().find(|candidate| candidate.as_ref() == &style) {
            return Rc::clone(existing);
        }
        let rc = Rc::new(style);
        bucket.push(Rc::clone(&rc));
        rc
    }

    /// Interns an already-allocated `Rc<Style>`, skipping hashing when the same externally shared
    /// `Rc` pointer was already seen.
    pub(crate) fn intern_rc(&mut self, style: Rc<Style>) -> Rc<Style> {
        let shared_input = Rc::strong_count(&style) > 1;
        let raw_ptr = Rc::as_ptr(&style);
        let ptr = raw_ptr as usize;
        if shared_input
            && let Some((weak, canonical)) = self.by_ptr.get(&ptr)
            && Weak::as_ptr(weak) == raw_ptr
            && weak.strong_count() > 0
        {
            return Rc::clone(canonical);
        }
        let h = hash_style(&style);
        let bucket = self.by_hash.entry(h).or_default();
        let (canonical, input_weak) = if let Some(existing) = bucket
            .iter()
            .find(|candidate| candidate.as_ref() == &*style)
        {
            (
                Rc::clone(existing),
                shared_input.then(|| Rc::downgrade(&style)),
            )
        } else {
            let weak = shared_input.then(|| Rc::downgrade(&style));
            bucket.push(Rc::clone(&style));
            (style, weak)
        };
        if let Some(weak) = input_weak {
            self.by_ptr.insert(ptr, (weak, Rc::clone(&canonical)));
        }
        canonical
    }
}

/// Fast non-cryptographic FNV-1a 64-bit hasher for `taffy::Style` interning.
struct FnvHasher(u64);

impl FnvHasher {
    const fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    #[inline]
    fn mix_u64(&mut self, v: u64) {
        self.0 ^= v;
        self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
    }

    #[inline]
    fn mix_f32(&mut self, v: f32) {
        // Normalize `-0.0` to `+0.0` so equal floats (`PartialEq`) always produce equal hashes.
        let bits = if v == 0.0 { 0u32 } else { v.to_bits() };
        self.mix_u64(u64::from(bits));
    }

    #[inline]
    fn mix_opt_f32(&mut self, v: Option<f32>) {
        match v {
            None => self.mix_u64(0),
            Some(x) => {
                self.mix_u64(1);
                self.mix_f32(x);
            }
        }
    }

    #[inline]
    fn mix_compact(&mut self, raw: CompactLength) {
        if raw.is_calc() || raw.tag() == CompactLength::FIT_CONTENT_CALC_TAG {
            self.mix_u64(if raw.is_calc() { 0xff00 } else { 0xff01 });
            self.mix_u64(raw.calc_value() as usize as u64);
        } else {
            self.mix_u64(raw.tag() as u64);
            self.mix_u64(u64::from(raw.value().to_bits()));
        }
    }

    #[inline]
    fn mix_align_items(&mut self, v: Option<AlignItems>) {
        let code = match v {
            None => 0u64,
            Some(a) => 1 + ((a.keyword as u64) << 1) + (a.safety as u64),
        };
        self.mix_u64(code);
    }

    #[inline]
    fn mix_align_content(&mut self, v: Option<AlignContent>) {
        let code = match v {
            None => 0u64,
            Some(a) => 1 + ((a.keyword as u64) << 1) + (a.safety as u64),
        };
        self.mix_u64(code);
    }

    fn mix_str(&mut self, s: &str) {
        self.mix_u64(s.len() as u64);
        self.write(s.as_bytes());
    }
}

impl Hasher for FnvHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }
}

/// Computes a deterministic hash covering every field of [`taffy::Style`].
///
/// Destructures `Style` exhaustively so upgrading `taffy` cannot silently omit a field.
#[allow(clippy::too_many_lines)]
fn hash_style(style: &Style) -> u64 {
    let Style {
        dummy: _,
        display,
        item_is_table,
        item_is_replaced,
        box_sizing,
        direction,
        writing_mode,
        overflow,
        scrollbar_width,
        scrollbar_gutter,
        float,
        clear,
        position,
        inset,
        size,
        min_size,
        max_size,
        aspect_ratio,
        margin,
        padding,
        border,
        align_items,
        align_self,
        justify_items,
        justify_self,
        align_content,
        justify_content,
        gap,
        text_align,
        flex_direction,
        flex_wrap,
        flex_basis,
        flex_grow,
        flex_shrink,
        grid_template_rows,
        grid_template_columns,
        grid_auto_rows,
        grid_auto_columns,
        grid_auto_flow,
        grid_template_areas,
        grid_template_column_names,
        grid_template_row_names,
        grid_row,
        grid_column,
    } = style;

    let mut h = FnvHasher::new();
    h.mix_u64(pack_style_flags(
        *display,
        *item_is_table,
        *item_is_replaced,
        *box_sizing,
        *direction,
        *writing_mode,
        *overflow,
        *float,
        *clear,
        *position,
        *text_align,
        *flex_direction,
        *flex_wrap,
        *grid_auto_flow,
    ));
    h.mix_f32(*scrollbar_width);
    h.mix_u64(u64::from(scrollbar_gutter.is_some()));
    if let Some(gutter) = scrollbar_gutter {
        h.mix_f32(gutter.top);
        h.mix_f32(gutter.right);
        h.mix_f32(gutter.bottom);
        h.mix_f32(gutter.left);
    }
    h.mix_opt_f32(*aspect_ratio);
    h.mix_f32(*flex_grow);
    h.mix_f32(*flex_shrink);

    hash_box_lengths(
        &mut h,
        inset,
        size,
        min_size,
        max_size,
        margin,
        padding,
        border,
        gap,
        *flex_basis,
    );

    h.mix_align_items(*align_items);
    h.mix_align_items(*align_self);
    h.mix_align_items(*justify_items);
    h.mix_align_items(*justify_self);
    h.mix_align_content(*align_content);
    h.mix_align_content(*justify_content);

    hash_grid_tracks(&mut h, grid_template_rows);
    hash_grid_tracks(&mut h, grid_template_columns);
    hash_auto_tracks(&mut h, grid_auto_rows);
    hash_auto_tracks(&mut h, grid_auto_columns);
    hash_grid_areas(&mut h, grid_template_areas.as_ref());
    hash_line_name_sets(&mut h, grid_template_column_names);
    hash_line_name_sets(&mut h, grid_template_row_names);
    hash_grid_line(&mut h, grid_row);
    hash_grid_line(&mut h, grid_column);
    h.finish()
}

#[allow(clippy::too_many_arguments)]
fn pack_style_flags(
    display: Display,
    item_is_table: bool,
    item_is_replaced: bool,
    box_sizing: BoxSizing,
    direction: Direction,
    writing_mode: taffy::WritingMode,
    overflow: Point<Overflow>,
    float: Float,
    clear: Clear,
    position: Position,
    text_align: TextAlign,
    flex_direction: FlexDirection,
    flex_wrap: FlexWrap,
    grid_auto_flow: GridAutoFlow,
) -> u64 {
    (match display {
        Display::Block => 0,
        Display::FlowRoot => 1,
        Display::Flex => 2,
        Display::Grid => 3,
        Display::None => 4,
    }) | (u64::from(item_is_table) << 4)
        | (u64::from(item_is_replaced) << 5)
        | (u64::from(matches!(box_sizing, BoxSizing::ContentBox)) << 6)
        | (u64::from(matches!(direction, Direction::Rtl)) << 7)
        | (overflow_code(overflow.x) << 8)
        | (overflow_code(overflow.y) << 10)
        | (float_code(float) << 12)
        | (clear_code(clear) << 14)
        | (u64::from(matches!(position, Position::Absolute)) << 16)
        | (text_align_code(text_align) << 17)
        | (flex_direction_code(flex_direction) << 19)
        | (flex_wrap_code(flex_wrap) << 21)
        | (grid_auto_flow_code(grid_auto_flow) << 23)
        | ((writing_mode as u64) << 25)
}

#[allow(clippy::too_many_arguments)]
fn hash_box_lengths(
    h: &mut FnvHasher,
    inset: &Rect<LengthPercentageAuto>,
    size: &Size<Dimension>,
    min_size: &Size<Dimension>,
    max_size: &Size<Dimension>,
    margin: &Rect<LengthPercentageAuto>,
    padding: &Rect<LengthPercentage>,
    border: &Rect<LengthPercentage>,
    gap: &Size<LengthPercentage>,
    flex_basis: Dimension,
) {
    for raw in [
        inset.left.into_raw(),
        inset.right.into_raw(),
        inset.top.into_raw(),
        inset.bottom.into_raw(),
        size.width.into_raw(),
        size.height.into_raw(),
        min_size.width.into_raw(),
        min_size.height.into_raw(),
        max_size.width.into_raw(),
        max_size.height.into_raw(),
        margin.left.into_raw(),
        margin.right.into_raw(),
        margin.top.into_raw(),
        margin.bottom.into_raw(),
        padding.left.into_raw(),
        padding.right.into_raw(),
        padding.top.into_raw(),
        padding.bottom.into_raw(),
        border.left.into_raw(),
        border.right.into_raw(),
        border.top.into_raw(),
        border.bottom.into_raw(),
        gap.width.into_raw(),
        gap.height.into_raw(),
        flex_basis.into_raw(),
    ] {
        h.mix_compact(raw);
    }
}

fn hash_grid_tracks(h: &mut FnvHasher, tracks: &[GridTemplateComponent<String>]) {
    h.mix_u64(tracks.len() as u64);
    for comp in tracks {
        match comp {
            GridTemplateComponent::Single(t) => {
                h.mix_u64(1);
                h.mix_compact(t.min.into_raw());
                h.mix_compact(t.max.into_raw());
            }
            GridTemplateComponent::Repeat(rep) => {
                h.mix_u64(2);
                match rep.count {
                    RepetitionCount::AutoFill => h.mix_u64(1),
                    RepetitionCount::AutoFit => h.mix_u64(2),
                    RepetitionCount::Count(n) => h.mix_u64(3 + u64::from(n)),
                }
                hash_auto_tracks(h, &rep.tracks);
                hash_line_name_sets(h, &rep.line_names);
            }
        }
    }
}

fn hash_auto_tracks(h: &mut FnvHasher, tracks: &[TrackSizingFunction]) {
    h.mix_u64(tracks.len() as u64);
    for t in tracks {
        h.mix_compact(t.min.into_raw());
        h.mix_compact(t.max.into_raw());
    }
}

fn hash_grid_areas(h: &mut FnvHasher, areas: Option<&taffy::GridTemplateAreas<String>>) {
    let Some(areas) = areas else {
        h.mix_u64(0);
        return;
    };
    h.mix_u64(1);
    h.mix_u64(u64::from(areas.row_count));
    h.mix_u64(u64::from(areas.column_count));
    h.mix_u64(areas.areas.len() as u64);
    for area in &areas.areas {
        h.mix_str(&area.name);
        h.mix_u64(u64::from(area.row_start));
        h.mix_u64(u64::from(area.row_end));
        h.mix_u64(u64::from(area.column_start));
        h.mix_u64(u64::from(area.column_end));
    }
}

fn hash_line_name_sets(h: &mut FnvHasher, sets: &[Vec<String>]) {
    h.mix_u64(sets.len() as u64);
    for set in sets {
        h.mix_u64(set.len() as u64);
        for name in set {
            h.mix_str(name);
        }
    }
}

fn hash_grid_line(h: &mut FnvHasher, line: &Line<GridPlacement<String>>) {
    hash_grid_placement(h, &line.start);
    hash_grid_placement(h, &line.end);
}

fn hash_grid_placement(h: &mut FnvHasher, placement: &GridPlacement<String>) {
    match placement {
        GridPlacement::Auto => h.mix_u64(0),
        GridPlacement::Line(line) => {
            h.mix_u64(1);
            line.as_i16().hash(h);
        }
        GridPlacement::NamedLine(name, idx) => {
            h.mix_u64(2);
            h.mix_str(name);
            idx.hash(h);
        }
        GridPlacement::Span(n) => {
            h.mix_u64(3);
            h.mix_u64(u64::from(*n));
        }
        GridPlacement::NamedSpan(name, n) => {
            h.mix_u64(4);
            h.mix_str(name);
            h.mix_u64(u64::from(*n));
        }
    }
}

#[inline]
const fn overflow_code(v: Overflow) -> u64 {
    match v {
        Overflow::Visible => 0,
        Overflow::Clip => 1,
        Overflow::Hidden => 2,
        Overflow::Scroll => 3,
    }
}

#[inline]
const fn float_code(v: Float) -> u64 {
    match v {
        Float::None => 0,
        Float::Left => 1,
        Float::Right => 2,
    }
}

#[inline]
const fn clear_code(v: Clear) -> u64 {
    match v {
        Clear::None => 0,
        Clear::Left => 1,
        Clear::Right => 2,
        Clear::Both => 3,
    }
}

#[inline]
const fn text_align_code(v: TextAlign) -> u64 {
    match v {
        TextAlign::Auto => 0,
        TextAlign::LegacyLeft => 1,
        TextAlign::LegacyRight => 2,
        TextAlign::LegacyCenter => 3,
    }
}

#[inline]
const fn flex_direction_code(v: FlexDirection) -> u64 {
    match v {
        FlexDirection::Row => 0,
        FlexDirection::Column => 1,
        FlexDirection::RowReverse => 2,
        FlexDirection::ColumnReverse => 3,
    }
}

#[inline]
const fn flex_wrap_code(v: FlexWrap) -> u64 {
    match v {
        FlexWrap::NoWrap => 0,
        FlexWrap::Wrap => 1,
        FlexWrap::WrapReverse => 2,
    }
}

#[inline]
const fn grid_auto_flow_code(v: GridAutoFlow) -> u64 {
    match v {
        GridAutoFlow::Row => 0,
        GridAutoFlow::Column => 1,
        GridAutoFlow::RowDense => 2,
        GridAutoFlow::ColumnDense => 3,
    }
}

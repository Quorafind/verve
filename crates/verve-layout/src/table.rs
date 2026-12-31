//! CSS Table layout helpers: section/row/column collection, `<col>`/`<colgroup>` widths and
//! background propagation, `empty-cells: hide`, and CSS 2.1 §17.6.2 `border-collapse: collapse`
//! border conflict resolution.

use std::rc::Rc;

use taffy::style_helpers::{auto, fr, length, max_content, min_content, minmax, percent};
use taffy::{GridTemplateComponent, LengthPercentage};
use verve_dom::css::{PseudoElement, color_with};
use verve_dom::dom::pseudo_node;
use verve_dom::{NodeId, Snapshot};

use crate::display_list::{Border, BorderLine, Rgba};
use crate::paint_style::read_node_border;
use crate::props::{BoxProps, Display, Position};
use crate::tree::BoxNode;
use crate::value::{Dim, Units, length_percent, pixels};

/// One visual table section bucket in CSS display order (`thead` → `tbody` → `tfoot`).
#[derive(Clone, Copy)]
pub(crate) enum TableSection {
    Header,
    Body,
    Footer,
}

/// What a cell of a table is made of.
#[derive(Clone, Debug)]
pub(crate) enum CellSource {
    /// An element that is one by its `display`
    Element(NodeId),
    /// Siblings that are not, which share an anonymous one
    Loose(Vec<NodeId>),
}

impl CellSource {
    pub(crate) fn element(&self) -> Option<NodeId> {
        match self {
            Self::Element(node) => Some(*node),
            Self::Loose(_) => None,
        }
    }
}

/// One row collected from a table: `(optional row-group, optional <tr>, its cells)`.
pub(crate) struct TableRowEntry {
    pub group: Option<NodeId>,
    pub row: Option<NodeId>,
    pub cells: Vec<CellSource>,
}

/// Resolved specification for one logical table column produced by `<col>` / `<colgroup>`.
#[derive(Clone, Debug, Default)]
pub(crate) struct ColSpec {
    pub col: Option<NodeId>,
    pub group: Option<NodeId>,
    pub width: Option<Dim>,
}

/// All structural children of a `<table>` (or anonymous table) grouped for layout.
#[derive(Default)]
pub(crate) struct TableParts {
    pub header_rows: Vec<TableRowEntry>,
    pub body_rows: Vec<TableRowEntry>,
    pub footer_rows: Vec<TableRowEntry>,
    pub top_captions: Vec<NodeId>,
    pub bottom_captions: Vec<NodeId>,
    pub cols: Vec<ColSpec>,
    /// The children that are out of the flow: they are in no cell.
    pub asides: Vec<NodeId>,
}

impl TableParts {
    fn bucket(&mut self, section: TableSection) -> &mut Vec<TableRowEntry> {
        match section {
            TableSection::Header => &mut self.header_rows,
            TableSection::Body => &mut self.body_rows,
            TableSection::Footer => &mut self.footer_rows,
        }
    }
}

/// One placed cell recorded during `populate_table` so post-visit passes can propagate row/col
/// backgrounds and resolve collapsed borders without rebuilding the box tree.
#[derive(Clone, Copy)]
pub(crate) struct PlacedCellBox {
    pub box_index: usize,
    /// The element the cell is, if it is not an anonymous one
    pub node: Option<NodeId>,
    /// 0-based logical row among data rows (excluding captions).
    pub row: u16,
    /// 0-based logical column.
    pub col: u16,
    pub row_span: u16,
    pub col_span: u16,
    pub tr: Option<NodeId>,
    pub group: Option<NodeId>,
}

fn display_of(snapshot: &Snapshot, node: NodeId) -> Display {
    let tag = snapshot.dom.get(node).and_then(|n| n.tag());
    Display::parse(
        snapshot
            .style(node, "display")
            .or_else(|| verve_dom::css::initial_value("display", tag))
            .unwrap_or("inline"),
    )
}

fn col_span_attr(snapshot: &Snapshot, node: NodeId) -> usize {
    snapshot
        .dom
        .get(node)
        .and_then(|n| n.attr("span"))
        .and_then(|v| v.trim().parse::<usize>().ok())
        .map_or(1, |s| s.clamp(1, 1000))
}

fn col_width_of(snapshot: &Snapshot, node: NodeId, units: &Units) -> Option<Dim> {
    if let Some(raw) = snapshot.style(node, "width")
        && let Some(dim) = length_percent(raw, units)
        && !matches!(dim, Dim::Auto)
    {
        return Some(dim);
    }
    let attr = snapshot.dom.get(node).and_then(|n| n.attr("width"))?.trim();
    if let Some(dim) = length_percent(attr, units)
        && !matches!(dim, Dim::Auto)
    {
        return Some(dim);
    }
    attr.parse::<f32>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.)
        .map(Dim::Px)
}

/// The children of `node` with its `::before` and `::after`, in order.
fn content_of(snapshot: &Snapshot, node: NodeId) -> Vec<NodeId> {
    let generated = |part| {
        let is_made = snapshot.pseudo.contains_key(&(node, part));
        is_made.then(|| pseudo_node(node, part)).flatten()
    };
    let mut content = Vec::new();
    content.extend(generated(PseudoElement::Before));
    content.extend(snapshot.dom.flat_children(node));
    content.extend(generated(PseudoElement::After));
    content
}

/// Reads the parts of a table from what is in it, putting anonymous rows and cells round what is
/// not in one (CSS 2.1 §17.2.1).
struct PartsReader<'a> {
    snapshot: &'a Snapshot,
    units: &'a Units,
    parts: TableParts,
    /// The section and the row group that rows are read for
    section: TableSection,
    group: Option<NodeId>,
    /// The cells of the row that is being read, and what follows the last of them and is no cell
    cells: Vec<CellSource>,
    loose: Vec<NodeId>,
}

impl PartsReader<'_> {
    fn is_out_of_flow(&self, node: NodeId) -> bool {
        let position = self.snapshot.style(node, "position").unwrap_or("static");
        Position::parse(position).is_out_of_flow()
    }

    /// Adds `node`, which is no part of a table, to the anonymous cell after the last one. White
    /// space between two parts of a table makes no cell.
    fn add_loose(&mut self, node: NodeId) {
        let found = self.snapshot.dom.get(node);
        if found.is_some_and(|found| !found.is_element() && !found.is_text())
            || (self.loose.is_empty() && is_blank_text(self.snapshot, node))
        {
            return;
        }
        if self.is_out_of_flow(node) {
            self.parts.asides.push(node);
        } else {
            self.loose.push(node);
        }
    }

    fn end_loose(&mut self) {
        while (self.loose.last()).is_some_and(|&last| is_blank_text(self.snapshot, last)) {
            self.loose.pop();
        }
        if !self.loose.is_empty() {
            let loose = std::mem::take(&mut self.loose);
            self.cells.push(CellSource::Loose(loose));
        }
    }

    fn end_row(&mut self) -> Vec<CellSource> {
        self.end_loose();
        std::mem::take(&mut self.cells)
    }

    /// Puts the cells that were in no row in one.
    fn end_anonymous_row(&mut self) {
        let cells = self.end_row();
        if !cells.is_empty() {
            let group = self.group;
            self.parts.bucket(self.section).push(TableRowEntry {
                group,
                row: None,
                cells,
            });
        }
    }

    fn read_row(&mut self, nodes: &[NodeId]) {
        for &node in nodes {
            match display_of(self.snapshot, node) {
                Display::TableCell => {
                    self.end_loose();
                    self.cells.push(CellSource::Element(node));
                }
                Display::Contents => self.read_row(&content_of(self.snapshot, node)),
                Display::None | Display::TableColumn => {}
                _ => self.add_loose(node),
            }
        }
    }

    fn read_group(&mut self, group: NodeId, section: TableSection) {
        self.end_anonymous_row();
        (self.section, self.group) = (section, Some(group));
        self.read(&content_of(self.snapshot, group));
        self.end_anonymous_row();
        (self.section, self.group) = (TableSection::Body, None);
    }

    fn read(&mut self, nodes: &[NodeId]) {
        for &node in nodes {
            match display_of(self.snapshot, node) {
                // Only rows are parts of a row group: the rest is content of its cells.
                Display::TableHeaderGroup
                | Display::TableRowGroup
                | Display::TableFooterGroup
                | Display::TableCaption
                    if self.group.is_some() =>
                {
                    self.add_loose(node);
                }
                Display::TableColumn if self.group.is_some() => {}
                Display::TableHeaderGroup => self.read_group(node, TableSection::Header),
                Display::TableRowGroup => self.read_group(node, TableSection::Body),
                Display::TableFooterGroup => self.read_group(node, TableSection::Footer),
                Display::TableRow => {
                    self.end_anonymous_row();
                    self.read_row(&content_of(self.snapshot, node));
                    let cells = self.end_row();
                    let group = self.group;
                    self.parts.bucket(self.section).push(TableRowEntry {
                        group,
                        row: Some(node),
                        cells,
                    });
                }
                Display::Contents => self.read(&content_of(self.snapshot, node)),
                Display::TableCell => {
                    self.end_loose();
                    self.cells.push(CellSource::Element(node));
                }
                Display::TableCaption => {
                    self.end_anonymous_row();
                    let bottom = self
                        .snapshot
                        .style(node, "caption-side")
                        .is_some_and(|v| v.trim().eq_ignore_ascii_case("bottom"));
                    if bottom {
                        self.parts.bottom_captions.push(node);
                    } else {
                        self.parts.top_captions.push(node);
                    }
                }
                Display::TableColumn => {
                    self.end_anonymous_row();
                    self.read_columns(node);
                }
                Display::None => {}
                _ => self.add_loose(node),
            }
        }
    }

    /// Adds the columns a `<col>` or a `<colgroup>` stands for.
    fn read_columns(&mut self, node: NodeId) {
        let (snapshot, units) = (self.snapshot, self.units);
        let width = col_width_of(snapshot, node, units);
        let mut add = |spec: ColSpec, from: NodeId| {
            for _ in 0..col_span_attr(snapshot, from) {
                self.parts.cols.push(spec.clone());
            }
        };
        if snapshot.dom.get(node).and_then(|n| n.tag()) != Some("colgroup") {
            let spec = ColSpec {
                col: Some(node),
                group: None,
                width,
            };
            return add(spec, node);
        }
        let cols: Vec<NodeId> = (snapshot.dom.flat_children(node).into_iter())
            .filter(|&kid| display_of(snapshot, kid) == Display::TableColumn)
            .collect();
        for &col in &cols {
            let spec = ColSpec {
                col: Some(col),
                group: Some(node),
                width: col_width_of(snapshot, col, units).or(width),
            };
            add(spec, col);
        }
        if cols.is_empty() {
            let spec = ColSpec {
                col: None,
                group: Some(node),
                width,
            };
            add(spec, node);
        }
    }
}

/// The parts of the table `table`.
pub(crate) fn parts_of(snapshot: &Snapshot, table: NodeId, units: &Units) -> TableParts {
    parts_among(snapshot, &content_of(snapshot, table), units)
}

/// The parts of a table that is made of `nodes`.
pub(crate) fn parts_among(snapshot: &Snapshot, nodes: &[NodeId], units: &Units) -> TableParts {
    let mut reader = PartsReader {
        snapshot,
        units,
        parts: TableParts::default(),
        section: TableSection::Body,
        group: None,
        cells: Vec::new(),
        loose: Vec::new(),
    };
    reader.read(nodes);
    reader.end_anonymous_row();
    reader.parts
}

/// Builds Taffy column track components for a table, honoring explicit `<col>` / `<colgroup>`
/// widths and (under `table-layout: fixed`, CSS 2.1 §17.5.2.1) first-row cell widths with equal
/// distribution of remaining space across unsized columns.
pub(crate) fn column_tracks(
    columns: u16,
    sized_cols: &[bool],
    cols: &[ColSpec],
    first_row_widths: &[Option<Dim>],
    fixed_layout: bool,
) -> Vec<GridTemplateComponent<String>> {
    let col_count = usize::from(columns.max(1));
    let any_sized = sized_cols.iter().take(col_count).any(|&s| s);
    let any_unsized = sized_cols.iter().take(col_count).any(|&s| !s);
    (0..col_count)
        .map(|col| {
            let explicit = cols.get(col).and_then(|c| c.width).or_else(|| {
                fixed_layout
                    .then(|| first_row_widths.get(col).copied().flatten())
                    .flatten()
            });
            let track = match explicit {
                Some(Dim::Px(px)) if fixed_layout => length(px),
                Some(Dim::Px(px)) => minmax(length(px), length(px)),
                Some(Dim::Percent(share)) => percent(share),
                _ if fixed_layout => minmax(length(0.), fr(1.)),
                _ if any_sized && any_unsized && sized_cols.get(col).copied().unwrap_or(false) => {
                    minmax(min_content(), max_content())
                }
                _ => auto(),
            };
            GridTemplateComponent::Single(track)
        })
        .collect()
}

/// Extracts per-column explicit outer widths from the first data row of a `table-layout: fixed`
/// table (CSS 2.1 §17.5.2.1), adding horizontal padding/borders for `content-box` cells and
/// dividing spanned cell widths equally across their spanned columns.
pub(crate) fn first_row_column_widths(
    snapshot: &Snapshot,
    first_row_cells: &[CellSource],
    columns: u16,
    units: &Units,
    span_of: impl Fn(&CellSource, &str) -> u16,
) -> Vec<Option<Dim>> {
    let col_count = usize::from(columns.max(1));
    let mut widths = vec![None; col_count];
    let mut col = 0usize;
    for cell in first_row_cells {
        let span = usize::from(span_of(cell, "colspan").max(1));
        let Some(cell) = cell.element() else {
            col += span;
            continue;
        };
        let cell_fs = snapshot
            .style(cell, "font-size")
            .and_then(|v| pixels(v, units))
            .unwrap_or(units.font_size);
        let cell_units = Units::new(cell_fs, units.root_font_size, snapshot.viewport);
        if let Some(dim) = col_width_of(snapshot, cell, &cell_units) {
            let per_col = match dim {
                Dim::Px(px) => {
                    let outer = if snapshot
                        .style(cell, "box-sizing")
                        .is_some_and(|v| v.trim().eq_ignore_ascii_case("border-box"))
                    {
                        px
                    } else {
                        let pad_l = snapshot
                            .style(cell, "padding-left")
                            .and_then(|v| pixels(v, &cell_units))
                            .unwrap_or(0.);
                        let pad_r = snapshot
                            .style(cell, "padding-right")
                            .and_then(|v| pixels(v, &cell_units))
                            .unwrap_or(0.);
                        let border = read_node_border(snapshot, cell, &cell_units);
                        px + pad_l + pad_r + border.widths[1] + border.widths[3]
                    };
                    Dim::Px(outer / span as f32)
                }
                Dim::Percent(share) => Dim::Percent(share / span as f32),
                Dim::Auto => Dim::Auto,
            };
            if !matches!(per_col, Dim::Auto) {
                for slot in widths.iter_mut().skip(col).take(span) {
                    if slot.is_none() {
                        *slot = Some(per_col);
                    }
                }
            }
        }
        col += span;
    }
    widths
}

/// Splits a table's [`BoxProps`] into an outer CSS 2.1 §17.4 table wrapper box (carrying margin,
/// float/clear, positioning, and vertical flex layout) and an inner table grid box (carrying
/// border, background, padding, and table sizing).
pub(crate) fn split_table_wrapper_props(table_props: &mut Rc<BoxProps>) -> Rc<BoxProps> {
    let mut inner = (**table_props).clone();
    let outer = Rc::make_mut(table_props);

    // Inner box owns the table grid, visual border/background/padding, and explicit sizing,
    // while living statically in normal flow inside the wrapper with zero outer margins.
    inner.float = false;
    inner.position = crate::props::Position::Static;
    inner.z_index = None;
    inner.order = 0;
    {
        let s = inner.style_mut();
        s.display = taffy::Display::Grid;
        s.item_is_table = true;
        s.float = taffy::Float::None;
        s.clear = taffy::Clear::None;
        s.position = taffy::Position::Relative;
        s.inset = taffy::Rect::auto();
        s.margin = taffy::Rect::zero();
    }

    // Outer wrapper carries margin, float, clear, position, inset, z-index, and stacks captions
    // above/below the inner table box without painting the table's border/background around them.
    outer.paint = crate::paint_style::Paint::none();
    {
        let s = outer.style_mut();
        s.display = taffy::Display::Flex;
        s.flex_direction = taffy::FlexDirection::Column;
        s.align_items = Some(taffy::AlignItems::STRETCH);
        // It is as wide as its table, which does not fill the block either.
        s.item_is_table = true;
        s.padding = taffy::Rect::zero();
        s.border = taffy::Rect::zero();
        s.gap = taffy::Size::zero();
        s.size.height = auto();
        s.min_size.height = auto();
        s.max_size.height = auto();
    }

    Rc::new(inner)
}

fn node_bg(snapshot: &Snapshot, node: NodeId) -> Rgba {
    let color = snapshot
        .style(node, "color")
        .and_then(|v| color_with(v, [0., 0., 0., 1.]))
        .unwrap_or([0., 0., 0., 1.]);
    snapshot
        .style(node, "background-color")
        .and_then(|v| color_with(v, color))
        .unwrap_or([0.; 4])
}

/// One resolved border edge candidate for CSS 2.1 §17.6.2.1 conflict resolution.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Edge {
    width: f32,
    line: BorderLine,
    color: Rgba,
    /// Source specificity rank: cell (5) > row (4) > row-group (3) > col (2) > col-group (1) > table (0).
    rank: u8,
}

impl Edge {
    const NONE: Self = Self {
        width: 0.,
        line: BorderLine::None,
        color: [0.; 4],
        rank: 0,
    };

    fn from_border(border: &Border, side: usize, rank: u8) -> Self {
        Self {
            width: border.widths[side],
            line: border.styles[side],
            color: border.colors[side],
            rank,
        }
    }
}

fn style_priority(line: BorderLine) -> u8 {
    match line {
        BorderLine::Double => 8,
        BorderLine::Solid => 7,
        BorderLine::Dashed => 6,
        BorderLine::Dotted => 5,
        BorderLine::Ridge => 4,
        BorderLine::Outset => 3,
        BorderLine::Groove => 2,
        BorderLine::Inset => 1,
        BorderLine::None | BorderLine::Hidden => 0,
    }
}

/// Resolves a collapsed-border conflict between two adjacent edges according to CSS 2.1 §17.6.2.1.
/// On an exact tie, `a` wins (earlier cell / higher source priority).
fn resolve_edge(a: Edge, b: Edge) -> Edge {
    if a.line == BorderLine::Hidden {
        return a;
    }
    if b.line == BorderLine::Hidden {
        return b;
    }
    let a_none = a.line == BorderLine::None || a.width <= 0.;
    let b_none = b.line == BorderLine::None || b.width <= 0.;
    match (a_none, b_none) {
        (true, true) => return Edge::NONE,
        (true, false) => return b,
        (false, true) => return a,
        (false, false) => {}
    }
    if (a.width - b.width).abs() > 0.01 {
        return if a.width > b.width { a } else { b };
    }
    let pa = style_priority(a.line);
    let pb = style_priority(b.line);
    if pa != pb {
        return if pa > pb { a } else { b };
    }
    if a.rank >= b.rank { a } else { b }
}

fn set_box_border_side(props: &mut Rc<BoxProps>, side: usize, edge: Edge) {
    let visible = edge.width > 0. && !matches!(edge.line, BorderLine::None | BorderLine::Hidden);
    let w = if visible { edge.width } else { 0. };
    let line = if visible { edge.line } else { BorderLine::None };
    let color = if visible { edge.color } else { [0.; 4] };
    let mutable = Rc::make_mut(props);
    {
        let b = mutable.paint.border_mut();
        b.widths[side] = w;
        b.styles[side] = line;
        b.colors[side] = color;
    }
    let lp = LengthPercentage::length(w);
    let style = mutable.style_mut();
    match side {
        0 => style.border.top = lp,
        1 => style.border.right = lp,
        2 => style.border.bottom = lp,
        _ => style.border.left = lp,
    }
}

fn is_empty_cell(snapshot: &Snapshot, boxes: &[BoxNode], cell_box: usize, node: NodeId) -> bool {
    if boxes[cell_box].has_children() {
        return false;
    }
    for child in snapshot.dom.flat_children(node) {
        let Some(found) = snapshot.dom.get(child) else {
            continue;
        };
        if found.is_element() {
            return false;
        }
        if found.is_text() && !is_blank_text(snapshot, child) {
            return false;
        }
    }
    true
}

/// Whether `node` is a text with nothing in it but white space.
fn is_blank_text(snapshot: &Snapshot, node: NodeId) -> bool {
    snapshot.dom.get(node).is_some_and(|found| {
        let text = found.data().unwrap_or("");
        found.is_text() && text.chars().all(char::is_whitespace)
    })
}

/// Applies table layer background inheritance (`tr` / `thead|tbody|tfoot` / `col` / `colgroup`),
/// `empty-cells: hide`, and CSS 2.1 §17.6.2 `border-collapse: collapse` shared-edge deduplication.
#[allow(clippy::too_many_arguments)]
pub(crate) fn finalize_table(
    snapshot: &Snapshot,
    table: Option<NodeId>,
    table_index: usize,
    rows: u16,
    columns: u16,
    cols: &[ColSpec],
    placed: &[PlacedCellBox],
    units: &Units,
    boxes: &mut [BoxNode],
) {
    if placed.is_empty() || rows == 0 || columns == 0 {
        return;
    }
    propagate_cell_backgrounds(snapshot, cols, placed, boxes);

    let collapsed = table.is_some_and(|t| {
        snapshot
            .style(t, "border-collapse")
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("collapse"))
    });

    // 2. `empty-cells: hide` applies in the separated-borders model (CSS 2.1 §17.6.1.1).
    if !collapsed {
        for cell in placed {
            let Some(node) = cell.node else { continue };
            let hide = snapshot
                .style(node, "empty-cells")
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("hide"));
            if hide && is_empty_cell(snapshot, boxes, cell.box_index, node) {
                let mutable = Rc::make_mut(&mut boxes[cell.box_index].props);
                mutable.paint.background_color = [0.; 4];
                if let Some(extras) = mutable.paint.extras.as_deref_mut() {
                    extras.border = Border::NONE;
                    extras.layers.clear();
                }
            }
        }
        return;
    }

    // 3. Collapsed-borders model (CSS 2.1 §17.6.2): gather initial candidate edges per cell
    //    merged with enclosing `tr` / `row-group` / `col` / `colgroup` borders.
    let nrows = usize::from(rows);
    let ncols = usize::from(columns);
    let mut grid = vec![None; nrows * ncols];
    let mut edges = collect_cell_edges(
        snapshot,
        table,
        cols,
        placed,
        units,
        boxes,
        (&mut grid, nrows, ncols),
    );

    // Resolve horizontal shared borders between row `r` (bottom) and row `r + 1` (top).
    for r in 0..nrows.saturating_sub(1) {
        for c in 0..ncols {
            let (Some(top_i), Some(bot_i)) = (grid[r * ncols + c], grid[(r + 1) * ncols + c])
            else {
                continue;
            };
            if top_i == bot_i {
                continue;
            }
            let winner = resolve_edge(edges[top_i][2], edges[bot_i][0]);
            edges[top_i][2] = winner;
            edges[bot_i][0] = Edge::NONE;
        }
    }

    // Resolve vertical shared borders between col `c` (right) and col `c + 1` (left).
    for r in 0..nrows {
        for c in 0..ncols.saturating_sub(1) {
            let (Some(left_i), Some(right_i)) = (grid[r * ncols + c], grid[r * ncols + c + 1])
            else {
                continue;
            };
            if left_i == right_i {
                continue;
            }
            let winner = resolve_edge(edges[left_i][1], edges[right_i][3]);
            edges[left_i][1] = winner;
            edges[right_i][3] = Edge::NONE;
        }
    }

    // Write deduplicated borders back to cells and clear the table's own outer border so it does
    // not double up with the perimeter cells.
    for (ci, cell) in placed.iter().enumerate() {
        for (side, &edge) in edges[ci].iter().enumerate() {
            set_box_border_side(&mut boxes[cell.box_index].props, side, edge);
        }
    }
    for side in 0..4 {
        set_box_border_side(&mut boxes[table_index].props, side, Edge::NONE);
    }
}

fn propagate_cell_backgrounds(
    snapshot: &Snapshot,
    cols: &[ColSpec],
    placed: &[PlacedCellBox],
    boxes: &mut [BoxNode],
) {
    // 1. Propagate table-layer backgrounds (`row` > `row-group` > `col` > `col-group`) to cells
    //    that have no opaque background or background image layers of their own.
    for cell in placed {
        let paint = &boxes[cell.box_index].props.paint;
        if paint.background_color[3] <= 0. && paint.layers().is_empty() {
            let col_spec = cols.get(usize::from(cell.col));
            let candidates = [
                cell.tr,
                cell.group,
                col_spec.and_then(|c| c.col),
                col_spec.and_then(|c| c.group),
            ];
            for source in candidates.into_iter().flatten() {
                let bg = node_bg(snapshot, source);
                if bg[3] > 0. {
                    Rc::make_mut(&mut boxes[cell.box_index].props)
                        .paint
                        .background_color = bg;
                    break;
                }
            }
        }
    }
}

fn collect_cell_edges(
    snapshot: &Snapshot,
    table: Option<NodeId>,
    cols: &[ColSpec],
    placed: &[PlacedCellBox],
    units: &Units,
    boxes: &[BoxNode],
    (grid, nrows, ncols): (&mut [Option<usize>], usize, usize),
) -> Vec<[Edge; 4]> {
    let mut edges: Vec<[Edge; 4]> = Vec::with_capacity(placed.len());

    let table_border = table.map_or(Border::NONE, |t| read_node_border(snapshot, t, units));

    for (ci, cell) in placed.iter().enumerate() {
        let cell_border = boxes[cell.box_index].props.paint.border().clone();
        let mut sides = [0, 1, 2, 3].map(|s| Edge::from_border(&cell_border, s, 5));

        let r0 = usize::from(cell.row);
        let r1 = (r0 + usize::from(cell.row_span)).min(nrows);
        let c0 = usize::from(cell.col);
        let c1 = (c0 + usize::from(cell.col_span)).min(ncols);
        for r in r0..r1 {
            for c in c0..c1 {
                grid[r * ncols + c] = Some(ci);
            }
        }

        if let Some(tr) = cell.tr {
            let b = read_node_border(snapshot, tr, units);
            sides[0] = resolve_edge(sides[0], Edge::from_border(&b, 0, 4));
            sides[2] = resolve_edge(sides[2], Edge::from_border(&b, 2, 4));
            if c0 == 0 {
                sides[3] = resolve_edge(sides[3], Edge::from_border(&b, 3, 4));
            }
            if c1 == ncols {
                sides[1] = resolve_edge(sides[1], Edge::from_border(&b, 1, 4));
            }
        }
        if let Some(rg) = cell.group {
            let b = read_node_border(snapshot, rg, units);
            if r0 == 0 {
                sides[0] = resolve_edge(sides[0], Edge::from_border(&b, 0, 3));
            }
            if r1 == nrows {
                sides[2] = resolve_edge(sides[2], Edge::from_border(&b, 2, 3));
            }
        }
        if let Some(col_spec) = cols.get(c0) {
            if let Some(col_node) = col_spec.col {
                let b = read_node_border(snapshot, col_node, units);
                sides[3] = resolve_edge(sides[3], Edge::from_border(&b, 3, 2));
                if c1 == c0 + 1 {
                    sides[1] = resolve_edge(sides[1], Edge::from_border(&b, 1, 2));
                }
            }
            if let Some(cg_node) = col_spec.group {
                let b = read_node_border(snapshot, cg_node, units);
                if c0 == 0 {
                    sides[3] = resolve_edge(sides[3], Edge::from_border(&b, 3, 1));
                }
                if c1 == ncols {
                    sides[1] = resolve_edge(sides[1], Edge::from_border(&b, 1, 1));
                }
            }
        }
        // Merge outer table borders onto perimeter cells and suppress duplicate table outer frame.
        if r0 == 0 {
            sides[0] = resolve_edge(sides[0], Edge::from_border(&table_border, 0, 0));
        }
        if c1 == ncols {
            sides[1] = resolve_edge(sides[1], Edge::from_border(&table_border, 1, 0));
        }
        if r1 == nrows {
            sides[2] = resolve_edge(sides[2], Edge::from_border(&table_border, 2, 0));
        }
        if c0 == 0 {
            sides[3] = resolve_edge(sides[3], Edge::from_border(&table_border, 3, 0));
        }
        edges.push(sides);
    }
    edges
}

/// Reads the `border-spacing` column/row gap and table padding (`0` gap when collapsed),
/// resolving `em` units against the table's own `font-size`.
pub(crate) fn table_spacing_and_padding(
    snapshot: &Snapshot,
    table: Option<NodeId>,
    root_font_size: f32,
) -> (f32, f32, Option<[f32; 4]>) {
    let Some(node) = table else {
        return (0., 0., Some([0.; 4]));
    };
    let base_units = Units::new(16., root_font_size, snapshot.viewport);
    let font_size = snapshot
        .style(node, "font-size")
        .and_then(|v| pixels(v, &base_units))
        .unwrap_or(16.);
    let units = Units::new(font_size, root_font_size, snapshot.viewport);
    let spacing = if snapshot
        .style(node, "border-collapse")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("collapse"))
    {
        Vec::new()
    } else {
        let default_spacing = if snapshot.dom.get(node).and_then(|n| n.tag()) == Some("table") {
            "2px"
        } else {
            "0px"
        };
        crate::value::words(
            snapshot
                .style(node, "border-spacing")
                .unwrap_or(default_spacing),
        )
        .into_iter()
        .filter_map(|part| pixels(part, &units))
        .collect()
    };
    let table_style = snapshot.node_style(node);
    let node_padding = |prop: &str| match table_style.and_then(|s| s.get(prop)) {
        None => Some(0.),
        Some(text) => pixels(text, &units),
    };
    let sides = [
        "padding-top",
        "padding-right",
        "padding-bottom",
        "padding-left",
    ]
    .map(node_padding);
    let padding = match sides {
        [Some(t), Some(r), Some(b), Some(l)] => Some([t, r, b, l]),
        _ => None,
    };
    let column_gap = spacing.first().copied().unwrap_or(0.);
    let row_gap = spacing.get(1).copied().unwrap_or(column_gap);
    (column_gap, row_gap, padding)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapse_conflict_resolution_follows_css21_priority() {
        let thin_solid = Edge {
            width: 1.,
            line: BorderLine::Solid,
            color: [0., 0., 0., 1.],
            rank: 5,
        };
        let thick_dashed = Edge {
            width: 3.,
            line: BorderLine::Dashed,
            color: [1., 0., 0., 1.],
            rank: 4,
        };
        let thin_double = Edge {
            width: 1.,
            line: BorderLine::Double,
            color: [0., 0., 1., 1.],
            rank: 5,
        };
        let hidden = Edge {
            width: 0.,
            line: BorderLine::Hidden,
            color: [0.; 4],
            rank: 0,
        };
        // `hidden` beats everything.
        assert_eq!(resolve_edge(thick_dashed, hidden).line, BorderLine::Hidden);
        // Wider border beats narrower border even if style/rank is lower.
        assert_eq!(resolve_edge(thin_solid, thick_dashed), thick_dashed);
        // Equal width: `double` beats `solid`.
        assert_eq!(resolve_edge(thin_solid, thin_double), thin_double);
        // `none` loses to any visible border.
        assert_eq!(resolve_edge(Edge::NONE, thin_solid), thin_solid);
    }
}

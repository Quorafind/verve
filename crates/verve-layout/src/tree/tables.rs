//! The boxes of tables: how the parts of a table become the cells of a grid (CSS 2.1 §17.2.1).

use std::collections::HashSet;
use std::rc::Rc;

use taffy::{LengthPercentage, Size};
use verve_dom::NodeId;

use super::{BoxNode, Builder};
use crate::layout_tree::CellPlacement;
use crate::props::{BoxExtras, BoxProps, Position};
use crate::table::{CellSource, TableParts, TableRowEntry};
use crate::value::{Dim, Units, length_percent, pixels};

/// Where a table cell goes in the grid a table becomes.
#[derive(Clone, Copy)]
pub(super) struct Cell {
    row: u16,
    column: u16,
    row_span: u16,
    column_span: u16,
    /// Whether the cell's width is the least it takes: only where the columns are known.
    fill_width: bool,
}

impl Cell {
    pub(super) fn placement(self) -> CellPlacement {
        CellPlacement {
            row: self.row,
            column: self.column,
            row_span: self.row_span,
            column_span: self.column_span,
        }
    }
}

/// A cell of a table with the row and the row group it is in.
struct PlacedCell {
    source: CellSource,
    slot: Cell,
    tr: Option<NodeId>,
    group: Option<NodeId>,
}

impl Builder<'_> {
    /// A table becomes a grid: a column per cell of the widest row, each cell in the row and
    /// column its place in the table says, `colspan` and `rowspan` as spans.
    pub(super) fn visit_table(&mut self, table: NodeId, index: usize, out: &mut Vec<usize>) {
        let units = Units::new(16., self.root_font_size, self.snapshot.viewport);
        let parts = crate::table::parts_of(self.snapshot, table, &units);
        self.populate_table(Some(table), index, parts, out);
    }

    /// Populates an anonymous `display: table` grid box from orphan table-internal DOM nodes.
    pub(crate) fn populate_anonymous_table(
        &mut self,
        nodes: &[NodeId],
        index: usize,
        out: &mut Vec<usize>,
    ) {
        let units = Units::new(16., self.root_font_size, self.snapshot.viewport);
        let parts = crate::table::parts_among(self.snapshot, nodes, &units);
        self.populate_table(None, index, parts, out);
    }

    fn populate_table(
        &mut self,
        table: Option<NodeId>,
        index: usize,
        mut parts: TableParts,
        out: &mut Vec<usize>,
    ) {
        let units = Units::new(16., self.root_font_size, self.snapshot.viewport);
        let (kept, heights) = self.table_rows(&mut parts, &units);
        let body_rows = u16::try_from(kept.len()).unwrap_or(0);

        let has_captions = !parts.top_captions.is_empty() || !parts.bottom_captions.is_empty();
        let (table_box_index, mut grid_children_storage);
        let grid_out: &mut Vec<usize> = if has_captions {
            let inner_props = crate::table::split_table_wrapper_props(&mut self.boxes[index].props);
            let inner_idx = self.boxes.len();
            self.boxes.push(BoxNode::new(
                table.unwrap_or(self.boxes[index].node),
                inner_props,
                Some(index),
                Some(index),
                [false; 2],
                true,
                None,
            ));
            self.box_children.push(Vec::new());
            table_box_index = inner_idx;
            grid_children_storage = Vec::new();
            &mut grid_children_storage
        } else {
            table_box_index = index;
            grid_children_storage = Vec::new();
            out
        };

        // What the cells of the first row are, before they are put in their places.
        let first_row = kept.first().map(|row| row.cells.clone());
        let (placed, raw_columns) = self.place_cells(kept);
        let columns = raw_columns.max(u16::try_from(parts.cols.len()).unwrap_or(0));
        let sized_cols = self.sized_table_columns(&placed, columns);
        let first_row_widths = crate::table::first_row_column_widths(
            self.snapshot,
            &first_row.unwrap_or_default(),
            columns,
            &units,
            |cell, attr| self.span_of(cell, attr),
        );
        self.style_table(
            table,
            table_box_index,
            columns,
            &sized_cols,
            &parts.cols,
            &first_row_widths,
            &heights,
        );

        let placed_boxes = self.build_table_cells(table, table_box_index, placed, grid_out);
        for aside in parts.asides {
            self.visit(aside, Some(table_box_index), None, grid_out);
        }
        crate::table::finalize_table(
            self.snapshot,
            table,
            table_box_index,
            body_rows,
            columns,
            &parts.cols,
            &placed_boxes,
            &units,
            &mut self.boxes,
        );
        propagate_table_sticky(
            self.snapshot,
            &placed_boxes,
            self.root_font_size,
            &mut self.boxes,
        );

        if has_captions {
            for caption in parts.top_captions {
                self.visit_caption_in_wrapper(caption, index, out);
            }
            self.box_children[table_box_index] = grid_children_storage;
            out.push(table_box_index);
            for caption in parts.bottom_captions {
                self.visit_caption_in_wrapper(caption, index, out);
            }
        }
    }

    fn table_rows(
        &self,
        parts: &mut TableParts,
        units: &Units,
    ) -> (Vec<TableRowEntry>, Vec<RowHeight>) {
        let mut rows = std::mem::take(&mut parts.header_rows);
        let heads = rows.len();
        rows.append(&mut parts.body_rows);
        let bodies = heads..rows.len();
        rows.append(&mut parts.footer_rows);

        let (mut kept, mut heights) = (Vec::with_capacity(rows.len()), Vec::new());
        for (at, row) in rows.into_iter().enumerate() {
            let height = RowHeight {
                is_body: bodies.contains(&at),
                ..self.row_height(&row, units)
            };
            if !row.cells.is_empty() || height.least.is_some() {
                kept.push(row);
                heights.push(height);
            }
        }
        (kept, heights)
    }

    fn build_table_cells(
        &mut self,
        table: Option<NodeId>,
        table_box_index: usize,
        placed: Vec<PlacedCell>,
        grid_out: &mut Vec<usize>,
    ) -> Vec<crate::table::PlacedCellBox> {
        let fill_width = table.is_some_and(|node| {
            self.snapshot
                .style(node, "width")
                .is_some_and(|value| value != "auto")
                || self.snapshot.style(node, "table-layout") == Some("fixed")
        });
        let mut placed_boxes = Vec::with_capacity(placed.len());
        for cell in placed {
            let before_len = grid_out.len();
            let slot = Cell {
                fill_width,
                ..cell.slot
            };
            match &cell.source {
                CellSource::Element(node) => {
                    self.cell = Some(slot);
                    self.visit(*node, Some(table_box_index), None, grid_out);
                    self.cell = None;
                }
                CellSource::Loose(nodes) => {
                    self.make_loose_cell(nodes, slot, table_box_index, grid_out);
                }
            }
            if let Some(&box_index) = grid_out.get(before_len) {
                placed_boxes.push(crate::table::PlacedCellBox {
                    box_index,
                    node: cell.source.element(),
                    row: slot.row.saturating_sub(1),
                    col: slot.column.saturating_sub(1),
                    row_span: slot.row_span,
                    col_span: slot.column_span,
                    tr: cell.tr,
                    group: cell.group,
                });
            }
        }
        placed_boxes
    }

    /// Makes the anonymous cell that holds `nodes`, which are in a table and in no cell.
    fn make_loose_cell(
        &mut self,
        nodes: &[NodeId],
        slot: Cell,
        table_box: usize,
        out: &mut Vec<usize>,
    ) {
        let index = self.boxes.len();
        let table = &self.boxes[table_box];
        self.cell_placements.push((index, slot.placement()));
        self.boxes.push(BoxNode::new(
            table.node,
            BoxProps::anonymous_cell(&table.props),
            Some(table_box),
            Some(table_box),
            [false; 2],
            true,
            None,
        ));
        self.box_children.push(Vec::new());
        self.containers.push((index, false, false));
        let mut children = Vec::new();
        self.build_loose(nodes, index, &mut children);
        self.containers.pop();
        self.box_children[index] = children;
        out.push(index);
    }

    fn visit_caption_in_wrapper(
        &mut self,
        caption: NodeId,
        wrapper_index: usize,
        out: &mut Vec<usize>,
    ) {
        let before = out.len();
        self.visit(caption, Some(wrapper_index), None, out);
        if let Some(&cap_idx) = out.get(before) {
            let props = Rc::make_mut(&mut self.boxes[cap_idx].props);
            let style = props.style_mut();
            if style.size.width.is_auto() {
                // Start at 0px on pass 1 so long caption text never widens shrink-to-fit tables;
                // `sizing::fit_table_captions` expands it to match the inner table box on pass 2.
                style.size.width = taffy::style_helpers::length(0.);
                style.min_size.width = taffy::style_helpers::length(0.);
            }
        }
    }

    /// Which 1-based table columns have at least one single-column cell with an explicit width.
    fn sized_table_columns(&self, placed: &[PlacedCell], columns: u16) -> Vec<bool> {
        let mut sized = vec![false; usize::from(columns.max(1))];
        for cell in placed {
            let slot = cell.slot;
            if slot.column_span == 1
                && let Some(entry) = sized.get_mut(usize::from(slot.column.saturating_sub(1)))
                && (cell.source.element())
                    .and_then(|node| self.snapshot.style(node, "width"))
                    .is_some_and(|v| !v.trim().eq_ignore_ascii_case("auto"))
            {
                *entry = true;
            }
        }
        sized
    }

    /// Where each cell of `rows` goes, and how many columns the table has.
    fn place_cells(&self, rows: Vec<TableRowEntry>) -> (Vec<PlacedCell>, u16) {
        let mut occupied: HashSet<(u16, u16)> = HashSet::new();
        let mut columns = 0_u16;
        let mut placed = Vec::new();
        for (row, entry) in (0_u16..).zip(rows) {
            let mut column = 1_u16;
            for source in entry.cells {
                while occupied.contains(&(row, column)) {
                    column += 1;
                }
                let column_span = self.span_of(&source, "colspan");
                let row_span = self.span_of(&source, "rowspan");
                occupy(&mut occupied, (row, column), (row_span, column_span));
                let slot = Cell {
                    row: row + 1,
                    column,
                    row_span,
                    column_span,
                    fill_width: false,
                };
                placed.push(PlacedCell {
                    source,
                    slot,
                    tr: entry.row,
                    group: entry.group,
                });
                column += column_span;
                columns = columns.max(column - 1);
            }
        }
        (placed, columns)
    }

    fn row_height(&self, row: &TableRowEntry, units: &Units) -> RowHeight {
        let said = |node| self.snapshot.style(node, "height").map(str::trim);
        let least = (row.row.and_then(said))
            .and_then(|height| pixels(height, units))
            .filter(|height| *height > 0.);
        let cells = (row.cells.iter())
            .filter(|cell| self.span_of(cell, "rowspan") == 1)
            .filter_map(CellSource::element);
        let mut height = RowHeight {
            least,
            is_fixed: least.is_some(),
            share: None,
            is_body: false,
        };
        for said in row.row.into_iter().chain(cells).filter_map(said) {
            let share = said.strip_suffix('%').and_then(|share| share.parse().ok());
            if let Some(share) = share.map(|share: f32| share / 100.) {
                height.share = Some(height.share.map_or(share, |most| most.max(share)));
            } else if !height.is_fixed {
                height.is_fixed = pixels(said, units).is_some_and(|height| height > 0.);
            }
        }
        height
    }

    fn span_of(&self, cell: &CellSource, attribute: &str) -> u16 {
        (cell.element())
            .and_then(|cell| self.snapshot.dom.get(cell))
            .and_then(|node| node.attr(attribute))
            .and_then(|value| value.trim().parse::<u16>().ok())
            .map_or(1, |span| span.clamp(1, 1000))
    }

    /// Gives a table its columns, rows, and the gap between its cells (`border-spacing`, none
    /// when the borders collapse or for anonymous tables).
    #[allow(clippy::too_many_arguments)]
    fn style_table(
        &mut self,
        table: Option<NodeId>,
        index: usize,
        columns: u16,
        sized_cols: &[bool],
        cols: &[crate::table::ColSpec],
        first_row_widths: &[Option<crate::value::Dim>],
        heights: &[RowHeight],
    ) {
        let (column_gap, row_gap, padding) =
            crate::table::table_spacing_and_padding(self.snapshot, table, self.root_font_size);
        let fixed_layout =
            table.is_some_and(|n| self.snapshot.style(n, "table-layout") == Some("fixed"));
        let style = Rc::make_mut(&mut self.boxes[index].props).style_mut();
        style.box_sizing = taffy::BoxSizing::BorderBox;
        if let Some([top, right, bottom, left]) = padding {
            style.padding = taffy::Rect {
                top: LengthPercentage::length(top + row_gap),
                right: LengthPercentage::length(right + column_gap),
                bottom: LengthPercentage::length(bottom + row_gap),
                left: LengthPercentage::length(left + column_gap),
            };
        }
        style.grid_template_columns =
            crate::table::column_tracks(columns, sized_cols, cols, first_row_widths, fixed_layout);
        let auto = taffy::Dimension::auto();
        let is_high = style.size.height != auto || style.min_size.height != auto;
        if heights.iter().any(RowHeight::is_said)
            || is_high && heights.windows(2).any(|pair| pair[0] != pair[1])
        {
            style.grid_template_rows = row_tracks(heights);
        }
        style.gap = Size {
            width: LengthPercentage::length(column_gap),
            height: LengthPercentage::length(row_gap),
        };
    }
}

/// What is said of the height of a row, by itself or by the cells in it alone.
#[derive(Clone, Copy, Default, PartialEq)]
struct RowHeight {
    /// The pixels it says of itself.
    least: Option<f32>,
    /// The share of the table's height it or a cell of it says.
    share: Option<f32>,
    /// Whether it or a cell of it says any pixels.
    is_fixed: bool,
    /// Whether it is not in a header or a footer.
    is_body: bool,
}

impl RowHeight {
    fn is_said(&self) -> bool {
        self.is_fixed || self.share.is_some()
    }
}

/// The tracks of a table's rows. What a table is higher than its rows goes to those of its bodies
/// before those of its header and footer, and of these to the ones that say no height, or to all
/// when each says one (CSS Tables 3 §4.6.1).
fn row_tracks(heights: &[RowHeight]) -> Vec<taffy::GridTemplateComponent<String>> {
    use taffy::style_helpers::{auto, length, max_content, minmax, percent};

    let has_bodies = heights.iter().any(|height| height.is_body);
    let may_grow = |height: &RowHeight| height.is_body || !has_bodies;
    let has_free = (heights.iter()).any(|height| may_grow(height) && !height.is_said());
    let track = |height: &RowHeight| {
        let least = height.least.map_or(auto(), length);
        let most = match height.share {
            Some(share) => percent(share),
            None if may_grow(height) && !(height.is_fixed && has_free) => auto(),
            None => max_content(),
        };
        taffy::GridTemplateComponent::Single(minmax(least, most))
    };
    heights.iter().map(track).collect()
}

/// Marks the cells a spanning cell covers, `(row, column)` first, as taken.
fn occupy(taken: &mut HashSet<(u16, u16)>, from: (u16, u16), spans: (u16, u16)) {
    for r in 0..spans.0 {
        for c in 0..spans.1 {
            taken.insert((from.0 + r, from.1 + c));
        }
    }
}

pub(super) fn place_cell(props: &mut Rc<BoxProps>, cell: Cell) {
    // A cell's `width` and `height` are the least it takes: it grows to its column and its row
    // (Electron 39.8.10: a 50px cell under a 56px one is 56 wide).
    let auto = taffy::Dimension::auto();
    let cur = props.style();
    let move_w = cell.fill_width && cur.size.width != auto;
    let move_h = cur.size.height != auto;
    if move_w || move_h {
        let style = Rc::make_mut(props).style_mut();
        if move_w {
            style.min_size.width = std::mem::replace(&mut style.size.width, auto);
        }
        if move_h {
            let height = std::mem::replace(&mut style.size.height, auto);
            // A share is of the table's height, and its row has that already.
            if height.into_raw().tag() == taffy::CompactLength::LENGTH_TAG {
                style.min_size.height = height;
            }
        }
    }
}

/// Propagates `position: sticky` (along with its `top`/`right`/`bottom`/`left` insets, `z-index`,
/// and owning row/section `sticky_group`) from `<tr>` / `<thead>` / `<tbody>` / `<tfoot>` onto
/// their cell boxes, since table rows and row groups do not emit wrapper boxes in `BoxTree`.
fn propagate_table_sticky(
    snapshot: &verve_dom::Snapshot,
    placed: &[crate::table::PlacedCellBox],
    root_font_size: f32,
    boxes: &mut [BoxNode],
) {
    for cell in placed {
        if boxes[cell.box_index].props.position == Position::Sticky {
            continue;
        }
        let sticky_owner = [cell.tr, cell.group].into_iter().flatten().find(|&anc| {
            snapshot
                .style(anc, "position")
                .is_some_and(|p| Position::parse(p) == Position::Sticky)
        });
        let Some(owner) = sticky_owner else {
            continue;
        };
        let mut units = Units::new(16., root_font_size, snapshot.viewport);
        if let Some(fs) = snapshot
            .style(owner, "font-size")
            .and_then(|t| pixels(t, &units))
        {
            units.font_size = fs;
        }
        let insets = ["top", "right", "bottom", "left"].map(|side| {
            snapshot
                .style(owner, side)
                .and_then(|t| length_percent(t, &units))
                .filter(|dim| !matches!(dim, Dim::Auto))
        });
        let z_index = snapshot
            .style(owner, "z-index")
            .and_then(|t| t.trim().parse().ok());
        let props = Rc::make_mut(&mut boxes[cell.box_index].props);
        props.position = Position::Sticky;
        if props.z_index.is_none() {
            props.z_index = z_index;
        }
        let extras = props
            .extras
            .get_or_insert_with(|| Box::new(BoxExtras::default()));
        extras.sticky = insets;
        extras.sticky_group = Some(owner);
    }
}

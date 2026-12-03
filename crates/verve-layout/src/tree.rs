//! From the document to boxes: which elements make a box, which box each one sits in, and what
//! taffy is given.
//!
//! The boxes follow the flat tree (a shadow host's shadow root, a slot's assigned nodes). An
//! element with `display: none` and its subtree make no box; `contents`, an inline element and
//! the rows and row groups of a table make none of their own and their children stand in their
//! place. A block whose content is inline (text, inline elements, atomic inlines) is a leaf that
//! lays its lines out (see `crate::inline` and `flow.rs`); text makes no box of its own.
//!
//! Every box has two parents. Its *flat parent* is the box it is painted inside, which fixes the
//! stacking order. Its *layout parent* is the box taffy lays it out in, which differs for an
//! absolute or fixed box: it hangs under its containing block (taffy only knows its parent), and
//! a stand-in with the same insets stays under the flat parent to find where the box would have
//! stood, for the insets the style leaves `auto` on both sides.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use taffy::style_helpers::{auto, length};
use taffy::{LengthPercentage, Size};
use verve_dom::css::initial_value;
use verve_dom::{NodeId, Snapshot};

use crate::cache::{LayoutCache, is_cacheable_box};
use crate::fonts::FontRegistry;
use crate::grid::Areas;
use crate::inline::{Ifc, InlineLayout, Parts};
use crate::layout_tree::LayoutTree;
use crate::marker::Marker;
use crate::measure::TextMeasurer;
use crate::props::{BoxProps, Display, Follow, Position, ReadContext, effective_display, read};
use crate::value::{Units, pixels, words};

/// One box of the page.
pub(crate) struct BoxNode {
    pub node: NodeId,
    pub props: BoxProps,
    pub taffy: taffy::NodeId,
    /// The box taffy lays this one out in; `None` is the initial containing block.
    pub parent: Option<usize>,
    /// The box this one is painted inside, in the flat tree.
    pub flat_parent: Option<usize>,
    /// The boxes painted inside this one, in tree order (`order` applied for flex and grid).
    pub children: Vec<usize>,
    /// Where the box would be without its insets, for an absolute box laid out elsewhere.
    pub ghost: Option<taffy::NodeId>,
    /// Which axes (x, y) take their position from the ghost.
    pub follows_ghost: [bool; 2],
    /// A box that holds a run of inline content beside block boxes: it stands for no element
    /// (`node` is the element it is in) and draws nothing.
    pub anonymous: bool,
    /// An atomic inline: a box in a line, laid out on its own and placed by the line.
    pub atomic: bool,
    /// The element a generated box (`::before`, `::after`) is made for: `node` is the id of the
    /// box (see `verve_dom::dom::pseudo_node`), and what the pointer hits there is this element.
    pub pseudo_of: Option<NodeId>,
}

impl BoxNode {
    /// Whether layout changes this box's taffy style from the one its props say (a percentage
    /// padding or a size that follows what it holds, or a position that follows its ghost):
    /// such a box keeps its own copy of the style, to put back. Every other box's taffy style is
    /// the one read, and the box keeps none.
    pub(crate) fn settled(&self) -> bool {
        self.props.padding_percent != [None; 2]
            || self.props.follow != Follow::Nothing
            || self.follows_ghost != [false; 2]
            || self.props.position.is_out_of_flow()
            || self.props.intrinsic_width.is_some()
            || self.props.calcs.is_some()
            || self.props.anchor.is_some()
            || self.props.subgrid != [false; 2]
            || self.props.multicol.is_some()
    }

    /// Lets go of the box's copy of its style when taffy's is the same.
    pub(crate) fn shed_style(&mut self) {
        if !self.settled() {
            self.props.style = None;
        }
    }
}

impl BoxTree {
    /// The style of box `index` as it was read: its own copy, or else taffy's, which is the same
    /// for a box that keeps none.
    pub(crate) fn style_of(&self, index: usize) -> Option<&taffy::Style> {
        let node = &self.boxes[index];
        node.props
            .style
            .as_deref()
            .or_else(|| self.taffy.style(node.taffy).ok())
    }
}

/// An atomic inline, for the sizing that takes place before the lines are laid out.
pub(crate) struct AtomRef {
    pub box_index: usize,
    /// The box of the inline formatting context the atom is in.
    pub holder: usize,
    /// Its place among that context's atoms.
    pub slot: usize,
    /// How deep in the tree: the deepest are sized first.
    pub depth: usize,
}

/// The boxes of a page, in an order where a parent always comes before its children.
pub(crate) struct BoxTree {
    pub boxes: Vec<BoxNode>,
    /// The tree taffy lays out; a block of inline content is a leaf holding its [`Ifc`].
    pub taffy: LayoutTree<Ifc>,
    /// The initial containing block: the viewport at the origin.
    pub root: taffy::NodeId,
    pub viewport: (f32, f32),
    /// The box of the root element.
    pub html: Option<usize>,
    /// The box of `<body>`, whose background the page may take over.
    pub body: Option<usize>,
    pub by_node: HashMap<NodeId, usize>,
    /// How many style values fell back to their initial value.
    pub unsupported: u32,
    /// Every atomic inline.
    pub atoms: Vec<AtomRef>,
    /// The boxes that hold inline content, in tree order.
    pub holders: Vec<usize>,
    /// The lines of each holder, once laid out (see `atoms.rs`).
    pub inline: Vec<Option<Arc<InlineLayout>>>,
    /// Where each atomic inline is in its holder's content box.
    pub atom_at: Vec<Option<[f32; 2]>>,
    /// Whether any box floats. Taffy's cache is keyed by a node's inputs and not by the float
    /// context it is laid out in, so a hit skips placing the floats inside it: boxes participating
    /// in a BFC that contains a float (`float_bfc_nodes`) are dirtied before re-running layout.
    pub floats: bool,
    /// Box indices belonging to any BFC that contains a float, dirtied before subsequent layouts
    /// instead of invalidating unrelated flex/grid/BFC subtrees.
    pub float_bfc_nodes: Vec<usize>,
    /// Whether `hoist_floats` reordered any Taffy children in this tree.
    pub hoisted: bool,
    /// Whether the tree was laid out once.
    pub laid_once: bool,
    /// For each atomic inline, the room (`avail`) it was last sized for, once it was: an atom
    /// whose taffy root has not been made dirty since, offered the same room, is as it was.
    pub atom_sized: Vec<Option<(Option<f32>, Option<f32>)>>,
    /// The `outside` list markers, by the box of their item: painted by it, in no line.
    pub markers: HashMap<usize, Marker>,
    /// Box indices of elements currently in the HTML Top Layer, bottom to top.
    pub top_layer: Vec<usize>,
}

/// Where a table cell goes in the grid a table becomes.
#[derive(Clone, Copy)]
struct Cell {
    row: u16,
    column: u16,
    row_span: u16,
    column_span: u16,
    /// Whether the cell's width is the least it takes: only where the columns are known.
    fill_width: bool,
}

#[derive(Clone, Copy)]
enum TableSection {
    Header,
    Body,
    Footer,
}

type TableRowEntry = (Option<NodeId>, Vec<NodeId>);

#[derive(Default)]
struct TableParts {
    header_rows: Vec<TableRowEntry>,
    body_rows: Vec<TableRowEntry>,
    footer_rows: Vec<TableRowEntry>,
    top_captions: Vec<NodeId>,
    bottom_captions: Vec<NodeId>,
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

pub(crate) struct Builder<'a> {
    pub snapshot: &'a Snapshot,
    pub root_font_size: f32,
    pub boxes: Vec<BoxNode>,
    /// The ancestors that can contain absolute boxes, innermost last: a box, whether it is
    /// positioned and whether it has a transform.
    pub containers: Vec<(usize, bool, bool)>,
    cell: Option<Cell>,
    pub unsupported: u32,
    pub measurer: Arc<dyn TextMeasurer>,
    pub fonts: &'a FontRegistry,
    pub cache: &'a mut LayoutCache,
    /// The inline content of the boxes that hold it, by box.
    pub ifcs: Vec<(usize, Parts)>,
    /// The `outside` list markers, by box.
    pub markers: Vec<(usize, Marker)>,
    /// Current CSS `open-quote` / `close-quote` nesting depth.
    pub quote_depth: usize,
}

/// The boxes of the document and a taffy tree holding their styles, ready to be laid out. Text is
/// measured with `measurer`; `fonts` are the faces the page registered.
pub(crate) fn build(
    snapshot: &Snapshot,
    measurer: &Arc<dyn TextMeasurer>,
    fonts: &FontRegistry,
    cache: &mut LayoutCache,
) -> BoxTree {
    let root_font_size = root_font_size(snapshot);
    cache.prepare(snapshot.viewport, root_font_size, fonts.generation());
    let mut builder = Builder {
        snapshot,
        root_font_size,
        boxes: Vec::new(),
        containers: Vec::new(),
        cell: None,
        unsupported: 0,
        measurer: measurer.clone(),
        fonts,
        cache,
        ifcs: Vec::new(),
        markers: Vec::new(),
        quote_depth: 0,
    };
    let mut top = Vec::new();
    builder.visit(snapshot.dom.html, None, None, &mut top);
    builder.finish(snapshot.viewport)
}

impl<'a> Builder<'a> {
    /// A builder with no boxes, for reading again what an existing box holds (see
    /// `Builder::reread_inline`).
    pub(crate) fn scratch(
        snapshot: &'a Snapshot,
        measurer: &Arc<dyn TextMeasurer>,
        fonts: &'a FontRegistry,
        cache: &'a mut LayoutCache,
    ) -> Self {
        let root_font_size = root_font_size(snapshot);
        cache.prepare(snapshot.viewport, root_font_size, fonts.generation());
        Self {
            snapshot,
            root_font_size,
            boxes: Vec::new(),
            containers: Vec::new(),
            cell: None,
            unsupported: 0,
            measurer: measurer.clone(),
            fonts,
            cache,
            ifcs: Vec::new(),
            markers: Vec::new(),
            quote_depth: 0,
        }
    }

    /// Reads `BoxProps` for `node` using `self.cache` when the node's props depend purely on its
    /// interned `Arc<Style>` and layout context.
    pub(crate) fn read_box_props(
        &mut self,
        node: NodeId,
        areas: Option<&Areas>,
        blockify: bool,
        in_grid: bool,
    ) -> BoxProps {
        let tag = self.snapshot.dom.get(node).and_then(|n| n.tag());
        if let Some(arc) = self.snapshot.node_style_arc(node)
            && !self.snapshot.dom.is_in_top_layer(node)
            && is_cacheable_box(tag, arc, areas)
        {
            let initial = Display::parse(initial_value("display", tag).unwrap_or("inline"));
            if let Some(cached) = self.cache.get_props(arc, initial, blockify, in_grid) {
                return cached;
            }
            let props = read_props(
                self.snapshot,
                &*self.measurer,
                self.root_font_size,
                node,
                (areas, blockify, in_grid),
            );
            self.cache
                .insert_props(arc, initial, blockify, in_grid, &props);
            return props;
        }
        read_props(
            self.snapshot,
            &*self.measurer,
            self.root_font_size,
            node,
            (areas, blockify, in_grid),
        )
    }
}

/// What layout and painting read of the element `node`: the style read, the form control's own
/// sizes put in, and a `<slot>` that no style names given `display: contents`. `areas` are the
/// grid areas of the box it is an item of, and `flex` is whether that box is a flex or grid
/// container.
pub(crate) fn read_props(
    snapshot: &Snapshot,
    measurer: &dyn TextMeasurer,
    root_font_size: f32,
    node: NodeId,
    (areas, flex, in_grid): (Option<&Areas>, bool, bool),
) -> BoxProps {
    let _tag = verve::alloc_tag::scope(verve::alloc_tag::PROPS);
    let context = ReadContext {
        snapshot,
        root_font_size,
        parent_areas: areas,
        blockify: flex,
        in_grid,
    };
    let mut props = read(&context, node);
    crate::controls::adjust(snapshot, measurer, node, &mut props, flex);
    let is_slot = snapshot.dom.get(node).and_then(|n| n.tag()) == Some("slot");
    if is_slot && snapshot.style(node, "display").is_none() {
        props.display = Display::Contents;
    }
    props
}

/// The font size of the root element, which `rem` is.
pub(crate) fn root_font_size(snapshot: &Snapshot) -> f32 {
    snapshot
        .style(snapshot.dom.html, "font-size")
        .and_then(|text| pixels(text, &Units::new(16., 16., snapshot.viewport)))
        .unwrap_or(16.)
}

impl Builder<'_> {
    /// Makes the boxes for `node`, appended to `out`: none for text, `display: none` and the
    /// like, one for an ordinary element, and its children's for a transparent one.
    fn visit(
        &mut self,
        node: NodeId,
        parent: Option<usize>,
        areas: Option<&Areas>,
        out: &mut Vec<usize>,
    ) {
        let Some(found) = self.snapshot.dom.get(node) else {
            return;
        };
        if !found.is_element() {
            return;
        }
        let container = parent.map(|p| self.boxes[p].props.display);
        let flex = container.is_some_and(Display::is_flex_or_grid);
        let display = effective_display(self.snapshot, node, flex);
        if display.is_transparent() {
            self.visit_children(node, parent, areas, out);
            return;
        }
        if !display.has_box() {
            return;
        }
        let in_grid = matches!(container, Some(Display::Grid | Display::InlineGrid));
        let props = self.read_box_props(node, areas, flex, in_grid);
        self.unsupported += props.unsupported;
        self.make_box(node, props, parent, out);
    }

    pub(crate) fn visit_children(
        &mut self,
        node: NodeId,
        parent: Option<usize>,
        areas: Option<&Areas>,
        out: &mut Vec<usize>,
    ) {
        for child in self.snapshot.dom.flat_children(node) {
            self.visit(child, parent, areas, out);
        }
    }

    pub(crate) fn make_box(
        &mut self,
        node: NodeId,
        mut props: BoxProps,
        parent: Option<usize>,
        out: &mut Vec<usize>,
    ) {
        if let Some(cell) = self.cell.take() {
            place_cell(&mut props, cell);
        }
        let index = self.boxes.len();
        let layout_parent = self.layout_parent(&props, parent);
        let ghost_axes = ghost_axes(&props, parent != layout_parent);
        self.boxes.push(BoxNode {
            node,
            taffy: taffy::NodeId::new(0),
            parent: layout_parent,
            flat_parent: parent,
            children: Vec::new(),
            ghost: None,
            follows_ghost: ghost_axes,
            anonymous: false,
            atomic: false,
            pseudo_of: self.snapshot.pseudo_source(node).map(|(source, _)| source),
            props,
        });
        let props = &self.boxes[index].props;
        let display = props.display;
        let areas = props.grid_areas.clone();
        let container = (index, props.position.is_positioned(), props.contains_fixed);
        self.containers.push(container);
        let mut children = Vec::new();
        if display == Display::Table {
            self.visit_table(node, index, &mut children);
        } else {
            let areas = (!areas.is_empty()).then_some(&areas);
            self.build_content(node, index, areas, &mut children);
        }
        self.containers.pop();
        if self.boxes[index].props.display.is_flex_or_grid() {
            let boxes = &self.boxes;
            children.sort_by_key(|child| boxes[*child].props.order);
        }
        self.boxes[index].children = children;
        if display == Display::ListItem
            && let Some(marker) = self.outside_marker(node)
        {
            self.markers.push((index, marker));
        }
        out.push(index);
    }

    /// The box taffy lays a box out in: its flat parent, except for an absolute box (its
    /// containing block: the nearest positioned or transformed ancestor) and a fixed box (the
    /// nearest transformed one, else the viewport).
    fn layout_parent(&self, props: &BoxProps, flat_parent: Option<usize>) -> Option<usize> {
        if props.top_layer {
            return None;
        }
        let nearest = |wants: fn(&(usize, bool, bool)) -> bool| {
            self.containers
                .iter()
                .rev()
                .find(|entry| wants(entry))
                .map(|entry| entry.0)
        };
        match props.position {
            Position::Absolute => {
                nearest(|(_, positioned, transformed)| *positioned || *transformed)
            }
            Position::Fixed => nearest(|(_, _, transformed)| *transformed),
            _ => flat_parent,
        }
    }

    /// A table becomes a grid: a column per cell of the widest row, each cell in the row and
    /// column its place in the table says, `colspan` and `rowspan` as spans.
    fn visit_table(&mut self, table: NodeId, index: usize, out: &mut Vec<usize>) {
        let mut parts = TableParts::default();
        let children = self.snapshot.dom.flat_children(table);
        self.collect_table_nodes(&children, TableSection::Body, &mut parts);
        self.populate_table(Some(table), index, parts, out);
    }

    /// Populates an anonymous `display: table` grid box from orphan table-internal DOM nodes.
    pub(crate) fn populate_anonymous_table(
        &mut self,
        nodes: &[NodeId],
        index: usize,
        out: &mut Vec<usize>,
    ) {
        let mut parts = TableParts::default();
        self.collect_table_nodes(nodes, TableSection::Body, &mut parts);
        self.populate_table(None, index, parts, out);
    }

    fn populate_table(
        &mut self,
        table: Option<NodeId>,
        index: usize,
        mut parts: TableParts,
        out: &mut Vec<usize>,
    ) {
        let mut rows = parts.header_rows;
        rows.append(&mut parts.body_rows);
        rows.append(&mut parts.footer_rows);

        let units = Units::new(16., self.root_font_size, self.snapshot.viewport);
        let kept: Vec<(Vec<NodeId>, Option<f32>)> = rows
            .into_iter()
            .map(|(tr, cells)| {
                let height = tr.and_then(|tr| {
                    self.snapshot
                        .style(tr, "height")
                        .and_then(|value| pixels(value, &units))
                        .filter(|h| *h > 0.)
                });
                (cells, height)
            })
            .filter(|(cells, height)| !cells.is_empty() || height.is_some())
            .collect();

        let top_n = u16::try_from(parts.top_captions.len()).unwrap_or(0);
        let bottom_n = u16::try_from(parts.bottom_captions.len()).unwrap_or(0);
        let (placed, columns) = self.place_cells(&kept, top_n);
        let sized_cols = self.sized_table_columns(&placed, columns);
        let row_mins: Vec<Option<f32>> = kept.iter().map(|(_, h)| *h).collect();
        self.style_table(
            table,
            index,
            columns,
            &sized_cols,
            (top_n, bottom_n),
            &row_mins,
        );

        for (i, caption) in parts.top_captions.into_iter().enumerate() {
            self.visit_caption(caption, index, i as u16 + 1, columns, out);
        }
        let fill_width = table.is_some_and(|node| {
            self.snapshot
                .style(node, "width")
                .is_some_and(|value| value != "auto")
                || self.snapshot.style(node, "table-layout") == Some("fixed")
        });
        for (cell, slot) in placed {
            self.cell = Some(Cell { fill_width, ..slot });
            self.visit(cell, Some(index), None, out);
            self.cell = None;
        }
        let body_rows = u16::try_from(kept.len()).unwrap_or(0);
        for (i, caption) in parts.bottom_captions.into_iter().enumerate() {
            self.visit_caption(
                caption,
                index,
                top_n + body_rows + i as u16 + 1,
                columns,
                out,
            );
        }
    }

    fn visit_caption(
        &mut self,
        caption: NodeId,
        table_index: usize,
        row: u16,
        columns: u16,
        out: &mut Vec<usize>,
    ) {
        self.cell = Some(Cell {
            row,
            column: 1,
            row_span: 1,
            column_span: columns.max(1),
            fill_width: false,
        });
        self.visit(caption, Some(table_index), None, out);
        self.cell = None;
    }

    /// Which 1-based table columns have at least one single-column cell with an explicit width.
    fn sized_table_columns(&self, placed: &[(NodeId, Cell)], columns: u16) -> Vec<bool> {
        let mut sized = vec![false; usize::from(columns.max(1))];
        for (cell, slot) in placed {
            if slot.column_span == 1
                && let Some(entry) = sized.get_mut(usize::from(slot.column.saturating_sub(1)))
                && self
                    .snapshot
                    .style(*cell, "width")
                    .is_some_and(|v| !v.trim().eq_ignore_ascii_case("auto"))
            {
                *entry = true;
            }
        }
        sized
    }

    /// Where each cell of `rows` goes, `offset` rows down, and how many columns the table has.
    fn place_cells(
        &self,
        rows: &[(Vec<NodeId>, Option<f32>)],
        offset: u16,
    ) -> (Vec<(NodeId, Cell)>, u16) {
        let mut occupied: HashSet<(u16, u16)> = HashSet::new();
        let mut columns = 0_u16;
        let mut placed = Vec::new();
        for (row, (cells, _)) in (0_u16..).zip(rows) {
            let mut column = 1_u16;
            for cell in cells {
                while occupied.contains(&(row, column)) {
                    column += 1;
                }
                let column_span = self.span_of(*cell, "colspan");
                let row_span = self.span_of(*cell, "rowspan");
                occupy(&mut occupied, (row, column), (row_span, column_span));
                let slot = Cell {
                    row: row + 1 + offset,
                    column,
                    row_span,
                    column_span,
                    fill_width: false,
                };
                placed.push((*cell, slot));
                column += column_span;
                columns = columns.max(column - 1);
            }
        }
        (placed, columns)
    }

    fn span_of(&self, cell: NodeId, attribute: &str) -> u16 {
        self.snapshot
            .dom
            .get(cell)
            .and_then(|node| node.attr(attribute))
            .and_then(|value| value.trim().parse::<u16>().ok())
            .map_or(1, |span| span.clamp(1, 1000))
    }

    /// Collects rows into visual header/body/footer buckets, wraps bare cells into anonymous rows,
    /// and classifies captions into top/bottom by `caption-side`.
    fn collect_table_nodes(&self, nodes: &[NodeId], section: TableSection, parts: &mut TableParts) {
        let mut orphan_cells: Vec<NodeId> = Vec::new();
        let flush_orphans = |cells: &mut Vec<NodeId>, parts: &mut TableParts| {
            if !cells.is_empty() {
                parts.bucket(section).push((None, std::mem::take(cells)));
            }
        };
        for &child in nodes {
            match self.display_of(child) {
                Display::TableHeaderGroup => {
                    flush_orphans(&mut orphan_cells, parts);
                    let kids = self.snapshot.dom.flat_children(child);
                    self.collect_table_nodes(&kids, TableSection::Header, parts);
                }
                Display::TableRowGroup => {
                    flush_orphans(&mut orphan_cells, parts);
                    let kids = self.snapshot.dom.flat_children(child);
                    self.collect_table_nodes(&kids, TableSection::Body, parts);
                }
                Display::TableFooterGroup => {
                    flush_orphans(&mut orphan_cells, parts);
                    let kids = self.snapshot.dom.flat_children(child);
                    self.collect_table_nodes(&kids, TableSection::Footer, parts);
                }
                Display::TableRow => {
                    flush_orphans(&mut orphan_cells, parts);
                    let cells = self
                        .snapshot
                        .dom
                        .flat_children(child)
                        .into_iter()
                        .filter(|cell| self.display_of(*cell) == Display::TableCell)
                        .collect();
                    parts.bucket(section).push((Some(child), cells));
                }
                Display::TableCell => orphan_cells.push(child),
                Display::TableCaption => {
                    flush_orphans(&mut orphan_cells, parts);
                    let bottom = self
                        .snapshot
                        .style(child, "caption-side")
                        .is_some_and(|v| v.trim().eq_ignore_ascii_case("bottom"));
                    if bottom {
                        parts.bottom_captions.push(child);
                    } else {
                        parts.top_captions.push(child);
                    }
                }
                _ => {}
            }
        }
        flush_orphans(&mut orphan_cells, parts);
    }

    fn display_of(&self, node: NodeId) -> Display {
        let tag = self.snapshot.dom.get(node).and_then(|n| n.tag());
        Display::parse(
            self.snapshot
                .style(node, "display")
                .or_else(|| verve_dom::css::initial_value("display", tag))
                .unwrap_or("inline"),
        )
    }

    /// Gives a table its columns, rows, and the gap between its cells (`border-spacing`, none
    /// when the borders collapse or for anonymous tables).
    fn style_table(
        &mut self,
        table: Option<NodeId>,
        index: usize,
        columns: u16,
        sized_cols: &[bool],
        (top_captions, bottom_captions): (u16, u16),
        row_mins: &[Option<f32>],
    ) {
        let (column_gap, row_gap, padding) = self.table_spacing_and_padding(table);
        let style = self.boxes[index].props.style_mut();
        style.box_sizing = taffy::BoxSizing::BorderBox;
        if let Some([top, right, bottom, left]) = padding {
            style.padding = taffy::Rect {
                top: LengthPercentage::length(top + row_gap),
                right: LengthPercentage::length(right + column_gap),
                bottom: LengthPercentage::length(bottom + row_gap),
                left: LengthPercentage::length(left + column_gap),
            };
        }
        let col_count = usize::from(columns.max(1));
        let any_sized = sized_cols.iter().take(col_count).any(|&s| s);
        let any_unsized = sized_cols.iter().take(col_count).any(|&s| !s);
        style.grid_template_columns = (0..col_count)
            .map(|col| {
                let track =
                    if any_sized && any_unsized && sized_cols.get(col).copied().unwrap_or(false) {
                        taffy::style_helpers::minmax(
                            taffy::style_helpers::min_content(),
                            taffy::style_helpers::max_content(),
                        )
                    } else {
                        taffy::style_helpers::auto()
                    };
                taffy::GridTemplateComponent::Single(track)
            })
            .collect();
        if row_mins.iter().any(Option::is_some) {
            let cap_total = usize::from(top_captions) + usize::from(bottom_captions);
            let mut rows = Vec::with_capacity(row_mins.len() + cap_total);
            for _ in 0..top_captions {
                rows.push(taffy::GridTemplateComponent::Single(
                    taffy::style_helpers::auto(),
                ));
            }
            for min_h in row_mins {
                let track = match min_h {
                    Some(h) => taffy::style_helpers::minmax(
                        taffy::style_helpers::length(*h),
                        taffy::style_helpers::auto(),
                    ),
                    None => taffy::style_helpers::auto(),
                };
                rows.push(taffy::GridTemplateComponent::Single(track));
            }
            for _ in 0..bottom_captions {
                rows.push(taffy::GridTemplateComponent::Single(
                    taffy::style_helpers::auto(),
                ));
            }
            style.grid_template_rows = rows;
        }
        style.gap = Size {
            width: LengthPercentage::length(column_gap),
            height: LengthPercentage::length(row_gap),
        };
    }

    fn table_spacing_and_padding(&self, table: Option<NodeId>) -> (f32, f32, Option<[f32; 4]>) {
        let Some(node) = table else {
            return (0., 0., Some([0.; 4]));
        };
        let units = Units::new(16., self.root_font_size, self.snapshot.viewport);
        let spacing = if self.snapshot.style(node, "border-collapse") == Some("collapse") {
            Vec::new()
        } else {
            words(self.snapshot.style(node, "border-spacing").unwrap_or("2px"))
                .into_iter()
                .filter_map(|part| pixels(part, &units))
                .collect()
        };
        let table_style = self.snapshot.node_style(node);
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

    /// Creates the taffy nodes and joins them as the boxes are joined.
    fn finish(mut self, viewport: (f32, f32)) -> BoxTree {
        // Room for every node at once (a box, a ghost for the ones that follow one, the root):
        // the tree's tables grow by doubling otherwise, which leaves up to half of each unused and
        // holds the old and the new table together while one grows.
        let ghosts = self
            .boxes
            .iter()
            .filter(|node| node.follows_ghost != [false; 2])
            .count();
        let mut taffy: LayoutTree<Ifc> = LayoutTree::with_capacity(self.boxes.len() + ghosts + 1);
        taffy.disable_rounding();
        let html_node = self.snapshot.dom.html;
        let html = self.boxes.iter().position(|b| b.node == html_node);
        // The root element starts a block formatting context: nothing collapses through it.
        if let Some(root) = html.map(|i| &mut self.boxes[i])
            && root.props.style().display == taffy::Display::Block
        {
            root.props.style_mut().display = taffy::Display::FlowRoot;
        }
        let (atoms, holders) = self.make_nodes(&mut taffy);
        join_children(&mut self.boxes, &mut taffy);
        // Taffy has the styles now; a box that layout does not change keeps no second copy.
        for node in &mut self.boxes {
            node.shed_style();
        }
        let root = Self::create_taffy_root(&mut taffy, &self.boxes, viewport);
        let by_node: HashMap<NodeId, usize> = self
            .boxes
            .iter()
            .enumerate()
            .filter(|(_, b)| !b.anonymous)
            .map(|(i, b)| (b.node, i))
            .collect();
        let body = self
            .boxes
            .iter()
            .position(|b| b.node == self.snapshot.dom.body && !b.anonymous);
        // The boxes were pushed one at a time: what the vector's growth left over is let go.
        self.boxes.shrink_to_fit();
        let count = self.boxes.len();
        let floats = self.boxes.iter().any(|node| node.props.float);
        let float_bfc_nodes = if floats {
            collect_float_bfc_nodes(&self.boxes, html)
        } else {
            Vec::new()
        };
        let top_layer: Vec<usize> = self
            .snapshot
            .dom
            .top_layer()
            .iter()
            .filter_map(|node| by_node.get(node).copied())
            .filter(|&idx| self.boxes[idx].props.top_layer)
            .collect();
        let atoms_count = atoms.len();
        BoxTree {
            boxes: self.boxes,
            taffy,
            root,
            viewport,
            html,
            body,
            by_node,
            unsupported: self.unsupported,
            atoms,
            holders,
            inline: vec![None; count],
            atom_at: vec![None; count],
            floats,
            float_bfc_nodes,
            hoisted: false,
            laid_once: false,
            atom_sized: vec![None; atoms_count],
            markers: self.markers.into_iter().collect(),
            top_layer,
        }
    }

    fn create_taffy_root(
        taffy: &mut LayoutTree<Ifc>,
        boxes: &[BoxNode],
        viewport: (f32, f32),
    ) -> taffy::NodeId {
        let (width, height) = viewport;
        let root_style = taffy::Style {
            display: taffy::Display::Block,
            size: Size {
                width: length(width),
                height: length(height),
            },
            ..taffy::Style::default()
        };
        let top: Vec<taffy::NodeId> = boxes
            .iter()
            .filter(|node| node.parent.is_none())
            .map(|node| node.taffy)
            .collect();
        taffy
            .new_with_children(root_style, &top)
            .expect("the root holds nodes of this tree")
    }

    /// Creates the taffy node of every box: a leaf from its style, holding the inline content if
    /// the box has any. Answers the atomic inlines and the boxes that hold content.
    fn make_nodes(&mut self, taffy: &mut LayoutTree<Ifc>) -> (Vec<AtomRef>, Vec<usize>) {
        let _tag = verve::alloc_tag::scope(verve::alloc_tag::TAFFY);
        let mut contents: HashMap<usize, Parts> =
            std::mem::take(&mut self.ifcs).into_iter().collect();
        let mut atoms = Vec::new();
        let mut holders = Vec::new();
        for index in 0..self.boxes.len() {
            // A taffy node is made from the style and holds no copy the boxes could drift from.
            let style = taffy.materialize_style(
                self.boxes[index].props.style(),
                self.boxes[index].props.calcs(),
            );
            let node = match contents.remove(&index) {
                Some(parts) => {
                    for (slot, atom) in parts.atoms.iter().enumerate() {
                        atoms.push(AtomRef {
                            box_index: atom.box_index,
                            holder: index,
                            slot,
                            depth: self.depth_of(atom.box_index),
                        });
                    }
                    holders.push(index);
                    let mut ifc = {
                        let _tag = verve::alloc_tag::scope(verve::alloc_tag::IFC);
                        Ifc::new(self.measurer.clone(), parts)
                    };
                    ifc.box_index = index;
                    ifc.intrinsic = self.boxes[index].props.intrinsic;
                    taffy.new_leaf_with_context(style, ifc)
                }
                None => taffy.new_leaf(style),
            };
            self.boxes[index].taffy = node.expect("a taffy leaf is made from a style alone");
        }
        (atoms, holders)
    }

    fn depth_of(&self, index: usize) -> usize {
        let mut depth = 0;
        let mut at = self.boxes[index].parent;
        while let Some(parent) = at {
            depth += 1;
            at = self.boxes[parent].parent;
        }
        depth
    }
}

/// Sets each taffy node's children: its flat children that it lays out, in paint order, and then
/// the absolute boxes hung under it from elsewhere. A hung box's ghost stays in its flat parent.
fn join_children(boxes: &mut [BoxNode], taffy: &mut LayoutTree<Ifc>) {
    for node in boxes.iter_mut() {
        if node.follows_ghost != [false; 2] {
            let style = taffy.materialize_style(node.props.style(), node.props.calcs());
            node.ghost = taffy.new_leaf(style).ok();
        }
    }
    let mut lists: Vec<Vec<taffy::NodeId>> = vec![Vec::new(); boxes.len()];
    for (index, node) in boxes.iter().enumerate() {
        for &child in &node.children {
            let child = &boxes[child];
            // An atomic inline is placed by its line, not by taffy: it is no child of the leaf.
            if child.parent == Some(index) && !child.atomic {
                lists[index].push(child.taffy);
            }
            if let Some(ghost) = child.ghost {
                lists[index].push(ghost);
            }
        }
    }
    for node in boxes.iter() {
        if let Some(parent) = node.parent
            && node.flat_parent != Some(parent)
        {
            lists[parent].push(node.taffy);
        }
    }
    for (node, list) in boxes.iter().zip(lists) {
        if !list.is_empty() {
            let _ = taffy.set_children(node.taffy, &list);
        }
    }
}

/// Which axes need a ghost: the box hangs under a containing block that is not its flat parent,
/// and the style gives neither inset of the axis.
fn ghost_axes(props: &BoxProps, reparented: bool) -> [bool; 2] {
    if !reparented {
        return [false; 2];
    }
    let inset = &props.style().inset;
    [
        inset.left == auto() && inset.right == auto(),
        inset.top == auto() && inset.bottom == auto(),
    ]
}

/// Whether box `index` establishes an independent formatting context in Taffy (so floats do not
/// cross its boundary in either direction).
fn establishes_bfc(boxes: &[BoxNode], html: Option<usize>, index: usize) -> bool {
    let node = &boxes[index];
    Some(index) == html
        || node.props.float
        || node.props.position.is_out_of_flow()
        || node.props.clips()
        || !matches!(node.props.display, Display::Block | Display::ListItem)
        || node
            .parent
            .is_some_and(|p| boxes[p].props.display.is_flex_or_grid())
}

/// Collects every box index participating in any BFC that contains a float (including direct
/// child-BFC boundaries that must avoid sibling floats, without descending inside unrelated BFCs).
fn collect_float_bfc_nodes(boxes: &[BoxNode], html: Option<usize>) -> Vec<usize> {
    let mut bfc_roots: Vec<Option<usize>> = Vec::new();
    for node in boxes {
        if !node.props.float || node.props.position.is_out_of_flow() {
            continue;
        }
        let mut at = node.parent;
        while let Some(cur) = at {
            if establishes_bfc(boxes, html, cur) {
                break;
            }
            at = boxes[cur].parent;
        }
        if !bfc_roots.contains(&at) {
            bfc_roots.push(at);
        }
    }
    let mut visited = vec![false; boxes.len()];
    let mut out = Vec::new();
    let mut stack = Vec::new();
    for root in bfc_roots {
        match root {
            Some(r) => {
                if !visited[r] {
                    visited[r] = true;
                    out.push(r);
                    stack.push(r);
                }
            }
            None => {
                for (i, node) in boxes.iter().enumerate() {
                    if node.parent.is_none() && !visited[i] {
                        visited[i] = true;
                        out.push(i);
                        if !establishes_bfc(boxes, html, i) {
                            stack.push(i);
                        }
                    }
                }
            }
        }
        while let Some(cur) = stack.pop() {
            for &child in &boxes[cur].children {
                let c = &boxes[child];
                if c.parent != Some(cur) || c.atomic || c.props.position.is_out_of_flow() {
                    continue;
                }
                if !visited[child] {
                    visited[child] = true;
                    out.push(child);
                    if !establishes_bfc(boxes, html, child) {
                        stack.push(child);
                    }
                }
            }
        }
    }
    out
}

/// Marks the cells a spanning cell covers, `(row, column)` first, as taken.
fn occupy(taken: &mut HashSet<(u16, u16)>, from: (u16, u16), spans: (u16, u16)) {
    for r in 0..spans.0 {
        for c in 0..spans.1 {
            taken.insert((from.0 + r, from.1 + c));
        }
    }
}

fn place_cell(props: &mut BoxProps, cell: Cell) {
    // A cell's `width` and `height` are the least it takes: it grows to its column and its row
    // (Electron 39.8.10: a 50px cell under a 56px one is 56 wide).
    let style = props.style_mut();
    let auto = taffy::Dimension::auto();
    if cell.fill_width && style.size.width != auto {
        style.min_size.width = std::mem::replace(&mut style.size.width, auto);
    }
    if style.size.height != auto {
        style.min_size.height = std::mem::replace(&mut style.size.height, auto);
    }
    props.style_mut().grid_row = taffy::Line {
        start: taffy::style_helpers::line(i16::try_from(cell.row).unwrap_or(1)),
        end: taffy::style_helpers::span(cell.row_span),
    };
    props.style_mut().grid_column = taffy::Line {
        start: taffy::style_helpers::line(i16::try_from(cell.column).unwrap_or(1)),
        end: taffy::style_helpers::span(cell.column_span),
    };
}

//! CSS's `display`, as far as layout tells its values apart.

/// CSS's `display`, reduced to what layout tells apart.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum Display {
    None,
    /// The element has no box and its children take its place.
    Contents,
    /// An inline box: until P31's line layout it has no box, and its children are lifted as for
    /// `contents`.
    Inline,
    Block,
    FlowRoot,
    ListItem,
    Flex,
    Grid,
    InlineBlock,
    InlineFlex,
    InlineGrid,
    Table,
    TableHeaderGroup,
    TableRowGroup,
    TableFooterGroup,
    TableRow,
    TableCell,
    TableCaption,
    /// `table-column` and `table-column-group`: no box of their own.
    TableColumn,
}

impl Display {
    pub(crate) fn parse(text: &str) -> Self {
        let mut words = text.split_whitespace();
        let w0 = words.next();
        let w1 = words.next();
        let w2 = words.next();
        let w3 = words.next();
        match (w0, w1, w2, w3) {
            (Some("none"), None, None, None) => Display::None,
            (Some("contents"), None, None, None) => Display::Contents,
            (Some("inline"), None, None, None) | (Some("inline"), Some("flow"), None, None) => {
                Display::Inline
            }
            (Some("block" | "-webkit-box"), None, None, None)
            | (Some("block"), Some("flow"), None, None) => Display::Block,
            (Some("flow-root"), None, None, None)
            | (Some("block"), Some("flow-root"), None, None) => Display::FlowRoot,
            (Some("list-item"), None, None, None)
            | (Some("block"), Some("flow"), Some("list-item"), None) => Display::ListItem,
            (Some("flex"), None, None, None) | (Some("block"), Some("flex"), None, None) => {
                Display::Flex
            }
            (Some("grid"), None, None, None) | (Some("block"), Some("grid"), None, None) => {
                Display::Grid
            }
            (Some("inline-block"), None, None, None)
            | (Some("inline"), Some("flow-root"), None, None) => Display::InlineBlock,
            (Some("inline-flex" | "-webkit-inline-box"), None, None, None)
            | (Some("inline"), Some("flex"), None, None) => Display::InlineFlex,
            (Some("inline-grid"), None, None, None)
            | (Some("inline"), Some("grid"), None, None) => Display::InlineGrid,
            (Some("table" | "inline-table"), None, None, None) => Display::Table,
            (Some("table-header-group"), None, None, None) => Display::TableHeaderGroup,
            (Some("table-row-group"), None, None, None) => Display::TableRowGroup,
            (Some("table-footer-group"), None, None, None) => Display::TableFooterGroup,
            (Some("table-row"), None, None, None) => Display::TableRow,
            (Some("table-cell"), None, None, None) => Display::TableCell,
            (Some("table-caption"), None, None, None) => Display::TableCaption,
            (Some("table-column" | "table-column-group"), None, None, None) => Display::TableColumn,
            _ => Display::Inline,
        }
    }

    /// Whether the element's children take the element's place in the tree.
    pub(crate) fn is_transparent(self) -> bool {
        matches!(
            self,
            Display::Contents
                | Display::Inline
                | Display::TableHeaderGroup
                | Display::TableRowGroup
                | Display::TableFooterGroup
                | Display::TableRow
        )
    }

    /// Whether the element is an internal table box that requires a table wrapper when outside
    /// an explicit `display: table` container.
    pub(crate) fn is_table_internal(self) -> bool {
        matches!(
            self,
            Display::TableHeaderGroup
                | Display::TableRowGroup
                | Display::TableFooterGroup
                | Display::TableRow
                | Display::TableCell
                | Display::TableCaption
        )
    }

    /// Whether the element is laid out as a box of its own.
    pub(crate) fn has_box(self) -> bool {
        !self.is_transparent() && !matches!(self, Display::None | Display::TableColumn)
    }

    /// Whether what is in the element is laid out as lines or as blocks (CSS Display 3 §2.1).
    pub(crate) const fn is_block_container(self) -> bool {
        matches!(
            self,
            Display::Block
                | Display::FlowRoot
                | Display::InlineBlock
                | Display::ListItem
                | Display::TableCell
                | Display::TableCaption
        )
    }

    /// Whether the element lays its children out as flex or grid items.
    pub(crate) fn is_flex_or_grid(self) -> bool {
        matches!(
            self,
            Display::Flex | Display::InlineFlex | Display::Grid | Display::InlineGrid
        )
    }

    /// What the display is for a box that is an item of a flex or grid container, or floats, or is
    /// out of flow: an inline-level display turns into its block-level twin (CSS Display 3, 2.7).
    pub(crate) fn blockified(self) -> Self {
        match self {
            Display::Inline => Display::Block,
            Display::InlineBlock => Display::FlowRoot,
            Display::InlineFlex => Display::Flex,
            Display::InlineGrid => Display::Grid,
            other => other,
        }
    }
}

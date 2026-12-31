//! `innerText`'s getter, and the text of a selection: the text as it is rendered. What the
//! cascade leaves out is left out, and so is what a box does not show (a `<textarea>`'s text, a
//! closed `<details>`'s content, a host's unslotted children). Whitespace collapses as `white-space` says, across element
//! edges, and goes at the start and end of each line; `text-transform` applies. Block boxes,
//! `<br>`, paragraphs and table cells and rows put line breaks and tabs between what they hold.
//! This follows the HTML specification's "rendered text collection steps" over the CSS Text
//! white space processing rules.

use std::cell::Cell;
use std::sync::Arc;

use crate::css::{Style, value_or_initial};
use crate::dom::{Dom, Namespace, NodeId, NodeKind, RangeData};
use crate::field::utf16_offset_to_utf8;

/// A piece of the collected text.
enum Item {
    /// Text as it is rendered, with the whitespace it keeps.
    Solid(String),
    /// A collapsible space: one, however many whitespace characters it stands for. It goes where
    /// it follows another, and at the start or end of a line.
    Space,
    /// A line break in the text itself: a `<br>`, a newline `white-space` keeps, a row's end.
    Line,
    /// At least this many line breaks here (a block's edge), however many others ask for.
    Breaks(usize),
    /// The start of a box with lines of its own inside the line around it (an inline block, a
    /// replaced element, a cell): a space just inside it starts a line, and spaces do not
    /// collapse across it.
    Open,
    /// The end of such a box.
    Close,
    /// The start of the block a selection ends in: the line breaks before it are part of it.
    Edge,
}

/// What `white-space` does to the whitespace of a text.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WhiteSpace {
    Collapse,
    /// Collapses, but keeps newlines.
    PreLine,
    Preserve,
}

/// One element's computed style, with the initial values behind it.
struct Styles {
    style: Arc<Style>,
    tag: Option<String>,
}

impl Styles {
    fn get(&self, property: &str) -> &str {
        value_or_initial(&self.style, property, self.tag.as_deref())
    }

    fn display(&self) -> &str {
        self.get("display")
    }

    fn visible(&self) -> bool {
        self.get("visibility") == "visible"
    }

    fn white_space(&self) -> WhiteSpace {
        match self.get("white-space") {
            "pre" | "pre-wrap" | "break-spaces" => WhiteSpace::Preserve,
            "pre-line" => WhiteSpace::PreLine,
            _ => WhiteSpace::Collapse,
        }
    }

    /// Whether the box lays its children out as flex or grid items, which are blocks.
    fn blockifies(&self) -> bool {
        matches!(
            self.display(),
            "flex" | "inline-flex" | "grid" | "inline-grid"
        )
    }

    /// Whether the box holds rows or cells or items, between which whitespace makes no box.
    fn drops_blank_text(&self) -> bool {
        matches!(
            self.display(),
            "table"
                | "inline-table"
                | "table-row-group"
                | "table-header-group"
                | "table-footer-group"
                | "table-row"
                | "table-column-group"
        ) || self.blockifies()
    }
}

/// HTML elements whose children make no boxes: what they show is their own.
const CONTENT_UNSHOWN: &[&str] = &[
    "textarea", "input", "iframe", "audio", "video", "canvas", "img", "object", "embed",
    "noscript", "template", "br", "meter", "progress",
];

/// HTML elements that are replaced, or laid out as one, in the line they sit in.
const ATOMIC: &[&str] = &[
    "img", "input", "textarea", "select", "button", "video", "audio", "canvas", "iframe", "object",
    "embed", "meter", "progress",
];

/// SVG elements nothing in which is drawn.
const SVG_UNRENDERED: &[&str] = &[
    "defs",
    "clippath",
    "mask",
    "pattern",
    "symbol",
    "marker",
    "lineargradient",
    "radialgradient",
    "filter",
    "style",
    "script",
    "title",
    "desc",
    "metadata",
];

/// SVG elements whose text is drawn.
const SVG_TEXT: &[&str] = &["text", "tspan", "textpath", "a"];

/// Collected text: each item with whether it is part of the answer. What a selection leaves out is
/// still collected in the lines it cuts: whether a space is the first of its line depends on it.
type Items = Vec<(Item, bool)>;

/// What `innerText` reads for `id`, given each node's computed style: the rendered text, or
/// `textContent` when `id` is not being rendered.
pub(crate) fn inner_text(dom: &Dom, id: NodeId, style_of: &dyn Fn(NodeId) -> Arc<Style>) -> String {
    let walk = Walk {
        dom,
        style_of,
        cut: None,
    };
    if !walk.being_rendered(id) {
        return dom.text_content(id);
    }
    let own = walk.styles(id);
    let mut items = Vec::new();
    walk.children(id, &own, &mut items);
    join(trim_lines(collapse_spaces(items)))
}

/// The text of `range` as it is rendered, which `Selection.toString()` reads and a copy writes
/// (Electron 39.8.10): `innerText`'s rules, but a heading is followed by one line break and only
/// what follows a paragraph by two, a `<select>` has no text, and the line break before the block
/// the range ends in is kept, though nothing of that block is.
pub(crate) fn range_text(
    dom: &Dom,
    range: RangeData,
    style_of: &dyn Fn(NodeId) -> Arc<Style>,
) -> String {
    let path = |node| std::iter::successors(Some(node), |n| dom.parent(*n)).collect::<Vec<_>>();
    let (start_path, end_path) = (path(range.start.0), path(range.end.0));
    let walk = Walk {
        dom,
        style_of,
        cut: Some(Cut {
            range,
            at: Cell::new(At::Before),
            start_path,
            end_path,
        }),
    };
    // The lines the range cuts belong to the nearest block around all of it.
    let Some(cut) = &walk.cut else {
        return String::new();
    };
    let mut root = (cut.start_path.iter().copied()).find(|node| cut.end_path.contains(node));
    while let Some(id) = root {
        if walk.is_element(id) {
            let style = walk.styles(id);
            if walk.block_level(id, &style, walk.html_tag(id)) || walk.own_lines(id, &style) {
                break;
            }
        } else if dom.parent(id).is_none() {
            // The document itself, whose lines are its root element's.
            break;
        }
        root = dom.parent(id);
    }
    let Some(root) = root else {
        return String::new();
    };
    if walk.is_element(root) && !walk.being_rendered(root) {
        return String::new();
    }
    let mut items = Vec::new();
    let style = walk.styles(root);
    walk.children(root, &style, &mut items);
    join(trim_lines(collapse_spaces(items)))
}

/// Where the walk is: before the range, in it, or past its end.
#[derive(Clone, Copy, PartialEq, Eq)]
enum At {
    Before,
    Inside,
    After,
}

/// The part of the document a selection takes.
struct Cut {
    range: RangeData,
    at: Cell<At>,
    /// The nodes the two boundaries are in, from the inside out.
    start_path: Vec<NodeId>,
    end_path: Vec<NodeId>,
}

struct Walk<'a> {
    dom: &'a Dom,
    style_of: &'a dyn Fn(NodeId) -> Arc<Style>,
    /// The selection whose text is asked for; `None` for the whole of an element.
    cut: Option<Cut>,
}

impl Walk<'_> {
    fn styles(&self, node: NodeId) -> Styles {
        Styles {
            // The document itself has no style.
            style: if self.is_element(node) {
                (self.style_of)(node)
            } else {
                Arc::default()
            },
            tag: self.html_tag(node).map(str::to_owned),
        }
    }

    /// The tag of `node` when it is an HTML element.
    fn html_tag(&self, node: NodeId) -> Option<&str> {
        self.dom
            .get(node)
            .filter(|n| n.namespace == Namespace::Html)
            .and_then(|n| n.tag())
    }

    fn is_element(&self, node: NodeId) -> bool {
        self.dom.get(node).is_some_and(|n| n.is_element())
    }

    /// Whether `id` has a box: it is in the document, neither it nor anything around it is
    /// `display: none`, and each element around it shows the child it is under.
    fn being_rendered(&self, id: NodeId) -> bool {
        if !self.dom.is_connected(id) {
            return false;
        }
        let mut node = id;
        loop {
            if self.is_element(node) && self.styles(node).display() == "none" {
                return false;
            }
            let Some(parent) = self.dom.parent(node) else {
                return true;
            };
            if self.is_element(parent) && !self.shows(parent, &self.styles(parent), node) {
                return false;
            }
            node = parent;
        }
    }

    /// Whether the element `parent`, of style `style`, gives its child `child` a box.
    fn shows(&self, parent: NodeId, style: &Styles, child: NodeId) -> bool {
        let dom = self.dom;
        let Some(node) = dom.get(parent) else {
            return false;
        };
        let text = match dom.get(child).map(|n| &n.kind) {
            Some(NodeKind::Text(text)) => Some(text.as_ref()),
            _ => None,
        };
        let tag = node.tag().unwrap_or_default();
        if node.namespace == Namespace::Svg {
            let tag = tag.to_ascii_lowercase();
            return !SVG_UNRENDERED.contains(&tag.as_str())
                && (text.is_none() || SVG_TEXT.contains(&tag.as_str()));
        }
        if node.namespace == Namespace::Html {
            match tag {
                _ if CONTENT_UNSHOWN.contains(&tag) => return false,
                // A select shows its options and groups, and what wraps them, but no text.
                "select" if text.is_some() || self.cut.is_some() => return false,
                "optgroup" if self.html_tag(child) == Some("optgroup") => return false,
                "details" if node.attr("open").is_none() => {
                    return self.first_summary(parent) == Some(child);
                }
                _ => {}
            }
        }
        if dom.shadow_root(parent).is_some() && dom.assigned_slot(child).is_none() {
            return false;
        }
        let blank = text.is_some_and(|t| t.chars().all(|c| c.is_ascii_whitespace()));
        !(blank && style.drops_blank_text())
    }

    fn first_summary(&self, details: NodeId) -> Option<NodeId> {
        self.dom
            .children(details)
            .iter()
            .copied()
            .find(|c| self.html_tag(*c) == Some("summary"))
    }

    /// Whether what the walk is at is part of the answer.
    fn kept(&self) -> bool {
        (self.cut.as_ref()).is_none_or(|cut| cut.at.get() == At::Inside)
    }

    /// The walk is at the boundary `(node, offset)`: the range starts or ends here, or not.
    fn pass(&self, node: NodeId, offset: usize) {
        if let Some(cut) = &self.cut {
            if cut.at.get() == At::Before && cut.range.start == (node, offset) {
                cut.at.set(At::Inside);
            }
            if cut.at.get() == At::Inside && cut.range.end == (node, offset) {
                cut.at.set(At::After);
            }
        }
    }

    /// The walk leaves `node` out: a boundary inside it is passed all the same.
    fn skip(&self, node: NodeId) {
        if let Some(cut) = &self.cut {
            if cut.at.get() == At::Before && cut.start_path.contains(&node) {
                cut.at.set(At::Inside);
            }
            if cut.at.get() == At::Inside && cut.end_path.contains(&node) {
                cut.at.set(At::After);
            }
        }
    }

    /// Whether nothing of the range is in `node`, which the walk is about to enter.
    fn outside(&self, node: NodeId) -> bool {
        self.cut.as_ref().is_some_and(|cut| match cut.at.get() {
            At::Before => !cut.start_path.contains(&node),
            At::Inside => false,
            At::After => true,
        })
    }

    /// Whether the line the range ends in is complete: nothing after it can matter.
    fn finished(&self, out: &Items) -> bool {
        (self.cut.as_ref()).is_some_and(|cut| cut.at.get() == At::After)
            && matches!(out.last(), Some((Item::Breaks(_) | Item::Line, _)))
    }

    /// Whether the range ends in `node`.
    fn ends_in(&self, node: NodeId) -> bool {
        (self.cut.as_ref()).is_some_and(|cut| cut.end_path.contains(&node))
    }

    /// Collects what the children of `id` show.
    fn children(&self, id: NodeId, style: &Styles, out: &mut Items) {
        for (index, child) in self.dom.children(id).iter().copied().enumerate() {
            self.pass(id, index);
            if self.finished(out) {
                return;
            }
            if self.shows(id, style, child) {
                self.collect(child, out);
            } else {
                self.skip(child);
            }
        }
        self.pass(id, self.dom.children(id).len());
    }

    fn collect(&self, id: NodeId, out: &mut Items) {
        match self.dom.get(id).map(|n| &n.kind) {
            Some(NodeKind::Text(text)) => self.text(id, text, out),
            Some(NodeKind::Element(_)) => self.element(id, out),
            _ => self.skip(id),
        }
    }

    fn text(&self, id: NodeId, text: &str, out: &mut Items) {
        // A text's style is its parent's, in the flat tree: a slot's, when it is slotted.
        let Some(parent) = self.dom.flat_parent(id) else {
            return self.skip(id);
        };
        let style = self.styles(parent);
        if !style.visible() {
            // Hidden text takes its place in the line, so the spaces around it stay two.
            if self.cut.is_some() && text.chars().any(|c| !c.is_whitespace()) {
                out.extend([(Item::Open, true), (Item::Close, true)]);
            }
            return self.skip(id);
        }
        let how = style.get("text-transform");
        let transforms = !matches!(how, "none" | "");
        let turkic = transforms && turkic(self.dom, parent);
        let single = text.chars().nth(1).is_none();
        let mut piece = |text: &str| {
            let transformed =
                transforms.then(|| crate::css::apply_text_transform(text, how, turkic, single));
            let text = transformed.as_deref().unwrap_or(text);
            push_text(text, style.white_space(), self.kept(), out);
        };
        // The parts before, in and after the range, which a boundary in this text separates.
        let mut from = 0;
        if let Some(Cut { range, .. }) = &self.cut {
            for (node, offset) in [range.start, range.end] {
                if node == id {
                    let to = utf16_offset_to_utf8(text, offset).max(from);
                    piece(&text[from..to]);
                    from = to;
                    self.pass(id, offset);
                }
            }
        }
        piece(&text[from..]);
    }

    fn element(&self, id: NodeId, out: &mut Items) {
        let style = self.styles(id);
        let display = style.display();
        if display == "none" {
            return self.skip(id);
        }
        let tag = self.html_tag(id);
        let visible = style.visible();
        if tag == Some("br") {
            if visible {
                out.push((Item::Line, self.kept()));
            }
            return self.skip(id);
        }
        let block = self.block_level(id, &style, tag);
        let (before, after) = match tag {
            _ if !visible => (0, 0),
            Some("p") if self.cut.is_some() => (1, 2),
            Some("p") => (2, 2),
            _ if block => (1, 1),
            _ => (0, 0),
        };
        // The lines of a block the range does not reach are its own.
        if block && self.outside(id) {
            return out.push((Item::Breaks(before.max(after)), self.kept()));
        }
        let own_lines = !block && self.own_lines(id, &style);
        if before > 0 {
            out.push((Item::Breaks(before), self.kept()));
            if self.kept() && self.ends_in(id) {
                out.push((Item::Edge, true));
            }
        }
        if own_lines {
            out.push((Item::Open, true));
        }
        self.children(id, &style, out);
        if own_lines {
            out.push((Item::Close, true));
        }
        if visible {
            if display == "table-cell" && self.later_sibling_shown_as(id, &["table-cell"]) {
                out.push((Item::Solid("\t".to_owned()), self.kept()));
            }
            if display == "table-row" && self.later_row(id) {
                out.push((Item::Line, self.kept()));
            }
        }
        if after > 0 {
            out.push((Item::Breaks(after), self.kept()));
        }
    }

    /// Whether the inline box of `id` has lines of its own inside the line it is in.
    fn own_lines(&self, id: NodeId, style: &Styles) -> bool {
        let display = style.display();
        display.starts_with("inline-")
            || matches!(display, "table-cell" | "table-caption")
            || self.html_tag(id).is_some_and(|t| ATOMIC.contains(&t))
            || self.dom.get(id).is_some_and(|n| {
                n.namespace == Namespace::Svg && n.tag().is_some_and(|t| t == "svg")
            })
    }

    /// Whether the box of `id` is block-level: by its `display`, or because it floats, is
    /// positioned out of the flow, or is a flex or grid item. Options and their groups are
    /// blocks wherever they are.
    fn block_level(&self, id: NodeId, style: &Styles, tag: Option<&str>) -> bool {
        if matches!(tag, Some("option" | "optgroup")) {
            return true;
        }
        let display = style.display();
        let inline_or_internal = display.starts_with("inline")
            || display.starts_with("table-")
            || display.starts_with("ruby")
            || display == "contents";
        if !inline_or_internal || display == "table-caption" {
            return true;
        }
        if !matches!(style.get("float"), "" | "none")
            || matches!(style.get("position"), "absolute" | "fixed")
        {
            return true;
        }
        display != "contents"
            && self
                .dom
                .flat_parent(id)
                .filter(|p| self.is_element(*p))
                .is_some_and(|p| self.styles(p).blockifies())
    }

    fn following_siblings(&self, id: NodeId) -> Vec<NodeId> {
        let Some(parent) = self.dom.parent(id) else {
            return Vec::new();
        };
        let siblings = self.dom.children(parent);
        let at = siblings
            .iter()
            .position(|s| *s == id)
            .map_or(siblings.len(), |i| i + 1);
        siblings[at..].to_vec()
    }

    fn shown_as(&self, node: NodeId, displays: &[&str]) -> bool {
        self.is_element(node) && displays.contains(&self.styles(node).display())
    }

    fn later_sibling_shown_as(&self, id: NodeId, displays: &[&str]) -> bool {
        self.following_siblings(id)
            .into_iter()
            .any(|s| self.shown_as(s, displays))
    }

    /// Whether a row of the table `row` is in comes after it: in its group, or in a later one.
    fn later_row(&self, row: NodeId) -> bool {
        const GROUPS: &[&str] = &[
            "table-row-group",
            "table-header-group",
            "table-footer-group",
        ];
        if self.later_sibling_shown_as(row, &["table-row"]) {
            return true;
        }
        let Some(group) = self.dom.parent(row).filter(|g| self.shown_as(*g, GROUPS)) else {
            return false;
        };
        self.following_siblings(group).into_iter().any(|next| {
            self.shown_as(next, &["table-row"])
                || (self.shown_as(next, GROUPS)
                    && self
                        .dom
                        .children(next)
                        .iter()
                        .any(|r| self.shown_as(*r, &["table-row"])))
        })
    }
}

/// The items of `text`, whose whitespace is as `mode` says.
fn push_text(text: &str, mode: WhiteSpace, kept: bool, out: &mut Items) {
    let mut solid = String::new();
    for c in text.chars() {
        let item = match (mode, c) {
            (WhiteSpace::Preserve | WhiteSpace::PreLine, '\n') => Item::Line,
            (WhiteSpace::Collapse, ' ' | '\t' | '\n' | '\r' | '\u{c}')
            | (WhiteSpace::PreLine, ' ' | '\t' | '\r' | '\u{c}') => Item::Space,
            _ => {
                solid.push(c);
                continue;
            }
        };
        if !solid.is_empty() {
            out.push((Item::Solid(std::mem::take(&mut solid)), kept));
        }
        out.push((item, kept));
    }
    if !solid.is_empty() {
        out.push((Item::Solid(solid), kept));
    }
}

/// Whether the language of `node` is one whose `i` has a dot in upper case too.
fn turkic(dom: &Dom, node: NodeId) -> bool {
    let mut at = Some(node);
    while let Some(id) = at {
        if let Some(lang) = dom.get(id).and_then(|n| n.attr("lang")) {
            let primary = lang.split('-').next().unwrap_or_default();
            return primary.eq_ignore_ascii_case("tr") || primary.eq_ignore_ascii_case("az");
        }
        at = dom.parent(id);
    }
    false
}

/// A space that follows another, with nothing but inline element edges between, is dropped:
/// spaces collapse across those edges.
fn collapse_spaces(items: Items) -> Items {
    let mut out = Items::with_capacity(items.len());
    let mut after_space = false;
    for (item, kept) in items {
        match item {
            Item::Space if after_space => {
                // One space stands for them all, on whichever side of a boundary it is.
                if let Some(space) = out
                    .iter_mut()
                    .rfind(|(item, _)| matches!(item, Item::Space))
                {
                    space.1 |= kept;
                }
                continue;
            }
            Item::Space => after_space = true,
            Item::Breaks(0) | Item::Edge => {}
            _ => after_space = false,
        }
        out.push((item, kept));
    }
    out
}

/// Drops the spaces at the start and end of each line: lines start and end at block edges, line
/// breaks, and the edges of boxes with lines of their own.
fn trim_lines(mut items: Items) -> Items {
    let mut keep = vec![true; items.len()];
    let mut line_start = true;
    for (i, (item, _)) in items.iter().enumerate() {
        match item {
            Item::Space if line_start => keep[i] = false,
            Item::Space | Item::Breaks(0) | Item::Edge => {}
            Item::Line | Item::Breaks(_) | Item::Open => line_start = true,
            Item::Solid(_) | Item::Close => line_start = false,
        }
    }
    let mut line_end = true;
    for (i, (item, _)) in items.iter().enumerate().rev() {
        match item {
            Item::Space if line_end => keep[i] = false,
            Item::Space | Item::Breaks(0) | Item::Edge => {}
            Item::Line | Item::Breaks(_) | Item::Close => line_end = true,
            Item::Solid(_) | Item::Open => line_end = false,
        }
    }
    let mut keep = keep.into_iter();
    items.retain(|_| keep.next().unwrap_or(true));
    items
}

/// The items as one string: a run of required line breaks between two pieces of text is as many
/// as the most any of them asks for, and none at either end, unless a selection ends in the block
/// after them.
fn join(items: Items) -> String {
    let mut out = String::new();
    let mut pending: Option<usize> = None;
    let mut ends_in_a_block = false;
    for item in items.iter().filter_map(|(item, kept)| kept.then_some(item)) {
        let piece = match item {
            Item::Breaks(n) => {
                pending = Some(pending.unwrap_or(0).max(*n));
                continue;
            }
            Item::Edge => {
                ends_in_a_block = true;
                continue;
            }
            Item::Open | Item::Close => continue,
            Item::Solid(text) => text.as_str(),
            Item::Space => " ",
            Item::Line => "\n",
        };
        if let Some(n) = pending.take()
            && !out.is_empty()
        {
            out.extend(std::iter::repeat_n('\n', n));
        }
        ends_in_a_block = false;
        out.push_str(piece);
    }
    if let Some(n) = pending.filter(|_| ends_in_a_block && !out.is_empty()) {
        out.extend(std::iter::repeat_n('\n', n));
    }
    out
}

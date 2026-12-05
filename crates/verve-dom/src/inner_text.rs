//! `innerText`'s getter: the text as it is rendered. What the cascade leaves out is left out,
//! and so is what a box does not show (a `<textarea>`'s text, a closed `<details>`'s content,
//! a host's unslotted children). Whitespace collapses as `white-space` says, across element
//! edges, and goes at the start and end of each line; `text-transform` applies. Block boxes,
//! `<br>`, paragraphs and table cells and rows put line breaks and tabs between what they hold.
//! This follows the HTML specification's "rendered text collection steps" over the CSS Text
//! white space processing rules.

use crate::css::{Style, value_or_initial};
use crate::dom::{Dom, Namespace, NodeId, NodeKind};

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
    style: Style,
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

/// What `innerText` reads for `id`, given each node's computed style: the rendered text, or
/// `textContent` when `id` is not being rendered.
pub(crate) fn inner_text(dom: &Dom, id: NodeId, style_of: &dyn Fn(NodeId) -> Style) -> String {
    let walk = Walk { dom, style_of };
    if !walk.being_rendered(id) {
        return dom.text_content(id);
    }
    let own = walk.styles(id);
    let mut items = Vec::new();
    for child in walk.shown_children(id, &own) {
        walk.collect(child, &mut items);
    }
    join(trim_lines(collapse_spaces(items)))
}

struct Walk<'a> {
    dom: &'a Dom,
    style_of: &'a dyn Fn(NodeId) -> Style,
}

impl Walk<'_> {
    fn styles(&self, node: NodeId) -> Styles {
        Styles {
            style: (self.style_of)(node),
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

    /// The children of `id` that make boxes in it.
    fn shown_children(&self, id: NodeId, style: &Styles) -> Vec<NodeId> {
        self.dom
            .children(id)
            .iter()
            .copied()
            .filter(|child| self.shows(id, style, *child))
            .collect()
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
                "select" if text.is_some() => return false,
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

    fn collect(&self, id: NodeId, out: &mut Vec<Item>) {
        match self.dom.get(id).map(|n| &n.kind) {
            Some(NodeKind::Text(text)) => self.text(id, text, out),
            Some(NodeKind::Element(_)) => self.element(id, out),
            _ => {}
        }
    }

    fn text(&self, id: NodeId, text: &str, out: &mut Vec<Item>) {
        // A text's style is its parent's, in the flat tree: a slot's, when it is slotted.
        let Some(parent) = self.dom.flat_parent(id) else {
            return;
        };
        let style = self.styles(parent);
        if !style.visible() {
            return;
        }
        let transformed = match style.get("text-transform") {
            "none" | "" => None,
            how => Some(transform(text, how, turkic(self.dom, parent))),
        };
        push_text(
            transformed.as_deref().unwrap_or(text),
            style.white_space(),
            out,
        );
    }

    fn element(&self, id: NodeId, out: &mut Vec<Item>) {
        let style = self.styles(id);
        let display = style.display();
        if display == "none" {
            return;
        }
        let tag = self.html_tag(id);
        let visible = style.visible();
        if tag == Some("br") {
            if visible {
                out.push(Item::Line);
            }
            return;
        }
        let block = self.block_level(id, &style, tag);
        let breaks = match tag {
            _ if !visible => 0,
            Some("p") => 2,
            _ if block => 1,
            _ => 0,
        };
        let own_lines = !block
            && (display.starts_with("inline-")
                || matches!(display, "table-cell" | "table-caption")
                || tag.is_some_and(|t| ATOMIC.contains(&t))
                || self.dom.get(id).is_some_and(|n| {
                    n.namespace == Namespace::Svg && n.tag().is_some_and(|t| t == "svg")
                }));
        if breaks > 0 {
            out.push(Item::Breaks(breaks));
        }
        if own_lines {
            out.push(Item::Open);
        }
        for child in self.shown_children(id, &style) {
            self.collect(child, out);
        }
        if own_lines {
            out.push(Item::Close);
        }
        if visible {
            if display == "table-cell" && self.later_sibling_shown_as(id, &["table-cell"]) {
                out.push(Item::Solid("\t".to_owned()));
            }
            if display == "table-row" && self.later_row(id) {
                out.push(Item::Line);
            }
        }
        if breaks > 0 {
            out.push(Item::Breaks(breaks));
        }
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
fn push_text(text: &str, mode: WhiteSpace, out: &mut Vec<Item>) {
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
            out.push(Item::Solid(std::mem::take(&mut solid)));
        }
        out.push(item);
    }
    if !solid.is_empty() {
        out.push(Item::Solid(solid));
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

/// `text` with its case changed as `text-transform: how` says.
fn transform(text: &str, how: &str, turkic: bool) -> String {
    match how {
        "uppercase" if turkic => text.replace('i', "\u{130}").to_uppercase(),
        "uppercase" => text.to_uppercase(),
        "lowercase" if turkic => text
            .replace('I', "\u{131}")
            .replace('\u{130}', "i")
            .to_lowercase(),
        "lowercase" => text.to_lowercase(),
        "capitalize" => capitalize(text),
        _ => text.to_owned(),
    }
}

fn capitalize(text: &str) -> String {
    let mut start = true;
    text.chars()
        .map(|c| {
            let up = start && c.is_alphabetic();
            start = !c.is_alphanumeric();
            if up {
                c.to_uppercase().collect::<String>()
            } else {
                c.to_string()
            }
        })
        .collect()
}

/// A space that follows another, with nothing but inline element edges between, is dropped:
/// spaces collapse across those edges.
fn collapse_spaces(items: Vec<Item>) -> Vec<Item> {
    let mut out = Vec::with_capacity(items.len());
    let mut after_space = false;
    for item in items {
        match item {
            Item::Space if after_space => continue,
            Item::Space => after_space = true,
            Item::Breaks(0) => {}
            _ => after_space = false,
        }
        out.push(item);
    }
    out
}

/// Drops the spaces at the start and end of each line: lines start and end at block edges, line
/// breaks, and the edges of boxes with lines of their own.
fn trim_lines(mut items: Vec<Item>) -> Vec<Item> {
    let mut keep = vec![true; items.len()];
    let mut line_start = true;
    for (i, item) in items.iter().enumerate() {
        match item {
            Item::Space if line_start => keep[i] = false,
            Item::Space | Item::Breaks(0) => {}
            Item::Line | Item::Breaks(_) | Item::Open => line_start = true,
            Item::Solid(_) | Item::Close => line_start = false,
        }
    }
    let mut line_end = true;
    for (i, item) in items.iter().enumerate().rev() {
        match item {
            Item::Space if line_end => keep[i] = false,
            Item::Space | Item::Breaks(0) => {}
            Item::Line | Item::Breaks(_) | Item::Close => line_end = true,
            Item::Solid(_) | Item::Open => line_end = false,
        }
    }
    let mut keep = keep.into_iter();
    items.retain(|_| keep.next().unwrap_or(true));
    items
}

/// The items as one string: a run of required line breaks between two pieces of text is as many
/// as the most any of them asks for, and none at either end.
fn join(items: Vec<Item>) -> String {
    let mut out = String::new();
    let mut pending: Option<usize> = None;
    for item in &items {
        let piece = match item {
            Item::Breaks(n) => {
                pending = Some(pending.unwrap_or(0).max(*n));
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
        out.push_str(piece);
    }
    out
}

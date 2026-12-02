//! `HTMLElement.offsetParent` resolved from DOM structure and computed styles alone.
//!
//! CSSOM View's `offsetParent` depends only on the flat tree and each ancestor's display,
//! position, float, and fixed-containing-block properties — never on box sizes or positions.
//! Computing it directly along the element's ancestor chain avoids forcing a whole-document
//! style recalc and layout when a script only queries `offsetParent` (for instance as a
//! visibility check). The rules mirror `verve-layout`'s `Geometry::offset`, `BoxProps` and
//! `Builder::visit` so `el.offsetParent` agrees with `offsetTop`/`offsetLeft`.

use boa_engine::Context;

use super::cascade::{self, Style};
use super::{Environment, initial_value, length_calc, words};
use crate::Document;
use crate::dom::{Dom, NodeId};
use crate::state::shared;

#[derive(Clone, Copy, Eq, PartialEq)]
enum Display {
    None,
    Contents,
    Inline,
    TransparentTable,
    Block,
    FlexOrGrid,
    TableColumn,
}

impl Display {
    fn parse(text: &str) -> Self {
        let mut parts = text.split_whitespace();
        match (parts.next(), parts.next(), parts.next(), parts.next()) {
            (Some("none"), None, _, _) => Self::None,
            (Some("contents"), None, _, _) => Self::Contents,
            (Some("inline"), None, _, _) | (Some("inline"), Some("flow"), None, _) => Self::Inline,
            (
                Some("flex" | "grid" | "inline-flex" | "inline-grid" | "-webkit-inline-box"),
                None,
                _,
                _,
            )
            | (Some("block" | "inline"), Some("flex" | "grid"), None, _) => Self::FlexOrGrid,
            (
                Some("table-row" | "table-row-group" | "table-header-group" | "table-footer-group"),
                None,
                _,
                _,
            ) => Self::TransparentTable,
            (Some("table-column" | "table-column-group"), None, _, _) => Self::TableColumn,
            (
                Some(
                    "block" | "-webkit-box" | "flow-root" | "list-item" | "inline-block" | "table"
                    | "inline-table" | "table-cell" | "table-caption",
                ),
                None,
                _,
                _,
            )
            | (Some("block"), Some("flow" | "flow-root"), None, _)
            | (Some("inline"), Some("flow-root"), None, _)
            | (Some("block"), Some("flow"), Some("list-item"), None) => Self::Block,
            _ => Self::Inline,
        }
    }

    fn has_box(self) -> bool {
        matches!(self, Self::Block | Self::FlexOrGrid)
    }

    fn blockified(self) -> Self {
        match self {
            Self::Inline => Self::Block,
            other => other,
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Position {
    Static,
    Relative,
    Absolute,
    Fixed,
    Sticky,
}

impl Position {
    fn parse(text: &str) -> Self {
        match text.trim() {
            "relative" => Self::Relative,
            "absolute" => Self::Absolute,
            "fixed" => Self::Fixed,
            "sticky" | "-webkit-sticky" => Self::Sticky,
            _ => Self::Static,
        }
    }

    fn is_out_of_flow(self) -> bool {
        matches!(self, Self::Absolute | Self::Fixed)
    }

    fn is_positioned(self) -> bool {
        self != Self::Static
    }
}

struct Ancestor {
    id: NodeId,
    has_box: bool,
    positioned: bool,
    contains_fixed: bool,
}

/// Resolves `id.offsetParent` for `context`'s document without triggering layout.
pub(crate) fn resolve(context: &Context, id: NodeId) -> Option<NodeId> {
    let chain = {
        let state = shared(context);
        let state = state.borrow();
        let dom = &state.dom;
        if !dom.is_connected(id)
            || id == dom.html
            || id == dom.body
            || !dom.get(id).is_some_and(|node| node.is_element())
        {
            return None;
        }
        flat_chain(dom, id)?
    };
    let document = Document::at(context)?;
    let mut state = document.state.borrow_mut();
    let state = &mut *state;
    state.read_style_elements();
    let view = document.view.borrow();
    if !state.dom.has_changes() && view.computed.is_fresh(state.sheets_key) {
        return compute(&state.dom, id, &chain, &state.env, |index, prop| {
            view.computed.get(chain[index], prop)
        });
    }
    let _timed = verve::timing::style();
    let styler = state.styler();
    let cached = view
        .computed
        .is_fresh(state.sheets_key)
        .then_some(&view.computed);
    let styles = cascade::styles_along(&state.dom, &styler, cached, &chain);
    drop(view);
    let animated: Vec<Option<Style>> = chain
        .iter()
        .map(|&node| state.animations.animated(node, state.now))
        .collect();
    compute(&state.dom, id, &chain, &state.env, |index, prop| {
        animated[index]
            .as_ref()
            .and_then(|style| style.get(prop))
            .or_else(|| styles[index].get(prop))
            .map(String::as_str)
    })
}

/// The nodes from the document root down to `id` along the flat tree; `None` if `id` is not in
/// the flat tree rooted at the document (for instance an unslotted child of a shadow host).
fn flat_chain(dom: &Dom, id: NodeId) -> Option<Vec<NodeId>> {
    let mut chain = vec![id];
    let mut at = dom.flat_parent(id);
    while let Some(node) = at {
        chain.push(node);
        at = dom.flat_parent(node);
    }
    if !matches!(chain.last().copied(), Some(root) if root == dom.document || root == dom.html) {
        return None;
    }
    chain.reverse();
    Some(chain)
}

fn compute<'a>(
    dom: &Dom,
    target: NodeId,
    chain: &[NodeId],
    env: &Environment,
    style: impl Fn(usize, &str) -> Option<&'a str>,
) -> Option<NodeId> {
    let mut ancestors = Vec::with_capacity(chain.len());
    let mut parent_flex_or_grid = false;
    let mut target_position = Position::Static;

    for (index, &node) in chain.iter().enumerate() {
        let Some(found) = dom.get(node) else {
            continue;
        };
        if !found.is_element() {
            continue;
        }
        let tag = found.tag();
        let position = Position::parse(style(index, "position").unwrap_or("static"));
        let float = !position.is_out_of_flow()
            && !matches!(style(index, "float").unwrap_or("none"), "none" | "");
        let explicit_display = style(index, "display");
        let raw_display = explicit_display
            .or_else(|| initial_value("display", tag))
            .unwrap_or("inline");
        let mut display = Display::parse(raw_display);
        if float || position.is_out_of_flow() || parent_flex_or_grid {
            display = display.blockified();
        }
        if tag == Some("slot") && explicit_display.is_none() {
            display = Display::Contents;
        }
        if matches!(display, Display::None | Display::TableColumn) {
            return None;
        }
        if node == target {
            if display == Display::Contents {
                return None;
            }
            target_position = position;
            break;
        }
        let has_box = display.has_box();
        let contains_fixed = has_box && holds_fixed(|prop| style(index, prop), env);
        if has_box {
            parent_flex_or_grid = display == Display::FlexOrGrid;
        }
        ancestors.push(Ancestor {
            id: node,
            has_box,
            positioned: position.is_positioned(),
            contains_fixed,
        });
    }

    if target_position == Position::Fixed {
        let holder_index = ancestors
            .iter()
            .rposition(|anc| anc.has_box && anc.contains_fixed)?;
        let holder = ancestors[holder_index].id;
        if holder == dom.html {
            return climb(dom, target, false, &ancestors);
        }
        if sees(dom, target, holder) {
            return Some(holder);
        }
        return climb(dom, target, false, &ancestors[..holder_index]);
    }
    climb(dom, target, target_position == Position::Static, &ancestors)
}

/// Whether an element with a box establishes a containing block for fixed descendants, matching
/// `verve-layout`'s `containment` and `translation_of`.
fn holds_fixed<'a>(style: impl Fn(&str) -> Option<&'a str>, env: &Environment) -> bool {
    let set = |property: &str, none: &str| {
        style(property).is_some_and(|value| !value.trim().is_empty() && value.trim() != none)
    };
    let has_translate = style("translate").is_some_and(|text| {
        let text = text.trim();
        if text.is_empty() || text == "none" {
            return false;
        }
        let parts = words(text);
        let ok = |at: usize| match parts.get(at) {
            Some(part) => length_calc(part, 16., 16., env).is_some(),
            None => true,
        };
        parts
            .first()
            .is_some_and(|first| length_calc(first, 16., 16., env).is_some())
            && ok(1)
    });
    let transformed = set("transform", "none") || has_translate;
    let filtered = set("filter", "none") || set("backdrop-filter", "none");
    let turned = set("rotate", "none") || set("scale", "none") || set("perspective", "none");
    let contained = style("contain")
        .unwrap_or("none")
        .split_whitespace()
        .any(|word| matches!(word, "paint" | "layout" | "strict" | "content"));
    let will_change = style("will-change").unwrap_or("auto");
    let will = will_change
        .split(',')
        .any(|word| matches!(word.trim(), "transform" | "filter" | "perspective"));
    transformed || filtered || turned || contained || will
}

fn climb(dom: &Dom, node: NodeId, is_static: bool, ancestors: &[Ancestor]) -> Option<NodeId> {
    for anc in ancestors.iter().rev() {
        if !anc.has_box {
            continue;
        }
        let tag = dom.get(anc.id).and_then(|found| found.tag());
        let cell = is_static && matches!(tag, Some("td" | "th" | "table"));
        let makes_one = anc.id == dom.body || anc.positioned || anc.contains_fixed || cell;
        if makes_one && sees(dom, node, anc.id) {
            return Some(anc.id);
        }
    }
    None
}

/// Whether `ancestor` is in the tree of `node` or in one that holds it, shadow trees included.
fn sees(dom: &Dom, node: NodeId, ancestor: NodeId) -> bool {
    let wanted = dom.root_of(ancestor);
    let mut root = dom.root_of(node);
    loop {
        if root == wanted {
            return true;
        }
        match dom.shadow_host(root) {
            Some(host) => root = dom.root_of(host),
            None => return false,
        }
    }
}

//! CSS counters (CSS Lists 3 §4): `counter-reset`, `counter-increment` and `counter-set` as a
//! walk of the document in order, and what `counter()` and `counters()` read from them.
//!
//! A counter an element resets is in scope for that element, its descendants, and its
//! following siblings with theirs. A following sibling that resets the same name takes the
//! counter over rather than nesting inside it; a descendant that does starts a nested one,
//! which `counters()` shows after the outer.

use std::collections::HashMap;
use std::sync::Arc;

use super::cascade::Style;
use super::pseudo::PseudoElement;
use crate::dom::{Dom, NodeId};

/// The counters in scope at a place in the walk.
#[derive(Default)]
pub(super) struct Counters {
    /// For each name, its counters from the outermost, each with the level of the element
    /// siblings that created it.
    stacks: HashMap<String, Vec<(usize, i32)>>,
}

/// What `counter-reset` and its family do to a counter.
#[derive(Clone, Copy)]
enum Change {
    Reset,
    Increment,
    Set,
}

impl Change {
    /// Does this to one counter's stack for an element whose siblings are at `level`.
    fn to(self, stack: &mut Vec<(usize, i32)>, level: usize, amount: i32) {
        if matches!(self, Change::Reset) {
            return reset(stack, level, amount);
        }
        // A counter the element can not see is made on the spot, at zero.
        if stack.is_empty() {
            reset(stack, level, 0);
        }
        let top = &mut stack.last_mut().expect("a counter was just made").1;
        match self {
            Change::Increment => *top += amount,
            _ => *top = amount,
        }
    }
}

impl Counters {
    /// Applies the `counter-reset`, `counter-increment` and `counter-set` of an element whose
    /// siblings are at `level`, in that order.
    pub(super) fn apply(&mut self, style: &Style, level: usize) {
        for (property, change) in [
            ("counter-reset", Change::Reset),
            ("counter-increment", Change::Increment),
            ("counter-set", Change::Set),
        ] {
            let Some(value) = style.get(property) else {
                continue;
            };
            for (name, amount) in declarations(value, change) {
                change.to(self.stacks.entry(name).or_default(), level, amount);
            }
        }
    }

    /// The `list-item` counter, which no style sheet writes: a list resets it (to `start`, or to the
    /// number of its items when it is `reversed`), and each list item counts it, by one up or down
    /// or to its `value`. A page that says `list-item` in `counter-increment` or `counter-set` of
    /// an item is taken at its word; its `counter-reset` on a list is not (Electron 39.8.10 numbers
    /// `ol { counter-reset: list-item 10 } li { counter-increment: list-item 5 }` as 5, 10).
    fn list_item(
        &mut self,
        dom: &Dom,
        styles: &HashMap<NodeId, Arc<Style>>,
        id: NodeId,
        style: &Style,
        level: usize,
    ) {
        let names = |property: &str, change: Change| {
            style.get(property).is_some_and(|value| {
                declarations(value, change)
                    .iter()
                    .any(|(name, _)| name == LIST_ITEM)
            })
        };
        let tag = dom.get(id).and_then(|node| node.tag());
        if matches!(tag, Some("ol" | "ul" | "menu")) {
            let from = match tag {
                Some("ol") => ordered_start(dom, styles, id),
                _ => 0,
            };
            Change::Reset.to(
                self.stacks.entry(LIST_ITEM.into()).or_default(),
                level,
                from,
            );
        }
        let item = style
            .get("display")
            .is_some_and(|display| display == "list-item");
        if !item
            || names("counter-increment", Change::Increment)
            || names("counter-set", Change::Set)
        {
            return;
        }
        let stack = self.stacks.entry(LIST_ITEM.into()).or_default();
        match dom
            .get_attr(id, "value")
            .and_then(|v| v.trim().parse::<i32>().ok())
        {
            Some(value) if tag == Some("li") => Change::Set.to(stack, level, value),
            _ => Change::Increment.to(stack, level, step_of(dom, id)),
        }
    }

    /// Takes away the counters made by the siblings at `level`: their parent is done.
    fn close(&mut self, level: usize) {
        self.stacks.retain(|_, stack| {
            while stack.last().is_some_and(|(at, _)| *at >= level) {
                stack.pop();
            }
            !stack.is_empty()
        });
    }

    /// The text `counter(name, style)` reads, or `counters(name, separator, style)` when there
    /// is a separator.
    pub(super) fn text(&self, name: &str, separator: Option<&str>, style: &str) -> String {
        let values = self.stacks.get(name).map_or(&[][..], Vec::as_slice);
        match separator {
            Some(separator) => values
                .iter()
                .map(|(_, value)| counter_text(*value, style))
                .collect::<Vec<_>>()
                .join(separator),
            None => counter_text(values.last().map_or(0, |(_, value)| *value), style),
        }
    }
}

/// The counter every list item counts.
const LIST_ITEM: &str = "list-item";

/// How much a list item adds to the `list-item` counter: one, or minus one when the list it is in
/// is a `reversed` `<ol>`. That list is the nearest `ol`, `ul` or `menu` above it, however many
/// wrappers lie between (Electron 39.8.10: `<ol reversed><div><li>a</li></div><li>b</li></ol>`
/// counts down through both).
fn step_of(dom: &Dom, id: NodeId) -> i32 {
    let mut up = dom.flat_parent(id);
    while let Some(parent) = up {
        match dom.get(parent).and_then(|node| node.tag()) {
            Some("ol") => {
                return if dom.get_attr(parent, "reversed").is_some() {
                    -1
                } else {
                    1
                };
            }
            Some("ul" | "menu") => return 1,
            _ => up = dom.flat_parent(parent),
        }
    }
    1
}

/// What an `<ol>` resets `list-item` to, so that its first item comes out as the first number:
/// `start` less one, or for a `reversed` one, `start` (by default its number of items) plus one.
fn ordered_start(dom: &Dom, styles: &HashMap<NodeId, Arc<Style>>, ol: NodeId) -> i32 {
    let start = dom
        .get_attr(ol, "start")
        .and_then(|value| value.trim().parse::<i32>().ok());
    if dom.get_attr(ol, "reversed").is_none() {
        return start.unwrap_or(1).saturating_sub(1);
    }
    start
        .unwrap_or_else(|| items_of(dom, styles, ol))
        .saturating_add(1)
}

/// How many list items an `<ol>` has: those in it, not those of the lists inside it, and not
/// those that are not rendered (an item with `display: none`, or inside such an element).
fn items_of(dom: &Dom, styles: &HashMap<NodeId, Arc<Style>>, ol: NodeId) -> i32 {
    let mut count = 0;
    let mut stack = dom.flat_children(ol);
    while let Some(id) = stack.pop() {
        let Some(node) = dom.get(id).filter(|node| node.is_element()) else {
            continue;
        };
        if matches!(node.tag(), Some("ol" | "ul" | "menu")) {
            continue;
        }
        if styles
            .get(&id)
            .is_some_and(|style| style.get("display").is_some_and(|d| d == "none"))
        {
            continue;
        }
        if styles
            .get(&id)
            .is_some_and(|style| style.get("display").is_some_and(|d| d == "list-item"))
        {
            count += 1;
        }
        stack.extend(dom.flat_children(id));
    }
    count
}

/// A reset at `level`: the counter a preceding sibling made is taken over, any other is
/// nested inside.
fn reset(stack: &mut Vec<(usize, i32)>, level: usize, amount: i32) {
    match stack.last_mut() {
        Some(top) if top.0 == level => top.1 = amount,
        _ => stack.push((level, amount)),
    }
}

/// `item 2 page` as the pairs `counter-reset` takes: a number right after a name is that
/// counter's amount, which is one unless it is a reset's, which is zero.
fn declarations(value: &str, change: Change) -> Vec<(String, i32)> {
    let default = match change {
        Change::Reset => 0,
        Change::Increment | Change::Set => 1,
    };
    let mut out = Vec::new();
    let mut words = value.split_whitespace().peekable();
    while let Some(name) = words.next() {
        if name.eq_ignore_ascii_case("none") {
            continue;
        }
        let amount = match words.peek().and_then(|next| next.parse::<i32>().ok()) {
            Some(amount) => {
                words.next();
                amount
            }
            None => default,
        };
        out.push((name.to_owned(), amount));
    }
    out
}

/// Walks the elements of `dom` in document order, the way counters are counted, and calls
/// `at` for each box of an element that may count or read a counter: its `::marker` and
/// `::before` once the element's own counter properties are applied, its `::after` once its
/// children are done. A box is the element's first or last child, so `at` is given the level
/// its siblings are at, and applies the box's own counter properties there before reading.
/// An element that is not rendered counts nothing, nor do its children.
pub(super) fn walk(
    dom: &Dom,
    styles: &HashMap<NodeId, Arc<Style>>,
    mut at: impl FnMut(NodeId, PseudoElement, usize, &mut Counters),
) {
    enum Step {
        Enter(NodeId, usize),
        After(NodeId, usize),
        Leave(usize),
    }
    let mut counters = Counters::default();
    let mut stack = vec![Step::Enter(dom.document, 0)];
    while let Some(step) = stack.pop() {
        match step {
            Step::Enter(id, level) => {
                let style = styles
                    .get(&id)
                    .filter(|style| style.get("display").is_none_or(|display| display != "none"));
                if let Some(style) = style {
                    counters.apply(style, level);
                    counters.list_item(dom, styles, id, style, level);
                    at(id, PseudoElement::Marker, level + 1, &mut counters);
                    at(id, PseudoElement::Before, level + 1, &mut counters);
                } else if dom.get(id).is_some_and(|node| node.is_element()) {
                    continue;
                }
                stack.push(Step::Leave(level + 1));
                stack.push(Step::After(id, level + 1));
                stack.extend(
                    dom.flat_children(id)
                        .into_iter()
                        .rev()
                        .map(|child| Step::Enter(child, level + 1)),
                );
            }
            Step::After(id, level) => at(id, PseudoElement::After, level, &mut counters),
            Step::Leave(level) => counters.close(level),
        }
    }
}

/// A counter's value as `style` writes it.
fn counter_text(value: i32, style: &str) -> String {
    match style.trim().to_ascii_lowercase().as_str() {
        "lower-alpha" | "lower-latin" => alpha(value, &latin('a')),
        "upper-alpha" | "upper-latin" => alpha(value, &latin('A')),
        "lower-greek" => alpha(value, &LOWER_GREEK),
        "lower-roman" => roman(value).to_lowercase(),
        "upper-roman" => roman(value),
        // The sign counts toward the two digits (Electron 39.8.10: `-1`, `00`, `01`, and `-12`).
        "decimal-leading-zero" => format!("{value:02}"),
        "cjk-decimal" => cjk_decimal(value),
        "simp-chinese-informal" | "cjk-ideographic" => cjk_informal(value, false),
        "trad-chinese-informal" => cjk_informal(value, true),
        "none" => String::new(),
        _ => value.to_string(),
    }
}

fn cjk_decimal(value: i32) -> String {
    const DIGITS: [char; 10] = ['〇', '一', '二', '三', '四', '五', '六', '七', '八', '九'];
    if value < 0 {
        return format!("-{}", cjk_decimal(-value));
    }
    value
        .to_string()
        .bytes()
        .map(|b| DIGITS[(b - b'0') as usize])
        .collect()
}

fn cjk_informal(value: i32, trad: bool) -> String {
    const DIGITS: [char; 10] = ['零', '一', '二', '三', '四', '五', '六', '七', '八', '九'];
    const UNITS: [char; 4] = ['\0', '十', '百', '千'];
    if value < 0 {
        let neg = if trad { '負' } else { '负' };
        return format!("{neg}{}", cjk_informal(-value, trad));
    }
    if value == 0 {
        return "零".to_owned();
    }
    if value > 9999 {
        return cjk_decimal(value);
    }
    let mut out = String::new();
    let mut n = value;
    let mut parts = [0usize; 4];
    for slot in &mut parts {
        *slot = (n % 10) as usize;
        n /= 10;
    }
    let mut need_zero = false;
    for pos in (0..4).rev() {
        let d = parts[pos];
        if d == 0 {
            if !out.is_empty() {
                need_zero = true;
            }
            continue;
        }
        if need_zero {
            out.push('零');
            need_zero = false;
        }
        // In informal Chinese, 10..19 omits leading '一' before '十' (`十`, `十一`..`十九`).
        if !(pos == 1 && d == 1 && out.is_empty()) {
            out.push(DIGITS[d]);
        }
        if pos > 0 {
            out.push(UNITS[pos]);
        }
    }
    out
}

/// The twenty-six letters from `first`.
fn latin(first: char) -> Vec<char> {
    (0..26u8).map(|n| char::from(first as u8 + n)).collect()
}

/// The twenty-four letters Chromium counts `lower-greek` in (no final sigma).
const LOWER_GREEK: [char; 24] = [
    'α', 'β', 'γ', 'δ', 'ε', 'ζ', 'η', 'θ', 'ι', 'κ', 'λ', 'μ', 'ν', 'ξ', 'ο', 'π', 'ρ', 'σ', 'τ',
    'υ', 'φ', 'χ', 'ψ', 'ω',
];

/// `a`, `b`… `z`, `aa`… as the alphabetic list styles count, in the letters of `symbols`; a number
/// that is not positive is written as it is.
fn alpha(value: i32, symbols: &[char]) -> String {
    if value < 1 {
        return value.to_string();
    }
    let base = symbols.len() as i32;
    let mut rest = value;
    let mut out = Vec::new();
    while rest > 0 {
        rest -= 1;
        out.push(symbols[(rest % base) as usize]);
        rest /= base;
    }
    out.iter().rev().collect()
}

fn roman(value: i32) -> String {
    const STEPS: &[(i32, &str)] = &[
        (1000, "M"),
        (900, "CM"),
        (500, "D"),
        (400, "CD"),
        (100, "C"),
        (90, "XC"),
        (50, "L"),
        (40, "XL"),
        (10, "X"),
        (9, "IX"),
        (5, "V"),
        (4, "IV"),
        (1, "I"),
    ];
    if !(1..=3999).contains(&value) {
        return value.to_string();
    }
    let mut left = value;
    let mut out = String::new();
    for (step, text) in STEPS {
        while left >= *step {
            out.push_str(text);
            left -= step;
        }
    }
    out
}

//! HTML presentational hints: legacy attributes (`bgcolor`, `width`, `align`, `border`…) mapped
//! to zero-specificity author declarations (CSS Cascading 4 §6.4.4), so any author rule overrides
//! them while they beat user-agent defaults. What each attribute maps to is HTML §15.3 to §15.4,
//! as Chromium 142 has it.

use super::Environment;
use super::sheet::Declaration;
use crate::canvas::sources::chosen_source;
use crate::dom::{Dom, Namespace, Node, NodeId};

/// The declarations an element's attributes stand for, as they are collected.
struct Hints<'a> {
    node: &'a Node,
    out: Vec<Declaration>,
}

/// An HTML dimension value: pixels, or a share of what the property is relative to.
#[derive(Clone, Copy)]
enum HtmlLength {
    Pixels(f64),
    Percent(f64),
}

impl HtmlLength {
    /// The rules for parsing dimension values (HTML §2.3.4.4): what follows the number is
    /// ignored unless it is a percent sign.
    fn parse(raw: &str) -> Option<Self> {
        let text = raw.trim_start_matches(is_html_space);
        let digits = text.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        let mut end = digits;
        if text[digits..].starts_with('.') {
            let fraction = &text[digits + 1..];
            end += 1 + fraction.bytes().take_while(u8::is_ascii_digit).count();
        }
        let number = text[..end].trim_end_matches('.').parse::<f64>().ok()?;
        Some(if text[end..].starts_with('%') {
            Self::Percent(number)
        } else {
            Self::Pixels(number)
        })
    }

    fn is_zero(self) -> bool {
        let (Self::Pixels(number) | Self::Percent(number)) = self;
        number == 0.
    }

    fn css(self) -> String {
        match self {
            Self::Pixels(number) => format!("{number}px"),
            Self::Percent(number) => format!("{number}%"),
        }
    }
}

fn is_html_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0c')
}

/// The rules for parsing integers (HTML §2.3.4.1), which ignore what follows the number.
fn parse_integer(raw: &str) -> Option<i32> {
    let text = raw.trim_start_matches(is_html_space);
    let (sign, digits) = match text.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, text.strip_prefix('+').unwrap_or(text)),
    };
    let end = digits.bytes().take_while(u8::is_ascii_digit).count();
    let number = digits[..end].parse::<i32>().ok()?;
    Some(sign * number)
}

fn parse_non_negative(raw: &str) -> Option<i32> {
    parse_integer(raw).filter(|number| *number >= 0)
}

/// The rules for parsing a legacy colour value (HTML §2.3.6), which make a colour of any text.
fn parse_legacy_color(raw: &str) -> Option<String> {
    let text = raw.trim_matches(is_html_space);
    if text.is_empty() || text.eq_ignore_ascii_case("transparent") {
        return None;
    }
    if text.bytes().all(|b| b.is_ascii_alphabetic())
        && super::color::named(&text.to_ascii_lowercase()).is_some()
    {
        return Some(text.to_ascii_lowercase());
    }
    let hex = text.strip_prefix('#');
    if let Some(hex) = hex
        && matches!(hex.len(), 3 | 6)
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Some(format!("#{hex}"));
    }
    let mut digits: Vec<char> = hex
        .unwrap_or(text)
        .chars()
        .take(128)
        .flat_map(|c| {
            // A character past the basic plane counts as two.
            let shown = if c.is_ascii_hexdigit() { c } else { '0' };
            std::iter::repeat_n(shown, c.len_utf16())
        })
        .take(128)
        .collect();
    while digits.is_empty() || !digits.len().is_multiple_of(3) {
        digits.push('0');
    }
    let length = digits.len() / 3;
    let mut skipped = length.saturating_sub(8);
    let starts_with_zeros = |at: usize| (0..3).all(|part| digits[part * length + at] == '0');
    while length - skipped > 2 && starts_with_zeros(skipped) {
        skipped += 1;
    }
    let mut color = String::from("#");
    for part in digits.chunks(length) {
        let shown = &part[skipped..length.min(skipped + 2)];
        if shown.len() == 1 {
            color.push('0');
        }
        color.extend(shown);
    }
    Some(color)
}

fn parse_font_size(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim_start_matches(is_html_space);
    let number = parse_integer(trimmed)?;
    let is_step = trimmed.starts_with(['+', '-']);
    let level = if is_step {
        3_i32.saturating_add(number)
    } else {
        number
    };
    Some(match level.clamp(1, 7) {
        1 => "x-small",
        2 => "small",
        3 => "medium",
        4 => "large",
        5 => "x-large",
        6 => "xx-large",
        _ => "xxx-large",
    })
}

const SIDES: [&str; 4] = ["top", "right", "bottom", "left"];

impl Hints<'_> {
    fn declare(&mut self, name: &str, value: impl Into<String>) {
        self.out.push(Declaration {
            name: name.to_owned(),
            value: value.into(),
            important: false,
        });
    }

    fn declare_length(&mut self, attribute: &str, properties: &[&str]) {
        if let Some(length) = self.node.attr(attribute).and_then(HtmlLength::parse) {
            for property in properties {
                self.declare(property, length.css());
            }
        }
    }

    /// The same for an attribute that says nothing with a zero.
    fn declare_nonzero_length(&mut self, attribute: &str) {
        let length = self.node.attr(attribute).and_then(HtmlLength::parse);
        if let Some(length) = length.filter(|length| !length.is_zero()) {
            self.declare(attribute, length.css());
        }
    }

    fn declare_color(&mut self, attribute: &str, property: &str) {
        if let Some(color) = self.node.attr(attribute).and_then(parse_legacy_color) {
            self.declare(property, color);
        }
    }

    fn declare_background(&mut self) {
        let Some(url) = self.node.attr("background").map(str::trim) else {
            return;
        };
        if !url.is_empty() {
            let escaped = url.replace('\\', "\\\\").replace('"', "\\\"");
            let one_line = escaped.replace(['\n', '\r', '\x0c'], "");
            self.declare("background-image", format!("url(\"{one_line}\")"));
        }
    }

    /// The ratio of a picture from the `width` and `height` of `node`, so that it has its room
    /// before it is loaded.
    fn declare_ratio(&mut self, node: &Node) {
        let side = |name| match node.attr(name).and_then(HtmlLength::parse) {
            Some(HtmlLength::Pixels(number)) => Some(number),
            _ => None,
        };
        if let (Some(width), Some(height)) = (side("width"), side("height")) {
            self.declare("aspect-ratio", format!("auto {width} / {height}"));
        }
    }

    /// `width`, `height`, `hspace`, `vspace` and `align` of what is shown in place of an element.
    fn declare_replaced(&mut self) {
        self.declare_length("width", &["width"]);
        self.declare_length("height", &["height"]);
        self.declare_room();
        self.declare_place();
    }

    /// `hspace` and `vspace`, the room around it.
    fn declare_room(&mut self) {
        self.declare_length("hspace", &["margin-left", "margin-right"]);
        self.declare_length("vspace", &["margin-top", "margin-bottom"]);
    }

    /// The size of the picture an `<img>` shows: as its `<source>` says it, if that has a width or
    /// a height (HTML §15.4.3).
    fn declare_picture_size(&mut self, dom: &Dom, env: &Environment, id: NodeId) {
        let source = chosen_source(dom, env, id).and_then(|(source, _)| dom.get(source));
        let source = source
            .filter(|source| source.attr("width").is_some() || source.attr("height").is_some());
        let node = source.unwrap_or(self.node);
        for side in ["width", "height"] {
            if let Some(length) = node.attr(side).and_then(HtmlLength::parse) {
                self.declare(side, length.css());
            }
        }
        self.declare_ratio(node);
    }

    /// `align` of what is shown in place of an element, which floats it or moves it on its line.
    fn declare_place(&mut self) {
        let align = self.node.attr("align").unwrap_or("").to_ascii_lowercase();
        let (float, vertical) = match align.as_str() {
            "left" => (Some("left"), "top"),
            "right" => (Some("right"), "top"),
            "top" => (None, "top"),
            "absmiddle" | "abscenter" | "center" => (None, "middle"),
            "middle" => (None, "-webkit-baseline-middle"),
            "absbottom" => (None, "bottom"),
            "bottom" => (None, "baseline"),
            "texttop" => (None, "text-top"),
            _ => return,
        };
        if let Some(float) = float {
            self.declare("float", float);
        }
        self.declare("vertical-align", vertical);
    }

    fn declare_solid_border(&mut self) {
        if let Some(border) = self.node.attr("border") {
            let width = parse_non_negative(border).unwrap_or(0);
            self.declare("border-width", format!("{width}px"));
            self.declare("border-style", "solid");
        }
    }

    fn declare_body(&mut self) {
        let sides = [
            ("leftmargin", ["margin-left", "margin-right"]),
            ("topmargin", ["margin-top", "margin-bottom"]),
            ("marginwidth", ["margin-left", "margin-right"]),
            ("marginheight", ["margin-top", "margin-bottom"]),
        ];
        for (attribute, properties) in sides {
            self.declare_length(attribute, &properties);
        }
        self.declare_background();
        self.declare_color("bgcolor", "background-color");
        self.declare_color("text", "color");
    }

    fn declare_rule(&mut self) {
        let is_colored = self.node.attr("color").is_some();
        let (left, right) = match self.node.attr("align").map(str::to_ascii_lowercase) {
            Some(align) if align == "left" => ("0px", "auto"),
            Some(align) if align == "right" => ("auto", "0px"),
            Some(_) => ("auto", "auto"),
            None => ("", ""),
        };
        if !left.is_empty() {
            self.declare("margin-left", left);
            self.declare("margin-right", right);
        }
        self.declare_length("width", &["width"]);
        if is_colored {
            self.declare("border-style", "solid");
            self.declare_color("color", "border-color");
            self.declare_color("color", "background-color");
        } else if self.node.attr("noshade").is_some() {
            self.declare("border-style", "solid");
            self.declare("border-color", "darkgray");
            self.declare("background-color", "darkgray");
        }
        match self
            .node
            .attr("size")
            .map(|s| parse_integer(s).unwrap_or(0))
        {
            Some(size) if size <= 1 => self.declare("border-bottom-width", "0px"),
            Some(size) => self.declare("height", format!("{}px", size - 2)),
            None => {}
        }
    }

    fn declare_font(&mut self) {
        self.declare_color("color", "color");
        if let Some(size) = self.node.attr("size").and_then(parse_font_size) {
            self.declare("font-size", size);
        }
        if let Some(face) = self.node.attr("face").map(str::trim)
            && !face.is_empty()
        {
            self.declare("font-family", face);
        }
    }

    fn declare_list_type(&mut self, tag: &str) {
        let Some(kind) = self.node.attr("type") else {
            return;
        };
        let lower = kind.to_ascii_lowercase();
        let numbered = match kind {
            "a" => Some("lower-alpha"),
            "A" => Some("upper-alpha"),
            "i" => Some("lower-roman"),
            "I" => Some("upper-roman"),
            "1" => Some("decimal"),
            _ => None,
        };
        let bullet = match lower.as_str() {
            "disc" => Some("disc"),
            "circle" => Some("circle"),
            "square" => Some("square"),
            "none" => Some("none"),
            _ => None,
        };
        let style = match tag {
            "ol" => numbered,
            "ul" => bullet,
            _ => numbered.or(bullet),
        };
        if let Some(style) = style {
            self.declare("list-style-type", style);
        }
    }

    fn declare_table(&mut self) {
        let node = self.node;
        self.declare_nonzero_length("width");
        self.declare_length("height", &["height"]);
        self.declare_background();
        self.declare_color("bgcolor", "background-color");
        if let Some(spacing) = node.attr("cellspacing").and_then(HtmlLength::parse)
            && let HtmlLength::Pixels(_) = spacing
        {
            self.declare("border-spacing", spacing.css());
        }
        match node.attr("align").map(str::to_ascii_lowercase).as_deref() {
            Some("center") => {
                self.declare("margin-inline-start", "auto");
                self.declare("margin-inline-end", "auto");
            }
            Some(side @ ("left" | "right")) => self.declare("float", side),
            _ => {}
        }
        let borders = TableBorders::of(node);
        if let Some(width) = borders.width {
            self.declare("border-width", format!("{width}px"));
        }
        self.declare_color("bordercolor", "border-color");
        if borders.rules.is_some() {
            self.declare("border-collapse", "collapse");
        }
        if let Some(shown) = node.attr("frame").and_then(framed_sides) {
            self.declare("border-width", "1px");
            for (side, shown) in SIDES.iter().zip(shown) {
                let style = if shown { "solid" } else { "hidden" };
                self.declare(&format!("border-{side}-style"), style);
            }
        } else if borders.is_colored {
            self.declare("border-style", "solid");
        } else if borders.width.is_some_and(|width| width > 0) {
            self.declare("border-style", "outset");
        } else if borders.rules.is_some() {
            // It wins over the borders of the cells beside it.
            self.declare("border-style", "hidden");
        }
    }

    /// What the parts of a table have in common.
    fn declare_table_part(&mut self, is_cell: bool) {
        self.declare_background();
        self.declare_color("bgcolor", "background-color");
        if is_cell {
            self.declare_nonzero_length("width");
            self.declare_nonzero_length("height");
            if self.node.attr("nowrap").is_some() {
                self.declare("white-space", "nowrap");
            }
        } else {
            self.declare_length("height", &["height"]);
        }
        let align = match self.node.attr("valign").map(str::to_ascii_lowercase) {
            Some(valign) => match valign.as_str() {
                "top" => "top",
                "middle" => "middle",
                "bottom" => "bottom",
                "baseline" => "baseline",
                _ => return,
            },
            None => return,
        };
        self.declare("vertical-align", align);
    }

    /// The borders a cell or a group of rows or columns has by the attributes of its table.
    fn declare_from_table(&mut self, tag: &str, table: &Node) {
        let borders = TableBorders::of(table);
        let mut rule = |sides: &[&str], width: &str, style: &str| {
            for side in sides {
                self.declare(&format!("border-{side}-width"), width);
                self.declare(&format!("border-{side}-style"), style);
                self.declare(&format!("border-{side}-color"), "inherit");
            }
        };
        let is_group = matches!(tag, "thead" | "tbody" | "tfoot" | "colgroup");
        match (&borders.rules, is_group) {
            (Some(Rules::Groups), true) if tag == "colgroup" => {
                rule(&["left", "right"], "1px", "solid");
            }
            (Some(Rules::Groups), true) => rule(&["top", "bottom"], "1px", "solid"),
            (_, true) | (Some(Rules::None | Rules::Groups), _) => {}
            (Some(Rules::All), _) => rule(&SIDES, "1px", "solid"),
            (Some(Rules::Cols), _) => rule(&["left", "right"], "1px", "solid"),
            (Some(Rules::Rows), _) => rule(&["top", "bottom"], "1px", "solid"),
            (None, _) if borders.width.is_none_or(|width| width == 0) => {}
            (None, _) if borders.is_colored => rule(&SIDES, "1px", "solid"),
            (None, _) => rule(&SIDES, "1px", "inset"),
        }
        if !is_group && let Some(padding) = table.attr("cellpadding").and_then(parse_non_negative) {
            self.declare("padding", format!("{padding}px"));
        }
    }

    /// `align` of the elements that have text in them, and of those that hold blocks too.
    fn declare_text_align(&mut self, tag: &str) {
        let Some(align) = self.node.attr("align") else {
            return;
        };
        let aligns_blocks = matches!(
            tag,
            "div" | "p" | "td" | "th" | "tr" | "thead" | "tbody" | "tfoot"
        );
        let value = match align.trim().to_ascii_lowercase().as_str() {
            "left" if aligns_blocks => "-webkit-left",
            "right" if aligns_blocks => "-webkit-right",
            "center" | "middle" if aligns_blocks => "-webkit-center",
            "left" => "left",
            "right" => "right",
            "center" | "middle" | "absmiddle" => "center",
            "justify" => "justify",
            _ => return,
        };
        self.declare("text-align", value);
    }
}

/// Which lines of a table its `rules` attribute draws.
enum Rules {
    None,
    Groups,
    Rows,
    Cols,
    All,
}

/// The borders the attributes of a table ask for.
struct TableBorders {
    width: Option<i32>,
    is_colored: bool,
    rules: Option<Rules>,
}

impl TableBorders {
    fn of(table: &Node) -> Self {
        let rules = table.attr("rules").map(str::to_ascii_lowercase);
        Self {
            // A `border` that is no number is one pixel.
            width: (table.attr("border")).map(|border| parse_non_negative(border).unwrap_or(1)),
            is_colored: table.attr("bordercolor").is_some_and(|c| !c.is_empty()),
            rules: match rules.as_deref() {
                Some("none") => Some(Rules::None),
                Some("groups") => Some(Rules::Groups),
                Some("rows") => Some(Rules::Rows),
                Some("cols") => Some(Rules::Cols),
                Some("all") => Some(Rules::All),
                _ => None,
            },
        }
    }
}

/// The sides of a table its `frame` attribute draws, from the top clockwise.
fn framed_sides(frame: &str) -> Option<[bool; 4]> {
    Some(match frame.to_ascii_lowercase().as_str() {
        "void" => [false; 4],
        "above" => [true, false, false, false],
        "below" => [false, false, true, false],
        "hsides" => [true, false, true, false],
        "vsides" => [false, true, false, true],
        "lhs" => [false, false, false, true],
        "rhs" => [false, true, false, false],
        "box" | "border" => [true; 4],
        _ => return None,
    })
}

/// The `<table>` a part of a table is in.
fn table_of(dom: &Dom, part: NodeId) -> Option<&Node> {
    let mut at = dom.parent(part);
    while let Some(cur) = at {
        let node = dom.get(cur)?;
        match node.tag() {
            Some("table") if node.namespace == Namespace::Html => return Some(node),
            Some("tr" | "tbody" | "thead" | "tfoot" | "colgroup") => at = dom.parent(cur),
            _ => return None,
        }
    }
    None
}

fn svg_hints(node: &Node) -> Vec<Declaration> {
    let mut hints = Hints {
        node,
        out: Vec::new(),
    };
    for (attribute, value) in node.attrs() {
        let name = attribute.as_ref();
        if !matches!(
            name,
            "color"
                | "display"
                | "visibility"
                | "opacity"
                | "overflow"
                | "cursor"
                | "fill"
                | "fill-opacity"
                | "fill-rule"
                | "stroke"
                | "stroke-width"
                | "stroke-opacity"
                | "stroke-linecap"
                | "stroke-linejoin"
                | "stroke-miterlimit"
                | "stroke-dasharray"
                | "stroke-dashoffset"
                | "clip"
                | "clip-path"
                | "clip-rule"
                | "marker-start"
                | "marker-mid"
                | "marker-end"
                | "alignment-baseline"
                | "dominant-baseline"
                | "baseline-shift"
                | "vector-effect"
                | "stop-color"
                | "stop-opacity"
                | "flood-color"
                | "flood-opacity"
                | "font-family"
                | "font-size"
                | "font-style"
                | "font-weight"
                | "font-stretch"
                | "text-anchor"
                | "text-rendering"
                | "letter-spacing"
                | "word-spacing"
                | "direction"
                | "writing-mode"
                | "pointer-events"
                | "paint-order"
                | "shape-rendering"
        ) {
            continue;
        }
        let value = value.trim();
        if value.is_empty() || value.contains([';', '!']) {
            continue;
        }
        if matches!(
            name,
            "stroke-width" | "stroke-dashoffset" | "font-size" | "baseline-shift"
        ) && let Ok(number) = value.parse::<f32>()
        {
            if number.is_finite()
                && (number >= 0. || matches!(name, "stroke-dashoffset" | "baseline-shift"))
            {
                hints.declare(name, format!("{number}px"));
            }
        } else if super::sheet::takes(name, value) {
            hints.declare(name, value);
        }
    }
    hints.out
}

fn declare_embedded(hints: &mut Hints<'_>, tag: &str) {
    let node = hints.node;
    match tag {
        "video" => {
            hints.declare_length("width", &["width"]);
            hints.declare_length("height", &["height"]);
            hints.declare_ratio(node);
        }
        "object" => {
            hints.declare_replaced();
            hints.declare_solid_border();
        }
        "embed" => {
            hints.declare_replaced();
            if node.attr("hidden").is_some() {
                hints.declare("width", "0px");
                hints.declare("height", "0px");
            }
        }
        "iframe" => {
            hints.declare_length("width", &["width"]);
            hints.declare_length("height", &["height"]);
            hints.declare_place();
            let frameborder = node.attr("frameborder");
            if frameborder.is_some_and(|raw| parse_integer(raw).unwrap_or(0) == 0) {
                hints.declare("border-width", "0px");
            }
        }
        "input"
            if node
                .attr("type")
                .is_some_and(|t| t.eq_ignore_ascii_case("image")) =>
        {
            hints.declare_replaced();
            hints.declare_ratio(node);
            hints.declare_solid_border();
        }
        _ => {}
    }
}

/// The presentational hints of `node`: the declarations its attributes stand for.
pub(super) fn presentational(
    dom: &Dom,
    env: &Environment,
    id: NodeId,
    node: &Node,
) -> Vec<Declaration> {
    if node.namespace == Namespace::Svg {
        return svg_hints(node);
    }
    if node.namespace != Namespace::Html {
        return Vec::new();
    }
    let Some(tag) = node.tag() else {
        return Vec::new();
    };
    let takes_from_table = matches!(tag, "td" | "th" | "thead" | "tbody" | "tfoot" | "colgroup");
    // A picture takes its size from its `<source>` too.
    if node.attrs().is_empty() && !takes_from_table && !matches!(tag, "img" | "html") {
        return Vec::new();
    }
    let mut hints = Hints {
        node,
        out: Vec::new(),
    };
    if takes_from_table && let Some(table) = table_of(dom, id) {
        hints.declare_from_table(tag, table);
    }
    match tag {
        "table" => hints.declare_table(),
        "td" | "th" => hints.declare_table_part(true),
        "tr" | "thead" | "tbody" | "tfoot" => hints.declare_table_part(false),
        "col" | "colgroup" => hints.declare_length("width", &["width"]),
        "html" => {
            if let Some(scheme) = dom.page_scheme(id) {
                hints.declare("color-scheme", scheme);
            }
        }
        "body" => hints.declare_body(),
        "hr" => hints.declare_rule(),
        "font" => hints.declare_font(),
        "ol" | "ul" | "li" => hints.declare_list_type(tag),
        "img" => {
            hints.declare_picture_size(dom, env, id);
            hints.declare_room();
            hints.declare_place();
            hints.declare_solid_border();
        }
        "video" | "object" | "embed" | "iframe" | "input" => declare_embedded(&mut hints, tag),
        "marquee" => {
            hints.declare_replaced();
            hints.declare_color("bgcolor", "background-color");
        }
        "br" => {
            let clear = node.attr("clear").map(str::to_ascii_lowercase);
            match clear.as_deref() {
                Some("all" | "both") => hints.declare("clear", "both"),
                Some(side @ ("left" | "right")) => hints.declare("clear", side),
                _ => {}
            }
        }
        "pre" if node.attr("wrap").is_some() => hints.declare("white-space", "pre-wrap"),
        "a" if node.attr("href").is_some() => {
            // The colour of links the page's body asks for.
            let body = dom.get(dom.body).and_then(|body| body.attr("link"));
            if let Some(color) = body.and_then(parse_legacy_color) {
                hints.declare("color", color);
            }
        }
        _ => {}
    }
    if matches!(
        tag,
        "td" | "th" | "tr" | "thead" | "tbody" | "tfoot" | "div" | "p" | "legend"
    ) || is_heading(tag)
    {
        hints.declare_text_align(tag);
    }
    hints.out
}

fn is_heading(tag: &str) -> bool {
    matches!(tag, "h1" | "h2" | "h3" | "h4" | "h5" | "h6")
}

#[cfg(test)]
mod tests {
    use super::*;

    // The colours are what Chromium 142 makes of the same `bgcolor` values.
    #[test]
    fn legacy_colors_are_read_from_any_text() {
        let color = |raw| parse_legacy_color(raw).unwrap_or_default();
        assert_eq!(color("Red"), "red");
        assert_eq!(color("#f60"), "#f60");
        assert_eq!(color("ff6600"), "#ff6600");
        assert_eq!(color("chucknorris"), "#c00000");
        assert_eq!(color("f"), "#0f0000");
        assert_eq!(color("#123456789"), "#124578");
        assert_eq!(color(" "), "");
        assert_eq!(color("transparent"), "");
    }

    #[test]
    fn lengths_end_where_their_number_does() {
        let length = |raw| HtmlLength::parse(raw).map(HtmlLength::css);
        assert_eq!(length(" 200.25in").as_deref(), Some("200.25px"));
        assert_eq!(length("200.%").as_deref(), Some("200%"));
        assert_eq!(length("20.25e2").as_deref(), Some("20.25px"));
        assert_eq!(length("+200"), None);
        assert_eq!(length(".5"), None);
    }
}

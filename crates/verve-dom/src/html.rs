//! Markup both ways: read into nodes of [`crate::dom`] (a page as it loads, `innerHTML`,
//! `DOMParser`, `document.write`), and nodes written out (`innerHTML`, `outerHTML`,
//! `XMLSerializer`).
//!
//! Reading is the HTML standard's parser: [`tokenizer`] turns the markup into tokens and
//! [`tree`] builds the tree from them, insertion mode by insertion mode. No script runs here:
//! a page's parse stops after each `<script>` it completes, for the page to run it
//! ([`StreamParser`]); everywhere else a `<script>` is kept inert, as one set through
//! `innerHTML` is in a browser.

mod entities;
mod tokenizer;
mod tree;
mod write;

pub(crate) use entities::named;
pub use write::{inner, inner_xml, outer, outer_xml};

use crate::dom::{Dom, Namespace, NodeId};
use tokenizer::Tokenizer;
use tree::{Reserved, TreeBuilder};

const VOID: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track",
    "wbr", "param", "keygen", "frame", "basefont", "bgsound",
];

/// Elements whose content is written out as it is, and whether references in it are read
/// (`textarea` and `title` are escaped when written).
fn raw_text(tag: &str) -> Option<bool> {
    match tag {
        "script" | "style" | "xmp" | "iframe" | "noembed" | "noframes" | "noscript"
        | "plaintext" => Some(false),
        "textarea" | "title" => Some(true),
        _ => None,
    }
}

/// Reads `markup` into `parent`, after what is already there, as `innerHTML` does: as the
/// inside of `parent`, when it is an element, or else of a `<body>`.
pub fn parse_into(dom: &mut Dom, parent: NodeId, markup: &str) {
    parse_fragment(dom, parent, parent, markup);
}

/// Reads `markup` into `parent` as the inside of `context_element` would be read (HTML's
/// fragment parsing algorithm): `svg.innerHTML = '<path/>'` reads SVG, `tr.innerHTML` cells.
/// A shadow root's markup is read as its host's.
pub fn parse_fragment(dom: &mut Dom, parent: NodeId, context_element: NodeId, markup: &str) {
    let _tag = verve::alloc_tag::scope(verve::alloc_tag::PARSE);
    let context = dom.shadow_host(context_element).unwrap_or(context_element);
    let mut parser = Parser::new(TreeBuilder::fragment(dom, parent, context));
    parser.read_all(dom, markup);
}

/// Same, for a fragment whose scripts run when it is put in a page (a range's contextual
/// fragment; `innerHTML`'s never do).
pub fn parse_runnable(dom: &mut Dom, parent: NodeId, markup: &str) {
    parse_into(dom, parent, markup);
    dom.let_scripts_run(parent);
}

/// The `<html>`, `<head>` and `<body>` a document was made with, which its parse puts the
/// markup's in.
fn reserved(dom: &Dom, document: NodeId) -> Reserved {
    let child = |parent: NodeId, tag: &str| {
        dom.children(parent).iter().copied().find(|c| {
            dom.get(*c)
                .is_some_and(|n| n.namespace == Namespace::Html && n.tag() == Some(tag))
        })
    };
    let html = child(document, "html");
    Reserved {
        html,
        head: html.and_then(|html| child(html, "head")),
        body: html.and_then(|html| child(html, "body")),
    }
}

/// Reads a whole page into a document made with [`Dom::create_html_document`].
pub fn parse_document(dom: &mut Dom, document: NodeId, markup: &str) {
    let _tag = verve::alloc_tag::scope(verve::alloc_tag::PARSE);
    let reserved = reserved(dom, document);
    let mut parser = Parser::new(TreeBuilder::document(document, reserved, false));
    parser.read_all(dom, markup);
}

/// A processing instruction node, `<?target data>`.
fn process_instruction_node(dom: &mut Dom, target: &str, data: &str) -> NodeId {
    dom.create_processing_instruction(target, data)
}

/// What a [`StreamParser`] needs of its caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// All the markup given has been read; more may come, or [`StreamParser::finish`].
    NeedMore,
    /// A `<script>` is complete and in the tree: the page runs it, then steps again.
    Script(NodeId),
    /// The markup has ended and been read to the end.
    Done,
}

/// The tokenizer and tree builder of one parse, the tokenizer put in the states the tree
/// builder asks for between tokens.
struct Parser {
    tokenizer: Tokenizer,
    builder: TreeBuilder,
}

impl Parser {
    fn new(builder: TreeBuilder) -> Self {
        let mut parser = Self {
            tokenizer: Tokenizer::default(),
            builder,
        };
        parser.apply_state();
        parser
    }

    fn apply_state(&mut self) {
        if let Some(state) = self.builder.next_state.take() {
            self.tokenizer.state = state;
        }
    }

    /// Reads `text` as far as it goes (to its end, when `eof`, the end of the file): answers
    /// how much of it was read and, in a page's parse, the `<script>` just completed.
    fn scan(&mut self, dom: &mut Dom, text: &str, eof: bool) -> (usize, Option<NodeId>) {
        let mut pos = 0;
        loop {
            let cdata = self.builder.cdata_allowed();
            let Some(token) = self.tokenizer.next(text, &mut pos, eof, cdata) else {
                break;
            };
            self.builder.process(dom, token);
            self.apply_state();
            if let Some(script) = self.builder.paused.take() {
                return (pos, Some(script));
            }
        }
        (pos, None)
    }

    fn read_all(&mut self, dom: &mut Dom, markup: &str) {
        let markup = normalize_newlines(markup);
        self.scan(dom, &markup, true);
        self.finish(dom);
    }

    /// The parse is over: the child lists it filled are shrunk to fit, its interning tables
    /// dropped, and the arena trimmed.
    fn finish(&mut self, dom: &mut Dom) {
        self.builder.finish(dom);
        dom.shrink_after_parse();
    }
}

/// A whole page read as it arrives, stopping at each `<script>` so the page can run it before the
/// markup after it is read — and so what it `document.write`s goes in at that point.
pub struct StreamParser {
    parser: Parser,
    /// The markup given and not yet read.
    text: String,
    /// How much of the front of `text` scripts wrote (`document.write`).
    inserted: usize,
    /// How many of those written bytes lie after the insertion point: the next write goes at
    /// `inserted - tail`. HTML's "insertion point", kept as a distance from the end of what was
    /// written, which neither the parser reading nor a write at the point changes.
    tail: usize,
    eof: bool,
    /// The last chunk fed ended with a CR: a LF starting the next is part of its newline.
    after_cr: bool,
    /// Byte offset past `self.inserted` already scanned by the speculative preload scanner.
    preload_cursor: usize,
}

/// `markup` with its newlines normalized, as HTML's input stream preprocessing does: each CR LF
/// pair, and each CR on its own, becomes a LF.
fn normalize_newlines(markup: &str) -> std::borrow::Cow<'_, str> {
    if !markup.contains('\r') {
        return std::borrow::Cow::Borrowed(markup);
    }
    std::borrow::Cow::Owned(markup.replace("\r\n", "\n").replace('\r', "\n"))
}

impl StreamParser {
    /// A parse into `document` (a document made with [`Dom::create_html_document`]).
    pub fn new(dom: &Dom, document: NodeId) -> Self {
        let builder = TreeBuilder::document(document, reserved(dom, document), true);
        Self {
            parser: Parser::new(builder),
            text: String::new(),
            inserted: 0,
            tail: 0,
            eof: false,
            after_cr: false,
            preload_cursor: 0,
        }
    }

    /// More of the markup has arrived. Its newlines are normalized as they come: a CR LF split
    /// between two chunks is still one newline.
    pub fn feed(&mut self, chunk: &str) {
        let chunk = match chunk.strip_prefix('\n') {
            Some(rest) if self.after_cr => rest,
            _ => chunk,
        };
        self.after_cr = chunk.ends_with('\r');
        self.text.push_str(&normalize_newlines(chunk));
    }

    /// The markup has ended.
    pub fn finish(&mut self) {
        self.eof = true;
    }

    /// Whether a [`StreamParser::step`] has something to read: markup it was given and has not
    /// read (perhaps only the start of a tag), or the end.
    pub fn has_unread(&self) -> bool {
        !self.text.is_empty() || self.eof
    }

    /// Returns the newly arrived network markup past `inserted` not yet scanned for speculative
    /// subresource preloads, together with whether EOF has been reached.
    pub fn unscanned_tail(&self) -> (&str, bool) {
        let start = (self.inserted + self.preload_cursor).min(self.text.len());
        (&self.text[start..], self.eof)
    }

    /// Advances the speculative preload scan cursor by `bytes` within the network markup tail.
    pub fn advance_preload(&mut self, bytes: usize) {
        let max = self.text.len().saturating_sub(self.inserted);
        self.preload_cursor = (self.preload_cursor + bytes).min(max);
    }

    /// Reads on to the next `<script>`, or as far as the markup given goes.
    pub fn step(&mut self, dom: &mut Dom) -> Step {
        let _tag = verve::alloc_tag::scope(verve::alloc_tag::PARSE);
        let (used, script) = self.parser.scan(dom, &self.text, self.eof);
        let net_used = used.saturating_sub(self.inserted);
        self.text.drain(..used);
        self.inserted = self.inserted.saturating_sub(used);
        self.preload_cursor = self.preload_cursor.saturating_sub(net_used);
        self.tail = self.tail.min(self.inserted);
        match script {
            Some(script) => Step::Script(script),
            None if self.eof && self.text.is_empty() => {
                self.parser.finish(dom);
                self.text = String::new();
                Step::Done
            }
            None => Step::NeedMore,
        }
    }

    /// `document.write` while a script runs: the text goes in at the insertion point, after
    /// what earlier writes put there.
    pub fn insert(&mut self, text: &str) {
        let text = normalize_newlines(text);
        self.text.insert_str(self.inserted - self.tail, &text);
        self.inserted += text.len();
    }

    /// A parser-inserted script is about to run: what it writes goes right after it. Answers
    /// what to give [`StreamParser::leave_script`] when it has run.
    pub fn enter_script(&mut self) -> usize {
        std::mem::replace(&mut self.tail, self.inserted)
    }

    /// The script is done: writes go where they went before it.
    pub fn leave_script(&mut self, saved: usize) {
        self.tail = saved;
    }

    /// Reads what was [`inserted`](StreamParser::insert) up to the insertion point and no more,
    /// as far as it goes: a script it writes runs before `document.write` returns. What lies
    /// after the point is an outer script's text, read when that script is done.
    pub fn step_inserted(&mut self, dom: &mut Dom) -> Step {
        let _tag = verve::alloc_tag::scope(verve::alloc_tag::PARSE);
        let point = self.inserted - self.tail;
        let (used, script) = self.parser.scan(dom, &self.text[..point], false);
        self.text.drain(..used);
        self.inserted -= used;
        script.map_or(Step::NeedMore, Step::Script)
    }
}

/// Character references read: `&amp;`, `&#39;`, `&#x1F600;`, the named ones.
pub fn decode(text: &str) -> String {
    decode_references(text, false)
}

/// Character references decoded using HTML attribute-value rules.
pub(crate) fn decode_attr(text: &str) -> String {
    decode_references(text, true)
}

/// The character references of `text` read, in text (`attribute` false) or in an attribute's
/// value, where a name without its `;` that runs on into a letter, digit or `=` is not one
/// (`?a=1&copy=2` keeps its `&copy`).
fn decode_references(text: &str, attribute: bool) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        match reference(after, attribute) {
            Some((chars, used)) => {
                out.push_str(&chars);
                rest = &after[used..];
            }
            None => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// The character reference `text` starts with, `text` being what follows a `&`: what it stands
/// for and how much of `text` it takes. A name is the longest one of HTML's list the text
/// starts with; a number is read in full, its `;` optional.
fn reference(text: &str, attribute: bool) -> Option<(String, usize)> {
    if let Some(number) = text.strip_prefix('#') {
        let hex = number.starts_with(['x', 'X']);
        let start = if hex { 2 } else { 1 };
        let body = &text[start..];
        let digits = body
            .bytes()
            .take_while(|b| {
                if hex {
                    b.is_ascii_hexdigit()
                } else {
                    b.is_ascii_digit()
                }
            })
            .count();
        if digits == 0 {
            return None;
        }
        let code =
            u32::from_str_radix(&body[..digits], if hex { 16 } else { 10 }).unwrap_or(u32::MAX);
        let used = start + digits + usize::from(body[digits..].starts_with(';'));
        return Some((numeric_reference(code).to_string(), used));
    }
    let run = text.bytes().take_while(u8::is_ascii_alphanumeric).count();
    if run == 0 {
        return None;
    }
    if text[run..].starts_with(';')
        && let Some(chars) = named(&text[..=run])
    {
        return Some((chars.to_owned(), run + 1));
    }
    // The old names are read without their `;`, the longest that fits.
    for len in (1..=run.min(32)).rev() {
        let Some(chars) = named(&text[..len]) else {
            continue;
        };
        let next = text[len..].chars().next();
        if attribute && next.is_some_and(|c| c == '=' || c.is_ascii_alphanumeric()) {
            return None;
        }
        return Some((chars.to_owned(), len));
    }
    None
}

/// The character `&#code;` stands for: what is no character is U+FFFD, and the C1 controls
/// are read as windows-1252 has them, as pages that wrote them meant.
fn numeric_reference(code: u32) -> char {
    const C1: [u32; 32] = [
        0x20ac, 0x81, 0x201a, 0x192, 0x201e, 0x2026, 0x2020, 0x2021, 0x2c6, 0x2030, 0x160, 0x2039,
        0x152, 0x8d, 0x17d, 0x8f, 0x90, 0x2018, 0x2019, 0x201c, 0x201d, 0x2022, 0x2013, 0x2014,
        0x2dc, 0x2122, 0x161, 0x203a, 0x153, 0x9d, 0x17e, 0x178,
    ];
    let code = match code {
        0x80..=0x9f => C1[(code - 0x80) as usize],
        other => other,
    };
    match code {
        0 => '\u{fffd}',
        other => char::from_u32(other).unwrap_or('\u{fffd}'),
    }
}

fn escape(text: &str, attribute: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' if !attribute => out.push_str("&lt;"),
            '>' if !attribute => out.push_str("&gt;"),
            '"' if attribute => out.push_str("&quot;"),
            '\u{a0}' => out.push_str("&nbsp;"),
            c => out.push(c),
        }
    }
    out
}

/// SVG's names that are not all lower case — the document keeps names in lower case, as an HTML
/// document does, and gives SVG's back their case when written out (the HTML standard's
/// "adjust SVG attributes" and tag name tables).
pub(crate) const SVG_TAGS: &[&str] = &[
    "altGlyph",
    "altGlyphDef",
    "altGlyphItem",
    "animateColor",
    "animateMotion",
    "animateTransform",
    "clipPath",
    "feBlend",
    "feColorMatrix",
    "feComponentTransfer",
    "feComposite",
    "feConvolveMatrix",
    "feDiffuseLighting",
    "feDisplacementMap",
    "feDistantLight",
    "feDropShadow",
    "feFlood",
    "feFuncA",
    "feFuncB",
    "feFuncG",
    "feFuncR",
    "feGaussianBlur",
    "feImage",
    "feMerge",
    "feMergeNode",
    "feMorphology",
    "feOffset",
    "fePointLight",
    "feSpecularLighting",
    "feSpotLight",
    "feTile",
    "feTurbulence",
    "foreignObject",
    "glyphRef",
    "linearGradient",
    "radialGradient",
    "textPath",
];
const SVG_ATTRIBUTES: &[&str] = &[
    "attributeName",
    "attributeType",
    "baseFrequency",
    "baseProfile",
    "calcMode",
    "clipPathUnits",
    "diffuseConstant",
    "edgeMode",
    "filterUnits",
    "glyphRef",
    "gradientTransform",
    "gradientUnits",
    "kernelMatrix",
    "kernelUnitLength",
    "keyPoints",
    "keySplines",
    "keyTimes",
    "lengthAdjust",
    "limitingConeAngle",
    "markerHeight",
    "markerUnits",
    "markerWidth",
    "maskContentUnits",
    "maskUnits",
    "numOctaves",
    "pathLength",
    "patternContentUnits",
    "patternTransform",
    "patternUnits",
    "pointsAtX",
    "pointsAtY",
    "pointsAtZ",
    "preserveAlpha",
    "preserveAspectRatio",
    "primitiveUnits",
    "refX",
    "refY",
    "repeatCount",
    "repeatDur",
    "requiredExtensions",
    "requiredFeatures",
    "specularConstant",
    "specularExponent",
    "spreadMethod",
    "startOffset",
    "stdDeviation",
    "stitchTiles",
    "surfaceScale",
    "systemLanguage",
    "tableValues",
    "targetX",
    "targetY",
    "textLength",
    "viewBox",
    "viewTarget",
    "xChannelSelector",
    "yChannelSelector",
    "zoomAndPan",
];

/// An element's name as written out and as `tagName` answers it: an HTML element's in upper
/// case (when `upper`), a foreign one's in its own case.
pub fn qualified_name(dom: &Dom, id: NodeId, upper: bool) -> String {
    let local = local_name(dom, id);
    let name = match dom.prefix(id) {
        Some(prefix) => format!("{prefix}:{local}"),
        None => local,
    };
    let html = dom.get(id).is_some_and(|n| n.namespace == Namespace::Html);
    if upper && html && dom.in_html_document(id) {
        name.to_ascii_uppercase()
    } else {
        name
    }
}

/// The element's local name (`localName`): SVG's in their case.
pub fn local_name(dom: &Dom, id: NodeId) -> String {
    let Some(node) = dom.get(id) else {
        return String::new();
    };
    let Some(tag) = node.tag() else {
        return String::new();
    };
    match node.namespace {
        Namespace::Svg => svg_case(SVG_TAGS, tag).into_owned(),
        _ => tag.to_owned(),
    }
}

fn svg_case<'a>(table: &[&'static str], name: &'a str) -> std::borrow::Cow<'a, str> {
    match table.iter().find(|t| t.eq_ignore_ascii_case(name)) {
        Some(proper) => std::borrow::Cow::Borrowed(proper),
        None => std::borrow::Cow::Borrowed(name),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::dom::NodeKind;

    #[test]
    fn references_are_read_as_html_reads_them() {
        assert_eq!(
            decode("&AElig &AElig; &notin; &notit; &amp &ampx"),
            "Æ Æ ∉ ¬it; & &x"
        );
        assert_eq!(
            decode("&#x80;&#150;&#0;&#xD800;&#x110000;&#65"),
            "€–\u{fffd}\u{fffd}\u{fffd}A"
        );
        assert_eq!(decode("&# &#x; &unknown; &"), "&# &#x; &unknown; &");
        assert_eq!(decode("&NotNestedGreaterGreater;"), "\u{2aa2}\u{338}");
        assert_eq!(
            decode_references("?a=1&copy=2&not;x&notx", true),
            "?a=1&copy=2¬x&notx"
        );
        assert_eq!(decode_references("&copy &copy", true), "© ©");
    }

    #[test]
    fn markup_round_trips() {
        let mut dom = Dom::new();
        let div = dom.create_element("div");
        parse_into(
            &mut dom,
            div,
            "<p class=\"a b\" data-x='1'>Hi &amp; <b>bye</b><br>!</p><!-- c --><input value=\"v\">",
        );
        assert_eq!(
            inner(&dom, div),
            "<p class=\"a b\" data-x=\"1\">Hi &amp; <b>bye</b><br>!</p><!-- c --><input value=\"v\">"
        );
        let input = dom.query(div, "input").unwrap();
        assert_eq!(dom.value(input), "v");
    }

    #[test]
    fn what_html_implies_is_implied() {
        let mut dom = Dom::new();
        let div = dom.create_element("div");
        parse_into(
            &mut dom,
            div,
            "<p>one<p>two<ul><li>a<li>b</ul><table><tr><td>1<td>2</table>\
             <script>if (a < b && c) {}</script><textarea>\n&lt;x&gt;</textarea>\
             <svg viewBox=\"0 0 1 1\"><clipPath id=c><rect/></clipPath></svg>",
        );
        assert_eq!(
            inner(&dom, div),
            "<p>one</p><p>two</p><ul><li>a</li><li>b</li></ul>\
             <table><tbody><tr><td>1</td><td>2</td></tr></tbody></table>\
             <script>if (a < b && c) {}</script><textarea>&lt;x&gt;</textarea>\
             <svg viewBox=\"0 0 1 1\"><clipPath id=\"c\"><rect></rect></clipPath></svg>"
        );
        let textarea = dom.query(div, "textarea").unwrap();
        assert_eq!(dom.value(textarea), "<x>");
        let rect = dom.query(div, "rect").unwrap();
        assert_eq!(dom.get(rect).unwrap().namespace, Namespace::Svg);
    }

    #[test]
    fn a_whole_document_goes_to_its_own_three() {
        let mut dom = Dom::new();
        let (document, _, head, body) = dom.create_html_document();
        parse_document(
            &mut dom,
            document,
            "<!DOCTYPE html><html lang=en><head><title>T</title><meta charset=utf-8></head>\
             <body class=b><h1>Hi</h1></body></html>",
        );
        assert_eq!(
            inner(&dom, head),
            "<title>T</title><meta charset=\"utf-8\">"
        );
        assert_eq!(inner(&dom, body), "<h1>Hi</h1>");
        assert_eq!(dom.get_attr(body, "class").as_deref(), Some("b"));
        assert!(outer(&dom, document).starts_with("<!DOCTYPE html><html lang=\"en\">"));
    }

    fn streamed(chunks: &[&str]) -> (Dom, StreamParser, NodeId) {
        let mut dom = Dom::new();
        let (document, _, _, body) = dom.create_html_document();
        let mut parser = StreamParser::new(&dom, document);
        for chunk in chunks {
            parser.feed(chunk);
        }
        (dom, parser, body)
    }

    #[test]
    fn the_stream_stops_at_each_script_with_the_page_so_far() {
        let (mut dom, mut parser, body) =
            streamed(&["<p>a</p><script>one</script><p>b</p><script>two</script><p>c</p>"]);
        parser.finish();
        let Step::Script(first) = parser.step(&mut dom) else {
            panic!("a script")
        };
        assert_eq!(dom.text_content(first), "one");
        assert_eq!(inner(&dom, body), "<p>a</p><script>one</script>");
        assert!(dom.is_started(first));
        let Step::Script(_) = parser.step(&mut dom) else {
            panic!("another script")
        };
        assert_eq!(parser.step(&mut dom), Step::Done);
        assert_eq!(
            dom.query(body, "p:last-of-type")
                .map(|p| dom.text_content(p)),
            Some("c".into())
        );
    }

    #[test]
    fn what_a_script_writes_goes_in_where_the_parser_is() {
        let (mut dom, mut parser, body) = streamed(&["<p>x</p><script>w</script><i>after</i>"]);
        parser.finish();
        assert!(matches!(parser.step(&mut dom), Step::Script(_)));
        parser.insert("<b>written</b>");
        assert_eq!(parser.step(&mut dom), Step::Done);
        assert_eq!(
            inner(&dom, body),
            "<p>x</p><script>w</script><b>written</b><i>after</i>"
        );
    }

    #[test]
    fn a_tag_split_between_chunks_waits_for_its_end() {
        let (mut dom, mut parser, body) = streamed(&["<p>x</p><div cla"]);
        assert_eq!(parser.step(&mut dom), Step::NeedMore);
        assert_eq!(inner(&dom, body), "<p>x</p>");
        parser.feed("ss=a>y</div><script>un");
        assert_eq!(parser.step(&mut dom), Step::NeedMore);
        assert_eq!(
            inner(&dom, body),
            "<p>x</p><div class=\"a\">y</div><script>un</script>"
        );
        parser.feed("finished</script>");
        parser.finish();
        assert!(matches!(parser.step(&mut dom), Step::Script(_)));
        assert_eq!(parser.step(&mut dom), Step::Done);
    }

    #[test]
    fn scripts_made_by_a_fragment_parse_never_run() {
        let mut dom = Dom::new();
        let div = dom.create_element("div");
        parse_into(&mut dom, div, "<script>x</script>");
        let script = dom.query(div, "script").unwrap();
        assert!(dom.is_started(script));
    }

    #[test]
    fn a_copy_of_a_script_that_has_run_has_run_and_a_template_script_has_not() {
        let (mut dom, mut parser, body) = streamed(&[
            "<body><script>one</script><template><script>two</script></template><link rel=x><p>c</p>",
        ]);
        parser.finish();
        let Step::Script(first) = parser.step(&mut dom) else {
            panic!("a script")
        };
        let copy = dom.clone_node(first, true).unwrap();
        assert!(dom.is_started(copy));
        assert_eq!(parser.step(&mut dom), Step::Done);
        let inert = dom.query(body, "template script").unwrap();
        assert!(!dom.is_started(inert));
        let again = dom.clone_node(inert, true).unwrap();
        assert!(!dom.is_started(again));
        let link = dom.query(body, "link").unwrap();
        assert!(dom.is_parser_made(link));
    }

    #[test]
    fn parser_shares_identical_element_data_and_short_text_with_cow_isolation() {
        let mut dom = Dom::new();
        let root = dom.create_element("div");
        parse_into(
            &mut dom,
            root,
            "<span class=\"comhead\" data-k=\"v\">reply</span>\
             <span class=\"comhead\" data-k=\"v\">reply</span>",
        );
        let kids = dom.children(root).to_vec();
        assert_eq!(kids.len(), 2);
        let a = dom.get(kids[0]).expect("first span");
        let b = dom.get(kids[1]).expect("second span");
        let ea = a.element_data().expect("a element_data");
        let eb = b.element_data().expect("b element_data");
        assert!(
            Arc::ptr_eq(ea, eb),
            "identical parser-created elements should share ElementData"
        );
        let ta = dom.children(kids[0])[0];
        let tb = dom.children(kids[1])[0];
        let (NodeKind::Text(sa), NodeKind::Text(sb)) = (
            &dom.get(ta).expect("a text").kind,
            &dom.get(tb).expect("b text").kind,
        ) else {
            panic!("expected text nodes");
        };
        assert!(
            Arc::ptr_eq(sa, sb),
            "repeated short text nodes should share Arc<str>"
        );

        // Mutating one element clones on write without affecting its sibling.
        dom.set_attr(kids[0], "data-k", "changed");
        assert_eq!(dom.get_attr(kids[0], "data-k").as_deref(), Some("changed"));
        assert_eq!(dom.get_attr(kids[1], "data-k").as_deref(), Some("v"));
        let ea2 = dom
            .get(kids[0])
            .expect("first span")
            .element_data()
            .expect("a2");
        let eb2 = dom
            .get(kids[1])
            .expect("second span")
            .element_data()
            .expect("b2");
        assert!(!Arc::ptr_eq(ea2, eb2));
    }
}

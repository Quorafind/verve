//! HTML's tree construction (the HTML standard, § 13.2.6): the tokens of
//! [`super::tokenizer`] put in the tree as the standard puts them — insertion modes, the stack
//! of open elements and its scopes, the list of active formatting elements and the adoption
//! agency that mends misnested formatting, foster parenting out of tables, templates, and
//! SVG and MathML read as foreign content.
//!
//! A `<template>`'s content goes in the template element itself, from which its `content`
//! fragment takes it when first asked for (see `bind::template`). A whole document's parse
//! puts its `<html>`, `<head>` and `<body>` in the elements the document was made with, so
//! what holds them (the page's own three) stays the same.

use std::mem::take;

use super::tokenizer::{Doctype, State, Tag, Token};
use crate::dom::atoms::ParseInterner;
use crate::dom::{Dom, Namespace, NodeId};
use stack::OpenStack;

mod body;
mod foreign;
mod formatting;
mod insert;
mod modes;
mod stack;
mod table;

/// The insertion modes, named as the standard names them. "In select" and "in select in
/// table" are gone from it: a `<select>` is read in body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Mode {
    Initial,
    BeforeHtml,
    BeforeHead,
    InHead,
    InHeadNoscript,
    AfterHead,
    InBody,
    Text,
    InTable,
    InTableText,
    InCaption,
    InColumnGroup,
    InTableBody,
    InRow,
    InCell,
    InTemplate,
    AfterBody,
    InFrameset,
    AfterFrameset,
    AfterAfterBody,
    AfterAfterFrameset,
}

/// What processing a token came to.
enum Flow {
    Done,
    /// Process it again, in the insertion mode the parser is now in.
    Again(Token),
}

/// The document's mode, from its doctype.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Quirks {
    #[default]
    No,
    Limited,
    Full,
}

/// An element on the stack of open elements.
#[derive(Clone, Debug)]
struct Open {
    id: NodeId,
    /// Its local name, in lower case (an SVG element's too: the document keeps them so).
    name: String,
    ns: Namespace,
    /// A MathML `annotation-xml` whose `encoding` makes it an HTML integration point.
    html_annotation: bool,
}

impl Open {
    fn is(&self, name: &str) -> bool {
        self.ns == Namespace::Html && self.name == name
    }

    fn is_one_of(&self, names: &[&str]) -> bool {
        self.ns == Namespace::Html && names.contains(&self.name.as_str())
    }

    fn mathml_text_integration(&self) -> bool {
        self.ns == Namespace::MathMl
            && matches!(self.name.as_str(), "mi" | "mo" | "mn" | "ms" | "mtext")
    }

    fn html_integration(&self) -> bool {
        match self.ns {
            Namespace::MathMl => self.name == "annotation-xml" && self.html_annotation,
            Namespace::Svg => matches!(self.name.as_str(), "foreignobject" | "desc" | "title"),
            _ => false,
        }
    }

    fn is_special(&self) -> bool {
        match self.ns {
            Namespace::Html => SPECIAL.contains(&self.name.as_str()),
            Namespace::MathMl => {
                matches!(
                    self.name.as_str(),
                    "mi" | "mo" | "mn" | "ms" | "mtext" | "annotation-xml"
                )
            }
            Namespace::Svg => matches!(self.name.as_str(), "foreignobject" | "desc" | "title"),
            Namespace::Other => false,
        }
    }
}

/// The standard's special elements, in the HTML namespace.
const SPECIAL: &[&str] = &[
    "address",
    "applet",
    "area",
    "article",
    "aside",
    "base",
    "basefont",
    "bgsound",
    "blockquote",
    "body",
    "br",
    "button",
    "caption",
    "center",
    "col",
    "colgroup",
    "dd",
    "details",
    "dir",
    "div",
    "dl",
    "dt",
    "embed",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "frame",
    "frameset",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "head",
    "header",
    "hgroup",
    "hr",
    "html",
    "iframe",
    "img",
    "input",
    "keygen",
    "li",
    "link",
    "listing",
    "main",
    "marquee",
    "menu",
    "meta",
    "nav",
    "noembed",
    "noframes",
    "noscript",
    "object",
    "ol",
    "p",
    "param",
    "plaintext",
    "pre",
    "script",
    "search",
    "section",
    "select",
    "source",
    "style",
    "summary",
    "table",
    "tbody",
    "td",
    "template",
    "textarea",
    "tfoot",
    "th",
    "thead",
    "title",
    "tr",
    "track",
    "ul",
    "wbr",
    "xmp",
];

const HEADINGS: &[&str] = &["h1", "h2", "h3", "h4", "h5", "h6"];

/// The scopes the standard asks whether an element is in.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    Default,
    ListItem,
    Button,
    Table,
}

fn bounds(open: &Open, scope: Scope) -> bool {
    if scope == Scope::Table {
        return open.is_one_of(&["html", "table", "template"]);
    }
    let default = match open.ns {
        Namespace::Html => matches!(
            open.name.as_str(),
            "applet"
                | "caption"
                | "html"
                | "table"
                | "td"
                | "th"
                | "marquee"
                | "object"
                | "select"
                | "template"
        ),
        Namespace::MathMl => matches!(
            open.name.as_str(),
            "mi" | "mo" | "mn" | "ms" | "mtext" | "annotation-xml"
        ),
        Namespace::Svg => matches!(open.name.as_str(), "foreignobject" | "desc" | "title"),
        Namespace::Other => false,
    };
    default
        || (scope == Scope::ListItem && open.is_one_of(&["ol", "ul"]))
        || (scope == Scope::Button && open.is("button"))
}

/// An entry of the list of active formatting elements.
#[derive(Clone, Debug)]
enum Entry {
    Marker,
    /// An element, with the tag it was made for, from which it is made again.
    Element {
        id: NodeId,
        tag: Tag,
    },
}

/// The tree builder's whitespace: tab, line feed, form feed, carriage return and space.
fn is_space(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' ')
}

fn all_space(text: &str) -> bool {
    text.chars().all(is_space)
}

/// `text` split after the whitespace it starts with.
fn split_space(text: &str) -> (&str, &str) {
    text.split_at(text.len() - text.trim_start_matches(is_space).len())
}

fn named(name: &str) -> Tag {
    Tag {
        name: name.to_owned(),
        ..Tag::default()
    }
}

/// Whether two tags make the same formatting element: one name, the same attributes.
fn same_formatting(a: &Tag, b: &Tag) -> bool {
    a.name == b.name
        && a.attrs.len() == b.attrs.len()
        && a.attrs.iter().all(|attr| b.attrs.contains(attr))
}

/// The document mode a doctype puts the document in (the standard's lists of public and
/// system identifiers of old).
#[allow(clippy::too_many_lines)]
pub(super) fn quirks_of(doctype: &Doctype) -> Quirks {
    const PREFIXES: &[&str] = &[
        "+//silmaril//dtd html pro v0r11 19970101//",
        "-//as//dtd html 3.0 aswedit + extensions//",
        "-//advasoft ltd//dtd html 3.0 aswedit + extensions//",
        "-//ietf//dtd html 2.0 level 1//",
        "-//ietf//dtd html 2.0 level 2//",
        "-//ietf//dtd html 2.0 strict level 1//",
        "-//ietf//dtd html 2.0 strict level 2//",
        "-//ietf//dtd html 2.0 strict//",
        "-//ietf//dtd html 2.0//",
        "-//ietf//dtd html 2.1e//",
        "-//ietf//dtd html 3.0//",
        "-//ietf//dtd html 3.2 final//",
        "-//ietf//dtd html 3.2//",
        "-//ietf//dtd html 3//",
        "-//ietf//dtd html level 0//",
        "-//ietf//dtd html level 1//",
        "-//ietf//dtd html level 2//",
        "-//ietf//dtd html level 3//",
        "-//ietf//dtd html strict level 0//",
        "-//ietf//dtd html strict level 1//",
        "-//ietf//dtd html strict level 2//",
        "-//ietf//dtd html strict level 3//",
        "-//ietf//dtd html strict//",
        "-//ietf//dtd html//",
        "-//metrius//dtd metrius presentational//",
        "-//microsoft//dtd internet explorer 2.0 html strict//",
        "-//microsoft//dtd internet explorer 2.0 html//",
        "-//microsoft//dtd internet explorer 2.0 tables//",
        "-//microsoft//dtd internet explorer 3.0 html strict//",
        "-//microsoft//dtd internet explorer 3.0 html//",
        "-//microsoft//dtd internet explorer 3.0 tables//",
        "-//netscape comm. corp.//dtd html//",
        "-//netscape comm. corp.//dtd strict html//",
        "-//o'reilly and associates//dtd html 2.0//",
        "-//o'reilly and associates//dtd html extended 1.0//",
        "-//o'reilly and associates//dtd html extended relaxed 1.0//",
        "-//sq//dtd html 2.0 hotmetal + extensions//",
        "-//softquad software//dtd hotmetal pro 6.0::19990601::extensions to html 4.0//",
        "-//softquad//dtd hotmetal pro 4.0::19971010::extensions to html 4.0//",
        "-//spyglass//dtd html 2.0 extended//",
        "-//sun microsystems corp.//dtd hotjava html//",
        "-//sun microsystems corp.//dtd hotjava strict html//",
        "-//w3c//dtd html 3 1995-03-24//",
        "-//w3c//dtd html 3.2 draft//",
        "-//w3c//dtd html 3.2 final//",
        "-//w3c//dtd html 3.2//",
        "-//w3c//dtd html 3.2s draft//",
        "-//w3c//dtd html 4.0 frameset//",
        "-//w3c//dtd html 4.0 transitional//",
        "-//w3c//dtd html experimental 19960712//",
        "-//w3c//dtd html experimental 970421//",
        "-//w3c//dtd w3 html//",
        "-//w3o//dtd w3 html 3.0//",
        "-//webtechs//dtd mozilla html 2.0//",
        "-//webtechs//dtd mozilla html//",
    ];
    let public = doctype.public_id.as_deref().map(str::to_ascii_lowercase);
    let system = doctype.system_id.as_deref().map(str::to_ascii_lowercase);
    let public_starts = |prefix: &str| public.as_deref().is_some_and(|p| p.starts_with(prefix));
    let html4 = public_starts("-//w3c//dtd html 4.01 frameset//")
        || public_starts("-//w3c//dtd html 4.01 transitional//");
    let full = doctype.force_quirks
        || doctype.name.as_deref() != Some("html")
        || matches!(
            public.as_deref(),
            Some(
                "-//w3o//dtd w3 html strict 3.0//en//"
                    | "-/w3c/dtd html 4.0 transitional/en"
                    | "html"
            )
        )
        || system.as_deref() == Some("http://www.ibm.com/data/dtd/v11/ibmxhtml1-transitional.dtd")
        || PREFIXES.iter().any(|prefix| public_starts(prefix))
        || (system.is_none() && html4);
    if full {
        return Quirks::Full;
    }
    let limited = public_starts("-//w3c//dtd xhtml 1.0 frameset//")
        || public_starts("-//w3c//dtd xhtml 1.0 transitional//")
        || (system.is_some() && html4);
    if limited { Quirks::Limited } else { Quirks::No }
}

/// The `<html>`, `<head>` and `<body>` a whole document's parse puts in place of making its
/// own, each until it is used.
#[derive(Default)]
pub(super) struct Reserved {
    pub html: Option<NodeId>,
    pub head: Option<NodeId>,
    pub body: Option<NodeId>,
}

pub(super) struct TreeBuilder {
    mode: Mode,
    original: Mode,
    template_modes: Vec<Mode>,
    stack: OpenStack,
    formatting: Vec<Entry>,
    head: Option<NodeId>,
    form: Option<NodeId>,
    frameset_ok: bool,
    scripting: bool,
    pub quirks: Quirks,
    /// The context element of a fragment parse.
    context: Option<Open>,
    /// The document a whole document's parse fills, or the node a fragment's goes in.
    document: NodeId,
    /// Characters met in a table, held until it is known whether they are only space.
    table_text: String,
    foster: bool,
    /// A newline right after `<pre>`, `<listing>` and `<textarea>` is not part of the text.
    skip_newline: bool,
    reserved: Option<Reserved>,
    begun: bool,
    /// The parse of a page as it loads: it stops after each `<script>`, which the page runs,
    /// and notes the `<link>`s it made.
    streaming: bool,
    /// `<template shadowrootmode>` declares a shadow root (a whole document's parse).
    allow_shadow: bool,
    /// The state the tokenizer is to be put in before it reads on.
    pub next_state: Option<State>,
    /// A `<script>` just completed, for the page to run.
    pub paused: Option<NodeId>,
    /// Whether the markup is a template's (`template.innerHTML = …`): forms in it are handled
    /// as in a template on the stack, so no form element pointer is kept or followed.
    in_template_fragment: bool,
    /// The parse's own interning tables: identical attribute sets share one `ElementData`,
    /// class names and short text one string each. Dropped when the parse is over.
    interner: ParseInterner,
    /// The elements this parse made or filled and has not yet shrunk the child lists of.
    made: Vec<NodeId>,
}

impl TreeBuilder {
    /// The parse of a whole document into `document`, whose `<html>`, `<head>` and `<body>`
    /// (`reserved`) it puts in place as the markup calls for them.
    pub fn document(document: NodeId, reserved: Reserved, streaming: bool) -> Self {
        Self {
            mode: Mode::Initial,
            original: Mode::Initial,
            template_modes: Vec::new(),
            stack: OpenStack::default(),
            formatting: Vec::new(),
            head: None,
            form: None,
            frameset_ok: true,
            scripting: true,
            quirks: Quirks::No,
            context: None,
            document,
            table_text: String::new(),
            foster: false,
            skip_newline: false,
            reserved: Some(reserved),
            begun: false,
            streaming,
            allow_shadow: true,
            next_state: None,
            paused: None,
            in_template_fragment: false,
            interner: ParseInterner::default(),
            made: Vec::new(),
        }
    }

    /// The parse of a fragment into `parent`, read as the inside of `context` (an element, or
    /// for anything else a `<body>`), as the standard's fragment parsing algorithm reads it.
    pub fn fragment(dom: &Dom, parent: NodeId, context: NodeId) -> Self {
        let context_open = dom
            .get(context)
            .filter(|node| node.is_element())
            .map(|node| {
                let name = node.tag().unwrap_or("").to_owned();
                let html_annotation = node.namespace == Namespace::MathMl
                    && name == "annotation-xml"
                    && is_html_encoding(dom.get_attr(context, "encoding").as_deref());
                Open {
                    id: context,
                    name,
                    ns: node.namespace,
                    html_annotation,
                }
            })
            .unwrap_or(Open {
                id: parent,
                name: "body".to_owned(),
                ns: Namespace::Html,
                html_annotation: false,
            });
        let mut builder = Self {
            mode: Mode::InBody,
            original: Mode::InBody,
            template_modes: Vec::new(),
            stack: OpenStack::new(vec![Open {
                id: parent,
                name: "html".to_owned(),
                ns: Namespace::Html,
                html_annotation: false,
            }]),
            formatting: Vec::new(),
            head: None,
            form: None,
            frameset_ok: true,
            scripting: true,
            quirks: Quirks::No,
            context: None,
            document: parent,
            table_text: String::new(),
            foster: false,
            skip_newline: false,
            reserved: None,
            begun: true,
            streaming: false,
            allow_shadow: false,
            next_state: None,
            paused: None,
            in_template_fragment: false,
            interner: ParseInterner::default(),
            made: Vec::new(),
        };
        if context_open.ns == Namespace::Html {
            builder.next_state = match context_open.name.as_str() {
                "title" | "textarea" => Some(State::Rcdata),
                "style" | "xmp" | "iframe" | "noembed" | "noframes" => Some(State::Rawtext),
                "noscript" if builder.scripting => Some(State::Rawtext),
                "script" => Some(State::ScriptData),
                "plaintext" => Some(State::Plaintext),
                _ => None,
            };
            if context_open.name == "template" {
                builder.template_modes.push(Mode::InTemplate);
                builder.in_template_fragment = true;
            }
        }
        // The form the context is in, if any, is the form element pointer.
        let mut at = Some(context_open.id);
        while let Some(node) = at {
            if dom
                .get(node)
                .is_some_and(|n| n.namespace == Namespace::Html && n.tag() == Some("form"))
            {
                builder.form = Some(node);
                break;
            }
            at = dom.parent(node);
        }
        builder.context = Some(context_open);
        builder.reset_mode();
        builder
    }

    /// Whether a `<![CDATA[` read now is a CDATA section: the adjusted current node is not
    /// an HTML element.
    pub fn cdata_allowed(&self) -> bool {
        self.adjusted_current()
            .is_some_and(|node| node.ns != Namespace::Html)
    }

    /// Takes one token into the tree.
    pub fn process(&mut self, dom: &mut Dom, token: Token) {
        if !self.begun {
            self.begin(dom);
        }
        let mut token = token;
        if take(&mut self.skip_newline)
            && let Token::Text(text) = &mut token
            && text.starts_with('\n')
        {
            text.remove(0);
            if text.is_empty() {
                return;
            }
        }
        loop {
            match self.dispatch(dom, token) {
                Flow::Done => break,
                Flow::Again(again) => token = again,
            }
        }
    }

    /// A whole document's parse begins with the document empty: its own three come back as
    /// the markup calls for them.
    fn begin(&mut self, dom: &mut Dom) {
        self.begun = true;
        if let Some(reserved) = &self.reserved {
            for id in [reserved.head, reserved.body, reserved.html]
                .into_iter()
                .flatten()
            {
                dom.detach(id);
            }
        }
    }

    /// The parse is over: the child list of every element it made or filled, and of what it
    /// read into, is shrunk to fit, and the interning tables are dropped.
    pub fn finish(&mut self, dom: &mut Dom) {
        for id in take(&mut self.made) {
            dom.shrink_children(id);
        }
        for open in self.stack.iter() {
            dom.shrink_children(open.id);
        }
        dom.shrink_children(self.document);
        self.interner.clear();
    }

    // ─── The stack of open elements ─────────────────────────────────────────────────────

    fn current(&self) -> &Open {
        self.stack.last().expect("an element is open")
    }

    fn current_is(&self, name: &str) -> bool {
        self.stack.last().is_some_and(|open| open.is(name))
    }

    fn adjusted_current(&self) -> Option<&Open> {
        match &self.context {
            Some(context) if self.stack.len() == 1 => Some(context),
            _ => self.stack.last(),
        }
    }

    fn in_scope(&self, names: &[&str], scope: Scope) -> bool {
        if !self.stack.has_any(names) {
            return false;
        }
        for open in self.stack.iter().rev() {
            if open.is_one_of(names) {
                return true;
            }
            if bounds(open, scope) {
                return false;
            }
        }
        false
    }

    fn id_in_scope(&self, id: NodeId, scope: Scope) -> bool {
        for open in self.stack.iter().rev() {
            if open.id == id {
                return true;
            }
            if bounds(open, scope) {
                return false;
            }
        }
        false
    }

    fn in_stack(&self, id: NodeId) -> bool {
        self.stack.iter().any(|open| open.id == id)
    }

    fn has_template(&self) -> bool {
        self.stack.has_any(&["template"])
    }

    /// Whether forms are read as in a template: one is on the stack, or the markup is a
    /// template's own.
    fn forms_as_in_template(&self) -> bool {
        self.in_template_fragment || self.has_template()
    }

    /// Pops until an HTML element named one of `names` has been popped.
    fn pop_until(&mut self, names: &[&str]) {
        while let Some(open) = self.stack.pop() {
            if open.is_one_of(names) {
                break;
            }
        }
    }

    fn generate_implied(&mut self, except: Option<&str>) {
        const IMPLIED: &[&str] = &[
            "dd", "dt", "li", "optgroup", "option", "p", "rb", "rp", "rt", "rtc",
        ];
        while let Some(open) = self.stack.last() {
            if !open.is_one_of(IMPLIED) || except.is_some_and(|name| open.name == name) {
                break;
            }
            self.stack.pop();
        }
    }

    fn generate_implied_thoroughly(&mut self) {
        const IMPLIED: &[&str] = &[
            "caption", "colgroup", "dd", "dt", "li", "optgroup", "option", "p", "rb", "rp", "rt",
            "rtc", "tbody", "td", "tfoot", "th", "thead", "tr",
        ];
        while self
            .stack
            .last()
            .is_some_and(|open| open.is_one_of(IMPLIED))
        {
            self.stack.pop();
        }
    }

    /// Pops until the current node is one of `names` (or the root).
    fn clear_to(&mut self, names: &[&str]) {
        while self.stack.len() > 1 && !self.current().is_one_of(names) {
            self.stack.pop();
        }
    }

    fn clear_to_table(&mut self) {
        self.clear_to(&["table", "template", "html"]);
    }

    fn clear_to_table_body(&mut self) {
        self.clear_to(&["tbody", "tfoot", "thead", "template", "html"]);
    }

    fn clear_to_row(&mut self) {
        self.clear_to(&["tr", "template", "html"]);
    }

    fn close_p(&mut self) {
        self.generate_implied(Some("p"));
        self.pop_until(&["p"]);
    }

    fn close_p_in_button_scope(&mut self) {
        if self.in_scope(&["p"], Scope::Button) {
            self.close_p();
        }
    }

    fn close_cell(&mut self) {
        self.generate_implied(None);
        self.pop_until(&["td", "th"]);
        self.clear_to_marker();
        self.mode = Mode::InRow;
    }

    fn reset_mode(&mut self) {
        for index in (0..self.stack.len()).rev() {
            let last = index == 0;
            let node = match &self.context {
                Some(context) if last => context,
                _ => &self.stack[index],
            };
            if node.ns == Namespace::Html {
                let mode = match node.name.as_str() {
                    "td" | "th" if !last => Some(Mode::InCell),
                    "tr" => Some(Mode::InRow),
                    "tbody" | "thead" | "tfoot" => Some(Mode::InTableBody),
                    "caption" => Some(Mode::InCaption),
                    "colgroup" => Some(Mode::InColumnGroup),
                    "table" => Some(Mode::InTable),
                    "template" => self.template_modes.last().copied(),
                    "head" if !last => Some(Mode::InHead),
                    "body" => Some(Mode::InBody),
                    "frameset" => Some(Mode::InFrameset),
                    "html" => Some(if self.head.is_none() {
                        Mode::BeforeHead
                    } else {
                        Mode::AfterHead
                    }),
                    _ => None,
                };
                if let Some(mode) = mode {
                    self.mode = mode;
                    return;
                }
            }
            if last {
                self.mode = Mode::InBody;
                return;
            }
        }
    }

    // ─── Dispatch ───────────────────────────────────────────────────────────────────────

    fn dispatch(&mut self, dom: &mut Dom, token: Token) -> Flow {
        let foreign = self.adjusted_current().is_some_and(|node| {
            if node.ns == Namespace::Html || matches!(token, Token::Eof) {
                return false;
            }
            let start = match &token {
                Token::StartTag(tag) => Some(tag.name.as_str()),
                _ => None,
            };
            let text = matches!(token, Token::Text(_));
            if node.mathml_text_integration()
                && (text || start.is_some_and(|name| name != "mglyph" && name != "malignmark"))
            {
                return false;
            }
            if node.ns == Namespace::MathMl && node.name == "annotation-xml" && start == Some("svg")
            {
                return false;
            }
            !(node.html_integration() && (text || start.is_some()))
        });
        if foreign {
            self.foreign(dom, token)
        } else {
            self.in_mode(self.mode, dom, token)
        }
    }

    fn in_mode(&mut self, mode: Mode, dom: &mut Dom, token: Token) -> Flow {
        match mode {
            Mode::Initial => self.initial(dom, token),
            Mode::BeforeHtml => self.before_html(dom, token),
            Mode::BeforeHead => self.before_head(dom, token),
            Mode::InHead => self.in_head(dom, token),
            Mode::InHeadNoscript => self.in_head_noscript(dom, token),
            Mode::AfterHead => self.after_head(dom, token),
            Mode::InBody => self.in_body(dom, token),
            Mode::Text => self.text(dom, token),
            Mode::InTable => self.in_table(dom, token),
            Mode::InTableText => self.in_table_text(dom, token),
            Mode::InCaption => self.in_caption(dom, token),
            Mode::InColumnGroup => self.in_column_group(dom, token),
            Mode::InTableBody => self.in_table_body(dom, token),
            Mode::InRow => self.in_row(dom, token),
            Mode::InCell => self.in_cell(dom, token),
            Mode::InTemplate => self.in_template(dom, token),
            Mode::AfterBody => self.after_body(dom, token),
            Mode::InFrameset => self.in_frameset(dom, token),
            Mode::AfterFrameset => self.after_frameset(dom, token),
            Mode::AfterAfterBody => self.after_after_body(dom, token),
            Mode::AfterAfterFrameset => self.after_after_frameset(dom, token),
        }
    }
}

fn is_html_encoding(encoding: Option<&str>) -> bool {
    encoding.is_some_and(|value| {
        value.eq_ignore_ascii_case("text/html")
            || value.eq_ignore_ascii_case("application/xhtml+xml")
    })
}

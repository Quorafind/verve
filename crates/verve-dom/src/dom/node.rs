//! A node: what kind it is, where it hangs, and what a person has left in it.

use crate::field::Draft;

/// 节点编号保持 32 位：低 24 位是槽位，高 8 位是代数；代数耗尽的槽位不再复用。
pub type NodeId = u32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeKind {
    Document,
    /// An element, by its tag in lower case (SVG's mixed-case names are given back their case
    /// when written out; see `html`).
    Element(String),
    Text(String),
    /// `<!-- … -->`: in the tree, never drawn — what frameworks anchor their blocks to.
    Comment(String),
    Fragment,
    /// `<!DOCTYPE html>`, by its name.
    Doctype(String),
}

/// The namespace an element is in, as `namespaceURI` answers it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Namespace {
    #[default]
    Html,
    Svg,
    MathMl,
    /// Some other namespace `createElementNS` was given; written out as an HTML element.
    Other,
}

impl Namespace {
    pub const HTML: &'static str = "http://www.w3.org/1999/xhtml";
    pub const SVG: &'static str = "http://www.w3.org/2000/svg";
    pub const MATHML: &'static str = "http://www.w3.org/1998/Math/MathML";

    pub fn from_uri(uri: Option<&str>) -> Self {
        match uri {
            None | Some("") | Some(Self::HTML) => Self::Html,
            Some(Self::SVG) => Self::Svg,
            Some(Self::MATHML) => Self::MathMl,
            Some(_) => Self::Other,
        }
    }

    pub fn uri(self) -> Option<&'static str> {
        match self {
            Self::Html => Some(Self::HTML),
            Self::Svg => Some(Self::SVG),
            Self::MathMl => Some(Self::MATHML),
            Self::Other => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Node {
    pub kind: NodeKind,
    pub namespace: Namespace,
    pub parent: Option<NodeId>,
    pub children: Vec<NodeId>,
    /// Every attribute but `class` and `style`, in the order they were first set.
    pub attrs: Vec<(String, String)>,
    pub classes: Vec<String>,
    /// The inline style, as `style="…"` would hold it: property names in their CSS spelling,
    /// with whether each was declared `!important`.
    pub style: Vec<(String, String)>,
    /// The inline declarations marked `!important`.
    pub important: Vec<String>,
    /// What is typed into an `<input>` or a `<textarea>`, with its caret and selection.
    pub draft: Option<Draft>,
    /// The field's value was set or typed: its `value` attribute is only its default now.
    pub dirty_value: bool,
    pub checked: bool,
    /// `checked` was set or clicked: the `checked` attribute is only its default now.
    pub dirty_checked: bool,
    /// A checkbox's `indeterminate`: shown as a dash, until a click or a script clears it.
    pub indeterminate: bool,
    /// A `<select>`'s chosen option, by its place among the options; `None` until one is
    /// chosen, when the first (or the one marked `selected`) is.
    pub selected: Option<usize>,
}

impl Node {
    pub(super) fn new(kind: NodeKind) -> Self {
        let draft = match &kind {
            NodeKind::Element(tag) if tag == "input" || tag == "textarea" => Some(Draft::default()),
            _ => None,
        };
        Self {
            kind,
            namespace: Namespace::Html,
            parent: None,
            children: Vec::new(),
            attrs: Vec::new(),
            classes: Vec::new(),
            style: Vec::new(),
            important: Vec::new(),
            draft,
            dirty_value: false,
            checked: false,
            dirty_checked: false,
            indeterminate: false,
            selected: None,
        }
    }

    pub fn tag(&self) -> Option<&str> {
        match &self.kind {
            NodeKind::Element(tag) => Some(tag),
            _ => None,
        }
    }

    pub fn is_element(&self) -> bool {
        matches!(self.kind, NodeKind::Element(_))
    }

    pub fn is_text(&self) -> bool {
        matches!(self.kind, NodeKind::Text(_))
    }

    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    pub fn has_class(&self, class: &str) -> bool {
        self.classes.iter().any(|c| c == class)
    }

    pub fn style_value(&self, property: &str) -> Option<&str> {
        self.style
            .iter()
            .find(|(key, _)| key == property)
            .map(|(_, value)| value.as_str())
    }

    /// The text of a text node or a comment.
    pub fn data(&self) -> Option<&str> {
        match &self.kind {
            NodeKind::Text(text) | NodeKind::Comment(text) => Some(text),
            _ => None,
        }
    }
}

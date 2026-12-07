//! Static string interning for common HTML/SVG tag and attribute names, plus a transient
//! parse-time pool that deduplicates `ElementData` (Blink `ShareableElementData`-style),
//! class names, and repeated short text nodes.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, OnceLock};

use super::node::ElementData;

/// Maximum UTF-8 byte length of text nodes deduplicated during HTML parsing.
const MAX_INTERNED_TEXT_BYTES: usize = 24;
/// Upper bound on parse-time dynamic interner tables so pathological inputs stay bounded.
const MAX_PARSE_TABLE_ENTRIES: usize = 4096;

static STATIC_TAGS: &[&str] = &[
    "a",
    "abbr",
    "address",
    "area",
    "article",
    "aside",
    "audio",
    "b",
    "base",
    "bdi",
    "bdo",
    "blockquote",
    "body",
    "br",
    "button",
    "canvas",
    "caption",
    "center",
    "cite",
    "code",
    "col",
    "colgroup",
    "data",
    "datalist",
    "dd",
    "del",
    "details",
    "dfn",
    "dialog",
    "div",
    "dl",
    "dt",
    "em",
    "embed",
    "fieldset",
    "figcaption",
    "figure",
    "font",
    "footer",
    "form",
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
    "i",
    "iframe",
    "img",
    "input",
    "ins",
    "kbd",
    "label",
    "legend",
    "li",
    "link",
    "main",
    "map",
    "mark",
    "menu",
    "meta",
    "meter",
    "nav",
    "noscript",
    "object",
    "ol",
    "optgroup",
    "option",
    "output",
    "p",
    "picture",
    "pre",
    "progress",
    "q",
    "rp",
    "rt",
    "ruby",
    "s",
    "samp",
    "script",
    "search",
    "section",
    "select",
    "slot",
    "small",
    "source",
    "span",
    "strong",
    "style",
    "sub",
    "summary",
    "sup",
    "table",
    "tbody",
    "td",
    "template",
    "textarea",
    "tfoot",
    "th",
    "thead",
    "time",
    "title",
    "tr",
    "track",
    "u",
    "ul",
    "var",
    "video",
    "wbr",
    "svg",
    "g",
    "path",
    "circle",
    "rect",
    "line",
    "polyline",
    "polygon",
    "ellipse",
    "defs",
    "use",
    "symbol",
    "text",
    "tspan",
    "clippath",
    "lineargradient",
    "radialgradient",
    "stop",
    "mask",
    "pattern",
    "image",
    "foreignobject",
    "math",
    "mrow",
    "mi",
    "mn",
    "mo",
    "mfrac",
    "msup",
    "msub",
];

static STATIC_ATTRS: &[&str] = &[
    "id",
    "class",
    "style",
    "href",
    "src",
    "alt",
    "title",
    "type",
    "name",
    "value",
    "width",
    "height",
    "border",
    "cellpadding",
    "cellspacing",
    "valign",
    "align",
    "bgcolor",
    "colspan",
    "rowspan",
    "rel",
    "target",
    "role",
    "tabindex",
    "hidden",
    "disabled",
    "checked",
    "selected",
    "readonly",
    "required",
    "placeholder",
    "autocomplete",
    "autofocus",
    "multiple",
    "rows",
    "cols",
    "min",
    "max",
    "step",
    "size",
    "maxlength",
    "action",
    "method",
    "enctype",
    "for",
    "charset",
    "content",
    "http-equiv",
    "media",
    "lang",
    "dir",
    "draggable",
    "contenteditable",
    "spellcheck",
    "slot",
    "part",
    "loading",
    "decoding",
    "srcset",
    "sizes",
    "crossorigin",
    "integrity",
    "async",
    "defer",
    "nomodule",
    "nonce",
    "referrerpolicy",
    "download",
    "open",
    "indent",
    "viewBox",
    "d",
    "fill",
    "stroke",
    "stroke-width",
    "x",
    "y",
    "cx",
    "cy",
    "r",
    "rx",
    "ry",
    "transform",
    "opacity",
    "xmlns",
    "aria-label",
    "aria-hidden",
    "aria-expanded",
    "aria-controls",
    "aria-current",
    "aria-selected",
    "color",
    "display",
    "margin",
    "padding",
    "font-size",
    "font-weight",
    "background",
    "background-color",
    "position",
    "top",
    "right",
    "bottom",
    "left",
    "visibility",
    "overflow",
    "text-align",
    "vertical-align",
    "line-height",
];

fn tag_table() -> &'static HashMap<&'static str, Arc<str>> {
    static TABLE: OnceLock<HashMap<&'static str, Arc<str>>> = OnceLock::new();
    TABLE.get_or_init(|| {
        STATIC_TAGS
            .iter()
            .map(|&name| (name, Arc::<str>::from(name)))
            .collect()
    })
}

fn attr_table() -> &'static HashMap<&'static str, Arc<str>> {
    static TABLE: OnceLock<HashMap<&'static str, Arc<str>>> = OnceLock::new();
    TABLE.get_or_init(|| {
        STATIC_ATTRS
            .iter()
            .map(|&name| (name, Arc::<str>::from(name)))
            .collect()
    })
}

/// Returns a globally shared `Arc<str>` for common HTML/SVG tag names, allocating only for
/// uncommon or custom tags.
#[inline]
pub fn intern_tag(tag: &str) -> Arc<str> {
    if let Some(shared) = tag_table().get(tag) {
        Arc::clone(shared)
    } else {
        Arc::from(tag)
    }
}

/// Returns a globally shared `Arc<str>` for common HTML/SVG/CSS attribute or property names.
#[inline]
pub fn intern_attr(name: &str) -> Arc<str> {
    if let Some(shared) = attr_table().get(name) {
        Arc::clone(shared)
    } else {
        Arc::from(name)
    }
}

/// Transient parse-time deduplication tables dropped as soon as parsing finishes.
#[derive(Default)]
pub(crate) struct ParseInterner {
    elements: HashMap<u64, Vec<Arc<ElementData>>>,
    classes: HashMap<Arc<str>, ()>,
    short_texts: HashMap<Arc<str>, ()>,
}

impl ParseInterner {
    pub(crate) fn intern_class(&mut self, class: &str) -> Arc<str> {
        if let Some((existing, ())) = self.classes.get_key_value(class) {
            return Arc::clone(existing);
        }
        let arc: Arc<str> = Arc::from(class);
        if self.classes.len() < MAX_PARSE_TABLE_ENTRIES {
            self.classes.insert(Arc::clone(&arc), ());
        }
        arc
    }

    pub(crate) fn intern_text(&mut self, text: &str) -> Arc<str> {
        if text.len() <= MAX_INTERNED_TEXT_BYTES {
            if let Some((existing, ())) = self.short_texts.get_key_value(text) {
                return Arc::clone(existing);
            }
            let arc: Arc<str> = Arc::from(text);
            if self.short_texts.len() < MAX_PARSE_TABLE_ENTRIES {
                self.short_texts.insert(Arc::clone(&arc), ());
            }
            return arc;
        }
        Arc::from(text)
    }

    /// Deduplicates an element's complete attribute/class/style payload by value.
    pub(crate) fn intern_element_data(&mut self, data: ElementData) -> Arc<ElementData> {
        let hash = hash_element_data(&data);
        if let Some(bucket) = self.elements.get(&hash)
            && let Some(existing) = bucket.iter().find(|candidate| candidate.as_ref() == &data)
        {
            return Arc::clone(existing);
        }
        let arc = Arc::new(data);
        let can_grow = self.elements.len() < MAX_PARSE_TABLE_ENTRIES;
        if let Some(bucket) = self.elements.get_mut(&hash) {
            if bucket.len() < 8 {
                bucket.push(Arc::clone(&arc));
            }
        } else if can_grow {
            self.elements.insert(hash, vec![Arc::clone(&arc)]);
        }
        arc
    }

    pub(crate) fn clear(&mut self) {
        self.elements = HashMap::new();
        self.classes = HashMap::new();
        self.short_texts = HashMap::new();
    }
}

struct FnvHasher(u64);

impl FnvHasher {
    const fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
}

impl Hasher for FnvHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 ^= u64::from(b);
            self.0 = self.0.wrapping_mul(0x0100_0000_01b3);
        }
    }
}

fn hash_element_data(data: &ElementData) -> u64 {
    let mut h = FnvHasher::new();
    data.attrs.len().hash(&mut h);
    for (k, v) in &data.attrs {
        k.as_ref().hash(&mut h);
        v.as_ref().hash(&mut h);
    }
    data.classes.len().hash(&mut h);
    for c in &data.classes {
        c.as_ref().hash(&mut h);
    }
    data.style.len().hash(&mut h);
    for (k, v) in &data.style {
        k.as_ref().hash(&mut h);
        v.as_ref().hash(&mut h);
    }
    data.important.len().hash(&mut h);
    for name in &data.important {
        name.as_ref().hash(&mut h);
    }
    h.finish()
}

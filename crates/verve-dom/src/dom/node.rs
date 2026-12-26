//! A node: what kind it is, where it hangs, and what a person has left in it.

use std::sync::Arc;

use super::atoms::intern_attr;
use crate::field::Draft;

/// 节点编号保持 32 位：低 24 位是槽位，高 8 位是代数；代数耗尽的槽位不再复用。
pub type NodeId = u32;

/// Sentinel stored in [`Node::parent_raw`] when a node has no parent.
/// Arena generations stop at 253 (254/255 are reserved for pseudo-nodes), so `u32::MAX` never
/// collides with a real node id.
const NO_PARENT: NodeId = u32::MAX;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NodeKind {
    Document,
    /// An element, by its tag in lower case (SVG's mixed-case names are given back their case
    /// when written out; see `html`).
    Element(Arc<str>),
    Text(Arc<str>),
    /// `<!-- … -->`: in the tree, never drawn — what frameworks anchor their blocks to.
    Comment(Arc<str>),
    Fragment,
    /// `<!DOCTYPE html>`, by its name (its public and system identifiers are kept beside it,
    /// in the document).
    Doctype(Box<str>),
    /// `<?target data>`: a processing instruction, character data like a comment. Boxed, so a
    /// node's kind stays as small as the other kinds make it.
    ProcessingInstruction(Box<Instruction>),
}

/// A processing instruction's target and its data, the data shared as a text node's is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instruction {
    pub target: Box<str>,
    pub data: Arc<str>,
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

/// Compact inline child list (16 bytes): stores 0–3 child ids inline with zero heap allocations
/// and spills to a boxed `Vec<NodeId>` only for nodes with 4 or more children.
#[derive(Clone, Debug, Default)]
pub enum Children {
    #[default]
    Empty,
    One(NodeId),
    Two([NodeId; 2]),
    Three([NodeId; 3]),
    #[allow(
        clippy::box_collection,
        reason = "keeps Children at 16 bytes so 0-3 child nodes pay zero heap overhead"
    )]
    Many(Box<Vec<NodeId>>),
}

impl PartialEq for Children {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for Children {}

impl Children {
    #[inline]
    pub fn as_slice(&self) -> &[NodeId] {
        match self {
            Self::Empty => &[],
            Self::One(id) => std::slice::from_ref(id),
            Self::Two(ids) => ids,
            Self::Three(ids) => ids,
            Self::Many(vec) => vec,
        }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    pub fn from_vec(mut vec: Vec<NodeId>) -> Self {
        match vec.len() {
            0 => Self::Empty,
            1 => Self::One(vec[0]),
            2 => Self::Two([vec[0], vec[1]]),
            3 => Self::Three([vec[0], vec[1], vec[2]]),
            _ => {
                vec.shrink_to_fit();
                Self::Many(Box::new(vec))
            }
        }
    }

    pub fn take_vec(&mut self) -> Vec<NodeId> {
        match std::mem::take(self) {
            Self::Empty => Vec::new(),
            Self::One(a) => vec![a],
            Self::Two([a, b]) => vec![a, b],
            Self::Three([a, b, c]) => vec![a, b, c],
            Self::Many(vec) => *vec,
        }
    }

    pub fn push(&mut self, id: NodeId) {
        match self {
            Self::Empty => *self = Self::One(id),
            Self::One(a) => *self = Self::Two([*a, id]),
            Self::Two([a, b]) => *self = Self::Three([*a, *b, id]),
            Self::Three([a, b, c]) => *self = Self::Many(Box::new(vec![*a, *b, *c, id])),
            Self::Many(vec) => vec.push(id),
        }
    }

    pub fn insert_slice(&mut self, at: usize, nodes: &[NodeId]) {
        if nodes.is_empty() {
            return;
        }
        if nodes.len() == 1 && at == self.len() {
            self.push(nodes[0]);
            return;
        }
        let total = self.len() + nodes.len();
        if total <= 3 {
            let mut buf = [0u32; 3];
            let cur = self.as_slice();
            buf[..at].copy_from_slice(&cur[..at]);
            buf[at..at + nodes.len()].copy_from_slice(nodes);
            buf[at + nodes.len()..total].copy_from_slice(&cur[at..]);
            *self = match total {
                1 => Self::One(buf[0]),
                2 => Self::Two([buf[0], buf[1]]),
                3 => Self::Three(buf),
                _ => unreachable!(),
            };
            return;
        }
        let mut vec = match std::mem::take(self) {
            Self::Many(v) => *v,
            other => {
                let mut v = Vec::with_capacity(total);
                v.extend_from_slice(other.as_slice());
                v
            }
        };
        vec.splice(at..at, nodes.iter().copied());
        *self = Self::Many(Box::new(vec));
    }

    pub fn remove(&mut self, at: usize) {
        match self {
            Self::Empty => {}
            Self::One(_) => {
                if at == 0 {
                    *self = Self::Empty;
                }
            }
            Self::Two([a, b]) => {
                *self = match at {
                    0 => Self::One(*b),
                    1 => Self::One(*a),
                    _ => return,
                };
            }
            Self::Three([a, b, c]) => {
                *self = match at {
                    0 => Self::Two([*b, *c]),
                    1 => Self::Two([*a, *c]),
                    2 => Self::Two([*a, *b]),
                    _ => return,
                };
            }
            Self::Many(vec) => {
                if at < vec.len() {
                    vec.remove(at);
                    self.normalize();
                }
            }
        }
    }

    pub fn retain(&mut self, mut keep: impl FnMut(NodeId) -> bool) {
        if let Self::Many(vec) = self {
            vec.retain(|&id| keep(id));
            self.normalize();
            return;
        }
        let mut buf = [0u32; 3];
        let mut len = 0;
        for &id in self.as_slice() {
            if keep(id) {
                buf[len] = id;
                len += 1;
            }
        }
        *self = match len {
            0 => Self::Empty,
            1 => Self::One(buf[0]),
            2 => Self::Two([buf[0], buf[1]]),
            3 => Self::Three(buf),
            _ => unreachable!(),
        };
    }

    pub fn shrink_to_fit(&mut self) {
        if let Self::Many(vec) = self {
            if vec.len() <= 3 {
                self.normalize();
            } else {
                vec.shrink_to_fit();
            }
        }
    }

    fn normalize(&mut self) {
        if let Self::Many(vec) = self
            && vec.len() <= 3
        {
            let slice = vec.as_slice();
            *self = match slice.len() {
                0 => Self::Empty,
                1 => Self::One(slice[0]),
                2 => Self::Two([slice[0], slice[1]]),
                3 => Self::Three([slice[0], slice[1], slice[2]]),
                _ => unreachable!(),
            };
        }
    }
}

/// Shared attribute, class, and inline-style payload of an element node.
///
/// Parser-created elements with identical attributes share a single `Arc<ElementData>`; script
/// mutations clone on write via `Arc::make_mut`.
#[derive(Clone, Debug, Default)]
pub struct ElementData {
    /// Every attribute, in the order they were set, each with its text as written (`class` and
    /// `style` too: the classes and the declarations below are what those say).
    pub attrs: Box<[(Arc<str>, Box<str>)]>,
    pub classes: Box<[Arc<str>]>,
    /// The inline style declarations (`property`, `value`) in CSS spelling.
    pub style: Box<[(Arc<str>, Box<str>)]>,
    /// Inline declaration property names marked `!important`.
    pub important: Box<[Arc<str>]>,
    /// True when `style` / `important` were mutated via CSSOM and the cached `"style"` string in
    /// `attrs` is stale until serialized lazily on read.
    pub(crate) style_attr_dirty: bool,
}

impl PartialEq for ElementData {
    fn eq(&self, other: &Self) -> bool {
        if self.classes != other.classes
            || self.style != other.style
            || self.important != other.important
            || self.attrs.len() != other.attrs.len()
        {
            return false;
        }
        if !self.style_attr_dirty && !other.style_attr_dirty {
            return self.attrs == other.attrs;
        }
        self.attrs
            .iter()
            .zip(other.attrs.iter())
            .all(|((ka, va), (kb, vb))| {
                if ka != kb {
                    return false;
                }
                if ka.as_ref() == "style" {
                    return true;
                }
                va == vb
            })
    }
}

impl Eq for ElementData {}

impl ElementData {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.attrs.is_empty()
            && self.classes.is_empty()
            && self.style.is_empty()
            && self.important.is_empty()
    }

    pub(crate) fn upsert_attr(&mut self, key: &str, value: &str) {
        if key == "style" {
            self.style_attr_dirty = false;
        }
        if let Some(entry) = self.attrs.iter_mut().find(|(k, _)| k.as_ref() == key) {
            entry.1 = value.into();
            return;
        }
        let mut next = Vec::with_capacity(self.attrs.len() + 1);
        next.extend(std::mem::take(&mut self.attrs).into_vec());
        next.push((intern_attr(key), value.into()));
        self.attrs = next.into_boxed_slice();
    }

    /// Ensures a `"style"` slot exists in `attrs` (preserving attribute order) and marks its
    /// cached text dirty so serialization can be deferred until an attribute read.
    pub(crate) fn mark_style_attr_dirty(&mut self) {
        self.style_attr_dirty = true;
        if self.attrs.iter().any(|(k, _)| k.as_ref() == "style") {
            return;
        }
        let mut next = Vec::with_capacity(self.attrs.len() + 1);
        next.extend(std::mem::take(&mut self.attrs).into_vec());
        next.push((intern_attr("style"), Box::<str>::from("")));
        self.attrs = next.into_boxed_slice();
    }

    pub(crate) fn remove_attr(&mut self, key: &str) {
        if key == "style" {
            self.style_attr_dirty = false;
        }
        if !self.attrs.iter().any(|(k, _)| k.as_ref() == key) {
            return;
        }
        let mut next = std::mem::take(&mut self.attrs).into_vec();
        next.retain(|(k, _)| k.as_ref() != key);
        self.attrs = next.into_boxed_slice();
    }

    pub(crate) fn set_classes_vec(&mut self, classes: Vec<String>) {
        self.classes = classes
            .into_iter()
            .map(Arc::<str>::from)
            .collect::<Vec<_>>()
            .into_boxed_slice();
    }

    /// Appends `token` to `classes` if absent and synchronizes the `"class"` attribute in place
    /// without cloning existing `Arc<str>` tokens into temporary `String`s.
    pub(crate) fn add_class_in_place(&mut self, token: &str) {
        if !self.classes.iter().any(|c| c.as_ref() == token) {
            let mut next = Vec::with_capacity(self.classes.len() + 1);
            next.extend(std::mem::take(&mut self.classes).into_vec());
            next.push(Arc::<str>::from(token));
            self.classes = next.into_boxed_slice();
        }
        self.sync_class_attr_from_classes();
    }

    /// Removes `token` from `classes` if present and synchronizes the `"class"` attribute in place.
    pub(crate) fn remove_class_in_place(&mut self, token: &str) {
        if self.classes.iter().any(|c| c.as_ref() == token) {
            let mut next = std::mem::take(&mut self.classes).into_vec();
            next.retain(|c| c.as_ref() != token);
            self.classes = next.into_boxed_slice();
        }
        self.sync_class_attr_from_classes();
    }

    fn sync_class_attr_from_classes(&mut self) {
        if let Some((_, existing)) = self.attrs.iter().find(|(k, _)| k.as_ref() == "class")
            && matches_joined_classes(existing, &self.classes)
        {
            return;
        }
        let len: usize = self.classes.iter().map(|c| c.len()).sum::<usize>()
            + self.classes.len().saturating_sub(1);
        let mut text = String::with_capacity(len);
        for (i, class) in self.classes.iter().enumerate() {
            if i > 0 {
                text.push(' ');
            }
            text.push_str(class);
        }
        self.upsert_attr("class", &text);
    }

    pub(crate) fn clear_classes(&mut self) {
        self.classes = Box::new([]);
    }

    pub(crate) fn set_style_vecs(&mut self, style: Vec<(String, String)>, important: Vec<String>) {
        self.style = style
            .into_iter()
            .map(|(k, v)| (intern_attr(&k), v.into_boxed_str()))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        self.important = important
            .into_iter()
            .map(|k| intern_attr(&k))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        self.style_attr_dirty = false;
    }

    pub(crate) fn clear_style(&mut self) {
        self.style = Box::new([]);
        self.important = Box::new([]);
        self.style_attr_dirty = false;
    }

    pub(crate) fn remove_style_prop(&mut self, property: &str) {
        let mut style = std::mem::take(&mut self.style).into_vec();
        style.retain(|(k, _)| k.as_ref() != property);
        self.style = style.into_boxed_slice();
        if self.important.iter().any(|k| k.as_ref() == property) {
            let mut imp = std::mem::take(&mut self.important).into_vec();
            imp.retain(|k| k.as_ref() != property);
            self.important = imp.into_boxed_slice();
        }
    }

    pub(crate) fn set_style_prop(&mut self, property: &str, value: &str, important: bool) {
        if let Some(pos) = self.style.iter().position(|(k, _)| k.as_ref() == property) {
            let last = self.style.len() - 1;
            if pos != last {
                self.style[pos..].rotate_left(1);
            }
            self.style[last].1 = value.into();
        } else {
            let mut style = Vec::with_capacity(self.style.len() + 1);
            style.extend(std::mem::take(&mut self.style).into_vec());
            style.push((intern_attr(property), value.into()));
            self.style = style.into_boxed_slice();
        }

        let had_imp = self.important.iter().any(|k| k.as_ref() == property);
        if important && !had_imp {
            let mut imp = Vec::with_capacity(self.important.len() + 1);
            imp.extend(std::mem::take(&mut self.important).into_vec());
            imp.push(intern_attr(property));
            self.important = imp.into_boxed_slice();
        } else if !important && had_imp {
            let mut imp = std::mem::take(&mut self.important).into_vec();
            imp.retain(|k| k.as_ref() != property);
            self.important = imp.into_boxed_slice();
        }
    }
}

/// Interactive state allocated lazily only for form controls (`<input>`, `<textarea>`, `<select>`,
/// `<option>`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ControlState {
    /// What is typed into an `<input>` or a `<textarea>`, with its caret and selection.
    pub draft: Option<Draft>,
    /// The field's value was set or typed: its `value` attribute is only its default now.
    pub dirty_value: bool,
    pub checked: bool,
    /// `checked` was set or clicked: the `checked` attribute is only its default now.
    pub dirty_checked: bool,
    /// A checkbox's `indeterminate`: shown as a dash, until a click or a script clears it.
    pub indeterminate: bool,
    /// A `<select>`'s chosen option, by its node id (`usize::MAX` for none chosen); `None`
    /// until one is chosen, when the first one marked `selected`, or else the first that can be
    /// chosen, is. A chosen option that has left the select's options counts as `None`.
    pub selected: Option<usize>,
}

#[derive(Clone, Debug)]
pub struct Node {
    pub kind: NodeKind,
    pub namespace: Namespace,
    custom_defined: bool,
    custom_failed: bool,
    parent_raw: NodeId,
    children: Children,
    element: Option<Arc<ElementData>>,
    control: Option<Box<ControlState>>,
}

impl Node {
    pub(super) fn new(kind: NodeKind) -> Self {
        let control = match &kind {
            NodeKind::Element(tag) if &**tag == "input" || &**tag == "textarea" => {
                Some(Box::new(ControlState {
                    draft: Some(Draft::default()),
                    ..ControlState::default()
                }))
            }
            _ => None,
        };
        Self {
            kind,
            namespace: Namespace::Html,
            custom_defined: false,
            custom_failed: false,
            parent_raw: NO_PARENT,
            children: Children::Empty,
            element: None,
            control,
        }
    }

    pub(super) fn with_parts(
        kind: NodeKind,
        namespace: Namespace,
        element: Option<Arc<ElementData>>,
        control: Option<Box<ControlState>>,
    ) -> Self {
        Self {
            kind,
            namespace,
            custom_defined: false,
            custom_failed: false,
            parent_raw: NO_PARENT,
            children: Children::Empty,
            element,
            control,
        }
    }

    pub(crate) fn is_defined(&self) -> bool {
        self.namespace != Namespace::Html
            || !self.tag().is_some_and(super::is_custom_element_name)
            || self.custom_defined
    }

    pub(crate) fn set_custom_defined(&mut self, defined: bool) {
        self.custom_defined = defined;
    }

    pub(crate) fn custom_failed(&self) -> bool {
        self.custom_failed
    }

    pub(crate) fn set_custom_failed(&mut self, failed: bool) {
        self.custom_failed = failed;
    }

    #[inline]
    pub fn parent(&self) -> Option<NodeId> {
        (self.parent_raw != NO_PARENT).then_some(self.parent_raw)
    }

    #[inline]
    pub(crate) fn set_parent(&mut self, parent: Option<NodeId>) {
        self.parent_raw = parent.unwrap_or(NO_PARENT);
    }

    #[inline]
    pub fn children(&self) -> &[NodeId] {
        self.children.as_slice()
    }

    #[inline]
    pub(crate) fn children_mut(&mut self) -> &mut Children {
        &mut self.children
    }

    #[inline]
    pub fn element_data(&self) -> Option<&Arc<ElementData>> {
        self.element.as_ref()
    }

    #[inline]
    pub(crate) fn element_mut(&mut self) -> &mut ElementData {
        Arc::make_mut(
            self.element
                .get_or_insert_with(|| Arc::new(ElementData::default())),
        )
    }

    #[inline]
    pub(crate) fn prune_empty_element(&mut self) {
        if self.element.as_deref().is_some_and(ElementData::is_empty) {
            self.element = None;
        }
    }

    #[inline]
    pub fn attrs(&self) -> &[(Arc<str>, Box<str>)] {
        self.element.as_deref().map_or(&[], |e| &e.attrs)
    }

    #[inline]
    pub fn classes(&self) -> &[Arc<str>] {
        self.element.as_deref().map_or(&[], |e| &e.classes)
    }

    #[inline]
    pub fn classes_joined(&self) -> String {
        let classes = self.classes();
        if classes.is_empty() {
            return String::new();
        }
        let len: usize = classes.iter().map(|c| c.len()).sum::<usize>() + classes.len() - 1;
        let mut out = String::with_capacity(len);
        for (i, class) in classes.iter().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            out.push_str(class);
        }
        out
    }

    #[inline]
    pub fn style(&self) -> &[(Arc<str>, Box<str>)] {
        self.element.as_deref().map_or(&[], |e| &e.style)
    }

    #[inline]
    pub(crate) fn style_attr_dirty(&self) -> bool {
        self.element.as_deref().is_some_and(|e| e.style_attr_dirty)
    }

    #[inline]
    pub fn important(&self) -> &[Arc<str>] {
        self.element.as_deref().map_or(&[], |e| &e.important)
    }

    #[inline]
    pub fn has_important(&self, property: &str) -> bool {
        self.important().iter().any(|k| k.as_ref() == property)
    }

    #[inline]
    pub fn control(&self) -> Option<&ControlState> {
        self.control.as_deref()
    }

    #[inline]
    pub fn control_mut(&mut self) -> &mut ControlState {
        self.control
            .get_or_insert_with(|| Box::new(ControlState::default()))
    }

    #[inline]
    pub fn draft(&self) -> Option<&Draft> {
        self.control.as_deref().and_then(|c| c.draft.as_ref())
    }

    #[inline]
    pub fn draft_mut(&mut self) -> Option<&mut Draft> {
        self.control.as_deref_mut().and_then(|c| c.draft.as_mut())
    }

    #[inline]
    pub fn set_draft(&mut self, draft: Option<Draft>) {
        if let Some(d) = draft {
            self.control_mut().draft = Some(d);
        } else if let Some(ctrl) = self.control.as_deref_mut() {
            ctrl.draft = None;
        }
    }

    #[inline]
    pub fn dirty_value(&self) -> bool {
        self.control.as_deref().is_some_and(|c| c.dirty_value)
    }

    #[inline]
    pub fn set_dirty_value(&mut self, dirty: bool) {
        if dirty {
            self.control_mut().dirty_value = true;
        } else if let Some(ctrl) = self.control.as_deref_mut() {
            ctrl.dirty_value = false;
        }
    }

    #[inline]
    pub fn checked(&self) -> bool {
        self.control.as_deref().is_some_and(|c| c.checked)
    }

    #[inline]
    pub fn set_checked(&mut self, checked: bool) {
        if checked {
            self.control_mut().checked = true;
        } else if let Some(ctrl) = self.control.as_deref_mut() {
            ctrl.checked = false;
        }
    }

    #[inline]
    pub fn dirty_checked(&self) -> bool {
        self.control.as_deref().is_some_and(|c| c.dirty_checked)
    }

    #[inline]
    pub fn set_dirty_checked(&mut self, dirty: bool) {
        if dirty {
            self.control_mut().dirty_checked = true;
        } else if let Some(ctrl) = self.control.as_deref_mut() {
            ctrl.dirty_checked = false;
        }
    }

    #[inline]
    pub fn indeterminate(&self) -> bool {
        self.control.as_deref().is_some_and(|c| c.indeterminate)
    }

    #[inline]
    pub fn set_indeterminate(&mut self, indeterminate: bool) {
        if indeterminate {
            self.control_mut().indeterminate = true;
        } else if let Some(ctrl) = self.control.as_deref_mut() {
            ctrl.indeterminate = false;
        }
    }

    #[inline]
    pub fn selected(&self) -> Option<usize> {
        self.control.as_deref().and_then(|c| c.selected)
    }

    #[inline]
    pub fn set_selected(&mut self, selected: Option<usize>) {
        if selected.is_some() {
            self.control_mut().selected = selected;
        } else if let Some(ctrl) = self.control.as_deref_mut() {
            ctrl.selected = None;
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
        self.attrs()
            .iter()
            .find(|(key, _)| key.as_ref() == name)
            .map(|(_, value)| value.as_ref())
    }

    pub fn has_class(&self, class: &str) -> bool {
        self.classes().iter().any(|c| c.as_ref() == class)
    }

    pub fn style_value(&self, property: &str) -> Option<&str> {
        self.style()
            .iter()
            .find(|(key, _)| key.as_ref() == property)
            .map(|(_, value)| value.as_ref())
    }

    /// The text of a text node, a comment or a processing instruction.
    pub fn data(&self) -> Option<&str> {
        match &self.kind {
            NodeKind::Text(text) | NodeKind::Comment(text) => Some(text),
            NodeKind::ProcessingInstruction(instruction) => Some(&instruction.data),
            _ => None,
        }
    }

    /// The text [`Node::data`] reads, to replace.
    pub(crate) fn data_mut(&mut self) -> Option<&mut Arc<str>> {
        match &mut self.kind {
            NodeKind::Text(text) | NodeKind::Comment(text) => Some(text),
            NodeKind::ProcessingInstruction(instruction) => Some(&mut instruction.data),
            _ => None,
        }
    }
}

fn matches_joined_classes(existing: &str, classes: &[Arc<str>]) -> bool {
    let mut rest = existing;
    for (i, class) in classes.iter().enumerate() {
        if i > 0 {
            let Some(after) = rest.strip_prefix(' ') else {
                return false;
            };
            rest = after;
        }
        let Some(after) = rest.strip_prefix(class.as_ref()) else {
            return false;
        };
        rest = after;
    }
    rest.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_and_children_stay_compact() {
        assert_eq!(std::mem::size_of::<NodeKind>(), 24);
        assert_eq!(std::mem::size_of::<Children>(), 16);
        assert!(
            std::mem::size_of::<Node>() <= 64,
            "Node grew to {} bytes",
            std::mem::size_of::<Node>()
        );
    }
}

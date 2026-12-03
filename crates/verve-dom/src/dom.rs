//! The document scripts write into: nodes, their attributes and classes, their inline style,
//! and the state a person's hands leave in them — what is typed in a field, which box is
//! ticked, which element has the focus.
//!
//! Plain Rust, with no engine in it. The JavaScript objects a script holds (`HTMLElement`,
//! `document`) are handles onto nodes here — see `bind` — and whoever draws the document reads
//! it from here, in a [`crate::Snapshot`]. What a node *looks* like is [`crate::css`]'s
//! business; what a node *is* is this module's.
//!
//! Lifted from su-editor's Obsidian host, where the same arena holds every plugin's DOM.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::input::LastInput;

mod attr_ids;
mod attrs;
mod edit;
mod fields;
mod iframe;
pub(crate) mod marks;
mod names;
mod node;
mod ranges;
mod reclaim;
mod shadow;

pub(crate) use edit::Edit;
use iframe::Iframes;
pub use names::{camel_name, css_name, parse_style};
pub use node::{Namespace, Node, NodeId, NodeKind};
pub(crate) use ranges::{Contents, Ranges, utf16_len};
pub use ranges::{Direction, RangeData, RangeError};
use shadow::Shadows;
pub(crate) use shadow::is_custom_element_name;
pub use shadow::{Shadow, ShadowMode, SlotAssignment};

/// One place in the arena: the node living there, and how many nodes have lived there before
/// it — so an id kept past its node's life names nothing rather than its successor.
///
/// The node is held by an `Arc`: a copy of the arena — the snapshot a drawer reads, on another
/// thread — shares every node with it, and a node changed afterwards is copied then.
///
/// A place whose generation has run out is retired, never reused: no id is ever given twice.
#[derive(Clone, Debug, Default)]
struct Slot {
    generation: u32,
    /// The node is in the window's document — kept here so asking is not a walk to the root.
    connected: bool,
    node: Option<Arc<Node>>,
}

const INDEX_BITS: u32 = 24;
const INDEX_MASK: u32 = (1 << INDEX_BITS) - 1;
/// A slot retires when its generation runs out, so that an old handle never names a node made
/// later. The last two generations (254, 255) go to no node: they are the ids of generated boxes
/// (see [`pseudo_node`]).
const MAX_GENERATION: u32 = u8::MAX as u32 - 2;
/// The generations the ids of generated boxes carry: no arena node ever has one.
const GENERATION_BEFORE: u32 = u8::MAX as u32;
const GENERATION_AFTER: u32 = u8::MAX as u32 - 1;

fn split(id: NodeId) -> (usize, u32) {
    ((id & INDEX_MASK) as usize, id >> INDEX_BITS)
}

fn join(index: usize, generation: u32) -> NodeId {
    (generation << INDEX_BITS) | index as u32
}

/// The id a layout gives the box `::before` or `::after` of the element `source` makes, so that
/// the box can be read like an element's: it carries the arena place of `source` and a generation
/// no node has. `None` for any other part.
pub fn pseudo_node(source: NodeId, part: crate::css::PseudoElement) -> Option<NodeId> {
    use crate::css::PseudoElement;
    let generation = match part {
        PseudoElement::Before => GENERATION_BEFORE,
        PseudoElement::After => GENERATION_AFTER,
        _ => return None,
    };
    Some(join((source & INDEX_MASK) as usize, generation))
}

/// The arena place and the part a generated box's id (see [`pseudo_node`]) stands for.
pub(crate) fn pseudo_place(id: NodeId) -> Option<(usize, crate::css::PseudoElement)> {
    use crate::css::PseudoElement;
    let part = match id >> INDEX_BITS {
        GENERATION_BEFORE => PseudoElement::Before,
        GENERATION_AFTER => PseudoElement::After,
        _ => return None,
    };
    Some(((id & INDEX_MASK) as usize, part))
}

/// Whether `id` is the id of a generated box and no node's.
pub fn is_pseudo_node(id: NodeId) -> bool {
    pseudo_place(id).is_some()
}

/// How many nodes an arena holds at most, unless told otherwise ([`Dom::max_nodes`]).
pub const DEFAULT_MAX_NODES: usize = 1 << 24;

/// An attribute that changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AttrChange {
    pub node: NodeId,
    pub name: String,
    pub old: Option<String>,
    pub new: Option<String>,
}

/// What a script's change was, as a `MutationObserver` hears it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mutation {
    ChildList {
        target: NodeId,
        added: Vec<NodeId>,
        removed: Vec<NodeId>,
        previous: Option<NodeId>,
        next: Option<NodeId>,
    },
    Attributes {
        target: NodeId,
        name: String,
        old: Option<String>,
    },
    CharacterData {
        target: NodeId,
        old: String,
    },
}

impl Mutation {
    pub fn target(&self) -> NodeId {
        match self {
            Self::ChildList { target, .. }
            | Self::Attributes { target, .. }
            | Self::CharacterData { target, .. } => *target,
        }
    }
}

/// The document: one tree under `<html>`, every node made but not (yet) put in it, and the
/// documents `DOMParser` makes, kept in one arena for the life of the realm.
///
/// A node's id is its place in the arena and the generation of that place, so ids stay small,
/// lookups are an index, and a freed place is reused without a stale id ever reaching the new
/// node. The arena remembers what changed since it was last asked — [`Dom::take_changes`] — so
/// styles are worked out again and views redrawn for those subtrees alone, and it keeps the
/// roots of detached trees so they can be reclaimed once nothing can reach them.
///
/// Cloning it is cheap — the nodes are shared, see `Slot` — which is what a snapshot of it is.
#[derive(Clone, Debug)]
pub struct Dom {
    slots: Vec<Slot>,
    free: Vec<u32>,
    live: usize,
    pub document: NodeId,
    /// The `<script>`s that have run or never will: see `marks.rs`.
    started: HashSet<NodeId>,
    /// The `<link>`s the page's own parser made.
    parser_made: HashSet<NodeId>,
    pub html: NodeId,
    pub head: NodeId,
    pub body: NodeId,
    /// The element with the keyboard, if any.
    pub focused: Option<NodeId>,
    /// Whether the focus ring shows on the focused element: `:focus-visible`.
    pub focus_visible: bool,
    /// What the person did last, which says whether a focus the page asks for shows its ring.
    pub(crate) last_input: LastInput,
    /// The elements the pointer is over, innermost first; see [`Dom::set_hovered`].
    hovered: Vec<NodeId>,
    /// The element a button is held down on: `:active`.
    pub active: Option<NodeId>,
    /// Moves on every change, so whoever draws the tree knows when to draw it again.
    pub revision: u64,
    /// Nodes changed since the last [`Dom::take_changes`], in the order they changed.
    changed: Vec<NodeId>,
    changed_set: HashSet<NodeId>,
    /// The nodes in `changed` that changed in less than their own state: see [`marks::Touch`].
    touched: HashMap<NodeId, marks::Touch>,
    /// For a node whose list of children changed, the lowest place in it that did: nothing before
    /// it moved.
    child_from: HashMap<NodeId, usize>,
    /// 媒体绑定独立消费的变更，不能依赖观察者是否启用，也不能抢走绘制变化。
    media_changed: HashSet<NodeId>,
    /// Subtrees whose place in the document changed: `true` connected, `false` disconnected.
    moved: Vec<(NodeId, bool)>,
    /// Nodes whose parent changed since the bindings last looked: their objects' links follow.
    relinked: Vec<NodeId>,
    /// What changed, as observers hear it — kept only while [`Dom::record_mutations`] says.
    mutations: Vec<(Mutation, Vec<NodeId>)>,
    /// Whether to keep [`Mutation`]s: while a `MutationObserver` watches.
    pub record_mutations: bool,
    /// Attribute changes since the bindings last looked, kept while [`Dom::watch_attrs`] says:
    /// what `attributeChangedCallback` is told.
    attr_log: Vec<AttrChange>,
    /// Whether to keep the attribute log: once a custom element observes attributes.
    pub(crate) watch_attrs: bool,
    /// The numbers of the attributes an `Attr` was taken of.
    attr_ids: attr_ids::AttrIds,
    /// Trees in no tree: candidates for reclaiming.
    roots: HashSet<NodeId>,
    /// Nodes the host itself holds — the document, the places it puts things — never reclaimed.
    pinned: HashSet<NodeId>,
    /// Nodes whose subtrees are drawn as views of their own; see [`Dom::partition_of`].
    partitions: HashSet<NodeId>,
    /// The live ranges and the selection: see `ranges.rs`.
    pub(crate) ranges: Ranges,
    /// `document.designMode = "on"`: the whole document is editable.
    pub design_mode: bool,
    /// Every `<style>` element made: the ones in the document are stylesheets.
    styles: HashSet<NodeId>,
    /// The shadow roots and what is assigned to their slots.
    shadows: Shadows,
    /// Hosted `about:blank` subdocuments of connected `<iframe>` elements.
    iframes: Iframes,
    /// Whether something that decides a slot's assignment changed since it was last asked.
    slot_dirty: bool,
    /// Moves when what a `<style>` holds, or which are in the document, may have changed.
    styles_revision: u64,
    /// Where the last child looked up was among its parent's children: walking siblings one
    /// by one finds each next to the last, not by a search. Only a hint, always checked.
    sibling_hint: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// 宿主建议的节点上限；创建前可通过 [`Dom::is_full`] 检查。
    pub max_nodes: usize,
    /// The files each `type=file` input holds (P32).
    pub(crate) files: HashMap<NodeId, Vec<std::path::PathBuf>>,
    /// Whether any node has ever had an inline style declaration using the `inherit` keyword.
    inline_inherit: bool,
    /// Decoded URL fragment (`#id`) used to evaluate `:target`.
    target_fragment: Option<String>,
    /// Elements currently in the HTML Top Layer (e.g. `<dialog>` opened via `showModal()`).
    top_layer: Vec<NodeId>,
}

/// What changed since the arena was last asked.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Changes {
    /// Every node changed — its own state, or its list of children.
    pub nodes: Vec<NodeId>,
    /// The nodes of `nodes` that did not change themselves, and how they were reached.
    pub touched: HashMap<NodeId, marks::Touch>,
    /// For a node whose list of children changed, the lowest place in it that did.
    pub child_from: HashMap<NodeId, usize>,
}

impl Default for Dom {
    fn default() -> Self {
        Self::new()
    }
}

impl Dom {
    pub fn new() -> Self {
        let mut dom = Self {
            slots: Vec::new(),
            free: Vec::new(),
            live: 0,
            document: 0,
            started: HashSet::new(),
            parser_made: HashSet::new(),
            html: 0,
            head: 0,
            body: 0,
            focused: None,
            focus_visible: false,
            last_input: LastInput::default(),
            hovered: Vec::new(),
            active: None,
            revision: 0,
            changed: Vec::new(),
            changed_set: HashSet::new(),
            touched: HashMap::new(),
            child_from: HashMap::new(),
            media_changed: HashSet::new(),
            moved: Vec::new(),
            attr_log: Vec::new(),
            watch_attrs: false,
            attr_ids: attr_ids::AttrIds::default(),
            relinked: Vec::new(),
            mutations: Vec::new(),
            record_mutations: false,
            roots: HashSet::new(),
            pinned: HashSet::new(),
            partitions: HashSet::new(),
            ranges: Ranges::default(),
            design_mode: false,
            styles: HashSet::new(),
            shadows: Shadows::default(),
            iframes: Iframes::default(),
            slot_dirty: false,
            styles_revision: 0,
            sibling_hint: Default::default(),
            max_nodes: DEFAULT_MAX_NODES,
            files: HashMap::new(),
            inline_inherit: false,
            target_fragment: None,
            top_layer: Vec::new(),
        };
        let document = dom.create_document();
        dom.slots[split(document).0].connected = true;
        let (html, head, body) = dom.fill_html_document(document);
        dom.document = document;
        dom.html = html;
        dom.head = head;
        dom.body = body;
        for id in [document, html, head, body] {
            dom.pinned.insert(id);
        }
        dom.take_changes();
        dom.take_moved();
        dom.relinked.clear();
        dom
    }

    /// A document with `<html>`, `<head>` and `<body>` in it: answers the four.
    pub fn create_html_document(&mut self) -> (NodeId, NodeId, NodeId, NodeId) {
        let document = self.create_document();
        let (html, head, body) = self.fill_html_document(document);
        (document, html, head, body)
    }

    fn fill_html_document(&mut self, document: NodeId) -> (NodeId, NodeId, NodeId) {
        let html = self.create_element("html");
        let head = self.create_element("head");
        let body = self.create_element("body");
        self.append(document, html);
        self.append(html, head);
        self.append(html, body);
        (html, head, body)
    }

    fn insert(&mut self, node: Node) -> NodeId {
        self.live += 1;
        self.revision = self.revision.wrapping_add(1);
        let id = match self.free.pop() {
            Some(index) => {
                let slot = &mut self.slots[index as usize];
                slot.node = Some(Arc::new(node));
                slot.connected = false;
                join(index as usize, slot.generation)
            }
            None => {
                // 槽位编号不能侵入代数位；耗尽的槽位永不复用。
                let index = self.slots.len();
                assert!(index <= INDEX_MASK as usize, "DOM 槽位已耗尽");
                self.slots.push(Slot {
                    generation: 0,
                    connected: false,
                    node: Some(Arc::new(node)),
                });
                join(index, 0)
            }
        };
        self.roots.insert(id);
        self.mark_media(id);
        id
    }

    /// 是否达到建议节点上限，或已无可编码且未退役的槽位。
    pub fn is_full(&self) -> bool {
        self.live >= self.max_nodes
            || (self.free.is_empty() && self.slots.len() > INDEX_MASK as usize)
    }

    /// Moves when a `<style>`'s text, or which `<style>`s are in the document, may have
    /// changed: when it has not, the sheets read last are still the sheets.
    pub fn styles_revision(&self) -> u64 {
        self.styles_revision
    }

    /// Updates the document's active URL fragment (`:target`), marking affected elements.
    pub fn set_target_fragment(&mut self, fragment: Option<&str>) {
        let next = fragment
            .filter(|f| !f.is_empty())
            .map(percent_decode_fragment);
        if self.target_fragment == next {
            return;
        }
        let old_target = self.target_element();
        self.target_fragment = next;
        let new_target = self.target_element();
        if let Some(id) = old_target {
            self.mark(id);
        }
        if let Some(id) = new_target
            && Some(id) != old_target
        {
            self.mark(id);
        }
    }

    /// First element in the main document matching the current URL fragment, if any.
    pub fn target_element(&self) -> Option<NodeId> {
        let frag = self.target_fragment.as_deref()?;
        self.descendants(self.document).into_iter().find(|&id| {
            self.get(id)
                .is_some_and(|n| n.is_element() && n.attr("id") == Some(frag))
        })
    }

    /// Whether `id` is the document's `:target` element.
    pub fn is_target(&self, id: NodeId) -> bool {
        let Some(frag) = self.target_fragment.as_deref() else {
            return false;
        };
        if self.get(id).and_then(|n| n.attr("id")) != Some(frag) {
            return false;
        }
        self.target_element() == Some(id)
    }

    /// Adds `id` to the document's Top Layer stack (e.g. `<dialog>.showModal()`).
    pub fn push_top_layer(&mut self, id: NodeId) {
        if !self.top_layer.contains(&id) {
            self.top_layer.push(id);
            self.mark(id);
        }
    }

    /// Removes `id` from the document's Top Layer stack (e.g. `<dialog>.close()`).
    pub fn remove_top_layer(&mut self, id: NodeId) {
        if let Some(pos) = self.top_layer.iter().position(|&n| n == id) {
            self.top_layer.remove(pos);
            self.mark(id);
        }
    }

    /// Whether `id` is currently connected and in the document's Top Layer (`:modal`).
    pub fn is_in_top_layer(&self, id: NodeId) -> bool {
        self.is_connected(id) && self.top_layer.contains(&id)
    }

    /// Elements currently in the Top Layer, bottom to top.
    pub fn top_layer(&self) -> &[NodeId] {
        &self.top_layer
    }

    /// Marks `id` changed.
    pub fn mark(&mut self, id: NodeId) {
        self.mark_media(id);
        self.revision = self.revision.wrapping_add(1);
        if !self.styles.is_empty()
            && (self.styles.contains(&id)
                || self.parent(id).is_some_and(|p| self.styles.contains(&p)))
        {
            self.styles_revision = self.styles_revision.wrapping_add(1);
        }
        if self.changed_set.insert(id) {
            self.changed.push(id);
        }
        self.touched.remove(&id);
    }

    fn mark_media(&mut self, id: NodeId) {
        let Some(node) = self.get(id) else {
            return;
        };
        if node.namespace != Namespace::Html {
            return;
        }
        match node.tag() {
            Some("video" | "audio") => {
                self.media_changed.insert(id);
            }
            Some("source") => {
                if let Some(parent) = self.parent(id)
                    && self.get(parent).is_some_and(|p| {
                        p.namespace == Namespace::Html && matches!(p.tag(), Some("video" | "audio"))
                    })
                {
                    self.media_changed.insert(parent);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn take_media_changes(&mut self) -> Vec<NodeId> {
        let mut nodes: Vec<_> = self.media_changed.drain().collect();
        nodes.sort_unstable();
        nodes
    }

    /// What changed since the last time this was asked, and forgets it.
    pub fn take_changes(&mut self) -> Changes {
        self.changed_set.clear();
        Changes {
            nodes: std::mem::take(&mut self.changed),
            touched: std::mem::take(&mut self.touched),
            child_from: std::mem::take(&mut self.child_from),
        }
    }

    /// Whether anything changed since [`Dom::take_changes`] was last asked.
    pub fn has_changes(&self) -> bool {
        !self.changed.is_empty()
    }

    /// Whether `id` is currently marked changed since the last [`Dom::take_changes`].
    pub(crate) fn is_node_changed(&self, id: NodeId) -> bool {
        self.changed_set.contains(&id)
    }

    /// How `id` was touched since the last [`Dom::take_changes`], if only indirectly.
    pub(crate) fn touch_of(&self, id: NodeId) -> Option<marks::Touch> {
        self.touched.get(&id).copied()
    }

    /// Whether any node in this DOM has set an inline declaration to `inherit`.
    pub(crate) fn has_inline_inherit(&self) -> bool {
        self.inline_inherit
    }

    /// Subtrees that joined (`true`) or left (`false`) the document since this was last asked.
    pub fn take_moved(&mut self) -> Vec<(NodeId, bool)> {
        std::mem::take(&mut self.moved)
    }

    /// The attribute changes since this was last asked, while [`Dom::watch_attrs`] is on.
    pub(crate) fn take_attr_changes(&mut self) -> Vec<AttrChange> {
        std::mem::take(&mut self.attr_log)
    }

    pub(crate) fn take_relinked(&mut self) -> Vec<NodeId> {
        std::mem::take(&mut self.relinked)
    }

    pub(crate) fn has_relinked(&self) -> bool {
        !self.relinked.is_empty()
    }

    /// The mutations recorded since this was last asked.
    pub fn take_mutations(&mut self) -> Vec<Mutation> {
        self.take_mutation_paths()
            .into_iter()
            .map(|(mutation, _)| mutation)
            .collect()
    }

    /// 祖先链在变更发生时冻结，绑定层据此确定接收者，而不是等微任务时重查树。
    pub(crate) fn take_mutation_paths(&mut self) -> Vec<(Mutation, Vec<NodeId>)> {
        std::mem::take(&mut self.mutations)
    }

    pub fn has_mutations(&self) -> bool {
        !self.mutations.is_empty()
    }

    fn record(&mut self, mutation: Mutation) {
        if self.record_mutations {
            let mut path = Vec::new();
            let mut at = Some(mutation.target());
            while let Some(node) = at {
                path.push(node);
                at = self.parent(node);
            }
            self.mutations.push((mutation, path));
        }
    }

    pub fn create_element(&mut self, tag: &str) -> NodeId {
        self.create_element_ns(tag, Namespace::Html)
    }

    pub fn create_element_ns(&mut self, tag: &str, namespace: Namespace) -> NodeId {
        let tag = tag.to_ascii_lowercase();
        let style = tag == "style";
        let mut node = Node::new(NodeKind::Element(tag));
        node.namespace = namespace;
        if namespace != Namespace::Html {
            node.draft = None;
        }
        let id = self.insert(node);
        if style {
            self.styles.insert(id);
        }
        id
    }

    /// The `<style>` elements in the document `root` is, with the stylesheet each holds, in
    /// document order.
    pub fn style_sheets(&self) -> Vec<(NodeId, String)> {
        let mut out: Vec<(NodeId, String)> = self
            .styles
            .iter()
            .copied()
            .filter(|id| self.exists(*id) && self.is_connected(*id))
            .map(|id| (id, self.text_content(id)))
            .collect();
        let order: std::collections::HashMap<NodeId, usize> = self
            .subtree(self.document)
            .into_iter()
            .enumerate()
            .map(|(index, id)| (id, index))
            .collect();
        out.sort_by_key(|(id, _)| order.get(id).copied().unwrap_or(usize::MAX));
        out
    }

    /// Where the node is in its tree: its place among its parent's children, and its
    /// parent's, and so on up, read from the top.
    fn tree_path(&self, id: NodeId) -> Vec<usize> {
        let mut out = Vec::new();
        let mut at = id;
        while let Some(parent) = self.parent(at) {
            out.push(self.index_of(parent, at).unwrap_or(0));
            at = parent;
        }
        out.reverse();
        out
    }

    /// Document order of two nodes in one tree.
    pub fn order(&self, a: NodeId, b: NodeId) -> std::cmp::Ordering {
        self.tree_path(a).cmp(&self.tree_path(b))
    }

    /// Where `child` is among `parent`'s children: next to the last one looked up when it is
    /// there (walking siblings), searched for otherwise.
    pub fn index_of(&self, parent: NodeId, child: NodeId) -> Option<usize> {
        use std::sync::atomic::Ordering;
        let children = self.children(parent);
        let hint = self.sibling_hint.load(Ordering::Relaxed);
        let found = [
            hint,
            hint.wrapping_add(1),
            hint.wrapping_sub(1),
            hint.wrapping_add(2),
        ]
        .into_iter()
        .find(|at| children.get(*at) == Some(&child))
        .or_else(|| children.iter().position(|c| *c == child))?;
        self.sibling_hint.store(found, Ordering::Relaxed);
        Some(found)
    }

    pub fn create_comment(&mut self, data: &str) -> NodeId {
        self.insert(Node::new(NodeKind::Comment(data.to_owned())))
    }

    pub fn create_text(&mut self, text: &str) -> NodeId {
        self.insert(Node::new(NodeKind::Text(text.to_owned())))
    }

    pub fn create_fragment(&mut self) -> NodeId {
        self.insert(Node::new(NodeKind::Fragment))
    }

    pub fn create_doctype(&mut self, name: &str) -> NodeId {
        self.insert(Node::new(NodeKind::Doctype(name.to_owned())))
    }

    /// A document of its own, outside the window's: what `DOMParser` makes.
    pub fn create_document(&mut self) -> NodeId {
        self.insert(Node::new(NodeKind::Document))
    }

    /// The first element `tag` in `root`, `root` itself included.
    pub fn first_tag(&self, root: NodeId, tag: &str) -> Option<NodeId> {
        std::iter::once(root)
            .chain(self.descendants(root))
            .find(|id| self.get(*id).and_then(|n| n.tag()) == Some(tag))
    }

    /// The id of the node that holds the arena place `index` now.
    pub(crate) fn id_at(&self, index: usize) -> Option<NodeId> {
        let slot = self.slots.get(index)?;
        slot.node.as_ref().map(|_| join(index, slot.generation))
    }

    pub fn get(&self, id: NodeId) -> Option<&Node> {
        let (index, generation) = split(id);
        let slot = self.slots.get(index)?;
        (slot.generation == generation)
            .then_some(slot.node.as_deref())
            .flatten()
    }

    /// The node, to change; it is marked changed.
    pub fn get_mut(&mut self, id: NodeId) -> Option<&mut Node> {
        if !self.exists(id) {
            return None;
        }
        self.mark(id);
        self.node_mut(id)
    }

    fn node_mut(&mut self, id: NodeId) -> Option<&mut Node> {
        let (index, generation) = split(id);
        let slot = self.slots.get_mut(index)?;
        if slot.generation != generation {
            return None;
        }
        slot.node.as_mut().map(Arc::make_mut)
    }

    pub fn exists(&self, id: NodeId) -> bool {
        self.get(id).is_some()
    }

    pub fn children(&self, id: NodeId) -> &[NodeId] {
        self.get(id).map_or(&[], |node| &node.children)
    }

    pub fn parent(&self, id: NodeId) -> Option<NodeId> {
        self.get(id).and_then(|node| node.parent)
    }

    /// The element `id` is in, if what it is in is an element.
    pub fn parent_element(&self, id: NodeId) -> Option<NodeId> {
        self.parent(id)
            .filter(|p| self.get(*p).is_some_and(Node::is_element))
    }

    /// Whether `inner` is `outer` or inside it.
    pub fn contains(&self, outer: NodeId, inner: NodeId) -> bool {
        let mut at = Some(inner);
        while let Some(id) = at {
            if id == outer {
                return true;
            }
            at = self.parent(id);
        }
        false
    }

    /// The node before or after `id` among its parent's children (`step` -1 or 1), elements
    /// only when `elements_only`.
    pub fn sibling(&self, id: NodeId, step: isize, elements_only: bool) -> Option<NodeId> {
        let parent = self.parent(id)?;
        let children = self.children(parent);
        let mut at = self.index_of(parent, id)? as isize;
        loop {
            at += step;
            if at < 0 || at as usize >= children.len() {
                return None;
            }
            let candidate = children[at as usize];
            if !elements_only || self.get(candidate).is_some_and(Node::is_element) {
                self.sibling_hint
                    .store(at as usize, std::sync::atomic::Ordering::Relaxed);
                return Some(candidate);
            }
        }
    }

    /// The pointer is over `path` now: the element it is on first, then each element that one
    /// is in. Answers the elements it left and the ones it came onto, each innermost first, and
    /// marks them changed so a `:hover` rule is applied or taken off.
    pub fn set_hovered(&mut self, path: Vec<NodeId>) -> (Vec<NodeId>, Vec<NodeId>) {
        let left: Vec<NodeId> = self
            .hovered
            .iter()
            .copied()
            .filter(|id| !path.contains(id))
            .collect();
        let entered: Vec<NodeId> = path
            .iter()
            .copied()
            .filter(|id| !self.hovered.contains(id))
            .collect();
        self.hovered = path;
        for id in left.iter().chain(entered.iter()) {
            if self.exists(*id) {
                self.mark(*id);
            }
        }
        (left, entered)
    }

    /// Whether the pointer is over `id`: on it, or on something inside it.
    pub fn is_hovered(&self, id: NodeId) -> bool {
        self.hovered.contains(&id)
    }

    /// The innermost element the pointer is over.
    pub fn hovered(&self) -> Option<NodeId> {
        self.hovered.first().copied()
    }

    /// Whether the element with the keyboard is `id` or inside it: `:focus-within`.
    pub fn focus_within(&self, id: NodeId) -> bool {
        self.focused
            .is_some_and(|f| self.shadow_including_contains(id, f))
    }

    /// The root of the tree `id` is in.
    pub fn root_of(&self, id: NodeId) -> NodeId {
        let mut at = id;
        while let Some(parent) = self.parent(at) {
            at = parent;
        }
        at
    }

    /// The document `id` is in, if it is in one.
    pub fn document_of(&self, id: NodeId) -> Option<NodeId> {
        let root = self.root_of(id);
        matches!(self.get(root).map(|n| &n.kind), Some(NodeKind::Document)).then_some(root)
    }

    /// Whether the node is in the window's document.
    pub fn is_connected(&self, id: NodeId) -> bool {
        let (index, generation) = split(id);
        self.slots
            .get(index)
            .is_some_and(|s| s.generation == generation && s.node.is_some() && s.connected)
    }

    /// Marks `id`'s subtree in or out of the window's document, when that changed.
    fn set_connected(&mut self, id: NodeId, connected: bool) {
        if self.is_connected(id) == connected {
            return;
        }
        let mut stack = vec![id];
        let mut detached_docs = Vec::new();
        let mut style = false;
        while let Some(at) = stack.pop() {
            let (index, generation) = split(at);
            let Some(slot) = self.slots.get_mut(index) else {
                continue;
            };
            if slot.generation != generation {
                continue;
            }
            slot.connected = connected;
            if let Some(node) = &slot.node {
                style |= node.tag() == Some("style");
                stack.extend(node.children.iter().copied());
                stack.extend(self.shadows.root_of_host(at));
                if connected {
                    stack.extend(self.iframes.doc_of_host(at));
                } else if let Some(doc) = self.iframes.forget(at) {
                    detached_docs.push(doc);
                    stack.push(doc);
                }
                if node.namespace == Namespace::Html
                    && matches!(node.tag(), Some("video" | "audio"))
                {
                    self.media_changed.insert(at);
                }
            }
        }
        for doc in detached_docs {
            if self.exists(doc) {
                self.roots.insert(doc);
            }
        }
        if style {
            self.styles_revision = self.styles_revision.wrapping_add(1);
        }
    }

    /// The nearest partition `id` is in, itself included; the root of its tree when there is
    /// none.
    pub fn partition_of(&self, id: NodeId) -> NodeId {
        let mut at = id;
        loop {
            if self.partitions.contains(&at) {
                return at;
            }
            match self
                .parent(at)
                .or_else(|| self.shadow_host(at))
                .or_else(|| self.iframe_host(at))
            {
                Some(parent) => at = parent,
                None => return at,
            }
        }
    }

    /// Takes the node out of its parent, if it has one.
    pub fn detach(&mut self, id: NodeId) {
        let Some(parent) = self.parent(id) else {
            return;
        };
        let Some(at) = self.index_of(parent, id) else {
            return;
        };
        let (previous, next) = if self.record_mutations {
            let children = self.children(parent);
            (
                at.checked_sub(1).map(|i| children[i]),
                children.get(at + 1).copied(),
            )
        } else {
            (None, None)
        };
        self.ranges_removing(id, parent, at);
        if let Some(node) = self.node_mut(parent) {
            node.children.remove(at);
        }
        self.note_slot_input(None);
        self.unlink(id);
        self.mark_children_from(parent, at);
        self.record(Mutation::ChildList {
            target: parent,
            added: Vec::new(),
            removed: vec![id],
            previous,
            next,
        });
    }

    /// 多节点转换一次移走同一父节点中的成员，避免每次搬移都扫描和移动整条兄弟列表。
    pub(crate) fn detach_many(&mut self, ids: &[NodeId]) {
        let selected: HashSet<NodeId> = ids.iter().copied().collect();
        let parents: HashSet<NodeId> = ids.iter().filter_map(|id| self.parent(*id)).collect();
        if !self.ranges_unaffected(&selected, &parents) {
            ids.iter().for_each(|id| self.detach(*id));
            return;
        }
        let mut links = std::collections::HashMap::new();
        for parent in &parents {
            let children = self.children(*parent);
            for (at, id) in children.iter().enumerate() {
                links.insert(
                    *id,
                    (
                        *parent,
                        at.checked_sub(1).map(|i| children[i]),
                        children.get(at + 1).copied(),
                    ),
                );
            }
        }
        for parent in parents {
            if let Some(node) = self.node_mut(parent) {
                node.children.retain(|id| !selected.contains(id));
            }
        }
        for id in ids {
            let Some((parent, previous, next)) = links.remove(id) else {
                continue;
            };
            if let Some(previous) = previous.and_then(|id| links.get_mut(&id)) {
                previous.2 = next;
            }
            if let Some(next) = next.and_then(|id| links.get_mut(&id)) {
                next.1 = previous;
            }
            self.unlink(*id);
            self.mark_children(parent);
            self.record(Mutation::ChildList {
                target: parent,
                added: Vec::new(),
                removed: vec![*id],
                previous,
                next,
            });
        }
    }

    /// What taking `id` out of its parent does to `id`, once its parent no longer lists it.
    fn unlink(&mut self, id: NodeId) {
        let was_connected = self.is_connected(id);
        if let Some(node) = self.node_mut(id) {
            node.parent = None;
        }
        if self
            .focused
            .is_some_and(|focused| self.contains(id, focused))
        {
            self.focused = None;
        }
        if self.active.is_some_and(|active| self.contains(id, active)) {
            self.active = None;
        }
        self.roots.insert(id);
        self.relinked.push(id);
        if was_connected {
            self.set_connected(id, false);
            self.moved.push((id, false));
        }
    }

    /// Puts `child` last in `parent`. A fragment gives up its children instead of itself, as the
    /// DOM's does.
    pub fn append(&mut self, parent: NodeId, child: NodeId) -> bool {
        self.insert_before(parent, child, None)
    }

    /// Whether `child` may go in `parent`: what `appendChild` refuses with a
    /// `HierarchyRequestError`.
    pub fn may_insert(&self, parent: NodeId, child: NodeId) -> bool {
        if !self.exists(parent) || !self.exists(child) || child == parent {
            return false;
        }
        // Only what has children can hold the parent; a fresh leaf, the usual child, cannot.
        if !self.children(child).is_empty() && self.contains(child, parent) {
            return false;
        }
        let parent_kind = &self.get(parent).expect("checked").kind;
        let child_kind = &self.get(child).expect("checked").kind;
        if matches!(
            parent_kind,
            NodeKind::Text(_) | NodeKind::Comment(_) | NodeKind::Doctype(_)
        ) || matches!(child_kind, NodeKind::Document)
        {
            return false;
        }
        if matches!(child_kind, NodeKind::Doctype(_)) && !matches!(parent_kind, NodeKind::Document)
        {
            return false;
        }
        if matches!(parent_kind, NodeKind::Document) {
            return self.may_go_in_document(parent, child);
        }
        true
    }

    /// A document holds one element and one doctype at most, and no text.
    fn may_go_in_document(&self, document: NodeId, child: NodeId) -> bool {
        let others = |what: fn(&Node) -> bool| {
            self.children(document)
                .iter()
                .any(|c| *c != child && self.get(*c).is_some_and(what))
        };
        let is_doctype = |n: &Node| matches!(n.kind, NodeKind::Doctype(_));
        match &self.get(child).expect("checked").kind {
            NodeKind::Text(_) => false,
            NodeKind::Element(_) => !others(Node::is_element),
            NodeKind::Doctype(_) => !others(is_doctype),
            NodeKind::Fragment => {
                let kids = self.children(child);
                let elements = kids
                    .iter()
                    .filter(|c| self.get(**c).is_some_and(Node::is_element))
                    .count();
                !kids.iter().any(|c| self.get(*c).is_some_and(Node::is_text))
                    && elements <= 1
                    && (elements == 0 || !others(Node::is_element))
            }
            _ => true,
        }
    }

    /// Puts `child` in `parent` before `before`, or last. Refuses what would make a loop.
    pub fn insert_before(&mut self, parent: NodeId, child: NodeId, before: Option<NodeId>) -> bool {
        if !self.may_insert(parent, child)
            || before.is_some_and(|id| self.parent(id) != Some(parent))
        {
            return false;
        }
        let nodes = if matches!(self.get(child).map(|n| &n.kind), Some(NodeKind::Fragment)) {
            // A fragment gives up all its children at once, heard as one change of each list.
            self.ranges_emptying(child);
            let moved = match self.node_mut(child) {
                Some(fragment) => std::mem::take(&mut fragment.children),
                None => Vec::new(),
            };
            if moved.is_empty() {
                return true;
            }
            for node in &moved {
                if let Some(node) = self.node_mut(*node) {
                    node.parent = None;
                }
            }
            self.mark(child);
            self.record(Mutation::ChildList {
                target: child,
                added: Vec::new(),
                removed: moved.clone(),
                previous: None,
                next: None,
            });
            moved
        } else {
            // Before itself is before what follows it.
            let before = if before == Some(child) {
                self.sibling(child, 1, false)
            } else {
                before
            };
            self.detach(child);
            return self.place(parent, vec![child], before);
        };
        let before = before.filter(|b| !nodes.contains(b));
        self.place(parent, nodes, before)
    }

    /// Puts `nodes`, in no tree now, in `parent` before `before` (or last), as one change.
    fn place(&mut self, parent: NodeId, nodes: Vec<NodeId>, before: Option<NodeId>) -> bool {
        self.note_slot_input(None);
        let connected = self.is_connected(parent);
        let at = before
            .and_then(|before| self.index_of(parent, before))
            .unwrap_or(self.children(parent).len());
        let Some(node) = self.node_mut(parent) else {
            return false;
        };
        node.children.splice(at..at, nodes.iter().copied());
        self.ranges_inserted(parent, at, nodes.len());
        let (previous, next) = if self.record_mutations {
            let children = self.children(parent);
            (
                at.checked_sub(1).map(|i| children[i]),
                children.get(at + nodes.len()).copied(),
            )
        } else {
            (None, None)
        };
        for child in &nodes {
            let child = *child;
            if let Some(node) = self.node_mut(child) {
                node.parent = Some(parent);
            }
            self.roots.remove(&child);
            self.relinked.push(child);
            self.mark(child);
            if connected {
                self.set_connected(child, true);
                self.moved.push((child, true));
            }
        }
        self.mark_children_from(parent, at);
        self.record(Mutation::ChildList {
            target: parent,
            added: nodes,
            removed: Vec::new(),
            previous,
            next,
        });
        true
    }

    /// Takes every child out of `id`, recording each removal in document order.
    pub fn empty(&mut self, id: NodeId) {
        let children = match self.node_mut(id) {
            Some(node) if !node.children.is_empty() => std::mem::take(&mut node.children),
            _ => return,
        };
        self.note_slot_input(None);
        self.ranges_emptying(id);
        for (at, child) in children.iter().enumerate() {
            self.unlink(*child);
            if self.record_mutations {
                // Like removing the first child repeatedly, without shifting the wide list.
                self.record(Mutation::ChildList {
                    target: id,
                    added: Vec::new(),
                    removed: vec![*child],
                    previous: None,
                    next: children.get(at + 1).copied(),
                });
            }
        }
        self.mark(id);
    }

    /// The text of the node and everything in it, as `textContent` reads it.
    pub fn text_content(&self, id: NodeId) -> String {
        // A comment's is its own data; inside anything else, comments are no text.
        if let Some(NodeKind::Comment(data)) = self.get(id).map(|n| &n.kind) {
            return data.clone();
        }
        let mut out = String::new();
        self.collect_text(id, &mut out);
        out
    }

    fn collect_text(&self, id: NodeId, out: &mut String) {
        let mut stack = vec![id];
        while let Some(at) = stack.pop() {
            let Some(node) = self.get(at) else { continue };
            match &node.kind {
                NodeKind::Text(text) => out.push_str(text),
                NodeKind::Comment(_) | NodeKind::Doctype(_) => {}
                _ => stack.extend(node.children.iter().rev()),
            }
        }
    }

    /// Replaces everything in the node with one run of text, as setting `textContent` does; a
    /// text node's or a comment's own data, for those.
    pub fn set_text(&mut self, id: NodeId, text: &str) {
        let old = match self.get(id).map(|n| &n.kind) {
            Some(NodeKind::Text(own) | NodeKind::Comment(own)) => Some(own.clone()),
            _ => None,
        };
        if let Some(old) = old {
            if old == text {
                return;
            }
            if !self.ranges.quiet && !self.ranges.is_empty() {
                self.ranges_data_replaced(id, 0, utf16_len(&old), utf16_len(text));
            }
            if let Some(Node {
                kind: NodeKind::Text(own) | NodeKind::Comment(own),
                ..
            }) = self.node_mut(id)
            {
                *own = text.to_owned();
            }
            self.mark(id);
            self.record(Mutation::CharacterData { target: id, old });
            return;
        }
        self.empty(id);
        if !text.is_empty() {
            let run = self.create_text(text);
            self.append(id, run);
        }
    }

    /// 解析器追加相邻文本时只扩展尾部，不反复复制已有内容。
    pub(crate) fn append_text(&mut self, id: NodeId, text: &str) {
        let old = self
            .record_mutations
            .then(|| self.get(id).and_then(Node::data).unwrap_or("").to_owned());
        if let Some(Node {
            kind: NodeKind::Text(own),
            ..
        }) = self.node_mut(id)
        {
            own.push_str(text);
            self.mark(id);
            if let Some(old) = old {
                self.record(Mutation::CharacterData { target: id, old });
            }
        }
    }

    /// Every element under `root`, in document order, `root` itself left out.
    pub fn descendants(&self, root: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        let mut stack: Vec<NodeId> = self.children(root).iter().rev().copied().collect();
        while let Some(id) = stack.pop() {
            if self.get(id).is_some_and(Node::is_element) {
                out.push(id);
            }
            stack.extend(self.children(id).iter().rev());
        }
        out
    }

    /// `root` and every node under it, text included, in document order.
    pub fn subtree(&self, root: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        let mut stack = vec![root];
        while let Some(id) = stack.pop() {
            if !self.exists(id) {
                continue;
            }
            out.push(id);
            stack.extend(self.children(id).iter().rev());
        }
        out
    }

    /// What `:scope` is for a query asked of `root`: the element itself, or the document's
    /// root element for a document.
    pub fn scope_of(&self, root: NodeId) -> NodeId {
        match self.get(root).map(|n| &n.kind) {
            Some(NodeKind::Document) => self
                .children(root)
                .iter()
                .copied()
                .find(|c| self.get(*c).is_some_and(Node::is_element))
                .unwrap_or(root),
            _ => root,
        }
    }

    /// The first element under `root` the selector matches; `None` for one that does not parse
    /// as well as for one that matches nothing (see [`crate::css::SelectorList::parse`]).
    pub fn query(&self, root: NodeId, selector: &str) -> Option<NodeId> {
        let selector = crate::css::SelectorList::parse(selector).ok()?;
        let scope = self.scope_of(root);
        selector
            .select(self, self.descendants(root), Some(scope), true)
            .into_iter()
            .next()
    }

    pub fn query_all(&self, root: NodeId, selector: &str) -> Vec<NodeId> {
        let Ok(selector) = crate::css::SelectorList::parse(selector) else {
            return Vec::new();
        };
        let scope = self.scope_of(root);
        selector.select(self, self.descendants(root), Some(scope), false)
    }

    /// A copy of the node — and of everything in it, when `deep`. The copy is in no tree.
    pub fn clone_node(&mut self, id: NodeId, deep: bool) -> Option<NodeId> {
        let copy = self.clone_one(id)?;
        if deep {
            self.clone_descendants(id, copy);
        }
        Some(copy)
    }

    /// Copies what is under `from` to under `to`. A loop, not a recursion: a tree of any depth is
    /// copied.
    fn clone_descendants(&mut self, from: NodeId, to: NodeId) {
        let mut stack = vec![(from, to)];
        while let Some((from, to)) = stack.pop() {
            let copies = self.clone_children(from, to, &mut stack);
            if let Some(node) = self.node_mut(to) {
                node.children = copies;
            }
        }
    }

    /// Copies the children of `from` as the children of `to` (the copies get `to` as their
    /// parent), and queues each pair of original and copy on `stack` to be copied in turn.
    fn clone_children(
        &mut self,
        from: NodeId,
        to: NodeId,
        stack: &mut Vec<(NodeId, NodeId)>,
    ) -> Vec<NodeId> {
        let children = self.children(from).to_vec();
        let mut copies = Vec::with_capacity(children.len());
        for child in children {
            let Some(made) = self.clone_one(child) else {
                continue;
            };
            if let Some(node) = self.node_mut(made) {
                node.parent = Some(to);
            }
            self.roots.remove(&made);
            copies.push(made);
            stack.push((child, made));
        }
        copies
    }

    /// A copy of the node alone, in no tree.
    fn clone_one(&mut self, id: NodeId) -> Option<NodeId> {
        let mut node = self.get(id)?.clone();
        node.children = Vec::new();
        node.parent = None;
        let style = node.tag() == Some("style");
        let copy = self.insert(node);
        if style {
            self.styles.insert(copy);
        }
        // A script that has run has run: so does its copy (HTML's "already started").
        if self.started.contains(&id) {
            self.started.insert(copy);
        }
        Some(copy)
    }

    /// Whether the node is drawn: in the document, and neither it nor anything it is in hidden
    /// by its own inline style or the `hidden` attribute. Taken along the flat tree, so a
    /// slotted node is hidden when what it is slotted into is.
    pub fn is_shown(&self, id: NodeId) -> bool {
        let mut at = Some(id);
        while let Some(node) = at {
            if self.get(node).is_some_and(|n| {
                n.style_value("display") == Some("none") || n.attr("hidden").is_some()
            }) {
                return false;
            }
            at = self.flat_parent(node);
            // A host's child that no slot takes is not drawn.
            if at.is_none() && self.parent(node).is_some() {
                return false;
            }
        }
        self.is_connected(id)
    }

    /// How many nodes are alive.
    pub fn len(&self) -> usize {
        self.live
    }

    pub fn is_empty(&self) -> bool {
        self.live == 0
    }
}

fn percent_decode_fragment(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            )
        {
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tree_is_built_moved_and_read() {
        let mut dom = Dom::new();
        let div = dom.create_element("DIV");
        let span = dom.create_element("span");
        dom.append(dom.body, div);
        dom.append(div, span);
        dom.set_text(span, "hi");
        assert_eq!(dom.text_content(dom.body), "hi");
        assert!(dom.is_connected(span));
        // No loops.
        assert!(!dom.append(span, div));
        dom.detach(div);
        assert!(!dom.is_connected(span));
        let fragment = dom.create_fragment();
        let a = dom.create_text("a");
        let b = dom.create_text("b");
        dom.append(fragment, a);
        dom.append(fragment, b);
        dom.append(dom.body, fragment);
        assert_eq!(dom.text_content(dom.body), "ab");
        assert!(dom.children(fragment).is_empty());
    }

    #[test]
    fn classes_attributes_and_fields() {
        let mut dom = Dom::new();
        let input = dom.create_element("input");
        dom.set_attr(input, "class", "a  b");
        dom.add_class(input, "c");
        dom.remove_class(input, "a");
        assert_eq!(dom.get_attr(input, "class").as_deref(), Some("b c"));
        dom.set_value(input, "typed");
        assert_eq!(dom.value(input), "typed");
        dom.set_attr(input, "style", "display: none; color: red !important");
        assert_eq!(dom.get(input).unwrap().style_value("color"), Some("red"));
        assert_eq!(
            dom.get_attr(input, "style").as_deref(),
            Some("display: none; color: red !important;")
        );
        assert_eq!(css_name("backgroundColor"), "background-color");
        assert_eq!(css_name("webkitTransform"), "-webkit-transform");
        assert_eq!(camel_name("-webkit-transform"), "webkitTransform");
    }

    #[test]
    fn mutations_are_recorded_while_asked_for() {
        let mut dom = Dom::new();
        let div = dom.create_element("div");
        dom.append(dom.body, div);
        assert!(!dom.has_mutations());
        dom.record_mutations = true;
        dom.set_attr(div, "id", "x");
        let text = dom.create_text("t");
        dom.append(div, text);
        dom.set_text(text, "u");
        let found = dom.take_mutations();
        assert_eq!(found.len(), 3);
        assert!(matches!(&found[0], Mutation::Attributes { name, old: None, .. } if name == "id"));
        assert!(matches!(&found[1], Mutation::ChildList { added, .. } if added == &vec![text]));
        assert!(matches!(&found[2], Mutation::CharacterData { old, .. } if old == "t"));
    }
}

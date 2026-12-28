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

pub(crate) mod atoms;
mod attr_ids;
mod attrs;
mod copies;
mod direction;
mod edit;
mod fields;
#[cfg(feature = "renderer-process")]
pub(crate) mod host;
mod id_index;
mod ids;
mod iframe;
mod iterators;
pub(crate) mod marks;
mod mutation;
mod named_values;
mod names;
mod node;
mod popover;
mod query;
mod ranges;
mod reclaim;
mod shadow;
mod text;
mod xml;

pub(crate) use attrs::class_words;
pub use direction::TextDirection;
pub(crate) use edit::Edit;
pub(crate) use ids::INDEX_MASK;
pub(crate) use ids::pseudo_place;
pub use ids::{DEFAULT_MAX_NODES, is_pseudo_node, pseudo_node};
use ids::{MAX_GENERATION, Slot, SlotTable, join, split};
use iframe::Iframes;
pub use iterators::IteratorPoint;
use iterators::Iterators;
pub(crate) use mutation::AttrChange;
pub use mutation::Mutation;
pub use names::{camel_name, css_name, parse_style};
pub use node::{ControlState, ElementData, Instruction, Namespace, Node, NodeId, NodeKind};
pub use popover::PopoverState;
pub(crate) use query::{parse_selector_cached, release_selector_cache};
pub(crate) use ranges::{Contents, Ranges, utf16_len};
pub use ranges::{Direction, RangeData, RangeError};
use shadow::Shadows;
pub(crate) use shadow::is_custom_element_name;
pub use shadow::{Shadow, ShadowMode, SlotAssignment};

/// 快照共享节点，但分叉后可以有相同版本和不同内容。仅在缓存需要时分配身份。
#[derive(Debug, Default)]
struct StyleIdentity(std::sync::OnceLock<Arc<()>>);

impl Clone for StyleIdentity {
    fn clone(&self) -> Self {
        Self::default()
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
    slots: SlotTable,
    free: Vec<u32>,
    live: usize,
    pub document: NodeId,
    /// The `<script>`s that have run or never will: see `marks.rs`.
    started: HashSet<NodeId>,
    /// The `<link>`s the page's own parser made.
    parser_made: HashSet<NodeId>,
    /// Each element's cryptographic nonce, HTML's `[[CryptographicNonce]]`, for those whose
    /// `nonce` was ever set: what `nonce` reads, which setting it changes without the attribute.
    nonces: HashMap<NodeId, String>,
    /// Each doctype's public and system identifiers, for those that have any.
    doctype_ids: HashMap<NodeId, (String, String)>,
    /// The documents in quirks mode, as their doctype or the want of one put them.
    quirky: HashSet<NodeId>,
    /// The documents that are no HTML documents, and what each is: see `xml.rs`.
    xml_documents: HashMap<NodeId, xml::XmlDocument>,
    /// The elements with a prefix, or a namespace beyond the four the DOM knows.
    xml_names: HashMap<NodeId, xml::XmlName>,
    /// Namespaced element attributes (`(namespace_uri, local_name, value)`), populated only when
    /// `setAttributeNS` is given a non-empty namespace URI.
    ns_attrs: HashMap<NodeId, Vec<(String, String, String)>>,
    /// The form the parser gave each control it made while a form was open, by the control:
    /// HTML's "parser inserted flag", which keeps a control in `<table><form><tr><td><input>`
    /// the form's though the form is not around it. It lasts until the two are no longer in
    /// one tree, or the control's `form` attribute changes.
    form_links: HashMap<NodeId, NodeId>,
    /// 窗口文档的根元素，也可以是顶层 XML 元素。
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
    style_identity: StyleIdentity,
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
    /// 仅在有模板内容或收养样式表时记录跨文档迁移，供绑定层执行收养步骤。
    pub(crate) adoptions: Option<Vec<(NodeId, NodeId)>>,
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
    /// The encodings the documents were read in: see [`Dom::document_encoding`].
    pub(crate) encodings: crate::charset::DocumentEncodings,
    /// How many elements have each `id` and `name`: see [`Dom::may_be_named`].
    named_values: named_values::NamedValues,
    /// Arena-wide `id` attribute index for O(1) `getElementById` and `#id` selectors.
    id_index: id_index::IdIndex,
    /// Trees in no tree: candidates for reclaiming.
    roots: HashSet<NodeId>,
    /// Nodes the host itself holds — the document, the places it puts things — never reclaimed.
    pinned: HashSet<NodeId>,
    /// Nodes whose subtrees are drawn as views of their own; see [`Dom::partition_of`].
    partitions: HashSet<NodeId>,
    /// The live ranges and the selection: see `ranges.rs`.
    pub(crate) ranges: Ranges,
    /// The live `NodeIterator`s: see `iterators.rs`.
    iterators: Iterators,
    /// `document.designMode = "on"`: the whole document is editable.
    pub design_mode: bool,
    /// Every `<style>` element made: the ones in the document are stylesheets.
    styles: HashSet<NodeId>,
    /// The shadow roots and what is assigned to their slots.
    shadows: Shadows,
    /// Hosted `about:blank` subdocuments of connected `<iframe>` elements.
    iframes: Iframes,
    /// The node document of each root of a tree that is no document's, when it is not the
    /// window's: the document that made it, or the one whose tree it was taken out of.
    owners: HashMap<NodeId, NodeId>,
    /// Whether something that decides a slot's assignment changed since it was last asked.
    slot_dirty: bool,
    /// Moves when what a `<style>` holds, or which are in the document, may have changed.
    styles_revision: u64,
    /// Where the last child looked up was among its parent's children: walking siblings one
    /// by one finds each next to the last, not by a search. Only a hint, always checked.
    sibling_hint: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// The option a `<select>` was last found to have chosen, for as long as nothing changes.
    pub(crate) chosen_hint: crate::controls::list_box::ChosenHint,
    /// 宿主建议的节点上限；创建前可通过 [`Dom::is_full`] 检查。
    pub max_nodes: usize,
    /// The files each `type=file` input holds (P32).
    pub(crate) files: HashMap<NodeId, Vec<std::path::PathBuf>>,
    /// The message `setCustomValidity()` gave each control that has one.
    pub(crate) custom_validity: HashMap<NodeId, String>,
    /// Whether any node has ever received raw inline declarations via HTML `style="..."` attribute
    /// (which may contain unexpanded shorthands that need lazy expansion on CSSOM longhand access).
    raw_inline_style: bool,
    /// Decoded URL fragment (`#id`) used to evaluate `:target`.
    target_fragment: Option<String>,
    /// Elements currently in the HTML Top Layer (e.g. `<dialog>` opened via `showModal()`).
    top_layer: Vec<NodeId>,
    /// Open HTML popovers and their invoker relationships.
    pub(crate) popovers: popover::Popovers,
    /// The element currently in fullscreen mode (`:fullscreen`), if any.
    fullscreen: Option<NodeId>,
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
    fn empty_arena() -> Self {
        Self {
            slots: SlotTable::new(),
            free: Vec::new(),
            live: 0,
            document: 0,
            started: HashSet::new(),
            parser_made: HashSet::new(),
            nonces: HashMap::new(),
            doctype_ids: HashMap::new(),
            quirky: HashSet::new(),
            xml_documents: HashMap::new(),
            xml_names: HashMap::new(),
            ns_attrs: HashMap::new(),
            form_links: HashMap::new(),
            html: 0,
            head: 0,
            body: 0,
            focused: None,
            focus_visible: false,
            last_input: LastInput::default(),
            hovered: Vec::new(),
            active: None,
            revision: 0,
            style_identity: StyleIdentity::default(),
            changed: Vec::new(),
            changed_set: HashSet::new(),
            touched: HashMap::new(),
            child_from: HashMap::new(),
            media_changed: HashSet::new(),
            moved: Vec::new(),
            attr_log: Vec::new(),
            watch_attrs: false,
            attr_ids: attr_ids::AttrIds::default(),
            encodings: Default::default(),
            named_values: named_values::NamedValues::default(),
            id_index: id_index::IdIndex::default(),
            relinked: Vec::new(),
            adoptions: None,
            mutations: Vec::new(),
            record_mutations: false,
            roots: HashSet::new(),
            pinned: HashSet::new(),
            partitions: HashSet::new(),
            ranges: Ranges::default(),
            iterators: Iterators::default(),
            design_mode: false,
            styles: HashSet::new(),
            shadows: Shadows::default(),
            iframes: Iframes::default(),
            owners: HashMap::new(),
            slot_dirty: false,
            styles_revision: 0,
            sibling_hint: Default::default(),
            chosen_hint: Default::default(),
            max_nodes: DEFAULT_MAX_NODES,
            files: HashMap::new(),
            custom_validity: HashMap::new(),
            raw_inline_style: false,
            target_fragment: None,
            top_layer: Vec::new(),
            popovers: popover::Popovers::default(),
            fullscreen: None,
        }
    }

    pub fn new() -> Self {
        let mut dom = Self::empty_arena();
        let document = dom.create_document();
        if let Some(slot) = dom.slots.get_mut(split(document).0) {
            slot.connected = true;
        }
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

    pub(crate) fn fill_html_document(&mut self, document: NodeId) -> (NodeId, NodeId, NodeId) {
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
        self.named_values.add_node(&node);
        self.revision = self.revision.wrapping_add(1);
        let (index, id) = match self.free.pop() {
            Some(index) => {
                let idx = index as usize;
                let slot = self.slots.get_mut(idx).expect("free slot index in bounds");
                slot.node = Some(Arc::new(node));
                slot.connected = false;
                (idx, join(idx, slot.generation))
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
                (index, join(index, 0))
            }
        };
        if let Some(inserted) = self.slots.get(index).and_then(|s| s.node.as_deref()) {
            self.id_index.add_node(id, inserted);
        }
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
        self.element_by_id(self.document, frag)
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

    /// The connected element currently in fullscreen mode, if any.
    pub fn fullscreen(&self) -> Option<NodeId> {
        self.fullscreen.filter(|&id| self.is_connected(id))
    }

    /// Whether `id` is currently the document's fullscreen element (`:fullscreen`).
    pub fn is_fullscreen(&self, id: NodeId) -> bool {
        self.fullscreen == Some(id) && self.is_connected(id)
    }

    /// Sets or clears the document's fullscreen element, keeping the Top Layer in sync and
    /// marking affected nodes dirty for restyling. Returns the previous fullscreen element.
    pub fn set_fullscreen(&mut self, next: Option<NodeId>) -> Option<NodeId> {
        let next = next.filter(|&id| self.is_connected(id));
        let prev = self.fullscreen;
        if prev == next {
            return prev;
        }
        self.fullscreen = next;
        if let Some(old) = prev {
            self.remove_top_layer(old);
            self.mark(old);
        }
        if let Some(id) = next {
            self.push_top_layer(id);
            self.mark(id);
        }
        prev
    }

    /// 只通过 Arc::ptr_eq 判断样式缓存是否仍属于同一份 DOM。
    pub(crate) fn style_identity(&self) -> &Arc<()> {
        self.style_identity.0.get_or_init(Default::default)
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
                self.mark_pictures_after(id);
            }
            _ => {}
        }
    }

    /// Marks the `<img>`s that may show a picture of the `<source>` `id`, which they take their
    /// `width` and `height` from too (HTML §4.8.4.3.5).
    fn mark_pictures_after(&mut self, id: NodeId) {
        let Some(parent) = self.parent(id) else {
            return;
        };
        if self.get(parent).and_then(|n| n.tag()) != Some("picture") {
            return;
        }
        let images: Vec<NodeId> = (self.children(parent).iter().copied())
            .filter(|&child| self.get(child).and_then(|n| n.tag()) == Some("img"))
            .collect();
        for image in images {
            self.mark(image);
        }
    }

    pub(crate) fn take_media_changes(&mut self) -> Vec<NodeId> {
        let mut nodes: Vec<_> = self.media_changed.drain().collect();
        nodes.sort_unstable();
        nodes
    }

    pub(crate) fn has_media_changes(&self) -> bool {
        !self.media_changed.is_empty()
    }

    /// What changed since the last time this was asked, and forgets it.
    pub fn take_changes(&mut self) -> Changes {
        if self.changed_set.capacity() > 256 {
            self.changed_set = HashSet::new();
        } else {
            self.changed_set.clear();
        }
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

    /// Whether any node in this DOM received raw HTML `style="..."` declarations that might hold
    /// unexpanded CSS shorthands.
    #[inline]
    pub(crate) fn has_raw_inline_style(&self) -> bool {
        self.raw_inline_style
    }

    #[inline]
    pub(crate) fn mark_raw_inline_style(&mut self) {
        self.raw_inline_style = true;
    }

    /// Subtrees that joined (`true`) or left (`false`) the document since this was last asked.
    pub fn take_moved(&mut self) -> Vec<(NodeId, bool)> {
        std::mem::take(&mut self.moved)
    }

    pub(crate) fn has_moved(&self) -> bool {
        !self.moved.is_empty()
    }

    /// The attribute changes since this was last asked, while [`Dom::watch_attrs`] is on.
    pub(crate) fn take_attr_changes(&mut self) -> Vec<AttrChange> {
        std::mem::take(&mut self.attr_log)
    }

    pub(crate) fn has_attr_changes(&self) -> bool {
        !self.attr_log.is_empty()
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
        self.create_element_exact(&tag.to_ascii_lowercase(), namespace)
    }

    /// Fast parser constructor installing a shared `ElementData` and optional initial
    /// `ControlState` directly, bypassing per-attribute COW and mutation bookkeeping.
    pub(crate) fn create_element_parsed(
        &mut self,
        tag: &str,
        namespace: Namespace,
        element: Option<Arc<ElementData>>,
        control: Option<Box<ControlState>>,
        slot_attr: bool,
    ) -> NodeId {
        let style = tag == "style";
        let interned = atoms::intern_tag(tag);
        let has_style = element.as_ref().is_some_and(|e| !e.style.is_empty());
        let node = Node::with_parts(NodeKind::Element(interned), namespace, element, control);
        let id = self.insert(node);
        if style {
            self.styles.insert(id);
        }
        if has_style {
            self.raw_inline_style = true;
        }
        if slot_attr {
            self.note_slot_input(Some("slot"));
        }
        id
    }

    pub(crate) fn create_text_arc(&mut self, text: Arc<str>) -> NodeId {
        self.insert(Node::new(NodeKind::Text(text)))
    }

    pub(crate) fn shrink_children(&mut self, id: NodeId) {
        if let Some(node) = self.node_mut(id) {
            node.children_mut().shrink_to_fit();
        }
    }

    pub(crate) fn shrink_after_parse(&mut self) {
        self.slots.shrink_to_fit();
    }

    /// The `<style>` elements in the document `root` is, with the stylesheet each holds, in
    /// document order.
    pub fn style_sheets(&self) -> Vec<(NodeId, String)> {
        let mut out: Vec<(NodeId, String)> = self
            .styles
            .iter()
            .copied()
            .filter(|id| self.exists(*id) && self.is_connected(*id))
            .map(|id| (id, self.child_text(id)))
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
        self.insert(Node::new(NodeKind::Comment(Arc::from(data))))
    }

    pub fn create_text(&mut self, text: &str) -> NodeId {
        self.insert(Node::new(NodeKind::Text(Arc::from(text))))
    }

    pub fn create_fragment(&mut self) -> NodeId {
        self.insert(Node::new(NodeKind::Fragment))
    }

    pub fn create_doctype(&mut self, name: &str) -> NodeId {
        self.insert(Node::new(NodeKind::Doctype(name.into())))
    }

    /// Gives the doctype its public and system identifiers.
    pub fn set_doctype_ids(&mut self, id: NodeId, public: &str, system: &str) {
        if public.is_empty() && system.is_empty() {
            self.doctype_ids.remove(&id);
        } else {
            self.doctype_ids
                .insert(id, (public.to_owned(), system.to_owned()));
        }
    }

    /// Makes `form` the form owner of `control`, which the parser just made while `form` was its
    /// form element pointer.
    pub(crate) fn link_form(&mut self, control: NodeId, form: NodeId) {
        self.form_links.insert(control, form);
    }

    /// The form the parser gave `control`, while that still holds.
    pub(crate) fn linked_form(&self, control: NodeId) -> Option<NodeId> {
        self.form_links
            .get(&control)
            .copied()
            .filter(|form| self.exists(*form))
    }

    /// Forgets the parser's form for `control`: its `form` attribute changed.
    pub(crate) fn unlink_form(&mut self, control: NodeId) {
        self.form_links.remove(&control);
    }

    /// Puts `document` in quirks mode, or out of it (HTML §13.2.6.4.1).
    pub(crate) fn set_quirks_mode(&mut self, document: NodeId, on: bool) {
        if on {
            self.quirky.insert(document);
        } else {
            self.quirky.remove(&document);
        }
    }

    /// Whether `document` is in quirks mode.
    pub fn is_in_quirks_mode(&self, document: NodeId) -> bool {
        self.quirky.contains(&document)
    }

    /// The doctype's public and system identifiers, `""` for those it has not.
    pub fn doctype_ids(&self, id: NodeId) -> (&str, &str) {
        self.doctype_ids
            .get(&id)
            .map_or(("", ""), |(public, system)| {
                (public.as_str(), system.as_str())
            })
    }

    pub fn create_processing_instruction(&mut self, target: &str, data: &str) -> NodeId {
        self.insert(Node::new(NodeKind::ProcessingInstruction(Box::new(
            node::Instruction {
                target: target.into(),
                data: Arc::from(data),
            },
        ))))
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
        self.get(id).map_or(&[], Node::children)
    }

    pub(crate) fn document_element(&self, document: NodeId) -> Option<NodeId> {
        self.children(document)
            .iter()
            .copied()
            .find(|&child| self.get(child).is_some_and(Node::is_element))
    }

    pub fn parent(&self, id: NodeId) -> Option<NodeId> {
        self.get(id).and_then(Node::parent)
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
                self.mark_subject(*id);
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
            .is_some_and(|focused| self.focus_within_chain(focused).any(|node| node == id))
    }

    /// `:focus-within` 沿扁平树传播，到最内层顶层元素或文档根为止。
    pub(crate) fn focus_within_chain(&self, focused: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        std::iter::successors(Some(focused), |node| {
            let document_root = self
                .parent(*node)
                .and_then(|parent| self.get(parent))
                .is_some_and(|parent| matches!(parent.kind, NodeKind::Document));
            if document_root || self.is_in_top_layer(*node) {
                return None;
            }
            self.focus_flat_parent(*node)
        })
    }

    pub(crate) fn mark_focus_subjects(&mut self, focused: NodeId) {
        if self.exists(focused) {
            let hosts: Vec<_> = self.host_chain(focused).collect();
            self.mark(focused);
            for host in hosts {
                self.mark(host);
            }
        }
    }

    fn clear_focus_for_removal(&mut self, subtree: NodeId) {
        let Some(focused) = self.focused else {
            return;
        };
        if !self.shadow_including_contains(subtree, focused) {
            return;
        }
        self.mark_focus_subjects(focused);
        self.focused = None;
        self.focus_visible = false;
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
                stack.extend(node.children().iter().copied());
                stack.extend(self.shadows.root_of_host(at));
                if connected {
                    stack.extend(self.iframes.doc_of_host(at));
                } else if let Some(doc) = self.iframes.forget(at) {
                    self.iframes.discarded.push((at, doc));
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
        self.iterators_removing(id);
        if let Some(node) = self.node_mut(parent) {
            node.children_mut().remove(at);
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
        if !self.ranges_unaffected(&selected, &parents) || self.iterators_live() {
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
                node.children_mut().retain(|id| !selected.contains(&id));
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
        self.clear_focus_for_removal(id);
        // Taken out, it keeps the document it was in.
        let owner = self.node_document(id);
        if let Some(node) = self.node_mut(id) {
            node.set_parent(None);
        }
        self.set_owner(id, owner);
        // A control the parser gave a form loses it once the two are in different trees.
        if !self.form_links.is_empty() {
            let apart: Vec<NodeId> = self
                .form_links
                .iter()
                .filter(|(control, form)| self.root_of(**control) != self.root_of(**form))
                .map(|(control, _)| *control)
                .collect();
            for control in apart {
                self.form_links.remove(&control);
            }
        }
        if self.active.is_some_and(|active| self.contains(id, active)) {
            self.active = None;
        }
        if let Some(fs) = self.fullscreen
            && self.contains(id, fs)
        {
            self.fullscreen = None;
            self.remove_top_layer(fs);
        }
        self.clean_popovers_on_unlink(id);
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
            NodeKind::Text(_)
                | NodeKind::Comment(_)
                | NodeKind::ProcessingInstruction(_)
                | NodeKind::Doctype(_)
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
        if self.adoptions.is_some() {
            self.note_adoption(child, parent);
        }
        let nodes = if matches!(self.get(child).map(|n| &n.kind), Some(NodeKind::Fragment)) {
            // A fragment gives up all its children at once, heard as one change of each list.
            self.ranges_emptying(child);
            for node in self.children(child).to_vec() {
                self.iterators_removing(node);
            }
            let moved = match self.node_mut(child) {
                Some(fragment) => fragment.children_mut().take_vec(),
                None => Vec::new(),
            };
            if moved.is_empty() {
                return true;
            }
            for node in &moved {
                if let Some(node) = self.node_mut(*node) {
                    node.set_parent(None);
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
        node.children_mut().insert_slice(at, &nodes);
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
                node.set_parent(Some(parent));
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
        self.options_inserted(&nodes);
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
        if self.iterators_live() {
            // Each child leaves in turn, so each iterator moves as it would for one at a time.
            while let Some(&first) = self.children(id).first() {
                self.detach(first);
            }
            return;
        }
        let children = match self.node_mut(id) {
            Some(node) if !node.children().is_empty() => node.children_mut().take_vec(),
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
        self.query_checked(root, selector).ok().flatten()
    }

    pub fn query_all(&self, root: NodeId, selector: &str) -> Vec<NodeId> {
        self.query_all_checked(root, selector).unwrap_or_default()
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

pub(crate) fn percent_decode_fragment(text: &str) -> String {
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
mod tests;

//! The boxes of the pseudo-elements, kept beside the styles of the nodes they belong to: a
//! generated box (`::before`, `::after`) with what its `content` says, the style of a part
//! that is no box (`::selection`, a scrollbar's thumb).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::cascade::Style;
use super::counters::{Counters, walk};
use super::pseudo::{ContentItem, Piece, PseudoBox, PseudoElement, content_pieces, marker_pieces};
use super::style_table::StyleTable;
use crate::dom::{Dom, NodeId};

type Key = (NodeId, PseudoElement);

/// Every pseudo-element box of a document, by the node it belongs to and the part it is.
#[derive(Clone, Default)]
pub(super) struct Boxes {
    /// Shared, so that a snapshot takes it by cloning a pointer.
    boxes: Arc<HashMap<Key, PseudoBox>>,
    /// The `content` of the boxes that read a counter, as it was written: counters are counted
    /// over the whole document, so it is read again whenever the styles are brought up to date.
    counted: HashMap<Key, Vec<Piece>>,
    /// The nodes with a box that is not what it was since this was last asked.
    changed: Vec<NodeId>,
    /// Something the counters are counted from changed since they were last counted: the tree,
    /// the `start`, `reversed` or `value` of a list or an item, a style's `display` or counter
    /// properties, a box. A refresh that changed none of them (a hover, a keystroke) does not
    /// walk the document again.
    dirty: bool,
    /// What the list elements and items said in `start`, `reversed` and `value` when the counters
    /// were last counted, by node.
    attributes: HashMap<NodeId, [Option<String>; 3]>,
}

/// Whether `a` and `b` count differently: the properties the counters are counted from.
fn counts_differently(a: &Style, b: &Style) -> bool {
    [
        "display",
        "counter-reset",
        "counter-increment",
        "counter-set",
    ]
    .into_iter()
    .any(|property| a.get(property) != b.get(property))
}

impl Boxes {
    pub(super) fn all(&self) -> &Arc<HashMap<Key, PseudoBox>> {
        &self.boxes
    }

    /// Forgets every box, as when the stylesheets change and all is worked out again.
    pub(super) fn clear(&mut self) {
        self.boxes = Arc::default();
        self.counted.clear();
        self.attributes.clear();
        self.dirty = true;
    }

    /// Notes that the counters must be counted again.
    pub(super) fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Notes the element `id`, whose style was `old` and is `style`: the counters are to be
    /// counted again if it is new or counts differently now, or its list attributes changed.
    pub(super) fn note_node(&mut self, dom: &Dom, id: NodeId, old: Option<&Style>, style: &Style) {
        if !dom.get(id).is_some_and(|node| node.is_element()) {
            return;
        }
        if old.is_none_or(|old| counts_differently(old, style)) {
            self.dirty = true;
        }
        self.note_attributes(dom, id);
    }

    /// Looks at what the list element or item `id` says in `start`, `reversed` and `value`, and
    /// notes the counters are to be counted again if it is not what it said before.
    pub(super) fn note_attributes(&mut self, dom: &Dom, id: NodeId) {
        if !matches!(
            dom.get(id).and_then(|node| node.tag()),
            Some("ol" | "ul" | "menu" | "li")
        ) {
            return;
        }
        let now = ["start", "reversed", "value"].map(|name| dom.get_attr(id, name));
        if self.attributes.get(&id) != Some(&now) {
            self.attributes.insert(id, now);
            self.dirty = true;
        }
    }

    /// Forgets the boxes of nodes that are gone.
    pub(super) fn forget(&mut self, ids: &[NodeId]) {
        let gone: HashSet<NodeId> = ids.iter().copied().collect();
        if self.boxes.keys().any(|(id, _)| gone.contains(id)) {
            Arc::make_mut(&mut self.boxes).retain(|(id, _), _| !gone.contains(id));
        }
        self.counted.retain(|(id, _), _| !gone.contains(id));
        self.attributes.retain(|id, _| !gone.contains(id));
        self.dirty |= !ids.is_empty();
    }

    /// The nodes whose boxes changed since this was last asked, for the drawer to be told they
    /// look different.
    pub(super) fn take_changed(&mut self) -> Vec<NodeId> {
        std::mem::take(&mut self.changed)
    }

    /// 内容、属性与计数器均未变。先核对每个伪元素的覆盖关系，
    /// 确保任意一个不能安全复用时仍可完整级联原来的宿主。
    pub(super) fn inherit_variables(
        &mut self,
        id: NodeId,
        parts: &[PseudoElement],
        previous: &Style,
        host: &Style,
        names: &crate::fxhash::FxHashSet<String>,
    ) -> bool {
        let mut updates = Vec::with_capacity(parts.len());
        for &part in parts {
            let Some(pseudo) = self.boxes.get(&(id, part)) else {
                return false;
            };
            let Some(style) = pseudo.style.rebase_customs(previous, host, names) else {
                return false;
            };
            updates.push((part, Arc::new(style)));
        }
        let boxes = Arc::make_mut(&mut self.boxes);
        for (part, style) in updates {
            if let Some(pseudo) = boxes.get_mut(&(id, part)) {
                pseudo.style = style;
            }
        }
        self.changed.push(id);
        true
    }

    /// Notes what the rules written for `part` of `id` come to, `style`: the box it makes, if
    /// it makes one. A generated box only exists with a `content` that draws something.
    pub(super) fn set(
        &mut self,
        dom: &Dom,
        id: NodeId,
        part: PseudoElement,
        style: Option<Arc<Style>>,
    ) {
        let key = (id, part);
        let Some(style) = style else {
            if !self.counted.is_empty() {
                self.counted.remove(&key);
            }
            if self.boxes.contains_key(&key) {
                Arc::make_mut(&mut self.boxes).remove(&key);
                self.changed.push(id);
                self.dirty = true;
            }
            return;
        };
        let generated = matches!(part, PseudoElement::Before | PseudoElement::After);
        if !generated && part != PseudoElement::Marker && style.get("content").is_none() {
            if self
                .boxes
                .get(&key)
                .is_some_and(|old| old.content.is_empty() && Arc::ptr_eq(&old.style, &style))
            {
                return;
            }
            if !self.counted.is_empty() {
                self.counted.remove(&key);
            }
            self.put(
                key,
                PseudoBox {
                    style,
                    content: Vec::new(),
                },
            );
            return;
        }
        let pieces = if part == PseudoElement::Marker {
            marker_pieces(&style)
        } else {
            style
                .get("content")
                .map_or_else(Vec::new, |content| content_pieces(content))
        };
        if generated && pieces.is_empty() {
            if !self.counted.is_empty() {
                self.counted.remove(&key);
            }
            if self.boxes.contains_key(&key) {
                Arc::make_mut(&mut self.boxes).remove(&key);
                self.changed.push(id);
                self.dirty = true;
            }
            return;
        }
        let counting = pieces
            .iter()
            .any(|piece| matches!(piece, Piece::Counter { .. }));
        // A box that only reads counters, worked out from the same pieces, shows what it showed
        // until the walk that counts them again says otherwise: an item restyled has no new
        // number to show, only its style, which a drawer hears of if it is not the same.
        if counting
            && pieces.iter().all(|piece| !matches!(piece, Piece::Attr(_)))
            && self.counted.get(&key) == Some(&pieces)
            && let Some((same, content)) = self
                .boxes
                .get(&key)
                .map(|found| (found.style == style, found.content.clone()))
        {
            if !same {
                self.put(key, PseudoBox { style, content });
            }
            return;
        }
        let content = items(dom, id, &pieces, None);
        if counting {
            self.counted.insert(key, pieces);
            // Its numbers are not known until the counters are counted.
            self.dirty = true;
        } else {
            self.counted.remove(&key);
        }
        self.put(key, PseudoBox { style, content });
    }

    /// Reads the counters again into every box that reads one. The counters stand where the
    /// walk of the document stands, so this is a walk of the whole document.
    pub(super) fn count(&mut self, dom: &Dom, styles: &StyleTable) {
        if self.counted.is_empty() || !self.dirty {
            self.dirty = false;
            return;
        }
        // A box the walk does not reach (its element is inside one that is not rendered) has no
        // counters to read, which is what it shows when it is made.
        let mut counted: HashMap<Key, Vec<ContentItem>> = self
            .counted
            .iter()
            .map(|(key, pieces)| (*key, items(dom, key.0, pieces, None)))
            .collect();
        walk(dom, styles, |id, part, level, counters| {
            let key = (id, part);
            if let Some(found) = self.boxes.get(&key) {
                counters.apply(&found.style, level);
                if let Some(pieces) = self.counted.get(&key) {
                    counted.insert(key, items(dom, id, pieces, Some(&*counters)));
                }
            }
        });
        for (key, content) in counted {
            if let Some(found) = self.boxes.get(&key)
                && found.content != content
            {
                let style = found.style.clone();
                self.put(key, PseudoBox { style, content });
            }
        }
        self.dirty = false;
    }

    fn put(&mut self, key: Key, made: PseudoBox) {
        let old = self.boxes.get(&key);
        let same = old.is_some_and(|old| {
            old.content == made.content
                && (Arc::ptr_eq(&old.style, &made.style) || old.style == made.style)
        });
        if !same {
            if old.is_none_or(|old| counts_differently(&old.style, &made.style)) {
                self.dirty = true;
            }
            Arc::make_mut(&mut self.boxes).insert(key, made);
            self.changed.push(key.0);
        }
    }
}

/// The items `pieces` generate for `id`: `attr()` reads the element, and a counter its value
/// where the walk stands, or nothing when it is not known yet.
fn items(dom: &Dom, id: NodeId, pieces: &[Piece], counters: Option<&Counters>) -> Vec<ContentItem> {
    pieces
        .iter()
        .map(|piece| match piece {
            Piece::Text(text) => ContentItem::Text(text.clone()),
            Piece::Image(url) => ContentItem::Image(url.clone()),
            Piece::OpenQuote => ContentItem::OpenQuote,
            Piece::CloseQuote => ContentItem::CloseQuote,
            Piece::Attr(name) => ContentItem::Text(dom.get_attr(id, name).unwrap_or_default()),
            Piece::Counter {
                name,
                separator,
                style,
            } => ContentItem::Text(counters.map_or_else(String::new, |counters| {
                counters.text(name, separator.as_deref(), style)
            })),
        })
        .collect()
}

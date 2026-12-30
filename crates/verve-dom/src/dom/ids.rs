//! The arena's places and the ids that name them: a node's id is its place and the
//! generation of that place, and the id of a generated box (`::before`, `::after`) is its
//! element's place with a generation no node has.

use std::sync::Arc;

use super::{Dom, Node, NodeId};

/// One place in the arena: the node living there, and how many nodes have lived there before
/// it — so an id kept past its node's life names nothing rather than its successor.
///
/// The node is held by an `Arc`: a copy of the arena — the snapshot a drawer reads, on another
/// thread — shares every node with it, and a node changed afterwards is copied then.
///
/// A place whose generation has run out is retired, never reused: no id is ever given twice.
#[derive(Clone, Debug, Default)]
pub(super) struct Slot {
    pub(super) generation: u32,
    /// The node is in the window's document — kept here so asking is not a walk to the root.
    pub(super) connected: bool,
    pub(super) node: Option<Arc<Node>>,
}

const INDEX_BITS: u32 = 24;
pub(crate) const INDEX_MASK: u32 = (1 << INDEX_BITS) - 1;

const SLOT_CHUNK_SHIFT: usize = 8;
const SLOT_CHUNK_SIZE: usize = 1 << SLOT_CHUNK_SHIFT;
const SLOT_CHUNK_MASK: usize = SLOT_CHUNK_SIZE - 1;

/// Persistent chunked copy-on-write table of arena [`Slot`]s (256 slots per chunk).
///
/// Cloning the arena for a [`crate::Snapshot`] clones only one `Arc` per 256 nodes instead of
/// copying the entire slot vector and incrementing every node's reference count.
#[derive(Clone, Debug, Default)]
pub(super) struct SlotTable {
    chunks: Vec<Arc<Vec<Slot>>>,
    len: usize,
}

impl SlotTable {
    pub(super) fn new() -> Self {
        Self::default()
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub(super) fn get(&self, index: usize) -> Option<&Slot> {
        let chunk = self.chunks.get(index >> SLOT_CHUNK_SHIFT)?;
        chunk.get(index & SLOT_CHUNK_MASK)
    }

    #[inline]
    pub(super) fn get_mut(&mut self, index: usize) -> Option<&mut Slot> {
        let chunk = self.chunks.get_mut(index >> SLOT_CHUNK_SHIFT)?;
        Arc::make_mut(chunk).get_mut(index & SLOT_CHUNK_MASK)
    }

    /// 只给宿主收到的节点分配槽。保留页面原有的编号，不能按最高编号填满整张表。
    #[cfg(feature = "renderer-process")]
    pub(super) fn host_slot(&mut self, index: usize) -> &mut Slot {
        let chunk = index >> SLOT_CHUNK_SHIFT;
        let place = index & SLOT_CHUNK_MASK;
        if chunk >= self.chunks.len() {
            self.chunks.resize(chunk + 1, Arc::default());
        }
        self.len = self.len.max(index + 1);
        let slots = Arc::make_mut(&mut self.chunks[chunk]);
        if place >= slots.len() {
            slots.resize(place + 1, Slot::default());
        }
        &mut slots[place]
    }

    pub(super) fn push(&mut self, slot: Slot) {
        let chunk_idx = self.len >> SLOT_CHUNK_SHIFT;
        if chunk_idx == self.chunks.len() {
            let cap = if chunk_idx == 0 { 16 } else { SLOT_CHUNK_SIZE };
            let mut chunk = Vec::with_capacity(cap);
            chunk.push(slot);
            self.chunks.push(Arc::new(chunk));
        } else {
            Arc::make_mut(&mut self.chunks[chunk_idx]).push(slot);
        }
        self.len += 1;
    }

    pub(super) fn shrink_to_fit(&mut self) {
        for chunk in &mut self.chunks {
            if let Some(unique) = Arc::get_mut(chunk) {
                unique.shrink_to_fit();
            }
        }
        self.chunks.shrink_to_fit();
    }
}
/// A slot retires when its generation runs out, so that an old handle never names a node made
/// later. The last two generations (254, 255) go to no node: they are the ids of generated boxes
/// (see [`pseudo_node`]).
pub(super) const MAX_GENERATION: u32 = u8::MAX as u32 - 2;
/// The generations the ids of generated boxes carry: no arena node ever has one.
const GENERATION_BEFORE: u32 = u8::MAX as u32;
const GENERATION_AFTER: u32 = u8::MAX as u32 - 1;

pub(super) fn split(id: NodeId) -> (usize, u32) {
    ((id & INDEX_MASK) as usize, id >> INDEX_BITS)
}

pub(super) fn join(index: usize, generation: u32) -> NodeId {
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

/// How many nodes an arena holds at most, unless told otherwise
/// ([`Dom::max_nodes`](super::Dom::max_nodes)).
pub const DEFAULT_MAX_NODES: usize = 1 << 24;

impl Dom {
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
        // 调用方可以整体替换节点，无法提前知道它最终有哪些类名。
        self.class_hint.invalidate();
        self.node_mut(id)
    }

    pub(super) fn node_mut(&mut self, id: NodeId) -> Option<&mut Node> {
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_table_cow_isolates_snapshots_across_chunks() {
        let mut table = SlotTable::new();
        for i in 0..600u32 {
            table.push(Slot {
                generation: i % 5,
                connected: i % 2 == 0,
                node: None,
            });
        }
        assert_eq!(table.len(), 600);
        let snap = table.clone();
        assert!(Arc::ptr_eq(&table.chunks[0], &snap.chunks[0]));
        assert!(Arc::ptr_eq(&table.chunks[2], &snap.chunks[2]));

        table.get_mut(300).expect("slot 300").connected = true;
        table.get_mut(300).expect("slot 300").generation = 99;
        // Only chunk 1 detached; chunks 0 and 2 remain shared.
        assert!(Arc::ptr_eq(&table.chunks[0], &snap.chunks[0]));
        assert!(!Arc::ptr_eq(&table.chunks[1], &snap.chunks[1]));
        assert!(Arc::ptr_eq(&table.chunks[2], &snap.chunks[2]));
        assert_eq!(table.get(300).expect("live").generation, 99);
        assert_eq!(snap.get(300).expect("snap").generation, 300 % 5);
    }
}

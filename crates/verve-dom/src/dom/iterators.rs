//! The `NodeIterator`s a script holds, kept with the tree: a node about to leave moves the
//! reference of each iterator it holds, as DOM's "NodeIterator pre-removing steps" say, whoever
//! removes it.
//!
//! An iterator object holds a slot of this table and gives it back when it is collected, as a
//! `Range` does with [`super::Ranges`].

use std::sync::{Arc, Mutex};

use super::{Dom, NodeId};

/// Where an iterator stands: its root, the node it is beside, and on which side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IteratorPoint {
    pub root: NodeId,
    pub reference: NodeId,
    /// Whether the pointer is before the reference node (`pointerBeforeReferenceNode`).
    pub before: bool,
}

/// Every live `NodeIterator` of the document.
#[derive(Debug, Default)]
pub struct Iterators {
    slots: Vec<Option<IteratorPoint>>,
    free: Vec<u32>,
    /// Slots whose object was collected, to give back.
    released: Arc<Mutex<Vec<u32>>>,
}

/// A copy of the tree is a snapshot, which no script iterates.
impl Clone for Iterators {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl Iterators {
    fn drain(&mut self) {
        let given: Vec<u32> = match self.released.lock() {
            Ok(mut queue) => std::mem::take(&mut *queue),
            Err(_) => return,
        };
        for slot in given {
            if let Some(entry) = self.slots.get_mut(slot as usize)
                && entry.take().is_some()
            {
                self.free.push(slot);
            }
        }
    }

    /// Whether any iterator is live, so that a removal has to tell them.
    fn any(&mut self) -> bool {
        self.drain();
        self.slots.len() > self.free.len()
    }
}

impl Dom {
    /// A new iterator over `root`, before it.
    pub fn new_iterator(&mut self, root: NodeId) -> u32 {
        self.iterators.drain();
        let point = Some(IteratorPoint {
            root,
            reference: root,
            before: true,
        });
        match self.iterators.free.pop() {
            Some(slot) => {
                self.iterators.slots[slot as usize] = point;
                slot
            }
            None => {
                self.iterators.slots.push(point);
                (self.iterators.slots.len() - 1) as u32
            }
        }
    }

    /// Where the iterator of `slot` stands.
    pub fn iterator(&self, slot: u32) -> Option<IteratorPoint> {
        self.iterators.slots.get(slot as usize).copied().flatten()
    }

    /// Moves the iterator of `slot` to `point`.
    pub fn set_iterator(&mut self, slot: u32, point: IteratorPoint) {
        if let Some(Some(entry)) = self.iterators.slots.get_mut(slot as usize) {
            *entry = point;
        }
    }

    /// Where iterator objects give their slot back.
    pub(crate) fn iterator_queue(&self) -> Arc<Mutex<Vec<u32>>> {
        self.iterators.released.clone()
    }

    /// Whether some iterator is live: a removal of many nodes at once then goes one by one.
    pub(super) fn iterators_live(&mut self) -> bool {
        self.iterators.any()
    }

    /// `node` is about to leave its parent: each iterator whose reference is in it moves to the
    /// node after it, or, when there is none in the iterator's root, to the last node before it.
    pub(super) fn iterators_removing(&mut self, node: NodeId) {
        if !self.iterators.any() {
            return;
        }
        for at in 0..self.iterators.slots.len() {
            let Some(mut point) = self.iterators.slots[at] else {
                continue;
            };
            if node == point.root || !self.contains(node, point.reference) {
                continue;
            }
            if point.before {
                if let Some(next) = self.following_outside(node, point.root) {
                    point.reference = next;
                    self.iterators.slots[at] = Some(point);
                    continue;
                }
                point.before = false;
            }
            point.reference = match self.sibling(node, -1, false) {
                Some(previous) => self.last_inclusive_descendant(previous),
                None => self.parent(node).unwrap_or(point.root),
            };
            self.iterators.slots[at] = Some(point);
        }
    }

    /// The first node after `node` and all that is in it, inside `root`.
    fn following_outside(&self, node: NodeId, root: NodeId) -> Option<NodeId> {
        let mut at = node;
        loop {
            if at == root {
                return None;
            }
            if let Some(next) = self.sibling(at, 1, false) {
                return Some(next);
            }
            at = self.parent(at)?;
        }
    }

    /// The last node of `node`'s subtree in tree order, `node` itself when it has no children.
    pub fn last_inclusive_descendant(&self, node: NodeId) -> NodeId {
        let mut at = node;
        while let Some(last) = self.children(at).last() {
            at = *last;
        }
        at
    }
}

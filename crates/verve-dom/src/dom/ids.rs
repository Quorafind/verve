//! The arena's places and the ids that name them: a node's id is its place and the
//! generation of that place, and the id of a generated box (`::before`, `::after`) is its
//! element's place with a generation no node has.

use std::sync::Arc;

use super::{Node, NodeId};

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
pub(super) const INDEX_MASK: u32 = (1 << INDEX_BITS) - 1;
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

//! Which ids, classes and tags the ancestors of an element have, as a Bloom filter: a rule that
//! needs an ancestor with `.messageBar` is turned down for an element none of whose ancestors
//! has the class, without walking them.

use std::collections::HashMap;

use crate::dom::{Dom, Node, NodeId};

const WORDS: usize = 16;
const BITS: u64 = (WORDS * 64) as u64;

/// What a name is, so that a class and a tag of the same text are two tokens.
#[derive(Clone, Copy)]
pub(super) enum Kind {
    Id,
    Class,
    Tag,
}

/// The token of a name: a fast hash of its bytes (a tag's in lower case, as tags compare).
pub(super) fn token(kind: Kind, text: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64 ^ (kind as u64);
    for byte in text.bytes() {
        let byte = if matches!(kind, Kind::Tag) {
            byte.to_ascii_lowercase()
        } else {
            byte
        };
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash ^ (hash >> 29)
}

#[derive(Clone, Copy, Default)]
pub(super) struct Bloom([u64; WORDS]);

impl Bloom {
    fn bits(token: u64) -> [usize; 2] {
        [
            (token % BITS) as usize,
            ((token >> 24).wrapping_mul(0x9e37_79b9_7f4a_7c15) % BITS) as usize,
        ]
    }

    fn add(&mut self, token: u64) {
        for bit in Self::bits(token) {
            self.0[bit / 64] |= 1 << (bit % 64);
        }
    }

    /// Whether the token may have been added: `false` is sure.
    pub(super) fn may_have(&self, token: u64) -> bool {
        Self::bits(token)
            .into_iter()
            .all(|bit| self.0[bit / 64] & (1 << (bit % 64)) != 0)
    }

    fn add_node(&mut self, node: &Node) {
        if let Some(tag) = node.tag() {
            self.add(token(Kind::Tag, tag));
        }
        if let Some(id) = node.attr("id") {
            self.add(token(Kind::Id, id));
        }
        for class in &node.classes {
            self.add(token(Kind::Class, class));
        }
    }
}

/// The filters of the nodes of one pass, by node.
#[derive(Default)]
pub(super) struct Ancestors(HashMap<NodeId, Bloom>);

impl Ancestors {
    /// What the elements above `id` (its parent, and its parent's, up) have.
    pub(super) fn of(&mut self, dom: &Dom, id: NodeId) -> Bloom {
        if let Some(found) = self.0.get(&id) {
            return *found;
        }
        let mut chain = vec![id];
        let mut at = dom.parent_element(id);
        while let Some(node) = at {
            if self.0.contains_key(&node) {
                break;
            }
            chain.push(node);
            at = dom.parent_element(node);
        }
        for node in chain.into_iter().rev() {
            let bloom = match dom.parent_element(node) {
                Some(parent) => {
                    let mut bloom = self.0.get(&parent).copied().unwrap_or_default();
                    if let Some(parent) = dom.get(parent) {
                        bloom.add_node(parent);
                    }
                    bloom
                }
                None => Bloom::default(),
            };
            self.0.insert(node, bloom);
        }
        self.0[&id]
    }
}

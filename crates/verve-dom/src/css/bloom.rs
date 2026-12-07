//! Which ids, classes and tags the ancestors of an element have, as a Bloom filter: a rule that
//! needs an ancestor with `.messageBar` is turned down for an element none of whose ancestors
//! has the class, without walking them.

use crate::dom::{Dom, Node, NodeId};

const WORDS: usize = 16;
const BIT_COUNT: usize = WORDS * 64;
const BITS: u64 = BIT_COUNT as u64;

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

/// The two bit positions in a [`Bloom`] for `token`.
#[inline]
pub(super) fn bit_positions(token: u64) -> [u16; 2] {
    [
        (token % BITS) as u16,
        ((token >> 24).wrapping_mul(0x9e37_79b9_7f4a_7c15) % BITS) as u16,
    ]
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(super) struct Bloom([u64; WORDS]);

impl Bloom {
    /// Whether the precomputed bit positions may have been added: `false` is sure.
    #[inline]
    pub(super) fn may_have_bits(&self, bit0: u16, bit1: u16) -> bool {
        let b0 = usize::from(bit0);
        let b1 = usize::from(bit1);
        (self.0[b0 >> 6] & (1 << (b0 & 63))) != 0 && (self.0[b1 >> 6] & (1 << (b1 & 63))) != 0
    }

    /// Whether the token may have been added: `false` is sure.
    #[inline]
    pub(super) fn may_have(&self, token: u64) -> bool {
        let [bit0, bit1] = bit_positions(token);
        self.may_have_bits(bit0, bit1)
    }
}

/// Incremental counting Bloom filter maintained along the current ancestor element chain.
///
/// Sibling visits reuse the current filter in O(1); stepping down or backtracking adjusts only
/// the pushed/popped ancestor elements without per-node `HashMap` entries or 128-byte copies.
pub(super) struct Ancestors {
    bloom: Bloom,
    counts: [u16; BIT_COUNT],
    /// Current ancestor element chain from outermost to innermost (top == current `parent_element`).
    nodes: Vec<NodeId>,
    /// Flat log of bit positions incremented for each node in `nodes`.
    pushed_bits: Vec<u16>,
    /// Start offset into `pushed_bits` for each entry in `nodes`.
    marks: Vec<usize>,
    /// Reusable scratch chain when synchronizing across branches or tree boundaries.
    scratch: Vec<NodeId>,
}

impl Default for Ancestors {
    fn default() -> Self {
        Self {
            bloom: Bloom::default(),
            counts: [0u16; BIT_COUNT],
            nodes: Vec::new(),
            pushed_bits: Vec::new(),
            marks: Vec::new(),
            scratch: Vec::new(),
        }
    }
}

impl Ancestors {
    /// Synchronizes the counting Bloom stack so it represents all ancestor elements above `id`
    /// (`dom.parent_element(id)` and up).
    pub(super) fn of(&mut self, dom: &Dom, id: NodeId) -> &Bloom {
        let want = dom.parent_element(id);
        if self.nodes.last().copied() == want {
            return &self.bloom;
        }
        let Some(parent) = want else {
            self.clear();
            return &self.bloom;
        };
        // Fast path 1: stepping down one level into a child of the current stack top.
        if dom.parent_element(parent) == self.nodes.last().copied() {
            self.push_node(dom, parent);
            return &self.bloom;
        }
        // Fast path 2: backtracking to an ancestor already on the stack.
        if let Some(pos) = self.nodes.iter().rposition(|&n| n == parent) {
            self.pop_to(pos + 1);
            return &self.bloom;
        }
        // General case: synchronize to the lowest common ancestor along `dom.parent_element`.
        self.scratch.clear();
        let mut cur = Some(parent);
        let mut keep = 0usize;
        while let Some(node) = cur {
            if let Some(pos) = self.nodes.iter().rposition(|&n| n == node) {
                keep = pos + 1;
                break;
            }
            self.scratch.push(node);
            cur = dom.parent_element(node);
        }
        self.pop_to(keep);
        while let Some(node) = self.scratch.pop() {
            self.push_node(dom, node);
        }
        &self.bloom
    }

    #[inline]
    fn push_bit(&mut self, bit: u16) {
        let idx = usize::from(bit);
        let count = &mut self.counts[idx];
        if *count == 0 {
            self.bloom.0[idx >> 6] |= 1u64 << (idx & 63);
        }
        *count = count.saturating_add(1);
        self.pushed_bits.push(bit);
    }

    fn push_token(&mut self, tok: u64) {
        let [b0, b1] = bit_positions(tok);
        self.push_bit(b0);
        self.push_bit(b1);
    }

    fn push_node(&mut self, dom: &Dom, id: NodeId) {
        self.marks.push(self.pushed_bits.len());
        self.nodes.push(id);
        if let Some(node) = dom.get(id) {
            self.add_node(node);
        }
    }

    fn add_node(&mut self, node: &Node) {
        if let Some(tag) = node.tag() {
            self.push_token(token(Kind::Tag, tag));
        }
        if let Some(id) = node.attr("id") {
            self.push_token(token(Kind::Id, id));
        }
        for class in node.classes() {
            self.push_token(token(Kind::Class, class));
        }
    }

    fn pop_to(&mut self, target_len: usize) {
        if target_len >= self.nodes.len() {
            return;
        }
        let bit_mark = self.marks[target_len];
        for &bit in &self.pushed_bits[bit_mark..] {
            let idx = usize::from(bit);
            let count = &mut self.counts[idx];
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.bloom.0[idx >> 6] &= !(1u64 << (idx & 63));
            }
        }
        self.pushed_bits.truncate(bit_mark);
        self.marks.truncate(target_len);
        self.nodes.truncate(target_len);
    }

    fn clear(&mut self) {
        self.pop_to(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference_bloom(dom: &Dom, id: NodeId) -> Bloom {
        let mut bloom = Bloom::default();
        let mut cur = dom.parent_element(id);
        while let Some(anc) = cur {
            if let Some(node) = dom.get(anc) {
                if let Some(tag) = node.tag() {
                    for b in bit_positions(token(Kind::Tag, tag)) {
                        let b = usize::from(b);
                        bloom.0[b >> 6] |= 1 << (b & 63);
                    }
                }
                if let Some(eid) = node.attr("id") {
                    for b in bit_positions(token(Kind::Id, eid)) {
                        let b = usize::from(b);
                        bloom.0[b >> 6] |= 1 << (b & 63);
                    }
                }
                for class in node.classes() {
                    for b in bit_positions(token(Kind::Class, class)) {
                        let b = usize::from(b);
                        bloom.0[b >> 6] |= 1 << (b & 63);
                    }
                }
            }
            cur = dom.parent_element(anc);
        }
        bloom
    }

    #[test]
    fn incremental_bloom_matches_reference_across_branches_and_backtracking() {
        let mut dom = Dom::new();
        let a = dom.create_element("section");
        dom.set_attr(a, "id", "sec");
        dom.set_attr(a, "class", "outer shared");
        let a1 = dom.create_element("div");
        dom.set_attr(a1, "class", "inner shared");
        let a1c = dom.create_element("span");
        let b = dom.create_element("article");
        dom.set_attr(b, "class", "branch-b");
        let b1 = dom.create_element("p");
        dom.append(dom.body, a);
        dom.append(a, a1);
        dom.append(a1, a1c);
        dom.append(dom.body, b);
        dom.append(b, b1);

        let mut anc = Ancestors::default();
        for node in [dom.html, dom.body, a, a1, a1c, b, b1, a1c, dom.html, b1] {
            assert_eq!(*anc.of(&dom, node), reference_bloom(&dom, node));
        }
    }
}

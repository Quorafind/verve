//! Bringing the styles up to date with what the document says changed, and saying what that
//! restyled.

use std::collections::HashMap;
use std::sync::Arc;

use crate::{Document, NodeId, animation, css};

impl Document {
    /// The nodes whose cached style is not the one a cascade from nothing gives, once the
    /// styles are up to date: empty unless the incremental restyle missed something. For the
    /// tests that hold it to the whole one.
    #[doc(hidden)]
    pub fn restyle_disagreements(&self) -> Vec<NodeId> {
        self.absorb();
        let mut state = self.state.borrow_mut();
        let styler = state.styler();
        let fresh = css::Computed::cascade(&state.dom, &styler);
        self.view.borrow().computed.disagreements(&fresh)
    }

    /// Brings the styles up to date and does nothing else, for the cascade benchmark.
    #[doc(hidden)]
    pub fn restyle_for_bench(&self) {
        self.absorb();
    }

    /// Styles and partitions brought up to date with what the document says changed.
    pub(crate) fn absorb(&self) {
        let mut state = self.state.borrow_mut();
        let state = &mut *state;
        let styler = state.styler();
        let key = state.sheets_key;
        let changes = state.dom.take_changes();
        let mut view = self.view.borrow_mut();
        let full = !view.computed.is_fresh(key);
        if changes.nodes.is_empty() && !full {
            return;
        }
        let _timed = verve::timing::style();
        // A new sheet restyles everything and the old styles are kept whole to compare with; a
        // change to some nodes keeps only the styles of the nodes it worked out again.
        let whole = full.then(|| view.computed.clone());
        let _tag = verve::alloc_tag::scope(verve::alloc_tag::CASCADE);
        let refreshed = view.computed.refresh(
            &state.dom,
            &styler,
            key,
            &changes.nodes,
            &changes.touched,
            &changes.child_from,
        );
        let dom = &state.dom;
        let mut restyled = Vec::new();
        let mut before: HashMap<NodeId, Option<Arc<css::Style>>> = refreshed.before;
        if let Some(whole) = &whole {
            view.restyled_all = true;
            before.clear();
            for id in dom.subtree(dom.document) {
                let old = whole.cascaded(id);
                if old != view.computed.cascaded(id) {
                    before.insert(id, old);
                    restyled.push(id);
                }
            }
        } else {
            for (id, old) in &before {
                let new = view.computed.cascaded(*id);
                if !same_style(old, &new) {
                    restyled.push(*id);
                }
            }
            restyled.sort_unstable();
        }
        for id in &changes.nodes {
            if dom.exists(*id) {
                view.changed.insert(*id);
                let partition = dom.partition_of(*id);
                view.partitions.insert(partition);
                if let Some(parent) = dom.parent(*id) {
                    let partition = dom.partition_of(parent);
                    view.partitions.insert(partition);
                }
            }
        }
        // A box that is not what it was looks different, though its element may not.
        restyled.extend(view.computed.take_pseudo_changes());
        for id in &restyled {
            before
                .entry(*id)
                .or_insert_with(|| view.computed.cascaded(*id));
        }
        let began = animation::restyle(state, &mut view.computed, &styler, &before, &restyled);
        restyled.extend(began);
        let dom = &state.dom;
        if verve::timing::enabled() {
            use verve::timing::{Counter, count};
            count(Counter::StyleDirty, changes.nodes.len());
            count(Counter::StyleRestyled, restyled.len());
            count(Counter::StyleFull, usize::from(full));
        }
        for id in restyled {
            if dom.exists(id) {
                view.restyled.insert(id);
                let partition = dom.partition_of(id);
                view.partitions.insert(partition);
            }
        }
    }
}

/// Whether a node's style is the same before and after (or it had none, and still has none).
fn same_style(old: &Option<Arc<css::Style>>, new: &Option<Arc<css::Style>>) -> bool {
    match (old, new) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b) || a == b,
        (None, None) => true,
        _ => false,
    }
}

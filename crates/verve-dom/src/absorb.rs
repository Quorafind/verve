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
    #[allow(clippy::too_many_lines)]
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
        let initial_full = full && view.computed.is_empty();
        let whole = (full && !initial_full).then(|| view.computed.clone());
        let before_pseudo = Arc::clone(view.computed.cascaded_pseudo_map());
        let _tag = verve::alloc_tag::scope(verve::alloc_tag::CASCADE);
        let mut refreshed = view.computed.refresh(
            &state.dom,
            &styler,
            key,
            &changes.nodes,
            &changes.touched,
            &changes.child_from,
        );
        let dom = &state.dom;
        let mut restyled = Vec::new();
        let mut before: HashMap<NodeId, Option<Arc<css::Style>>> =
            std::mem::take(&mut refreshed.before);
        if initial_full {
            view.restyled_all = true;
            before.clear();
            restyled.extend(view.computed.cascaded_entries().map(|(id, _)| id));
            restyled.sort_unstable();
        } else if let Some(whole) = &whole {
            view.restyled_all = true;
            before.clear();
            collect_full_restyle_diff(
                whole,
                &view.computed,
                &mut refreshed,
                &mut before,
                &mut restyled,
            );
        } else {
            for (id, old) in &before {
                let new = view.computed.cascaded(*id);
                if !refreshed.is_same(old, &new) {
                    restyled.push(*id);
                }
            }
            restyled.sort_unstable();
        }
        // The keyframes of an animation may be in units of a viewport that is not what it was,
        // though the style of its element is.
        if styler.viewport_keyframes() && !initial_full {
            let moved = |id: &NodeId| full || before.contains_key(id);
            restyled.extend(state.animations.nodes().filter(moved));
            restyled.sort_unstable();
            restyled.dedup();
        }
        view.changed.reserve(changes.nodes.len());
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
        if full {
            restyled.extend(before_pseudo.keys().map(|(id, _)| *id));
            restyled.extend(
                view.computed
                    .cascaded_pseudo_map()
                    .keys()
                    .map(|(id, _)| *id),
            );
            restyled.sort_unstable();
            restyled.dedup();
        }
        if !initial_full {
            for id in &restyled {
                before
                    .entry(*id)
                    .or_insert_with(|| view.computed.cascaded(*id));
            }
        }
        let began = animation::restyle(
            state,
            &mut view.computed,
            &styler,
            (&before, &before_pseudo),
            &restyled,
        );
        restyled.extend(began);
        let dom = &state.dom;
        if verve::timing::enabled() {
            use verve::timing::{Counter, count};
            count(Counter::StyleDirty, changes.nodes.len());
            count(Counter::StyleRestyled, restyled.len());
            count(Counter::StyleFull, usize::from(full));
        }
        view.restyled.reserve(restyled.len());
        for id in restyled {
            if dom.exists(id) {
                view.restyled.insert(id);
                let partition = dom.partition_of(id);
                view.partitions.insert(partition);
            }
        }
    }
}

fn collect_full_restyle_diff(
    whole: &css::Computed,
    current: &css::Computed,
    refreshed: &mut css::Refreshed,
    before: &mut HashMap<NodeId, Option<Arc<css::Style>>>,
    restyled: &mut Vec<NodeId>,
) {
    for (id, new_style) in current.cascaded_entries() {
        let old = whole.cascaded(id);
        let new = Some(Arc::clone(new_style));
        if !refreshed.is_same(&old, &new) {
            before.insert(id, old);
            restyled.push(id);
        }
    }
    for (id, old_style) in whole.cascaded_entries() {
        if current.cascaded(id).is_none() {
            before.insert(id, Some(Arc::clone(old_style)));
            restyled.push(id);
        }
    }
    restyled.sort_unstable();
}

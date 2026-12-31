//! Bringing the styles up to date with what the document says changed, and saying what that
//! restyled.

use std::collections::HashMap;
use std::sync::Arc;

use crate::dom::Dom;
use crate::{Document, NodeId, View, animation, css};

impl Document {
    /// The nodes whose cached style is not the one a cascade from nothing gives, once the
    /// styles are up to date: empty unless the incremental restyle missed something. For the
    /// tests that hold it to the whole one.
    #[doc(hidden)]
    pub fn restyle_disagreements(&self) -> Vec<NodeId> {
        self.absorb();
        // 连规则索引也从头建立，避免对照检查复用错误的媒体开关。
        let state = self.state.borrow();
        let styler = state.fresh_styler();
        self.view
            .borrow()
            .computed
            .compare_fresh(&state.dom, &styler)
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
        state.prepare_stylesheets();
        let key = state.sheets_key;
        let mut view = self.view.borrow_mut();
        if let Some(previous) = state.append_from.take() {
            view.computed.accept_link_append(previous, key);
        }
        let full = !view.computed.is_fresh(key);
        if !full && !state.dom.has_changes() && !view.computed.viewport_pending() {
            return;
        }
        // 休眠清掉了选择器索引，但恢复布局仍可直接使用未失效的计算样式。
        let styler = state.prepared_styler();
        refresh_focus_within(&mut view, &mut state.dom, styler.focus_within(), full);
        state.dom.sync_page_schemes();
        let changes = state.dom.take_changes();
        let _timed = verve::timing::style();
        let started = _timed.as_ref().map(|_| web_time::Instant::now());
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
        let refreshed_at = started.map(|start| {
            let now = web_time::Instant::now();
            let visited = if full {
                view.computed.cascaded_entries().count()
            } else {
                refreshed.before.len()
            };
            (now - start, now, visited)
        });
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
            let roots: Vec<NodeId> = before
                .iter()
                .filter_map(|(&id, old)| {
                    let old = old.as_deref()?.get("display");
                    let new = view.computed.cascaded_ref(id)?.get("display");
                    let hidden = |value: Option<&String>| {
                        value.is_some_and(|value| value.trim().eq_ignore_ascii_case("none"))
                    };
                    (hidden(old) != hidden(new)).then_some(id)
                })
                .collect();
            if !roots.is_empty() {
                let active: std::collections::HashSet<NodeId> = state.animations.nodes().collect();
                let mut pending = roots;
                let mut visited = std::collections::HashSet::new();
                while let Some(id) = pending.pop() {
                    if !visited.insert(id) {
                        continue;
                    }
                    for child in dom.style_children(id) {
                        pending.push(child);
                        if let Some(style) = view.computed.cascaded_ref(child)
                            && (active.contains(&child)
                                || style.get("transition-duration").is_some()
                                || style
                                    .get("animation-name")
                                    .is_some_and(|name| name.trim() != "none"))
                        {
                            restyled.push(child);
                        }
                    }
                }
                restyled.sort_unstable();
                restyled.dedup();
            }
        }
        let reconnected = state.animations.take_reconnected(dom);
        if !reconnected.is_empty() {
            for node in reconnected {
                before.insert(node, None);
                restyled.push(node);
            }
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
        let diffed_at = started.map(|_| web_time::Instant::now());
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
            if let (Some((refresh, after_refresh, visited)), Some(after_diff)) =
                (refreshed_at, diffed_at)
            {
                verve::timing::record_style_pass(
                    full,
                    changes.nodes.len(),
                    visited,
                    restyled.len(),
                    [refresh, after_diff - after_refresh, after_diff.elapsed()],
                );
            }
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

/// 对比上次参与级联的焦点链，覆盖移除、顶层变更及插槽重新分配。
fn refresh_focus_within(view: &mut View, dom: &mut Dom, enabled: bool, full: bool) {
    if !enabled {
        view.focus_within_path.clear();
        return;
    }
    let path: Vec<_> = dom
        .focused
        .into_iter()
        .flat_map(|node| dom.focus_within_chain(node))
        .collect();
    if !full {
        let before = &view.focus_within_path;
        let common = before
            .iter()
            .rev()
            .zip(path.iter().rev())
            .take_while(|(previous, current)| previous == current)
            .count();
        for node in before[..before.len() - common]
            .iter()
            .chain(&path[..path.len() - common])
            .copied()
        {
            if dom.exists(node) {
                dom.mark_subject(node);
            }
        }
    }
    view.focus_within_path = path;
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

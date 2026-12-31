//! Track which ancestors can still affect visibility as animations restart in tree order.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::{
    AnimationStore, Dom, Drives, NodeId, RestartInputs, Running, Style, Styler, animations,
    transitions,
};

pub(super) struct DisplayState {
    old_display: HashMap<NodeId, String>,
    uncertain: HashSet<NodeId>,
}

pub(super) enum Visibility {
    Hidden { ancestor_hidden: bool },
    Visible,
    Uncertain,
}

impl DisplayState {
    pub(super) fn capture(store: &AnimationStore) -> Self {
        let drives_display = |running: &Running| {
            running.pseudo.is_none()
                && match &running.drives {
                    Drives::Transition { property, .. } => property == "display",
                    Drives::Animation { keyframes, .. } | Drives::Script { keyframes, .. } => {
                        keyframes.declarations().any(|decl| decl.name == "display")
                    }
                }
        };
        let mut display_running: Vec<&Running> = store
            .running
            .iter()
            .filter(|running| drives_display(running))
            .collect();
        display_running.sort_by_key(|running| (running.layer(), running.list_index(), running.id));
        let display_targets: HashSet<NodeId> =
            display_running.iter().map(|running| running.node).collect();
        let mut old_display = HashMap::new();
        for running in display_running {
            if let Some(value) = running
                .values(store.now, &store.registered)
                .and_then(|style| style.get("display").cloned())
            {
                old_display.insert(running.node, value);
            }
        }

        Self {
            old_display,
            uncertain: display_targets,
        }
    }

    pub(super) fn hidden_ancestor(
        &self,
        dom: &Dom,
        (before, _, after): RestartInputs<'_>,
        node: NodeId,
        old: bool,
    ) -> Option<bool> {
        let mut ancestor = dom.flat_parent(node);
        while let Some(id) = ancestor {
            if !old && self.uncertain.contains(&id) {
                return None;
            }
            let base = if old {
                before
                    .get(&id)
                    .map(Option::as_deref)
                    .unwrap_or_else(|| after.cascaded_ref(id).map(Arc::as_ref))
            } else {
                after.cascaded_ref(id).map(Arc::as_ref)
            };
            let display = if old { self.old_display.get(&id) } else { None }
                .or_else(|| base.and_then(|style| style.get("display")));
            if display.is_some_and(|value| value.trim().eq_ignore_ascii_case("none")) {
                return Some(true);
            }
            ancestor = dom.flat_parent(id);
        }
        Some(false)
    }

    pub(super) fn visibility(
        &mut self,
        dom: &Dom,
        styler: &Styler,
        inputs: RestartInputs<'_>,
        node: NodeId,
        base: &Style,
    ) -> Visibility {
        let before = inputs.0;
        let own_hidden = base
            .get("display")
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("none"));
        let visibly_animated = self
            .old_display
            .get(&node)
            .is_some_and(|value| !value.trim().eq_ignore_ascii_case("none"));
        let display_change = base.get("transition-behavior").is_some()
            && before
                .get(&node)
                .and_then(Option::as_deref)
                .is_some_and(|old| old.get("display") != base.get("display"))
            && transitions(base)
                .iter()
                .rfind(|(property, _, _)| property == "display" || property == "all")
                .is_some_and(|(_, timing, discrete)| {
                    *discrete && timing.duration.max(0.) + timing.delay > 0.
                });
        let display_exit = own_hidden
            && display_change
            && before
                .get(&node)
                .and_then(Option::as_deref)
                .is_some_and(|old| {
                    old.get("display")
                        .is_none_or(|value| !value.trim().eq_ignore_ascii_case("none"))
                });
        let may_animate_display = base
            .get("animation-name")
            .is_some_and(|name| name.trim() != "none")
            && animations(base).iter().any(|animation| {
                styler.keyframes(&animation.name).is_some_and(|keyframes| {
                    keyframes.declarations().any(|decl| decl.name == "display")
                })
            });
        if display_change || may_animate_display {
            self.uncertain.insert(node);
        }

        let ancestor_state = self.hidden_ancestor(dom, inputs, node, false);
        let ancestor_hidden = ancestor_state == Some(true);
        if ancestor_hidden
            || (ancestor_state.is_some()
                && own_hidden
                && !visibly_animated
                && !display_exit
                && !may_animate_display)
        {
            Visibility::Hidden { ancestor_hidden }
        } else if ancestor_state.is_some() {
            Visibility::Visible
        } else {
            Visibility::Uncertain
        }
    }
}

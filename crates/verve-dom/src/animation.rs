//! The frame driver of transitions and animations: it moves the store of [`crate::css`] along
//! with the document's frames, puts the values it gives over the cascade's, and tells whoever
//! listens — the element for a CSS animation, the `Animation` object for a script's — what
//! happened, settling `finished` as it does.
//!
//! Frames come from the embedder ([`crate::FrameClock::Host`]: [`crate::Document::frame`]) or
//! from the realm's own timers ([`crate::FrameClock::Timer`]), which only run while there is
//! something to move or the page asked for transitions and then changed. A frame updates the
//! animations and sends their events before the `requestAnimationFrame` callbacks run, so a
//! callback reads the values of the frame it is in.

use std::collections::HashMap;
use std::sync::Arc;

use boa_engine::{Context, JsObject, JsValue};

use crate::bind;
use crate::css::{
    AnimationEvent, AnimationOutcome, Computed, PseudoBox, PseudoElement, Style, Styler,
    is_inherited,
};
use crate::dom::{Dom, NodeId};
use crate::state::{FrameClock, State, shared};
use crate::{Document, Request};

type BeforeStyles<'a> = (
    &'a HashMap<NodeId, Option<Arc<Style>>>,
    &'a HashMap<(NodeId, PseudoElement), PseudoBox>,
);

/// Starts and stops the transitions and animations a restyle of `restyled` asks for, given the
/// styles `before` (by node), and puts the values they give over the cascade's. Answers the nodes whose
/// shown style that changed.
pub(crate) fn restyle(
    state: &mut State,
    computed: &mut Computed,
    styler: &Styler,
    before: BeforeStyles<'_>,
    restyled: &[NodeId],
) -> Vec<NodeId> {
    let was_empty = state.animations.is_empty();
    let dom = &state.dom;
    let cascaded: &Computed = computed;
    let parent = |node: NodeId| dom.parent(node).and_then(|p| cascaded.cascaded(p));
    state.animations.restart(
        dom,
        styler,
        (before.0, before.1, cascaded),
        restyled,
        &parent,
    );
    // The embedder is asked for a frame when there is something to move, or to tell: what a
    // restyle cancelled is told on the next frame.
    let wanted = (was_empty && !state.animations.is_empty()) || state.animations.has_events();
    if wanted && state.frame_clock == FrameClock::Host && !state.requests.contains(&Request::Frame)
    {
        state.requests.push(Request::Frame);
    }
    overlay(state, computed)
}

/// The style of every node and pseudo-element an animation drives at the time of the last frame,
/// and of the descendants that inherit what it animates.
fn overlay(state: &State, computed: &mut Computed) -> Vec<NodeId> {
    let mut shown = state
        .animations
        .styles(state.now, |node| computed.cascaded(node));
    let animated: Vec<NodeId> = shown.keys().copied().collect();
    for node in animated {
        pass_down(state, computed, node, &mut shown);
    }
    let pseudo_shown = state
        .animations
        .pseudo_styles(state.now, |node, part| computed.cascaded_pseudo(node, part));
    let mut changed = computed.set_overlay(shown);
    let pseudo_changed = computed.set_pseudo_overlay(pseudo_shown);
    if !pseudo_changed.is_empty() {
        changed.extend(pseudo_changed);
        changed.sort_unstable();
        changed.dedup();
    }
    changed
}

/// What `node`'s animations make of the properties its descendants inherit, given to the
/// descendants that take them from it: a child of an element that is changing color is changing
/// color too.
fn pass_down(
    state: &State,
    computed: &Computed,
    node: NodeId,
    shown: &mut HashMap<NodeId, Arc<Style>>,
) {
    let (Some(values), Some(base)) = (
        state.animations.animated(node, state.now),
        computed.cascaded(node),
    ) else {
        return;
    };
    for (property, value) in values.iter() {
        let default_inherited = is_inherited(property);
        let animates = |n| {
            state
                .animations
                .animated(n, state.now)
                .is_some_and(|a| a.contains_key(property))
        };
        let mut stack = state.dom.style_children(node);
        while let Some(child) = stack.pop() {
            let Some(style) = computed.cascaded(child) else {
                continue;
            };
            let inherits_here = if default_inherited {
                style.get(property) == base.get(property) || style.is_explicit_inherit(property)
            } else {
                style.is_explicit_inherit(property)
            };
            // A child with a value of its own, or one an animation drives, is not inheriting.
            if !inherits_here || animates(child) {
                continue;
            }
            let entry = shown.entry(child).or_insert_with(|| style.clone());
            Arc::make_mut(entry).insert(property.clone(), value.clone());
            stack.extend(state.dom.style_children(child));
        }
    }
}

/// What an ancestor's animation makes of the properties `node` inherits from it, for the style
/// `fresh`: the values the last frame showed on it, where `fresh` still agrees with the cascade
/// that frame was made from.
pub(crate) fn inherited(context: &Context, node: NodeId, fresh: &Style) -> Vec<(String, String)> {
    let Some(document) = Document::at(context) else {
        return Vec::new();
    };
    let view = document.view.borrow();
    let (Some(shown), Some(cascaded)) = (view.computed.style(node), view.computed.cascaded(node))
    else {
        return Vec::new();
    };
    shown
        .iter()
        .filter(|(property, value)| {
            (is_inherited(property) || fresh.is_explicit_inherit(property))
                && cascaded.get(property) != Some(*value)
                && fresh.get(property) == cascaded.get(property)
        })
        .map(|(property, value)| (property.clone(), value.clone()))
        .collect()
}

/// Whether `node` is drawn: in the document, and no element on the way up from it is
/// `display: none`.
fn is_drawn(dom: &Dom, computed: &Computed, node: NodeId) -> bool {
    let mut at = Some(node);
    while let Some(id) = at {
        if computed.get(id, "display") == Some("none") {
            return false;
        }
        at = dom.parent(id);
    }
    dom.is_connected(node)
}

/// Whether the document wants a frame for what moves in it: an animation on something drawn, or
/// an event that waits to be told.
pub(crate) fn wants(state: &State, computed: &Computed) -> bool {
    state.animations.has_events()
        || state
            .animations
            .is_animating(|node| is_drawn(&state.dom, computed, node))
}

/// The style the cascade gives `node`, animations aside: what a script animation starts from.
pub(crate) fn cascaded(context: &Context, node: NodeId) -> Arc<Style> {
    Document::at(context)
        .and_then(|document| {
            document.absorb();
            document.view.borrow().computed.cascaded(node)
        })
        .unwrap_or_default()
}

/// The viewport of the frame `node` is in the document of; `None` in the window's own document.
pub(crate) fn frame_viewport(context: &Context, node: NodeId) -> Option<[f32; 2]> {
    let document = Document::at(context)?;
    let state = document.state.borrow();
    let view = document.view.borrow();
    view.computed.frame_viewport(&state.dom, node)
}

/// [`cascaded`] for a node the cascade holds a style of; `None` for one it does not (a node that
/// is not in the document).
pub(crate) fn cached_cascade(context: &Context, node: NodeId) -> Option<Arc<Style>> {
    let document = Document::at(context)?;
    document.absorb();
    // The cascade works out the styles of connected nodes only: what it still holds of a node
    // that has left the document is the style it had there, and that is no answer.
    if !document.state.borrow().dom.is_connected(node) {
        return None;
    }
    document.view.borrow().computed.cascaded(node)
}

/// Returns `(cascaded, shown_overlay)` for a connected node without cloning its `Style`.
/// `shown_overlay` is `Some` only when an animation overlay differs from `cascaded`.
pub(crate) fn cached_cascade_and_shown(
    context: &Context,
    node: NodeId,
) -> Option<(Arc<Style>, Option<Arc<Style>>)> {
    let document = Document::at(context)?;
    document.absorb();
    if !document.state.borrow().dom.is_connected(node) {
        return None;
    }
    let view = document.view.borrow();
    let cascaded = view.computed.cascaded(node)?;
    let shown = view
        .computed
        .style_arc(node)
        .filter(|shown| !Arc::ptr_eq(shown, &cascaded))
        .cloned();
    Some((cascaded, shown))
}

/// Re-applies active animation overlays onto cached computed styles and marks affected nodes
/// restyled so layout-resolved `getComputedStyle` queries immediately observe script mutations
/// (`element.animate()`, `currentTime`, `pause()`, `play()`, `cancel()`, `finish()`, etc.).
pub(crate) fn sync_overlay(context: &Context) {
    let Some(document) = Document::at(context) else {
        return;
    };
    document.absorb();
    let state = document.state.borrow();
    let mut view = document.view.borrow_mut();
    let changed = overlay(&state, &mut view.computed);
    if !changed.is_empty() {
        view.cached_snapshot = None;
        for node in changed {
            view.restyled.insert(node);
            view.partitions.insert(state.dom.partition_of(node));
        }
    }
}

/// Moves the transitions and animations to `now`: brings the styles up to date, which begins
/// what the cascade now asks for, advances the store, and delivers the events it reached.
/// Answers whether anything is still moving.
pub(crate) fn advance(context: &mut Context, now: f64) -> bool {
    let Some(document) = Document::at(context) else {
        return false;
    };
    let disconnected = document
        .state
        .borrow_mut()
        .animations
        .take_disconnected_events();
    if !disconnected.is_empty() {
        let _ = context.run_jobs();
        deliver_disconnected(context, disconnected);
        let _ = context.run_jobs();
    }
    document.absorb();
    let (events, animating) = {
        let mut state = document.state.borrow_mut();
        let state = &mut *state;
        let mut view = document.view.borrow_mut();
        state.now = now;
        let dom = &state.dom;
        state.animations.advance(now, |node| dom.is_connected(node));
        for node in overlay(state, &mut view.computed) {
            view.restyled.insert(node);
            view.partitions.insert(dom.partition_of(node));
        }
        let animating = state
            .animations
            .is_animating(|node| is_drawn(dom, &view.computed, node));
        (state.animations.take_events(), animating)
    };
    deliver(context, events);
    animating
}

fn deliver_disconnected(context: &mut Context, events: Vec<AnimationEvent>) {
    for event in events {
        let id = event.id;
        let is_object = event.script;
        deliver_event(context, event, false);
        if is_object {
            let state = shared(context);
            let mut state = state.borrow_mut();
            if let Some(record) = state.animation_records.get_mut(&id)
                && record.outcome == Some(AnimationOutcome::Cancelled)
            {
                record.held = None;
            }
        }
    }
}

pub(crate) fn disconnected(context: &mut Context, cancelled: Vec<(u32, f64)>) {
    if cancelled.is_empty() {
        return;
    }
    for (id, time) in cancelled {
        settle_inner(context, id, AnimationOutcome::Cancelled, time, true);
    }
    bind::window::schedule_frame(context);
}

/// Delivers what the store queued outside a frame: a script's `cancel()` or `finish()`.
pub(crate) fn flush_events(context: &mut Context) {
    let events = shared(context).borrow_mut().animations.take_events();
    deliver(context, events);
}

/// One tick of the realm's own clock: the frame's work for animations, and the next frame if
/// something still moves.
pub(crate) fn tick(context: &mut Context, now: f64) {
    if advance(context, now) {
        bind::window::schedule_frame(context);
    }
}

/// Asks for a frame because the page changed: on the realm's own clock, so a transition or an
/// animation begins with no `requestAnimationFrame` loop to carry it. Any change may start one
/// (an inline `style.transition` is in no sheet to look for), so a frame follows each change; it
/// asks for no next one unless something moves.
pub(crate) fn wake(context: &mut Context) {
    let due = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let changed = state.dom.revision != state.woken;
        state.woken = state.dom.revision;
        changed && state.frame_clock == FrameClock::Timer && state.frame_timer.is_none()
    };
    if due {
        bind::window::schedule_frame(context);
    }
}

/// Lets go of what a sweep freed: the animations of nodes that are gone — whoever waits on one
/// hears it was cancelled — and the objects, records and finished script animations nothing
/// holds any more.
pub(crate) fn swept(context: &mut Context, freed: &[NodeId]) {
    {
        let state = shared(context);
        let mut state = state.borrow_mut();
        state.animations.forget(freed);
        state
            .animation_records
            .retain(|_, record| record.held.is_some() || record.object.upgrade().is_some());
        let State {
            animations,
            animation_records,
            ..
        } = &mut *state;
        animations.release_finished(|id| animation_records.contains_key(&id));
    }
    flush_events(context);
}

/// Tells the listeners of each event, and settles `finished` for the ones that end or cancel.
fn deliver(context: &mut Context, events: Vec<AnimationEvent>) {
    for event in events {
        deliver_event(context, event, true);
    }
}

fn deliver_event(context: &mut Context, event: AnimationEvent, settles: bool) {
    let kind = event.kind;
    let outcome = if settles { kind.settles() } else { None };
    let css_finished =
        outcome == Some(AnimationOutcome::Finished) && !event.script && !event.silent;
    let finished_object = if css_finished {
        let object = object_of(context, event.id);
        settle(context, event.id, AnimationOutcome::Finished, event.time);
        object
    } else {
        None
    };
    let fired = if event.silent {
        None
    } else if event.script {
        object_of(context, event.id).map(|object| {
            let target = JsValue::from(object);
            bind::events::fire(context, &target, kind.class(), kind.name(), &[])
        })
    } else {
        let name_key = if kind.is_transition() {
            "propertyName"
        } else {
            "animationName"
        };
        let pseudo_text = match event.pseudo {
            Some(PseudoElement::Before) => "::before",
            Some(PseudoElement::After) => "::after",
            _ => "",
        };
        let init = [
            ("bubbles", true.into()),
            (name_key, verve::native::js_text(&event.name)),
            ("elapsedTime", (event.elapsed / 1000.).into()),
            ("pseudoElement", verve::native::js_text(pseudo_text)),
        ];
        let standard = kind.name();
        let result =
            bind::events::fire_at(context, event.node, kind.class(), standard, &init, true);
        if result.is_ok()
            && let Some(legacy) = webkit_event_name(standard)
            && should_fire_webkit(context, event.node, standard, legacy)
        {
            let _ = bind::events::fire_at(context, event.node, kind.class(), legacy, &init, true);
        }
        Some(result)
    };
    if let Some(Err(error)) = fired {
        verve::report(context, &error);
    }
    if !css_finished && let Some(outcome) = outcome {
        settle(context, event.id, outcome, event.time);
    }
    if let Some(object) = finished_object
        && let Err(error) = bind::events::fire(context, &object.into(), "Event", "finish", &[])
    {
        verve::report(context, &error);
    }
}

fn webkit_event_name(standard: &str) -> Option<&'static str> {
    match standard {
        "transitionend" => Some("webkitTransitionEnd"),
        "animationstart" => Some("webkitAnimationStart"),
        "animationiteration" => Some("webkitAnimationIteration"),
        "animationend" => Some("webkitAnimationEnd"),
        _ => None,
    }
}

/// Dispatches legacy `webkit*` animation/transition events only when no standard listener is
/// registered along the bubble path and a legacy listener is present (matching Chromium).
fn should_fire_webkit(context: &mut Context, node: NodeId, standard: &str, legacy: &str) -> bool {
    let mut path = Vec::new();
    let mut cur = Some(node);
    {
        let state = shared(context);
        let state = state.borrow();
        while let Some(id) = cur {
            path.push(id);
            cur = state.dom.parent(id);
        }
    }
    let mut has_legacy = false;
    for id in path {
        let target = bind::node::wrap(context, id);
        if verve::dom_events::listens(&target, &[standard], context) {
            return false;
        }
        if verve::dom_events::listens(&target, &[legacy], context) {
            has_legacy = true;
        }
    }
    let global: JsValue = context.global_object().into();
    if verve::dom_events::listens(&global, &[standard], context) {
        return false;
    }
    has_legacy || verve::dom_events::listens(&global, &[legacy], context)
}

/// Settles the `finished` promise of animation `id`: resolved with its object when it finished,
/// rejected with an `AbortError` when it was cancelled. What the record held to keep the object
/// until now is let go of.
fn settle(context: &mut Context, id: u32, outcome: AnimationOutcome, time: f64) {
    settle_inner(context, id, outcome, time, false);
}

fn settle_inner(
    context: &mut Context,
    id: u32,
    outcome: AnimationOutcome,
    time: f64,
    keep_object: bool,
) {
    let pending = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        state.animation_records.get_mut(&id).and_then(|record| {
            record.ended_at = time;
            record.outcome = Some(outcome);
            let pending = record.finished.take();
            let object = if keep_object {
                record.held.clone()
            } else {
                record.held.take()
            };
            pending.map(|pending| (pending, object))
        })
    };
    let Some((pending, object)) = pending else {
        return;
    };
    let result = if outcome == AnimationOutcome::Finished {
        let value = object.map_or_else(JsValue::undefined, JsValue::from);
        pending
            .resolve
            .call(&JsValue::undefined(), &[value], context)
    } else {
        let error =
            verve::dom_events::exception(context, "The animation was aborted", "AbortError");
        match error.into_opaque(context) {
            Ok(reason) => pending
                .reject
                .call(&JsValue::undefined(), &[reason], context),
            Err(error) => Err(error),
        }
    };
    if let Err(error) = result {
        verve::report(context, &error);
    }
}

/// The object an event of animation `id` is dispatched on, when there is one.
pub(crate) fn object_of(context: &Context, id: u32) -> Option<JsObject> {
    let state = shared(context);
    let state = state.borrow();
    let record = state.animation_records.get(&id)?;
    record.held.clone().or_else(|| record.object.upgrade())
}

#[cfg(test)]
mod tests {
    use crate::Options;

    /// The nodes a restyle looked at for animations, after each of three updates.
    fn examined() -> Vec<usize> {
        const STACK: usize = 64 << 20;
        std::thread::Builder::new()
            .stack_size(STACK)
            .spawn(|| {
                verve::set_thread_stack(STACK);
                let mut runtime = verve::Runtime::new();
                let document = crate::install(&mut runtime, Options::default()).unwrap();
                document.set_stylesheet("test", "div { transition: opacity 100ms linear }");
                runtime
                    .eval(
                        "document.body.innerHTML = '<div></div>'.repeat(200);
                         window.boxes = document.querySelectorAll('div');
                         boxes.forEach(b => b.style.opacity = '1');",
                    )
                    .unwrap();
                let looked =
                    |document: &crate::Document| document.state.borrow().animations.examined();
                let mut counts = Vec::new();
                document.update();
                counts.push(looked(&document));
                runtime.eval("boxes[7].style.opacity = '0'").unwrap();
                document.update();
                counts.push(looked(&document));
                document.update();
                counts.push(looked(&document));
                counts
            })
            .unwrap()
            .join()
            .unwrap()
    }

    #[test]
    fn a_restyle_looks_only_at_the_nodes_it_restyled() {
        let counts = examined();
        // The first update restyles every node there is, the second the one that changed, the
        // third nothing at all: not all the nodes of the document, every time.
        assert!(counts[0] >= 200, "{counts:?}");
        assert_eq!(counts[1] - counts[0], 1, "{counts:?}");
        assert_eq!(counts[2], counts[1], "{counts:?}");
    }

    /// What the realm holds of the animations a script made and let go of, before and after a
    /// sweep, once they have finished.
    fn held_after_a_sweep() -> [(usize, usize); 2] {
        const STACK: usize = 64 << 20;
        std::thread::Builder::new()
            .stack_size(STACK)
            .spawn(|| {
                verve::set_thread_stack(STACK);
                let mut runtime = verve::Runtime::new();
                let document = crate::install(&mut runtime, Options::default()).unwrap();
                runtime
                    .eval(
                        "const box = document.body.appendChild(document.createElement('div'));
                         for (let i = 0; i < 20; i++) box.animate([{ opacity: '0' }, { opacity: '1' }], 100);",
                    )
                    .unwrap();
                document.frame(&mut runtime, 0.);
                document.frame(&mut runtime, 200.);
                let entries = |document: &crate::Document| {
                    let state = document.state.borrow();
                    (state.animation_records.len(), usize::from(!state.animations.is_empty()))
                };
                let before = entries(&document);
                document.sweep(&mut runtime);
                document.sweep(&mut runtime);
                [before, entries(&document)]
            })
            .unwrap()
            .join()
            .unwrap()
    }

    #[test]
    fn a_finished_script_animation_nothing_holds_is_let_go_of() {
        let [before, after] = held_after_a_sweep();
        // Settled, so only weakly known: gone with its object at a sweep, store entry and all.
        assert_eq!(before, (20, 1));
        assert_eq!(after, (0, 0));
    }
}

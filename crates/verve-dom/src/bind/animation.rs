//! `Animation` (Web Animations 1) and its two CSS subclasses, `CSSAnimation` and
//! `CSSTransition`: what `element.animate()` returns and `getAnimations()` lists, an
//! `EventTarget` that stands for one animation of the document's store.
//!
//! The object is a host target numbered with [`TAG`] and the animation's id, so nothing of it is
//! a property a script can see; what a script may ask of it — its state, its time, its
//! `finished` promise — is read from the store when asked, and what it may tell it to do
//! (`play`, `pause`, `reverse`, `finish`, `cancel`, `commitStyles`) is done to that one
//! animation. `persist()` is not supported and says so.

use std::sync::Arc;

use boa_engine::object::builtins::JsPromise;
use boa_engine::{Context, JsObject, JsResult, JsValue};
use verve::native::{
    self, arg, coded_error, get, illegal_constructor, js_text, text_of, type_error,
};

mod effect;

use effect::{
    EFFECT_METHODS, EffectHandle, KEYFRAME_EFFECT_ACCESSORS, KEYFRAME_EFFECT_METHODS,
    construct_keyframe_effect, effect_handle_of, effect_object_of, keyframes_from,
    keyframes_from_snapshot, timing_from,
};

use super::node::with_dom;
use super::{Accessor, Method, WebIdlClass, mark_handled, node_of, queue_microtask, webidl_class};
use crate::css::{AnimationOutcome, Keyframes, PlayState, PseudoElement, Timing};
use crate::dom::NodeId;
use crate::state::{AnimationRecord, Pending, shared};

/// What distinguishes an animation's number among host targets, as a node's does: `NODE_TAG`
/// is bit 40 in `bind/node.rs`, this is bit 41.
const TAG: u64 = 1 << 41;

/// Makes `Animation`, `CSSAnimation`, `CSSTransition`, `AnimationEffect`, and `KeyframeEffect`.
pub fn install(context: &mut Context) -> JsResult<()> {
    let spec = |name, parent, methods, accessors| WebIdlClass {
        name,
        length: 0,
        construct: illegal_constructor,
        parent,
        methods,
        accessors,
        statics: &[],
        global: true,
    };
    let (_, prototype) = webidl_class(
        context,
        WebIdlClass {
            name: "Animation",
            length: 0,
            construct: construct_animation,
            parent: Some("EventTarget"),
            methods: METHODS,
            accessors: ACCESSORS,
            statics: &[],
            global: true,
        },
    )?;
    verve::dom_events::handler_accessors(context, &prototype, &["finish", "cancel", "remove"])?;
    webidl_class(
        context,
        spec("CSSAnimation", Some("Animation"), &[], NAME_OF_ANIMATION),
    )?;
    webidl_class(
        context,
        spec("CSSTransition", Some("Animation"), &[], NAME_OF_TRANSITION),
    )?;
    webidl_class(context, spec("AnimationEffect", None, EFFECT_METHODS, &[]))?;
    webidl_class(
        context,
        WebIdlClass {
            name: "KeyframeEffect",
            length: 2,
            construct: construct_keyframe_effect,
            parent: Some("AnimationEffect"),
            methods: KEYFRAME_EFFECT_METHODS,
            accessors: KEYFRAME_EFFECT_ACCESSORS,
            statics: &[],
            global: true,
        },
    )?;
    Ok(())
}

/// The animation an object stands for.
fn id_of(this: &JsValue) -> JsResult<u32> {
    this.as_object()
        .and_then(|object| verve::dom_events::host_id(&object))
        .filter(|host| host & TAG != 0)
        .map(|host| (host & !TAG) as u32)
        .ok_or_else(|| type_error("Illegal invocation: not an Animation"))
}

/// `new Animation(effect?, timeline?)`
fn construct_animation(_: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let effect_arg = arg(args, 0);
    let timeline_arg = arg(args, 1);
    let timeline_opt = (!timeline_arg.is_undefined()).then_some(timeline_arg);
    let effect_handle = if effect_arg.is_null() || effect_arg.is_undefined() {
        None
    } else {
        Some(effect_handle_of(&effect_arg)?)
    };

    let (id, target, pseudo, last_timing) = match effect_handle {
        Some(EffectHandle::Standalone(eid)) => {
            let (target, pseudo, keyframes, timing) = {
                let state = shared(cx);
                let state = state.borrow();
                let rec = state
                    .keyframe_effects
                    .get(&eid)
                    .ok_or_else(|| type_error("Invalid KeyframeEffect"))?;
                (
                    rec.target,
                    rec.pseudo,
                    Arc::clone(&rec.keyframes),
                    rec.timing.clone(),
                )
            };
            let id = if let Some(node) = target {
                start_idle_on_node(cx, node, pseudo, keyframes, timing.clone())
            } else {
                shared(cx).borrow_mut().animations.reserve_id()
            };
            if let Some(rec) = shared(cx).borrow_mut().keyframe_effects.get_mut(&eid) {
                rec.animation = Some(id);
            }
            (id, target, pseudo, Some(timing))
        }
        Some(EffectHandle::Animation(src_id)) => {
            let (target, pseudo, keyframes, timing) = {
                let state = shared(cx);
                let state = state.borrow();
                if let Some(r) = state.animations.find(src_id) {
                    let kf = keyframes_from_snapshot(r.keyframes_snapshot());
                    (Some(r.node), r.pseudo, Arc::new(kf), r.timing.clone())
                } else {
                    (None, None, Arc::default(), Timing::default())
                }
            };
            let id = if let Some(node) = target {
                start_idle_on_node(cx, node, pseudo, keyframes, timing.clone())
            } else {
                shared(cx).borrow_mut().animations.reserve_id()
            };
            (id, target, pseudo, Some(timing))
        }
        None => {
            let id = shared(cx).borrow_mut().animations.reserve_id();
            (id, None, None, None)
        }
    };

    let prototype = crate::state::class_prototype(cx, "Animation");
    let object = verve::dom_events::host_target_in(prototype, TAG | u64::from(id), cx.heap_mut());
    let finished = pending(cx);
    shared(cx).borrow_mut().animation_records.insert(
        id,
        AnimationRecord {
            object: object.downgrade(),
            held: Some(object.clone()),
            finished: Some(finished),
            outcome: None,
            ended_at: 0.,
            id_name: String::new(),
            effect: (!effect_arg.is_null() && !effect_arg.is_undefined()).then_some(effect_arg),
            timeline: timeline_opt,
            target,
            pseudo,
            last_timing,
        },
    );
    Ok(object.into())
}

fn start_idle_on_node(
    context: &mut Context,
    node: NodeId,
    pseudo: Option<PseudoElement>,
    keyframes: Arc<Keyframes>,
    timing: Timing,
) -> u32 {
    let base = crate::animation::cascaded(context, node);
    let (parent_node, html_node) = {
        let state = shared(context);
        let dom = &state.borrow().dom;
        (dom.parent(node), dom.html)
    };
    let parent_style = parent_node.map(|p| crate::animation::cascaded(context, p));
    let root = crate::animation::cascaded(context, html_node);
    let styler = shared(context).borrow_mut().styler();
    let viewport = crate::animation::frame_viewport(context, node);
    let surroundings = crate::css::Surroundings::new(&styler, root, viewport);
    shared(context).borrow_mut().animations.start_script_idle(
        node,
        pseudo,
        keyframes,
        base,
        parent_style.as_deref(),
        &surroundings,
        timing,
    )
}

/// A `finished` promise, and how to settle it. Cancelling rejects it, which is no mistake of a
/// page that never looks at it: it is marked handled.
fn pending(context: &mut Context) -> Pending {
    let (promise, resolvers) = JsPromise::new_pending(context);
    mark_handled(&promise, context);
    Pending {
        promise: promise.into(),
        resolve: resolvers.resolve,
        reject: resolvers.reject,
    }
}

/// The object that stands for animation `id`: the one a script already has, or a new one of the
/// class its kind is.
fn object_of(context: &mut Context, id: u32) -> JsObject {
    if let Some(object) = crate::animation::object_of(context, id) {
        return object;
    }
    let (class, target, pseudo, last_timing) = shared(context).borrow().animations.find(id).map_or(
        ("Animation", None, None, None),
        |running| {
            let cls = if running.is_script() {
                "Animation"
            } else if running.is_transition() {
                "CSSTransition"
            } else {
                "CSSAnimation"
            };
            (
                cls,
                Some(running.node),
                running.pseudo,
                Some(running.timing.clone()),
            )
        },
    );
    let prototype = crate::state::class_prototype(context, class);
    let object =
        verve::dom_events::host_target_in(prototype, TAG | u64::from(id), context.heap_mut());
    let finished = pending(context);
    shared(context).borrow_mut().animation_records.insert(
        id,
        AnimationRecord {
            object: object.downgrade(),
            held: Some(object.clone()),
            finished: Some(finished),
            outcome: None,
            ended_at: 0.,
            id_name: String::new(),
            effect: None,
            timeline: None,
            target,
            pseudo,
            last_timing,
        },
    );
    object
}

/// `element.getAnimations(options?)`: flushes pending style updates so freshly declared CSS
/// animations and transitions are immediately visible, then returns their `Animation` objects
/// in Web Animations composite order.
pub fn element_animations(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let node = node_of(this)?;
    let opts = arg(args, 0);
    let subtree = if opts.is_object() {
        get(&opts, "subtree", context)?.to_boolean()
    } else {
        false
    };
    if let Some(doc) = crate::Document::at(context) {
        doc.absorb();
    }
    let ids = {
        let state = shared(context);
        let state = state.borrow();
        state
            .animations
            .of_node_ordered(&state.dom, Some(node), subtree)
    };
    objects(ids, context)
}

/// `document.getAnimations()`: flushes pending style updates and returns all relevant animations
/// targeting connected elements in Web Animations composite order.
pub fn document_animations(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if let Some(doc) = crate::Document::at(context) {
        doc.absorb();
    }
    let ids = {
        let state = shared(context);
        let state = state.borrow();
        state.animations.of_node_ordered(&state.dom, None, true)
    };
    objects(ids, context)
}

/// The objects of the animations `ids`, as an array.
fn objects(ids: Vec<u32>, context: &mut Context) -> JsResult<JsValue> {
    let list = ids
        .into_iter()
        .map(|id| object_of(context, id).into())
        .collect();
    Ok(native::array(context, list))
}

/// How animation `id` stands: its state, how far in it is (`None` when idle), and how fast it
/// goes. An animation the store let go of — a transition that ended — is finished, unless it was
/// cancelled.
fn standing(context: &Context, id: u32) -> (PlayState, Option<f64>, f64) {
    let state = shared(context);
    let state = state.borrow();
    match state.animations.find(id) {
        Some(running) if running.state == PlayState::Idle => (PlayState::Idle, None, running.rate),
        Some(running) => (running.state, Some(running.time(state.now)), running.rate),
        None => {
            let record = state.animation_records.get(&id);
            let idle = record.is_some_and(|r| {
                r.outcome == Some(AnimationOutcome::Cancelled)
                    || (r.outcome.is_none() && r.target.is_none())
            });
            let ended = record.map_or(0., |r| r.ended_at);
            if idle {
                (PlayState::Idle, None, 1.)
            } else {
                (PlayState::Finished, Some(ended), 1.)
            }
        }
    }
}

/// Makes `finished` a new promise when the animation goes on after settling it, and holds the
/// object again until it does.
fn renew_finished(context: &mut Context, id: u32) {
    let settled = shared(context)
        .borrow()
        .animation_records
        .get(&id)
        .is_some_and(|record| record.outcome.is_some());
    if settled {
        let finished = pending(context);
        if let Some(record) = shared(context).borrow_mut().animation_records.get_mut(&id) {
            record.held = record.object.upgrade();
            (record.finished, record.outcome) = (Some(finished), None);
        }
    }
}

/// Delivers the events the call queued once the script that made it is done, so that a handler
/// set after `finish()` or `cancel()` still hears.
fn tell_later(context: &mut Context) {
    queue_microtask(context, "animation events", |_, _, cx| {
        crate::animation::flush_events(cx);
        Ok(JsValue::undefined())
    });
}

const METHODS: &[Method] = &[
    ("play", 0, |this, _, cx| {
        let id = id_of(this)?;
        shared(cx).borrow_mut().animations.play(id);
        renew_finished(cx, id);
        crate::animation::sync_overlay(cx);
        super::window::schedule_frame(cx);
        Ok(JsValue::undefined())
    }),
    ("pause", 0, |this, _, cx| {
        let id = id_of(this)?;
        shared(cx).borrow_mut().animations.pause(id);
        crate::animation::sync_overlay(cx);
        Ok(JsValue::undefined())
    }),
    ("cancel", 0, |this, _, cx| {
        let id = id_of(this)?;
        shared(cx).borrow_mut().animations.cancel(id);
        crate::animation::sync_overlay(cx);
        tell_later(cx);
        Ok(JsValue::undefined())
    }),
    ("finish", 0, |this, _, cx| {
        let id = id_of(this)?;
        let finishable = {
            let state = shared(cx);
            let mut state = state.borrow_mut();
            state.animations.find(id).is_none() || state.animations.finish(id)
        };
        if !finishable {
            return Err(verve::dom_events::exception(
                cx,
                "Cannot finish an animation with an infinite target effect.",
                "InvalidStateError",
            ));
        }
        crate::animation::sync_overlay(cx);
        tell_later(cx);
        Ok(JsValue::undefined())
    }),
    ("reverse", 0, |this, _, cx| {
        let id = id_of(this)?;
        let (_, _, rate) = standing(cx, id);
        {
            let state = shared(cx);
            let mut state = state.borrow_mut();
            state.animations.update_rate(id, -rate);
            state.animations.play(id);
        }
        renew_finished(cx, id);
        crate::animation::sync_overlay(cx);
        super::window::schedule_frame(cx);
        Ok(JsValue::undefined())
    }),
    ("updatePlaybackRate", 1, |this, args, cx| {
        let id = id_of(this)?;
        let rate = arg(args, 0).to_number(cx)?;
        shared(cx).borrow_mut().animations.update_rate(id, rate);
        crate::animation::sync_overlay(cx);
        Ok(JsValue::undefined())
    }),
    ("commitStyles", 0, |this, _, cx| {
        let id = id_of(this)?;
        let committed = shared(cx).borrow().animations.committed(id);
        if let Some((node, style)) = committed {
            with_dom(cx, |dom| {
                for (property, value) in &style {
                    dom.set_style(node, property, value);
                }
            });
        }
        Ok(JsValue::undefined())
    }),
    ("persist", 0, |_, _, cx| {
        Err(coded_error(
            cx,
            "Animation.persist() is not supported by Verve",
            "ERR_NOT_SUPPORTED",
        ))
    }),
];

const ACCESSORS: &[Accessor] = &[
    (
        "playState",
        Some(|this, _, cx| Ok(js_text(standing(cx, id_of(this)?).0.name()))),
        None,
    ),
    (
        "currentTime",
        Some(|this, _, cx| {
            Ok(standing(cx, id_of(this)?)
                .1
                .map_or_else(JsValue::null, JsValue::from))
        }),
        Some(|this, args, cx| {
            let id = id_of(this)?;
            let val = arg(args, 0);
            if val.is_null() || val.is_undefined() {
                shared(cx).borrow_mut().animations.cancel(id);
                crate::animation::sync_overlay(cx);
                return Ok(JsValue::undefined());
            }
            let time = val.to_number(cx)?;
            if time.is_finite() {
                shared(cx).borrow_mut().animations.seek(id, time);
                crate::animation::sync_overlay(cx);
                super::window::schedule_frame(cx);
            }
            Ok(JsValue::undefined())
        }),
    ),
    (
        "playbackRate",
        Some(|this, _, cx| Ok(standing(cx, id_of(this)?).2.into())),
        Some(|this, args, cx| {
            let id = id_of(this)?;
            let rate = arg(args, 0).to_number(cx)?;
            shared(cx).borrow_mut().animations.set_rate(id, rate);
            crate::animation::sync_overlay(cx);
            Ok(JsValue::undefined())
        }),
    ),
    (
        "startTime",
        Some(|this, _, cx| {
            let id = id_of(this)?;
            Ok(get_start_time(cx, id).map_or_else(JsValue::null, JsValue::from))
        }),
        Some(set_start_time),
    ),
    (
        "pending",
        Some(|this, _, cx| {
            let id = id_of(this)?;
            let is_pending = shared(cx)
                .borrow()
                .animations
                .find(id)
                .is_some_and(crate::css::Running::is_pending);
            Ok(is_pending.into())
        }),
        None,
    ),
    (
        "effect",
        Some(|this, _, cx| {
            let id = id_of(this)?;
            let existing = shared(cx)
                .borrow()
                .animation_records
                .get(&id)
                .and_then(|r| r.effect.clone());
            if let Some(effect) = existing {
                return Ok(effect);
            }
            let has_effect = {
                let state = shared(cx);
                let state = state.borrow();
                state.animations.find(id).is_some()
                    || state
                        .animation_records
                        .get(&id)
                        .is_some_and(|r| r.target.is_some())
            };
            if has_effect {
                let effect: JsValue = effect_object_of(cx, id).into();
                if let Some(record) = shared(cx).borrow_mut().animation_records.get_mut(&id) {
                    record.effect = Some(effect.clone());
                }
                return Ok(effect);
            }
            Ok(JsValue::null())
        }),
        Some(|this, args, cx| {
            let id = id_of(this)?;
            let val = arg(args, 0);
            if let Some(record) = shared(cx).borrow_mut().animation_records.get_mut(&id) {
                record.effect = (!val.is_null() && !val.is_undefined()).then_some(val);
            }
            Ok(JsValue::undefined())
        }),
    ),
    (
        "timeline",
        Some(|this, _, cx| {
            let id = id_of(this)?;
            let custom = shared(cx)
                .borrow()
                .animation_records
                .get(&id)
                .and_then(|r| r.timeline.clone());
            if let Some(val) = custom {
                return Ok(val);
            }
            let timeline = native::object(cx);
            super::set(&timeline, "currentTime", verve::now(cx), cx)?;
            Ok(timeline.into())
        }),
        Some(|this, args, cx| {
            let id = id_of(this)?;
            let val = arg(args, 0);
            if let Some(record) = shared(cx).borrow_mut().animation_records.get_mut(&id) {
                record.timeline = Some(val);
            }
            Ok(JsValue::undefined())
        }),
    ),
    (
        "id",
        Some(|this, _, cx| {
            let id = id_of(this)?;
            let name = shared(cx)
                .borrow()
                .animation_records
                .get(&id)
                .map(|r| r.id_name.clone())
                .unwrap_or_default();
            Ok(js_text(&name))
        }),
        Some(|this, args, cx| {
            let id = id_of(this)?;
            let name = text_of(&arg(args, 0), cx)?;
            if let Some(record) = shared(cx).borrow_mut().animation_records.get_mut(&id) {
                record.id_name = name;
            }
            Ok(JsValue::undefined())
        }),
    ),
    ("replaceState", Some(|_, _, _| Ok(js_text("active"))), None),
    ("finished", Some(|this, _, cx| finished(this, cx)), None),
    (
        "ready",
        Some(|this, _, cx| native::settled(Ok(this.clone()), cx)),
        None,
    ),
];

const NAME_OF_ANIMATION: &[Accessor] =
    &[("animationName", Some(|this, _, cx| named(this, cx)), None)];

const NAME_OF_TRANSITION: &[Accessor] = &[(
    "transitionProperty",
    Some(|this, _, cx| named(this, cx)),
    None,
)];

/// Returns the resolved `startTime` on the document timeline, or `None` when held/idle.
fn get_start_time(context: &Context, id: u32) -> Option<f64> {
    let state = shared(context);
    let state = state.borrow();
    let r = state.animations.find(id)?;
    if r.state == PlayState::Idle || r.hold.is_some() {
        return None;
    }
    let anchor = r.start?;
    if r.rate != 0. {
        Some(anchor - r.offset / r.rate)
    } else {
        Some(anchor)
    }
}

/// Implements the `Animation.prototype.startTime` setter per Web Animations Level 1.
fn set_start_time(this: &JsValue, args: &[JsValue], cx: &mut Context) -> JsResult<JsValue> {
    let id = id_of(this)?;
    let val = arg(args, 0);
    if val.is_null() || val.is_undefined() {
        let state = shared(cx);
        let mut state = state.borrow_mut();
        let now = state.now;
        if let Some(r) = state.animations.find_mut(id)
            && r.state == PlayState::Running
        {
            (r.hold, r.start, r.state) = (Some(r.time(now)), None, PlayState::Paused);
        }
        return Ok(JsValue::undefined());
    }
    let start = val.to_number(cx)?;
    if !start.is_finite() {
        return Ok(JsValue::undefined());
    }
    let resumed = {
        let state = shared(cx);
        let mut state = state.borrow_mut();
        if let Some(r) = state.animations.find_mut(id) {
            let was_running = r.state == PlayState::Running;
            r.start = Some(start);
            r.offset = 0.;
            r.hold = None;
            if r.state != PlayState::Running {
                r.state = PlayState::Running;
            }
            !was_running
        } else {
            false
        }
    };
    if resumed {
        renew_finished(cx, id);
        super::window::schedule_frame(cx);
    }
    crate::animation::sync_overlay(cx);
    Ok(JsValue::undefined())
}

/// The name a CSS animation or transition goes by, while the store still holds it.
fn named(this: &JsValue, context: &mut Context) -> JsResult<JsValue> {
    let id = id_of(this)?;
    let state = shared(context);
    let state = state.borrow();
    Ok(state
        .animations
        .find(id)
        .map_or_else(JsValue::undefined, |running| js_text(running.name())))
}

/// The promise `finished` answers: the one that waits, or — once it was settled and the record
/// let go of it — one that already is, resolved or rejected as it was.
fn finished(this: &JsValue, context: &mut Context) -> JsResult<JsValue> {
    let id = id_of(this)?;
    let (waiting, outcome) = {
        let state = shared(context);
        let state = state.borrow();
        let record = state.animation_records.get(&id);
        (
            record.and_then(|r| r.finished.as_ref().map(|p| p.promise.clone())),
            record.and_then(|r| r.outcome),
        )
    };
    if let Some(promise) = waiting {
        return Ok(promise.into());
    }
    if outcome == Some(AnimationOutcome::Cancelled) {
        let error =
            verve::dom_events::exception(context, "The animation was aborted", "AbortError");
        let rejected = native::settled(Err(error), context)?;
        if let Some(object) = rejected
            .as_object()
            .and_then(|o| JsPromise::from_object(o).ok())
        {
            mark_handled(&object, context);
        }
        return Ok(rejected);
    }
    native::settled(Ok(this.clone()), context)
}

/// `element.animate(keyframes, options)`: an animation on the document's timeline, driven by
/// the same frames as a transition, whose `finished` settles when it ends.
pub fn animate_element(
    this: &JsValue,
    args: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let node = node_of(this)?;
    let keyframes = keyframes_from(&arg(args, 0), context)?;
    let options = arg(args, 1);
    let timing = timing_from(&options, context)?;
    let id_name = if options.is_object() {
        match get(&options, "id", context)? {
            v if !v.is_undefined() && !v.is_null() => Some(text_of(&v, context)?),
            _ => None,
        }
    } else {
        None
    };
    let base = crate::animation::cascaded(context, node);
    let (parent_node, html_node) = {
        let state = shared(context);
        let dom = &state.borrow().dom;
        (dom.parent(node), dom.html)
    };
    let parent_style = parent_node.map(|p| crate::animation::cascaded(context, p));
    let root = crate::animation::cascaded(context, html_node);
    let styler = shared(context).borrow_mut().styler();
    let viewport = crate::animation::frame_viewport(context, node);
    let surroundings = crate::css::Surroundings::new(&styler, root, viewport);
    let id = shared(context).borrow_mut().animations.start_script(
        node,
        Arc::new(keyframes),
        base,
        parent_style.as_deref(),
        &surroundings,
        timing,
    );
    let object = object_of(context, id);
    if let Some(name) = id_name
        && let Some(rec) = shared(context).borrow_mut().animation_records.get_mut(&id)
    {
        rec.id_name = name;
    }
    crate::animation::sync_overlay(context);
    super::window::schedule_frame(context);
    Ok(object.into())
}

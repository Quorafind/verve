//! `Animation` (Web Animations 1) and its two CSS subclasses, `CSSAnimation` and
//! `CSSTransition`: what `element.animate()` returns and `getAnimations()` lists, an
//! `EventTarget` that stands for one animation of the document's store.
//!
//! The object is a host target numbered with [`TAG`] and the animation's id, so nothing of it is
//! a property a script can see; what a script may ask of it — its state, its time, its
//! `finished` promise — is read from the store when asked, and what it may tell it to do
//! (`play`, `pause`, `reverse`, `finish`, `cancel`, `commitStyles`) is done to that one
//! animation. `persist()` is not supported and says so.
//!
//! Its classes are made by `webidl_class` of `bind/mod.rs`, which registers them in the
//! document's table as `verve::native::class` does not; everything else comes from
//! `verve::native`.

use std::sync::Arc;

use boa_engine::object::builtins::JsPromise;
use boa_engine::{Context, JsObject, JsResult, JsValue, NativeFunction};
use verve::native::{
    self, arg, coded_error, get, illegal_constructor, js_text, list_of, text_of, type_error,
};

use super::node::with_dom;
use super::{Accessor, Method, WebIdlClass, node_of, queue_microtask, webidl_class};
use crate::css::{
    AnimationOutcome, Composite, Declaration, Direction, Easing, Fill, Keyframes, PlayState, Timing,
};
use crate::state::{AnimationRecord, Pending, shared};

/// What distinguishes an animation's number among host targets, as a node's does: `NODE_TAG`
/// is bit 40 in `bind/node.rs`, this is bit 41.
const TAG: u64 = 1 << 41;
/// Host target tag for `KeyframeEffect` objects referencing an animation by id.
const EFFECT_TAG: u64 = 1 << 42;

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
        spec("Animation", Some("EventTarget"), METHODS, ACCESSORS),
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
        spec(
            "KeyframeEffect",
            Some("AnimationEffect"),
            KEYFRAME_EFFECT_METHODS,
            KEYFRAME_EFFECT_ACCESSORS,
        ),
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

/// The animation id referenced by an `AnimationEffect` / `KeyframeEffect`.
fn effect_id_of(this: &JsValue) -> JsResult<u32> {
    this.as_object()
        .and_then(|object| verve::dom_events::host_id(&object))
        .filter(|host| host & EFFECT_TAG != 0)
        .map(|host| (host & !EFFECT_TAG) as u32)
        .ok_or_else(|| type_error("Illegal invocation: not an AnimationEffect"))
}

/// Creates a `KeyframeEffect` wrapper bound to animation `id`.
fn effect_object_of(context: &mut Context, id: u32) -> JsObject {
    let prototype = crate::state::class_prototype(context, "KeyframeEffect");
    verve::dom_events::host_target_in(prototype, EFFECT_TAG | u64::from(id), context.heap_mut())
}

/// Gives `promise` a handler that does nothing, so that its rejection is not reported as one
/// nobody handled. The promise `catch` returns is of no use to anyone, so it is dropped.
fn mark_handled(promise: &JsPromise, context: &mut Context) {
    let realm = context.realm().clone();
    let ignore = NativeFunction::from_fn_ptr(|_, _, _| Ok(JsValue::undefined()))
        .to_js_function_in(&realm, context.heap_mut());
    let _ = promise.catch(ignore, context);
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

/// `element.getAnimations()`: flushes pending style updates so freshly declared CSS animations
/// and transitions are immediately visible, then returns their `Animation` objects.
pub fn element_animations(
    this: &JsValue,
    _: &[JsValue],
    context: &mut Context,
) -> JsResult<JsValue> {
    let node = node_of(this)?;
    if let Some(doc) = crate::Document::at(context) {
        doc.absorb();
    }
    let ids = shared(context).borrow().animations.of_node(Some(node));
    objects(ids, context)
}

/// `document.getAnimations()`: flushes pending style updates and returns all running animations.
pub fn document_animations(_: &JsValue, _: &[JsValue], context: &mut Context) -> JsResult<JsValue> {
    if let Some(doc) = crate::Document::at(context) {
        doc.absorb();
    }
    let ids = shared(context).borrow().animations.of_node(None);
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
            let idle = record.is_some_and(|r| r.outcome == Some(AnimationOutcome::Cancelled));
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

const EFFECT_METHODS: &[Method] = &[
    ("getTiming", 0, |this, _, cx| {
        let id = effect_id_of(this)?;
        let timing = {
            let state = shared(cx);
            let state = state.borrow();
            state
                .animations
                .find(id)
                .map(|r| r.timing.clone())
                .or_else(|| {
                    state
                        .animation_records
                        .get(&id)
                        .and_then(|r| r.last_timing.clone())
                })
                .unwrap_or_default()
        };
        build_timing_object(&timing, cx)
    }),
    ("getComputedTiming", 0, |this, _, cx| {
        let id = effect_id_of(this)?;
        let (timing, local) = {
            let state = shared(cx);
            let state = state.borrow();
            match state.animations.find(id) {
                Some(r) => {
                    let local = (r.state != PlayState::Idle).then(|| r.time(state.now));
                    (r.timing.clone(), local)
                }
                None => {
                    let rec = state.animation_records.get(&id);
                    let t = rec.and_then(|r| r.last_timing.clone()).unwrap_or_default();
                    let local = rec.and_then(|r| {
                        (r.outcome != Some(AnimationOutcome::Cancelled)).then_some(r.ended_at)
                    });
                    (t, local)
                }
            }
        };
        let obj = build_timing_object(&timing, cx)?;
        let Some(js_obj) = obj.as_object() else {
            return Ok(obj);
        };
        let active = timing.active();
        let end_time = timing.end();
        let progress = local.and_then(|t| timing.progress(t).map(f64::from));
        let cur_iter = local.and_then(|t| {
            progress?;
            if timing.duration <= 0. || !timing.duration.is_finite() || t < timing.delay {
                Some(timing.iteration_start.floor())
            } else {
                let raw = timing.iteration_start + ((t - timing.delay) / timing.duration).max(0.);
                if raw >= timing.iteration_start + timing.iterations {
                    Some(
                        (timing.iteration_start + timing.iterations - 1.)
                            .max(0.)
                            .floor(),
                    )
                } else {
                    Some(raw.floor())
                }
            }
        });
        super::set(&js_obj, "endTime", end_time, cx)?;
        super::set(&js_obj, "activeDuration", active, cx)?;
        super::set(
            &js_obj,
            "localTime",
            local.map_or_else(JsValue::null, JsValue::from),
            cx,
        )?;
        super::set(
            &js_obj,
            "progress",
            progress.map_or_else(JsValue::null, JsValue::from),
            cx,
        )?;
        super::set(
            &js_obj,
            "currentIteration",
            cur_iter.map_or_else(JsValue::null, JsValue::from),
            cx,
        )?;
        Ok(js_obj.into())
    }),
    ("updateTiming", 0, |this, args, cx| {
        let id = effect_id_of(this)?;
        let opts = arg(args, 0);
        if !opts.is_object() {
            return Ok(JsValue::undefined());
        }
        let mut timing = shared(cx)
            .borrow()
            .animations
            .find(id)
            .map(|r| r.timing.clone())
            .unwrap_or_default();
        merge_timing_options(&mut timing, &opts, cx)?;
        if let Some(r) = shared(cx).borrow_mut().animations.find_mut(id) {
            r.timing = timing.clone();
        }
        if let Some(rec) = shared(cx).borrow_mut().animation_records.get_mut(&id) {
            rec.last_timing = Some(timing);
        }
        crate::animation::sync_overlay(cx);
        Ok(JsValue::undefined())
    }),
];

const KEYFRAME_EFFECT_METHODS: &[Method] = &[
    ("getKeyframes", 0, |this, _, cx| {
        let id = effect_id_of(this)?;
        let frames = shared(cx)
            .borrow()
            .animations
            .find(id)
            .map(|r| r.keyframes_snapshot())
            .unwrap_or_default();
        let mut out = Vec::with_capacity(frames.len());
        for (offset, decls, easing, composite) in frames {
            let obj = native::object(cx);
            super::set(&obj, "offset", f64::from(offset), cx)?;
            super::set(&obj, "computedOffset", f64::from(offset), cx)?;
            super::set(
                &obj,
                "easing",
                js_text(easing.as_deref().unwrap_or("linear")),
                cx,
            )?;
            super::set(
                &obj,
                "composite",
                js_text(composite.map_or("auto", Composite::name)),
                cx,
            )?;
            for (prop, val) in decls {
                let key = if prop.starts_with("--") {
                    prop
                } else {
                    crate::dom::camel_name(&prop)
                };
                super::set(&obj, &key, js_text(&val), cx)?;
            }
            out.push(obj.into());
        }
        Ok(native::array(cx, out))
    }),
    ("setKeyframes", 1, |this, args, cx| {
        let id = effect_id_of(this)?;
        let val = arg(args, 0);
        let kf = if val.is_null_or_undefined() {
            Keyframes::default()
        } else {
            keyframes_from(&val, cx)?
        };
        if let Some(r) = shared(cx).borrow_mut().animations.find_mut(id) {
            r.set_keyframes(Arc::new(kf));
        }
        crate::animation::sync_overlay(cx);
        Ok(JsValue::undefined())
    }),
];

const KEYFRAME_EFFECT_ACCESSORS: &[Accessor] = &[
    (
        "target",
        Some(|this, _, cx| {
            let id = effect_id_of(this)?;
            let node = {
                let state = shared(cx);
                let state = state.borrow();
                state
                    .animations
                    .find(id)
                    .map(|r| r.node)
                    .or_else(|| state.animation_records.get(&id).and_then(|r| r.target))
            };
            Ok(node.map_or_else(JsValue::null, |n| super::node::wrap(cx, n)))
        }),
        None,
    ),
    (
        "pseudoElement",
        Some(|this, _, cx| {
            let id = effect_id_of(this)?;
            let pseudo = {
                let state = shared(cx);
                let state = state.borrow();
                state
                    .animations
                    .find(id)
                    .and_then(|r| r.pseudo_text())
                    .or_else(|| {
                        state
                            .animation_records
                            .get(&id)
                            .and_then(|r| r.pseudo)
                            .and_then(|p| match p {
                                crate::css::PseudoElement::Before => Some("::before"),
                                crate::css::PseudoElement::After => Some("::after"),
                                _ => None,
                            })
                    })
            };
            Ok(pseudo.map_or_else(JsValue::null, js_text))
        }),
        None,
    ),
    (
        "composite",
        Some(|this, _, cx| {
            let id = effect_id_of(this)?;
            let name = shared(cx)
                .borrow()
                .animations
                .find(id)
                .map_or("replace", |r| r.timing.composite.name());
            Ok(js_text(name))
        }),
        Some(|this, args, cx| {
            let id = effect_id_of(this)?;
            let val = text_of(&arg(args, 0), cx)?;
            if let Some(r) = shared(cx).borrow_mut().animations.find_mut(id) {
                r.timing.composite = Composite::from_name(&val);
            }
            crate::animation::sync_overlay(cx);
            Ok(JsValue::undefined())
        }),
    ),
];

fn build_timing_object(timing: &Timing, cx: &mut Context) -> JsResult<JsValue> {
    let obj = native::object(cx);
    super::set(&obj, "delay", timing.delay, cx)?;
    super::set(&obj, "endDelay", timing.end_delay, cx)?;
    super::set(&obj, "fill", js_text(timing.fill.name()), cx)?;
    super::set(&obj, "iterationStart", timing.iteration_start, cx)?;
    super::set(&obj, "iterations", timing.iterations, cx)?;
    super::set(&obj, "duration", timing.duration, cx)?;
    super::set(&obj, "direction", js_text(timing.direction.name()), cx)?;
    super::set(&obj, "easing", js_text(&timing.easing.as_css()), cx)?;
    Ok(obj.into())
}

fn merge_timing_options(timing: &mut Timing, options: &JsValue, cx: &mut Context) -> JsResult<()> {
    let read_opt = |key: &str, cx: &mut Context| -> JsResult<Option<f64>> {
        let v = get(options, key, cx)?;
        if v.is_undefined() || v.is_null() {
            return Ok(None);
        }
        if v.is_string() {
            return Ok(Some(0.));
        }
        Ok(Some(v.to_number(cx)?))
    };
    if let Some(d) = read_opt("duration", cx)? {
        timing.duration = d.max(0.);
    }
    if let Some(d) = read_opt("delay", cx)? {
        timing.delay = d;
    }
    if let Some(d) = read_opt("endDelay", cx)? {
        timing.end_delay = d;
    }
    if let Some(s) = read_opt("iterationStart", cx)? {
        timing.iteration_start = s.max(0.);
    }
    if let Some(i) = read_opt("iterations", cx)? {
        timing.iterations = i.max(0.);
    }
    for (key, setter) in [
        (
            "easing",
            (|t: &mut Timing, s: &str| t.easing = Easing::parse(s)) as fn(&mut Timing, &str),
        ),
        ("direction", |t, s| t.direction = Direction::from_name(s)),
        ("fill", |t, s| t.fill = Fill::from_name(s)),
    ] {
        let v = get(options, key, cx)?;
        if v.is_string() {
            setter(timing, &text_of(&v, cx)?);
        }
    }
    Ok(())
}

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

/// The names that are no property of a keyframe.
const NOT_PROPERTIES: [&str; 3] = ["offset", "easing", "composite"];

/// The keyframes `animate()` was given: an array of objects, each with the offset it says or
/// one spread evenly; or one object of arrays, `{ opacity: [0, 1] }`, each property's values
/// spread evenly on their own.
fn keyframes_from(value: &JsValue, context: &mut Context) -> JsResult<Keyframes> {
    let object = value
        .as_object()
        .ok_or_else(|| type_error("keyframes must be an array or an object"))?;
    let mut frames = Vec::new();
    if object.is_array() {
        let list = list_of(value, context)?;
        for (at, frame) in list.iter().enumerate() {
            let offset = match get(frame, "offset", context)? {
                said if said.is_undefined() || said.is_null() => spread(at, list.len()),
                said => said.to_number(context)? as f32,
            };
            let composite = composite_of(frame, context)?;
            let mut declarations = Vec::new();
            for name in properties(frame, context)? {
                let written = get(frame, &name, context)?;
                declarations.push(declaration(&name, &written, context)?);
            }
            frames.push((offset, declarations, easing_of(frame, context)?, composite));
        }
    } else {
        let composites: Vec<Option<Composite>> = match get(value, "composite", context)? {
            said if said.is_undefined() || said.is_null() => Vec::new(),
            said if said.as_object().is_some_and(|o| o.is_array()) => list_of(&said, context)?
                .iter()
                .map(|v| {
                    if v.is_string() {
                        Ok(Composite::from_keyframe_name(&text_of(v, context)?))
                    } else {
                        Ok(None)
                    }
                })
                .collect::<JsResult<Vec<_>>>()?,
            said if said.is_string() => {
                vec![Composite::from_keyframe_name(&text_of(&said, context)?)]
            }
            _ => Vec::new(),
        };
        for name in properties(value, context)? {
            let written = get(value, &name, context)?;
            let values = match written.as_object().filter(|o| o.is_array()) {
                Some(_) => list_of(&written, context)?,
                None => vec![written],
            };
            for (at, written) in values.iter().enumerate() {
                let declaration = declaration(&name, written, context)?;
                let comp = if composites.is_empty() {
                    None
                } else {
                    composites[at % composites.len()]
                };
                frames.push((spread(at, values.len()), vec![declaration], None, comp));
            }
        }
    }
    Ok(Keyframes::from_frames_with_composite(frames))
}

fn composite_of(frame: &JsValue, context: &mut Context) -> JsResult<Option<Composite>> {
    match get(frame, "composite", context)? {
        said if said.is_string() => Ok(Composite::from_keyframe_name(&text_of(&said, context)?)),
        _ => Ok(None),
    }
}

/// The easing a keyframe moves on to the next with, if it says one.
fn easing_of(frame: &JsValue, context: &mut Context) -> JsResult<Option<Easing>> {
    match get(frame, "easing", context)? {
        said if said.is_string() => Ok(Some(Easing::parse(&text_of(&said, context)?))),
        _ => Ok(None),
    }
}

/// Where the `at`th of `count` values falls when nothing says: evenly, the last at the end.
fn spread(at: usize, count: usize) -> f32 {
    if count > 1 {
        at as f32 / (count - 1) as f32
    } else {
        1.
    }
}

/// The names of the properties an object of keyframe values sets.
fn properties(object: &JsValue, context: &mut Context) -> JsResult<Vec<String>> {
    let Some(object) = object.as_object() else {
        return Ok(Vec::new());
    };
    Ok(object
        .own_property_keys(context)?
        .into_iter()
        .map(|key| key.to_string())
        .filter(|name| !NOT_PROPERTIES.contains(&name.as_str()))
        .collect())
}

fn declaration(name: &str, written: &JsValue, context: &mut Context) -> JsResult<Declaration> {
    Ok(Declaration {
        name: if name.contains('-') {
            name.to_owned()
        } else {
            crate::dom::css_name(name)
        },
        value: text_of(written, context)?,
        important: false,
    })
}

/// The timing `animate()` was given: a duration alone, or an object of the options.
fn timing_from(options: &JsValue, context: &mut Context) -> JsResult<Timing> {
    let mut timing = Timing::default();
    if let Some(duration) = options.as_number() {
        timing.duration = duration;
        return Ok(timing);
    }
    let read = |key: &str, default: f64, context: &mut Context| -> JsResult<f64> {
        match get(options, key, context)? {
            value if value.is_undefined() || value.is_null() => Ok(default),
            // `duration: 'auto'` is no time at all.
            value if value.is_string() => Ok(default),
            value => value.to_number(context),
        }
    };
    timing.duration = read("duration", 0., context)?;
    timing.delay = read("delay", 0., context)?;
    timing.end_delay = read("endDelay", 0., context)?;
    timing.iteration_start = read("iterationStart", 0., context)?.max(0.);
    timing.iterations = read("iterations", 1., context)?;
    let word = |key: &str, context: &mut Context| -> JsResult<Option<String>> {
        match get(options, key, context)? {
            value if value.is_string() => Ok(Some(text_of(&value, context)?)),
            _ => Ok(None),
        }
    };
    if let Some(easing) = word("easing", context)? {
        timing.easing = Easing::parse(&easing);
    }
    if let Some(direction) = word("direction", context)? {
        timing.direction = Direction::from_name(&direction);
    }
    if let Some(fill) = word("fill", context)? {
        timing.fill = Fill::from_name(&fill);
    }
    if let Some(composite) = word("composite", context)? {
        timing.composite = Composite::from_name(&composite);
    }
    Ok(timing)
}

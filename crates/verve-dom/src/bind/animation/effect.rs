//! `AnimationEffect` and `KeyframeEffect` Web Animations Level 1 bindings: constructor,
//! keyframe parsing/validation, `getKeyframes()` / `setKeyframes()`, and timing helpers.

use std::sync::Arc;

use boa_engine::{Context, JsObject, JsResult, JsValue};
use verve::native::{self, arg, get, js_text, list_of, text_of, type_error};

use crate::bind::{Accessor, Method, dom_error, node_of};
use crate::css::{
    AnimationOutcome, Composite, Declaration, Direction, Easing, Fill, Keyframes, PlayState,
    PseudoElement, Timing,
};
use crate::state::{KeyframeEffectRecord, State, shared};

/// Host target tag for `KeyframeEffect` objects referencing an animation by id.
pub(super) const EFFECT_TAG: u64 = 1 << 42;
/// Host target tag for script-constructed `KeyframeEffect` records (`new KeyframeEffect(...)`).
pub(super) const STANDALONE_EFFECT_TAG: u64 = 1 << 43;

/// Identifies whether a `KeyframeEffect` handle backs an animation directly or a standalone record.
#[derive(Clone, Copy)]
pub(super) enum EffectHandle {
    Animation(u32),
    Standalone(u32),
}

/// The effect handle referenced by an `AnimationEffect` / `KeyframeEffect`.
pub(super) fn effect_handle_of(this: &JsValue) -> JsResult<EffectHandle> {
    let host = this
        .as_object()
        .and_then(|object| verve::dom_events::host_id(&object))
        .ok_or_else(|| type_error("Illegal invocation: not an AnimationEffect"))?;
    if host & EFFECT_TAG != 0 {
        Ok(EffectHandle::Animation((host & !EFFECT_TAG) as u32))
    } else if host & STANDALONE_EFFECT_TAG != 0 {
        Ok(EffectHandle::Standalone(
            (host & !STANDALONE_EFFECT_TAG) as u32,
        ))
    } else {
        Err(type_error("Illegal invocation: not an AnimationEffect"))
    }
}

/// Resolves the animation id attached to `handle`, if any.
pub(super) fn attached_animation_id(state: &State, handle: EffectHandle) -> Option<u32> {
    match handle {
        EffectHandle::Animation(id) => Some(id),
        EffectHandle::Standalone(eid) => state.keyframe_effects.get(&eid).and_then(|e| e.animation),
    }
}

/// Creates a `KeyframeEffect` wrapper bound to animation `id`.
pub(super) fn effect_object_of(context: &mut Context, id: u32) -> JsObject {
    let prototype = crate::state::class_prototype(context, "KeyframeEffect");
    verve::dom_events::host_target_in(prototype, EFFECT_TAG | u64::from(id), context.heap_mut())
}

/// Creates a standalone `KeyframeEffect` wrapper backed by `state.keyframe_effects[eid]`.
fn standalone_effect_object(context: &mut Context, record: KeyframeEffectRecord) -> JsObject {
    let eid = {
        let state = shared(context);
        let mut state = state.borrow_mut();
        let id = state.next_effect_id;
        state.next_effect_id = state.next_effect_id.wrapping_add(1).max(1);
        state.keyframe_effects.insert(id, record);
        id
    };
    let prototype = crate::state::class_prototype(context, "KeyframeEffect");
    verve::dom_events::host_target_in(
        prototype,
        STANDALONE_EFFECT_TAG | u64::from(eid),
        context.heap_mut(),
    )
}

/// Parses a `pseudoElement` option/setter string per Web Animations 1 §6.9.
fn parse_pseudo_element(value: &JsValue, cx: &mut Context) -> JsResult<Option<PseudoElement>> {
    if value.is_undefined() || value.is_null() {
        return Ok(None);
    }
    let text = text_of(value, cx)?;
    if text.is_empty() {
        return Ok(None);
    }
    if !text.starts_with(':') {
        return Err(dom_error(
            cx,
            &format!("Failed to parse pseudoElement '{text}': must start with ':'"),
            "SyntaxError",
        ));
    }
    let normalized = text.to_ascii_lowercase();
    match normalized.as_str() {
        ":before" | "::before" => Ok(Some(PseudoElement::Before)),
        ":after" | "::after" => Ok(Some(PseudoElement::After)),
        _ => Ok(None),
    }
}

fn copy_effect(state: &State, source_handle: EffectHandle) -> JsResult<KeyframeEffectRecord> {
    Ok(match source_handle {
        EffectHandle::Standalone(eid) => {
            let src = state
                .keyframe_effects
                .get(&eid)
                .ok_or_else(|| type_error("Invalid KeyframeEffect source"))?;
            KeyframeEffectRecord {
                target: src.target,
                pseudo: src.pseudo,
                keyframes: Arc::clone(&src.keyframes),
                timing: src.timing.clone(),
                iteration_composite: src.iteration_composite.clone(),
                animation: None,
            }
        }
        EffectHandle::Animation(id) => {
            let (target, pseudo, keyframes, timing) = if let Some(r) = state.animations.find(id) {
                let kf = keyframes_from_snapshot(r.keyframes_snapshot());
                (Some(r.node), r.pseudo, Arc::new(kf), r.timing.clone())
            } else {
                let rec = state.animation_records.get(&id);
                (
                    rec.and_then(|r| r.target),
                    rec.and_then(|r| r.pseudo),
                    Arc::default(),
                    rec.and_then(|r| r.last_timing.clone()).unwrap_or_default(),
                )
            };
            KeyframeEffectRecord {
                target,
                pseudo,
                keyframes,
                timing,
                iteration_composite: "replace".to_owned(),
                animation: None,
            }
        }
    })
}

/// `new KeyframeEffect(target, keyframes, options)` and `new KeyframeEffect(source)`.
pub(super) fn construct_keyframe_effect(
    _: &JsValue,
    args: &[JsValue],
    cx: &mut Context,
) -> JsResult<JsValue> {
    let first = arg(args, 0);
    if args.len() == 1
        && let Ok(source_handle) = effect_handle_of(&first)
    {
        let record = copy_effect(&shared(cx).borrow(), source_handle)?;
        return Ok(standalone_effect_object(cx, record).into());
    }

    let target = if first.is_null() || first.is_undefined() {
        None
    } else {
        let id = node_of(&first)?;
        let is_el = shared(cx)
            .borrow()
            .dom
            .get(id)
            .is_some_and(|n| n.is_element());
        if !is_el {
            return Err(type_error(
                "KeyframeEffect target must be an Element or null",
            ));
        }
        Some(id)
    };
    let kf_val = arg(args, 1);
    let keyframes = if kf_val.is_null() || kf_val.is_undefined() {
        Keyframes::default()
    } else {
        keyframes_from(&kf_val, cx)?
    };
    let opts = arg(args, 2);
    let timing = if opts.is_undefined() || opts.is_null() {
        Timing::default()
    } else {
        timing_from(&opts, cx)?
    };
    let pseudo = if opts.is_object() {
        let raw = get(&opts, "pseudoElement", cx)?;
        parse_pseudo_element(&raw, cx)?
    } else {
        None
    };
    let iteration_composite = if opts.is_object() {
        match get(&opts, "iterationComposite", cx)? {
            v if v.is_string() => {
                let s = text_of(&v, cx)?;
                if s == "accumulate" {
                    "accumulate".to_owned()
                } else {
                    "replace".to_owned()
                }
            }
            _ => "replace".to_owned(),
        }
    } else {
        "replace".to_owned()
    };
    let record = KeyframeEffectRecord {
        target,
        pseudo,
        keyframes: Arc::new(keyframes),
        timing,
        iteration_composite,
        animation: None,
    };
    Ok(standalone_effect_object(cx, record).into())
}

type KeyframeSnapshot = (
    Option<f64>,
    f64,
    Vec<(String, String)>,
    Option<String>,
    Option<Composite>,
);

pub(super) fn keyframes_from_snapshot(snap: Vec<KeyframeSnapshot>) -> Keyframes {
    Keyframes::from_indexed_frames(
        snap.into_iter()
            .map(|(spec, comp, decls, easing, c)| {
                (
                    spec,
                    comp,
                    decls
                        .into_iter()
                        .map(|(name, value)| Declaration {
                            name,
                            value,
                            important: false,
                        })
                        .collect(),
                    easing.map(|e| Easing::parse(&e)),
                    c,
                )
            })
            .collect(),
    )
}

pub(super) const EFFECT_METHODS: &[Method] = &[
    ("getTiming", 0, |this, _, cx| {
        let handle = effect_handle_of(this)?;
        let timing = {
            let state = shared(cx);
            let state = state.borrow();
            match handle {
                EffectHandle::Standalone(eid) => state
                    .keyframe_effects
                    .get(&eid)
                    .map(|e| {
                        e.animation
                            .and_then(|aid| state.animations.find(aid).map(|r| r.timing.clone()))
                            .unwrap_or_else(|| e.timing.clone())
                    })
                    .unwrap_or_default(),
                EffectHandle::Animation(id) => state
                    .animations
                    .find(id)
                    .map(|r| r.timing.clone())
                    .or_else(|| {
                        state
                            .animation_records
                            .get(&id)
                            .and_then(|r| r.last_timing.clone())
                    })
                    .unwrap_or_default(),
            }
        };
        build_timing_object(&timing, cx)
    }),
    ("getComputedTiming", 0, |this, _, cx| {
        let handle = effect_handle_of(this)?;
        let (timing, local) = {
            let state = shared(cx);
            let state = state.borrow();
            match attached_animation_id(&state, handle) {
                Some(id) => match state.animations.find(id) {
                    Some(r) => {
                        let local = (r.state != PlayState::Idle).then(|| r.time(state.now));
                        (r.timing.clone(), local)
                    }
                    None => {
                        let rec = state.animation_records.get(&id);
                        let t = rec.and_then(|r| r.last_timing.clone()).unwrap_or_default();
                        let local = rec.and_then(|r| {
                            (r.outcome != Some(AnimationOutcome::Cancelled)
                                && (r.outcome.is_some() || r.target.is_some()))
                            .then_some(r.ended_at)
                        });
                        (t, local)
                    }
                },
                None => match handle {
                    EffectHandle::Standalone(eid) => (
                        state
                            .keyframe_effects
                            .get(&eid)
                            .map(|e| e.timing.clone())
                            .unwrap_or_default(),
                        None,
                    ),
                    EffectHandle::Animation(_) => (Timing::default(), None),
                },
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
        crate::bind::set(&js_obj, "endTime", end_time, cx)?;
        crate::bind::set(&js_obj, "activeDuration", active, cx)?;
        crate::bind::set(
            &js_obj,
            "localTime",
            local.map_or_else(JsValue::null, JsValue::from),
            cx,
        )?;
        crate::bind::set(
            &js_obj,
            "progress",
            progress.map_or_else(JsValue::null, JsValue::from),
            cx,
        )?;
        crate::bind::set(
            &js_obj,
            "currentIteration",
            cur_iter.map_or_else(JsValue::null, JsValue::from),
            cx,
        )?;
        Ok(js_obj.into())
    }),
    ("updateTiming", 0, |this, args, cx| {
        let handle = effect_handle_of(this)?;
        let opts = arg(args, 0);
        if !opts.is_object() {
            return Ok(JsValue::undefined());
        }
        let mut timing = {
            let state = shared(cx);
            let state = state.borrow();
            attached_animation_id(&state, handle)
                .and_then(|id| state.animations.find(id).map(|r| r.timing.clone()))
                .or_else(|| match handle {
                    EffectHandle::Standalone(eid) => {
                        state.keyframe_effects.get(&eid).map(|e| e.timing.clone())
                    }
                    EffectHandle::Animation(_) => None,
                })
                .unwrap_or_default()
        };
        merge_timing_options(&mut timing, &opts, cx)?;
        {
            let state = shared(cx);
            let mut state = state.borrow_mut();
            if let EffectHandle::Standalone(eid) = handle
                && let Some(e) = state.keyframe_effects.get_mut(&eid)
            {
                e.timing = timing.clone();
            }
            if let Some(id) = attached_animation_id(&state, handle) {
                if let Some(r) = state.animations.find_mut(id) {
                    r.timing = timing.clone();
                }
                if let Some(rec) = state.animation_records.get_mut(&id) {
                    rec.last_timing = Some(timing);
                }
            }
        }
        crate::animation::sync_overlay(cx);
        Ok(JsValue::undefined())
    }),
];

pub(super) const KEYFRAME_EFFECT_METHODS: &[Method] = &[
    ("getKeyframes", 0, |this, _, cx| {
        let handle = effect_handle_of(this)?;
        let frames = {
            let state = shared(cx);
            let state = state.borrow();
            match handle {
                EffectHandle::Standalone(eid) => state
                    .keyframe_effects
                    .get(&eid)
                    .map(|e| {
                        e.animation
                            .and_then(|id| {
                                state.animations.find(id).map(|r| r.keyframes_snapshot())
                            })
                            .unwrap_or_else(|| e.keyframes.raw_frames())
                    })
                    .unwrap_or_default(),
                EffectHandle::Animation(id) => state
                    .animations
                    .find(id)
                    .map(|r| r.keyframes_snapshot())
                    .unwrap_or_default(),
            }
        };
        let mut out = Vec::with_capacity(frames.len());
        for (specified_offset, computed_offset, decls, easing, composite) in frames {
            let obj = native::object(cx);
            let off_val = specified_offset.map_or_else(JsValue::null, JsValue::from);
            crate::bind::set(&obj, "offset", off_val, cx)?;
            crate::bind::set(&obj, "computedOffset", computed_offset, cx)?;
            crate::bind::set(
                &obj,
                "easing",
                js_text(easing.as_deref().unwrap_or("linear")),
                cx,
            )?;
            crate::bind::set(
                &obj,
                "composite",
                js_text(composite.map_or("auto", Composite::name)),
                cx,
            )?;
            for (prop, val) in decls {
                let key = if prop.starts_with("--") {
                    prop
                } else if prop == "float" {
                    "cssFloat".to_owned()
                } else if prop == "offset" {
                    "cssOffset".to_owned()
                } else {
                    crate::dom::camel_name(&prop)
                };
                crate::bind::set(&obj, &key, js_text(&val), cx)?;
            }
            out.push(obj.into());
        }
        Ok(native::array(cx, out))
    }),
    ("setKeyframes", 1, |this, args, cx| {
        let handle = effect_handle_of(this)?;
        let val = arg(args, 0);
        let kf = Arc::new(if val.is_null_or_undefined() {
            Keyframes::default()
        } else {
            keyframes_from(&val, cx)?
        });
        {
            let state = shared(cx);
            let mut state = state.borrow_mut();
            if let EffectHandle::Standalone(eid) = handle
                && let Some(e) = state.keyframe_effects.get_mut(&eid)
            {
                e.keyframes = Arc::clone(&kf);
            }
            if let Some(id) = attached_animation_id(&state, handle)
                && let Some(r) = state.animations.find_mut(id)
            {
                r.set_keyframes(kf);
            }
        }
        crate::animation::sync_overlay(cx);
        Ok(JsValue::undefined())
    }),
];

pub(super) const KEYFRAME_EFFECT_ACCESSORS: &[Accessor] = &[
    (
        "target",
        Some(|this, _, cx| {
            let handle = effect_handle_of(this)?;
            let node = {
                let state = shared(cx);
                let state = state.borrow();
                match handle {
                    EffectHandle::Standalone(eid) => {
                        state.keyframe_effects.get(&eid).and_then(|e| e.target)
                    }
                    EffectHandle::Animation(id) => state
                        .animations
                        .find(id)
                        .map(|r| r.node)
                        .or_else(|| state.animation_records.get(&id).and_then(|r| r.target)),
                }
            };
            Ok(node.map_or_else(JsValue::null, |n| crate::bind::node::wrap(cx, n)))
        }),
        Some(|this, args, cx| {
            let handle = effect_handle_of(this)?;
            let val = arg(args, 0);
            let next = if val.is_null() || val.is_undefined() {
                None
            } else {
                Some(node_of(&val)?)
            };
            {
                let state = shared(cx);
                let mut state = state.borrow_mut();
                if let EffectHandle::Standalone(eid) = handle
                    && let Some(e) = state.keyframe_effects.get_mut(&eid)
                {
                    e.target = next;
                }
                if let Some(id) = attached_animation_id(&state, handle) {
                    if let Some(node) = next
                        && let Some(r) = state.animations.find_mut(id)
                    {
                        r.node = node;
                    }
                    if let Some(rec) = state.animation_records.get_mut(&id) {
                        rec.target = next;
                    }
                }
            }
            crate::animation::sync_overlay(cx);
            Ok(JsValue::undefined())
        }),
    ),
    (
        "pseudoElement",
        Some(|this, _, cx| {
            let handle = effect_handle_of(this)?;
            let pseudo = {
                let state = shared(cx);
                let state = state.borrow();
                let found = match handle {
                    EffectHandle::Standalone(eid) => {
                        state.keyframe_effects.get(&eid).and_then(|e| e.pseudo)
                    }
                    EffectHandle::Animation(id) => state
                        .animations
                        .find(id)
                        .and_then(|r| r.pseudo)
                        .or_else(|| state.animation_records.get(&id).and_then(|r| r.pseudo)),
                };
                found.and_then(|p| match p {
                    PseudoElement::Before => Some("::before"),
                    PseudoElement::After => Some("::after"),
                    _ => None,
                })
            };
            Ok(pseudo.map_or_else(JsValue::null, js_text))
        }),
        Some(|this, args, cx| {
            let handle = effect_handle_of(this)?;
            let next = parse_pseudo_element(&arg(args, 0), cx)?;
            {
                let state = shared(cx);
                let mut state = state.borrow_mut();
                if let EffectHandle::Standalone(eid) = handle
                    && let Some(e) = state.keyframe_effects.get_mut(&eid)
                {
                    e.pseudo = next;
                }
                if let Some(id) = attached_animation_id(&state, handle) {
                    if let Some(r) = state.animations.find_mut(id) {
                        r.pseudo = next;
                    }
                    if let Some(rec) = state.animation_records.get_mut(&id) {
                        rec.pseudo = next;
                    }
                }
            }
            crate::animation::sync_overlay(cx);
            Ok(JsValue::undefined())
        }),
    ),
    (
        "composite",
        Some(|this, _, cx| {
            let handle = effect_handle_of(this)?;
            let name = {
                let state = shared(cx);
                let state = state.borrow();
                match handle {
                    EffectHandle::Standalone(eid) => state
                        .keyframe_effects
                        .get(&eid)
                        .map_or("replace", |e| e.timing.composite.name()),
                    EffectHandle::Animation(id) => state
                        .animations
                        .find(id)
                        .map_or("replace", |r| r.timing.composite.name()),
                }
            };
            Ok(js_text(name))
        }),
        Some(|this, args, cx| {
            let handle = effect_handle_of(this)?;
            let val = text_of(&arg(args, 0), cx)?;
            let comp = Composite::from_name(&val);
            {
                let state = shared(cx);
                let mut state = state.borrow_mut();
                if let EffectHandle::Standalone(eid) = handle
                    && let Some(e) = state.keyframe_effects.get_mut(&eid)
                {
                    e.timing.composite = comp;
                }
                if let Some(id) = attached_animation_id(&state, handle)
                    && let Some(r) = state.animations.find_mut(id)
                {
                    r.timing.composite = comp;
                }
            }
            crate::animation::sync_overlay(cx);
            Ok(JsValue::undefined())
        }),
    ),
    (
        "iterationComposite",
        Some(|this, _, cx| {
            let handle = effect_handle_of(this)?;
            let val = match handle {
                EffectHandle::Standalone(eid) => shared(cx)
                    .borrow()
                    .keyframe_effects
                    .get(&eid)
                    .map(|e| e.iteration_composite.clone())
                    .unwrap_or_else(|| "replace".to_owned()),
                EffectHandle::Animation(_) => "replace".to_owned(),
            };
            Ok(js_text(&val))
        }),
        Some(|this, args, cx| {
            let handle = effect_handle_of(this)?;
            let val = text_of(&arg(args, 0), cx)?;
            if val != "replace" && val != "accumulate" {
                return Err(type_error(
                    "Invalid iterationComposite value: must be 'replace' or 'accumulate'",
                ));
            }
            if let EffectHandle::Standalone(eid) = handle
                && let Some(e) = shared(cx).borrow_mut().keyframe_effects.get_mut(&eid)
            {
                e.iteration_composite = val;
            }
            Ok(JsValue::undefined())
        }),
    ),
];

fn build_timing_object(timing: &Timing, cx: &mut Context) -> JsResult<JsValue> {
    let obj = native::object(cx);
    crate::bind::set(&obj, "delay", timing.delay, cx)?;
    crate::bind::set(&obj, "endDelay", timing.end_delay, cx)?;
    crate::bind::set(&obj, "fill", js_text(timing.fill.name()), cx)?;
    crate::bind::set(&obj, "iterationStart", timing.iteration_start, cx)?;
    crate::bind::set(&obj, "iterations", timing.iterations, cx)?;
    crate::bind::set(&obj, "duration", timing.duration, cx)?;
    crate::bind::set(&obj, "direction", js_text(timing.direction.name()), cx)?;
    crate::bind::set(&obj, "easing", js_text(&timing.easing.as_css()), cx)?;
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

/// The names that are no property of a keyframe.
const NOT_PROPERTIES: [&str; 3] = ["offset", "easing", "composite"];

/// The keyframes `animate()` or `new KeyframeEffect()` was given: an array of objects, each
/// with an optional `offset` in `[0, 1]` (missing offsets computed per Web Animations 1 §5.3);
/// or a property-indexed object `{ opacity: [0, 1] }`.
pub(super) fn keyframes_from(value: &JsValue, context: &mut Context) -> JsResult<Keyframes> {
    let object = value
        .as_object()
        .ok_or_else(|| type_error("keyframes must be an array or an object"))?;
    if object.is_array() {
        let list = list_of(value, context)?;
        let mut frames = Vec::with_capacity(list.len());
        let mut last_offset: Option<f64> = None;
        for frame in &list {
            let specified = match get(frame, "offset", context)? {
                said if said.is_undefined() || said.is_null() => None,
                said => {
                    let n = said.to_number(context)?;
                    if !n.is_finite() || !(0.0..=1.0).contains(&n) {
                        return Err(type_error("Keyframe offset must be a number in [0, 1]"));
                    }
                    if let Some(prev) = last_offset
                        && n < prev
                    {
                        return Err(type_error(
                            "Keyframes with specified offsets must be loosely sorted",
                        ));
                    }
                    last_offset = Some(n);
                    Some(n)
                }
            };
            let composite = composite_of(frame, context)?;
            let mut declarations = Vec::new();
            for name in properties(frame, context)? {
                let written = get(frame, &name, context)?;
                declarations.push(declaration(&name, &written, context)?);
            }
            frames.push((
                specified,
                declarations,
                easing_of(frame, context)?,
                composite,
            ));
        }
        return Ok(Keyframes::from_script_frames(frames));
    }

    let offsets = property_offsets(value, context)?;
    let easings = property_easings(value, context)?;
    let composites = property_composites(value, context)?;
    indexed_keyframes(value, &offsets, &easings, &composites, context)
}

fn property_offsets(value: &JsValue, context: &mut Context) -> JsResult<Vec<Option<f64>>> {
    Ok(match get(value, "offset", context)? {
        said if said.is_undefined() || said.is_null() => Vec::new(),
        said if said.as_object().is_some_and(|o| o.is_array()) => list_of(&said, context)?
            .iter()
            .map(|v| {
                if v.is_undefined() || v.is_null() {
                    Ok(None)
                } else {
                    let n = v.to_number(context)?;
                    if !n.is_finite() || !(0.0..=1.0).contains(&n) {
                        Err(type_error("Keyframe offset must be a number in [0, 1]"))
                    } else {
                        Ok(Some(n))
                    }
                }
            })
            .collect::<JsResult<Vec<_>>>()?,
        said => {
            let n = said.to_number(context)?;
            if !n.is_finite() || !(0.0..=1.0).contains(&n) {
                return Err(type_error("Keyframe offset must be a number in [0, 1]"));
            }
            vec![Some(n)]
        }
    })
}

fn property_easings(value: &JsValue, context: &mut Context) -> JsResult<Vec<Option<Easing>>> {
    Ok(match get(value, "easing", context)? {
        said if said.is_undefined() || said.is_null() => Vec::new(),
        said if said.as_object().is_some_and(|o| o.is_array()) => list_of(&said, context)?
            .iter()
            .map(|v| {
                if v.is_string() {
                    Ok(Some(Easing::parse(&text_of(v, context)?)))
                } else {
                    Ok(None)
                }
            })
            .collect::<JsResult<Vec<_>>>()?,
        said if said.is_string() => vec![Some(Easing::parse(&text_of(&said, context)?))],
        _ => Vec::new(),
    })
}

fn property_composites(value: &JsValue, context: &mut Context) -> JsResult<Vec<Option<Composite>>> {
    Ok(match get(value, "composite", context)? {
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
    })
}

fn indexed_keyframes(
    value: &JsValue,
    offsets: &[Option<f64>],
    easings: &[Option<Easing>],
    composites: &[Option<Composite>],
    context: &mut Context,
) -> JsResult<Keyframes> {
    let mut frames = Vec::new();
    for name in properties(value, context)? {
        let written = get(value, &name, context)?;
        let values = match written.as_object().filter(|o| o.is_array()) {
            Some(_) => list_of(&written, context)?,
            None => vec![written],
        };
        let computed_offsets = interpolate_offsets(offsets, values.len());
        for (at, written) in values.iter().enumerate() {
            let decl = declaration(&name, written, context)?;
            let easing = if easings.is_empty() {
                None
            } else {
                easings[at % easings.len()].clone()
            };
            let comp = if composites.is_empty() {
                None
            } else {
                composites[at % composites.len()]
            };
            frames.push((
                offsets.get(at).copied().flatten(),
                computed_offsets[at],
                vec![decl],
                easing,
                comp,
            ));
        }
    }
    Ok(Keyframes::from_indexed_frames(frames))
}

fn interpolate_offsets(offsets: &[Option<f64>], count: usize) -> Vec<f64> {
    let mut computed_offsets = vec![f64::NAN; count];
    for (computed, specified) in computed_offsets.iter_mut().zip(offsets) {
        *computed = specified.unwrap_or(f64::NAN);
    }
    if count == 1 && computed_offsets[0].is_nan() {
        computed_offsets[0] = 1.;
    } else if count > 1 {
        if computed_offsets[count - 1].is_nan() {
            computed_offsets[count - 1] = 1.;
        }
        if computed_offsets[0].is_nan() {
            computed_offsets[0] = 0.;
        }
        let mut prev = 0;
        for i in 1..count {
            if !computed_offsets[i].is_nan() {
                if i > prev + 1 {
                    let a = computed_offsets[prev];
                    let b = computed_offsets[i];
                    let span = (i - prev) as f64;
                    for (k, offset) in computed_offsets[prev + 1..i].iter_mut().enumerate() {
                        *offset = a + (b - a) * (k + 1) as f64 / span;
                    }
                }
                prev = i;
            }
        }
    }
    computed_offsets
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
    let prop = match name {
        "cssFloat" => "float".to_owned(),
        "cssOffset" => "offset".to_owned(),
        _ if name.contains('-') => name.to_owned(),
        _ => crate::dom::css_name(name),
    };
    Ok(Declaration {
        name: prop,
        value: text_of(written, context)?,
        important: false,
    })
}

/// The timing `animate()` or `new KeyframeEffect()` was given: a duration alone, or an object.
pub(super) fn timing_from(options: &JsValue, context: &mut Context) -> JsResult<Timing> {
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

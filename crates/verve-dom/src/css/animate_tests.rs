use super::*;

fn fade(store: &mut AnimationStore, node: NodeId, timing: Timing) -> u32 {
    store.push(
        node,
        None,
        Drives::Animation {
            name: "fade".into(),
            keyframes: Arc::new(Keyframes::parse("from { opacity: 0 } to { opacity: 1 }")),
            interval: Easing::Linear,
            timeline: None,
            list_index: 0,
        },
        timing,
        Arc::default(),
    )
}

#[test]
fn advance_keeps_the_active_buffer_and_releases_a_finished_batch() {
    let mut store = AnimationStore::default();
    let timing = Timing {
        duration: 100.,
        ..Timing::default()
    };
    store.running.reserve_exact(512);
    let ids: Vec<_> = (1..=512)
        .map(|node| fade(&mut store, node, timing.clone()))
        .collect();
    let buffer = store.running.as_ptr();
    store.advance(0., |_| true);
    store.take_events();
    store.advance(50., |_| true);
    assert_eq!(store.running.as_ptr(), buffer);
    assert!(!store.has_events());
    store.advance(100., |_| true);
    let ended = store.take_events();
    assert!(
        ended
            .iter()
            .all(|event| event.kind == EventKind::AnimationEnd)
    );
    assert!(ended.iter().map(|event| event.id).eq(ids));
    assert!(store.is_empty());
    assert_eq!(store.running.capacity(), 0);
}

fn script_animation(store: &mut AnimationStore, node: NodeId, timing: Timing) -> u32 {
    store.push(
        node,
        None,
        Drives::Script {
            raw: Arc::default(),
            keyframes: Arc::default(),
        },
        timing,
        Arc::default(),
    )
}

#[test]
fn advance_keeps_cancellations_starts_and_endings_in_phase_order() {
    let mut store = AnimationStore::default();
    let once = Timing {
        duration: 100.,
        ..Timing::default()
    };
    let end = fade(&mut store, 1, once.clone());
    let gone = fade(&mut store, 2, once.clone());
    let looping = fade(
        &mut store,
        3,
        Timing {
            iterations: 3.,
            ..once.clone()
        },
    );
    let filled = fade(
        &mut store,
        4,
        Timing {
            fill: Fill::Forwards,
            ..once.clone()
        },
    );
    store.start_transition((5, None), "opacity", ("0", "1"), once.clone(), false, false);
    let removed = store.running.last().unwrap().id;
    let backward = script_animation(&mut store, 6, once.clone());
    let scroll = fade(&mut store, 7, once.clone());
    if let Drives::Animation { timeline, .. } = &mut store.find_mut(scroll).unwrap().drives {
        *timeline = ScrollTimeline::parse("scroll()");
    }
    store.advance(0., |_| true);
    store.take_events();
    store.seek(backward, 50.);
    store.set_rate(backward, -1.);
    let instant = fade(&mut store, 8, Timing::default());
    let paused = fade(&mut store, 9, once);
    store.pause(paused);

    // 同帧断连的 CSS 效果先静默取消，脱离文档的脚本动画仍要正常反向结束。
    store.advance(125., |node| !matches!(node, 2 | 5 | 6));
    let events = store.take_events();
    assert_eq!(
        events
            .iter()
            .map(|e| (e.id, e.kind, e.silent))
            .collect::<Vec<_>>(),
        [
            (gone, EventKind::AnimationCancel, true),
            (removed, EventKind::TransitionCancel, true),
            (looping, EventKind::AnimationIteration, false),
            (instant, EventKind::AnimationStart, false),
            (paused, EventKind::AnimationStart, false),
            (end, EventKind::AnimationEnd, false),
            (filled, EventKind::AnimationEnd, false),
            (backward, EventKind::Finish, false),
            (instant, EventKind::AnimationEnd, false),
        ]
    );
    assert_eq!((events[7].time, events[7].elapsed), (0., 0.));
    assert_eq!(
        store.running.iter().map(|r| r.id).collect::<Vec<_>>(),
        [looping, filled, backward, scroll, paused]
    );
    assert!(store.animated(1, 125.).is_none());
    assert_eq!(store.animated(4, 125.).unwrap()["opacity"], "1");
    assert_eq!(store.find(backward).unwrap().hold, Some(0.));
    assert_eq!(store.find(scroll).unwrap().start, None);
    assert_eq!(store.find(paused).unwrap().state, PlayState::Paused);
    store.advance(130., |_| true);
    assert!(!store.has_events());
    // 脚本显式 finish 即使没有 fill 也保留对象，重复调用不再派发事件。
    assert!(store.finish(looping));
    assert!(store.finish(looping));
    assert_eq!(store.find(looping).unwrap().hold, Some(300.));
    assert_eq!(store.take_events().len(), 1);
}

#[test]
fn keyframes_take_the_base_value_at_both_ends() {
    let keyframes = Keyframes::parse("50% { opacity: 0.5 }");
    let mut base = Style::new();
    base.insert("opacity".into(), "1".into());
    let linear = Easing::Linear;
    assert_eq!(keyframes.style_at(&base, 0., &linear)["opacity"], "1");
    assert_eq!(keyframes.style_at(&base, 0.5, &linear)["opacity"], "0.5");
    assert_eq!(keyframes.style_at(&base, 1., &linear)["opacity"], "1");
    // A property the element has no value for starts from its initial one.
    let keyframes = Keyframes::parse("to { transform: rotate(360deg) }");
    let half = keyframes.style_at(&Style::new(), 0.5, &linear);
    assert_eq!(half["transform"], "rotate(180deg)");
}

#[test]
fn sampling_keeps_duplicate_offsets_sparse_properties_and_extrapolation() {
    let k = Keyframes::parse(
        "from { left: 0px } 25% { opacity: 0 } 50% { left: 20px }
         50% { left: 30px } 75% { opacity: 1 } to { left: 40px }",
    );
    let mut base = Style::new();
    base.insert("opacity".into(), "0.5".into());
    let at = |t| k.style_at(&base, t, &Easing::Linear);
    for (t, left) in [
        (-0.25, "-10px"),
        (0.5, "20px"),
        (0.75, "35px"),
        (1.25, "45px"),
    ] {
        assert_eq!(at(t)["left"], left);
    }
    for (t, opacity) in [(0.125, "0.25"), (0.5, "0.5"), (0.875, "0.75")] {
        assert_eq!(at(t)["opacity"], opacity);
    }
}

#[test]
fn sampled_endpoints_composite_against_current_base_and_preserve_singletons() {
    let k = Keyframes::parse(
        "from { left: 0px } 50% { left: 10px; animation-composition: add; --tag: ready } to { left: 20px }",
    );
    for (base_left, expected) in [("10px", "10px"), ("30px", "20px")] {
        let mut base = Style::new();
        base.insert("left".into(), base_left.into());
        let sample = k.style_at(&base, 0.25, &Easing::Linear);
        assert_eq!(sample["left"], expected);
        assert_eq!(sample["--tag"], "ready");
    }
}

#[test]
fn display_keyframes_and_discrete_transitions_share_visibility_boundaries() {
    let positions = [-0.1, 0., 0.1, 0.5, 0.9, 1., 1.1];
    for (from, to, expected) in [
        (
            "block",
            "none",
            ["block", "block", "block", "block", "block", "none", "none"],
        ),
        (
            "none",
            "block",
            ["none", "none", "block", "block", "block", "block", "block"],
        ),
        (
            "contents",
            "grid",
            [
                "contents", "contents", "contents", "grid", "grid", "grid", "grid",
            ],
        ),
    ] {
        assert!(!can_interpolate_property_ex("display", from, to, false));
        let keyframes = Keyframes::parse(&format!(
            "from {{ display: {from} }} to {{ display: {to} }}"
        ));
        let base = Style::new();
        for (position, display) in positions.into_iter().zip(expected) {
            assert_eq!(
                keyframes.style_at(&base, position, &Easing::Linear)["display"],
                display,
                "keyframes {from} → {to} at {position}"
            );
            assert_eq!(
                discrete_transition_value("display", from, to, position),
                display,
                "transition {from} → {to} at {position}"
            );
        }
    }
}

#[test]
fn keyframes_open_shorthands_and_move_on_by_their_own_easing() {
    let keyframes = Keyframes::parse(
        "from { background: red; animation-timing-function: steps(2, end) } to { background: blue }",
    );
    let mut base = Style::new();
    base.insert("background-color".into(), "red".into());
    let style = keyframes.style_at(&base, 0.4, &Easing::Linear);
    // The first frame's `steps(2)` holds red (computed) until the half, and the shorthand is gone.
    assert_eq!(style["background-color"], "rgb(255, 0, 0)");
    assert!(!style.contains_key("animation-timing-function") && !style.contains_key("background"));
}

#[test]
fn fractional_iterations_end_part_way_and_a_delay_obeys_the_direction() {
    let timing = Timing {
        duration: 100.,
        iterations: 2.5,
        fill: Fill::Forwards,
        ..Timing::default()
    };
    assert_eq!(timing.progress(250.), Some(0.5));
    let backwards = Timing {
        duration: 100.,
        delay: 50.,
        direction: Direction::Reverse,
        fill: Fill::Backwards,
        ..Timing::default()
    };
    assert_eq!(backwards.progress(10.), Some(1.));
}

#[test]
fn rapid_or_negative_delay_iterations_emit_at_most_one_event_per_frame() {
    let mut store = AnimationStore::default();
    let node: NodeId = 1;
    let keyframes = Arc::new(Keyframes::parse("from { opacity: 0 } to { opacity: 1 }"));
    // Sub-millisecond infinite animation with large negative delay (as seen on prefers-reduced-motion
    // rules or synthetic timers): must stay O(1) and emit at most one iteration event per frame.
    let timing = Timing {
        duration: 0.001,
        delay: -100_000.,
        iterations: f64::INFINITY,
        ..Timing::default()
    };
    store.push(
        node,
        None,
        Drives::Animation {
            name: "spin".into(),
            keyframes: Arc::clone(&keyframes),
            interval: Easing::Linear,
            timeline: None,
            list_index: 0,
        },
        timing,
        Arc::default(),
    );
    // Extreme subnormal duration where active/duration overflows f64 (> 2^53 or +inf).
    let tiny = Timing {
        duration: 1e-300,
        iterations: f64::INFINITY,
        ..Timing::default()
    };
    store.push(
        node,
        None,
        Drives::Animation {
            name: "tiny".into(),
            keyframes,
            interval: Easing::Linear,
            timeline: None,
            list_index: 1,
        },
        tiny,
        Arc::default(),
    );

    // Frame 1: first active entry emits only AnimationStart (no historical iteration burst).
    store.advance(1000., |_| true);
    let first = store.take_events();
    assert_eq!(
        first
            .iter()
            .filter(|e| e.kind == EventKind::AnimationStart)
            .count(),
        2
    );
    assert_eq!(
        first
            .iter()
            .filter(|e| e.kind == EventKind::AnimationIteration)
            .count(),
        0
    );

    // Frame 2 (+16ms = 16,000 iterations of `spin` and 1.6e301 iterations of `tiny`):
    // emits at most one AnimationIteration per animation and never hangs or explodes memory.
    store.advance(1016., |_| true);
    let second = store.take_events();
    let iters: Vec<&Event> = second
        .iter()
        .filter(|e| e.kind == EventKind::AnimationIteration)
        .collect();
    assert_eq!(iters.len(), 2);
    assert!(iters.iter().any(|e| e.name == "spin"));
    assert!(iters.iter().any(|e| e.name == "tiny"));
}

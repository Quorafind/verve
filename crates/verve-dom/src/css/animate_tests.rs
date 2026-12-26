use super::*;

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

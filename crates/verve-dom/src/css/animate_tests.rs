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

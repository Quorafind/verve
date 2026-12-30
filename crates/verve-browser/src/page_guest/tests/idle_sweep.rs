use super::*;

#[test]
fn idle_sweep_covers_nearby_and_overdue_startup_cleanup_once() {
    for (stage, elapsed_ms, next_stage) in [
        (0, 500, 0),
        (0, 1_500, 1),
        (0, 2_500, 1),
        (1, 5_500, 1),
        (1, 6_500, 2),
        (2, 11_500, 3),
    ] {
        let mut guest = headless_guest(true);
        let now = Instant::now();
        guest.lifecycle.load_finished_at = Some(now - Duration::from_millis(elapsed_ms));
        guest.lifecycle.post_load_stage = stage;
        guest.lifecycle.last_activity = now - Duration::from_secs(3);
        guest.lifecycle.idle_swept = false;
        let before = guest.runtime.heap_stats().full_collections;
        guest.maybe_idle_sweep(now);
        assert!(guest.runtime.heap_stats().full_collections > before);
        assert_eq!(
            guest.lifecycle.post_load_stage, next_stage,
            "elapsed={elapsed_ms}"
        );
        assert!(guest.lifecycle.idle_swept);
    }
}

#[test]
fn idle_gc_does_not_run_again_when_a_timer_restarts_animation() {
    let mut guest = headless_guest(true);
    let now = Instant::now();
    guest.lifecycle.load_finished_at = Some(now - Duration::from_millis(2_200));
    guest.lifecycle.last_activity = now - Duration::from_secs(3);
    guest.lifecycle.idle_swept = false;
    guest.maybe_idle_sweep(now);
    let previous = guest.runtime.heap_stats().full_collections;
    eval(&mut guest, "requestAnimationFrame(() => {}); 'pending'");
    guest.note_activity();
    guest.maybe_idle_sweep(now + Duration::from_millis(10));
    assert_eq!(guest.runtime.heap_stats().full_collections, previous);
    // 后续窗口仍按原先的加载完成时间触发。
    guest.maybe_idle_sweep(now + Duration::from_millis(3_800));
    assert!(guest.runtime.heap_stats().full_collections > previous);
    assert_eq!(guest.lifecycle.post_load_stage, 2);
}

#[test]
fn active_animation_sweep_also_handles_nearby_first_post_load_cleanup() {
    let mut guest = headless_guest(true);
    eval(&mut guest, "requestAnimationFrame(() => {}); 'pending'");
    let now = Instant::now();
    // 首次加载用了约 4.5 秒，活动页的第六秒与加载后第二秒只相隔半秒。
    guest.lifecycle.load_finished_at = Some(now - Duration::from_millis(1500));
    guest.lifecycle.last_sweep = now - Duration::from_secs(6);
    let collections = guest.runtime.heap_stats().full_collections;
    guest.maybe_idle_sweep(now);
    assert!(guest.runtime.heap_stats().full_collections > collections);
    assert_eq!(guest.lifecycle.post_load_stage, 1);
    assert_eq!(
        guest.periodic_sweep_due(now),
        Some(Duration::from_millis(4500))
    );
    let collections = guest.runtime.heap_stats().full_collections;
    guest.maybe_idle_sweep(now + Duration::from_millis(500));
    assert_eq!(guest.runtime.heap_stats().full_collections, collections);
    guest.maybe_idle_sweep(now + Duration::from_millis(4500));
    assert_eq!(guest.lifecycle.post_load_stage, 2);
    assert!(guest.runtime.heap_stats().full_collections > collections);
}

#[test]
fn active_sweep_keeps_early_and_background_post_load_cleanup() {
    for (visible, elapsed) in [(true, 500), (false, 1500)] {
        let mut guest = headless_guest(true);
        eval(&mut guest, "requestAnimationFrame(() => {}); 'pending'");
        if !visible {
            guest.set_tab_visibility(false, 1);
        }
        let now = Instant::now();
        guest.lifecycle.load_finished_at = Some(now - Duration::from_millis(elapsed));
        guest.lifecycle.last_sweep = now - Duration::from_secs(6);
        let collections = guest.runtime.heap_stats().full_collections;
        guest.maybe_idle_sweep(now);
        assert!(guest.runtime.heap_stats().full_collections > collections);
        assert_eq!(guest.lifecycle.post_load_stage, 0);
        assert_eq!(
            guest.periodic_sweep_due(now),
            Some(Duration::from_millis(2000 - elapsed))
        );
    }
}

#[test]
fn foreground_sweep_waits_for_wheel_quiet_without_starving() {
    let mut guest = headless_guest(true);
    eval(&mut guest, "requestAnimationFrame(() => {}); 'pending'");
    let loaded = Instant::now();
    let nominal = loaded + Duration::from_secs(2);
    let maximum = nominal + Duration::from_secs(2);
    guest.lifecycle.load_finished_at = Some(loaded);
    guest.lifecycle.last_sweep = loaded;
    guest.lifecycle.last_wheel = Some(nominal - Duration::from_millis(50));

    let collections = guest.runtime.heap_stats().full_collections;
    assert_eq!(
        guest.periodic_sweep_due(nominal),
        Some(Duration::from_millis(150))
    );
    guest.maybe_idle_sweep(nominal);
    assert_eq!(guest.lifecycle.post_load_stage, 0);
    assert_eq!(guest.runtime.heap_stats().full_collections, collections);
    assert_eq!(
        guest.periodic_sweep_due(nominal + Duration::from_millis(150)),
        Some(Duration::ZERO)
    );

    let fresh_wheel = maximum - Duration::from_millis(20);
    guest.lifecycle.last_wheel = Some(fresh_wheel);
    assert_eq!(
        guest.periodic_sweep_due(fresh_wheel),
        Some(Duration::from_millis(20))
    );
    guest.maybe_idle_sweep(fresh_wheel);
    assert_eq!(guest.lifecycle.post_load_stage, 0);
    assert_eq!(guest.periodic_sweep_due(maximum), Some(Duration::ZERO));
    guest.maybe_idle_sweep(maximum);
    assert_eq!(guest.lifecycle.post_load_stage, 1);
    assert!(guest.runtime.heap_stats().full_collections > collections);
}

#[test]
fn hidden_sweeps_are_not_delayed_by_foreground_wheel_input() {
    let mut guest = headless_guest(true);
    eval(&mut guest, "requestAnimationFrame(() => {}); 'pending'");
    let loaded = Instant::now();
    let nominal = loaded + Duration::from_secs(2);
    guest.lifecycle.load_finished_at = Some(loaded);
    guest.lifecycle.last_sweep = loaded;
    guest.lifecycle.last_wheel = Some(nominal);
    assert_eq!(
        guest.periodic_sweep_due(nominal),
        Some(Duration::from_millis(200))
    );

    guest.set_tab_visibility(false, 1);
    assert_eq!(guest.periodic_sweep_due(nominal), Some(Duration::ZERO));
}

use super::*;
use verve_page::memory::Pressure;

fn loading_with_unpublished_text() -> WebPageGuest {
    let mut guest = headless_guest(true);
    // 首次可绘制后解析器让出一轮，内联模块还在等待执行，不需要网络或真实计时。
    guest.document.load_html(
        &mut guest.runtime,
        "https://page.test/",
        "<body><main>Ready</main><script type=module>void 0</script>",
    );
    assert!(guest.document.is_loading());
    assert!(!guest.document.holds_paint());
    guest.lifecycle.last_sweep = Instant::now() - Duration::from_secs(10);
    guest
}

#[test]
fn overdue_loading_sweep_yields_to_publish_only_once_even_with_another_heavy_turn() {
    let mut guest = loading_with_unpublished_text();
    let last = guest.lifecycle.last_sweep;
    let heavy = Duration::from_millis(50);
    guest.sweep_after_turn(Instant::now(), heavy, Pressure::Normal);
    assert_eq!(guest.lifecycle.last_sweep, last);
    let frame = guest.publish(1, true).expect("new page is published");
    assert!(frame.update.is_some());
    assert_eq!(guest.next_due(), Some(Duration::ZERO));

    eval(&mut guest, "document.body.append('more'); 'ok'");
    let before = guest.runtime.heap_stats().full_collections;
    guest.sweep_after_turn(Instant::now(), heavy, Pressure::Normal);
    assert!(guest.runtime.heap_stats().full_collections > before);
    assert!(guest.lifecycle.last_sweep > last);
    assert_eq!(guest.lifecycle.post_load_stage, 0);
    assert_eq!(
        guest.periodic_sweep_due(guest.lifecycle.last_sweep),
        Some(Duration::from_secs(6))
    );
}

#[test]
fn loading_sweep_does_not_yield_for_pressure_light_turn_or_unchanged_page() {
    let heavy = Duration::from_millis(50);
    for (pressure, elapsed, published) in [
        (Pressure::Collect, heavy, false),
        (Pressure::Normal, Duration::ZERO, false),
        (Pressure::Normal, heavy, true),
    ] {
        let mut guest = loading_with_unpublished_text();
        if published {
            assert!(guest.publish(1, true).is_some());
            assert!(!guest.document.has_pending_update());
        }
        let last = guest.lifecycle.last_sweep;
        guest.sweep_after_turn(Instant::now(), elapsed, pressure);
        assert!(guest.lifecycle.last_sweep > last);
    }
}

#[test]
fn loading_sweep_is_serviced_even_if_loading_ends_before_the_following_tick() {
    let mut guest = loading_with_unpublished_text();
    guest.sweep_after_turn(Instant::now(), Duration::from_millis(50), Pressure::Normal);
    assert!(guest.publish(1, true).is_some());
    guest.document.pump_loads(&mut guest.runtime);
    assert!(!guest.document.is_loading());
    guest.note_activity();
    let before = guest.runtime.heap_stats().full_collections;
    guest.tick();
    assert!(guest.runtime.heap_stats().full_collections > before);
    assert!(guest.lifecycle.load_finished_at.is_some());
    assert_eq!(guest.lifecycle.post_load_stage, 0);
}

#[test]
fn heap_collection_alone_does_not_postpone_a_document_sweep() {
    let mut guest = loading_with_unpublished_text();
    guest.runtime.collect_garbage();
    guest.document.pump_loads(&mut guest.runtime);
    let now = Instant::now();
    guest.lifecycle.last_sweep = now - Duration::from_secs(1);
    guest.lifecycle.idle = verve_page::IdleSweep::new(now - Duration::from_secs(4));
    let before = guest.runtime.heap_stats().full_collections;
    assert!(before > 0);
    guest.sweep_after_turn(now, Duration::from_millis(50), Pressure::Normal);
    assert!(guest.runtime.heap_stats().full_collections > before);
    assert!(!guest.lifecycle.idle.pending());
}

#[test]
fn next_navigation_does_not_inherit_a_deferred_sweep() {
    let mut guest = loading_with_unpublished_text();
    guest.sweep_after_turn(Instant::now(), Duration::from_millis(50), Pressure::Normal);
    assert!(guest.lifecycle.loading_sweep == LoadingSweep::AfterPublish);
    guest.load_url(START_URL);
    assert!(guest.lifecycle.loading_sweep == LoadingSweep::Initial);
}

#[test]
fn foreground_idle_after_recent_collection_joins_first_post_load_once() {
    let mut guest = loading_with_unpublished_text();
    guest.sweep_after_turn(Instant::now(), Duration::ZERO, Pressure::Normal);
    guest.document.pump_loads(&mut guest.runtime);
    assert!(!guest.document.is_loading());
    let now = Instant::now();
    guest.lifecycle.last_sweep = now - Duration::from_millis(2100);
    guest.lifecycle.idle = verve_page::IdleSweep::new(now - Duration::from_secs(4));
    let before = guest.runtime.heap_stats().full_collections;
    assert!(before > 0);
    let heavy = Duration::from_millis(50);
    for second in 0..2 {
        let turn = now + Duration::from_secs(second);
        guest.sweep_after_turn(turn, heavy, Pressure::Normal);
        assert_eq!(guest.runtime.heap_stats().full_collections, before);
        assert_eq!(
            guest.idle_sweep_delay(turn, Pressure::Normal),
            Some(Duration::from_secs(2 - second))
        );
    }
    let due = now + Duration::from_secs(2);
    guest.sweep_after_turn(due, heavy, Pressure::Normal);
    let after = guest.runtime.heap_stats().full_collections;
    assert!(after > before);
    assert_eq!(guest.lifecycle.post_load_stage, 1);
    assert!(!guest.lifecycle.idle.pending());
    guest.sweep_after_turn(due, heavy, Pressure::Normal);
    assert_eq!(guest.runtime.heap_stats().full_collections, after);
}

#[test]
fn recent_collection_does_not_delay_pressure_light_owed_or_stale_idle() {
    let heavy = Duration::from_millis(50);
    for (pressure, elapsed, owed, age) in [
        (Pressure::Collect, heavy, false, 2),
        (Pressure::Normal, Duration::ZERO, false, 2),
        (Pressure::Normal, heavy, true, 2),
        (Pressure::Normal, heavy, false, 5),
    ] {
        let mut guest = loading_with_unpublished_text();
        guest.sweep_after_turn(Instant::now(), Duration::ZERO, Pressure::Normal);
        guest.document.pump_loads(&mut guest.runtime);
        let now = Instant::now();
        guest.lifecycle.last_sweep = now - Duration::from_secs(age);
        guest.lifecycle.idle = verve_page::IdleSweep::new(now - Duration::from_secs(4));
        if owed {
            guest.lifecycle.loading_sweep = LoadingSweep::AfterPublish;
        }
        let before = guest.runtime.heap_stats().full_collections;
        guest.sweep_after_turn(now, elapsed, pressure);
        assert!(guest.runtime.heap_stats().full_collections > before);
        assert!(!guest.lifecycle.idle.pending());
        assert_eq!(guest.lifecycle.post_load_stage, 0);
    }
}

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
        guest.lifecycle.idle = verve_page::IdleSweep::new(now - Duration::from_secs(3));
        let before = guest.runtime.heap_stats().full_collections;
        guest.maybe_idle_sweep(now);
        assert!(guest.runtime.heap_stats().full_collections > before);
        assert_eq!(
            guest.lifecycle.post_load_stage, next_stage,
            "elapsed={elapsed_ms}"
        );
        assert!(!guest.lifecycle.idle.pending());
    }
}

#[test]
fn idle_gc_does_not_run_again_when_a_timer_restarts_animation() {
    let mut guest = headless_guest(true);
    let now = Instant::now();
    guest.lifecycle.load_finished_at = Some(now - Duration::from_millis(2_200));
    guest.lifecycle.idle = verve_page::IdleSweep::new(now - Duration::from_secs(3));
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
    guest.lifecycle.last_scroll_input = Some(nominal - Duration::from_millis(50));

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
    guest.lifecycle.last_scroll_input = Some(fresh_wheel);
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
    guest.lifecycle.last_scroll_input = Some(nominal);
    assert_eq!(
        guest.periodic_sweep_due(nominal),
        Some(Duration::from_millis(200))
    );

    guest.set_tab_visibility(false, 1);
    assert_eq!(guest.periodic_sweep_due(nominal), Some(Duration::ZERO));
}

#[test]
fn script_scroll_yields_a_due_sweep_but_keeps_the_original_limit() {
    let mut guest = headless_guest(true);
    let loaded = Instant::now() - Duration::from_secs(6);
    guest.lifecycle.load_finished_at = Some(loaded);
    guest.lifecycle.post_load_stage = 1;
    guest.lifecycle.last_sweep = loaded + Duration::from_secs(2);
    eval(
        &mut guest,
        "document.body.style.height = '4000px'; window.scrollTo(0,80); requestAnimationFrame(() => {}); 'ready'",
    );
    guest.collect_requests();
    let at = guest
        .lifecycle
        .last_scroll_input
        .expect("script scroll reached layout");
    let count = guest.runtime.heap_stats().full_collections;
    assert_eq!(
        guest.periodic_sweep_due(at),
        Some(Duration::from_millis(200))
    );
    guest.maybe_idle_sweep(at);
    assert_eq!(guest.runtime.heap_stats().full_collections, count);
    let limit = loaded + Duration::from_secs(8);
    guest.lifecycle.last_scroll_input = Some(limit - Duration::from_millis(1));
    assert_eq!(guest.periodic_sweep_due(limit), Some(Duration::ZERO));
    guest.maybe_idle_sweep(limit);
    assert_eq!(guest.lifecycle.post_load_stage, 2);
    assert!(guest.runtime.heap_stats().full_collections > count);
}

#[test]
fn active_scroll_does_not_add_to_the_heavy_turn_limit_or_block_pressure() {
    let mut guest = headless_guest(true);
    eval(&mut guest, "requestAnimationFrame(() => {}); 'pending'");
    let now = Instant::now();
    let loaded = now - Duration::from_secs(2);
    guest.lifecycle.load_finished_at = Some(loaded);
    guest.lifecycle.last_sweep = loaded;
    let maximum = now + Duration::from_secs(3);
    guest.lifecycle.last_scroll_input = Some(maximum);
    guest.lifecycle.last_heavy_turn = Some(maximum);
    assert_eq!(guest.periodic_sweep_due(maximum), Some(Duration::ZERO));
    guest.lifecycle.last_heavy_turn = None;
    guest.lifecycle.last_scroll_input = Some(now);
    guest.sweep_after_turn(now, Duration::ZERO, Pressure::Collect);
    assert_eq!(guest.lifecycle.post_load_stage, 1);
}

#[test]
fn empty_frame_and_repeated_position_do_not_start_scroll_quiet_time() {
    let mut guest = headless_guest(true);
    guest.lifecycle.load_finished_at = Some(Instant::now());
    eval(
        &mut guest,
        "document.title = 'test'; window.scrollTo(0,0); requestAnimationFrame(() => {}); 'ok'",
    );
    guest.collect_requests();
    assert!(guest.lifecycle.last_scroll_input.is_none());
}

//! 复现两栏来回拖动。记录 GPUI 测试窗口单次输入到图元提交的耗时，
//! 这不是带 GPU 呈现、桌面合成和物理鼠标的端到端帧率。
use super::*;
use crate::workspace::Split;
use gpui::{Modifiers, MouseDownEvent};

const DARK: &str = "data:text/html;charset=utf-8,<!doctype html><style>html,body{background:rgb(22,19,38);color:white;margin:0;width:100%;height:100%}main{padding:76px 70px;font:18px sans-serif}h1{font-size:42px;margin:18px 0 8px}button{width:162px;height:44px;background:lavender}</style><main><small>VERVE / WORKSPACE TEST</small><h1>Focus view</h1><p>Test all four corners and local AI actions.</p><button>Count</button></main>";

fn wait_for_layout(view: &Entity<BrowserWindow>, cx: &mut VisualTestContext) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let ready = view.update_in(cx, |b, window, cx| {
            b.pump(window, cx);
            b.tabs.iter().all(|t| {
                !t.session.borrow().is_loading()
                    && t.view.read(cx).list().is_some()
                    && t.layout_ready(window.scale_factor(), cx)
            })
        });
        cx.run_until_parked();
        if ready {
            break;
        }
        if Instant::now() >= deadline {
            view.update_in(cx, |b, window, cx| {
                for t in &b.tabs {
                    let dom = t.view.read(cx);
                    eprintln!(
                        "scale {} tab {} target {:?}, published {:?}, drawn {:?}",
                        window.scale_factor(),
                        t.id,
                        t.last_viewport,
                        dom.read_handle().snapshot().map(|s| s.viewport),
                        dom.viewport()
                    );
                }
            });
            panic!("both pages should have a frame");
        }
        std::thread::yield_now();
    }
}

fn painted_divider(cx: &mut VisualTestContext) -> f32 {
    cx.update(|window, _| {
        let scale = window.scale_factor();
        let height = f32::from(window.viewport_size().height) * scale;
        let quads = window.painted_quads();
        let q = quads
            .iter()
            .find(|q| {
                (q.bounds.size.width.0 - scale * Split::GAP).abs() <= 0.51
                    && q.bounds.size.height.0 > height * 0.7
            })
            .expect("actual gap between the two pages");
        (q.bounds.origin.x.0 + 0.5 * q.bounds.size.width.0) / scale
    })
}

/// 在原边界和新边界之间取点，检查最后覆盖该点的实色图元。
fn assert_dark_canvas_at(cx: &mut VisualTestContext, x: f32) {
    cx.update(|window, _| {
        let scale = window.scale_factor();
        let x = x * scale;
        let y = 330. * scale;
        let quads = window.painted_quads();
        let color = quads
            .iter()
            .filter(|q| {
                [q.bounds, q.content_mask.bounds].iter().all(|b| {
                    x >= b.origin.x.0 && x < b.right().0 && y >= b.origin.y.0 && y < b.bottom().0
                }) && q.background.as_solid().is_some_and(|c| c.a == 1.)
            })
            .max_by_key(|q| q.order)
            .and_then(|q| q.background.as_solid())
            .unwrap();
        let c = gpui::Rgba::from(color);
        for (component, expected) in [(c.r, 22.), (c.g, 19.), (c.b, 38.)] {
            assert!(
                (255. * component - expected).abs() < 1.1,
                "unexpected canvas {c:?}"
            );
        }
    });
}

#[gpui::test]
fn closing_or_detaching_keeps_the_neighbor_in_the_same_split(cx: &mut TestAppContext) {
    use crate::app::commands::Action;

    let (view, cx) = open_test_browser(vec!["about:blank".into(); 5], cx);
    view.update_in(cx, |b, window, cx| {
        let [left, middle, unrelated, right, last] = std::array::from_fn(|i| b.tabs[i].id);
        b.change_tier(right, Tier::Pinned(None), cx);
        b.split_with(left, middle, false, window, cx);
        b.split_with(middle, right, false, window, cx);
        b.split_with(right, last, false, window, cx);
        b.select_tab(b.tab_index(middle).unwrap(), window, cx);
        b.close_tab(b.active, window, cx);
        assert_eq!(b.tabs[b.active].id, right);
        assert_eq!(b.workspace.current().split.panes.len(), 3);
        assert!(!b.tab_visible(b.tab_index(unrelated).unwrap()));

        b.close_tab(b.active, window, cx);
        assert_eq!(b.tabs[b.active].id, last);
        assert_eq!(b.tabs[b.tab_index(right).unwrap()].tier, Tier::Pinned(None));
        assert_eq!(b.workspace.current().split.panes.len(), 2);
        b.run_action(Action::DetachPane(last), "", window, cx);
        assert_eq!(b.tabs[b.active].id, left);
        assert!(b.workspace.current().split.panes.is_empty());
        assert!(b.tab_index(last).is_some());
        assert_eq!(b.tabs.len(), 4);
    });
}

#[cfg(debug_assertions)]
#[gpui::test]
fn detaching_an_inactive_member_from_the_sidebar_keeps_the_focused_page(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec!["about:blank".into(); 3], cx);
    view.update_in(cx, |b, window, cx| {
        b.split_with(1, 2, false, window, cx);
        b.split_with(2, 3, false, window, cx);
    });
    wait_for_layout(&view, cx);
    // 网页从窗格顶端开始。焦点提示不能再从网页视口中扣掉一行标题的高度。
    let panes = ["pane-1", "pane-2", "pane-3"].map(|key| cx.debug_bounds(key).expect("pane"));
    view.read_with(cx, |b, cx| {
        for (tab, pane) in b.tabs.iter().zip(panes) {
            let [_, y] = tab.view.read(cx).read_handle().window_origin();
            assert!((y - f32::from(pane.top())).abs() <= 1.);
            assert!((tab.last_viewport.1 - f32::from(pane.size.height)).abs() <= 1.);
        }
    });
    assert!(cx.debug_bounds("pane-active-3").is_some());
    assert!(cx.debug_bounds("pane-active-1").is_none());
    let member = cx
        .debug_bounds("tab-0")
        .expect("first split member")
        .center();
    cx.simulate_mouse_down(member, MouseButton::Right, Modifiers::default());
    cx.simulate_mouse_up(member, MouseButton::Right, Modifiers::default());
    cx.run_until_parked();
    super::workspaces::submit("Remove from split", cx);
    view.read_with(cx, |b, _| {
        assert_eq!(b.tabs[b.active].id, 3);
        assert!(!b.workspace.current().split.contains(1));
        assert_eq!(b.workspace.current().split.panes.len(), 2);
        assert_eq!(b.tabs.len(), 3);
    });
}

#[cfg(debug_assertions)]
#[gpui::test]
fn dropping_on_the_source_page_or_divider_cancels_the_preview(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec!["about:blank".into(); 3], cx);
    let original = view.update_in(cx, |b, window, cx| {
        b.split_with(1, 2, false, window, cx);
        b.workspace.current().split.clone()
    });
    cx.run_until_parked();
    let target = cx.debug_bounds("pane-1").expect("first page").center() - point(px(32.), px(0.));
    for (source, cancel_at) in [("tab-1", "pane-2"), ("tab-2", "divider-0")] {
        super::workspaces::drag_over(source, target, cx);
        assert!(cx.debug_bounds("pane-drop-1").is_some());
        let end = cx.debug_bounds(cancel_at).expect("invalid target").center();
        cx.simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::default());
        cx.run_until_parked();
        assert!(cx.debug_bounds("pane-drop-1").is_none());
        view.read_with(cx, |b, _| assert!(b.pane_drop.is_none()));
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |b, _| {
            assert_eq!(b.tabs[b.active].id, 2);
            assert_eq!(b.workspace.current().split, original);
        });
    }
}

#[gpui::test]
fn a_lazy_split_starts_with_the_pane_viewport(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec![DARK.into()], cx);
    cx.simulate_resize(gpui::size(px(1230.), px(840.)));
    let id = view.update_in(cx, |b, window, cx| {
        let start = b.fresh_tab(
            "data:text/html,<script>window.initialSize = innerWidth + 'x' + innerHeight</script><p>Pane</p>".into(),
            Tier::Today,
        );
        let id = start.id;
        let index = b.push_tab(start, false, Opening::default(), true, window, cx);
        assert!(b.tabs[index].session.borrow().is_discarded());
        b.split_with(b.tabs[0].id, id, false, window, cx);
        id
    });
    wait_for_layout(&view, cx);
    view.read_with(cx, |b, _| {
        let tab = &b.tabs[b.tab_index(id).unwrap()];
        let (w, h) = tab.last_viewport;
        let initial = tab
            .session
            .borrow()
            .eval_blocking("window.initialSize".into(), Duration::from_secs(3))
            .unwrap();
        // `innerWidth` 和 `innerHeight` 是整数。
        assert_eq!(initial, format!("{}x{}", w.round(), h.round()));
    });
}

#[gpui::test]
fn window_bounds_reach_the_page_before_the_next_draw(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec![DARK.into()], cx);
    wait_for_layout(&view, cx);
    // GPUI 测试平台可能在 simulate_resize 返回前已经画过一帧，所以在后注册
    // 的 bounds 观察者里直接检查本轮提交，避免把 render 中的兜底当作提前送达。
    let changes = Rc::new(Cell::new(0));
    let count = Rc::clone(&changes);
    view.update_in(cx, |_, window, cx| {
        cx.observe_window_bounds(window, move |b, window, _| {
            assert_eq!(b.tabs[0].last_viewport, b.expected_viewport(window));
            count.set(count.get() + 1);
        })
        .detach();
    });
    let session = view.read_with(cx, |b, _| Rc::clone(&b.tabs[0].session));
    let eval = |js: &str| {
        session
            .borrow()
            .eval_blocking(js.into(), Duration::from_secs(3))
            .unwrap()
    };
    eval(
        "window.sizes = []; addEventListener('resize', () => sizes.push(innerWidth + 'x' + innerHeight)); 'ok'",
    );
    let mut events = Vec::new();
    for (width, height) in [(1220., 844.), (861., 648.), (1180., 705.)] {
        cx.simulate_resize(gpui::size(px(width), px(height)));
        let (w, h) = view.update_in(cx, |b, window, _| b.expected_viewport(window));
        // 暂不推进 GPUI 的下一帧。网页已经应当能读到这一次原生尺寸变化。
        events.push(format!("{w}x{h}"));
        assert_eq!(
            eval("innerWidth + 'x' + innerHeight"),
            *events.last().unwrap()
        );
        cx.simulate_resize(gpui::size(px(width), px(height)));
        cx.run_until_parked();
        wait_for_layout(&view, cx);
        assert_eq!(eval("sizes.join(',')"), events.join(","));
    }
    assert!(changes.get() >= 3);
}

#[gpui::test]
fn static_page_leaves_resize_preview_without_an_animation_or_list_change(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec!["about:blank".into()], cx);
    wait_for_layout(&view, cx);
    let session = view.read_with(cx, |b, _| Rc::clone(&b.tabs[0].session));
    cx.simulate_resize(gpui::size(px(1040.), px(720.)));
    cx.run_until_parked();
    view.update_in(cx, |b, window, cx| {
        assert!(!b.tabs[0].layout_ready(window.scale_factor(), cx));
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut frame = loop {
        let (frame, _) = session.borrow_mut().poll();
        if let Some(frame) = frame
            && frame.update.is_some()
        {
            break frame;
        }
        assert!(Instant::now() < deadline, "no resized page");
        std::thread::yield_now();
    };
    // 空白页上看得见的内容没有变化，只有新快照携带最终布局尺寸。
    frame.display_list = None;
    frame.wants_frame = false;
    view.update_in(cx, |b, window, cx| {
        b.apply_page_view(0, frame, window, cx);
        let t = &b.tabs[0];
        assert_eq!(t.view.read(cx).published_viewport(), Some(t.last_viewport));
    });
    cx.run_until_parked();
    view.update_in(cx, |b, window, cx| {
        assert!(b.tabs[0].layout_ready(window.scale_factor(), cx));
    });
}

#[gpui::test]
fn window_resize_reuses_the_published_canvas_and_notifies_both_split_panes(
    cx: &mut TestAppContext,
) {
    let (view, cx) = open_test_browser(vec![DARK.into()], cx);
    wait_for_layout(&view, cx);
    for scale in [1., 1.25, 1.5, 2.] {
        cx.simulate_scale_factor_change(scale);
        cx.simulate_resize(gpui::size(px(900.), px(640.)));
        cx.run_until_parked();
        wait_for_layout(&view, cx);
        cx.simulate_resize(gpui::size(px(1150.), px(820.)));
        cx.run_until_parked();
        // 未调用 pump，旧网页布局在原位置，扩展区域保持页面底色。
        assert_dark_canvas_at(cx, 1080.);
        wait_for_layout(&view, cx);
        assert_dark_canvas_at(cx, 1080.);
    }
    view.update_in(cx, |b, window, cx| {
        let host = b.tabs[0].id;
        b.open_tab_from(DARK.into(), true, Opening::direct(true), window, cx);
        b.split_with(b.tabs[b.active].id, host, true, window, cx);
        assert!(b.split_active());
    });
    wait_for_layout(&view, cx);
    for step in 0..60 {
        let offset = (step % 19) as f32;
        cx.simulate_resize(gpui::size(px(960. + offset * 12.), px(635. + offset)));
        view.update_in(cx, |b, window, _| {
            let sizes = b.pane_viewports(window);
            assert_eq!(sizes.len(), 2);
            for (i, vp) in sizes {
                assert_eq!(b.tabs[i].last_viewport, vp);
            }
        });
    }
    cx.run_until_parked();
    wait_for_layout(&view, cx);
}

#[gpui::test]
fn split_canvas_fills_expanded_dark_page_until_the_next_layout_at_high_dpi(
    cx: &mut TestAppContext,
) {
    let (view, cx) = open_test_browser(vec![DARK.into(), START_URL.into()], cx);
    view.update_in(cx, |b, window, cx| {
        b.split_with(b.tabs[0].id, b.tabs[1].id, false, window, cx);
    });
    let mods = Modifiers::default();
    for scale in [1., 1.25, 1.5, 2.] {
        cx.simulate_scale_factor_change(scale);
        cx.run_until_parked();
        wait_for_layout(&view, cx);
        let original = painted_divider(cx);
        let divider = point(px(original + 1.), px(290.));
        let next = divider + point(px(70. / scale), px(0.));
        let sample = original + 35. / scale;
        cx.simulate_mouse_down(divider, MouseButton::Left, mods);
        cx.simulate_mouse_move(next, Some(MouseButton::Left), mods);
        cx.run_until_parked();
        assert!(((painted_divider(cx) - original) * scale - 70.).abs() <= 1.1);
        assert_dark_canvas_at(cx, sample);
        cx.simulate_mouse_up(next, MouseButton::Left, mods);
        cx.run_until_parked();
        // 此处尚未 pump 页面线程，此时也不应出现过渡白条。
        assert_dark_canvas_at(cx, sample);
        wait_for_layout(&view, cx);
        assert_dark_canvas_at(cx, sample);
        view.update_in(cx, |b, window, cx| {
            b.workspace.current_mut().split.balance();
            b.sync_active_viewport(window, cx);
            cx.notify();
        });
    }
}

#[gpui::test]
fn split_drag_keeps_up_through_direction_changes_and_flushing_pages(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec![DARK.into(), START_URL.into()], cx);
    let (origin, width) = view.update_in(cx, |b, window, cx| {
        b.split_with(b.tabs[0].id, b.tabs[1].id, false, window, cx);
        (
            b.sidebar_width + FRAME_PAD + 1.,
            b.expected_viewport(window).0,
        )
    });
    wait_for_layout(&view, cx);
    view.read_with(cx, |b, cx| {
        let list = b.tabs[1].view.read(cx).list().unwrap();
        assert!(
            list.rasters.is_empty(),
            "the start page should not bake a full-screen gradient"
        );
    });
    let mods = Modifiers::default();
    let divider = point(px(origin + width * 0.5), px(260.));
    cx.simulate_mouse_down(divider, MouseButton::Left, mods);
    cx.run_until_parked();
    assert!(view.read_with(cx, |b, _| b.resizing_pane.is_some()));
    let mut timings = Vec::new();
    let mut worst_error = 0_f32;
    let mut layout_changes = 0;
    let mut previous = view.read_with(cx, |b, _| b.tabs[0].last_viewport.0);
    for i in 1..=90 {
        let offset = ((i as f32 / 9.).sin() * 0.17 * width).round();
        let pos = divider + point(px(offset), px(0.));
        let start = Instant::now();
        cx.simulate_mouse_move(pos, Some(MouseButton::Left), mods);
        view.update_in(cx, |b, window, cx| b.pump(window, cx));
        cx.run_until_parked();
        timings.push(start.elapsed().as_secs_f64() * 1000.);
        let edge = painted_divider(cx);
        worst_error = worst_error.max((edge - f32::from(pos.x)).abs());
        let next = view.read_with(cx, |b, _| b.tabs[0].last_viewport.0);
        if next != previous {
            layout_changes += 1;
        }
        previous = next;
    }
    let end = divider + point(px(45.), px(0.));
    cx.simulate_mouse_up(end, MouseButton::Left, mods);
    cx.run_until_parked();
    timings.sort_by(f64::total_cmp);
    println!(
        "90 GPUI resize moves: median {:.2}ms, p95 {:.2}ms, worst {:.2}ms, worst boundary error {:.1}px, {} viewport changes before release",
        timings[45], timings[85], timings[89], worst_error, layout_changes
    );
    assert!(
        worst_error <= 1.,
        "divider trailed the pointer by {worst_error}px"
    );
    assert_eq!(layout_changes, 0, "no live reflow during a pane drag");
    view.update_in(cx, |b, window, _| {
        assert!(b.resizing_pane.is_none());
        let actual = b.pane_viewports(window);
        assert_eq!(b.tabs[0].last_viewport, actual[0].1);
        assert_eq!(b.tabs[1].last_viewport, actual[1].1);
        assert!((actual[0].1.0 - (width - Split::GAP) * 0.5 - 45.).abs() <= 1.);
    });
    wait_for_layout(&view, cx);
}

#[gpui::test]
fn split_drag_continues_outside_the_window_and_can_be_cancelled(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec![DARK.into(), START_URL.into()], cx);
    let before = view.update_in(cx, |b, window, cx| {
        b.split_with(b.tabs[0].id, b.tabs[1].id, false, window, cx);
        b.workspace.current().split.clone()
    });
    wait_for_layout(&view, cx);
    let mods = Modifiers::default();
    let divider = point(px(painted_divider(cx)), px(234.));
    let outside = divider + point(px(60.), px(-280.));
    cx.simulate_mouse_down(divider, MouseButton::Left, mods);
    cx.simulate_mouse_move(outside, Some(MouseButton::Left), mods);
    cx.run_until_parked();
    assert!((painted_divider(cx) - f32::from(outside.x)).abs() <= 1.);
    cx.simulate_keystrokes("escape");
    cx.simulate_mouse_up(outside, MouseButton::Left, mods);
    cx.run_until_parked();
    view.read_with(cx, |b, _| {
        assert!(!b.dragging_resize());
        assert_eq!(b.workspace.current().split, before);
    });
    assert!((painted_divider(cx) - f32::from(divider.x)).abs() <= 1.);
}

#[gpui::test]
fn rapid_second_drag_wins_over_double_click_and_a_stationary_double_click_balances(
    cx: &mut TestAppContext,
) {
    let (view, cx) = open_test_browser(vec![DARK.into(), START_URL.into()], cx);
    view.update_in(cx, |b, window, cx| {
        b.split_with(b.tabs[0].id, b.tabs[1].id, false, window, cx);
    });
    wait_for_layout(&view, cx);
    let mods = Modifiers::default();
    let divider = point(px(painted_divider(cx)), px(220.));
    let shifted = divider + point(px(80.), px(0.));
    let second_press = |position| MouseDownEvent {
        position,
        modifiers: mods,
        button: MouseButton::Left,
        click_count: 2,
        first_mouse: false,
    };
    cx.simulate_event(second_press(divider));
    cx.simulate_mouse_move(shifted, Some(MouseButton::Left), mods);
    cx.simulate_mouse_up(shifted, MouseButton::Left, mods);
    cx.run_until_parked();
    assert!((painted_divider(cx) - f32::from(shifted.x)).abs() <= 1.);
    cx.simulate_event(second_press(shifted));
    cx.simulate_mouse_up(shifted, MouseButton::Left, mods);
    cx.run_until_parked();
    assert!((painted_divider(cx) - f32::from(divider.x)).abs() <= 1.);
    wait_for_layout(&view, cx);
}

//! 验证 GPUI 最终提交的图元。仅检查容器样式会漏掉子图层越过圆角的情况。
use super::*;
use crate::app::commands::Mode;
use crate::app::settings::Section;
use crate::ui::corners::CONTENT_RADIUS;

fn check_footer(cx: &mut VisualTestContext, height: f32, outer_radius: f32) {
    cx.run_until_parked();
    cx.update(|window, _| {
        let scale = window.scale_factor();
        let quads = window.painted_quads();
        let footer = quads
            .iter()
            .find(|q| {
                q.bounds.size.width.0 > 330. * scale
                    && (q.bounds.size.height.0 - height * scale).abs() <= 1.
                    && q.border_widths.top.0 > 0.
                    && q.border_widths.bottom.0 == 0.
            })
            .expect("painted modal footer");
        let inner = (outer_radius - 1.) * scale;
        assert!((footer.corner_radii.bottom_left.0 - inner).abs() < 1.);
        assert!((footer.corner_radii.bottom_right.0 - inner).abs() < 1.);
        assert_eq!(footer.corner_radii.top_left.0, 0.);
        assert_eq!(footer.corner_radii.top_right.0, 0.);
        let body = quads
            .iter()
            .find(|q| {
                (q.corner_radii.top_left.0 - outer_radius * scale).abs() < 1.
                    && (q.bounds.bottom().0 - footer.bounds.bottom().0 - scale).abs() <= 1.
                    && (q.bounds.size.width.0 - footer.bounds.size.width.0 - 2. * scale).abs() <= 1.
            })
            .expect("panel wraps footer with a 1px edge");
        assert!(body.order <= footer.order);
    });
}

#[gpui::test]
fn split_picker_and_command_bar_footers_match_the_inner_radius(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec![START_URL.into(), "about:blank".into()], cx);
    view.update_in(cx, |b, window, cx| b.prompt(Mode::Split, window, cx));
    check_footer(cx, 38., 17.);
    cx.simulate_keystrokes("escape secondary-t");
    check_footer(cx, 38., 17.);
}

#[gpui::test]
fn settings_fill_the_pane_and_keep_controls_inside_the_list(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec![START_URL.into()], cx);
    view.update_in(cx, |b, window, cx| {
        b.open_settings(Section::Protection, window, cx)
    });
    for (width, wide) in [(1480., true), (550., false)] {
        cx.simulate_resize(gpui::size(px(width), px(820.)));
        cx.run_until_parked();
        let (w, h) = view.update_in(cx, |b, window, _| b.expected_viewport(window));
        cx.update(|window, _| {
            let scale = window.scale_factor();
            assert!(
                window.painted_quads().iter().any(|q| {
                    (q.bounds.size.width.0 - w * scale).abs() <= 1.
                        && (q.bounds.size.height.0 - h * scale).abs() <= 1.
                }),
                "the pane should have a full-size background"
            );
        });
        if cfg!(debug_assertions) {
            let page = cx.debug_bounds("settings-page").expect("page");
            assert!((f32::from(page.size.width) - w).abs() <= 1.);
            assert!((f32::from(page.size.height) - h).abs() <= 1.);
            let nav = cx.debug_bounds("settings-navigation").expect("navigation");
            let list = cx.debug_bounds("settings-list").expect("list");
            if wide {
                assert!(nav.right() <= list.origin.x);
            } else {
                assert!(nav.bottom() <= list.origin.y);
            }
            for name in ["settings-On-0", "settings-On-1"] {
                let switch = cx.debug_bounds(name).expect("protection toggle");
                assert!(switch.size.width >= px(44.) && switch.size.height >= px(28.));
                assert!(switch.origin.x >= list.origin.x && switch.right() <= list.right());
                assert!(switch.origin.y >= list.origin.y && switch.bottom() <= list.bottom());
            }
        }
    }
}

fn check_rings(cx: &mut VisualTestContext, expected: usize) {
    cx.run_until_parked();
    cx.update(|window, _| {
        let scale = window.scale_factor();
        let r = CONTENT_RADIUS * scale;
        let quads = window.painted_quads();
        let rings = quads.iter().filter(|q| {
            (q.corner_radii.top_right.0 - 2. * r).abs() <= 1.
                && (q.border_widths.left.0 - r).abs() <= 1.
                && q.content_mask.bounds.size.width.0 <= r + 2.
                && q.content_mask.bounds.size.height.0 <= r + 2.
        });
        assert_eq!(rings.count(), expected);
    });
}

#[gpui::test]
fn browser_corner_overlays_do_not_square_off_or_round_internal_pane_edges(cx: &mut TestAppContext) {
    let (view, cx) = open_test_browser(vec![START_URL.into(), "about:blank".into()], cx);
    check_rings(cx, 8);
    cx.simulate_keystrokes("secondary-s");
    check_rings(cx, 8);
    view.update_in(cx, |b, window, cx| {
        b.split_with(b.tabs[0].id, b.tabs[1].id, false, window, cx);
        assert_eq!(b.page_corners(0), [CONTENT_RADIUS, 0., 0., CONTENT_RADIUS]);
        assert_eq!(b.page_corners(1), [0., CONTENT_RADIUS, CONTENT_RADIUS, 0.]);
        assert_eq!(
            b.tabs[0].view.read(cx).viewport_corners(),
            b.page_corners(0)
        );
    });
    check_rings(cx, 8);
    view.update_in(cx, |b, _, cx| {
        b.dom_fullscreen = true;
        assert_eq!(b.page_corners(1), [0.; 4]);
        cx.notify();
    });
    check_rings(cx, 0);
}

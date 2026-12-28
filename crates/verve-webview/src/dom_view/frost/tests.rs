use super::super::VideoFrameTable;
use super::*;
use crate::plan::{Command, Plan};
use gpui::point;
use verve_layout::DisplayList;

fn stripes() -> DomState {
    let list = Arc::new(DisplayList::default());
    let commands = (0..32)
        .map(|i| {
            let value = (i % 2) as f32;
            Command {
                clip: None,
                shape: Shape::Fill {
                    bounds: Rect::new(i as f32 * 8., 0., 8., 128.),
                    radii: [0.; 4],
                    paint: Paint::Solid([value, value, value, 1.]),
                },
            }
        })
        .collect();
    let mut state = DomState {
        list: Some(list.clone()),
        plan: Some((
            list,
            (0, 0),
            Rc::new(Plan {
                commands,
                ..Plan::default()
            }),
        )),
        viewport: (256., 128.),
        ..DomState::default()
    };
    state.input.origin = point(px(56.), px(64.));
    state
}

fn panel() -> Bounds<Pixels> {
    Bounds::new(point(px(0.), px(0.)), size(px(216.), px(192.)))
}

#[test]
fn pane_intersection_is_downsampled_and_blurred_only_in_the_current_document() {
    let mut state = stripes();
    let (clip, baked) = state.frost(0, panel(), None).unwrap();
    assert_eq!(clip.origin, state.input.origin);
    assert_eq!(clip.size, size(px(160.), px(128.)));
    let bytes = baked.image.as_bytes(0).unwrap();
    assert_eq!(bytes.len(), 20 * 16 * 4);
    // 交替黑白条纹在 1/8 比例下恰为一像素宽。中心处必须被模糊为近似灰色。
    for x in 6..14 {
        assert!((112..=143).contains(&bytes[(8 * 20 + x) * 4]));
    }
    let cached = state.frost(0, panel(), None).unwrap().1;
    assert!(Arc::ptr_eq(&baked.image, &cached.image));
    state.document = 1;
    assert!(state.frost(0, panel(), None).is_none());
    let fresh = state.frost(1, panel(), None).unwrap().1;
    assert!(!Arc::ptr_eq(&fresh.image, &baked.image));
}

#[test]
fn live_video_disables_sampling_until_the_frame_is_removed() {
    let mut view = DomView::new(None);
    *view.state.borrow_mut() = stripes();
    let frame = Arc::new(verve_page::VideoFrame {
        seq: 1,
        width: 1,
        height: 1,
        pixels: Arc::new(vec![0, 0, 0, 255]),
    });
    let table = VideoFrameTable::new(std::collections::HashMap::from([(1, frame)]));
    assert!(view.show_live_videos(table, &[]));
    assert!(view.state.borrow_mut().frost(0, panel(), None).is_none());
    assert!(view.show_live_videos(VideoFrameTable::default(), &[1]));
    assert!(view.state.borrow_mut().frost(0, panel(), None).is_some());
}

#[test]
fn hidden_loading_media_and_over_budget_views_do_not_sample() {
    let mut state = stripes();
    state.input.origin.x = px(216.);
    assert!(state.frost(0, panel(), None).is_none());
    state.input.origin.x = px(56.);
    state.waiting_for_snapshot = true;
    assert!(state.frost(0, panel(), None).is_none());
    state.waiting_for_snapshot = false;
    let bounds = Rect::new(0., 0., 256., 128.);
    let plan = Rc::make_mut(&mut state.plan.as_mut().unwrap().2);
    plan.commands[0].shape = Shape::Video {
        node: 1,
        bounds,
        visible: bounds,
        radii: [0.; 4],
        alpha: 1.,
    };
    assert!(state.frost(0, panel(), None).is_none());

    let mut state = stripes();
    let plan = Rc::make_mut(&mut state.plan.as_mut().unwrap().2);
    plan.commands.resize(1025, plan.commands[0].clone());
    assert!(state.frost(0, panel(), None).is_none());
}

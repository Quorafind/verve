use super::*;
use Component::{Address, Navigation};

#[test]
fn drop_at_center_inserts_before_and_below_inserts_after() {
    let slot = Target {
        dock: Some(Dock::Left),
        anchor: Some(Navigation),
    };
    assert!(!slot.after(0., CARD_HEIGHT));
    assert!(!slot.after(CARD_HEIGHT / 2., CARD_HEIGHT));
    assert!(slot.after(CARD_HEIGHT - 1., CARD_HEIGHT));
}

#[test]
fn hidden_and_empty_targets_have_no_insertion_direction() {
    let hidden = Target {
        dock: None,
        anchor: Some(Address),
    };
    let empty = Target {
        dock: Some(Dock::Right),
        anchor: None,
    };
    for slot in [hidden, empty] {
        assert!(!slot.after(0., CARD_HEIGHT));
        assert!(!slot.after(CARD_HEIGHT - 1., CARD_HEIGHT));
    }
}

#[test]
fn small_overlays_clear_caption_buttons_on_either_edge() {
    let area = OverlayArea {
        size: (480., 310.),
        leading: 74.,
        trailing: 138.,
    };
    for rect in [
        [6., 6., 228., 298.],
        [220., 6., 228., 298.],
        [12., 12., 456., 286.],
    ] {
        let [_, top, _, height] = area.below_caption(rect, 6.);
        assert!(top >= TOP_FRAME_HEIGHT && top + height <= 304.);
    }
    for rect in [[84., 6., 228., 198.], [220., 50., 228., 150.]] {
        assert_eq!(area.below_caption(rect, 6.), rect);
    }
}

#[test]
fn narrow_dialog_keeps_all_columns_and_buttons_inside() {
    for (w, h) in [(480., 360.), (620., 395.), (728., 480.), (1380., 830.)] {
        let m = Metrics::new((w, h));
        assert!(m.width <= w - 24. && m.height <= h - 24.);
        assert!(m.column_height() > CARD_HEIGHT + 72.);
        assert!(m.column_width() >= 100.);
        assert!(m.column_width() * 4. + m.gap * 3. + 2. * m.pad <= m.width);
    }
}

#[test]
fn stale_drags_after_cancel_and_other_windows_do_not_match() {
    let mut ui = State::default();
    for source in [Source::Card(Address), Source::Sidebar(Dock::Left)] {
        let payload = ui.payload(source);
        assert_eq!(ui.source(&payload), Some(source));
        assert_eq!(State::default().source(&payload), None);
        ui = State::default();
        assert_eq!(ui.source(&payload), None);
    }
    assert_eq!(ui.source(&DragPayload::new(7_u64)), None);
}

#[test]
fn only_opposite_sidebar_captures_a_whole_column_drag() {
    for (side, opposite) in [(Dock::Left, Dock::Right), (Dock::Right, Dock::Left)] {
        let sidebar = Source::Sidebar(side);
        assert_eq!(sidebar.swap(opposite), Some(Edit::SwapSides));
        assert_eq!(sidebar.swap(side), None);
        assert_eq!(sidebar.swap(Dock::Top), None);
        assert_eq!(Source::Card(Address).swap(opposite), None);
    }
}

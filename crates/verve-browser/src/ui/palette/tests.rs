use std::cell::RefCell;
use std::rc::Rc;

use gpui::{InputHandler, Modifiers, MouseButton, TestAppContext, point};

use super::*;

fn observe(
    palette: &gpui::Entity<Palette>,
    cx: &mut gpui::VisualTestContext,
) -> Rc<RefCell<Vec<PaletteEvent>>> {
    let events = Rc::new(RefCell::new(Vec::new()));
    let output = Rc::clone(&events);
    cx.update(|_, cx| {
        cx.subscribe(palette, move |_, event: &PaletteEvent, _| {
            output.borrow_mut().push(event.clone());
        })
        .detach();
    });
    events
}

fn open(window: &mut Window, cx: &mut Context<Palette>) -> Palette {
    let mut palette = Palette::new(cx);
    let theme = BrowserTheme::from_appearance(window.appearance());
    palette.open("Search", "initial", theme, window, cx);
    palette
}

#[gpui::test]
fn keyboard_wraps_scrolls_and_submits_the_original_index(cx: &mut TestAppContext) {
    let (palette, cx) = cx.add_window_view(open);
    let events = observe(&palette, cx);
    palette.update_in(cx, |p, _, cx| {
        p.set_rows(
            (0..250)
                .map(|i| Row::new(ChromeIcon::Globe, i.to_string(), "example.org", "Tab"))
                .collect(),
            cx,
        );
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("up enter");
    palette.read_with(cx, |p, _| {
        assert_eq!(p.model.selected(), Some(249));
        assert!(p.scroll.logical_scroll_top_index() > 0);
    });
    cx.simulate_keystrokes("down tab enter shift-tab enter escape");
    assert_eq!(
        *events.borrow(),
        [
            PaletteEvent::Submit(Some(249), "initial".into()),
            PaletteEvent::Submit(Some(1), "initial".into()),
            PaletteEvent::Submit(Some(0), "initial".into()),
            PaletteEvent::Cancel,
        ],
    );
}

#[gpui::test]
fn editing_replaces_initial_and_submits_a_name_without_rows(cx: &mut TestAppContext) {
    let (palette, cx) = cx.add_window_view(open);
    let events = observe(&palette, cx);
    cx.simulate_keystrokes("a b left shift-right backspace enter");
    assert_eq!(
        *events.borrow(),
        [
            PaletteEvent::Changed("a".into()),
            PaletteEvent::Changed("ab".into()),
            PaletteEvent::Changed("a".into()),
            PaletteEvent::Submit(None, "a".into()),
        ],
    );
}

#[gpui::test]
fn clipboard_shortcuts_emit_one_change_per_edit(cx: &mut TestAppContext) {
    let (palette, cx) = cx.add_window_view(open);
    let events = observe(&palette, cx);
    cx.simulate_keystrokes("secondary-c secondary-x secondary-v enter");
    assert_eq!(
        *events.borrow(),
        [
            PaletteEvent::Changed(String::new()),
            PaletteEvent::Changed("initial".into()),
            PaletteEvent::Submit(None, "initial".into()),
        ],
    );
}

#[gpui::test]
fn ime_replaces_preedit_once_and_reports_utf16_ranges(cx: &mut TestAppContext) {
    let (palette, cx) = cx.add_window_view(open);
    let events = observe(&palette, cx);
    let focus = palette.read_with(cx, |p, _| p.focus.clone());
    let mut input = line_input::handler(&palette, Query, &focus);
    cx.update(|window, cx| {
        input.replace_text_in_range(None, "🌱\t", window, cx);
        input.replace_and_mark_text_in_range(None, "g", None, window, cx);
        input.replace_and_mark_text_in_range(None, "gong", Some(4..4), window, cx);
        assert_eq!(input.marked_text_range(window, cx), Some(3..7));
        assert_eq!(palette.read(cx).query(), "🌱 gong");
    });
    cx.simulate_keystrokes("enter");
    cx.update(|window, cx| {
        input.replace_text_in_range(None, "工作", window, cx);
        assert_eq!(input.marked_text_range(window, cx), None);
        assert_eq!(input.text_length_utf16(window, cx), Some(5));
    });
    cx.simulate_keystrokes("enter");
    assert_eq!(
        *events.borrow(),
        [
            PaletteEvent::Changed("🌱 ".into()),
            PaletteEvent::Changed("🌱 工作".into()),
            PaletteEvent::Submit(None, "🌱 工作".into()),
        ],
    );
}

#[gpui::test]
fn result_click_and_backdrop_click_are_distinct(cx: &mut TestAppContext) {
    let (palette, cx) = cx.add_window_view(open);
    let events = observe(&palette, cx);
    let center = palette.update_in(cx, |p, window, cx| {
        p.set_rows(vec![Row::new(ChromeIcon::Globe, "Visit", "", "")], cx);
        let bounds = window.viewport_size();
        point(bounds.width / 2., bounds.height / 2.)
    });
    cx.run_until_parked();
    cx.simulate_click(center, Modifiers::default());
    cx.simulate_click(point(px(3.), px(3.)), Modifiers::default());
    assert_eq!(
        *events.borrow(),
        [
            PaletteEvent::Submit(Some(0), "initial".into()),
            PaletteEvent::Cancel,
        ],
    );
}

#[gpui::test]
fn pointer_and_scroll_stop_before_the_underlying_page(cx: &mut TestAppContext) {
    use gpui::{MouseDownEvent, PlatformInput, ScrollDelta, ScrollEvent, ScrollSource, TouchPhase};

    let (_palette, cx) = cx.add_window_view(open);
    cx.update(|window, cx| {
        let viewport = window.viewport_size();
        for position in [
            point(px(5.), px(5.)),
            point(viewport.width / 2., viewport.height / 2.),
        ] {
            let events = [
                PlatformInput::MouseMove(MouseMoveEvent {
                    position,
                    ..Default::default()
                }),
                PlatformInput::MouseDown(MouseDownEvent {
                    position,
                    button: MouseButton::Right,
                    ..Default::default()
                }),
                PlatformInput::MouseUp(MouseUpEvent {
                    position,
                    button: MouseButton::Right,
                    ..Default::default()
                }),
                PlatformInput::Scroll(ScrollEvent {
                    position,
                    modifiers: Modifiers::default(),
                    delta: ScrollDelta::Lines(point(0., 1.)),
                    touch_phase: TouchPhase::Moved,
                    source: ScrollSource::Pointer,
                }),
            ];
            for event in events {
                assert!(!window.dispatch_event(event, cx).propagate);
            }
        }
    });
}

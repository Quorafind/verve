use super::*;
use Component::*;
use Dock::*;

fn verify_layout(config: &Config) {
    let all = Dock::ALL
        .into_iter()
        .flat_map(|d| config.items(d))
        .collect::<Vec<_>>();
    assert_eq!(all.len(), Component::ALL.len());
    for item in Component::ALL {
        assert!(all.contains(&&item));
        assert_eq!(
            config.visible(config.dock(item)).any(|c| c == item),
            config.is_visible(item)
        );
    }
}

#[test]
fn drops_skip_hidden_slots_and_reject_stale_anchors() {
    let mut c = Config::default();
    c.set_visible(Address, false);
    assert_eq!(
        c.drop_edit(Tabs, Some(Left), Some(Navigation), true),
        Some(Edit::Place(Tabs, Left, Some(Favorites)))
    );
    assert_eq!(c.drop_edit(Tabs, Some(Left), Some(Address), false), None);
    assert_eq!(
        c.drop_edit(Tabs, Some(Right), Some(Navigation), false),
        None
    );
    assert_eq!(
        c.drop_edit(Tabs, None, Some(Address), true),
        Some(Edit::Hide(Tabs))
    );
    assert_eq!(c.drop_edit(Address, None, None, false), None);
    assert_eq!(
        c.drop_edit(Address, Some(Right), None, false),
        Some(Edit::Place(Address, Right, None))
    );
    assert_eq!(c.drop_edit(Tabs, Some(Left), Some(Tabs), false), None);
}

#[test]
fn keyboard_can_reorder_move_and_recover_hidden_panels() {
    let current = Config::default();
    let mut e = Editor::default();
    e.apply(Edit::Start, &current);
    for key in ["tab", "up", "right", "right", "space"] {
        let action = e.key(key).expect("editable card");
        e.apply(action, &current);
    }
    assert_eq!(e.selected(), Some(Address));
    let draft = e.draft.as_ref().expect("draft");
    assert_eq!(draft.dock(Address), Right);
    assert!(!draft.is_visible(Address));
    assert_eq!(e.key("space"), Some(Edit::Show(Address)));
    let done = e.key("enter").expect("finish");
    let result = e.apply(done, &current).expect("commit");
    assert_eq!(result.right, [Address]);
    verify_layout(&result);
}

#[test]
fn component_names_are_the_wire_format() {
    for c in Component::ALL {
        assert_eq!(Component::parse(c.id()), Some(c));
        assert_eq!(serde_json::json!(c), c.id());
    }
    assert_eq!(Component::parse("not-a-panel"), None);
    let c = Config::default();
    assert_eq!(
        c.visible(Left).collect::<Vec<_>>(),
        [Navigation, Address, Favorites, Pinned, Tabs, Spaces]
    );
    assert_eq!(c.visible(Top).collect::<Vec<_>>(), [Tools]);
    assert_eq!(c.resolve((1080., 720.)).right, None);
    assert_eq!(c.resolve((1080., 720.)).top_extra(), 0.);
    assert_eq!(c.electron_viewport((1080., 720.)), (836., 680.));
    verify_layout(&c);
}

#[test]
fn malformed_layout_is_repaired_without_exposing_omitted_panels() {
    let mut c = Config {
        left: vec![Address, Address],
        right: vec![Tabs, Address],
        top: vec![],
        hidden: vec![Address, Address],
        left_width: f32::NAN,
        right_width: 9999.,
        ..Config::default()
    };
    c.normalize();
    verify_layout(&c);
    assert!(c.visible(Left).next().is_none());
    assert_eq!(c.visible(Right).collect::<Vec<_>>(), [Tabs]);
    assert!(c.visible(Top).next().is_none());
    assert_eq!(
        (c.left_width, c.right_width),
        (DEFAULT_SIDEBAR_WIDTH, MAX_SIDEBAR_WIDTH)
    );
    let mut again = c.clone();
    again.normalize();
    assert_eq!(again, c);
}

#[test]
fn moving_or_hiding_preserves_identity_and_a_single_slot() {
    let mut c = Config::default();
    c.place(Spaces, Right, None);
    c.place(Pinned, Right, Some(Spaces));
    c.place(Spaces, Right, Some(Pinned));
    assert_eq!(c.right, [Spaces, Pinned]);
    c.set_visible(Spaces, false);
    assert_eq!(c.visible(Right).collect::<Vec<_>>(), [Pinned]);
    c.right_open = false;
    c.set_visible(Spaces, true);
    assert!(c.right_open);
    assert_eq!(c.visible(Right).collect::<Vec<_>>(), [Spaces, Pinned]);
    c.place(TabBar, Top, Some(Tools));
    assert_eq!(c.visible(Top).collect::<Vec<_>>(), [TabBar, Tools]);
    let saved = serde_json::to_value(&c).expect("layout JSON");
    assert_eq!(
        serde_json::from_value::<Config>(saved).expect("layout read"),
        c
    );
    for destination in Dock::ALL {
        for component in Component::ALL {
            c.place(component, destination, None);
            c.place(component, destination, Some(component));
            verify_layout(&c);
        }
    }
}

#[test]
fn dragging_a_sidebar_swaps_its_width_order_hidden_positions_and_open_state() {
    let mut original = Config::default();
    original.place(Tabs, Right, None);
    original.place(Spaces, Right, None);
    original.set_visible(Tabs, false);
    original.left_width = 202.;
    original.right_width = 298.;
    original.right_open = false;
    for dock in Dock::ALL {
        assert_eq!(dock.swap_on_drop(Some(dock)), None);
        assert_eq!(dock.swap_on_drop(Some(Top)), None);
        assert_eq!(Top.swap_on_drop(Some(dock)), None);
        assert_eq!(dock.swap_on_drop(None), None);
    }
    let mut editor = Editor::default();
    editor.apply(Edit::Start, &original);
    let drop = Right.swap_on_drop(Some(Left)).unwrap();
    assert_eq!(editor.apply(drop, &original), None);
    let swapped = editor.apply(Edit::Done, &original).unwrap();
    assert_eq!(swapped.left, [Tabs, Spaces]);
    assert_eq!(swapped.right, original.left);
    assert_eq!(swapped.hidden, original.hidden);
    assert_eq!((swapped.left_width, swapped.right_width), (298., 202.));
    assert!(!swapped.left_open && swapped.right_open);
    let drop = Left.swap_on_drop(Some(Right)).unwrap();
    assert_eq!(editor.apply(drop, &swapped), Some(original));
}

#[test]
fn button_preferences_are_independent_and_use_the_same_ids_as_electron() {
    let mut config = Config::default();
    let mut ids = std::collections::HashSet::new();
    for group in Component::ALL {
        for &button in group.controls() {
            assert!(ids.insert(button.id()));
            assert_eq!(Control::parse(button.id()), Some(button));
            assert_eq!(serde_json::to_value(button).unwrap(), button.id());
            assert!(config.control_visible(button));
            config.set_control_visible(button, false);
            config.set_control_visible(button, false);
            config.set_visible(group, false);
            config.set_visible(group, true);
            assert!(!config.control_visible(button));
            assert_eq!(config.hidden_controls, [button]);
            config.set_control_visible(button, true);
        }
    }
    assert_eq!(ids.len(), Control::ALL.len());
    assert_eq!(Control::parse("reloadAll"), None);
    config.hidden_controls = vec![Control::Back, Control::Library, Control::Back];
    config.normalize();
    assert_eq!(config.hidden_controls, [Control::Back, Control::Library]);
}

#[test]
fn empty_tools_can_be_recovered_without_losing_their_dock_or_other_preferences() {
    let mut config = Config::default();
    config.place(Tools, Right, None);
    config.set_control_visible(Control::Back, false);
    for &button in Tools.controls() {
        config.set_control_visible(button, false);
    }
    assert_eq!(config.resolve((1200., 760.)).right, None);
    assert_eq!(config.hidden_items().collect::<Vec<_>>(), [TabBar, Tools]);
    assert!(!config.is_visible(Tools));
    config.set_control_visible(Control::SplitView, true);
    assert!(config.is_visible(Tools));
    assert_eq!(config.dock(Tools), Right);
    config.set_control_visible(Control::SplitView, false);
    let mut editor = Editor::default();
    editor.open_menu(None, (42., 85.), &config);
    let restore = editor
        .menu
        .as_ref()
        .unwrap()
        .entries
        .iter()
        .find(|e| e.id == "layout-show-tools")
        .unwrap()
        .action;
    let next = editor.apply(restore, &config).unwrap();
    assert!(next.is_visible(Tools));
    assert_eq!(next.hidden_controls, [Control::Back]);
    assert_eq!(
        next.resolve((1200., 760.)).right,
        Some(DEFAULT_SIDEBAR_WIDTH)
    );
    verify_layout(&next);
}

#[test]
fn right_click_control_changes_are_cancelable_in_the_editor() {
    let current = Config::default();
    let mut editor = Editor::default();
    editor.apply(Edit::Start, &current);
    editor.open_menu(Some(Navigation), (12., 18.), &current);
    let entries = &editor.menu.as_ref().unwrap().entries;
    let change = entries
        .iter()
        .find(|e| e.id == "layout-control-reload")
        .unwrap();
    assert_eq!(change.checked, Some(true));
    let action = change.action;
    editor.apply(action, &current);
    assert!(
        !editor
            .draft
            .as_ref()
            .unwrap()
            .control_visible(Control::Reload)
    );
    assert_eq!(editor.apply(Edit::Cancel, &current), None);
    assert!(current.control_visible(Control::Reload));
    let next = editor.apply(action, &current).unwrap();
    assert!(next.is_visible(Navigation));
    assert!(!next.control_visible(Control::Reload));
}

#[test]
fn tools_only_share_the_title_when_they_come_first() {
    let mut c = Config::default();
    c.set_visible(TabBar, true);
    let normal = c.resolve((1200., 800.));
    assert!(normal.tools);
    assert_eq!(normal.top, [TabBar]);
    c.place(Tools, Top, None);
    let moved = c.resolve((1200., 800.));
    assert!(!moved.tools);
    assert_eq!(moved.top, [TabBar, Tools]);
    assert_eq!(moved.top_extra(), 2. * TOP_ROW_HEIGHT);
    assert_eq!(
        normal.electron_top_height(800.),
        moved.electron_top_height(800.)
    );
    c.set_visible(TabBar, false);
    let collapsed = c.resolve((1200., 800.));
    assert!(collapsed.tools);
    assert_eq!(collapsed.top_extra(), 0.);
}

#[test]
fn viewport_tracks_real_panels_without_overwriting_preferences() {
    let mut c = Config::default();
    c.place(Tabs, Right, None);
    c.right_width = 280.;
    c.set_visible(TabBar, true);
    assert_eq!(c.electron_origin((1100., 700.)), (244., 80.));
    assert_eq!(c.electron_viewport((1100., 700.)), (576., 620.));
    let narrow = c.resolve((480., 360.));
    assert_eq!(narrow.left, Some(244.));
    assert_eq!(narrow.right, None);
    assert_eq!(c.resolve((1100., 700.)).right, Some(280.));
    for cpt in Component::ALL {
        c.place(cpt, Top, None);
    }
    assert_eq!(c.resolve((480., 360.)).top_extra(), 214.);
    assert_eq!(c.electron_viewport((480., 360.)), (480., 80.));
    assert_eq!(c.electron_viewport((0., 0.)), (0., 0.));
    for cpt in Component::ALL {
        c.set_visible(cpt, false);
    }
    assert_eq!(c.electron_viewport((1200., 800.)), (1200., 800.));
    assert_eq!(c.electron_origin((1200., 800.)), (0., 0.));
}

#[test]
fn draft_is_transactional_even_if_a_menu_or_autosave_intervenes() {
    let current = Config::default();
    let mut e = Editor::default();
    assert_eq!(e.apply(Edit::Start, &current), None);
    assert_eq!(e.apply(Edit::Place(Tabs, Right, None), &current), None);
    e.open_menu(Some(Tabs), (1199., 899.), &current);
    let menu = e.menu.as_ref().expect("opened");
    assert!(
        menu.entries
            .iter()
            .any(|entry| entry.action == Edit::Place(Tabs, Left, None))
    );
    let [x, y, w, h] = menu.bounds((1200., 900.));
    assert!(x + w <= 1200. && y + h <= 900.);
    assert_eq!(e.key("escape"), Some(Edit::CloseMenu));
    e.apply(Edit::CloseMenu, &current);
    assert!(e.editing());
    assert_eq!(e.key("escape"), Some(Edit::Cancel));
    assert_eq!(e.apply(Edit::Cancel, &current), None);
    assert!(!e.editing());
    assert_eq!(current, Config::default());
    e.apply(Edit::Start, &current);
    e.apply(Edit::SwapSides, &current);
    e.apply(Edit::Show(TabBar), &current);
    let next = e.apply(Edit::Done, &current).expect("committed");
    assert_eq!(next.right, current.left);
    assert!(next.is_visible(TabBar));
    assert!(!e.editing());
    assert_eq!(e.apply(Edit::Reset, &next), Some(current));
}

#[test]
fn menu_groups_have_no_empty_sections_or_extra_keyboard_stops() {
    let mut editor = Editor::default();
    for item in Component::ALL.into_iter().map(Some).chain([None]) {
        editor.open_menu(item, (0., 0.), &Config::default());
        let menu = editor.menu.as_ref().unwrap();
        let entries = &menu.entries;
        assert!(!entries[0].divider);
        let gap = entries.iter().filter(|e| e.divider).count() as f32 * Menu::DIVIDER_HEIGHT;
        assert_eq!(
            menu.bounds((960., 900.))[3],
            12. + entries.len() as f32 * Menu::ROW_HEIGHT + gap
        );
        assert!(menu.bounds((180., 202.))[3] <= 190.);
        let actions = entries.iter().map(|e| e.action).collect::<Vec<_>>();
        for action in actions {
            assert_eq!(editor.key("enter"), Some(action));
            editor.key("down");
        }
        assert_eq!(editor.menu.as_ref().unwrap().selected, 0);
    }
}

#[test]
fn menu_keyboard_moves_hide_and_restore_a_component() {
    let mut current = Config::default();
    let mut e = Editor::default();
    e.open_menu(Some(Address), (5., 5.), &current);
    assert_eq!(e.key("up"), None);
    let last = e.menu.as_ref().expect("menu");
    assert_eq!(last.selected, last.entries.len() - 1);
    let i = last
        .entries
        .iter()
        .position(|entry| entry.id == "layout-hide")
        .expect("hide option");
    e.key("home");
    for _ in 0..i {
        e.key("down");
    }
    let action = e.key("enter").expect("selected");
    assert_eq!(action, Edit::Hide(Address));
    current = e.apply(action, &current).expect("update");
    assert!(!current.is_visible(Address));
    assert!(e.menu.is_none());
    e.open_menu(Some(Address), (5., 5.), &current);
    assert!(
        e.menu
            .as_ref()
            .expect("reopened")
            .entries
            .iter()
            .any(|entry| entry.action == Edit::Show(Address))
    );
}

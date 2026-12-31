use super::*;
use crate::shell::tabs::TabMeta;

fn tab(w: &Workspace, id: u64) -> TabMeta {
    TabMeta {
        id,
        space: w.active,
        profile: w.current().profile,
        tier: Tier::Today,
        last_seen: 0,
    }
}

#[test]
fn create_actions_use_stable_ids_and_skip_a_full_split() {
    let mut w = Workspace::default();
    let source = [tab(&w, 7), tab(&w, 8)];
    let model = |w| Tabs {
        workspace: w,
        tabs: &source,
        active: 0,
        fullscreen: false,
    };
    let mut menu = SidebarMenu::new(MenuKind::Create, &model(&w));
    assert!(menu.valid(&model(&w)));
    assert!(menu.entries.iter().any(|i| i.action == Action::NewPane));
    assert!(menu.entries.iter().any(|i| i.action == Action::Favorite(7)));
    assert_eq!(
        menu.key("enter", false),
        MenuKey::Run(Action::Mode(Mode::Name(Name::NewSpace)))
    );
    menu.key("tab", true);
    assert_eq!(
        menu.key("enter", false),
        MenuKey::Run(Action::Mode(Mode::Search))
    );
    menu.key("down", false);
    assert_eq!(menu.selected, 0);
    for id in 8..11 {
        assert!(w.current_mut().split.insert(7, id, false));
    }
    let scope = Tabs {
        workspace: &w,
        tabs: &source,
        active: 0,
        fullscreen: false,
    };
    let menu = SidebarMenu::new(MenuKind::Create, &scope);
    assert!(!menu.entries.iter().any(|i| i.action == Action::NewPane));
    assert!(!menu.valid(&Tabs { active: 1, ..scope }));
}

#[test]
fn theme_preview_is_isolated_cancelable_and_bound_to_its_space() {
    let mut w = Workspace::default();
    let id = w.active;
    let second = w.create_space("Work".into(), None);
    let tabs = [tab(&w, 4)];
    let mut menu = SidebarMenu::new(
        MenuKind::Theme,
        &Tabs {
            workspace: &w,
            tabs: &tabs,
            active: 0,
            fullscreen: false,
        },
    );
    menu.key("left", false);
    assert_eq!(menu.color, SpaceColor::Slate);
    menu.key("tab", false);
    menu.key("right", false);
    assert_eq!(menu.glass.intensity, 70);
    menu.set_slider(Slider::Grain, -0.01);
    menu.set_slider(Slider::Intensity, 1.2);
    menu.set_slider(Slider::Intensity, f32::NAN);
    assert_eq!(
        menu.glass,
        Glass {
            intensity: 100,
            grain: 0
        }
    );
    assert_eq!(menu.key("escape", false), MenuKey::Dismiss);
    assert_eq!(w.current().glass, Glass::default());
    w.active = second;
    assert!(!menu.apply(&mut w));
    w.active = id;
    assert_eq!(menu.key("enter", false), MenuKey::Commit);
    assert!(menu.apply(&mut w));
    assert_eq!(w.current().glass, menu.glass);
    assert_eq!(w.current().color, menu.color);
    assert!(!menu.apply(&mut w));
    menu.reset_theme();
    assert_eq!(menu.glass, Glass::default());
}

#[test]
fn popovers_fit_small_windows_and_library_has_all_previous_entries() {
    let w = Workspace::default();
    let tabs = [tab(&w, 1)];
    for kind in [MenuKind::Theme, MenuKind::Library, MenuKind::Create] {
        let mut menu = SidebarMenu::new(
            kind,
            &Tabs {
                workspace: &w,
                tabs: &tabs,
                active: 0,
                fullscreen: false,
            },
        );
        for size in [(480., 320.), (1200., 800.), (300., 180.)] {
            for dock in Dock::ALL {
                let [x, y, width, height] = menu.docked_bounds(360., size, dock);
                assert!(x >= 8. && y >= 8.);
                assert!(x + width <= size.0 - 8. && y + height <= size.1 - 8.);
            }
        }
        let left = menu.docked_bounds(244., (1200., 800.), Dock::Left);
        let right = menu.docked_bounds(244., (1200., 800.), Dock::Right);
        assert_eq!(left[0] + right[0] + right[2], 1200.);
        menu.anchor = Some((666., 122.));
        let [x, y, width, _] = menu.docked_bounds(244., (1200., 800.), Dock::Top);
        assert!(x <= 666. && x + width >= 666. && y > 122.);
        menu.anchor = Some((666., 766.));
        let [_, y, _, height] = menu.docked_bounds(244., (1200., 800.), Dock::Top);
        assert!(y + height < 766.);
        if kind == MenuKind::Library {
            assert!(menu.entries.iter().any(|entry| {
                entry.key == "copy-feedback-report" && entry.action == Action::CopyFeedbackReport
            }));
            for key in [
                "settings",
                "archive",
                "snapshots",
                "history",
                "manage-profiles",
                "spaces",
            ] {
                assert!(menu.entries.iter().any(|entry| entry.key == key));
            }
        }
    }
}

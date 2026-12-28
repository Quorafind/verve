use super::*;
use crate::shell::sidebar::{Row, Section};
use crate::shell::tabs::TabMeta;
use crate::workspace::{Favorite, Workspace};

fn websites(w: &Workspace) -> [TabMeta; 5] {
    std::array::from_fn(|i| TabMeta {
        id: (i + 1) as u64,
        profile: w.current().profile,
        space: w.active,
        tier: Tier::Today,
        last_seen: 0,
    })
}

fn scope<'a>(workspace: &'a Workspace, tabs: &'a [TabMeta], active: usize) -> Tabs<'a, TabMeta> {
    Tabs {
        workspace,
        tabs,
        active,
        fullscreen: false,
    }
}

fn entries(s: &Tabs<'_, TabMeta>) -> Vec<Row> {
    s.sidebar_rows()
        .into_iter()
        .filter(|r| matches!(r, Row::Tab(_) | Row::Split(_)))
        .collect()
}

#[test]
fn five_websites_take_three_rows_and_three_panes_have_equal_hit_areas() {
    let mut w = Workspace::default();
    let tabs = websites(&w);
    let split = &mut w.current_mut().split;
    assert!(split.insert(2, 3, false));
    assert!(split.insert(3, 4, false));
    split.panes[0].weight = 0.6;
    split.panes[1].weight = 0.2;
    split.panes[2].weight = 0.2;
    for i in 0..tabs.len() {
        let model = scope(&w, &tabs, i);
        let rows = entries(&model);
        let [Row::Tab(0), Row::Split(group), Row::Tab(4)] = rows.as_slice() else {
            panic!("expected Website 0, Website 1 | Website 2 | Website 3, Website 4: {rows:?}");
        };
        assert_eq!(group.members(), [1, 2, 3]);
        assert_eq!(group.active(&model), (1..=3).contains(&i));
        assert_eq!(group.cell_width(244.), 74.);
        assert!(!group.show_icon(244.));
        assert_eq!(model.current_indices(), [0, 1, 2, 3, 4]);
        assert!(
            model
                .sidebar_rows()
                .contains(&Row::Header(Section::Today, 3))
        );
    }
    assert!(w.current_mut().split.insert(2, 4, true));
    let model = scope(&w, &tabs, 3);
    assert_eq!(model.current_indices(), [0, 3, 1, 2, 4]);
    assert_eq!(model.split_row(&[]).unwrap().members(), [3, 1, 2]);
    w.current_mut().split.panes.clear();
    let model = scope(&w, &tabs, 3);
    assert_eq!(entries(&model), (0..5).map(Row::Tab).collect::<Vec<_>>());
    assert_eq!(model.current_indices(), [0, 1, 2, 3, 4]);
}

#[test]
fn hidden_folder_only_reveals_the_group_for_its_members_and_their_peeks() {
    let mut w = Workspace::default();
    let parent = w.create_folder("Reading".into());
    let child = w.create_subfolder(parent, "Papers").unwrap();
    let mut tabs = websites(&w);
    tabs[1].tier = Tier::Pinned(Some(child));
    tabs[2].tier = Tier::Pinned(Some(child));
    tabs[3].tier = Tier::Peek { parent: 2 };
    w.current_mut().folders[0].collapsed = true;
    w.current_mut().split.insert(2, 3, false);
    for i in [1, 2, 3] {
        let model = scope(&w, &tabs, i);
        let group = model
            .split_row(&w.current().folder_order().unwrap())
            .unwrap();
        assert_eq!(group.anchor(), Some(1));
        assert_eq!(group.indent(), 24.);
        assert_eq!(
            entries(&model),
            [Row::Split(group), Row::Tab(0), Row::Tab(4)]
        );
        assert_eq!(model.current_indices(), [1, 2, 0, 4]);
    }
    let model = scope(&w, &tabs, 0);
    assert_eq!(entries(&model), [Row::Tab(0), Row::Tab(4)]);
    assert!(w.current().folders[0].collapsed);
}

#[test]
fn a_favorites_only_group_keeps_global_shortcuts_but_one_keyboard_stop_per_member() {
    let mut w = Workspace::default();
    let mut tabs = websites(&w);
    for (i, id) in [10, 11, 12].into_iter().enumerate() {
        w.favorites.push(Favorite {
            id,
            url: String::new(),
            title: String::new(),
        });
        tabs[i].tier = Tier::Favorite(id);
    }
    w.current_mut().split.insert(1, 3, true);
    let model = scope(&w, &tabs, 2);
    let group = model.split_row(&[]).unwrap();
    assert_eq!(group.anchor(), None);
    assert_eq!(group.members(), [2, 0]);
    assert_eq!(model.current_indices(), [1, 2, 0, 3, 4]);
    let rows = model.sidebar_rows();
    assert!(matches!(
        rows[0],
        Row::Apps(0, [Some(0), Some(1), Some(2), None])
    ));
    assert_eq!(
        rows.into_iter()
            .filter(|r| r.is_active(&model))
            .collect::<Vec<_>>(),
        [Row::Split(group)]
    );
}

#[test]
fn stale_members_never_hide_valid_individual_rows() {
    let mut w = Workspace::default();
    let mut tabs = websites(&w);
    w.current_mut().split.insert(1, 3, false);
    tabs[2].profile += 100;
    let model = scope(&w, &tabs, 0);
    assert!(model.split_row(&[]).is_none());
    assert_eq!(
        entries(&model),
        [Row::Tab(0), Row::Tab(1), Row::Tab(3), Row::Tab(4)]
    );
    w.current_mut().split.panes[1].id = 1;
    assert!(scope(&w, &tabs, 0).split_row(&[]).is_none());
}

#[test]
fn suspended_groups_keep_the_first_visible_entry_in_sidebar_order() {
    let mut w = Workspace::default();
    let root = w.create_folder("First".into());
    let last = w.create_folder("Last".into());
    let child = w.create_subfolder(root, "Child").unwrap();
    let mut tabs = websites(&w);
    tabs[0].tier = Tier::Pinned(Some(last));
    tabs[1].tier = Tier::Pinned(Some(child));
    tabs[2].tier = Tier::Pinned(Some(last));
    tabs[3].tier = Tier::Pinned(None);
    w.current_mut().split.insert(1, 2, false);
    let anchor = |w: &Workspace| {
        let model = scope(w, &tabs, 4);
        let rows = entries(&model);
        let group = rows
            .iter()
            .find_map(|r| match r {
                Row::Split(g) => Some(g),
                _ => None,
            })
            .unwrap();
        assert_eq!(model.current_indices(), [3, 0, 1, 2, 4]);
        group.anchor()
    };
    assert_eq!(anchor(&w), Some(1));
    w.current_mut().folders[0].collapsed = true;
    assert_eq!(anchor(&w), Some(0));
    w.current_mut().split.insert(2, 4, false);
    let model = scope(&w, &tabs, 4);
    let rows = entries(&model);
    assert!(matches!(rows[0], Row::Split(g) if g.anchor()==Some(3) && g.indent()==0.));
}

#[test]
fn full_groups_only_accept_reordering_scoped_members() {
    let mut w = Workspace::default();
    let tabs = websites(&w);
    for host in 1..4 {
        assert!(w.current_mut().split.insert(host, host + 1, false));
    }
    for active in [0, 4] {
        let model = scope(&w, &tabs, active);
        assert!(model.can_drop_on_pane(3, 2));
        assert!(!model.can_drop_on_pane(2, 2));
        assert!(!model.can_drop_on_pane(2, 5));
        assert!(!model.can_drop_on_pane(5, 4));
        assert_eq!(model.can_drop_on_page(3, 2), active == 0);
        assert_eq!(model.can_drop_on_page(5, 4), active == 4);
        assert!(!model.can_drop_on_page(2, 5));
    }
}

#[test]
fn page_drops_only_accept_visible_targets_and_tabs_in_the_current_space() {
    let w = Workspace::default();
    let mut tabs = websites(&w);
    tabs[2].profile += 1;
    tabs[3].space += 1;
    tabs[4].tier = Tier::Peek { parent: 1 };
    let mut model = scope(&w, &tabs, 0);
    assert!(model.can_drop_on_page(1, 2));
    assert!(!model.can_drop_on_page(2, 1));
    for source in [1, 3, 4, 5, 6] {
        assert!(!model.can_drop_on_page(1, source));
    }
    model.fullscreen = true;
    assert!(!model.can_drop_on_page(1, 2));
    assert!(!scope(&w, &tabs, 4).can_drop_on_page(1, 2));
}

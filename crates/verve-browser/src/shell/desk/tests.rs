use super::*;

impl DeskTab for SavedTab {
    fn with_entry<R>(&self, read: impl FnOnce(Entry<'_>) -> R) -> R {
        read(Entry {
            meta: self.meta(),
            pin: self.pin.as_ref(),
            url: &self.url,
            title: &self.title,
        })
    }

    fn place(&mut self, meta: TabMeta, pin: Option<Arc<Pin>>) {
        self.space = meta.space;
        self.tier = meta.tier;
        self.last_seen = meta.last_seen;
        self.pin = pin;
    }
}

fn tab(workspace: &Workspace) -> SavedTab {
    SavedTab {
        id: 7,
        space: workspace.active,
        profile: workspace.current().profile,
        tier: Tier::Today,
        pin: None,
        url: "https://example.test/".into(),
        title: "Project".into(),
        last_seen: 0,
    }
}

#[test]
fn stale_folder_actions_leave_the_favorite_and_session_untouched() {
    let mut w = Workspace::default();
    let mut tabs = [tab(&w)];
    let folder = w.create_folder("Original".into());
    let favorite = favorite_tier(&mut w, &tabs[0]).unwrap();
    change_tier(&mut w, &mut tabs, 0, favorite, 1).unwrap();
    w.active = w.create_space("Other".into(), Some(w.current().profile));
    assert!(!change_tier(&mut w, &mut tabs, 0, Tier::Pinned(Some(folder)), 2).unwrap());
    assert_eq!(w.favorites.len(), 1);
    assert_eq!(tabs[0].tier, favorite);
    assert_eq!(tabs[0].last_seen, 1);
}

#[test]
fn pinning_a_shared_favorite_preserves_its_entry_and_other_profiles() {
    let mut w = Workspace::default();
    let mut tabs = vec![tab(&w)];
    let favorite = favorite_tier(&mut w, &tabs[0]).unwrap();
    assert!(favorite_tier(&mut w, &tabs[0]).is_err());
    change_tier(&mut w, &mut tabs, 0, favorite, 1).unwrap();
    let home = w.active;
    w.active = w.create_space("Work".into(), None);
    tabs.push(SavedTab {
        id: 8,
        tier: favorite,
        ..tab(&w)
    });
    w.active = w.create_space("New".into(), Some(tabs[0].profile));
    w.current_mut().selected = Some(7);
    tabs[0].url = "data:text/html,private".into();
    tabs[0].title = "private".into();
    change_tier(&mut w, &mut tabs, 0, Tier::Pinned(None), 2).unwrap();
    assert!(w.favorites.is_empty());
    assert_eq!(tabs[1].tier, Tier::Today);
    assert_eq!(tabs[1].last_seen, 2);
    assert_eq!(tabs[0].space, w.active);
    assert_eq!(w.current().selected, Some(7));
    let saved = tabs[0].with_entry(|entry| {
        assert!(entry.saved().is_none());
        assert_eq!(entry.display_title(&w), "Project");
        entry.workspace_entry().unwrap()
    });
    assert_eq!(saved.url, "https://example.test/");
    assert!(saved.title.is_empty());
    w.active = home;
    let scope = Tabs {
        workspace: &w,
        tabs: &tabs,
        active: 0,
        fullscreen: false,
    };
    assert_eq!(scope.pinned_index(7), None);
}

#[test]
fn pin_edits_do_not_mutate_queued_workspace_snapshots() {
    let mut pin = Pin::new("https://example.test/");
    let snapshot = pin.clone().unwrap();
    assert!(set_pin_name(&mut pin, Some("Project".into())));
    assert!(replace_pin(&mut pin, "data:text/plain,private").is_err());
    assert!(replace_pin(&mut pin, "https://example.test/new").unwrap());
    assert_eq!(snapshot.url, "https://example.test/");
    assert_eq!(snapshot.label, None);
    assert_eq!(pin.unwrap().label.as_deref(), Some("Project"));
}

#[test]
fn archive_skips_visible_and_fixed_tabs_and_restores_only_within_profile() {
    let mut w = Workspace::default();
    let mut saved = tab(&w);
    let now = Expiry::Day.deadline(0).unwrap();
    let mut check = ArchiveCheck::new(Expiry::Day, now).unwrap();
    let unused = || -> &'static mut TabSession { panic!("unexpected session access") };
    assert!(!check.due(saved.meta(), false, unused));
    assert!(!check.due(
        TabMeta {
            tier: Tier::Pinned(None),
            ..saved.meta()
        },
        true,
        unused
    ));
    saved.last_seen = 2_500;
    assert!(!check.due(saved.meta(), true, unused));
    assert_eq!(check.delay(), Duration::from_millis(2_500));
    assert!(!check.archive(&mut w, None, false));
    let profile = saved.profile;
    assert!(check.archive(&mut w, Some(saved), false));
    w.active = w.create_space("Unrelated".into(), None);
    assert!(take_archived(&mut w, 7, now).is_none());
    w.active = w.create_space("Related".into(), Some(profile));
    let restored = take_archived(&mut w, 7, now).unwrap();
    assert_eq!(restored.space, w.active);
    assert_eq!(restored.last_seen, now);
    assert!(w.archive.is_empty());
}

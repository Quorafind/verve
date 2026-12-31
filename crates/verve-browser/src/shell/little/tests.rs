use super::*;
use crate::workspace::WorkspaceFile;

#[test]
fn cold_transfer_reuses_identity_and_reopens_from_the_first_workspace_save() {
    let dir = tempfile::tempdir().expect("workspace directory");
    let cold = WorkspaceFile::read(dir.path()).expect("cold Little");
    assert!(!cold.loaded);
    assert!(!dir.path().join("workspace.json").exists());
    let source = Origin::of(&cold.workspace);
    let (file, mut main) =
        WorkspaceFile::open(dir.path(), async_channel::bounded(1).0).expect("main window");
    assert!(!main.loaded);
    assert_ne!(
        main.workspace.profiles[0].identity,
        cold.workspace.profiles[0].identity
    );
    source.bind(&mut main.workspace, main.loaded);
    assert_eq!(main.workspace.spaces.len(), 1);
    assert_eq!(main.workspace.profiles.len(), 1);
    assert_eq!(main.workspace.active, cold.workspace.active);
    assert_eq!(
        source.profile_in(&main.workspace),
        Some(cold.workspace.current().profile)
    );
    file.save(main.workspace, Vec::new());
    drop(file);
    let reopened = WorkspaceFile::read(dir.path()).expect("saved workspace");
    assert!(reopened.loaded);
    assert_eq!(
        source.profile_in(&reopened.workspace),
        Some(reopened.workspace.current().profile)
    );
}

#[test]
fn loaded_workspace_with_reused_numbers_keeps_its_own_identity_and_settings() {
    let mut original = Workspace::default();
    original.current_mut().name = "Personal".into();
    let source = Origin::of(&original);
    let mut replacement = Workspace::default();
    replacement.record_history = false;
    replacement.current_mut().name = "Work".into();
    let work = replacement.current().clone();
    let work_identity = replacement.profiles[0].identity;
    assert_eq!(original.current().profile, work.profile);
    assert!(source.profile_in(&replacement).is_none());
    source.bind(&mut replacement, true);
    assert_eq!(replacement.profiles[0].identity, work_identity);
    assert_eq!(replacement.spaces[0].profile, work.profile);
    assert_eq!(replacement.spaces[0].name, "Work");
    assert!(!replacement.record_history);
    let personal = source
        .profile_in(&replacement)
        .expect("isolated personal profile");
    assert_ne!(personal, work.profile);
    assert_eq!(replacement.current().profile, personal);
    source.bind(&mut replacement, true);
    assert_eq!(replacement.profiles.len(), 2);
    assert_eq!(replacement.spaces.len(), 2);
}

#[test]
fn fresh_memory_sessions_do_not_inherit_an_identity_but_child_windows_do() {
    let mut source_workspace = Workspace::default();
    source_workspace.active = source_workspace.create_space("Research".into(), None);
    source_workspace.record_history = false;
    source_workspace.current_mut().selected = Some(42);
    source_workspace.current_mut().split.insert(42, 43, false);
    let source = Origin::of(&source_workspace);
    let mut child = Workspace::default();
    source.bind(&mut child, false);
    assert_eq!(child.profiles.len(), 1);
    assert_eq!(child.spaces.len(), 1);
    assert_eq!(child.active, source_workspace.active);
    assert_eq!(child.current().profile, source_workspace.current().profile);
    assert_eq!(source.profile_in(&child), Some(child.current().profile));
    assert_eq!(child.current().selected, None);
    assert!(child.current().split.panes.is_empty());
    assert!(!child.record_history);
    assert_eq!(child.next_id(), source_workspace.next_id());
    let after_restart = Workspace::default();
    assert!(source.profile_in(&after_restart).is_none());
}

#[test]
fn child_inherits_only_its_own_boosts_and_transfer_keeps_other_accounts_intact() {
    use crate::boosts::Boost;
    let mut workspace = Workspace::default();
    let personal = workspace.current().profile;
    let work_space = workspace.create_space("Work".into(), None);
    workspace.active = work_space;
    let work = workspace.current().profile;
    let site = "https://example.org";
    let rule = |name: &str| Boost {
        css: format!(".{name} {{ display: none; }}"),
        ..Boost::default()
    };
    workspace.boosts.set(personal, site, rule("personal"));
    workspace.boosts.set(work, site, rule("work"));
    let all_rules = workspace.boosts.clone();
    let source = Origin::of(&workspace);
    let mut child = Workspace::default();
    source.bind(&mut child, false);
    assert_eq!(child.boosts.rule(work, site), Some(&rule("work")));
    assert_eq!(child.boosts.rule(personal, site), None);
    assert_eq!(
        child.boosts.for_profile(personal),
        crate::boosts::BoostStore::default()
    );
    child.boosts.set(work, site, rule("new"));
    source.bind(&mut workspace, true);
    assert_eq!(workspace.profiles.len(), 2);
    assert_eq!(workspace.spaces.len(), 2);
    assert_eq!(workspace.boosts, all_rules);
}

#[test]
fn a_kept_link_follows_the_account_and_prefers_its_original_space() {
    let mut workspace = Workspace::default();
    let origin = Origin::of(&workspace);
    let (first, profile) = (workspace.active, workspace.current().profile);
    let second = workspace.create_space("Second".into(), Some(profile));
    workspace.active = workspace.create_space("Other account".into(), None);
    assert!(!origin.is_current(&workspace));
    assert_eq!(origin.space_in(&workspace), Some(first));
    workspace.spaces.retain(|s| s.id != first);
    assert_eq!(origin.space_in(&workspace), Some(second));
    origin.bind(&mut workspace, true);
    assert_eq!(workspace.active, second);
    assert!(origin.is_current(&workspace));
    let other = workspace
        .profiles
        .iter_mut()
        .find(|p| p.id == profile)
        .expect("original profile");
    other.identity[0] ^= 1;
    assert_eq!(origin.space_in(&workspace), None);
}

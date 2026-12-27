use std::fs;

use tempfile::tempdir;

use super::Location::*;
use super::*;

#[test]
fn custom_locations_survive_restart_and_reset_without_moving_old_data() {
    let home = tempdir().expect("bootstrap");
    let root = home.path().join("用户目录");
    let external = tempdir().expect("external directory");
    let mut locations = Locations::load(&root).expect("initial locations");
    let old_file = root.join("workspace.json");
    fs::write(&old_file, "keep").expect("marker");
    let kinds = [Profiles, History, Snapshots, Cache, Profile(5)];
    for kind in kinds {
        locations
            .set(kind, Some(external.path().to_owned()))
            .expect("select");
        assert!(locations.changed(kind));
        assert!(locations.is_custom(kind));
        assert!(locations.path(kind).starts_with(&root));
        assert!(locations.pending_path(kind).starts_with(external.path()));
    }
    let mut restarted = Locations::load(&root).expect("reload");
    for kind in kinds {
        assert_eq!(restarted.path(kind), locations.pending_path(kind));
        assert!(!restarted.changed(kind));
        restarted.set(kind, None).expect("reset");
    }
    let restored = Locations::load(&root).expect("reload reset");
    for kind in kinds {
        assert_eq!(restored.path(kind), locations.path(kind));
        assert!(!restored.is_custom(kind));
    }
    assert_eq!(fs::read_to_string(old_file).expect("preserved"), "keep");
}

#[test]
fn individual_profile_can_override_and_inherit_the_profiles_directory_again() {
    let home = tempdir().expect("bootstrap");
    let common = tempdir().expect("profiles");
    let separate = tempdir().expect("profile");
    let mut locations = Locations::load(home.path()).expect("initial");
    locations
        .set(Profiles, Some(common.path().to_owned()))
        .expect("profiles");
    locations
        .set(Profile(1), Some(separate.path().to_owned()))
        .expect("custom profile");
    assert!(
        locations
            .pending_path(Profile(1))
            .starts_with(separate.path())
    );
    assert!(
        locations
            .pending_path(Profile(2))
            .starts_with(common.path())
    );
    assert!(!locations.is_custom(Profile(2)));
    locations.set(Profile(1), None).expect("inherit");
    assert_eq!(
        locations.pending_path(Profile(1)),
        locations.pending_path(Profiles).join("1")
    );
    assert_ne!(
        locations.pending_path(Profile(1)),
        locations.pending_path(Profile(2))
    );
}

#[test]
fn workspaces_using_one_external_folder_do_not_reuse_profile_numbers() {
    let first = tempdir().expect("bootstrap");
    let second = tempdir().expect("workspace");
    let shared = tempdir().expect("external");
    let mut locations = Locations::load(first.path()).expect("initial");
    for kind in [Profile(1), History] {
        locations
            .set(kind, Some(shared.path().to_owned()))
            .expect("external");
    }
    let first_profile = locations.pending_path(Profile(1));
    let first_history = locations.pending_path(History);
    locations
        .set(Workspace, Some(second.path().to_owned()))
        .expect("switch");
    assert_eq!(locations.path(Workspace), first.path());
    assert_eq!(locations.pending_path(Workspace), second.path());
    assert!(
        locations.set(History, None).is_err(),
        "restart before changing workspaces"
    );
    let mut reopened = Locations::load(first.path()).expect("reload");
    assert_eq!(reopened.path(Workspace), second.path());
    assert!(!reopened.is_custom(Profile(1)));
    for kind in [Profile(1), History] {
        reopened
            .set(kind, Some(shared.path().to_owned()))
            .expect("second external");
    }
    assert_ne!(first_profile, reopened.pending_path(Profile(1)));
    assert_ne!(first_history, reopened.pending_path(History));
    reopened.set(Workspace, None).expect("reset");
    let first_again = Locations::load(first.path()).expect("original");
    assert_eq!(first_again.path(Workspace), first.path());
    assert!(first_again.path(Profile(1)).starts_with(shared.path()));
    let second_again = Locations::load(second.path()).expect("second");
    assert_ne!(first_again.path(Profile(1)), second_again.path(Profile(1)));
    assert_ne!(first_again.path(History), second_again.path(History));
}

#[test]
fn invalid_input_and_corrupt_files_never_overwrite_a_working_config() {
    let home = tempdir().expect("bootstrap");
    let mut locations = Locations::load(home.path()).expect("initial");
    let file = home.path().join(Folders::FILE);
    fs::write(&file, "{").expect("malformed config");
    assert!(Locations::load(home.path()).is_err());
    assert!(locations.set(Cache, Some(file.clone())).is_err());
    assert!(
        locations
            .set(Workspace, Some(PathBuf::from("relative")))
            .is_err()
    );
    assert!(
        locations
            .set(History, Some(home.path().to_owned()))
            .is_err()
    );
    assert!(!locations.changed(History));
    assert_eq!(fs::read_to_string(file).expect("preserved"), "{");
}

#[test]
fn stale_settings_cannot_drop_a_concurrent_change() {
    let home = tempdir().expect("bootstrap");
    let mut first = Locations::load(home.path()).expect("first window");
    let mut stale = first.clone();
    first
        .set(History, Some(home.path().to_owned()))
        .expect("valid");
    assert!(stale.set(Snapshots, Some(home.path().to_owned())).is_err());
    let restored = Locations::load(home.path()).expect("restart");
    assert!(restored.is_custom(History));
    assert!(!restored.is_custom(Snapshots));
}

#[test]
fn a_conflicting_file_at_the_final_partition_preserves_the_last_good_directory() {
    let home = tempdir().expect("bootstrap");
    let external = tempdir().expect("external");
    let mut locations = Locations::load(home.path()).expect("workspace");
    locations
        .set(History, Some(external.path().to_owned()))
        .expect("select history");
    let conflict = home.path().join("history");
    fs::write(&conflict, "unchanged").expect("simulated conflict");
    assert!(locations.set(History, None).is_err());
    let restarted = Locations::load(home.path()).expect("still available");
    assert_eq!(restarted.path(History), locations.pending_path(History));
    assert_eq!(
        fs::read_to_string(conflict).expect("original file"),
        "unchanged"
    );
}

#[test]
fn memory_mode_disables_both_disk_caches_and_explicit_paths_override_only_gui_defaults() {
    let home = tempdir().expect("bootstrap");
    let normal = Startup {
        locations: Some(Locations::load(home.path()).expect("initial")),
        error: None,
    };
    let memory = Startup {
        locations: None,
        error: None,
    };
    let override_dir = home.path().join("custom");
    for leaf in ["http_cache", "browser-code-cache"] {
        assert_eq!(cache_path(None, None, leaf), None);
        assert_eq!(
            cache_path(Some(&normal), None, leaf),
            Some(home.path().join("cache").join(leaf))
        );
        assert_eq!(cache_path(Some(&memory), None, leaf), Some(PathBuf::new()));
        assert_eq!(
            cache_path(Some(&normal), Some(override_dir.clone()), leaf),
            Some(override_dir.clone())
        );
        assert_eq!(
            cache_path(Some(&memory), Some(override_dir.clone()), leaf),
            Some(PathBuf::new())
        );
    }
}

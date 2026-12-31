use super::BrowserShortcut::*;
use super::*;
use crate::workspace::{Favorite, Pin, SavedTab};

fn tab(w: &Workspace, id: u64, title: &str) -> SavedTab {
    SavedTab {
        id,
        space: w.active,
        profile: w.current().profile,
        tier: Tier::Today,
        pin: None,
        title: title.into(),
        url: format!("https://example.org/{id}"),
        last_seen: 0,
    }
}

fn scope<'a>(workspace: &'a Workspace, tabs: &'a [SavedTab]) -> Tabs<'a, SavedTab> {
    Tabs {
        workspace,
        tabs,
        active: 0,
        fullscreen: false,
    }
}

fn key(key: &str) -> KeyInput<'_> {
    KeyInput {
        key,
        ..Default::default()
    }
}

/// 按住菜单快捷键修饰键。
fn ctrl(name: &str) -> KeyInput<'_> {
    KeyInput::accel_key(name)
}

#[test]
fn new_pane_accepts_shifted_punctuation_on_windows_and_other_hosts() {
    let w = Workspace::default();
    let tabs = [tab(&w, 1, "Original")];
    let scope = scope(&w, &tabs);
    for (key, shift) in [("+", false), ("+", true), ("=", true)] {
        let key = KeyInput { shift, ..ctrl(key) };
        assert_eq!(scope.desk_shortcut(key), Some(Command(Action::NewPane)));
    }
    assert_eq!(scope.desk_shortcut(ctrl("=")), None);
    // 清除浏览数据沿用各系统其他浏览器的按键，不带 Shift 时仍用于编辑文字。
    let clear = if cfg!(target_os = "macos") {
        "backspace"
    } else {
        "delete"
    };
    assert_eq!(scope.desk_shortcut(ctrl(clear)), None);
    assert_eq!(
        scope.desk_shortcut(KeyInput {
            shift: true,
            ..ctrl(clear)
        }),
        Some(Command(Action::Settings(Section::Storage)))
    );
    assert_eq!(scope.desk_shortcut(key("+")), None);
}

#[test]
fn feedback_shortcut_and_search_choose_the_same_local_action() {
    let press = KeyInput {
        shift: true,
        ..ctrl("p")
    };
    for fullscreen in [false, true] {
        assert_eq!(
            press.window_shortcut(fullscreen),
            Some(Command(Action::CopyFeedbackReport))
        );
    }
    let held = KeyInput {
        held: true,
        ..press
    };
    assert_eq!(held.window_shortcut(false), Some(Consume));
    assert_eq!(ctrl("p").window_shortcut(false), None);
    assert_eq!(KeyInput { alt: true, ..press }.window_shortcut(false), None);
    let w = Workspace::default();
    let tabs = [tab(&w, 1, "Example")];
    let s = scope(&w, &tabs);
    assert_eq!(s.desk_shortcut(press), None);
    for query in [">feedback", ">quick feedback", ">performance", ">crash"] {
        let (rows, actions) = s.results(Mode::Search, query);
        assert_eq!(
            actions.first(),
            Some(&Action::CopyFeedbackReport),
            "{query}"
        );
        assert_eq!(
            rows[0].hint,
            crate::shell::components::chord(FEEDBACK_SHORTCUT)
        );
    }
    assert!(
        !scope(&w, &[])
            .results(Mode::Search, ">feedback")
            .1
            .contains(&Action::CopyFeedbackReport)
    );
}

#[test]
fn close_keys_target_one_tab_and_leave_alt_f4_to_the_system() {
    use crate::shell::keys::LittleShortcut;
    let w = Workspace::default();
    let tabs = [tab(&w, 7, "Settings")];
    let scope = scope(&w, &tabs);
    for name in ["w", "f4"] {
        let press = ctrl(name);
        let held = KeyInput {
            held: true,
            ..press
        };
        assert_eq!(scope.desk_shortcut(press), Some(Command(Action::Close(7))));
        assert_eq!(scope.desk_shortcut(held), Some(Consume));
        assert_eq!(press.little_shortcut(true), Some(LittleShortcut::Close));
        assert_eq!(held.little_shortcut(true), Some(LittleShortcut::Consume));
    }
    let alt_f4 = KeyInput {
        alt: true,
        ..key("f4")
    };
    assert_eq!(scope.desk_shortcut(alt_f4), None);
    assert_eq!(alt_f4.little_shortcut(true), None);
    assert_eq!(scope.desk_shortcut(key("f4")), None);
}

#[test]
fn tab_keys_follow_display_order_and_wrap_in_both_directions() {
    let w = Workspace::default();
    let mut tabs: Vec<_> = (10..20).map(|id| tab(&w, id, "")).collect();
    tabs[2].tier = Tier::Pinned(None);
    let mut s = scope(&w, &tabs);
    let jump = |id| Some(Command(Action::Tab(id)));
    // 第九个快捷键总是选最后一项。快捷键使用侧栏顺序，动作使用稳定 ID。
    for (name, id) in ["1", "2", "3", "4", "5", "6", "7", "8", "9"]
        .into_iter()
        .zip([12, 10, 11, 13, 14, 15, 16, 17, 19])
    {
        assert_eq!(s.desk_shortcut(ctrl(name)), jump(id));
    }
    s.active = 9;
    assert_eq!(s.desk_shortcut(ctrl("tab")), jump(12));
    s.active = 2;
    let mut cmd = KeyInput {
        platform: true,
        ..key("tab")
    };
    assert_eq!(s.desk_shortcut(cmd), jump(10));
    cmd.shift = true;
    assert_eq!(s.desk_shortcut(cmd), jump(19));
    cmd.alt = true;
    assert_eq!(s.desk_shortcut(cmd), None);
    assert_eq!(s.desk_shortcut(key("tab")), None);
    assert_eq!(
        scope(&w, &tabs[..2]).desk_shortcut(ctrl("3")),
        Some(Consume)
    );
}

#[test]
fn peek_reserves_focus_and_dismissal_but_leaves_fullscreen_escape_to_window() {
    let w = Workspace::default();
    let mut tabs = [tab(&w, 1, ""), tab(&w, 2, "")];
    tabs[0].tier = Tier::Peek { parent: 2 };
    let mut s = scope(&w, &tabs);
    assert_eq!(s.desk_shortcut(ctrl("tab")), Some(Consume));
    assert_eq!(s.desk_shortcut(ctrl("d")), None);
    assert_eq!(s.desk_shortcut(ctrl("l")), Some(KeepAndFocusAddress));
    let keep = KeyInput {
        shift: true,
        ..ctrl("enter")
    };
    assert_eq!(s.desk_shortcut(keep), Some(Command(Action::Keep)));
    let escape = key("escape");
    assert_eq!(s.desk_shortcut(escape), Some(DismissPeek));
    s.fullscreen = true;
    assert_eq!(s.desk_shortcut(escape), None);
    assert_eq!(escape.window_shortcut(true), Some(ExitPageFullscreen));
}

#[test]
fn window_capture_and_bubbling_have_separate_bindings() {
    assert_eq!(
        key("f11").window_shortcut(false),
        Some(ToggleWindowFullscreen)
    );
    assert_eq!(ctrl("f11").window_shortcut(false), None);
    assert_eq!(
        ctrl("s").window_shortcut(false),
        Some(Command(Action::Sidebar))
    );
    assert_eq!(ctrl("s").window_shortcut(true), None);
    assert_eq!(key("escape").window_shortcut(false), None);
    assert_eq!(key("escape").global_shortcut(), Some(StopLoading));
    assert_eq!(ctrl("l").window_shortcut(false), None);
    assert_eq!(ctrl("l").global_shortcut(), Some(FocusAddress));
    assert_eq!(key("f5").global_shortcut(), Some(Command(Action::Reload)));
    assert_eq!(ctrl("f").global_shortcut(), Some(Command(Action::Find)));
    for shift in [false, true] {
        let next = KeyInput { shift, ..ctrl("g") };
        assert_eq!(
            next.global_shortcut(),
            Some(Command(Action::FindNext(!shift)))
        );
    }
    for (name, step) in [("=", Step::In), ("-", Step::Out), ("0", Step::Reset)] {
        let zoom = Some(Command(Action::Zoom(step)));
        assert_eq!(ctrl(name).global_shortcut(), zoom);
        assert_eq!(key(name).global_shortcut(), None);
    }
    assert_eq!(
        key("f3").global_shortcut(),
        Some(Command(Action::FindNext(true)))
    );
    // macOS 的 Option 加方向键按词移动光标。
    let mac = cfg!(target_os = "macos");
    let back = KeyInput {
        alt: true,
        ..key("left")
    };
    let expected = (!mac).then_some(Command(Action::Back));
    assert_eq!(back.global_shortcut(), expected);
    let bracket = KeyInput {
        platform: true,
        ..key("[")
    };
    assert_eq!(bracket.global_shortcut(), Some(Command(Action::Back)));
    assert_eq!(
        KeyInput {
            control: true,
            ..back
        }
        .global_shortcut(),
        None
    );
}

#[test]
fn spaces_switch_without_taking_the_text_selection_keys_of_the_platform() {
    let w = Workspace::default();
    let tabs = [tab(&w, 1, "")];
    let s = scope(&w, &tabs);
    let next = Some(Command(Action::Space(w.adjacent(1))));
    let mac = cfg!(target_os = "macos");
    let option = KeyInput {
        alt: true,
        ..ctrl("right")
    };
    let shift = KeyInput {
        shift: true,
        ..ctrl("right")
    };
    assert_eq!(s.desk_shortcut(option), next.filter(|_| mac));
    assert_eq!(s.desk_shortcut(shift), next.filter(|_| !mac));
}

#[cfg(target_os = "macos")]
#[test]
fn control_keys_belong_to_text_editing_on_macos() {
    let w = Workspace::default();
    let tabs = [tab(&w, 1, "")];
    let s = scope(&w, &tabs);
    for name in ["a", "d", "e", "f", "h", "k", "w"] {
        let press = KeyInput {
            control: true,
            ..key(name)
        };
        assert_eq!(s.desk_shortcut(press), None, "{name}");
        assert_eq!(press.window_shortcut(false), None, "{name}");
        assert_eq!(press.global_shortcut(), None, "{name}");
    }
    // Command+Tab 属于系统。
    let tab = KeyInput {
        control: true,
        ..key("tab")
    };
    assert!(s.desk_shortcut(tab).is_some());
}

#[test]
fn command_indices_expire_on_mode_change_and_history_uses_its_own_index() {
    let mut bar = CommandBar::default();
    let submit = PaletteEvent::Submit(Some(1), "查询".into());
    assert_eq!(bar.on_event(&submit), None);
    bar.open(Mode::Search);
    bar.set_choices(vec![Action::Go, Action::Tab(17)]);
    assert_eq!(
        bar.on_event(&submit),
        Some(CommandEvent::Execute(Action::Tab(17), "查询"))
    );
    let invalid = PaletteEvent::Submit(Some(usize::MAX), String::new());
    assert_eq!(bar.on_event(&invalid), None);
    bar.open(Mode::Spaces);
    assert_eq!(bar.on_event(&submit), None);
    assert_eq!(
        bar.on_event(&PaletteEvent::Cancel),
        Some(CommandEvent::Cancel)
    );
    for snapshots in [false, true] {
        let mode = Mode::History(snapshots);
        bar.open(mode);
        let changed = PaletteEvent::Changed("历史".into());
        assert_eq!(
            bar.on_event(&changed),
            Some(CommandEvent::Refresh(mode, "历史"))
        );
        assert_eq!(bar.on_event(&submit), Some(CommandEvent::Visit(1)));
        assert_eq!(
            bar.on_event(&PaletteEvent::Submit(None, String::new())),
            None
        );
    }
}

#[test]
fn folder_commands_resolve_paths_and_hide_invalid_destinations() {
    let mut w = Workspace::default();
    let root = w.create_folder("Root".into());
    let other = w.create_folder("Other".into());
    let tabs = [tab(&w, 7, "Project")];
    Name::NewSubfolder(root).apply(&mut w, " Doc\ns ");
    let docs = w.current().folders[2].id;
    assert_eq!(Mode::Name(Name::Folder(docs)).initial(&w), "Docs");
    let nested = w.create_subfolder(docs, "Nested").unwrap();
    let leaf = w.create_subfolder(nested, "Leaf").unwrap();
    let s = scope(&w, &tabs);
    let actions = s.results(Mode::ManageFolder(docs), "").1;
    assert!(actions.contains(&Action::Mode(Mode::Name(Name::Folder(docs)))));
    assert!(actions.contains(&Action::Mode(Mode::Name(Name::NewSubfolder(docs)))));
    assert!(actions.contains(&Action::Mode(Mode::MoveFolder(docs))));
    assert!(actions.contains(&Action::Tier(7, Tier::Pinned(Some(docs)))));
    assert_eq!(
        s.results(Mode::MoveFolder(docs), "").1,
        [
            Action::MoveFolder(docs, None),
            Action::MoveFolder(docs, Some(other)),
        ]
    );
    let (rows, actions) = s.results(Mode::Folder(7), "Leaf");
    assert_eq!(actions, [Action::Tier(7, Tier::Pinned(Some(leaf)))]);
    assert!(rows[0].detail.ends_with("Root › Docs › Nested"));
    let actions = s.results(Mode::ManageFolder(leaf), "").1;
    assert!(!actions.contains(&Action::Mode(Mode::Name(Name::NewSubfolder(leaf)))));
    assert!(s.results(Mode::ManageFolder(999), "").1.is_empty());
    assert!(s.results(Mode::MoveFolder(999), "").1.is_empty());
}

#[test]
fn names_are_cleaned_before_mutation_and_creation_returns_the_follow_up_action() {
    let mut w = Workspace::default();
    let active = w.active;
    assert_eq!(Name::NewFolder(None).apply(&mut w, "\t\0 "), None);
    assert!(w.current().folders.is_empty());
    let action = Name::NewFolder(Some(23)).apply(&mut w, "  资\n料 ");
    let folder = w.current().folders[0].id;
    assert_eq!(action, Some(Action::Tier(23, Tier::Pinned(Some(folder)))));
    assert_eq!(Mode::Name(Name::Folder(folder)).initial(&w), "资料");
    assert_eq!(Name::Profile.apply(&mut w, &"名".repeat(70)), None);
    assert_eq!(Mode::Name(Name::Profile).initial(&w), "名".repeat(64));
    let action = Name::NewSpace.apply(&mut w, "项目");
    let new = w.spaces.last().expect("new space");
    assert_eq!(action, Some(Action::Space(new.id)));
    assert_ne!(new.profile, w.current().profile);
    assert_eq!(w.active, active);
}

#[test]
fn empty_session_supports_search_without_an_active_tab() {
    let w = Workspace::default();
    let s = scope(&w, &[]);
    assert_eq!(s.desk_shortcut(ctrl("tab")), None);
    let (rows, actions) = s.results(Mode::Search, "");
    assert_eq!(rows.len(), actions.len());
    assert_eq!(actions.first(), Some(&Action::Go));
    assert!(s.results(Mode::Tab(999), "").1.is_empty());
    assert!(s.results(Mode::Search, "@").1.is_empty());
    assert!(!s.results(Mode::Search, ">").1.contains(&Action::Go));
}

#[test]
fn pinned_menu_tracks_the_live_address_and_search_uses_the_custom_name() {
    let w = Workspace::default();
    let mut tabs = [tab(&w, 1, "Current"), tab(&w, 2, "Site title")];
    tabs[1].tier = Tier::Pinned(None);
    tabs[1].pin = Pin::new(&tabs[1].url);
    let menu = |tabs: &[SavedTab]| scope(&w, tabs).results(Mode::Tab(2), "").1;
    let actions = menu(&tabs);
    assert!(actions.contains(&Action::Mode(Mode::Name(Name::Pinned(2)))));
    assert!(!actions.contains(&Action::ResetTabName(2)));
    assert!(!actions.contains(&Action::BackToPin(2)));
    assert!(!actions.contains(&Action::ReplacePin(2)));

    tabs[1].pin = Some(
        Pin {
            url: tabs[1].url.clone(),
            label: Some("项目资料".into()),
        }
        .into(),
    );
    tabs[1].url = "https://example.org/subpage".into();
    let s = scope(&w, &tabs);
    for (mode, query, expected) in [
        (Mode::Search, "@项目资料", Action::Tab(2)),
        (Mode::Split, "项目资料", Action::Split(2)),
    ] {
        let (rows, actions) = s.results(mode, query);
        assert_eq!(actions, [expected]);
        assert_eq!(rows[0].title, "项目资料");
        assert_eq!(rows[0].detail, tabs[1].url);
    }
    let actions = menu(&tabs);
    assert!(actions.contains(&Action::BackToPin(2)));
    assert!(actions.contains(&Action::ReplacePin(2)));
    assert!(actions.contains(&Action::ResetTabName(2)));
    tabs[1].url = "data:,session".into();
    let actions = menu(&tabs);
    assert!(actions.contains(&Action::BackToPin(2)));
    assert!(!actions.contains(&Action::ReplacePin(2)));

    tabs[1].pin = None;
    let actions = menu(&tabs);
    assert!(!actions.contains(&Action::Mode(Mode::Name(Name::Pinned(2)))));
    assert!(!actions.contains(&Action::BackToPin(2)));
    assert!(!actions.contains(&Action::ReplacePin(2)));
    tabs[1].url = "https://example.org/new".into();
    assert!(menu(&tabs).contains(&Action::ReplacePin(2)));
}

#[test]
fn favorite_name_uses_the_shared_entry_id_even_when_a_live_tab_has_its_own_title() {
    let mut w = Workspace::default();
    let mut tabs = [tab(&w, 1, "Current"), tab(&w, 2, "Live title")];
    tabs[1].tier = Tier::Favorite(17);
    w.favorites.push(Favorite {
        id: 17,
        title: "Original".into(),
        url: tabs[1].url.clone(),
    });
    let rename = Name::Favorite(17);
    let mode = Mode::Name(rename);
    let actions = scope(&w, &tabs).results(Mode::Tab(2), "").1;
    assert!(actions.contains(&Action::Mode(mode)));
    assert!(actions.contains(&Action::Favorite(2)));
    assert_eq!(mode.initial(&w), "Original");
    rename.apply(&mut w, "  书\n签  ");
    rename.apply(&mut w, "  ");
    Name::Favorite(2).apply(&mut w, "Wrong ID");
    Name::Pinned(17).apply(&mut w, "Wrong target");
    assert_eq!(mode.initial(&w), "书签");
    for (entries, action) in [
        (&tabs[..], Action::Tab(2)),
        (&tabs[..1], Action::Launch(17)),
    ] {
        let (rows, actions) = scope(&w, entries).results(Mode::Search, "@书签");
        assert_eq!(actions, [action]);
        assert_eq!(rows[0].title, "书签");
    }
}

#[test]
fn full_split_only_offers_valid_actions_and_can_be_managed_while_suspended() {
    let mut w = Workspace::default();
    for id in 2..=4 {
        assert!(w.current_mut().split.insert(id - 1, id, false));
    }
    let mut tabs = [1, 2, 3, 4, 5, 6].map(|id| tab(&w, id, "Page"));
    tabs[5].tier = Tier::Peek { parent: 1 };
    let mut s = scope(&w, &tabs);
    assert_eq!(
        s.results(Mode::Split, "").1,
        [Action::StopSplit, Action::Balance]
    );
    for id in [1, 3] {
        let menu = s.results(Mode::Tab(id), "").1;
        assert!(menu.contains(&Action::DetachPane(id)));
        assert!(menu.contains(&Action::StopSplit));
        assert!(!menu.contains(&Action::Split(id)));
    }
    let outside = s.results(Mode::Tab(5), "").1;
    assert!(!outside.contains(&Action::Split(5)));
    assert!(!outside.contains(&Action::DetachPane(5)));
    assert!(!outside.contains(&Action::StopSplit));

    s.active = 4;
    let suspended = s.results(Mode::Tab(2), "").1;
    assert!(suspended.contains(&Action::DetachPane(2)));
    assert!(suspended.contains(&Action::StopSplit));
    assert!(s.results(Mode::Split, "").1.contains(&Action::NewPane));

    s.active = 5;
    assert!(s.results(Mode::Split, "").1.is_empty());
    let preview = s.results(Mode::Tab(1), "").1;
    assert!(!preview.contains(&Action::DetachPane(1)));
    assert!(!preview.contains(&Action::StopSplit));
}

#[test]
fn tab_search_ranks_matches_and_split_only_offers_current_space() {
    let mut w = Workspace::default();
    let other = w.create_space("共享空间".into(), Some(w.current().profile));
    let separate = w.create_profile("其他账号".into());
    let mut tabs = [
        tab(&w, 1, "文档"),
        tab(&w, 2, "文档目录"),
        tab(&w, 3, "文档"),
        tab(&w, 4, "文档"),
        tab(&w, 5, "文档"),
    ];
    tabs[2].space = other;
    tabs[3].profile = separate;
    tabs[4].tier = Tier::Peek { parent: 1 };
    let s = scope(&w, &tabs);
    let (rows, actions) = s.results(Mode::Search, " @ 文档 ");
    let matches: Vec<_> = rows
        .iter()
        .zip(actions)
        .filter(|(_, a)| matches!(a, Action::Tab(_)))
        .map(|(r, a)| (r.title.as_str(), a))
        .collect();
    assert_eq!(
        matches,
        [("文档", Action::Tab(3)), ("文档目录", Action::Tab(2))]
    );
    let split = s.results(Mode::Split, "").1;
    assert!(split.contains(&Action::Split(2)));
    assert!(!split.contains(&Action::Split(3)));
    assert!(!split.contains(&Action::Split(4)));
    assert!(!s.results(Mode::Tab(2), "").1.contains(&Action::Freeze(2)));
    // 共享账号的其他空间可通过搜索切换，但旧菜单不能继续访问已离开作用域的标签。
    for id in [3, 4, 999] {
        let (rows, actions) = s.results(Mode::Tab(id), "");
        assert!(rows.is_empty() && actions.is_empty());
    }
}

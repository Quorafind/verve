//! 整窗验证组合行、真实拖放和玻璃。每项使用临时工作区，不加载任何外部网页。
use super::{Window, WorkspaceFile, capture_session, capture_window};
use verve_browser::shell::sidebar::ROW_HEIGHT;
use verve_browser::url_bar::START_URL;
use verve_browser::workspace::{Pin, SavedTab, SpaceColor, Tier, now_ms};

fn five_websites() -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("temporary split workspace");
    let (store, mut state) =
        WorkspaceFile::open(root.path(), async_channel::bounded(1).0).expect("open test workspace");
    let space = state.workspace.current_mut();
    space.selected = Some(3);
    assert!(space.split.insert(2, 3, false));
    assert!(space.split.insert(3, 4, false));
    let urls = [
        START_URL,
        "verve://settings",
        START_URL,
        "verve://flag",
        START_URL,
    ];
    let tabs = urls
        .into_iter()
        .enumerate()
        .map(|(i, url)| {
            let title = format!("Website {i}");
            SavedTab {
                id: i as u64 + 1,
                space: space.id,
                profile: space.profile,
                tier: Tier::Pinned(None),
                pin: Some(
                    Pin {
                        url: url.into(),
                        label: Some(title.clone()),
                    }
                    .into(),
                ),
                title,
                url: url.into(),
                last_seen: now_ms(),
            }
        })
        .collect();
    store.save(state.workspace, tabs);
    drop(store);
    root
}

fn assert_three_rows(w: &Window, ordered_ids: [u64; 3]) {
    let [left, top, width, height] = w.rect("split-row");
    assert_eq!(w.rect("tab-1")[1], top - ROW_HEIGHT);
    assert_eq!(w.rect("tab-5")[1], top + ROW_HEIGHT);
    let cell_width = (width - 6.) / 3.;
    let [_, page_top, _, page_height] = w.rect("browser-viewport");
    assert!(w.element("pane-controls").is_none());
    for (at, id) in ordered_ids.into_iter().enumerate() {
        let key = format!("tab-{id}");
        let label = format!("Website {}", id - 1);
        assert_eq!(w.element(&key).expect("split member")["label"], label);
        let [x, y, cw, ch] = w.rect(&key);
        assert!((x - (left + 2. + at as f32 * (cell_width + 1.))).abs() < 1.);
        assert!((cw - cell_width).abs() < 1.);
        assert!((y + ch / 2. - top - height / 2.).abs() < 1.);
        assert!(w.rect(&format!("split-title-{id}"))[2] <= cw);
        assert!(w.element(&format!("pane-badge-{id}")).is_none());
        let [_, top, _, height] = w.rect(&format!("viewport-{id}"));
        assert_eq!((top, height), (page_top, page_height));
        assert!(w.element(&format!("pane-header-{id}")).is_none());
    }
}

#[test]
fn grouped_tabs_reorder_resume_and_resize_without_moving_their_sidebar_neighbors() {
    let root = five_websites();
    let open = |script| capture_session(None, script, (1200, 800), Some(root.path()));
    assert_three_rows(&open(None), [2, 3, 4]);
    let moved = open(Some("rune-sidebar-group.json"));
    let restored = open(None);
    for w in [&moved, &restored] {
        assert_three_rows(w, [4, 2, 3]);
        let a = w.rect("viewport-4");
        let b = w.rect("viewport-2");
        let c = w.rect("viewport-3");
        assert!(a[0] < b[0] && b[0] < c[0]);
        assert!(
            (a[2] - b[2] - 104.).abs() < 3.,
            "expected a 52px resize: {a:?} {b:?}"
        );
        assert_eq!(w.rect("viewport"), c);
    }
    let single = open(Some("rune-split-detach.json"));
    assert!(single.element("split-row").is_none());
    assert!(single.element("divider-0").is_none());
    let top = single.rect("tab-1")[1];
    for i in 0..5 {
        assert_eq!(
            single.rect(&format!("tab-{}", i + 1))[1],
            top + i as f32 * ROW_HEIGHT
        );
    }
    let state = WorkspaceFile::read(root.path()).unwrap();
    assert_eq!(state.workspace.current().selected, Some(3));
    assert!(state.tabs.iter().all(|t| t.tier == Tier::Pinned(None)));
}

#[test]
fn dragging_to_a_page_splits_only_the_pointed_pane_and_keeps_the_chosen_side() {
    let root = five_websites();
    let (store, mut state) = WorkspaceFile::open(root.path(), async_channel::bounded(1).0).unwrap();
    let space = state.workspace.current_mut();
    space.split.panes.clear();
    space.selected = Some(1);
    store.save(state.workspace, state.tabs);
    drop(store);
    let open = |script| capture_session(None, script, (1200, 800), Some(root.path()));
    let dragging = open(Some("rune-drop-preview.json"));
    let [start, top, width, height] = dragging.rect("viewport-1");
    let [x, y, w, h] = dragging.rect("pane-drop");
    assert!(x >= start + width / 2. && x + w <= start + width);
    assert!(y >= top && y + h <= top + height);
    assert!(dragging.element("divider-0").is_none());
    assert!(
        WorkspaceFile::read(root.path())
            .unwrap()
            .workspace
            .current()
            .split
            .panes
            .is_empty()
    );
    let two = open(Some("rune-drop-page.json"));
    let [x, y, left, h] = two.rect("viewport-1");
    let [right, _, width, _] = two.rect("viewport-2");
    assert!(right > x && (left - width).abs() <= 1.);
    assert_eq!(two.rect("viewport"), two.rect("viewport-2"));
    assert!(two.element("pane-drop").is_none());
    let three = open(Some("rune-drop-pane.json"));
    let restored = open(None);
    for w in [&three, &restored] {
        // 标签 3 放在设置页的左半边。网页 1、2 的相对顺序和第一条分隔线不变。
        assert_eq!(w.rect("viewport-1"), [x, y, left, h]);
        assert_eq!(w.rect("divider-0"), two.rect("divider-0"));
        let [inserted, _, a, _] = w.rect("viewport-3");
        let [end, _, b, _] = w.rect("viewport-2");
        assert_eq!(inserted, right);
        assert!(inserted < end && (a - b).abs() <= 1.);
        assert_eq!(w.rect("viewport"), w.rect("viewport-3"));
        assert!(w.element("pane-active-3").is_some());
        assert!(w.element("pane-active-2").is_none());
        assert!(w.element("pane-drop").is_none());
        assert!(w.rect("tab-1")[0] < w.rect("tab-3")[0]);
        assert!(w.rect("tab-3")[0] < w.rect("tab-2")[0]);
    }
}

#[test]
fn narrow_nested_split_keeps_four_independent_targets() {
    let root = five_websites();
    let (store, mut state) = WorkspaceFile::open(root.path(), async_channel::bounded(1).0).unwrap();
    let workspace = &mut state.workspace;
    workspace.sidebar_width = 196.;
    let mut folder = workspace.create_folder("Workspace".into());
    for child in ["Team", "Projects", "December"] {
        folder = workspace.create_subfolder(folder, child).unwrap();
    }
    for tab in &mut state.tabs {
        tab.tier = Tier::Pinned(Some(folder));
    }
    let space = workspace.current_mut();
    space.selected = Some(2);
    assert!(space.split.insert(4, 5, false));
    store.save(state.workspace, state.tabs);
    drop(store);

    let w = capture_session(
        None,
        Some("rune-sidebar-narrow.json"),
        (1200, 800),
        Some(root.path()),
    );
    let [left, top, width, height] = w.rect("split-row");
    let mut edge = left;
    for id in 2..=5 {
        let key = format!("tab-{id}");
        let [x, y, cw, ch] = w.rect(&key);
        assert!(x >= edge && x + cw <= left + width);
        assert!(y >= top && y + ch <= top + height);
        assert!(cw >= 24.);
        assert!(w.element(&format!("split-title-{id}")).is_none());
        assert_eq!(
            w.element(&key).unwrap()["label"],
            format!("Website {}", id - 1)
        );
        edge = x + cw;
    }
    assert_eq!(w.rect("viewport"), w.rect("viewport-5"));
    let saved = WorkspaceFile::read(root.path()).unwrap();
    assert_eq!(saved.workspace.current().selected, Some(5));
}

#[test]
fn theme_blurs_the_page_while_the_panel_is_opening() {
    // 脚本在截图前 0.5 秒才打开面板并拖动。等入场动画结束会漏掉采样空图层的回归。
    let w = capture_window("--demo", Some("rune-theme-opening.json"), (1200, 800));
    let [x, y, ..] = w.rect("space-theme-panel");
    assert_eq!(w.element("space-theme-panel").unwrap()["backdropBlur"], 14.);
    let mut max_step = 0;
    // 取 Intensity 一行的留白，底下横跨示例网页的大标题。允许缓慢明暗变化，不能有清晰字边。
    for v in y as u32 + 144..y as u32 + 162 {
        for u in x as u32 + 84..x as u32 + 206 {
            max_step =
                max_step.max(w.frame.get_pixel(u, v)[0].abs_diff(w.frame.get_pixel(u - 1, v)[0]));
        }
    }
    assert!(
        max_step < 8,
        "sharp webpage text visible in glass: {max_step}"
    );
}

#[test]
fn changing_the_theme_persists_only_the_accepted_preview() {
    let root = tempfile::tempdir().unwrap();
    let open = |start, script| capture_session(start, script, (1200, 800), Some(root.path()));
    let changed = open(Some(START_URL), Some("rune-theme-apply.json"));
    assert!(changed.element("space-theme-panel").is_none());
    let state = WorkspaceFile::read(root.path()).unwrap();
    let space = state.workspace.current();
    assert_eq!(space.color, SpaceColor::Pine);
    assert!((71..=73).contains(&space.glass.intensity));
    assert!((29..=31).contains(&space.glass.grain));
    let restored = open(None, None);
    assert_eq!(
        changed.frame.get_pixel(72, 531),
        restored.frame.get_pixel(72, 531)
    );
}

#[test]
fn create_a_nested_folder_and_drop_a_tab_into_it() {
    let root = tempfile::tempdir().unwrap();
    capture_session(
        Some(START_URL),
        Some("rune-nested-folder.json"),
        (1200, 800),
        Some(root.path()),
    );
    let state = WorkspaceFile::read(root.path()).unwrap();
    let folders = &state.workspace.current().folders;
    assert_eq!(folders.len(), 2);
    assert_eq!(folders[0].name, "Reading");
    assert_eq!(folders[1].name, "Articles");
    assert_eq!(folders[1].parent, Some(folders[0].id));
    assert_eq!(state.tabs[0].tier, Tier::Pinned(Some(folders[1].id)));
    let w = capture_session(None, None, (1200, 800), Some(root.path()));
    assert_eq!(w.rect("folder-3")[1] + ROW_HEIGHT, w.rect("folder-4")[1]);
    assert_eq!(w.rect("folder-4")[1] + ROW_HEIGHT, w.rect("tab-1")[1]);
}

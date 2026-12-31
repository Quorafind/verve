use std::{fs, sync::Arc};

use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext, point, px, size};
use url::Url;
use verve_webview::GpuiMeasurer;

use super::*;
use crate::app::tests::{BACK, FORWARD, LOCATION, open_test_browser};
use crate::cookies::BrowserCookies;
use crate::protection::PageSite;
use crate::url_bar::START_URL;
use crate::workspace::WorkspaceFile;

mod tabs;

fn open_saved_settings<'a>(
    dir: &Path,
    section: Section,
    cx: &'a mut TestAppContext,
) -> (Entity<BrowserWindow>, &'a mut VisualTestContext) {
    let (browser, cx) = cx.add_window_view(|window, cx| {
        BrowserWindow::with_data_dir(
            vec![START_URL.into()],
            Arc::new(GpuiMeasurer::new(Arc::clone(cx.text_system()))),
            BrowserCookies::new(),
            async_channel::bounded(1).0,
            window,
            cx,
            Some(dir.to_owned()),
        )
    });
    browser.update_in(cx, |b, window, cx| b.open_settings(section, window, cx));
    cx.run_until_parked();
    (browser, cx)
}

fn saved_rules(browser: &BrowserWindow) -> Rules {
    let profile = browser.active_profile();
    let dir = browser.profile_dir(profile).expect("profile path");
    let saved = Rules::load(&dir).expect("saved protection rules");
    assert_eq!(saved, browser.protections[&profile]);
    assert!(!browser.settings.busy());
    saved
}

fn blocks(engine: &Protection, request: &str) -> bool {
    let site = PageSite::from_url(&Url::parse("https://reader.example/").unwrap());
    engine.blocks_hint(&site, &Url::parse(request).unwrap())
}

#[gpui::test]
fn protection_switches_update_rendered_state_live_policy_and_disk(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (browser, cx) = open_saved_settings(dir.path(), Section::Protection, cx);
    let engine = browser.read_with(cx, |b, _| b.cookies.protection().clone());
    let tracker = "https://www.google-analytics.com/collect";
    let ad = "https://a.doubleclick.net/script.js";
    assert!(blocks(&engine, tracker) && blocks(&engine, ad));
    for (selector, trackers, ads) in [
        ("settings-On-0", false, true),
        ("settings-On-1", false, false),
        ("settings-Off-0", true, false),
    ] {
        if cfg!(debug_assertions) {
            let bounds = cx.debug_bounds(selector).expect("rendered switch");
            cx.simulate_click(bounds.center(), Modifiers::default());
        } else {
            // 发布构建不记录调试选择器，通过键盘操作同一行。
            cx.simulate_keystrokes(if trackers { "up enter" } else { "down enter" });
        }
        cx.run_until_parked();
        browser.read_with(cx, |b, _| {
            let rules = saved_rules(b);
            assert_eq!((rules.trackers, rules.ads), (trackers, ads));
        });
        assert_eq!(blocks(&engine, tracker), trackers);
        assert_eq!(blocks(&engine, ad), ads);
        if cfg!(debug_assertions) {
            assert!(
                cx.debug_bounds(if trackers {
                    "settings-On-0"
                } else {
                    "settings-Off-0"
                })
                .is_some()
            );
            assert!(
                cx.debug_bounds(if ads {
                    "settings-On-1"
                } else {
                    "settings-Off-1"
                })
                .is_some()
            );
        }
    }
}

#[gpui::test]
fn long_exception_lists_are_paged_and_unreadable_rules_stay_read_only(cx: &mut TestAppContext) {
    let (browser, cx) = open_test_browser(vec![START_URL.into()], cx);
    browser.update_in(cx, |b, window, cx| {
        let profile = b.active_profile();
        let rules = b.protections.get_mut(&profile).expect("default rules");
        rules.paused = (0..50).map(|n| format!("host{n:02}.test")).collect();
        b.open_settings(Section::Protection, window, cx);
        let page = b.settings_rows(b.active, Section::Protection);
        assert!(page.len() < 30);
        assert!(!page.iter().any(|r| r.title == "host49.test"));
    });
    cx.simulate_resize(size(px(480.), px(330.)));
    cx.run_until_parked();
    cx.simulate_keystrokes("down down down enter down down down down enter");
    cx.run_until_parked();
    browser.read_with(cx, |b, _| {
        assert_eq!(b.active_settings().unwrap().exceptions_page, 2);
        assert!(
            b.settings_rows(b.active, Section::Protection)
                .iter()
                .any(|r| r.title == "host49.test")
        );
    });
    cx.simulate_keystrokes("up enter");
    cx.run_until_parked();
    browser.update_in(cx, |b, _, _| {
        let profile = b.active_profile();
        assert!(!b.protections[&profile].paused.contains("host49.test"));
        assert_eq!(b.protections[&profile].paused.len(), 49);
        b.protections.remove(&profile);
        for section in [Section::Protection, Section::Extensions] {
            assert!(
                b.settings_rows(b.active, section)
                    .iter()
                    .all(|row| row.controls.is_empty())
            );
        }
    });
}

#[gpui::test]
fn settings_tab_keeps_browser_shortcuts_and_profiles_do_not_share_rules(cx: &mut TestAppContext) {
    let (browser, cx) = open_test_browser(vec![START_URL.into()], cx);
    browser.update_in(cx, |b, window, cx| {
        b.open_settings(Section::Protection, window, cx)
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    browser.read_with(cx, |b, _| {
        let rules = &b.protections[&b.active_profile()];
        assert!(!rules.trackers && rules.ads);
        assert!(!b.settings.busy());
    });
    cx.simulate_keystrokes("right secondary-t");
    browser.read_with(cx, |b, _| {
        assert_eq!(b.active_settings().unwrap().section, Section::Extensions);
        assert!(b.palette_open());
        assert_eq!(b.tabs.len(), 2);
    });
    cx.simulate_keystrokes("escape left");
    browser.read_with(cx, |b, _| {
        assert_eq!(b.active_settings().unwrap().section, Section::Protection)
    });
    cx.simulate_keystrokes("secondary-w");
    browser.update_in(cx, |b, window, cx| {
        assert!(b.active_settings().is_none());
        let work = b.workspace.create_space("Work".to_owned(), None);
        b.switch_space(work, window, cx);
        assert!(b.protections[&b.active_profile()].trackers);
        b.open_settings(Section::Extensions, window, cx);
    });
    cx.run_until_parked();
    cx.simulate_click(point(px(2.), px(2.)), Modifiers::default());
    browser.read_with(cx, |b, _| {
        assert_eq!(b.active_settings().unwrap().section, Section::Extensions)
    });
}

#[gpui::test]
fn extension_picker_imports_a_copy_and_never_modifies_the_source(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("isolated plugin");
    let path = dir.path().join("Rules.txt");
    let content = "||ads.example.test^";
    fs::write(&path, content).expect("test rule");
    let (browser, cx) = open_saved_settings(dir.path(), Section::Extensions, cx);
    let engine = browser.read_with(cx, |b, _| b.cookies.protection().clone());
    let request = "https://ads.example.test/ad.png";
    assert!(!blocks(&engine, request));
    cx.simulate_keystrokes("tab enter");
    cx.simulate_path_prompt_response(|options| {
        assert!(options.files && !options.directories && !options.multiple);
        Some(vec![path.clone()])
    });
    cx.run_until_parked();
    browser.read_with(cx, |b, _| {
        let plugin = &saved_rules(b).plugins[0];
        assert!(plugin.enabled);
        assert_eq!(plugin.len(), 1);
    });
    assert!(blocks(&engine, request));
    cx.simulate_keystrokes("down down enter");
    cx.run_until_parked();
    browser.read_with(cx, |b, _| assert!(!saved_rules(b).plugins[0].enabled));
    if cfg!(debug_assertions) {
        assert!(cx.debug_bounds("settings-Off-2").is_some());
    }
    assert!(!blocks(&engine, request));
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(blocks(&engine, request));
    cx.simulate_keystrokes("up enter");
    cx.run_until_parked();
    browser.read_with(cx, |b, _| assert!(saved_rules(b).plugins.is_empty()));
    assert!(!blocks(&engine, request));
    assert_eq!(fs::read_to_string(path).expect("source retained"), content);
}

#[gpui::test]
fn storage_picker_respects_cancellation_and_applies_only_on_restart(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().expect("test workspace");
    let dest = tempfile::tempdir().expect("test history destination");
    let destination = dest.path().join("资料 archive ".repeat(6).trim_end());
    fs::create_dir(&destination).unwrap();
    let file = dir.path().join("storage-locations.json");
    let read_history = || {
        let data: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        data["history"].as_str().map(PathBuf::from)
    };
    let (browser, cx) = open_saved_settings(dir.path(), Section::Storage, cx);
    cx.simulate_resize(size(px(470.), px(320.)));
    cx.run_until_parked();
    // 自末尾反向导航，避开仅部分平台可用的站点存储开关。
    cx.simulate_keystrokes("up up up up up enter");
    cx.simulate_path_prompt_response(|options| {
        assert!(!options.files && options.directories && !options.multiple);
        None
    });
    cx.run_until_parked();
    assert!(!file.exists());
    browser.read_with(cx, |b, _| {
        assert!(!b.settings.busy());
        assert!(
            !b.locations
                .as_ref()
                .expect("paths")
                .changed(Location::History)
        );
    });
    cx.simulate_keystrokes("left right down enter");
    browser.read_with(cx, |b, _| assert!(!b.workspace.record_history));
    if BrowserCookies::CAN_PERSIST {
        cx.simulate_keystrokes("down enter");
        cx.run_until_parked();
        browser.read_with(cx, |b, _| assert!(b.cookies.is_saved()));
    }
    cx.simulate_keystrokes("left right up up up up up enter");
    cx.simulate_path_prompt_response(|_| Some(vec![destination.clone()]));
    cx.run_until_parked();
    assert_eq!(read_history().as_ref(), Some(&destination));
    let pending = browser.read_with(cx, |b, _| {
        let paths = b.locations.as_ref().expect("paths");
        assert!(paths.path(Location::History).starts_with(dir.path()));
        assert!(
            paths
                .pending_path(Location::History)
                .starts_with(&destination)
        );
        assert!(!paths.changed(Location::Snapshots));
        paths.pending_path(Location::History)
    });
    // 长路径可在紧凑面板内完整复制，重置后仍保留目录。
    cx.simulate_keystrokes("up up up up up up up enter");
    let copied = cx
        .read_from_clipboard()
        .and_then(|item| item.text())
        .unwrap();
    assert_eq!(PathBuf::from(copied), pending);
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    assert!(read_history().is_none());
    assert!(pending.is_dir());
    browser.read_with(cx, |b, _| {
        assert!(
            !b.locations
                .as_ref()
                .expect("paths")
                .changed(Location::History)
        );
    });
    // 等待写入队列正常退出后回读，避免用固定延时猜测工作线程何时完成。
    browser.update_in(cx, |b, _, _| drop(b.workspace_file.take()));
    let saved = WorkspaceFile::read(dir.path()).expect("saved storage switches");
    assert!(!saved.workspace.record_history);
    let profile = saved.workspace.current().profile;
    let current = saved
        .workspace
        .profiles
        .iter()
        .find(|p| p.id == profile)
        .unwrap();
    assert_eq!(current.persistent, BrowserCookies::CAN_PERSIST);
}

#[test]
fn invalid_pack_does_not_disable_the_current_policy_or_overwrite_it() {
    let directory = tempfile::tempdir().expect("isolated policy");
    let dir = directory.path();
    let settings = Rules::default();
    let engine = Protection::default();
    settings.save(dir).expect("write settings");
    let invalid = dir.join("unsupported.txt");
    fs::write(&invalid, "||example.test^$unsupported-condition").expect("test file");
    assert!(apply_rules(Change::Load(invalid), settings.clone(), &engine, Some(dir)).is_err());
    assert!(engine.enabled());
    assert_eq!(Rules::load(dir).expect("existing settings"), settings);
}

#[test]
fn pausing_is_host_scoped_and_reversible() {
    let mut rules = Rules::default();
    let host = Rules::site("https://News.Example.org/a?q=1").expect("host");
    let change = Change::Pause(host);
    change.clone().edit(&mut rules).expect("pause");
    assert!(rules.paused.contains("news.example.org"));
    assert!(!rules.paused.contains("example.org"));
    change.edit(&mut rules).expect("resume");
    assert!(rules.paused.is_empty());
}

#[test]
fn stale_plugin_indices_fail_without_changing_rules() {
    let mut rules = Rules::default();
    rules
        .plugins
        .push(Plugin::parse("Keep", "||keep.test^").unwrap());
    let original = rules.clone();
    for index in [rules.plugins.len(), usize::MAX] {
        for change in [Change::Toggle(index), Change::Remove(index)] {
            assert!(change.edit(&mut rules).is_err());
            assert_eq!(rules, original);
        }
    }
}

#[gpui::test]
fn removing_a_rule_in_another_tab_invalidates_the_previous_selection(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (browser, cx) = open_saved_settings(dir.path(), Section::Extensions, cx);
    let original = browser.update_in(cx, |b, _, cx| {
        let profile = b.active_profile();
        let rules = b.protections.get_mut(&profile).unwrap();
        rules.plugins = vec![
            Plugin::parse("First", "||first.test^").unwrap(),
            Plugin::parse("Second", "||second.test^").unwrap(),
        ];
        rules
            .paused
            .extend(["a.test".to_owned(), "b.test".to_owned()]);
        cx.notify();
        b.active
    });
    // 两个标签分别打开同一分区。第二页删掉首项后，第一页中的同一序号已指向另一项。
    for (section, select, change) in [
        (Section::Extensions, "down down", Change::Remove(0)),
        (
            Section::Protection,
            "down down down",
            Change::Pause("a.test".into()),
        ),
    ] {
        browser.update_in(cx, |b, w, cx| b.navigate_active(section.url(), w, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes(select);
        browser.update_in(cx, |b, w, cx| {
            assert_eq!(b.active, original);
            let selected = b.active_settings().unwrap().selected.unwrap();
            let previous = b
                .settings_rows(original, section)
                .into_iter()
                .flat_map(|row| row.controls)
                .filter_map(|control| control.action)
                .nth(selected);
            assert_eq!(previous, Some(Action::Rule(change.clone())));
            b.select_tab(0, w, cx);
            assert_ne!(b.active, original);
            b.navigate_active(section.url(), w, cx);
            b.settings_action(Action::Rule(change), w, cx);
            assert!(b.settings.busy());
            b.select_tab(original, w, cx);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        browser.read_with(cx, |b, _| {
            assert!(b.active_settings().unwrap().selected.is_none());
            let rules = saved_rules(b);
            assert_eq!(rules.plugins.len(), 1);
            assert_eq!(rules.plugins[0].name(), "Second");
            assert!(rules.paused.contains("b.test"));
            assert_eq!(
                rules.paused.contains("a.test"),
                section == Section::Extensions
            );
        });
    }
}

#[gpui::test]
fn clearing_data_asks_first_and_a_second_press_cancels(cx: &mut TestAppContext) {
    use verve_dom::CookieBackend;

    const URL: &str = "https://example.org/";
    let dir = tempfile::tempdir().expect("test workspace");
    let (browser, cx) = open_saved_settings(dir.path(), Section::Storage, cx);
    let state = |cx: &mut gpui::VisualTestContext| {
        browser.read_with(cx, |b, _| {
            let page = b.active_settings().expect("settings");
            (page.confirm, b.cookies.get(URL), page.selected)
        })
    };
    browser.read_with(cx, |b, _| b.cookies.set(URL, "account=1; Max-Age=60"));
    // 跳过历史开关和可用时的站点存储开关。
    let first = 1 + usize::from(BrowserCookies::CAN_PERSIST);
    cx.simulate_keystrokes("down down");
    if BrowserCookies::CAN_PERSIST {
        cx.simulate_keystrokes("down");
    }
    cx.simulate_keystrokes("enter");
    assert_eq!(
        state(cx),
        (Some(Data::Site), "account=1".into(), Some(first + 1))
    );
    cx.simulate_keystrokes("enter");
    assert_eq!(state(cx), (None, "account=1".into(), Some(first)));
    cx.simulate_keystrokes("enter up enter");
    cx.run_until_parked();
    assert_eq!(state(cx), (None, String::new(), Some(first)));
    browser.read_with(cx, |b, _| {
        assert!(!b.settings.busy());
        let (note, error) = b.active_settings().unwrap().note.as_ref().expect("note");
        assert!(note.starts_with("Site data cleared") && !error);
    });
    // 离开分区后不保留等待确认的状态。
    cx.simulate_keystrokes("enter left right");
    assert_eq!(state(cx).0, None);
}

#[gpui::test]
fn the_chosen_appearance_reaches_pages_and_new_tabs_and_is_saved(cx: &mut TestAppContext) {
    use crate::appearance::Appearance;

    let dir = tempfile::tempdir().expect("test workspace");
    let (browser, cx) = open_saved_settings(dir.path(), Section::Settings, cx);
    let choose = |choice, cx: &mut VisualTestContext| {
        browser.update_in(cx, |b, w, cx| {
            b.settings_action(Action::Appearance(choice), w, cx);
        });
        cx.run_until_parked();
        browser.read_with(cx, |b, _| b.dark)
    };
    // 测试平台的系统外观始终是浅色。
    assert!(!choose(Appearance::System, cx));
    assert!(choose(Appearance::Dark, cx));
    browser.update_in(cx, |b, w, cx| {
        b.open_tab_from(START_URL.into(), true, Opening::direct(true), w, cx);
        assert!(b.dark);
        let settings = b.tabs.iter().position(|tab| tab.settings.is_some());
        b.select_tab(settings.expect("settings tab"), w, cx);
    });
    assert!(!choose(Appearance::Light, cx));
    assert!(choose(Appearance::Dark, cx));
    browser.update_in(cx, |b, _, _| drop(b.workspace_file.take()));
    let saved = WorkspaceFile::read(dir.path()).expect("saved appearance");
    assert_eq!(saved.workspace.appearance, Appearance::Dark);
}

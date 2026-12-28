//! Electron 主进程、无头窗口和网页之间的组件协议。测试只访问应用提供的本地页面。

use crate::support::run;

#[cfg(not(feature = "browser-components"))]
#[test]
fn disabled_build_does_not_install_or_read_component_options() {
    let lines = run(r#"
        const w = new BrowserWindow({
            show: false,
            get browserComponents() { throw new Error('unexpected getter'); }
        });
        log(typeof w.setBrowserComponents, typeof w.getBrowserComponents,
            typeof w.setBrowserComponentVisible, typeof w.setBrowserCustomizing,
            typeof w.setBrowserTabs, typeof w.setBrowserControlVisible);
    "#);
    assert_eq!(
        lines,
        ["undefined undefined undefined undefined undefined undefined"]
    );
}

#[cfg(feature = "browser-components")]
mod enabled {
    use super::run;
    use crate::support::{App, TIMEOUT};
    use verve_browser_components::{Component, Config, Control};
    use verve_electron::msg::{BrowserAction, FromShell, ToShell, WindowEvent, WindowOp};

    #[test]
    fn inherited_or_wrongly_typed_options_do_not_attach_browser_ui() {
        let lines = run(r#"
            const inherited = Object.create({
                get browserComponents() { throw new Error('unexpected inherited getter'); }
            });
            inherited.show = false;
            log([inherited, ...[false, 'true', 1, null, []].map(browserComponents =>
                ({show: false, browserComponents}))].map(options => {
                    const w = new BrowserWindow(options);
                    const config = w.getBrowserComponents();
                    w.destroy();
                    return config;
                }));
        "#);
        assert_eq!(lines, ["[false,false,false,false,false,false]"]);
    }

    #[test]
    fn opt_in_is_per_window_and_complete_layouts_round_trip() {
        let lines = run(r#"
            const bare = new BrowserWindow({ show: false });
            const w = new BrowserWindow({ show: false, browserComponents: {
                top: ['tabBar', 'address'], right: ['tabs'], rightWidth: 260,
                leftOpen: false, hidden: ['address']
            } });
            const config = w.getBrowserComponents();
            log(bare.getBrowserComponents(), config.leftOpen, config.rightWidth,
                config.top.slice(0, 2), config.right[0], config.hidden.length);
            w.setBrowserComponentVisible('address', true);
            log(config.hidden.includes('address'), w.getBrowserComponents().hidden.includes('address'));
            w.setBrowserComponents(config);
            log(JSON.stringify(config) === JSON.stringify(w.getBrowserComponents()));
            w.setBrowserComponents({top:[]});
            log(w.getBrowserComponents().hidden.length);
            w.setBrowserComponents(false);
            bare.setBrowserComponents(true);
            log(w.getBrowserComponents(), bare.getBrowserComponents().hidden);
        "#);
        assert_eq!(
            lines,
            [
                r#"false false 260 ["tabBar","address"] tabs 6"#,
                "true false",
                "true",
                "8",
                r#"false ["tabBar"]"#,
            ]
        );
    }

    #[test]
    fn individual_controls_round_trip_independently_of_their_panels() {
        let lines = run(r#"
            const all = ['back', 'forward', 'reload', 'home', 'saveSnapshot', 'editBoost',
                         'splitView', 'privacyShield', 'library', 'create'];
            const w = new BrowserWindow({ show: false, browserComponents: {
                right: ['navigation'], rightOpen: false, hidden: ['navigation'],
                hiddenControls: all
            } });
            const saved = w.getBrowserComponents();
            log(saved.hiddenControls.length, all.every(id => saved.hiddenControls.includes(id)));
            for (const id of all) w.setBrowserControlVisible(id, true);
            const restored = w.getBrowserComponents();
            log(restored.hiddenControls, restored.hidden.includes('navigation'), restored.rightOpen);
            w.setBrowserControlVisible('reload', false);
            w.setBrowserControlVisible('reload', false);
            w.setBrowserComponentVisible('navigation', true);
            log(w.getBrowserComponents().hiddenControls, w.getBrowserComponents().rightOpen);
            w.setBrowserComponents(saved);
            log(JSON.stringify(saved) === JSON.stringify(w.getBrowserComponents()));
            w.setBrowserComponents(true);
            log(w.getBrowserComponents().hiddenControls);
        "#);
        assert_eq!(
            lines,
            [
                "10 true",
                "[] true false",
                r#"["reload"] true"#,
                "true",
                "[]"
            ]
        );
    }

    #[test]
    fn unchanged_visibility_preserves_drafts_and_pending_layout_order() {
        let app = App::launch_script(
            r#"
            const {BrowserWindow} = require('electron');
            globalThis.w = new BrowserWindow({title:'draft', browserComponents:{
                right:['tabs'], rightOpen:false
            }});
            w.setBrowserCustomizing(true);
            w.setBrowserComponentVisible('tabBar', false);
            w.setBrowserControlVisible('home', true);
        "#,
            &[],
        );
        let window = app.window("draft").expect("the window was made").id;
        let replacements = || {
            app.shell
                .received()
                .iter()
                .filter(|m| {
                    matches!(m, ToShell::Window {
                        window: id, op: WindowOp::SetBrowserComponents(_)
                    } if *id == window)
                })
                .count()
        };
        assert_eq!(app.eval_main("w.getBrowserComponents().rightOpen"), "false");
        assert_eq!(replacements(), 0);
        // 已勾选的组件仍需展开收起的侧栏。重复调用不能解除前一次替换对旧提交的屏蔽。
        app.hub.to_main(move |guest| {
            guest
                .eval("w.setBrowserComponentVisible('tabs', true); w.setBrowserComponentVisible('tabs', true); 1")
                .expect("open the right sidebar");
            guest.from_shell(FromShell::Window {
                window,
                event: WindowEvent::BrowserComponentsChanged(Config::default()),
            });
        });
        assert_eq!(
            app.eval_main(
                "[w.getBrowserComponents().rightOpen, w.getBrowserComponents().hidden.length]"
            ),
            "[true,7]"
        );
        assert_eq!(replacements(), 1);
    }

    #[test]
    fn control_ids_and_arrays_are_strict_and_getters_can_reenter_the_window() {
        let lines = run(r#"
            const w = new BrowserWindow({ show: false, browserComponents: true });
            const rejects = fn => { try { fn(); return false } catch { return true } };
            log([['unknown'], ['back', 'back'], ['home', 1], ['tabs'], [null], 'reload',
                 null, {}, Array(10)]
                .every(hiddenControls => rejects(() => w.setBrowserComponents({hiddenControls}))));
            log([
                () => w.setBrowserControlVisible('navigation', false),
                () => w.setBrowserControlVisible('reload', 'true'),
                () => w.setBrowserControlVisible('save-snapshot', true),
                () => w.setBrowserControlVisible(123, false),
                () => w.setBrowserControlVisible('home'),
                () => BrowserWindow.prototype.setBrowserControlVisible.call({}, 'back', false),
                () => new BrowserWindow({show: false, browserComponents: {hiddenControls:['bad']}})
            ].every(rejects), w.getBrowserComponents().hiddenControls);
            try {
                w.setBrowserComponents({get hiddenControls() {
                    w.setBrowserControlVisible('create', false);
                    throw new Error('interrupted');
                }});
            } catch (e) { log(e.message, w.getBrowserComponents().hiddenControls); }
            w.setBrowserComponents(false);
            log(rejects(() => w.setBrowserControlVisible('back', true)));
            try {
                w.setBrowserComponents({get hiddenControls() { w.destroy(); return ['home']; }});
            } catch (e) { log(e.message); }
        "#);
        assert_eq!(
            lines,
            [
                "true",
                "true []",
                r#"interrupted ["create"]"#,
                "true",
                "Object has been destroyed"
            ]
        );
    }

    #[test]
    fn invalid_changes_are_atomic_and_destroyed_windows_reject_methods() {
        let lines = run(r#"
            const w = new BrowserWindow({ show: false, browserComponents: true });
            const before = JSON.stringify(w.getBrowserComponents());
            const rejects = (call) => { try { call(); return false } catch { return true } };
            log([
                () => w.setBrowserComponents({top: ['missing']}),
                () => w.setBrowserComponents({left: ['tabs'], right: ['tabs']}),
                () => w.setBrowserComponents({rightWidth: NaN}),
                () => w.setBrowserComponentVisible('tabs', 'true'),
                () => w.setBrowserTabs([{id:'one'}, {id:'one'}]),
                () => w.setBrowserTabs([{id:'one'}], 'two'),
                () => w.setBrowserTabs([{id:''}]),
                () => w.setBrowserCustomizing('yes'),
                () => BrowserWindow.prototype.getBrowserComponents.call({})
            ].every(rejects), JSON.stringify(w.getBrowserComponents()) === before);
            w.setBrowserComponents(false);
            log(rejects(() => w.setBrowserCustomizing(true)));
            w.destroy();
            try { w.getBrowserComponents() } catch (e) { log(e.message) }
        "#);
        assert_eq!(lines, ["true true", "true", "Object has been destroyed"]);
    }

    #[test]
    fn layout_changes_resize_the_page_without_resizing_or_replacing_its_window() {
        let app = App::launch_script(
            r#"
            const {BrowserWindow} = require('electron');
            globalThis.w = new BrowserWindow({
                width: 1200, height: 720, frame: false, title: 'shell',
                browserComponents: {left: ['tabs'], right: ['pinned'], top: ['tabBar', 'tools'],
                                    leftWidth: 240, rightWidth: 260}
            });
            w.loadURL('data:text/html,<body>ready');
        "#,
            &[],
        );
        let w = app.window("shell").expect("the window was made");
        let size = |expected: &str| {
            assert!(
                app.run_until(
                    |app| { app.eval_renderer(w.contents, "[innerWidth,innerHeight]") == expected },
                    TIMEOUT
                ),
                "expected {expected}, console {:?}",
                app.console()
            );
        };
        size("[700,640]");
        app.eval_renderer(w.contents, "globalThis.persist = 42");
        // 工具组所有按钮都隐藏时应释放整行。恢复单个按钮后，其余按钮仍按用户偏好隐藏。
        app.eval_main("['saveSnapshot','editBoost','splitView','privacyShield'].forEach(id => w.setBrowserControlVisible(id, false)); 1");
        size("[700,680]");
        app.eval_main("w.setBrowserControlVisible('splitView', true); 1");
        size("[700,640]");
        assert_eq!(
            app.eval_main("w.getBrowserComponents().hiddenControls.length"),
            "3"
        );
        app.eval_main("w.setBrowserComponentVisible('tabs', false); 1");
        size("[940,640]");
        app.eval_main("w.setBrowserComponents({top:['navigation']}); 1");
        size("[1200,680]");
        app.shell.resize(w.id, 900., 500.);
        size("[900,460]");
        app.shell.commit_browser_components(w.id, Config::default());
        size("[656,460]");
        app.eval_main("w.setBrowserComponents(false); 1");
        size("[900,500]");
        assert_eq!(app.eval_main("w.getSize()"), "[900,500]");
        assert_eq!(app.eval_renderer(w.contents, "persist"), "42");
    }

    #[test]
    fn attaching_to_a_live_page_replays_its_state_and_rejects_stale_user_commits() {
        let app = App::launch_script(
            r#"
            const {BrowserWindow} = require('electron');
            globalThis.w = new BrowserWindow({title:'late', show:false});
            globalThis.changes = 0;
            w.on('browser-components-changed', () => changes++);
            w.loadURL('data:text/html,<body>ready').then(() => globalThis.loaded = true);
        "#,
            &[],
        );
        let w = app.window("late").expect("the window was made");
        assert!(app.run_until(|app| app.eval_main("globalThis.loaded") == "true", TIMEOUT));
        let published = || {
            app.shell.received().iter().any(|m| {
                matches!(m, ToShell::Window {
            window, op: WindowOp::SetBrowserPage(page)
        } if *window == w.id && !page.loading && page.url.ends_with("ready"))
            })
        };
        assert!(!published());
        // 主线程仍在同一轮处理，壳层的确认还在队列中。这时收到的旧提交不能覆盖 JS 的新值。
        let window = w.id;
        app.hub.to_main(move |guest| {
            guest
                .eval("w.setBrowserComponents(true); w.setBrowserComponents({top:['tabBar']}); 1")
                .expect("attach and replace");
            guest.from_shell(FromShell::Window {
                window,
                event: WindowEvent::BrowserComponentsChanged(Config::default()),
            });
        });
        assert_eq!(
            app.eval_main("[changes, w.getBrowserComponents().hidden.length]"),
            "[0,7]"
        );
        assert!(published());
        app.shell.commit_browser_components(w.id, Config::default());
        assert_eq!(
            app.eval_main("[changes, w.getBrowserComponents().hidden.length]"),
            "[1,1]"
        );
    }

    #[test]
    fn app_owns_the_tabs_and_address_input_and_observes_native_commits() {
        let app = App::launch_script(
            r#"
            const {BrowserWindow} = require('electron');
            globalThis.w = new BrowserWindow({title:'app', browserComponents:true});
            globalThis.actions = [];
            w.on('browser-component-action', (event, action) => actions.push(action));
            w.on('browser-components-changed', (event, config) =>
                actions.push([config.rightOpen, config.hiddenControls]));
            w.setBrowserTabs([{id:'a', title:'Home', favorite:true},
                              {id:'b', url:'app://docs', pinned:true}], 'b');
            w.setBrowserCustomizing(true);
            w.loadURL('data:text/html,<body>hello');
        "#,
            &[],
        );
        let w = app.window("app").expect("the window was made");
        assert!(app.run_until(
            |app| app.page_text(w.id).as_deref() == Some("hello"),
            TIMEOUT
        ));
        let messages = app.shell.received();
        assert!(messages.iter().any(|m| matches!(m, ToShell::Window {
            window, op: WindowOp::SetBrowserTabs(tabs)
        } if *window == w.id && tabs.active_id.as_deref() == Some("b")
            && tabs.tabs[0].favorite && tabs.tabs[1].pinned && tabs.tabs[1].url == "app://docs")));
        assert!(messages.iter().any(|m| matches!(m, ToShell::Window {
            window, op: WindowOp::SetBrowserCustomizing(true)
        } if *window == w.id)));
        let send = |event| {
            app.hub.from_shell(FromShell::Window {
                window: w.id,
                event,
            })
        };
        let mut layout = Config {
            right_open: false,
            ..Config::default()
        };
        layout.set_visible(Component::Address, false);
        layout.set_control_visible(Control::SplitView, false);
        app.shell.commit_browser_components(w.id, layout);
        for action in [
            BrowserAction::Navigate("https://example.invalid/".into()),
            BrowserAction::NewTab,
            BrowserAction::SelectTab("a".into()),
            BrowserAction::CloseTab("b".into()),
            BrowserAction::Command("library".into()),
        ] {
            send(WindowEvent::BrowserAction(action));
        }
        assert_eq!(
            app.eval_main("actions"),
            r#"[[false,["splitView"]],{"type":"navigate","url":"https://example.invalid/"},{"type":"new-tab"},{"type":"select-tab","id":"a"},{"type":"close-tab","id":"b"},{"type":"command","command":"library"}]"#
        );
        assert_eq!(
            app.eval_main("w.getBrowserComponents().hidden.includes('address')"),
            "true"
        );
        assert_eq!(
            app.eval_main("w.webContents.getURL().startsWith('data:')"),
            "true"
        );
        app.eval_main("w.setBrowserComponents(false); 1");
        send(WindowEvent::BrowserComponentsChanged(Config::default()));
        send(WindowEvent::BrowserAction(BrowserAction::NewTab));
        assert_eq!(
            app.eval_main("[w.getBrowserComponents(), actions.length]"),
            "[false,6]"
        );
    }

    #[test]
    fn native_history_actions_and_committed_page_state_follow_web_contents() {
        let app = App::launch_script(
            r#"
            const {BrowserWindow} = require('electron');
            globalThis.w = new BrowserWindow({title:'history',browserComponents:true});
            w.loadURL('data:text/html,<body>one').then(() => w.loadURL('data:text/html,<body>two'));
        "#,
            &[],
        );
        let w = app.window("history").expect("the window was made");
        let wait = |body: &str, back: bool, forward: bool| {
            assert!(
                app.run_until(
                    |app| {
                        app.shell.received().iter().rev().find_map(|m| match m {
                            ToShell::Window {
                                window,
                                op: WindowOp::SetBrowserPage(page),
                            } if *window == w.id => Some(
                                !page.loading
                                    && page.url.ends_with(body)
                                    && page.can_go_back == back
                                    && page.can_go_forward == forward,
                            ),
                            _ => None,
                        }) == Some(true)
                            && app.page_text(w.id).as_deref() == Some(body)
                    },
                    TIMEOUT
                ),
                "expected {body}, console {:?}",
                app.console()
            );
        };
        let send = |action| {
            app.hub.from_shell(FromShell::Window {
                window: w.id,
                event: WindowEvent::BrowserAction(action),
            })
        };
        wait("two", true, false);
        send(BrowserAction::Back);
        wait("one", false, true);
        send(BrowserAction::Forward);
        wait("two", true, false);
        app.eval_main("w.webContents.navigationHistory.clear(); 1");
        wait("two", false, false);
        app.eval_main("globalThis.reloaded = false; w.webContents.once('did-finish-load', () => reloaded = true); 1");
        send(BrowserAction::Reload);
        assert!(app.run_until(|app| app.eval_main("reloaded") == "true", TIMEOUT));
        wait("two", false, false);
    }
}

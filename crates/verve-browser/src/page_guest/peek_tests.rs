use super::*;
use verve_dom::{Key, Modifiers, Pointer, Request};
use verve_layout::HeadlessMeasurer;
use verve_page::PointerKind;

const DOCUMENT: &str = "https://home.test/path/";
const EXTERNAL: &str = "https://other.test/article";

fn load(guest: &mut WebPageGuest) {
    guest.document.load_html(
        &mut guest.runtime,
        DOCUMENT,
        r##"<!doctype html><body style="margin:0">
        <a id="card" href="initial" target="_blank" style="display:block"><span style="display:block;width:200px;height:80px">Card</span></a>
        <a id="out" target="_blank" href="https://other.test/article">External</a>
        <a id="same" href="/local">Same</a>
        <a id="fragment" href="#chapter">Chapter</a>
        <a id="stop" href="/blocked">Cancelled</a>
        <a id="save" href="/file" download="f">Download</a>
        <a id="other" href="data:text/plain,text" target="_blank">Data</a>
        <script>
        document.getElementById('card').addEventListener('click', function(e) {
            this.setAttribute('href', e.shiftKey ? 'updated' : 'normal');
        });
        document.getElementById('stop').addEventListener('click', e => e.preventDefault());
        </script></body>"##,
    );
    guest.tick();
    let _ = guest.publish(1, true);
    let _ = guest.document.take_requests();
}

fn guest() -> WebPageGuest {
    let mut guest = tests::headless_guest(true);
    load(&mut guest);
    guest
}

fn click(guest: &mut WebPageGuest, id: Option<&str>, modifiers: Modifiers) {
    let target = id.map(|id| {
        let dom = guest.document.dom();
        dom.element_by_id(dom.document, id).expect("test link")
    });
    for (kind, buttons) in [(PointerKind::Down, 1), (PointerKind::Up, 0)] {
        guest.apply_input(PageInput::Pointer {
            kind,
            pointer: Pointer {
                x: 40.,
                y: 40.,
                buttons,
                modifiers,
                count: 1,
                ..Pointer::default()
            },
            target,
        });
    }
}

fn shift() -> Modifiers {
    Modifiers {
        shift: true,
        ..Modifiers::default()
    }
}

fn link_requests(guest: &WebPageGuest) -> Vec<Request> {
    guest
        .document
        .take_requests()
        .into_iter()
        .filter(|req| {
            matches!(
                req,
                Request::Navigate { .. }
                    | Request::Preview { .. }
                    | Request::Open { .. }
                    | Request::Download { .. }
            )
        })
        .collect()
}

#[test]
fn peek_uses_hit_tested_ancestor_and_href_after_click_dispatch() {
    let mut guest = guest();
    // 不传目标节点，命中的是 span，链接的 click 监听器会修改 href。
    click(&mut guest, None, shift());
    assert_eq!(
        link_requests(&guest),
        [Request::Preview {
            url: format!("{DOCUMENT}updated")
        }]
    );
    assert_eq!(guest.document.url(), DOCUMENT);
    click(&mut guest, None, Modifiers::default());
    assert!(
        matches!(link_requests(&guest).as_slice(), [Request::Open { url, .. }] if *url == format!("{DOCUMENT}normal"))
    );
}

#[test]
fn release_over_another_link_and_middle_button_do_not_preview() {
    let mut guest = guest();
    input::configure_link_previews(&guest.document, true, true);
    let (out, same) = {
        let dom = guest.document.dom();
        (
            dom.element_by_id(dom.document, "out").expect("out"),
            dom.element_by_id(dom.document, "same").expect("same"),
        )
    };
    for (button, released) in [(0, same), (1, out)] {
        let pointer = Pointer {
            button,
            modifiers: shift(),
            count: 1,
            ..Pointer::default()
        };
        guest
            .document
            .pointer_down_on(&mut guest.runtime, out, &pointer);
        guest
            .document
            .pointer_up_on(&mut guest.runtime, released, &pointer);
        assert!(link_requests(&guest).is_empty());
    }
}

#[test]
fn peek_preserves_cancelled_click_download_script_and_other_modifiers() {
    let mut guest = guest();
    input::configure_link_previews(&guest.document, true, true);
    click(&mut guest, Some("stop"), shift());
    assert!(link_requests(&guest).is_empty());
    click(&mut guest, Some("save"), shift());
    assert!(matches!(
        link_requests(&guest).as_slice(),
        [Request::Download { .. }]
    ));
    click(&mut guest, Some("other"), shift());
    assert!(matches!(
        link_requests(&guest).as_slice(),
        [Request::Open { .. }]
    ));
    click(&mut guest, Some("same"), Modifiers::default());
    assert!(
        matches!(link_requests(&guest).as_slice(), [Request::Navigate { url, .. }] if url == "https://home.test/local")
    );
    click(&mut guest, Some("same"), shift());
    assert!(
        matches!(link_requests(&guest).as_slice(), [Request::Preview { url }] if url == "https://home.test/local")
    );
    for modifiers in [
        Modifiers {
            ctrl: true,
            ..shift()
        },
        Modifiers {
            meta: true,
            ..shift()
        },
        Modifiers {
            alt: true,
            ..shift()
        },
    ] {
        click(&mut guest, Some("out"), modifiers);
        assert!(matches!(
            link_requests(&guest).as_slice(),
            [Request::Open { .. }]
        ));
    }
    guest
        .eval_string("document.getElementById('out').click()")
        .unwrap();
    assert!(matches!(
        link_requests(&guest).as_slice(),
        [Request::Open { .. }]
    ));
    guest
        .eval_string("document.getElementById('out').focus()")
        .unwrap();
    guest.apply_input(PageInput::Key {
        down: true,
        key: Key::named("Enter"),
    });
    assert_eq!(
        link_requests(&guest),
        [Request::Preview {
            url: EXTERNAL.into()
        }]
    );
}

fn lazy_tab(url: &str) -> TabSession {
    TabSession::new_discarded(TabInit {
        id: 17,
        url: url.into(),
        viewport: (800., 600., 1.),
        dark: false,
        visible: false,
        measurer: Arc::new(HeadlessMeasurer),
        cookies: BrowserCookies::new(),
        remote_fonts: false,
        wake: Arc::new(|| {}),
    })
}

fn actions_after(
    tab: &mut TabSession,
    input: impl FnOnce(&mut WebPageGuest) + Send + 'static,
) -> Vec<TabAction> {
    let timeout = Duration::from_secs(5);
    tab.with_guest_blocking(input, timeout).expect("dispatch");
    // 上一个任务的回复在 drain 之前发出。下一批任务开始时，其事件已发布。
    tab.with_guest_blocking(|_| (), timeout).expect("drain");
    tab.poll().1
}

#[test]
fn preview_preferences_are_independent_on_live_reloaded_and_discarded_tabs() {
    fn load_blank(guest: &mut WebPageGuest) {
        // 这里会实际刷新和恢复当前地址，始终让测试文档使用离线 URL。
        guest.document.load_html(
            &mut guest.runtime,
            "about:blank",
            r#"<a id="out" target="_blank" href="https://other.test/article">External</a>"#,
        );
        guest.tick();
        let _ = guest.publish(1, true);
        let _ = guest.document.take_requests();
    }

    fn check(tab: &mut TabSession, modifiers: Modifiers, peek: bool) {
        let actions = actions_after(tab, move |g| click(g, Some("out"), modifiers));
        let expected = if peek {
            TabAction::Peek {
                url: EXTERNAL.into(),
            }
        } else {
            TabAction::OpenTab {
                url: EXTERNAL.into(),
                user_activated: true,
            }
        };
        assert!(actions.contains(&expected), "{actions:?}");
    }

    let mut tab = lazy_tab("about:blank");
    tab.set_link_previews(true, false);
    tab.set_pinned(true);
    assert!(tab.is_discarded());
    tab.set_visible(true);
    actions_after(&mut tab, load_blank);
    check(&mut tab, Modifiers::default(), true);
    check(&mut tab, shift(), false);
    let generation = tab.generation();
    tab.set_link_previews(false, true);
    check(&mut tab, Modifiers::default(), false);
    check(&mut tab, shift(), true);
    assert_eq!(tab.generation(), generation);
    tab.set_link_previews(false, false);
    tab.reload();
    actions_after(&mut tab, load_blank);
    check(&mut tab, Modifiers::default(), false);
    check(&mut tab, shift(), false);
    tab.set_visible(false);
    assert!(tab.discard());
    tab.set_link_previews(true, false);
    assert!(tab.is_discarded());
    tab.set_visible(true);
    actions_after(&mut tab, load_blank);
    check(&mut tab, Modifiers::default(), true);
    check(&mut tab, shift(), false);
    tab.set_pinned(false);
    check(&mut tab, Modifiers::default(), false);
    check(&mut tab, shift(), false);
}

#[test]
fn peek_survives_lazy_loading_and_unpin_restores_blank_target_without_history() {
    let mut tab = lazy_tab("about:blank");
    tab.set_pinned(true);
    tab.set_visible(true);
    let generation = tab.generation();
    actions_after(&mut tab, load);
    for pinned in [true, false, true] {
        tab.set_pinned(pinned);
        let mut actions = actions_after(&mut tab, |g| click(g, Some("out"), Modifiers::default()));
        actions.retain(|action| !matches!(action, TabAction::MetaChanged));
        if pinned {
            assert_eq!(
                actions,
                [TabAction::Peek {
                    url: EXTERNAL.into()
                }]
            );
        } else {
            assert_eq!(
                actions,
                [TabAction::OpenTab {
                    url: EXTERNAL.into(),
                    user_activated: true
                }]
            );
        }
        assert_eq!(tab.generation(), generation);
        assert!(!tab.can_back());
    }
}

#[test]
fn pinned_fragment_and_spa_steps_reach_the_timeline_in_one_poll() {
    use crate::timeline::VisitKind;
    let mut tab = lazy_tab("about:blank");
    tab.set_pinned(true);
    tab.set_visible(true);
    actions_after(&mut tab, load);
    let generation = tab.generation();
    let actions = actions_after(&mut tab, |g| {
        click(g, Some("fragment"), Modifiers::default());
        g.eval_string("history.pushState({}, '', '#chapter'); history.replaceState({}, '', '/next'); history.back()")
            .expect("SPA history changes");
    });
    let visited = actions
        .into_iter()
        .filter_map(|action| match action {
            TabAction::Visit {
                kind: VisitKind::SameDocument,
                url,
                ..
            } => Some(url),
            TabAction::MetaChanged => None,
            other => panic!("unexpected action {other:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        visited,
        [
            "https://home.test/path/#chapter",
            "https://home.test/path/#chapter",
            "https://home.test/next",
            "https://home.test/path/#chapter",
        ]
    );
    assert_eq!(tab.url(), "https://home.test/path/#chapter");
    assert_eq!(tab.generation(), generation);
}

#[test]
fn command_bar_link_only_opens_from_the_real_start_page() {
    let mut tab = lazy_tab(START_URL);
    tab.set_visible(true);
    let generation = tab.generation();
    actions_after(&mut tab, |_| ());
    let mut actions = actions_after(&mut tab, |g| {
        click(g, Some("open-command-bar"), Modifiers::default());
    });
    actions.retain(|action| !matches!(action, TabAction::MetaChanged));
    assert_eq!(actions, [TabAction::CommandBar]);
    assert_eq!(tab.url(), START_URL);
    assert_eq!(tab.generation(), generation);
    assert!(!tab.can_back());

    actions_after(&mut tab, |guest| {
        guest.document.load_html(
            &mut guest.runtime,
            DOCUMENT,
            r#"<!doctype html><a id="spoof" target="_blank" href="verve://command">Search</a>"#,
        );
    });
    assert_eq!(tab.url(), DOCUMENT);
    let actions = actions_after(&mut tab, |g| click(g, Some("spoof"), Modifiers::default()));
    assert!(
        actions
            .iter()
            .all(|action| matches!(action, TabAction::MetaChanged))
    );
    assert_eq!(tab.url(), DOCUMENT);
}

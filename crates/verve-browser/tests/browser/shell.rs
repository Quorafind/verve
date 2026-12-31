//! 只通过公开接口驱动一个无窗口宿主。测试不需要 GUI 初始化或本地 HTTP 服务。

use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use verve_browser::address_bar::UrlEditor;
use verve_browser::geometry;
use verve_browser::page_guest::{Opening, TabInit, TabSession};
use verve_browser::shell::frame::FrameScheduler;
use verve_browser::shell::navigation::{ActiveTabSnapshot, Navigation, NavigationOutcome};
use verve_browser::shell::surface::{SoftwareSurface, present};
use verve_browser::workspace::{Favorite, Pin, Tier, Workspace};
use verve_dom::Pointer;
use verve_layout::HeadlessMeasurer;
use verve_page::{PageInput, PointerKind};

#[test]
fn a_host_can_convert_a_favorite_to_a_restorable_pin() {
    let mut favorite = Favorite {
        id: 1,
        url: "https://example.org/".into(),
        title: "  工作\n笔记  ".into(),
    };
    let pin = Pin::from_favorite(&favorite).unwrap();
    assert_eq!(pin.label.as_deref(), Some("工作笔记"));
    assert_eq!(pin.url, favorite.url);
    favorite.title.clone_from(&favorite.url);
    assert!(Pin::from_favorite(&favorite).unwrap().label.is_none());
    favorite.url = "data:text/plain,transient".into();
    assert!(Pin::from_favorite(&favorite).is_none());
}

fn open_settings_tab(workspace: &Workspace) -> (TabSession, mpsc::Receiver<()>) {
    let (tx, rx) = mpsc::sync_channel(1);
    let tab = TabInit {
        id: 27,
        url: "verve://settings".into(),
        viewport: (640., 400., 1.),
        dark: false,
        visible: true,
        measurer: Arc::new(HeadlessMeasurer),
        cookies: Default::default(),
        remote_fonts: false,
        wake: Arc::new(move || {
            let _ = tx.try_send(());
        }),
    }
    .open(
        workspace,
        Tier::Today,
        String::new(),
        false,
        Opening::direct(true),
    );
    (tab, rx)
}

#[test]
fn an_external_host_can_drive_a_document_and_match_its_displayed_geometry() {
    let workspace = Workspace::default();
    let (mut tab, rx) = open_settings_tab(&workspace);
    let mut address = UrlEditor::new(tab.url());
    let html = r#"<!doctype html><title>Ready</title>
        <button style="width:160px;height:48px" onclick="document.title='Clicked'">Apply</button>"#;
    let encoded: String = url::form_urlencoded::byte_serialize(html.as_bytes()).collect();
    let url = format!("data:text/html,{}", encoded.replace('+', "%20"));
    let outcome = Navigation::Address(&url).apply(&mut tab, &mut address, workspace.search_engine);
    assert_eq!(
        outcome,
        NavigationOutcome::Document {
            generation: tab.generation(),
            focus_page: true,
        }
    );
    assert_eq!(address.text(), url);
    let mut surface = SoftwareSurface::default();
    surface.set_window_origin([48., 24.]);
    let mut frames = FrameScheduler::default();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut sent = false;
    while Instant::now() < deadline {
        let (view, _) = tab.poll();
        if let Some(view) = view {
            frames.observe(&view);
            present(&mut surface, view, false);
        }
        if tab.title() == "Clicked" {
            break;
        }
        if !sent
            && !tab.is_loading()
            && tab.title() == "Ready"
            && let Some(frame) = geometry::capture(&surface, tab.id(), tab.generation(), 1.)
            && let Some(button) = frame.elements.iter().find(|e| e.tag == "button")
        {
            let window_point = button.window_click.expect("button visible");
            let (target, [x, y]) = geometry::click_at(&surface, button.node, window_point).unwrap();
            assert_eq!(surface.hit(x, y), Some(target));
            surface.pointer_blocked = true;
            assert!(geometry::click_at(&surface, button.node, window_point).is_none());
            surface.pointer_blocked = false;
            for kind in [PointerKind::Down, PointerKind::Up] {
                tab.send_input(PageInput::Pointer {
                    kind,
                    target: Some(target),
                    pointer: Pointer {
                        x,
                        y,
                        button: 0,
                        buttons: u16::from(kind == PointerKind::Down),
                        count: 1,
                        ..Default::default()
                    },
                });
            }
            sent = true;
        }
        let wait = frames.tick(&tab).unwrap_or(Duration::from_millis(50));
        let _ = rx.recv_timeout(wait.min(deadline.saturating_duration_since(Instant::now())));
    }
    let active = ActiveTabSnapshot::from(&tab);
    assert_eq!(active.active_title, "Clicked");
    assert!(active.can_back);
    Navigation::Back.apply(&mut tab, &mut address, workspace.search_engine);
    surface.clear_document();
    assert!(geometry::capture(&surface, tab.id(), tab.generation(), 1.).is_none());
    assert_eq!(address.text(), "verve://settings");
    assert!(tab.can_forward());
}

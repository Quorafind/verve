use super::super::{Renderer, TabAction, TabInit, TabSession, dialog::IncomingDialog};
use super::tests::fake_overlay;
use super::*;

fn process() -> RendererProcess {
    RendererProcess::test_process(Arc::new(|| {}))
}

fn attach(tree: &mut FrameTree, parent: FrameToken, owner_node: NodeId) -> FrameToken {
    tree.next_token += 1;
    let token = tree.next_token;
    let slot_index = tree.alloc_slot().unwrap();
    let depth = tree.frames.get(&parent).map_or(1, |n| n.depth + 1);
    tree.frames.insert(
        token,
        RemoteFrameNode {
            token,
            parent,
            owner_node,
            depth,
            slot_index,
            url: "https://child.test/".into(),
            name: String::new(),
            sandbox: SandboxFlags::NONE,
            geometry: None,
            last_viewport: None,
            visible: false,
            keep_alive: false,
            process: Some(process()),
            crashed: false,
            view: None,
            pending_redirect: Arc::default(),
            child_geometries: Vec::new(),
        },
    );
    tree.order.push(token);
    token
}

fn tab_with_child() -> TabSession {
    let mut tab = TabSession::new_discarded(TabInit {
        id: 1,
        url: "https://parent.test/".into(),
        viewport: (320., 240., 1.),
        dark: false,
        visible: true,
        measurer: Arc::new(verve_layout::HeadlessMeasurer),
        cookies: BrowserCookies::new(),
        remote_fonts: false,
        wake: Arc::new(|| {}),
    });
    tab.renderer = Some(Renderer::Process(process()));
    tab.visible = true;
    tab.discarded = false;
    let tree = tab.frames.get_mut();
    attach(tree, 0, 10);
    tree.focused_frame = Some(1);
    tab
}

fn job(tree: &FrameTree, token: FrameToken) -> Option<Job> {
    tree.frames[&token]
        .process
        .as_ref()
        .unwrap()
        .take_test_job()
}

#[test]
fn returning_to_same_viewport_shows_both_generations_without_resizing() {
    let mut tree = FrameTree::default();
    attach(&mut tree, 0, 10);
    attach(&mut tree, 1, 20);
    let outer = fake_overlay(10, Rect::new(10., 20., 100., 100.), false);
    let inner = fake_overlay(20, Rect::new(5., 6., 40., 40.), false);
    tree.update_geometries(0, vec![outer], 1., true);
    tree.update_geometries(1, vec![inner], 1., true);
    for id in [1, 2] {
        assert!(matches!(
            job(&tree, id),
            Some(Job::Input(PageInput::Viewport { .. }))
        ));
        assert!(matches!(
            job(&tree, id),
            Some(Job::Visibility { visible: true, .. })
        ));
    }
    assert!(tree.update_geometries(0, vec![], 1., true));
    assert!(tree.hit_test_oopif(16., 27.).is_none());
    assert!(tree.update_geometries(0, vec![outer], 1., true));
    assert_eq!(tree.hit_test_oopif(16., 27.), Some((2, [15., 26.])));
    for id in [1, 2] {
        assert!(matches!(
            job(&tree, id),
            Some(Job::Visibility { visible: false, .. })
        ));
        assert!(matches!(
            job(&tree, id),
            Some(Job::Visibility { visible: true, .. })
        ));
        assert!(job(&tree, id).is_none());
    }
}

#[test]
fn paint_and_hit_follow_the_parent_order_and_clip_descendants_together() {
    let mut tree = FrameTree::default();
    attach(&mut tree, 0, 10);
    attach(&mut tree, 0, 20);
    attach(&mut tree, 1, 30);
    let bounds = Rect::new(10., 20., 100., 100.);
    let mut front = fake_overlay(10, bounds, false);
    front.radii = [12.; 4];
    front.alpha = 0.5;
    let back = fake_overlay(20, bounds, false);
    let inner = fake_overlay(30, Rect::new(0., 0., 100., 100.), false);
    tree.update_geometries(0, vec![back, front], 1., true);
    tree.update_geometries(1, vec![inner], 1., true);
    assert_eq!(tree.hit_test_oopif(11., 21.).unwrap().0, 2);
    assert_eq!(tree.hit_test_oopif(50., 50.).unwrap().0, 3);
    let view = |item| CachedView {
        applied: 1,
        wants_frame: false,
        gliding: vec![],
        ime_rect: None,
        drop_effect: None,
        images: Arc::default(),
        videos: Arc::default(),
        open_select: None,
        display_list: Some(Arc::new(DisplayList {
            items: vec![item].into(),
            ..Default::default()
        })),
    };
    for id in 1..=3 {
        tree.frames.get_mut(&id).unwrap().view = Some(view(PaintItem::Box(Box::new(
            BoxItem::solid(id as NodeId, bounds, [0.; 4], [1.; 4]),
        ))));
    }
    let root = DisplayList {
        root: Some(50),
        items: vec![PaintItem::PushScroll { node: 50 }, PaintItem::PopScroll].into(),
        ..Default::default()
    };
    let first = tree.build_composed_display_list(&root);
    let second = tree.build_composed_display_list(&root);
    let layer = &first.items.segments()[1];
    assert!(Arc::ptr_eq(layer, &second.items.segments()[1]));
    let order: Vec<_> = layer
        .iter()
        .filter_map(|i| match i {
            PaintItem::Box(b) => Some(b.node),
            PaintItem::PushOpacity { .. } => Some(10),
            PaintItem::PopOpacity => Some(11),
            PaintItem::PushScroll { .. } => Some(50),
            PaintItem::PopScroll => Some(51),
            _ => None,
        })
        .collect();
    assert_eq!(order, [50, 2, 10, 1, 3, 11, 51]);
    // 父文档命中其它节点（遮挡或 pointer-events:none）时，不能穿透到子帧。
    tree.root_view = Some(view(PaintItem::Hitbox {
        node: 99,
        bounds,
        cursor: verve_layout::Cursor::Auto,
        app_region: None,
    }));
    assert!(tree.hit_test_oopif(50., 50.).is_none());
}

#[test]
fn ancestor_crash_releases_descendants_focus_dialog_and_media_hold() {
    let mut tab = tab_with_child();
    let tree = tab.frames.get_mut();
    attach(tree, 1, 20);
    tree.focused_frame = Some(2);
    tree.frames.get_mut(&2).unwrap().keep_alive = true;
    let mut actions = vec![];
    tab.receive_dialog(
        IncomingDialog::Subframe(
            2,
            1,
            verve_dom::DialogRequest {
                origin: "https://child.test".into(),
                kind: verve_dom::DialogKind::Alert,
                message: "test".into(),
            },
        ),
        &mut actions,
    );
    let [TabAction::Dialog(call)] = &actions[..] else {
        panic!("dialog")
    };
    assert!(call.belongs_to(&tab));
    tab.visible = false;
    assert!(!tab.can_discard());
    let tree = tab.frames.get_mut();
    tree.mark_crashed(1);
    tab.dialogs.prune_subframe(tree);
    assert_eq!(tree.order, [1]);
    assert_eq!(tree.used_slots, 1);
    assert_eq!(tree.keyboard_frame(), 0);
    assert!(!call.belongs_to(&tab));
    assert!(tab.discard());
    let tree = tab.frames.get_mut();
    assert!(tree.frames.is_empty() && tree.order.is_empty());
    assert_eq!(tree.used_slots, 0);
}

#[test]
fn key_and_async_replies_belong_to_the_original_frame() {
    let mut tab = tab_with_child();
    let key = |down| PageInput::Key {
        down,
        key: verve_dom::Key {
            key: "v".into(),
            modifiers: verve_dom::Modifiers {
                ctrl: true,
                ..Default::default()
            },
            ..Default::default()
        },
    };
    for down in [true, false] {
        assert_eq!(tab.dispatch_input(key(down)), Some(0));
        assert!(
            matches!(job(&tab.frames.borrow(), 1), Some(Job::Input(PageInput::Key { down: d, .. })) if d == down)
        );
    }
    let mut actions = vec![];
    tab.ask_clipboard(0, 1, &mut actions);
    tab.ask_clipboard(1, 2, &mut actions);
    tab.ask_clipboard(1, 3, &mut actions);
    let [TabAction::ReadClipboard(asked)] = &actions[..] else {
        panic!("single paste")
    };
    let choice = tab
        .ask_files(
            1,
            verve_dom::FileRequest {
                node: 7,
                multiple: false,
                accept: String::new(),
            },
        )
        .unwrap();
    tab.frames.get_mut().focused_frame = None;
    tab.answer_clipboard(*asked, Default::default());
    tab.answer_files(&choice, vec![]);
    let tree = tab.frames.get_mut();
    assert!(matches!(
        job(tree, 1),
        Some(Job::Input(PageInput::ClipboardContents { call: 2, .. }))
    ));
    assert!(matches!(
        job(tree, 1),
        Some(Job::Input(PageInput::Files { node: 7, .. }))
    ));
    tree.remove_subtree(1);
    attach(tree, 0, 10);
    assert_eq!(tab.send_to_frame(1, PageInput::Text("stale".into())), 0);
    assert!(job(&tab.frames.borrow(), 2).is_none());
    let Some(Renderer::Process(root)) = &tab.renderer else {
        unreachable!()
    };
    assert!(root.take_test_job().is_none());
}

#[test]
fn child_caret_reaches_the_surface_while_the_root_is_idle() {
    use crate::shell::surface::{SoftwareSurface, present};
    let snapshot: verve_dom::HostSnapshot = serde_json::from_value(serde_json::json!({
        "revision": 1, "url": "https://parent.test/", "base": null, "viewport": [320, 240],
        "dpr": 1, "roots": [0, 0, 0], "focused": null, "field": null,
        "nodes": [{"id": 0, "parent": null, "kind": "Document",
                   "no_pointer": false, "no_select": false}]
    }))
    .unwrap();
    let mut view = PageView {
        applied: 1,
        update: Some(verve_dom::Update {
            snapshot: snapshot.into_snapshot().unwrap(),
            changes: Default::default(),
        }),
        ime_rect: None,
        wants_frame: false,
        gliding: Vec::new(),
        drop_effect: None,
        display_list: Some(Arc::default()),
        images: Arc::default(),
        videos: Arc::default(),
        open_select: None,
    };
    let mut tree = FrameTree::default();
    attach(&mut tree, 0, 10);
    tree.focused_frame = Some(1);
    tree.update_geometries(
        0,
        vec![fake_overlay(10, Rect::new(10., 20., 200., 100.), false)],
        1.,
        true,
    );
    let mut surface = SoftwareSurface::default();
    let root = CachedView::from_view(&view).into_view(view.update.take());
    present(&mut surface, tree.compose(Some(root)).unwrap(), false);
    view.ime_rect = Some(Rect::new(1., 2., 1., 12.));
    CachedView::refresh(&mut tree.frames.get_mut(&1).unwrap().view, &view);
    assert!(present(&mut surface, tree.compose(None).unwrap(), false).ime_changed);
    assert_eq!(surface.ime_rect, Some(Rect::new(11., 22., 1., 12.)));
    view.ime_rect = None;
    CachedView::refresh(&mut tree.frames.get_mut(&1).unwrap().view, &view);
    let ack = tree.compose(None).unwrap();
    assert!(ack.update.is_none());
    assert_eq!(ack.ime_rect, surface.ime_rect);
    tree.remove_subtree(1);
    assert!(present(&mut surface, tree.compose(None).unwrap(), false).ime_changed);
    assert_eq!(surface.ime_rect, None);
}

#[test]
fn child_reload_and_navigation_stay_in_the_child() {
    let mut tree = FrameTree::default();
    attach(&mut tree, 0, 10);
    let node = tree.frames.get_mut(&1).unwrap();
    node.visible = true;
    let mut result = FramePollResult::default();
    let mut batch = PollBatch::default();
    let target = "https://example.test/new";
    collect_events(
        node,
        vec![
            TabEvent::InPageUrl {
                url: "https://child.test/#new".into(),
            },
            TabEvent::ReloadRequest {
                source: Default::default(),
            },
            TabEvent::KeepAlive(true),
            TabEvent::ReadClipboard { call: 5 },
            TabEvent::ChooseFiles(verve_dom::FileRequest {
                node: 9,
                multiple: false,
                accept: String::new(),
            }),
        ],
        Some(1),
        &mut result,
        &mut batch,
    );
    assert_eq!(batch.swap_requests[0].1, "https://child.test/#new");
    assert!(node.keep_alive);
    assert!(matches!(
        &result.events[..],
        [
            (1, TabEvent::ReadClipboard { call: 5 }),
            (1, TabEvent::ChooseFiles(_))
        ]
    ));
    collect_events(
        node,
        vec![TabEvent::NavigateRequest {
            url: target.into(),
            replace: false,
            opening: Opening::default(),
        }],
        Some(1),
        &mut result,
        &mut batch,
    );
    assert_eq!(batch.swap_requests[1].0, 1);
    assert_eq!(batch.swap_requests[1].1, target);
    assert!(result.top_nav.is_none());
}

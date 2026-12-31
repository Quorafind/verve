use super::*;
use verve_layout::{ObjectFit, canvas_key};

pub(super) fn fake_overlay(node: NodeId, bounds: Rect, underlay: bool) -> ProjectedOverlay {
    ProjectedOverlay {
        node,
        bounds,
        visible: bounds,
        clip: None,
        radii: [0.; 4],
        alpha: 1.0,
        underlay,
    }
}

#[test]
fn frame_tree_enforces_sandbox_top_nav_ancestor_origin_and_slot_recycling() {
    let mut tree = FrameTree::default();
    let slot1 = tree.alloc_slot().unwrap();
    let slot2 = tree.alloc_slot().unwrap();
    assert_eq!((slot1, slot2), (1, 2));
    tree.free_slot(slot1);
    assert_eq!(tree.alloc_slot(), Some(1));

    // Insert a sandboxed OOPIF lacking `allow-top-navigation` and `allow-same-origin`.
    let sandbox = SandboxFlags::from_attr("allow-scripts");
    tree.frames.insert(
        1,
        RemoteFrameNode {
            token: 1,
            parent: 0,
            owner_node: 50,
            depth: 1,
            slot_index: 1,
            url: "https://untrusted.example/ad".into(),
            sandbox,
            name: "ad".into(),
            geometry: Some(fake_overlay(50, Rect::new(10., 20., 300., 150.), false)),
            last_viewport: None,
            visible: true,
            keep_alive: false,
            process: None,
            crashed: false,
            view: None,
            pending_redirect: Arc::default(),
            child_geometries: Vec::new(),
        },
    );
    tree.order.push(1);

    // Opaque sandbox forces authoritative origin to "null" and blocks top-level navigation.
    assert_eq!(tree.authoritative_origin(1, "https://app.example/"), "null");
    assert!(!tree.authorize_top_navigation(1, "https://phish.example/", true));
    assert!(!tree.authorize_top_navigation(1, "javascript:alert(1)", true));
    assert!(!tree.is_ancestor(1, 999));
    assert!(tree.is_ancestor(1, 0));
}

fn parent_tile_view(parent_key: verve_layout::ImageKey) -> PageView {
    let parent_list = Arc::new(DisplayList {
        revision: u64::MAX - 1,
        items: PaintItems::from_segments(vec![Arc::from([PaintItem::Image {
            node: 0,
            bounds: Rect::new(0., 0., 200., 200.),
            clip: Rect::new(0., 0., 200., 200.),
            image: parent_key,
            fit: ObjectFit::Fill,
            frame: 0,
        }])]),
        ..Default::default()
    });
    PageView {
        applied: 1,
        update: None,
        wants_frame: false,
        gliding: vec![],
        ime_rect: None,
        drop_effect: None,
        display_list: Some(parent_list),
        images: Arc::new(ImageTable::from_rgba_tiles([(
            parent_key,
            1,
            1,
            Arc::from([255u8, 0, 0, 255]),
        )])),
        videos: Arc::default(),
        open_select: None,
    }
}
fn child_tile_view(child_key: verve_layout::ImageKey) -> CachedView {
    let child_list = Arc::new(DisplayList {
        revision: u64::MAX - 2,
        items: PaintItems::from_segments(vec![Arc::from([PaintItem::Image {
            node: 0,
            bounds: Rect::new(0., 0., 100., 80.),
            clip: Rect::new(0., 0., 100., 80.),
            image: child_key,
            fit: ObjectFit::Fill,
            frame: 0,
        }])]),
        ..Default::default()
    });
    CachedView {
        applied: 1,
        wants_frame: false,
        gliding: vec![],
        ime_rect: Some(Rect::new(5., 10., 2., 16.)),
        drop_effect: None,
        display_list: Some(child_list),
        images: Arc::new(ImageTable::from_rgba_tiles([(
            child_key,
            1,
            1,
            Arc::from([0u8, 0, 255, 255]),
        )])),
        videos: Arc::default(),
        open_select: None,
    }
}

#[test]
fn composite_view_merges_disjoint_tiles_and_isolates_crashed_subframe() {
    let mut tree = FrameTree::default();
    let parent_key = canvas_key(0, 0);
    let child_key = canvas_key(FRAME_SLOT_STRIDE, 0);
    let parent_view = parent_tile_view(parent_key);
    let child_view = child_tile_view(child_key);
    let parent_view2 = CachedView::from_view(&parent_view).into_view(None);
    tree.frames.insert(
        1,
        RemoteFrameNode {
            token: 1,
            parent: 0,
            owner_node: 10,
            depth: 1,
            slot_index: 1,
            url: "https://child.example/".into(),
            sandbox: SandboxFlags::NONE,
            name: String::new(),
            geometry: Some(fake_overlay(10, Rect::new(40., 30., 100., 80.), false)),
            last_viewport: None,
            visible: true,
            keep_alive: false,
            process: None,
            crashed: false,
            view: Some(child_view),
            pending_redirect: Arc::default(),
            child_geometries: Vec::new(),
        },
    );
    tree.order.push(1);
    tree.focused_frame = Some(1);

    let composed = tree.compose(Some(parent_view)).unwrap();
    // Both parent and child tiles are merged with zero collisions.
    assert!(composed.images.rgba_tile(parent_key).is_some());
    assert!(composed.images.rgba_tile(child_key).is_some());
    // Focused OOPIF IME caret rect is translated into window space (40+5, 30+10).
    assert_eq!(composed.ime_rect, Some(Rect::new(45., 40., 2., 16.)));
    // Child tile item is translated by (40, 30) and sits AFTER parent tile (overlay).
    let list = composed.display_list.unwrap();
    assert!(super::super::super::process::is_projected_frame(&list));
    let child_img = list
        .items
        .iter()
        .find_map(|i| match i {
            PaintItem::Image { bounds, image, .. } if *image == child_key => Some(*bounds),
            _ => None,
        })
        .expect("translated child tile");
    assert_eq!(child_img, Rect::new(40., 30., 100., 80.));

    // Simulate child crash -> renders neutral placeholder box while parent stays intact.
    tree.frames.get_mut(&1).unwrap().crashed = true;
    tree.frames.get_mut(&1).unwrap().view = None;
    let crashed_composed = tree.compose(Some(parent_view2)).unwrap();
    assert!(crashed_composed.images.rgba_tile(parent_key).is_some());
    assert!(
        crashed_composed
            .display_list
            .unwrap()
            .items
            .iter()
            .any(|i| matches!(i, PaintItem::Box(b) if b.bounds == Rect::new(40., 30., 100., 80.)))
    );
}

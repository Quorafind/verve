use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use verve_dom::Rect;
use verve_dom::canvas::{CanvasFrame, ImageBytes};
use verve_layout::{DisplayList, ImageKey, ObjectFit, PaintItem, canvas_key, key_for_url};
use verve_page::PageImages;

const RED_PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0,
    0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 240, 31, 0,
    5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

fn list_for_keys(keys: &[ImageKey]) -> DisplayList {
    DisplayList {
        revision: 1,
        items: keys
            .iter()
            .map(|&image| PaintItem::Image {
                node: 1,
                bounds: Rect::new(0., 0., 16., 16.),
                clip: Rect::new(0., 0., 16., 16.),
                image,
                fit: ObjectFit::Fill,
                frame: 0,
            })
            .collect::<Vec<_>>()
            .into(),
        ..DisplayList::default()
    }
}

fn settle_sync(
    images: &mut PageImages,
    held: &HashMap<String, ImageBytes>,
    canvases: &HashMap<verve_dom::NodeId, CanvasFrame>,
    list: &DisplayList,
) {
    images.sync(held, canvases, (Some(list), (400., 300.)));
    for _ in 0..400 {
        if images.pending() == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
        images.poll_decoded();
    }
    images.sync(held, canvases, (None, (400., 300.)));
}

#[test]
fn decode_lifecycle_sync_dedup_and_purge_hidden_cleanup() {
    let mut images = PageImages::new();
    images.set_scale(2.0);
    assert!(!images.wakes());

    let url = "http://img.test/red.png";
    let key = key_for_url(url);
    let held = HashMap::from([(
        url.to_owned(),
        ImageBytes {
            mime: Some("image/png".into()),
            bytes: Arc::from(RED_PNG),
            natural: (1, 1),
        },
    )]);
    let list = list_for_keys(&[key]);

    settle_sync(&mut images, &held, &HashMap::new(), &list);
    let (table1, changed1) = images.table();
    assert!(changed1);
    assert_eq!(table1.len(), 1);
    assert!(table1.get(key).is_some());

    // Calling table() again without changes returns changed == false and reuses the Arc.
    let (table2, changed2) = images.table();
    assert!(!changed2);
    assert!(Arc::ptr_eq(&table1, &table2));

    // Re-syncing identical bytes does not re-dispatch a decode job.
    images.sync(&held, &HashMap::new(), (None, (400., 300.)));
    assert_eq!(images.pending(), 0);
    assert!(!images.table().1);

    // Memory telemetry reports non-zero decoded count before purge, zero after purge_hidden.
    let mem_before = images.memory();
    assert!(
        mem_before
            .iter()
            .any(|&(k, v)| k == "img_decoded" && v == 1)
    );

    images.purge_hidden();
    let (empty_table, changed_after_purge) = images.table();
    assert!(changed_after_purge);
    assert!(empty_table.is_empty());
    let mem_after = images.memory();
    assert!(mem_after.iter().all(|&(k, v)| k != "img_decoded" || v == 0));

    // Re-syncing after purge_hidden re-decodes cleanly from the same held bytes.
    settle_sync(&mut images, &held, &HashMap::new(), &list);
    assert_eq!(images.table().0.len(), 1);
}

#[test]
fn canvas_surfaces_and_svg_vectors_sync_and_evict_by_generation() {
    let mut images = PageImages::new();
    let svg_url = "http://img.test/badge.svg";
    let svg_key = key_for_url(svg_url);
    let svg_bytes = b"<svg xmlns='http://www.w3.org/2000/svg' width='8' height='8'></svg>";
    let held = HashMap::from([(
        svg_url.to_owned(),
        ImageBytes {
            mime: Some("image/svg+xml".into()),
            bytes: Arc::from(&svg_bytes[..]),
            natural: (8, 8),
        },
    )]);

    let canvas_node: verve_dom::NodeId = 42;
    let frame_gen1 = CanvasFrame {
        width: 2,
        height: 1,
        generation: 1,
        pixels: Arc::from(vec![255, 0, 0, 255, 0, 255, 0, 255]),
    };
    let key_gen1 = canvas_key(canvas_node, 1);
    let canvases_gen1 = HashMap::from([(canvas_node, frame_gen1)]);
    let list1 = list_for_keys(&[svg_key, key_gen1]);

    images.sync(&held, &canvases_gen1, (Some(&list1), (400., 300.)));
    let (table1, changed1) = images.table();
    assert!(changed1);
    assert!(table1.vector(svg_key).is_some());
    assert!(table1.get(key_gen1).is_some());

    // Advancing canvas generation replaces old canvas surface and drops the stale generation.
    let frame_gen2 = CanvasFrame {
        width: 2,
        height: 1,
        generation: 2,
        pixels: Arc::from(vec![0, 0, 255, 255, 255, 255, 255, 255]),
    };
    let key_gen2 = canvas_key(canvas_node, 2);
    let canvases_gen2 = HashMap::from([(canvas_node, frame_gen2)]);
    let list2 = list_for_keys(&[svg_key, key_gen2]);

    images.sync(&held, &canvases_gen2, (Some(&list2), (400., 300.)));
    let (table2, changed2) = images.table();
    assert!(changed2);
    assert!(table2.get(key_gen1).is_none(), "old generation evicted");
    assert!(table2.get(key_gen2).is_some(), "new generation published");
    assert!(table2.vector(svg_key).is_some());

    // Removing held bytes and canvases clears both vector and surface caches.
    images.sync(&HashMap::new(), &HashMap::new(), (None, (400., 300.)));
    let (table3, changed3) = images.table();
    assert!(changed3);
    assert!(table3.is_empty());
    assert!(table3.vector(svg_key).is_none());
}

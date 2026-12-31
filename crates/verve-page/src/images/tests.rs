use super::*;

const RED: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0,
    0, 0, 31, 21, 196, 137, 0, 0, 0, 13, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 240, 31, 0,
    5, 0, 1, 255, 137, 153, 61, 29, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];

fn held(url: &str, bytes: &[u8]) -> HashMap<String, ImageBytes> {
    let image = ImageBytes {
        mime: Some("image/png".into()),
        bytes: Arc::from(bytes),
        natural: (1, 1),
    };
    HashMap::from([(url.to_owned(), image)])
}

fn list_naming(urls: &[&str]) -> DisplayList {
    DisplayList {
        revision: 1,
        items: urls
            .iter()
            .map(|url| PaintItem::Image {
                node: 1,
                bounds: verve_dom::Rect::new(0., 0., 1., 1.),
                clip: verve_dom::Rect::new(0., 0., 1., 1.),
                image: key_for_url(url),
                fit: verve_layout::ObjectFit::Fill,
                frame: 0,
            })
            .collect::<Vec<_>>()
            .into(),
        rasters: Default::default(),
        vectors: Default::default(),
        root: None,
        ..DisplayList::default()
    }
}

fn settle(images: &mut PageImages, page: &HashMap<String, ImageBytes>, list: &DisplayList) {
    images.sync(page, &HashMap::new(), (Some(list), (0., 0.)));
    for _ in 0..500 {
        if images.pending() == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
        images.sync(page, &HashMap::new(), (None, (0., 0.)));
    }
}

#[test]
fn cold_resume_starts_only_previous_visible_static_sources_once() {
    let mut images = PageImages::new();
    let mut page = held("visible", RED);
    page.extend(held("far", RED));
    let list = list_naming(&["visible", "far"]);
    settle(&mut images, &page, &list);
    let key = key_for_url("visible");
    images.named.remove(&key_for_url("far"));
    images.set_hidden(true, Instant::now());
    assert_eq!(images.hibernate(), 8);
    images.predecode(page.values().cloned());
    assert!(images.pool.is_none());
    images.set_hidden(false, Instant::now());
    // 同一地址在隐藏期间换源，或刚被移出文档，都不能用上一次的结果。
    let replacement = held("visible", RED);
    images.predecode(replacement.values().cloned());
    assert_eq!(images.pending(), 0);
    images.predecode(page.values().cloned());
    images.predecode(page.values().cloned());
    assert_eq!(images.pending(), 1);
    assert_eq!(images.sent.len(), 1);
    assert!(images.sent.contains_key(&key));
    assert!(images.known.values().all(|entry| !entry.seen));
    settle(&mut images, &page, &list_naming(&["visible"]));
    assert_eq!(
        &*images.table().0.get(key).unwrap().frames[0].0,
        &[0, 0, 255, 255]
    );
    images.sync(&HashMap::new(), &HashMap::new(), (None, (0., 0.)));
    assert!(images.table().0.get(key).is_none());
}

#[test]
fn speculative_image_work_is_bounded_and_does_not_replace_normal_sync() {
    let mut images = PageImages::new();
    let mut page = held("a", RED);
    page.extend(held("b", RED));
    let list = list_naming(&["a", "b"]);
    settle(&mut images, &page, &list);
    images.set_hidden(true, Instant::now());
    images.hibernate();
    images.set_hidden(false, Instant::now());
    let mut candidates = page.clone();
    for image in candidates.values_mut() {
        image.natural = (1024, 512);
    }
    images.predecode(candidates.values().cloned());
    assert_eq!(images.pending(), 1);
    settle(&mut images, &page, &list);
    let table = images.table().0;
    assert!(table.get(key_for_url("a")).is_some());
    assert!(table.get(key_for_url("b")).is_some());
}

#[test]
fn a_picture_is_decoded_to_bgra_on_the_decoder_and_leaves_with_its_address() {
    let mut images = PageImages::new();
    let page = held("http://h/red.png", RED);
    settle(&mut images, &page, &list_naming(&["http://h/red.png"]));
    let (table, changed) = images.table();
    assert!(changed);
    let frames = table.get(key_for_url("http://h/red.png")).expect("decoded");
    assert_eq!((frames.width, frames.height), (1, 1));
    assert_eq!(&*frames.frames[0].0, &[0, 0, 255, 255]);
    assert!(!images.table().1);
    images.sync(&HashMap::new(), &HashMap::new(), (None, (0., 0.)));
    let (table, changed) = images.table();
    assert!(changed && table.is_empty());
}

#[test]
fn steady_image_sync_then_same_count_replacement_drops_only_the_old_source() {
    let mut images = PageImages::new();
    let mut page = held("keep", RED);
    page.extend(held("old", RED));
    settle(&mut images, &page, &list_naming(&["keep", "old"]));
    let keep = Arc::clone(&images.decoded[&key_for_url("keep")]);
    images.table();
    for _ in 0..3 {
        images.sync(&page, &HashMap::new(), (None, (0., 0.)));
        assert!(!images.table().1);
    }
    page.remove("old");
    page.extend(held("new", RED));
    settle(&mut images, &page, &list_naming(&["keep", "new"]));
    assert_eq!(images.known.len(), 2);
    assert!(!images.sent.contains_key(&key_for_url("old")));
    assert!(!images.decoded.contains_key(&key_for_url("old")));
    assert!(images.decoded.contains_key(&key_for_url("new")));
    assert!(Arc::ptr_eq(&keep, &images.decoded[&key_for_url("keep")]));
}

#[test]
fn only_the_pictures_the_list_names_are_decoded_and_kept() {
    let mut images = PageImages::new();
    let mut page = held("http://h/red.png", RED);
    page.extend(held("http://h/unused.png", RED));
    settle(&mut images, &page, &list_naming(&["http://h/red.png"]));
    let (table, _) = images.table();
    assert_eq!(table.len(), 1);
    assert!(table.get(key_for_url("http://h/unused.png")).is_none());
    images.sync(&page, &HashMap::new(), (Some(&list_naming(&[])), (0., 0.)));
    assert_eq!(images.table().0.len(), 1);
    images.sync(
        &page,
        &HashMap::new(),
        (Some(&list_naming(&["http://h/red.png"])), (0., 0.)),
    );
    assert_eq!(images.pending(), 0);
    assert_eq!(images.table().0.len(), 1);
    images.sync(&HashMap::new(), &HashMap::new(), (None, (0., 0.)));
    assert!(images.table().0.is_empty());
}

#[test]
fn a_picture_hidden_and_shown_again_is_not_blank() {
    let mut images = PageImages::new();
    let page = held("http://h/a.png", RED);
    settle(&mut images, &page, &list_naming(&["http://h/a.png"]));
    images.table();
    images.sync(&page, &HashMap::new(), (Some(&list_naming(&[])), (0., 0.)));
    let (table, changed) = images.table();
    assert!(!changed && table.len() == 1);
    images.sync(
        &page,
        &HashMap::new(),
        (Some(&list_naming(&["http://h/a.png"])), (0., 0.)),
    );
    assert_eq!(images.pending(), 0);
    assert_eq!(images.table().0.len(), 1);
    images.sync(&HashMap::new(), &HashMap::new(), (None, (0., 0.)));
    assert!(images.table().0.is_empty());
}

#[test]
fn a_dead_decoder_does_not_keep_the_page_waiting() {
    let mut images = PageImages::new();
    let page = held("http://h/a.png", RED);
    let key = key_for_url("http://h/a.png");
    let (dead, done) = channel::<Done>();
    let dead = Arc::new(dead);
    images.pool = Some(Arc::new(DecodePool::new(&dead)));
    drop(dead);
    images.done = Some(done);
    images.inflight.insert(key, 1);
    images.sent.insert(key, 1);
    images.sync(
        &page,
        &HashMap::new(),
        (Some(&list_naming(&["http://h/a.png"])), (0., 0.)),
    );
    settle(&mut images, &page, &list_naming(&["http://h/a.png"]));
    assert_eq!(images.pending(), 0);
    assert_eq!(images.table().0.len(), 1);
}

#[test]
fn new_bytes_under_the_same_address_are_decoded_again() {
    let mut images = PageImages::new();
    let list = list_naming(&["http://h/a.png"]);
    settle(&mut images, &held("http://h/a.png", RED), &list);
    let first = images.table().0;
    let again = held("http://h/a.png", RED);
    settle(&mut images, &again, &list);
    let (second, changed) = images.table();
    assert!(changed && !Arc::ptr_eq(&first, &second));
}

#[test]
fn a_picture_over_the_pixel_budget_is_not_decoded() {
    let mut images = PageImages::new();
    let mut page = held("http://h/huge.png", RED);
    page.get_mut("http://h/huge.png")
        .expect("huge entry")
        .natural = (1 << 14, 1 << 14);
    settle(&mut images, &page, &list_naming(&["http://h/huge.png"]));
    assert!(images.table().0.is_empty());
    assert_eq!(images.pending(), 0);
}

#[test]
fn bytes_that_do_not_decode_make_no_picture() {
    let mut images = PageImages::new();
    let page = held("http://h/bad.png", b"not a picture");
    settle(&mut images, &page, &list_naming(&["http://h/bad.png"]));
    assert!(images.table().0.is_empty());
}

fn solid() -> PaintItem {
    PaintItem::Box(Box::new(verve_layout::BoxItem::solid(
        1,
        Rect::new(0., 0., 5., 5.),
        [0.; 4],
        [1.; 4],
    )))
}

#[test]
fn shared_picture_free_segments_and_replacements_match_a_fresh_scan() {
    let plain: Arc<[PaintItem]> = Arc::from([solid()]);
    let mut list = DisplayList {
        items: PaintItems::from_segments(vec![plain.clone(), plain.clone()]),
        ..DisplayList::default()
    };
    let mut cached = PageImages::new();
    assert!(!cached.draws_pictures(&list));
    let url = "http://h/new.png";
    let picture = list_naming(&[url]).items.segments()[0].clone();
    for segments in [
        vec![plain.clone(), Arc::from([solid()])],
        vec![plain.clone(), picture.clone()],
        vec![Arc::from([solid()]), picture.clone()],
        vec![plain.clone()],
        vec![picture.clone(), plain.clone()],
        vec![plain, picture],
    ] {
        list.items = PaintItems::from_segments(segments);
        let mut fresh = PageImages::new();
        cached.refresh_listed_cache(&list);
        fresh.refresh_listed_cache(&list);
        assert_eq!(cached.listed, fresh.listed);
        assert_eq!(
            cached.listed_cache.as_ref().unwrap().1,
            fresh.listed_cache.as_ref().unwrap().1
        );
    }
    // 文档稍后才交来图片字节，仍须命中已记下的图名。
    cached.sync(
        &HashMap::new(),
        &HashMap::new(),
        (Some(&list), (100., 100.)),
    );
    cached.sync(&held(url, RED), &HashMap::new(), (None, (100., 100.)));
    assert!(cached.sent.contains_key(&key_for_url(url)));
}

#[test]
fn mixed_segments_preserve_duplicate_pictures_after_shrinking_and_reindexing() {
    let url = "http://h/same.png";
    let image = list_naming(&[url]).items.segments()[0].clone();
    let plain: Arc<[PaintItem]> = Arc::from([solid()]);
    let mut cache = PageImages::new();
    let mut list = DisplayList::default();
    let mut large = vec![plain.clone(); MAX_INDEXED_SEGMENTS + 1];
    large[2] = image.clone();
    for segments in [
        vec![image.clone(), plain.clone(), image.clone()],
        vec![plain.clone(), plain.clone(), image.clone()],
        large,
        vec![plain.clone(), plain.clone(), image],
    ] {
        list.items = PaintItems::from_segments(segments);
        cache.refresh_listed_cache(&list);
        assert_eq!(cache.listed, HashSet::from([key_for_url(url)]));
    }
    list.items = PaintItems::from_segments(vec![plain]);
    assert!(!cache.draws_pictures(&list));
}

#[test]
fn shared_picture_segment_still_rechecks_its_scroll_and_size() {
    let url = "http://h/scroll.png";
    let key = key_for_url(url);
    let mut list = DisplayList {
        items: PaintItems::from_segments(vec![
            Arc::from([PaintItem::PushScroll { node: 1 }]),
            list_naming(&[url]).items.segments()[0].clone(),
            Arc::from([PaintItem::PopScroll]),
        ]),
        ..DisplayList::default()
    };
    let mut cache = PageImages::new();
    for (shift, expected) in [(0., Some((1, 1))), (200., None), (0., Some((1, 1)))] {
        list.scrolls.insert(1, [0., shift]);
        cache.sync(
            &HashMap::new(),
            &HashMap::new(),
            (Some(&list), (100., 100.)),
        );
        assert!(cache.listed.contains(&key));
        assert_eq!(cache.named_sizes.get(&key).copied(), expected);
    }
    list.items.mutate_at(1, |item| {
        if let PaintItem::Image { bounds, .. } = item {
            bounds.width = 30.;
        }
    });
    cache.sync(
        &HashMap::new(),
        &HashMap::new(),
        (Some(&list), (100., 100.)),
    );
    assert_eq!(cache.named_sizes[&key], (30, 1));
}

#[test]
fn only_the_pictures_within_a_viewport_of_the_window_are_named() {
    let mut list = list_naming(&["http://h/near.png", "http://h/far.png"]);
    list.items.mutate_at(1, |item| {
        if let PaintItem::Image { bounds, .. } = item {
            *bounds = verve_dom::Rect::new(0., 10_000., 1., 1.);
        }
    });
    let named = names_in(&list, (100., 100.));
    assert!(named.contains(&key_for_url("http://h/near.png")));
    assert!(!named.contains(&key_for_url("http://h/far.png")));
    assert_eq!(names_in(&list, (0., 0.)).len(), 2);
}

#[test]
fn the_picture_of_a_mask_is_named_and_decoded_with_the_box_it_masks() {
    let key = key_for_url("http://h/mask.png");
    let layer = verve_layout::MaskLayer {
        fills: vec![Fill::Picture {
            image: key,
            area: verve_dom::Rect::new(0., 0., 1., 1.),
            tile: verve_dom::Rect::new(0., 0., 1., 1.),
            step: [1., 1.],
            count: [1, 1],
            frame: 0,
            fixed: false,
        }],
        composite: verve_layout::Composite::Add,
        luminance: false,
    };
    let list = DisplayList {
        revision: 1,
        items: vec![
            PaintItem::PushMask(Arc::new(verve_layout::MaskItem {
                bounds: verve_dom::Rect::new(0., 0., 1., 1.),
                scrolls: Vec::new(),
                layers: vec![layer],
                clip_shape: None,
            })),
            PaintItem::PopMask,
        ]
        .into(),
        ..DisplayList::default()
    };
    assert!(names_in(&list, (0., 0.)).contains(&key));
    assert!(names_in(&list, (100., 100.)).contains(&key));
    let mut images = PageImages::new();
    assert!(images.draws_pictures(&list));
    let page = held("http://h/mask.png", RED);
    settle(&mut images, &page, &list);
    assert!(images.table().0.get(key).is_some());
}

#[test]
fn filtered_picture_walk_matches_full_placement_under_a_mask() {
    let bounds = Rect::new(2., 3., 20., 10.);
    let fill = |image| Fill::Picture {
        image,
        area: bounds,
        tile: bounds,
        step: [20., 10.],
        count: [1, 1],
        frame: 0,
        fixed: false,
    };
    let mut background = solid();
    if let PaintItem::Box(item) = &mut background {
        item.extras = Some(Box::new(verve_layout::BoxItemExtras {
            background: vec![Fill::Raster(ImageKey(1 << 63)), fill(ImageKey(2))],
            ..Default::default()
        }));
    }
    let image = list_naming(&["http://h/i.png"])
        .items
        .first()
        .unwrap()
        .clone();
    let list = DisplayList {
        items: vec![
            solid(),
            PaintItem::PushMask(Arc::new(verve_layout::MaskItem {
                bounds,
                scrolls: Vec::new(),
                clip_shape: None,
                layers: vec![verve_layout::MaskLayer {
                    fills: vec![fill(ImageKey(3))],
                    composite: verve_layout::Composite::Add,
                    luminance: false,
                }],
            })),
            PaintItem::PushOpacity {
                node: 1,
                opacity: 0.5,
            },
            solid(),
            background,
            image,
            PaintItem::PopOpacity,
            PaintItem::PopMask,
        ]
        .into(),
        ..Default::default()
    };
    for port in [None, Some(Rect::new(0., 0., 100., 100.))] {
        let (all, masks) = list.placed_masked(&|_| None, port);
        let (pictures, kept) = list.placed_for_images(port);
        assert_eq!(pictures.len(), 2);
        assert_eq!(kept.len(), masks.len());
        assert!(std::ptr::eq(kept[0].item, masks[0].item));
        for (old, new) in all[2..].iter().zip(&pictures) {
            assert!(std::ptr::eq(old.item, new.item));
            assert_eq!(old.mask, new.mask);
            assert_eq!(old.opacity, new.opacity);
            assert_eq!(old.shift, new.shift);
        }
    }
    let (keys, sizes) = names_and_sizes_in(&list, (100., 100.));
    assert_eq!(
        keys,
        HashSet::from([ImageKey(2), ImageKey(3), key_for_url("http://h/i.png")])
    );
    assert_eq!(sizes[&ImageKey(2)], (20, 10));
}

#[test]
fn sequential_images_reuse_one_decoder() {
    let mut images = PageImages::new();
    let url = "http://h/replaced.png";
    let list = list_naming(&[url]);
    settle(&mut images, &held(url, RED), &list);
    let pool = Arc::clone(images.pool.as_ref().unwrap());
    assert_eq!(pool.workers.strong_count(), 1);
    assert_eq!(pool.outstanding.load(Ordering::Relaxed), 0);
    settle(&mut images, &held(url, RED), &list);
    assert!(Arc::ptr_eq(&pool, images.pool.as_ref().unwrap()));
    assert_eq!(pool.workers.strong_count(), 1);
    assert_eq!(pool.outstanding.load(Ordering::Relaxed), 0);
    assert!(images.table().0.get(key_for_url(url)).is_some());
}

#[test]
fn a_queued_source_change_can_start_a_second_decoder() {
    let mut images = PageImages::new();
    // 模拟首个线程尚未取走任务，避免依赖线程调度和解码速度。
    let (tx, rx) = channel();
    let first = Arc::new(tx);
    let pool = Arc::new(DecodePool::new(&first));
    images.pool = Some(Arc::clone(&pool));
    images.done = Some(rx);
    let url = "http://h/replaced.png";
    let list = list_naming(&[url]);
    images.sync(
        &held(url, b"broken"),
        &HashMap::new(),
        (Some(&list), (0., 0.)),
    );
    assert_eq!(pool.outstanding.load(Ordering::Relaxed), 1);
    assert_eq!(pool.workers.strong_count(), 1);
    settle(&mut images, &held(url, RED), &list);
    assert_eq!(pool.workers.strong_count(), 2);
    assert_eq!(pool.outstanding.load(Ordering::Relaxed), 0);
    assert_eq!(images.pending(), 0);
    assert!(images.table().0.get(key_for_url(url)).is_some());
}

#[test]
fn hidden_trim_waits_for_the_current_decode_after_a_source_change() {
    let mut images = PageImages::new();
    let key = ImageKey(1);
    images.set_hidden(true, Instant::now());
    let (tx, rx) = channel();
    images.done = Some(rx);
    let tx = Arc::new(tx);
    images.pool = Some(Arc::new(DecodePool::new(&tx)));
    images.sent.insert(key, 2);
    images.inflight.insert(key, 2);
    for version in [1, 2] {
        tx.send(Done {
            key,
            version,
            frames: None,
        })
        .unwrap();
        assert_eq!(images.trim_cache(true), 0);
        assert_eq!(images.pool.is_some(), version == 1);
        assert_eq!(images.pending(), usize::from(version == 1));
    }
}

#[test]
fn deep_trim_rebuilds_hidden_pixels_even_when_the_list_is_unchanged() {
    let mut images = PageImages::new();
    let url = "http://h/draft.png";
    let key = key_for_url(url);
    let page = held(url, RED);
    settle(&mut images, &page, &list_naming(&[url]));
    let pixels = Arc::downgrade(&images.table().0.get(key).unwrap().frames[0].0);
    assert_eq!(images.trim_cache(true), 0, "visible frame stays resident");
    assert!(!images.table().1);
    images.set_hidden(true, Instant::now());
    assert_eq!(images.trim_cache(false), 0);
    assert_eq!(images.trim_cache(true), 4);
    assert!(pixels.upgrade().is_none(), "no stale published copy");
    assert!(images.pool.is_none());
    assert_eq!(images.trim_cache(true), 0);
    assert!(images.next_release().is_none());
    images.set_hidden(false, Instant::now());
    images.sync(&page, &HashMap::new(), (None, (0., 0.)));
    assert_eq!(images.pending(), 1);
    for _ in 0..500 {
        images.poll_decoded();
        if images.pending() == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let (table, changed) = images.table();
    assert!(changed);
    assert_eq!(&*table.get(key).unwrap().frames[0].0, &[0, 0, 255, 255]);
}

#[test]
fn pressure_trims_idle_pixels_without_invalidating_visible_or_in_use_frames() {
    let mut images = PageImages::new();
    let mut page = held("a", RED);
    page.extend(held("b", RED));
    let both = list_naming(&["a", "b"]);
    settle(&mut images, &page, &both);
    let prior = images.table().0;
    let a = key_for_url("a");
    let b = key_for_url("b");
    images.sync(
        &page,
        &HashMap::new(),
        (Some(&list_naming(&["a"])), (0., 0.)),
    );
    assert_eq!(images.trim_cache(false), 4);
    let (trimmed, changed) = images.table();
    assert!(changed && trimmed.get(b).is_none());
    assert!(prior.get(b).is_some());
    assert!(Arc::ptr_eq(
        &prior.get(a).unwrap().frames[0].0,
        &trimmed.get(a).unwrap().frames[0].0
    ));
    assert_eq!(images.trim_cache(false), 0);
    assert!(!images.table().1);
    settle(&mut images, &page, &both);
    assert_eq!(images.table().0.len(), 2);
}

#[test]
fn deep_trim_keeps_fallback_pixels_after_a_failed_source_replacement() {
    let mut images = PageImages::new();
    let list = list_naming(&["a"]);
    settle(&mut images, &held("a", RED), &list);
    settle(&mut images, &held("a", b"broken"), &list);
    images.set_hidden(true, Instant::now());
    assert_eq!(images.trim_cache(true), 0);
    assert_eq!(images.table().0.len(), 1);
}

#[test]
fn an_animation_stands_still_while_the_window_is_not_drawn_and_goes_on_after() {
    let mut images = PageImages::new();
    let key = ImageKey(1);
    let frame = |ms| (Arc::<[u8]>::from(vec![0u8; 4]), Duration::from_millis(ms));
    images.decoded.insert(
        key,
        Arc::new(ImageFrames {
            width: 1,
            height: 1,
            frames: vec![frame(100), frame(100)],
            loops: 0,
        }),
    );
    let start = Instant::now();
    images.clocks.insert(key, start);
    images.named.insert(key);
    images.sent.insert(key, 1);
    images.known.insert(
        1,
        Known {
            key,
            _bytes: Arc::from(RED),
            decoded: true,
            seen: false,
        },
    );
    assert!(images.next_frame(start).is_some());
    images.set_hidden(true, start + Duration::from_millis(50));
    assert_eq!(images.trim_cache(true), 0);
    assert!(images.next_frame(start + Duration::from_secs(9)).is_none());
    let later = start + Duration::from_secs(9);
    images.set_hidden(false, later);
    assert_eq!(images.next_frame(later), Some(Duration::from_millis(50)));
}

#[test]
fn pictures_far_from_the_window_are_let_go_of_once_the_list_is_still() {
    let mut images = PageImages::new();
    let page = held("http://h/far.png", RED);
    let mut list = list_naming(&["http://h/far.png"]);
    settle(&mut images, &page, &list);
    assert_eq!(images.table().0.len(), 1);
    list.items.mutate_at(0, |item| {
        if let PaintItem::Image { bounds, .. } = item {
            *bounds = verve_dom::Rect::new(0., 10_000., 1., 1.);
        }
    });
    images.sync(&page, &HashMap::new(), (Some(&list), (100., 100.)));
    assert_eq!(images.table().0.len(), 1);
    assert!(images.next_release().is_some());
    images.list_changed = Instant::now() - RELEASE_AFTER;
    images.sync(&page, &HashMap::new(), (None, (100., 100.)));
    let (table, changed) = images.table();
    assert!(changed && table.is_empty());
    assert!(images.next_release().is_none());
}

#[test]
fn downsample_target_scales_oversized_bitmaps_and_keeps_small_ones() {
    assert_eq!(downsample_target((1200, 800), (300, 200)), Some((300, 200)));
    // `object-fit: cover` protection: use the larger axis scale so neither axis blurs.
    assert_eq!(downsample_target((2000, 200), (1000, 180)), None);
    assert_eq!(downsample_target((300, 200), (260, 180)), None);
    // Medium/small cover thumbnails (<= 512x512) skip CPU resize and let GPU sample directly.
    assert_eq!(downsample_target((336, 190), (178, 100)), None);
    assert_eq!(downsample_target((96, 96), (64, 64)), None);
    assert_eq!(downsample_target((1200, 800), (0, 0)), None);
}

#[test]
fn release_due_fires_after_delay_and_drops_far_vectors() {
    let mut images = PageImages::new();
    let svg = b"<svg xmlns='http://www.w3.org/2000/svg' width='10' height='10'></svg>";
    let page = HashMap::from([(
        "http://h/icon.svg".to_owned(),
        ImageBytes {
            mime: Some("image/svg+xml".into()),
            bytes: Arc::from(&svg[..]),
            natural: (10, 10),
        },
    )]);
    let mut list = list_naming(&["http://h/icon.svg"]);
    images.sync(&page, &HashMap::new(), (Some(&list), (100., 100.)));
    assert!(
        images
            .table()
            .0
            .vector(key_for_url("http://h/icon.svg"))
            .is_some()
    );
    list.items.mutate_at(0, |item| {
        if let PaintItem::Image { bounds, .. } = item {
            *bounds = verve_dom::Rect::new(0., 10_000., 10., 10.);
        }
    });
    images.sync(&page, &HashMap::new(), (Some(&list), (100., 100.)));
    assert!(!images.release_due());
    images.list_changed = Instant::now() - RELEASE_AFTER;
    assert!(images.release_due());
    // 后台不再送新列表。即使没有在途解码，触发一次到期回收也应撤销截止时间。
    images.set_hidden(true, Instant::now());
    assert_eq!(images.pending(), 0);
    assert!(images.next_release().is_some());
    let old = Arc::downgrade(&images.table().0);
    assert!(old.upgrade().is_some());
    images.poll_decoded();
    assert!(old.upgrade().is_none(), "后台到期回收无需等到下次发布");
    assert_eq!(images.next_release(), None);
    images.sync(&page, &HashMap::new(), (None, (100., 100.)));
    assert!(
        images
            .table()
            .0
            .vector(key_for_url("http://h/icon.svg"))
            .is_none()
    );
    assert!(!images.release_due());
}

#[test]
fn poll_decoded_drains_parallel_batch_without_resyncing_document_snapshot() {
    let mut images = PageImages::new();
    let mut page = HashMap::new();
    let mut urls = Vec::new();
    for i in 0..16 {
        let url = format!("http://h/pic-{i}.png");
        page.insert(
            url.clone(),
            ImageBytes {
                mime: Some("image/png".into()),
                bytes: Arc::from(RED),
                natural: (1, 1),
            },
        );
        urls.push(url);
    }
    let url_refs: Vec<&str> = urls.iter().map(String::as_str).collect();
    let list = list_naming(&url_refs);
    images.sync(&page, &HashMap::new(), (Some(&list), (0., 0.)));
    for _ in 0..500 {
        if images.pending() == 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
        images.poll_decoded();
    }
    assert_eq!(images.pending(), 0);
    let (table, changed) = images.table();
    assert!(changed);
    assert_eq!(table.len(), 16);
}

#[test]
fn canvas_replacement_releases_old_pixels_when_the_last_reader_finishes() {
    let mut images = PageImages::new();
    let mut canvases = HashMap::from([(
        7,
        CanvasFrame {
            width: 1,
            height: 1,
            generation: 1,
            pixels: Arc::from([200u8, 100, 50, 255]),
        },
    )]);
    let key = canvas_key(7, 1);
    images.named.insert(key);
    images.sync_surfaces(&canvases);
    let (reader, changed) = images.table();
    assert!(changed);
    let old = Arc::downgrade(&reader.get(key).unwrap().frames[0].0);
    images.sync_surfaces(&canvases);
    let (same, changed) = images.table();
    assert!(!changed && Arc::ptr_eq(&reader, &same));
    drop(same);

    let frame = canvases.get_mut(&7).unwrap();
    frame.generation = 2;
    frame.pixels = Arc::from([12u8, 30, 40, 0]);
    let next = canvas_key(7, 2);
    images.named = HashSet::from([next]);
    images.sync_surfaces(&canvases);
    assert_eq!(
        reader.get(key).unwrap().frames[0].0.as_ref(),
        &[50, 100, 200, 255]
    );
    drop(reader);
    assert!(old.upgrade().is_none(), "不等下一次 table() 就能释放旧帧");
    let (current, changed) = images.table();
    assert!(changed && current.get(key).is_none());
    assert_eq!(current.get(next).unwrap().frames[0].0.as_ref(), &[0; 4]);
}

#[test]
fn hibernation_drops_frame_copies_and_resyncs_from_the_unchanged_canvas() {
    let mut images = PageImages::new();
    let frame = CanvasFrame {
        width: 1,
        height: 1,
        generation: 1,
        pixels: Arc::from([200u8, 100, 50, 255]),
    };
    let canvases = HashMap::from([(7, frame)]);
    let key = canvas_key(7, 1);
    images.named.insert(key);
    images.sync_surfaces(&canvases);
    let old = Arc::downgrade(&images.surfaces[&key]);
    let (table, _) = images.table();
    drop(table);
    let base = Arc::new(DisplayList::default());
    let weak = Arc::downgrade(&base);
    images.patched = Some(Patched {
        base: base.revision,
        list: base,
        frames: HashMap::new(),
    });
    let now = Instant::now();
    images.set_hidden(true, now);
    assert_eq!(images.trim_cache(false), 0);
    assert!(old.upgrade().is_some());
    assert_eq!(images.hibernate(), 4);
    assert!(old.upgrade().is_none() && weak.upgrade().is_none());
    assert!(images.table().0.is_empty());
    assert_eq!(images.hibernate(), 0);
    images.set_hidden(false, now);
    images.sync(&HashMap::new(), &canvases, (None, (1., 1.)));
    assert_eq!(
        images.surfaces[&key].frames[0].0.as_ref(),
        &[50, 100, 200, 255]
    );
    assert!(images.table().1);
}

#[test]
fn surface_unpremultiply_matches_integer_division_bit_for_bit() {
    let mut rgba = Vec::with_capacity(256 * 256 * 4);
    for a in 0u8..=255 {
        for c in 0u8..=255 {
            rgba.extend_from_slice(&[c, c.wrapping_add(17), c.wrapping_mul(3), a]);
        }
    }
    let frame = CanvasFrame {
        width: 256,
        height: 256,
        generation: 1,
        pixels: Arc::from(rgba.as_slice()),
    };
    let out = surface(&frame);
    let got = &out.frames[0].0;
    assert_eq!(got.len(), rgba.len());
    for (src, dst) in rgba.as_chunks::<4>().0.iter().zip(got.as_chunks::<4>().0) {
        let a = src[3];
        let expected = if a == 255 {
            [src[2], src[1], src[0], 255]
        } else if a == 0 {
            [0, 0, 0, 0]
        } else {
            let alpha = u32::from(a);
            let half = alpha / 2;
            [
                ((u32::from(src[2]) * 255 + half) / alpha).min(255) as u8,
                ((u32::from(src[1]) * 255 + half) / alpha).min(255) as u8,
                ((u32::from(src[0]) * 255 + half) / alpha).min(255) as u8,
                a,
            ]
        };
        assert_eq!(*dst, expected, "mismatch for rgba={src:?}");
    }
}

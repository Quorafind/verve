//! Tests of the pictures a window keeps: made once, made again when replaced, faded copies,
//! video frames, and the cache of baked effects.

use super::*;
use crate::plan::Shape;
use verve_layout::{ColorStop, Gradient, LinearDirection, Rgba};

fn spec() -> RasterSpec {
    let stop = |color| ColorStop {
        color,
        position: None,
    };
    RasterSpec {
        key: ImageKey(1 << 63),
        gradient: Gradient::Linear {
            direction: LinearDirection::Angle(90.),
            stops: vec![stop([1., 0., 0., 0.5]), stop([0., 0., 1., 0.5])],
            repeating: false,
        },
        size: [4., 2.],
    }
}

fn bytes(picture: &RenderImage) -> Vec<u8> {
    picture.as_bytes(0).expect("pixels").to_vec()
}

#[test]
fn a_translucent_gradient_is_straight_alpha_and_fading_scales_only_alpha() {
    let mut pictures = Pictures::default();
    let plain = pictures.get(&spec(), 1., 1.).expect("a picture");
    let first = bytes(&plain)[..4].to_vec();
    // BGRA of a half-transparent, almost red pixel: its color is not darkened by its alpha.
    assert!(first[2] > 200 && first[0] < 60, "{first:?}");
    assert!((120..=135).contains(&first[3]), "{first:?}");
    let faded = pictures.get(&spec(), 1., 0.5).expect("a picture");
    let second = bytes(&faded)[..4].to_vec();
    assert_eq!(second[..3], first[..3]);
    assert_eq!(
        u32::from(second[3]),
        (f32::from(first[3]) * 0.5).round() as u32
    );
}

fn table_of(color: u8) -> Arc<ImageTable> {
    let bytes: Arc<[u8]> = Arc::from(vec![color, 0, 0, 255]);
    let frames = ImageFrames {
        width: 1,
        height: 1,
        frames: vec![(bytes, std::time::Duration::ZERO)],
        loops: 1,
    };
    Arc::new(ImageTable::new([(ImageKey(3), Arc::new(frames))].into()))
}

#[test]
#[cfg(feature = "renderer-process")]
fn window_tiles_share_the_plain_image_and_retire_faded_copies_on_replacement() {
    let key = ImageKey(3);
    let mut pictures = Pictures::default();
    let new_table = |tile: &Arc<crate::WindowTile>| {
        Arc::new(ImageTable::from_bgra_tiles([(key, tile.clone())]))
    };
    let original = vec![37, 81, 166, 200, 45, 72, 33, 255];
    let ptr = original.as_ptr();
    let tile = Arc::new(crate::WindowTile::new(2, 1, original).unwrap());
    pictures.set_table(new_table(&tile));
    let plain = pictures.image(key, 0, 1.).unwrap();
    assert!(Arc::ptr_eq(&plain, &tile.image));
    assert_eq!(plain.as_bytes(0).unwrap().as_ptr(), ptr);
    assert!(pictures.by_page[&key].frames.is_none());
    let faded = pictures.image(key, 0, 0.5).unwrap();
    assert_eq!(bytes(&faded), [37, 81, 166, 100, 45, 72, 33, 128]);
    assert_eq!(tile.pixels(), &[37, 81, 166, 200, 45, 72, 33, 255]);

    // 同一块随其他槽位的更新进入新表，不应重复上传或淘汰。
    pictures.set_table(new_table(&tile));
    assert!(pictures.take_retired().is_empty());
    assert!(Arc::ptr_eq(&plain, &pictures.image(key, 10, 1.).unwrap()));
    assert!(Arc::ptr_eq(&faded, &pictures.image(key, 0, 0.5).unwrap()));
    let replacement = Arc::new(crate::WindowTile::new(1, 1, vec![2, 4, 6, 255]).unwrap());
    pictures.set_table(new_table(&replacement));
    let retired = pictures.take_retired();
    assert_eq!(retired.len(), 2);
    assert!(retired.iter().any(|image| Arc::ptr_eq(image, &plain)));
    assert!(retired.iter().any(|image| Arc::ptr_eq(image, &faded)));
    assert!(Arc::ptr_eq(
        &replacement.image,
        &pictures.image(key, 0, 1.).unwrap()
    ));

    // 相同键在常规图片和进程图块之间切换时，不能使用旧来源的句柄。
    pictures.set_table(table_of(19));
    assert!(Arc::ptr_eq(&pictures.take_retired()[0], &replacement.image));
    let decoded = pictures.image(key, 0, 1.).unwrap();
    assert_eq!(bytes(&decoded), [19, 0, 0, 255]);
    pictures.set_table(new_table(&tile));
    assert!(Arc::ptr_eq(&pictures.take_retired()[0], &decoded));
    assert!(Arc::ptr_eq(&pictures.image(key, 0, 1.).unwrap(), &plain));
    pictures.set_table(Arc::default());
    assert!(Arc::ptr_eq(&pictures.take_retired()[0], &plain));
    assert!(pictures.image(key, 0, 1.).is_none());
}

#[test]
#[cfg(feature = "renderer-process")]
fn window_tiles_use_the_whole_key_and_retire_only_on_replacement() {
    let mut pictures = Pictures::default();
    // 投影键借用 canvas 的编码，低位也属于图块身份，不代表同一画布的代次。
    let a = verve_layout::canvas_key(9, 1);
    let b = verve_layout::canvas_key(9, 2);
    let tile = |color| Arc::new(crate::WindowTile::new(1, 1, vec![color, 0, 0, 255]).unwrap());
    let kept = tile(1);
    pictures.set_table(Arc::new(ImageTable::from_bgra_tiles([
        (a, kept.clone()),
        (b, tile(2)),
    ])));
    let first = pictures.image(a, 0, 1.).unwrap();
    let second = pictures.image(b, 0, 1.).unwrap();
    assert_eq!(pictures.by_page.len(), 2);
    assert!(pictures.take_retired().is_empty());

    pictures.set_table(Arc::new(ImageTable::from_bgra_tiles([
        (a, kept),
        (b, tile(3)),
    ])));
    let retired = pictures.take_retired();
    assert_eq!(retired.len(), 1);
    assert!(Arc::ptr_eq(&retired[0], &second));
    assert!(Arc::ptr_eq(&pictures.image(a, 0, 1.).unwrap(), &first));
    assert_eq!(bytes(&pictures.image(b, 0, 1.).unwrap()), [3, 0, 0, 255]);
}

#[test]
#[cfg(feature = "renderer-process")]
fn idle_window_tiles_retire_the_oldest_handle_and_can_be_drawn_again() {
    let mut pictures = Pictures::default();
    let tiles = [1, 2].map(|color| {
        Arc::new(crate::WindowTile::new(1024, 768, vec![color; 1024 * 768 * 4]).unwrap())
    });
    let [a, b] = [
        verve_layout::canvas_key(1, 0),
        verve_layout::canvas_key(2, 0),
    ];
    pictures.set_table(Arc::new(ImageTable::from_bgra_tiles([
        (a, tiles[0].clone()),
        (b, tiles[1].clone()),
    ])));
    pictures.image(a, 0, 1.).unwrap();
    pictures.end_frame();
    pictures.image(b, 0, 1.).unwrap();
    pictures.end_frame();
    pictures.end_frame();
    let retired = pictures.take_retired();
    assert_eq!(retired.len(), 1);
    assert!(Arc::ptr_eq(&retired[0], &tiles[0].image));
    assert!(!pictures.by_page.contains_key(&a));
    assert!(pictures.by_page.contains_key(&b));
    assert!(Arc::ptr_eq(
        &pictures.image(a, 0, 1.).unwrap(),
        &tiles[0].image
    ));
}

#[test]
fn a_page_picture_is_made_once_remade_when_replaced_and_given_up_when_not_drawn() {
    let mut pictures = Pictures::default();
    assert!(pictures.image(ImageKey(3), 0, 1.).is_none());
    pictures.set_table(table_of(1));
    let first = pictures.image(ImageKey(3), 0, 1.).expect("a picture");
    let again = pictures.image(ImageKey(3), 0, 1.).expect("a picture");
    assert!(Arc::ptr_eq(&first, &again));
    assert_eq!(first.frame_count(), 1);
    // The table replaced the picture: the old one is given up, the new one is made.
    let frames = Arc::clone(pictures.table.get(ImageKey(3)).unwrap());
    pictures.set_table(Arc::new(ImageTable::new([(ImageKey(3), frames)].into())));
    assert!(pictures.take_retired().is_empty());
    assert!(Arc::ptr_eq(
        &first,
        &pictures.image(ImageKey(3), 0, 1.).unwrap()
    ));
    pictures.set_table(table_of(2));
    // 换表后即使当前图片不再绘制，旧像素也必须进入本轮回收队列。
    let retired = pictures.take_retired();
    assert_eq!(retired.len(), 1);
    assert!(Arc::ptr_eq(&first, &retired[0]));
    assert!(pictures.by_page.is_empty());
    let next = pictures.image(ImageKey(3), 0, 1.).expect("a picture");
    assert!(!Arc::ptr_eq(&first, &next));
    assert!(pictures.take_retired().is_empty());
    pictures.end_frame();
    // Drawn once more within the grace period it is the same picture.
    assert!(Arc::ptr_eq(
        &next,
        &pictures.image(ImageKey(3), 0, 1.).unwrap()
    ));
    // Not drawn for a long while, it is kept while the table holds it and what is not drawn
    // fits the budget,
    for _ in 0..1000 {
        pictures.end_frame();
    }
    assert!(pictures.take_retired().is_empty());
    assert_eq!(pictures.by_page.len(), 1);
    // and is given up at once when the renderer lets go of it (it is out of the table).
    pictures.set_table(Arc::new(ImageTable::default()));
    assert!(pictures.by_page.is_empty());
    assert_eq!(pictures.take_retired().len(), 1);
    // Pictures not drawn that do not fit the budget: the least recently drawn goes first.
    // Each 1024x768 BGRA image is 3 MiB: one fits within `IDLE_BYTES` (4 MiB), two do not.
    let big = |_| {
        Arc::new(ImageFrames {
            width: 1024,
            height: 768,
            frames: vec![(
                Arc::from(vec![0u8; 1024 * 768 * 4]),
                std::time::Duration::ZERO,
            )],
            loops: 1,
        })
    };
    pictures.set_table(Arc::new(ImageTable::new(
        [(ImageKey(4), big(4)), (ImageKey(5), big(5))].into(),
    )));
    pictures.image(ImageKey(4), 0, 1.).expect("a picture");
    pictures.end_frame();
    pictures.image(ImageKey(5), 0, 1.).expect("a picture");
    pictures.end_frame();
    pictures.end_frame();
    assert!(
        !pictures.by_page.contains_key(&ImageKey(4)),
        "the older goes first"
    );
    assert!(pictures.by_page.contains_key(&ImageKey(5)));
}

#[test]
fn a_faded_copy_is_kept_for_one_opacity_and_a_picture_not_drawn_is_given_up() {
    let mut pictures = Pictures::default();
    let a = pictures.get(&spec(), 1., 0.5).expect("a picture");
    let b = pictures.get(&spec(), 1., 0.5).expect("a picture");
    assert!(Arc::ptr_eq(&a, &b));
    let c = pictures.get(&spec(), 1., 0.25).expect("a picture");
    assert!(!Arc::ptr_eq(&a, &c));
    // The copy for 0.5 is given up at once (a frame later it reaches the atlas).
    assert_eq!(pictures.take_retired().len(), 1);
    // A frame that draws nothing gives up the picture and its copy.
    pictures.end_frame();
    pictures.end_frame();
    assert_eq!(pictures.take_retired().len(), 2);
    assert!(pictures.by_gradient.is_empty());
}

#[test]
fn a_newer_generation_of_a_canvas_gives_up_the_older_at_once() {
    let mut pictures = Pictures::default();
    let surface = |color: u8| ImageFrames {
        width: 1,
        height: 1,
        frames: vec![(Arc::from(vec![color, 0, 0, 255]), std::time::Duration::ZERO)],
        loops: 1,
    };
    let (first, next) = (
        verve_layout::canvas_key(9, 1),
        verve_layout::canvas_key(9, 2),
    );
    // 两代放在同一张表里，确保旧画布由绘制新一代时淘汰，排除换表回收的干扰。
    pictures.set_table(Arc::new(ImageTable::new(
        [(first, Arc::new(surface(1))), (next, Arc::new(surface(2)))].into(),
    )));
    let old = pictures.image(first, 0, 1.).expect("a surface");
    let new = pictures.image(next, 0, 1.).expect("a surface");
    assert!(!Arc::ptr_eq(&old, &new));
    // Not after a grace period of 300 frames: when the newer one is first drawn.
    assert_eq!(pictures.take_retired().len(), 1);
    assert_eq!(pictures.by_page.len(), 1);
}

#[test]
fn a_cached_drawing_is_reused_without_resolving_its_source_again() {
    let mut pictures = Pictures::default();
    let key = ImageKey(11);
    let source: Arc<[u8]> = Arc::from(
        &br#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="2"><rect width="4" height="2" fill="red"/></svg>"#[..],
    );
    let spec = [VectorSpec { key, source }];
    let first = pictures
        .page(key, 0, 1., &spec, [8., 4.])
        .expect("a picture");
    // The source may no longer be in this frame's display list after scrolling; a cache hit
    // still has the pixels and must not search for it or rasterise them again.
    let again = pictures
        .page(key, 0, 1., &[], [8., 4.])
        .expect("the cached picture");
    assert!(Arc::ptr_eq(&first, &again));
    assert!(pictures.take_retired().is_empty());
}

#[test]
fn replacing_a_url_vector_retires_all_sizes_and_shows_new_pixels() {
    let mut pictures = Pictures::default();
    let key = ImageKey(13);
    let table = |color: &str| {
        let source = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="2" height="1"><rect width="2" height="1" fill="{color}"/></svg>"#
        );
        let vector = verve_layout::VectorImage::new(Arc::from(source.into_bytes()));
        Arc::new(ImageTable::default().with_vectors([(key, vector)].into()))
    };
    let red = table("red");
    let list = DisplayList::default();
    let bounds = Rect::new(0., 0., 16., 8.);
    let group = [Command {
        clip: None,
        shape: Shape::Picture {
            bounds,
            visible: bounds,
            radii: [0.; 4],
            image: key,
            frame: 0,
            alpha: 1.,
        },
    }];
    let bake = |pictures: &mut Pictures| {
        pictures
            .rounded_clipped(&list, (bounds, [2.; 4], &group), bounds, 1., None)
            .expect("rounded SVG")
            .image
    };
    let center = |image: &RenderImage| {
        let index = (4 * 16 + 8) * 4;
        bytes(image)[index..index + 4].to_vec()
    };
    pictures.set_table(Arc::clone(&red));
    let red_card = bake(&mut pictures);
    assert_eq!(center(&red_card), [0, 0, 255, 255]);
    let small = pictures.page(key, 0, 1., &[], [8., 4.]).unwrap();
    pictures.page(key, 0, 1., &[], [16., 8.]).unwrap();
    pictures.end_frame();
    pictures.set_table(Arc::new((*red).clone()));
    assert!(Arc::ptr_eq(&red_card, &bake(&mut pictures)));
    let reused = pictures.page(key, 0, 1., &[], [8., 4.]).unwrap();
    assert!(Arc::ptr_eq(&small, &reused));
    pictures.page(key, 0, 1., &[], [32., 16.]).unwrap();
    assert_eq!(pictures.take_retired().len(), 1);
    assert!(pictures.by_vector.contains_key(&(key, 8, 4)));
    assert_eq!(pictures.by_vector.len(), 2);
    pictures.set_table(table("blue"));
    assert_eq!(pictures.take_retired().len(), 2);
    assert_eq!(center(&bake(&mut pictures)), [255, 0, 0, 255]);
    let blue = pictures.page(key, 0, 1., &[], [8., 4.]).unwrap();
    assert_eq!(&bytes(&small)[..4], &[0, 0, 255, 255]);
    assert_eq!(&bytes(&blue)[..4], &[255, 0, 0, 255]);
    pictures.set_table(Arc::new(ImageTable::default()));
    assert!(pictures.page(key, 0, 1., &[], [8., 4.]).is_none());
    assert_eq!(center(&bake(&mut pictures)), [0; 4]);
}

#[test]
fn alternating_drawing_sizes_keep_the_recent_pair_then_retire_both() {
    let mut pictures = Pictures::default();
    let key = ImageKey(12);
    let source: Arc<[u8]> = Arc::from(
        &br#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="2"><rect width="4" height="2" fill="red"/></svg>"#[..],
    );
    let spec = [VectorSpec { key, source }];
    let small = pictures
        .page(key, 0, 1., &spec, [8., 4.])
        .expect("a picture");
    assert_eq!(small.size(0).width.0, 8);
    pictures.end_frame();
    let large = pictures
        .page(key, 0, 1., &spec, [16., 8.])
        .expect("another picture");
    assert_eq!((large.size(0).width.0, large.size(0).height.0), (16, 8));
    // Red and opaque, as BGRA.
    assert_eq!(&large.as_bytes(0).unwrap()[..4], &[0, 0, 255, 255]);
    pictures.end_frame();

    // Both sizes stay cached: alternating them must not rasterise either one again.
    let small_again = pictures
        .page(key, 0, 1., &spec, [8., 4.])
        .expect("the first size again");
    assert!(Arc::ptr_eq(&small, &small_again));
    assert_eq!(&small_again.as_bytes(0).unwrap()[..4], &[0, 0, 255, 255]);
    pictures.end_frame();
    let large_again = pictures
        .page(key, 0, 1., &spec, [16., 8.])
        .expect("the second size again");
    assert!(Arc::ptr_eq(&large, &large_again));
    assert!(pictures.take_retired().is_empty());
    assert_eq!(pictures.by_vector.len(), 2);

    // The existing idle grace and byte budget still release both when nothing draws them.
    for _ in 0..VECTOR_IDLE_FRAMES {
        pictures.end_frame();
    }
    assert_eq!(pictures.by_vector.len(), 2);
    pictures.end_frame();
    assert_eq!(pictures.by_vector.len(), 1);
    pictures.end_frame();
    assert!(pictures.by_vector.is_empty());
    assert_eq!(pictures.take_retired().len(), 2);
}

#[test]
fn video_frames_replace_old_textures_immediately_without_leaking() {
    let mut pictures = Pictures::default();
    let frame_table = |seq: u64, b: u8| {
        let frame = Arc::new(VideoFrame {
            seq,
            width: 2,
            height: 2,
            pixels: Arc::new([b, 0, 0, 255].repeat(4)),
        });
        Arc::new(VideoFrameTable::new([(7, frame)].into()))
    };
    assert!(pictures.set_videos(frame_table(1, 10)));
    assert!(!pictures.set_videos(frame_table(1, 10)));
    let first = pictures.video(7, 1.).expect("frame 1");
    let again = pictures.video(7, 1.).expect("frame 1 cached");
    assert!(Arc::ptr_eq(&first, &again));
    assert!(pictures.take_retired().is_empty());

    // New sequence number immediately retires the previous frame texture.
    assert!(pictures.set_videos(frame_table(2, 20)));
    assert_eq!(pictures.take_retired().len(), 1);
    let second = pictures.video(7, 1.).expect("frame 2");
    assert!(!Arc::ptr_eq(&first, &second));
    assert_eq!(&bytes(&second)[..4], &[20, 0, 0, 255]);

    // Removing the node from the table retires its texture immediately.
    assert!(pictures.set_videos(Arc::new(VideoFrameTable::default())));
    assert_eq!(pictures.take_retired().len(), 1);
    assert!(pictures.by_video.is_empty());
}

#[test]
fn live_delta_reuses_images_and_switches_to_authoritative_snapshots() {
    let mut pictures = Pictures::default();
    let delta = |node, seq, blue| {
        let frame = Arc::new(VideoFrame {
            seq,
            width: 1,
            height: 1,
            pixels: Arc::new(vec![blue, 0, 0, 255]),
        });
        VideoFrameTable::new([(node, frame)].into())
    };
    assert!(pictures.apply_live_videos(delta(2, 1, 21), &[]));
    let first = pictures.video(2, 1.).unwrap();
    let faded = pictures.video(2, 0.5).unwrap();
    assert!(!pictures.apply_live_videos(delta(2, 1, 99), &[]));
    assert!(pictures.apply_live_videos(delta(3, 1, 31), &[]));
    assert!(Arc::ptr_eq(&first, &pictures.video(2, 1.).unwrap()));
    let captured = pictures.capture_videos();
    assert_eq!(captured.len(), 2);
    assert_eq!(captured.get(2).unwrap().pixels[0], 21);
    assert!(pictures.apply_live_videos(VideoFrameTable::default(), &[2]));
    assert!(pictures.video(2, 1.).is_none());
    let retired = pictures.take_retired();
    assert_eq!(retired.len(), 2);
    assert!(retired.iter().any(|v| Arc::ptr_eq(v, &faded)));

    // 空快照也必须清除仍在直通缓存里的节点，不能按空 CPU 表将其去重。
    assert!(pictures.set_videos(Arc::default()));
    assert!(pictures.capture_videos().is_empty());
    assert!(pictures.video(3, 1.).is_none());
    assert_eq!(pictures.take_retired().len(), 1);
    assert!(pictures.set_videos(Arc::new(delta(2, 2, 22))));
    assert!(pictures.apply_live_videos(delta(2, 3, 23), &[]));
    assert_eq!(pictures.capture_videos().get(2).unwrap().pixels[0], 23);
    assert_eq!(captured.get(2).unwrap().pixels[0], 21);
}

#[test]
fn a_mask_without_video_is_kept_while_frames_change_and_one_with_video_is_remade() {
    let mut pictures = Pictures::default();
    let list = DisplayList::default();
    let rect = Rect::new(0., 0., 4., 4.);
    let mask = MaskPlan {
        bounds: rect,
        layers: Vec::new(),
        clip_shape: None,
    };
    let fill = vec![Command {
        clip: None,
        shape: crate::plan::Shape::Fill {
            bounds: rect,
            radii: [0.; 4],
            paint: crate::plan::Paint::Solid([1., 0., 0., 1.]),
        },
    }];
    let video = vec![Command {
        clip: None,
        shape: crate::plan::Shape::Video {
            bounds: rect,
            visible: rect,
            radii: [0.; 4],
            node: 7,
            alpha: 1.,
        },
    }];
    let frames = |seq: u64| {
        let frame = Arc::new(VideoFrame {
            seq,
            width: 2,
            height: 2,
            pixels: Arc::new([0u8, 0, 0, 255].repeat(4)),
        });
        Arc::new(VideoFrameTable::new([(7, frame)].into()))
    };

    pictures.set_videos(frames(1));
    let _ = pictures.masked(&list, (&mask, &fill), 1., None);
    let _ = pictures.masked(&list, (&mask, &video), 1., None);
    assert_eq!(pictures.by_mask.len(), 2);

    // The next frame: the group without video keeps its bake, the video's is made again.
    pictures.set_videos(frames(2));
    let _ = pictures.masked(&list, (&mask, &fill), 1., None);
    assert_eq!(
        pictures.by_mask.len(),
        2,
        "no new bake for the group without video"
    );
    let _ = pictures.masked(&list, (&mask, &video), 1., None);
    assert_eq!(
        pictures.by_mask.len(),
        3,
        "the video's group shows the new frame"
    );
}

#[test]
fn effect_cache_survives_revision_table_and_scroll_translation() {
    let mut pictures = Pictures::default();
    let mut list = DisplayList {
        revision: 1,
        ..DisplayList::default()
    };
    let viewport = Rect::new(0., 0., 400., 400.);
    let make_fill = |x: f32, y: f32| {
        vec![Command {
            clip: None,
            shape: Shape::Fill {
                bounds: Rect::new(x, y, 40., 20.),
                radii: [0.; 4],
                paint: Paint::Solid([0.4, 0.2, 0.8, 1.]),
            },
        }]
    };
    let filters = [FilterOp::Blur(4.)];

    // First bake at (60.3, 180.3) under revision 1.
    let first = pictures
        .filtered(
            &list,
            (
                Rect::new(60.3, 180.3, 40., 20.),
                &filters,
                &make_fill(60.3, 180.3),
            ),
            viewport,
            1.,
            None,
        )
        .expect("first filtered bake");
    assert_eq!(pictures.by_mask.len(), 1);

    // Unrelated canvas animation bumps `list.revision` and swaps `ImageTable`, and the user
    // scrolls down by 100px: the static glow must hit the cache and shift its device origin.
    list.revision = 99;
    pictures.set_table(table_of(7));
    let scrolled = pictures
        .filtered(
            &list,
            (
                Rect::new(60.3, 80.3, 40., 20.),
                &filters,
                &make_fill(60.3, 80.3),
            ),
            viewport,
            1.,
            None,
        )
        .expect("cached scrolled bake");
    assert_eq!(pictures.by_mask.len(), 1);
    assert!(Arc::ptr_eq(&first.image, &scrolled.image));
    assert_eq!(scrolled.x, first.x);
    assert_eq!(scrolled.y, first.y - 100);
}

#[test]
fn effect_cache_invalidates_when_content_or_referenced_image_changes() {
    let mut pictures = Pictures::default();
    let list = DisplayList::default();
    let viewport = Rect::new(0., 0., 200., 200.);
    let bounds = Rect::new(10., 10., 20., 20.);
    let fill = |color: Rgba| {
        vec![Command {
            clip: None,
            shape: Shape::Fill {
                bounds,
                radii: [0.; 4],
                paint: Paint::Solid(color),
            },
        }]
    };
    let a = pictures
        .rounded_clipped(
            &list,
            (bounds, [6.; 4], &fill([1., 0., 0., 1.])),
            viewport,
            1.,
            None,
        )
        .expect("red rounded clip");
    let b = pictures
        .rounded_clipped(
            &list,
            (bounds, [6.; 4], &fill([0., 1., 0., 1.])),
            viewport,
            1.,
            None,
        )
        .expect("green rounded clip");
    assert!(!Arc::ptr_eq(&a.image, &b.image));

    // Referenced image replacement in `ImageTable` must also miss and re-bake.
    pictures.set_table(table_of(10));
    let pic = vec![Command {
        clip: None,
        shape: Shape::Picture {
            bounds,
            visible: bounds,
            radii: [0.; 4],
            image: ImageKey(3),
            frame: 0,
            alpha: 1.,
        },
    }];
    let p1 = pictures
        .rounded_clipped(&list, (bounds, [6.; 4], &pic), viewport, 1., None)
        .expect("image v1");
    pictures.set_table(table_of(20));
    let p2 = pictures
        .rounded_clipped(&list, (bounds, [6.; 4], &pic), viewport, 1., None)
        .expect("image v2");
    assert!(!Arc::ptr_eq(&p1.image, &p2.image));
}

#[test]
fn repeating_a_bake_within_one_frame_does_not_extend_its_lifetime() {
    let mut pictures = Pictures::default();
    let list = DisplayList::default();
    let viewport = Rect::new(0., 0., 200., 200.);
    let bounds = Rect::new(10., 10., 20., 20.);
    let fill = vec![Command {
        clip: None,
        shape: Shape::Fill {
            bounds,
            radii: [0.; 4],
            paint: Paint::Solid([0.2, 0.5, 0.9, 1.]),
        },
    }];
    let first = pictures
        .rounded_clipped(&list, (bounds, [4.; 4], &fill), viewport, 1., None)
        .expect("bake");
    let repeated = pictures
        .rounded_clipped(&list, (bounds, [4.; 4], &fill), viewport, 1., None)
        .expect("repeat within the same frame");
    assert!(Arc::ptr_eq(&first.image, &repeated.image));
    assert_eq!(pictures.by_mask.len(), 1);
    // Drawn on frame 0; kept through `MASK_IDLE_FRAMES` idle frames, then retired on the next.
    for _ in 0..=MASK_IDLE_FRAMES {
        pictures.end_frame();
    }
    assert_eq!(pictures.by_mask.len(), 1);
    pictures.end_frame();
    assert!(pictures.by_mask.is_empty());
    assert_eq!(pictures.take_retired().len(), 1);
}

#[test]
fn a_reused_rounded_bake_survives_scroll_reversal() {
    let mut pictures = Pictures::default();
    let list = DisplayList::default();
    let viewport = Rect::new(0., 0., 1016., 772.);
    let draw = |pictures: &mut Pictures, top| {
        let bounds = Rect::new(51., top, 445., 568.);
        let commands = [Command {
            clip: None,
            shape: Shape::Fill {
                bounds,
                radii: [0.; 4],
                paint: Paint::Solid([0.2, 0.5, 0.9, 1.]),
            },
        }];
        pictures
            .rounded_clipped(&list, (bounds, [8.; 4], &commands), viewport, 1., None)
            .expect("card bake")
    };

    let start = Instant::now();
    let frame = Duration::from_micros(16_667);
    let first = draw(&mut pictures, 544.);
    pictures.trim_masks(start);
    let warmed = draw(&mut pictures, 534.);
    assert!(Arc::ptr_eq(&first.image, &warmed.image));
    pictures.trim_masks(start + frame);

    for index in 2..=57 {
        pictures.trim_masks(start + frame * index);
    }
    let returned = draw(&mut pictures, 497.);
    assert!(Arc::ptr_eq(&first.image, &returned.image));
    assert_eq!(returned.y, first.y - 47);
    let returned_at = start + frame * 58;
    pictures.trim_masks(returned_at);
    pictures.trim_masks(returned_at + REUSED_MASK_MAX_IDLE);
    assert!(pictures.by_mask.is_empty());
    assert_eq!(pictures.take_retired().len(), 1);
}

#[test]
fn reused_bakes_still_obey_the_idle_byte_budget() {
    let mut pictures = Pictures::default();
    let list = DisplayList::default();
    let bounds = Rect::new(10., 10., 900., 450.);
    let viewport = Rect::new(0., 0., 1016., 772.);
    let start = Instant::now();
    let frame = Duration::from_micros(16_667);

    for index in 0..2 {
        for red in [0.25, 0.5, 0.75] {
            let commands = [Command {
                clip: None,
                shape: Shape::Fill {
                    bounds,
                    radii: [0.; 4],
                    paint: Paint::Solid([red, 0.5, 0.9, 1.]),
                },
            }];
            pictures
                .rounded_clipped(&list, (bounds, [8.; 4], &commands), viewport, 1., None)
                .expect("card bake");
        }
        pictures.trim_masks(start + frame * index);
    }
    assert_eq!(pictures.by_mask.len(), 3);
    assert!(pictures.by_mask.values().all(|entry| entry.reused));
    pictures.trim_masks(start + frame * 2);
    assert_eq!(pictures.by_mask.len(), 2);
    assert_eq!(pictures.take_retired().len(), 1);
}

#[test]
fn effect_cache_survives_fractional_smooth_scroll() {
    let mut pictures = Pictures::default();
    let list = DisplayList::default();
    let viewport = Rect::new(0., 0., 400., 400.);
    let make = |y: f32| {
        let bounds = Rect::new(40., y, 80., 50.);
        let fill = vec![Command {
            clip: None,
            shape: Shape::Fill {
                bounds,
                radii: [0.; 4],
                paint: Paint::Solid([0.1, 0.6, 0.9, 1.]),
            },
        }];
        (bounds, fill)
    };
    let (b1, f1) = make(200.0);
    let first = pictures
        .rounded_clipped(&list, (b1, [8.; 4], &f1), viewport, 1., None)
        .expect("first rounded bake");
    let (b2, f2) = make(157.37);
    let scrolled = pictures
        .rounded_clipped(&list, (b2, [8.; 4], &f2), viewport, 1., None)
        .expect("fractional scrolled bake");
    assert_eq!(pictures.by_mask.len(), 1);
    assert!(Arc::ptr_eq(&first.image, &scrolled.image));
    assert_eq!(scrolled.x, first.x);
    assert_eq!(scrolled.y, first.y - 43);
}

#[test]
fn transformed_effect_cache_survives_scroll_translation() {
    let mut pictures = Pictures::default();
    let list = DisplayList::default();
    let viewport = Rect::new(0., 0., 500., 500.);
    // 1.1x scale around the box center `(100, y + 25)`.
    let make = |y: f32| {
        let bounds = Rect::new(60., y, 80., 50.);
        let (cx, cy) = (bounds.x + 40., bounds.y + 25.);
        let s = 1.1_f32;
        let matrix = [s, 0., 0., s, cx * (1. - s), cy * (1. - s)];
        let group = vec![Command {
            clip: None,
            shape: Shape::Fill {
                bounds,
                radii: [4.; 4],
                paint: Paint::Solid([0.9, 0.3, 0.2, 1.]),
            },
        }];
        (matrix, group)
    };
    let (m1, g1) = make(220.0);
    let first = pictures
        .transformed(&list, (m1, &g1), viewport, 1., None)
        .expect("first transformed bake");
    let (m2, g2) = make(135.4);
    let scrolled = pictures
        .transformed(&list, (m2, &g2), viewport, 1., None)
        .expect("scrolled transformed bake");
    assert_eq!(pictures.by_mask.len(), 1);
    assert!(Arc::ptr_eq(&first.image, &scrolled.image));
    assert_eq!(scrolled.x, first.x);
    assert_eq!(scrolled.y, first.y - 85);
}

#[test]
fn animated_page_image_uploads_only_current_frame_and_retires_previous_on_advance() {
    let mut pictures = Pictures::default();
    let frame = |b: u8| {
        (
            Arc::from(vec![b, 0, 0, 255]),
            std::time::Duration::from_millis(100),
        )
    };
    let frames = ImageFrames {
        width: 1,
        height: 1,
        frames: vec![frame(10), frame(20), frame(30)],
        loops: 0,
    };
    pictures.set_table(Arc::new(ImageTable::new(
        [(ImageKey(99), Arc::new(frames))].into(),
    )));

    let f0 = pictures.image(ImageKey(99), 0, 1.).expect("frame 0");
    assert_eq!(
        f0.frame_count(),
        1,
        "must upload only a single active frame"
    );
    assert_eq!(&bytes(&f0)[..4], &[10, 0, 0, 255]);
    assert!(pictures.take_retired().is_empty());

    // Asking for the same frame reuses the cached GPU image.
    let f0_again = pictures.image(ImageKey(99), 0, 1.).expect("frame 0 cached");
    assert!(Arc::ptr_eq(&f0, &f0_again));
    assert!(pictures.take_retired().is_empty());

    // Advancing to frame 1 retires frame 0 immediately and uploads only frame 1.
    let f1 = pictures.image(ImageKey(99), 1, 1.).expect("frame 1");
    assert_eq!(f1.frame_count(), 1);
    assert!(!Arc::ptr_eq(&f0, &f1));
    assert_eq!(&bytes(&f1)[..4], &[20, 0, 0, 255]);
    assert_eq!(pictures.take_retired().len(), 1);

    // Out-of-bounds frame indices clamp to the last frame cleanly.
    let f2 = pictures
        .image(ImageKey(99), 99, 1.)
        .expect("clamped last frame");
    assert_eq!(f2.frame_count(), 1);
    assert_eq!(&bytes(&f2)[..4], &[30, 0, 0, 255]);
    assert_eq!(pictures.take_retired().len(), 1);
}

#[test]
fn modest_offscreen_bakes_stay_cached_while_scrolling_across_viewport_edges() {
    let mut pictures = Pictures::default();
    let list = DisplayList::default();
    let viewport = Rect::new(0., 0., 800., 600.);
    let make_card = |y: f32| {
        let bounds = Rect::new(40., y, 141., 80.);
        let group = vec![Command {
            clip: None,
            shape: Shape::Fill {
                bounds,
                radii: [0.; 4],
                paint: Paint::Solid([0.3, 0.5, 0.7, 1.]),
            },
        }];
        (bounds, group)
    };

    // Fully inside viewport -> partially clipped past top edge -> even further past top edge:
    // all three frames must reuse the exact same cached RenderImage with zero rebakes.
    let (b0, g0) = make_card(20.);
    let inside = pictures
        .rounded_clipped(&list, (b0, [6.; 4], &g0), viewport, 1., None)
        .expect("inside");
    let (b1, g1) = make_card(-15.);
    let edge1 = pictures
        .rounded_clipped(&list, (b1, [6.; 4], &g1), viewport, 1., None)
        .expect("edge1");
    let (b2, g2) = make_card(-45.);
    let edge2 = pictures
        .rounded_clipped(&list, (b2, [6.; 4], &g2), viewport, 1., None)
        .expect("edge2");
    assert_eq!(pictures.by_mask.len(), 1);
    assert!(Arc::ptr_eq(&inside.image, &edge1.image));
    assert!(Arc::ptr_eq(&inside.image, &edge2.image));
    assert_eq!(edge1.y, inside.y - 35);
    assert_eq!(edge2.y, inside.y - 65);

    // Same invariance for rounded shadow_cutout scrolling across viewport edge.
    let s0 = pictures
        .shadow_cutout(
            &list,
            crate::effects_bake::ShadowSpec {
                bounds: Rect::new(20., 10., 400., 200.),
                radii: [8.; 4],
                offset: [0., 4.],
                blur: 8.,
                spread: 0.,
                color: [0., 0., 0., 0.2],
            },
            viewport,
            1.,
        )
        .expect("shadow inside");
    let s1 = pictures
        .shadow_cutout(
            &list,
            crate::effects_bake::ShadowSpec {
                bounds: Rect::new(20., -50., 400., 200.),
                radii: [8.; 4],
                offset: [0., 4.],
                blur: 8.,
                spread: 0.,
                color: [0., 0., 0., 0.2],
            },
            viewport,
            1.,
        )
        .expect("shadow edge");
    assert!(Arc::ptr_eq(&s0.image, &s1.image));
    assert_eq!(s1.y, s0.y - 60);
}

#[test]
fn offscreen_shadows_do_not_displace_visible_effects() {
    let mut pictures = Pictures::default();
    let list = DisplayList::default();
    let viewport = Rect::new(0., 0., 120., 120.);
    let shadow = |top| ShadowSpec {
        bounds: Rect::new(10., top, 90., 50.),
        radii: [8.; 4],
        offset: [0., -6.],
        blur: 8.,
        spread: 1.,
        color: [0., 0., 0., 1.],
    };
    assert!(
        pictures
            .shadow_cutout(&list, shadow(240.), viewport, 1.)
            .is_none()
    );
    assert!(pictures.by_mask.is_empty());
    let edge = pictures
        .shadow_cutout(&list, shadow(124.), viewport, 1.)
        .expect("the shadow reaches the viewport before the box does");
    let index = ((119 - edge.y) * edge.image.size(0).width.0 + 40 - edge.x) as usize;
    assert!(edge.image.as_bytes(0).unwrap()[index * 4 + 3] > 0);
    pictures.end_frame();
    for _ in 0..=MASK_IDLE_FRAMES {
        pictures.shadow_cutout(&list, shadow(240.), viewport, 1.);
        pictures.end_frame();
    }
    assert!(pictures.by_mask.is_empty());
}

#[test]
fn video_picture_reuses_buffer_zero_copy_when_unique_and_clones_when_shared() {
    let raw_pixels = vec![
        10u8, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 1, 2, 3, 255,
    ];
    let orig_ptr = raw_pixels.as_ptr();
    let unique = Arc::new(VideoFrame {
        seq: 1,
        width: 2,
        height: 2,
        pixels: Arc::new(raw_pixels),
    });
    let img = video_picture(unique).expect("unique video frame");
    assert_eq!(
        img.as_bytes(0).expect("rendered bytes").as_ptr(),
        orig_ptr,
        "uniquely owned video frame must transfer its pixel Vec without reallocating"
    );

    let shared = Arc::new(VideoFrame {
        seq: 2,
        width: 1,
        height: 1,
        pixels: Arc::new(vec![11, 22, 33, 255]),
    });
    let keep_alive = Arc::clone(&shared);
    let shared_img = video_picture(shared).expect("shared video frame");
    assert_eq!(
        shared_img.as_bytes(0).expect("shared bytes"),
        &[11, 22, 33, 255]
    );
    assert_eq!(keep_alive.pixels.as_slice(), &[11, 22, 33, 255]);
}

#[test]
fn fade_alpha_lut_is_bit_exact_across_all_alpha_values() {
    let mut pixels = Vec::with_capacity(256 * 4);
    for a in 0u8..=255 {
        pixels.extend_from_slice(&[10, 20, 30, a]);
    }
    let img = image::RgbaImage::from_raw(256, 1, pixels).expect("rgba");
    let plain = RenderImage::new(vec![image::Frame::new(img)]);
    for opacity in [0.0_f32, 0.25, 0.333, 0.5, 0.75, 0.99] {
        let faded = fade(&plain, opacity).expect("faded");
        let out = faded.as_bytes(0).expect("bytes");
        for a in 0u8..=255 {
            let px = &out[usize::from(a) * 4..usize::from(a) * 4 + 4];
            assert_eq!(&px[..3], &[10, 20, 30]);
            assert_eq!(px[3], (f32::from(a) * opacity).round() as u8);
        }
    }
}

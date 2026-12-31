use super::*;
use verve_layout::DisplayList;
use verve_webview::screenshot::render_with;

fn assert_pixels(tiles: &Tiles, images: &ImageTable, expected: &[u8]) {
    let mut items = Vec::new();
    tiles.append(&mut items, None);
    let list = DisplayList {
        items: items.into(),
        ..Default::default()
    };
    let drawn = render_with(&list, images, (SIDE, SIDE), None, &|_| None).unwrap();
    assert!(drawn.data() == expected);
}

// 用同一份 RGBA 更新参考整图及传输报文，检查宿主还原后的通道和每一行。
fn update(
    tiles: &mut Tiles,
    stamps: &mut Fingerprints,
    expected: &mut [u8],
    region: Region,
) -> bool {
    let grid = tiles.grid.unwrap();
    let (x, y) = region.origin;
    let (w, h) = region.size;
    let mut data = Vec::new();
    for row in y as u32..y as u32 + h {
        let start = ((row * grid.width + x as u32) * 4) as usize;
        let bytes = &mut expected[start..start + w as usize * 4];
        // 顶部一行是未改变的抗锯齿边缘。
        if row != 63 {
            for px in bytes.as_chunks_mut::<4>().0 {
                px[0] ^= 0x3f;
                px[2] ^= 0xe1;
            }
        }
        data.extend_from_slice(bytes);
    }
    let patches = stamps.diff_region(grid, &data, false, region);
    assert!(!patches.is_empty());
    tiles.apply(grid, false, patches).unwrap()
}

#[test]
fn bgra_bands_preserve_pixels_and_share_unchanged_rows() {
    let grid = Grid::new((256., 256.), 1.).unwrap();
    for initial in 0..3 {
        let mut data = [23, 74, 196, 255].repeat((SIDE * SIDE) as usize);
        match initial {
            0 => {}
            1 => data[(172 * SIDE as usize + 83) * 4] = 255,
            _ => {
                data[0] = 0;
                data[(SIDE as usize - 1) * 4] = 1;
            }
        }
        let mut tiles = Tiles::default();
        let mut stamps = Fingerprints::default();
        tiles
            .apply(grid, true, stamps.diff(grid, &data, true))
            .unwrap();
        assert!(matches!(
            (&tiles.cells[0], initial),
            (Cell::Solid(_), 0) | (Cell::Image(Some(_), _), 1) | (Cell::Image(None, _), 2)
        ));
        let bar = |x| Region {
            origin: (x, 63),
            size: (6, 34),
        };
        assert!(update(&mut tiles, &mut stamps, &mut data, bar(88)));
        assert_eq!(tiles.images.len(), BANDS);
        assert_pixels(&tiles, &tiles.images, &data);
        let before = tiles.images.clone();
        let old_pixels = data.clone();
        assert!(!update(&mut tiles, &mut stamps, &mut data, bar(92)));
        for row in 0..BANDS {
            let key = canvas_key(band_slot(0, row), 0);
            assert_eq!(
                std::ptr::eq(
                    before.bgra_tile::<WindowTile>(key).unwrap(),
                    tiles.images.bgra_tile::<WindowTile>(key).unwrap(),
                ),
                row != 1
            );
        }
        assert_pixels(&tiles, &before, &old_pixels);
        assert_pixels(&tiles, &tiles.images, &data);

        let cross = Region {
            origin: (253, 126),
            size: (3, 5),
        };
        assert!(!update(&mut tiles, &mut stamps, &mut data, cross));
        assert_pixels(&tiles, &tiles.images, &data);
        let large = Region {
            origin: (0, 48),
            size: (200, 145),
        };
        assert!(update(&mut tiles, &mut stamps, &mut data, large));
        assert_eq!(tiles.images.len(), 1);
        assert_pixels(&tiles, &tiles.images, &data);
        assert!(update(&mut tiles, &mut stamps, &mut data, bar(99)));
        data.fill(255);
        assert!(
            tiles
                .apply(grid, true, stamps.diff(grid, &data, true))
                .unwrap()
        );
        assert!(tiles.images.is_empty());
        assert_pixels(&tiles, &tiles.images, &data);
    }
}

#[test]
fn bgra_bands_skip_scaled_and_rune_surfaces() {
    for (scale, rgba) in [(1.0, true), (1.25, false), (2.0, false)] {
        let grid = Grid::new((256. / scale, 256. / scale), scale).unwrap();
        let mut tiles = Tiles {
            rgba,
            ..Default::default()
        };
        let mut stamps = Fingerprints {
            rgba,
            ..Default::default()
        };
        let mut data = vec![255; (SIDE * SIDE * 4) as usize];
        tiles
            .apply(grid, true, stamps.diff(grid, &data, true))
            .unwrap();
        let region = Region {
            origin: (12, 25),
            size: (2, 2),
        };
        assert!(update(&mut tiles, &mut stamps, &mut data, region));
        assert_eq!(tiles.images.len(), 1);
        assert!(matches!(tiles.cells[0], Cell::Image(None, _)));
    }
    assert!(!Grid::new((4096., 4096.), 2.).unwrap().unit_scale);
}

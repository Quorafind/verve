use super::*;

#[test]
fn fallback_metadata_only_needed_for_first_usable_run_per_font() {
    let mut recorded = HashSet::new();
    let mut run = gpui::ShapedRun {
        font_id: FontId(7),
        glyphs: (0..7)
            .map(|index| gpui::ShapedGlyph {
                id: gpui::GlyphId(10 + index as u32),
                position: gpui::Point::default(),
                index,
                is_emoji: false,
            })
            .collect(),
    };
    assert!(first_fallback_samples(&mut recorded, "       ", &run).is_none());
    assert!(recorded.is_empty());
    let expected = vec![('a', 11), ('b', 13), ('c', 14), ('d', 15)];
    assert_eq!(
        first_fallback_samples(&mut recorded, " aabcde", &run),
        Some(expected)
    );
    assert!(first_fallback_samples(&mut recorded, "xyz", &run).is_none());
    run.font_id = FontId(8);
    assert_eq!(
        first_fallback_samples(&mut recorded, "x", &run),
        Some(vec![('x', 10)])
    );
}

#[cfg(windows)]
#[test]
fn emoji_only_fallback_skips_localization_tables() {
    let system = Arc::new(TextSystem::new(gpui_platform::current_text_system()));
    let measurer = GpuiMeasurer::new(system);
    let request = FontRequest {
        lang: *b"ENG ",
        ..FontRequest::default()
    };
    let key = measurer.resolve(&["Arial".to_owned()], request);
    let run = measurer.shape("A🧙‍♀️B", key, 20.);
    // 不同 Windows 字体版本会把组合表情拆成不同的字形。仅出现过
    // 非表情字形的字体需要查本地化表，包括同时包含文字和表情的字体。
    let text_fonts: HashSet<_> = run
        .glyphs
        .iter()
        .filter(|glyph| !glyph.is_emoji)
        .map(|glyph| GpuiMeasurer::font_id(glyph.font))
        .collect();
    assert!(!text_fonts.is_empty());
    let inner = measurer.lock();
    let queried: HashSet<_> = inner.halt_by_id.keys().copied().collect();
    assert_eq!(queried, text_fonts);
}

#[test]
fn alloc_font_key_separates_fallback_variants_while_preserving_font_id() {
    let mut variants = HashMap::new();
    let primary = FontId(42);
    let first = alloc_font_key(&mut variants, primary);
    let second = alloc_font_key(&mut variants, primary);
    assert_eq!(first, FontKey(42));
    assert_ne!(first, second);
    assert_eq!(GpuiMeasurer::font_id(first), primary);
    assert_eq!(GpuiMeasurer::font_id(second), primary);
}

#[test]
fn resolve_lookup_matches_owned_key_without_cloning() {
    let mut map = HashMap::new();
    let families = vec!["Segoe UI".to_owned(), "Microsoft YaHei UI".to_owned()];
    map.insert(
        ResolveKey {
            families: families.clone(),
            request: FontRequest::default().bits(),
        },
        FontKey(7),
    );
    let probe = ResolveLookup {
        families: &families,
        request: FontRequest::default().bits(),
    };
    assert_eq!(map.get(&probe as &dyn ResolveKeyRef), Some(&FontKey(7)));
    let miss = ResolveLookup {
        families: &families,
        request: FontRequest::weight(700.).bits(),
    };
    assert_eq!(map.get(&miss as &dyn ResolveKeyRef), None);
    let ja_req = FontRequest {
        lang: *b"JAN ",
        ..FontRequest::default()
    };
    let ja_miss = ResolveLookup {
        families: &families,
        request: ja_req.bits(),
    };
    assert_eq!(map.get(&ja_miss as &dyn ResolveKeyRef), None);
    let ja_feats = lang_features(*b"JAN ");
    assert!(
        ja_feats
            .tag_value_list()
            .iter()
            .any(|(t, v)| *t == FontFeatureTag::new(*b"locl").expect("locl") && *v == 1)
    );
    assert!(
        ja_feats
            .tag_value_list()
            .iter()
            .any(|(t, v)| *t == FontFeatureTag::new(*b"jp04").expect("jp04") && *v == 1)
    );
    let zhs_feats = lang_features(*b"ZHS ");
    assert!(
        zhs_feats
            .tag_value_list()
            .iter()
            .any(|(t, v)| *t == FontFeatureTag::new(*b"smpl").expect("smpl") && *v == 1)
    );
    assert!(lang_features([0; 4]).tag_value_list().is_empty());
}

#[test]
fn needs_fallback_detects_foreign_font_and_notdef_only() {
    let primary = FontId(3);
    let make = |runs: Vec<gpui::ShapedRun>| gpui::LineLayout {
        runs,
        ..Default::default()
    };
    let ok = make(vec![gpui::ShapedRun {
        font_id: primary,
        glyphs: [gpui::ShapedGlyph {
            id: gpui::GlyphId(10),
            position: gpui::Point::default(),
            index: 0,
            is_emoji: false,
        }]
        .into_iter()
        .collect(),
    }]);
    assert!(!needs_fallback(&ok, primary));
    assert!(!needs_fallback(&make(vec![]), primary));

    let foreign = make(vec![gpui::ShapedRun {
        font_id: FontId(9),
        glyphs: [gpui::ShapedGlyph {
            id: gpui::GlyphId(10),
            position: gpui::Point::default(),
            index: 0,
            is_emoji: false,
        }]
        .into_iter()
        .collect(),
    }]);
    assert!(needs_fallback(&foreign, primary));

    let notdef = make(vec![gpui::ShapedRun {
        font_id: primary,
        glyphs: [gpui::ShapedGlyph {
            id: gpui::GlyphId(0),
            position: gpui::Point::default(),
            index: 0,
            is_emoji: false,
        }]
        .into_iter()
        .collect(),
    }]);
    assert!(needs_fallback(&notdef, primary));
}

/// Builds a minimal valid TrueType font covering ASCII `0x20..=0x7E` (including `'m'` for
/// CoreText and PostScript/Windows family names) accepted by DirectWrite, CoreText, and
/// CosmicText/fontdb across all platforms.
#[allow(clippy::too_many_lines)]
fn minimal_ttf(family: &str, advance: u16) -> Vec<u8> {
    let num_glyphs: u16 = 96; // 0 = .notdef, 1..=95 = ASCII 0x20..=0x7E
    let mut head = vec![0u8; 54];
    head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
    head[18..20].copy_from_slice(&1000u16.to_be_bytes());
    head[40..42].copy_from_slice(&(advance as i16).to_be_bytes());
    head[42..44].copy_from_slice(&700i16.to_be_bytes());
    head[46..48].copy_from_slice(&8u16.to_be_bytes());
    head[48..50].copy_from_slice(&2i16.to_be_bytes());

    let mut hhea = vec![0u8; 36];
    hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hhea[4..6].copy_from_slice(&800i16.to_be_bytes());
    hhea[6..8].copy_from_slice(&(-200i16).to_be_bytes());
    hhea[10..12].copy_from_slice(&advance.to_be_bytes());
    hhea[18..20].copy_from_slice(&(advance as i16).to_be_bytes());
    hhea[20..22].copy_from_slice(&1i16.to_be_bytes());
    hhea[34..36].copy_from_slice(&1u16.to_be_bytes());

    let mut maxp = vec![0u8; 32];
    maxp[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    maxp[4..6].copy_from_slice(&num_glyphs.to_be_bytes());
    maxp[6..8].copy_from_slice(&4u16.to_be_bytes());
    maxp[8..10].copy_from_slice(&1u16.to_be_bytes());

    let mut os2 = vec![0u8; 78];
    os2[0..2].copy_from_slice(&1u16.to_be_bytes());
    os2[2..4].copy_from_slice(&(advance as i16).to_be_bytes());
    os2[4..6].copy_from_slice(&400u16.to_be_bytes());
    os2[6..8].copy_from_slice(&5u16.to_be_bytes());
    os2[62..64].copy_from_slice(&0x0040u16.to_be_bytes());
    os2[64..66].copy_from_slice(&0x0020u16.to_be_bytes());
    os2[66..68].copy_from_slice(&0x007Eu16.to_be_bytes());
    os2[68..70].copy_from_slice(&800i16.to_be_bytes());
    os2[70..72].copy_from_slice(&(-200i16).to_be_bytes());
    os2[74..76].copy_from_slice(&800u16.to_be_bytes());
    os2[76..78].copy_from_slice(&200u16.to_be_bytes());

    let mut hmtx = Vec::with_capacity(4 + (num_glyphs as usize - 1) * 2);
    hmtx.extend_from_slice(&advance.to_be_bytes());
    hmtx.extend_from_slice(&0i16.to_be_bytes());
    for _ in 1..num_glyphs {
        hmtx.extend_from_slice(&0i16.to_be_bytes());
    }

    let mut glyf = Vec::new();
    glyf.extend_from_slice(&1i16.to_be_bytes());
    glyf.extend_from_slice(&0i16.to_be_bytes());
    glyf.extend_from_slice(&0i16.to_be_bytes());
    glyf.extend_from_slice(&(advance as i16).to_be_bytes());
    glyf.extend_from_slice(&700i16.to_be_bytes());
    glyf.extend_from_slice(&3u16.to_be_bytes());
    glyf.extend_from_slice(&0u16.to_be_bytes());
    glyf.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
    for dx in [0i16, advance as i16, 0i16, -(advance as i16)] {
        glyf.extend_from_slice(&dx.to_be_bytes());
    }
    for dy in [0i16, 0i16, 700i16, 0i16] {
        glyf.extend_from_slice(&dy.to_be_bytes());
    }
    while glyf.len() % 4 != 0 {
        glyf.push(0);
    }

    let mut loca = Vec::with_capacity((num_glyphs as usize + 1) * 2);
    let glyph_end_half = (glyf.len() / 2) as u16;
    loca.extend_from_slice(&0u16.to_be_bytes());
    for _ in 0..num_glyphs {
        loca.extend_from_slice(&glyph_end_half.to_be_bytes());
    }

    let mut sub = Vec::new();
    sub.extend_from_slice(&4u16.to_be_bytes());
    sub.extend_from_slice(&32u16.to_be_bytes());
    sub.extend_from_slice(&0u16.to_be_bytes());
    sub.extend_from_slice(&4u16.to_be_bytes());
    sub.extend_from_slice(&4u16.to_be_bytes());
    sub.extend_from_slice(&1u16.to_be_bytes());
    sub.extend_from_slice(&0u16.to_be_bytes());
    sub.extend_from_slice(&0x007Eu16.to_be_bytes());
    sub.extend_from_slice(&0xFFFFu16.to_be_bytes());
    sub.extend_from_slice(&0u16.to_be_bytes());
    sub.extend_from_slice(&0x0020u16.to_be_bytes());
    sub.extend_from_slice(&0xFFFFu16.to_be_bytes());
    sub.extend_from_slice(&(-31i16).to_be_bytes());
    sub.extend_from_slice(&1i16.to_be_bytes());
    sub.extend_from_slice(&0u16.to_be_bytes());
    sub.extend_from_slice(&0u16.to_be_bytes());
    let mut cmap = Vec::new();
    cmap.extend_from_slice(&0u16.to_be_bytes());
    cmap.extend_from_slice(&1u16.to_be_bytes());
    cmap.extend_from_slice(&3u16.to_be_bytes());
    cmap.extend_from_slice(&1u16.to_be_bytes());
    cmap.extend_from_slice(&12u32.to_be_bytes());
    cmap.extend_from_slice(&sub);

    let ps_name: String = family
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    let records = [
        (1u16, family),
        (2, "Regular"),
        (4, family),
        (6, ps_name.as_str()),
        (16, family),
    ];
    let mut name_entries = Vec::new();
    let mut name_strings = Vec::new();
    for (id, text) in records {
        let mac = text.as_bytes();
        for v in [1u16, 0, 0, id, mac.len() as u16, name_strings.len() as u16] {
            name_entries.extend_from_slice(&v.to_be_bytes());
        }
        name_strings.extend_from_slice(mac);
        let win: Vec<u8> = text.encode_utf16().flat_map(u16::to_be_bytes).collect();
        for v in [
            3u16,
            1,
            0x0409,
            id,
            win.len() as u16,
            name_strings.len() as u16,
        ] {
            name_entries.extend_from_slice(&v.to_be_bytes());
        }
        name_strings.extend_from_slice(&win);
    }
    let mut name = Vec::new();
    let count = (records.len() * 2) as u16;
    name.extend_from_slice(&0u16.to_be_bytes());
    name.extend_from_slice(&count.to_be_bytes());
    name.extend_from_slice(&(6 + name_entries.len() as u16).to_be_bytes());
    name.extend_from_slice(&name_entries);
    name.extend_from_slice(&name_strings);

    let mut post = vec![0u8; 32];
    post[0..4].copy_from_slice(&0x0003_0000u32.to_be_bytes());

    verve_dom::woff::write_sfnt(
        0x0001_0000,
        vec![
            (*b"OS/2", os2),
            (*b"cmap", cmap),
            (*b"glyf", glyf),
            (*b"head", head),
            (*b"hhea", hhea),
            (*b"hmtx", hmtx),
            (*b"loca", loca),
            (*b"maxp", maxp),
            (*b"name", name),
            (*b"post", post),
        ],
    )
    .expect("valid sfnt")
}

fn added_font_count(measurer: &GpuiMeasurer) -> u64 {
    measurer
        .memory()
        .into_iter()
        .find_map(|(k, v)| (k == "added_fonts").then_some(v))
        .unwrap_or(0)
}

#[test]
fn scoped_page_fonts_are_refcounted_isolated_and_unloaded_on_drop() {
    let system = Arc::new(TextSystem::new(gpui_platform::current_text_system()));
    let root = Arc::new(GpuiMeasurer::new(Arc::clone(&system)));
    let wide_bytes: Arc<[u8]> = minimal_ttf("VerveTestWide", 900).into();
    let narrow_bytes: Arc<[u8]> = minimal_ttf("VerveTestNarrow", 450).into();
    let face = FaceDescriptors::default();
    let family = ["PageBrand".to_owned()];
    let req = FontRequest::default();

    assert_eq!(added_font_count(&root), 0);

    let page1 = Arc::clone(&root).for_page();
    let page2 = Arc::clone(&root).for_page();
    let page3 = Arc::clone(&root).for_page();

    assert!(page1.add_face("PageBrand", &face, Arc::clone(&wide_bytes)));
    assert_eq!(added_font_count(&root), 1);

    // Registering the same bytes twice in the same page does not double-increment refcount.
    assert!(page1.add_face("PageBrand", &face, Arc::clone(&wide_bytes)));
    assert_eq!(added_font_count(&root), 1);

    // Page 2 shares the same font bytes (refcount = 2); Page 3 does not see PageBrand.
    assert!(page2.add_face("PageBrand", &face, Arc::clone(&wide_bytes)));
    assert_eq!(added_font_count(&root), 1);
    let key1 = page1.resolve(&family, req);
    let key3_brand = page3.resolve(&family, req);
    let key3_missing = page3.resolve(&["UnregisteredFamily".to_owned()], req);
    assert_eq!(key3_brand, key3_missing);
    assert_ne!(key1, key3_missing);

    let run1 = page1.shape("mm", key1, 20.);
    assert!((run1.width - 36.).abs() < 1.5, "width={}", run1.width);
    page1.finish_layout();

    // Dropping page1 leaves page2 holding the font (refcount 2 -> 1, still loaded).
    drop(page1);
    assert_eq!(added_font_count(&root), 1);
    let key2 = page2.resolve(&family, req);
    let run2 = page2.shape("mm", key2, 20.);
    assert!((run2.width - 36.).abs() < 1.5);

    // Replacing the face on page2 with different bytes immediately unloads the old bytes.
    assert!(page2.add_face("PageBrand", &face, Arc::clone(&narrow_bytes)));
    assert_eq!(added_font_count(&root), 1);
    let key2_narrow = page2.resolve(&family, req);
    let run2_narrow = page2.shape("mm", key2_narrow, 20.);
    assert!(
        (run2_narrow.width - 18.).abs() < 1.5,
        "narrow width={}",
        run2_narrow.width
    );

    // Dropping the last page unloads the remaining scoped font cleanly and evicts caches.
    drop(page2);
    drop(page3);
    assert_eq!(added_font_count(&root), 0);

    // Stale FontKey metrics/shaping after unload degrade safely without panicking.
    let _ = root.metrics(key1, 20.);
    let _ = root.shape("mm", key1, 20.);
}

fn font_table_count(measurer: &GpuiMeasurer) -> u64 {
    measurer
        .memory()
        .into_iter()
        .find_map(|(k, v)| (k == "fonts").then_some(v))
        .unwrap_or(0)
}

#[test]
fn repeated_scoped_page_font_cycles_do_not_grow_font_table() {
    let system = Arc::new(TextSystem::new(gpui_platform::current_text_system()));
    let root = Arc::new(GpuiMeasurer::new(Arc::clone(&system)));
    let bytes: Arc<[u8]> = minimal_ttf("VerveCycleFont", 600).into();
    let face = FaceDescriptors::default();
    let sys_family = ["sans-serif".to_owned()];
    let page_family = ["CycleBrand".to_owned()];
    let req = FontRequest::default();

    // Warm up system font resolution once before page cycling.
    let warm_page = Arc::clone(&root).for_page();
    let _ = warm_page.resolve(&sys_family, req);
    drop(warm_page);

    let mut counts = Vec::new();
    for _ in 0..5 {
        let page = Arc::clone(&root).for_page();
        assert!(page.add_face("CycleBrand", &face, Arc::clone(&bytes)));
        let _ = page.resolve(&sys_family, req);
        let k_page = page.resolve(&page_family, req);
        let _ = page.shape("mm", k_page, 16.);
        page.finish_layout();
        drop(page);
        assert_eq!(added_font_count(&root), 0);
        counts.push(font_table_count(&root));
    }
    assert_eq!(
        counts.first(),
        counts.last(),
        "repeated page font cycles must not leak fonts entries: {counts:?}"
    );
}

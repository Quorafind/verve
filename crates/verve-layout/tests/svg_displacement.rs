use resvg::{tiny_skia, usvg};

fn render(svg: &str) -> tiny_skia::Pixmap {
    let tree =
        usvg::Tree::from_data(svg.as_bytes(), &usvg::Options::default()).expect("有效的 SVG");
    let mut pixmap = tiny_skia::Pixmap::new(200, 200).expect("有效的画布");
    resvg::render(
        &tree,
        tiny_skia::Transform::identity(),
        &mut pixmap.as_mut(),
    );
    pixmap
}

fn assert_same_pixels(actual: &tiny_skia::Pixmap, expected: &tiny_skia::Pixmap) {
    let differences = actual
        .pixels()
        .iter()
        .zip(expected.pixels())
        .filter(|(actual_pixel, expected_pixel)| actual_pixel != expected_pixel);
    assert_eq!(differences.count(), 0, "像素必须匹配参考图");
}

#[test]
fn displacement_uses_independent_axes_under_non_uniform_scale() {
    let actual = render(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200">
        <filter id="f" filterUnits="userSpaceOnUse" x="0" y="0" width="200" height="200"
            color-interpolation-filters="sRGB">
          <feFlood flood-color="#ff0" result="map"/>
          <feDisplacementMap in="SourceGraphic" in2="map" scale="100"
              xChannelSelector="R" yChannelSelector="G"/>
        </filter>
        <g transform="scale(4,2)" filter="url(#f)">
          <rect x="75" y="100" width="25" height="50" fill="green"/>
        </g></svg>"##,
    );
    let expected = render(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200">
        <rect x="100" y="100" width="100" height="100" fill="green"/></svg>"#,
    );
    assert_same_pixels(&actual, &expected);
}

#[test]
fn displacement_preserves_source_at_offset_filter_origin() {
    let actual = render(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200">
        <filter id="wide" filterUnits="userSpaceOnUse" x="-60" y="-50" width="180" height="140">
          <feOffset dx="0" dy="0"/>
        </filter>
        <filter id="f" filterUnits="userSpaceOnUse" x="-30" y="-20" width="100" height="80">
          <feFlood flood-color="white" result="map"/>
          <feDisplacementMap in="SourceGraphic" in2="map" scale="0"/>
        </filter>
        <g transform="translate(60,50)" filter="url(#wide) url(#f)">
          <rect x="5" y="10" width="20" height="15" fill="green"/>
        </g></svg>"##,
    );
    let expected = render(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200">
        <rect x="65" y="60" width="20" height="15" fill="green"/></svg>"#,
    );
    assert_same_pixels(&actual, &expected);
}

#[test]
fn displacement_clips_an_oversized_filter_region_to_the_layer() {
    let actual = render(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200">
        <filter id="f" filterUnits="userSpaceOnUse" x="-500000" y="-500000"
            width="1000000" height="1000000" color-interpolation-filters="sRGB">
          <feFlood flood-color="white" result="map"/>
          <feDisplacementMap in="SourceGraphic" in2="map" scale="0"/>
        </filter>
        <g transform="scale(2,3)" filter="url(#f)">
          <rect x="10" y="20" width="30" height="15" fill="green"/>
        </g></svg>"##,
    );
    let expected = render(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200">
        <rect x="20" y="60" width="60" height="45" fill="green"/></svg>"#,
    );
    assert_same_pixels(&actual, &expected);
}

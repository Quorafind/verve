use super::{page, position_of};
use crate::common::{Laid, on_page};
use verve_dom::Rect;
use verve_layout::PaintItem;

const PICTURE: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAQAAAACCAYAAAB/qH1jAAAAEklEQVR4nGP4z8DwHxkzoAsAAA8hD/EEN8afAAAAAElFTkSuQmCC";

fn check_picture_clip(laid: &Laid, id: &str, expected: Rect, corners: [f32; 4]) {
    let list = laid.list();
    let node_id = laid.node(id);
    let at = position_of(
        &list.items,
        |item| matches!(item, PaintItem::Image { node, .. } if *node == node_id),
    );
    let Some(PaintItem::PushClip { bounds, radii }) =
        at.checked_sub(1).and_then(|i| list.items.get(i))
    else {
        panic!("missing content clip for {id}");
    };
    assert_eq!(*bounds, expected);
    assert_eq!(*radii, corners);
    assert!(matches!(list.items.get(at + 1), Some(PaintItem::PopClip)));
}

#[test]
fn inline_image_clips_cover_to_its_round_content_box() {
    on_page(|| {
        let laid = page(&format!(
            r#"<img id="avatar" style="width:32px;height:32px;object-fit:cover;border-radius:50%" src="{PICTURE}">
               <img id="badge" style="display:inline-block;width:30px;height:30px;border-radius:10%" src="{PICTURE}">"#
        ));
        let [x, y, _, _] = laid.rect("avatar");
        check_picture_clip(&laid, "avatar", Rect::new(x, y, 32., 32.), [16.; 4]);
        assert!(laid.items_of("avatar").iter().any(|item| matches!(
            item, PaintItem::Image { bounds, .. } if *bounds == Rect::new(x - 16., y, 64., 32.)
        )));
        let [x, y, _, _] = laid.rect("badge");
        check_picture_clip(&laid, "badge", Rect::new(x, y, 30., 30.), [3.; 4]);
    });
}

#[test]
fn block_image_scales_outer_corners_before_insetting_border_and_padding() {
    on_page(|| {
        let laid = page(&format!(
            r#"<img id="avatar" src="{PICTURE}" style="display:block;box-sizing:border-box;
                width:40px;height:40px;border:solid;border-width:1px 3px 5px 7px;
                padding:1px 1px 1px 1px;border-radius:100px">"#
        ));
        // 四边分别内缩 2、4、6、8 像素，每角取内缘的较小半径。
        check_picture_clip(
            &laid,
            "avatar",
            Rect::new(8., 2., 28., 32.),
            [12., 16., 14., 12.],
        );
    });
}

#[test]
fn changing_only_image_radius_adds_and_removes_its_clip() {
    on_page(|| {
        let mut laid = page(&format!(
            r#"<style>img {{ display:block;width:32px;height:32px }}</style>
               <img id="avatar" src="{PICTURE}"><img style="border-radius:50%">"#
        ));
        let round_clips = |laid: &Laid| {
            let list = laid.list();
            let rounded = |item: &&PaintItem| matches!(item, PaintItem::PushClip { radii, .. } if *radii != [0.; 4]);
            list.items.iter().filter(rounded).count()
        };
        assert_eq!(round_clips(&laid), 0);
        for radius in ["8px", "0px"] {
            laid.runtime
                .eval(&format!(
                    "document.getElementById('avatar').style.borderRadius = '{radius}'"
                ))
                .expect("radius changes");
            let update = laid.document.update();
            laid.engine.update(&update.snapshot, &update.changes);
            laid.snapshot = update.snapshot;
            if radius == "8px" {
                assert_eq!(round_clips(&laid), 1);
                check_picture_clip(&laid, "avatar", Rect::new(0., 0., 32., 32.), [8.; 4]);
            } else {
                assert_eq!(round_clips(&laid), 0);
            }
        }
    });
}

#[test]
fn replaced_flex_item_respects_cross_axis_minimum_over_maximum() {
    on_page(|| {
        let laid = page(
            r#"<div style="display:flex;width:10px">
                 <img id="conflicting" style="min-height:10px;max-height:5px"
                   src="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='100' height='100'/%3E">
               </div>
               <div style="display:flex;width:10px">
                 <img id="maximum" style="max-height:5px"
                   src="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='100' height='100'/%3E">
               </div>"#,
        );
        assert_eq!(laid.rect("conflicting")[2..], [10., 10.]);
        assert_eq!(laid.rect("maximum")[2..], [5., 5.]);
    });
}

#[test]
fn svg_without_intrinsic_ratio_keeps_its_default_height_suggestion() {
    on_page(|| {
        let laid = page(
            r#"<div style="display:flex;flex-direction:column;height:0;width:150px">
                 <img id="no-ratio" style="height:200px"
                   src="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg'/%3E">
               </div>"#,
        );
        assert_eq!(laid.rect("no-ratio")[2..], [150., 150.]);
    });
}

#[test]
fn svg_flex_suggestions_distinguish_viewbox_dimensions_and_percentages() {
    on_page(|| {
        let laid = page(
            r#"<style>.column { display:flex;flex-direction:column;height:0;width:150px }
                       img { height:200px }</style>
               <div class="column"><img id="viewbox"
                 src="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 200 100'/%3E"></div>
               <div class="column"><img id="dimensions"
                 src="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='200' height='100'/%3E"></div>
               <div class="column"><img id="percent"
                 src="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='100%25' height='100%25'/%3E"></div>
               <div class="column"><img id="percent-viewbox"
                 src="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='100%25' height='100%25' viewBox='0 0 200 100'/%3E"></div>"#,
        );
        assert_eq!(laid.rect("viewbox")[2..], [150., 75.]);
        assert_eq!(laid.rect("dimensions")[2..], [150., 75.]);
        assert_eq!(laid.rect("percent")[2..], [150., 150.]);
        assert_eq!(laid.rect("percent-viewbox")[2..], [150., 75.]);
    });
}

#[test]
fn changing_svg_source_updates_the_intrinsic_ratio_suggestion() {
    on_page(|| {
        let mut laid = page(
            r#"<div style="display:flex;flex-direction:column;height:0;width:150px">
                 <img id="changing" style="height:200px"
                   src="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 200 100'/%3E">
               </div>"#,
        );
        assert_eq!(laid.rect("changing")[2..], [150., 75.]);
        laid.runtime
            .eval("document.getElementById('changing').src = \"data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg'/%3E\"")
            .expect("source changes");
        let update = laid.document.update();
        laid.engine.update(&update.snapshot, &update.changes);
        laid.snapshot = update.snapshot;
        assert_eq!(laid.rect("changing")[2..], [150., 150.]);
    });
}

#[test]
fn flex_basis_transfers_to_the_intrinsic_image_ratio() {
    on_page(|| {
        let laid = page(
            r#"<div style="display:flex;flex-direction:column;height:10px">
                 <img id="ratio" style="min-width:0;min-height:0;flex:none;flex-basis:100px;align-self:flex-start"
                   src="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='100' height='100'/%3E">
               </div>"#,
        );
        assert_eq!(laid.rect("ratio")[2..], [100., 100.]);
    });
}

use super::page;
use crate::common::on_page;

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

use super::{on_page, page};

#[test]
fn positioned_grid_descendant_resolves_padding_in_its_own_area() {
    on_page(|| {
        let laid = page(
            r#"<style>
                 .item {position:absolute;inset:0 auto auto 0;padding:100%;width:0;height:0}
               </style>
               <div style="display:inline-grid;position:relative;grid-template:40px 20px/50px 20px">
                 <div style="grid-area:2/2">
                   <div id="open" class="item" style="grid-area:1/1"></div>
                   <div id="closed" class="item" style="grid-area:1/1/1/1"></div>
                   <div id="first" class="item" style="grid-area:1/1/2/2"></div>
                 </div>
                 <div id="span" style="position:absolute;grid-column:1/3;top:0;
                     padding-top:calc(50% + 2px);height:0"></div>
               </div>"#,
        );
        assert_eq!(laid.rect("open")[2..], [140., 140.]);
        assert_eq!(laid.rect("closed")[2..], [100., 100.]);
        assert_eq!(laid.rect("first")[2..], [100., 100.]);
        assert_eq!(laid.rect("span")[3], 37.);
    });
}

#[test]
fn intrinsic_grid_limits_use_the_entire_span_including_gutters() {
    on_page(|| {
        let laid = page(
            r#"<div style="display:grid;position:relative;width:400px;gap:10px;
                     grid-template-columns:40px 60px 70px;grid-template-rows:20px 50px">
                 <div id="span" style="grid-column:1/3;width:stretch"></div>
                 <div id="next" style="grid-column:3;width:stretch;max-width:50%"></div>
                 <div id="placed" style="position:absolute;grid-area:1/2/3/4;
                     width:stretch;height:stretch;inset:5px"></div>
               </div>"#,
        );
        assert_eq!(laid.rect("span")[2], 110.);
        assert_eq!(laid.rect("next")[2], 35.);
        assert_eq!(laid.rect("placed")[2..], [130., 70.]);
    });
}

#[test]
fn shrink_wrapped_flex_preserves_the_items_automatic_minimum() {
    on_page(|| {
        let laid = page(
            r#"<style>
                 .row{display:inline-flex}
                 .item{margin:5px;flex-basis:20px}
                 .child{width:100px;height:100px}
               </style>
               <div class="row" id="auto"><div class="item"><div class="child"></div></div></div>
               <div class="row" id="sized"><div class="item" style="width:20px">
                 <div class="child"></div>
               </div></div>"#,
        );
        assert_eq!(laid.rect("auto")[2], 110.);
        assert_eq!(laid.rect("sized")[2], 30.);
    });
}

#[test]
fn ratio_only_image_transfers_minimum_size_into_flex_and_grid_contributions() {
    on_page(|| {
        let laid = page(
            r#"<style>
                 .row {display:flex;width:320px}
                 .grid {display:grid;grid-template-columns:auto 1fr;width:320px}
               </style>
               <div class="row"><div id="flex-wrapper"><img id="flex" style="min-height:30px"
                 src="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 100 50'/%3E"></div><div>Text</div></div>
               <div class="grid"><div id="grid-wrapper"><img id="grid" style="min-height:50px"
                 src="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 90 30'/%3E"></div><div>Text</div></div>
               <div class="row"><div><img id="empty"
                 src="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 100 50'/%3E"></div></div>
               <div style="width:180px"><img id="fill"
                 src="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 100 50'/%3E"></div>
               <div class="row"><div><img id="sized" style="max-height:20px"
                 src="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='120' height='60'/%3E"></div></div>"#,
        );
        assert_eq!(laid.rect("flex-wrapper")[2], 60.);
        assert_eq!(laid.rect("flex")[2..], [60., 30.]);
        assert_eq!(laid.rect("grid-wrapper")[2], 150.);
        assert_eq!(laid.rect("grid")[2..], [150., 50.]);
        assert_eq!(laid.rect("empty")[2..], [0., 0.]);
        assert_eq!(laid.rect("fill")[2..], [180., 90.]);
        assert_eq!(laid.rect("sized")[2..], [40., 20.]);
    });
}

#[test]
fn percentage_minimum_follows_the_resolved_intrinsic_parent() {
    on_page(|| {
        let laid = page(
            r#"<div id="parent" style="width:fit-content;min-width:100px">
                <div id="child" style="width:fit-content;min-width:100%;height:10px"></div>
               </div>"#,
        );
        assert_eq!(laid.rect("parent")[2], 100.);
        assert_eq!(laid.rect("child")[2], 100.);
    });
}

#[test]
fn shrink_wrapped_fit_content_limits_respect_the_available_width() {
    on_page(|| {
        let laid = page(
            r#"<style>
                 .float{float:left;clear:both;border:3px solid;padding:2px}
                 .float span{display:inline-block;width:60px}
               </style>
               <div style="width:100px">
                 <div id="minimum" class="float"><div style="width:0;min-width:fit-content"><span></span><wbr><span></span></div></div>
                 <div id="maximum" class="float"><div style="width:200px;max-width:fit-content"><span></span><wbr><span></span></div></div>
               </div>"#,
        );
        assert_eq!(laid.rect("minimum")[2], 100.);
        assert_eq!(laid.rect("maximum")[2], 100.);
    });
}

#[test]
fn flex_main_minimum_skips_unneeded_content_but_preserves_auto() {
    on_page(|| {
        let laid = page(
            r#"<style>
                 .row, .column { display: flex; width: 80px; height: 80px }
                 .column { flex-direction: column }
                 .item { flex: 0 1 120px }
                 .content { width: 140px; height: 140px }
               </style>
               <div class="row"><div id="zero" class="item" style="min-width:0"><div class="content"></div></div></div>
               <div class="row"><div id="hidden" class="item" style="overflow:hidden"><div class="content"></div></div></div>
               <div class="row"><div id="auto-x" class="item"><div class="content"></div></div></div>
               <div class="column"><div id="minimum" class="item" style="min-height:100px"><div class="content"></div></div></div>
               <div class="column"><div id="auto-y" class="item"><div class="content"></div></div></div>"#,
        );
        assert_eq!(laid.rect("zero")[2], 80.);
        assert_eq!(laid.rect("hidden")[2], 80.);
        assert_eq!(laid.rect("auto-x")[2], 140.);
        assert_eq!(laid.rect("minimum")[3], 100.);
        assert_eq!(laid.rect("auto-y")[3], 140.);
    });
}

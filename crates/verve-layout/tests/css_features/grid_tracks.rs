use super::{on_page, page};

#[test]
fn inline_grid_repeats_use_the_final_shrink_to_fit_width() {
    on_page(|| {
        let laid = page(
            r#"<style>
                 .grid { display:inline-grid; min-width:20px; min-height:20px;
                         grid-template-rows:repeat(auto-fit,9px); padding:2px }
               </style>
               <div id="fit" class="grid" style="grid-template-columns:repeat(auto-fit,9px)"></div>
               <div id="fill" class="grid" style="grid-template-columns:repeat(auto-fill,9px)"></div>"#,
        );
        let fit = laid.engine.resolved_layout(laid.node("fit")).expect("fit");
        let fill = laid
            .engine
            .resolved_layout(laid.node("fill"))
            .expect("fill");
        assert_eq!(laid.rect("fit")[2], 24.);
        assert_eq!(laid.rect("fill")[2], 31.);
        assert_eq!(
            fit.grid_columns.map(|tracks| tracks.sizes),
            Some(vec![0.; 2])
        );
        assert_eq!(fit.grid_rows.map(|tracks| tracks.sizes), Some(vec![0.; 3]));
        assert_eq!(
            fill.grid_columns.map(|tracks| tracks.sizes),
            Some(vec![9.; 3])
        );
    });
}

#[test]
fn auto_repeat_keeps_percentage_limits_during_intrinsic_measurement() {
    on_page(|| {
        let laid = page(
            r#"<style>
                 .grid { display:grid; grid:repeat(auto-fill,50px) / repeat(auto-fill,100px);
                         max-width:50%; max-height:80% }
                 .grid > div { grid-column:-2; grid-row:-2 }
               </style>
               <div style="width:600px;height:250px">
                 <div class="grid" id="min" style="width:min-content"><div id="last"></div></div>
                 <div class="grid" id="max" style="width:max-content;max-width:calc(50% + 100px)"></div>
               </div>"#,
        );
        laid.expect_rects(&[
            ("min", [0., 0., 300., 200.]),
            ("last", [200., 150., 100., 50.]),
            ("max", [0., 200., 400., 200.]),
        ]);
    });
}

#[test]
fn auto_repeat_recounts_rows_when_the_percentage_height_basis_changes() {
    on_page(|| {
        let mut laid = page(
            r#"<div id="outer" style="width:max-content;height:200px">
                 <div style="display:grid;grid-auto-flow:column;grid-template-rows:repeat(auto-fill,100px);
                             grid-auto-columns:50px;max-height:100%">
                   <div></div><div></div><div></div><div id="last"></div>
                 </div>
               </div>"#,
        );
        assert_eq!(laid.rect("outer")[2], 100.);
        crate::common::incremental::run(
            &mut laid.runtime,
            "document.getElementById('outer').style.height = '400px'",
        );
        let update = laid.document.update();
        laid.engine.update(&update.snapshot, &update.changes);
        assert_eq!(laid.rect("outer")[2], 50.);
        assert_eq!(laid.rect("last"), [0., 300., 50., 100.]);
    });
}

#[test]
fn vertical_grid_item_percent_padding_uses_the_area_inline_size() {
    on_page(|| {
        let laid = page(
            r#"<div style="display:grid;writing-mode:vertical-lr;height:500px;grid-template-columns:100px">
                 <div id="item" style="padding-left:50%;font:10px/1 sans-serif">X</div>
                 <div id="next" style="width:10px"></div>
               </div>"#,
        );
        assert_eq!(laid.rect("item")[2], 60.);
        assert_eq!(laid.rect("next")[0], 60.);
    });
}

#[test]
fn grid_container_line_pseudos_do_not_size_anonymous_items() {
    on_page(|| {
        let laid = page(
            r#"<style>
                 .grid { display:grid; line-height:20px }
                 #line::first-line { line-height:100px }
                 #letter::first-letter { font-size:100px;line-height:100px }
               </style>
               <div class="grid" id="line">Text</div>
               <div class="grid" id="letter">Text</div>"#,
        );
        assert_eq!(laid.rect("line")[3], 20.);
        assert_eq!(laid.rect("letter")[3], 20.);
    });
}

#[test]
fn fit_content_calc_limits_growth_without_clamping_automatic_minimum() {
    on_page(|| {
        let laid = page(
            r#"<div style="width:calc(90% + 1px)"></div>
               <div style="display:grid;height:300px;grid-auto-rows:fit-content(calc(10% + 5px))">
                 <div id="limited" style="min-height:0"><div style="height:100px"></div></div>
                 <div id="automatic"><div style="height:100px"></div></div>
               </div>
               <div style="display:grid;height:300px;grid-auto-rows:fit-content(calc(20% + 5px))">
                 <div id="other" style="min-height:0"><div style="height:100px"></div></div>
               </div>"#,
        );
        assert_eq!(laid.rect("limited")[3], 35.);
        assert_eq!(laid.rect("automatic")[3], 100.);
        assert_eq!(laid.rect("other")[3], 65.);
    });
}

#[test]
fn second_pass_remeasures_every_orthogonal_item_in_a_track() {
    on_page(|| {
        let laid = page(
            r#"<style>
                 .grid { display:grid; width:250px; height:250px; font:20px/1 sans-serif }
                 .grid > div { writing-mode:vertical-lr }
               </style>
               <div class="grid">
                 <div id="first" style="grid-column:1;margin-right:10px;align-self:start">XX X</div>
                 <div style="grid-column:2;margin-bottom:20px;justify-self:start">XX X</div>
                 <div style="grid-column:1;place-self:start">XX X</div>
                 <div id="last" style="grid-column:2;margin-right:20px;margin-bottom:10px">XX X</div>
               </div>"#,
        );
        assert_eq!(laid.rect("first")[2], 110.);
        assert_eq!(laid.rect("last")[0], 120.);
        assert_eq!(laid.rect("last")[2], 110.);
    });
}

#[test]
fn inline_grid_intrinsic_width_remeasures_orthogonal_content_after_row_sizing() {
    on_page(|| {
        let laid = page(
            r#"<style>
                 .grid { display:inline-grid; height:60px; font:20px/1 sans-serif }
                 .grid > div { writing-mode:vertical-lr }
               </style>
               <div id="auto" class="grid"><div>XXX XX X XXX XX X</div></div>
               <div id="flex" class="grid" style="grid-template-rows:minmax(40px,1fr)"><div>XXX XX X XXX XX X</div></div>
               <div id="fixed" class="grid" style="grid-template-rows:minmax(40px,80px)"><div>XXX XX X XXX XX X</div></div>
               <div id="limited" class="grid" style="grid-template-rows:minmax(auto,40px)"><div>XXX XX X XXX XX X</div></div>"#,
        );
        assert_eq!(laid.rect("auto")[2], 60.);
        assert_eq!(laid.rect("flex")[2], 60.);
        assert_eq!(laid.rect("fixed")[2], 60.);
        assert_eq!(laid.rect("limited")[2], 80.);
    });
}

#[test]
fn automatic_minimum_clamps_the_outer_size_but_keeps_box_edges() {
    on_page(|| {
        let laid = page(
            r#"<style>
                 .grid { display:grid; grid-auto-rows:minmax(auto,40px); }
                 .tall { height:100px }
               </style>
               <div class="grid">
                 <div id="margin" style="margin:5px"><div class="tall"></div></div>
                 <div id="padding" style="padding:25px 0"></div>
                 <div id="border" style="box-sizing:border-box;height:10px;border:30px solid"></div>
                 <div id="explicit" style="min-height:70px"></div>
               </div>"#,
        );
        assert_eq!(laid.rect("margin")[3], 30.);
        assert_eq!(laid.rect("padding")[3], 50.);
        assert_eq!(laid.rect("border")[3], 60.);
        assert_eq!(laid.rect("explicit")[1], 150.);
        assert_eq!(laid.rect("explicit")[3], 70.);
    });
}

#[test]
fn minimum_wins_when_flexible_rows_exceed_the_maximum() {
    on_page(|| {
        let laid = page(
            r#"<div style="display:grid;grid-template-rows:1fr 1fr;min-height:200px;max-height:100px">
                 <div style="height:120px"></div><div id="remaining"></div>
               </div>"#,
        );
        assert_eq!(laid.rect("remaining")[3], 80.);
    });
}

#[test]
fn larger_spans_grow_only_the_unconstrained_tracks_first() {
    on_page(|| {
        let laid = page(
            r#"<div style="display:grid;grid-template-columns:repeat(4,auto);width:350px">
                 <div style="grid-column:1/3;width:100px"></div>
                 <div id="second" style="grid-column:2/5;width:300px"></div>
                 <div id="last" style="grid-column:4"></div>
               </div>"#,
        );
        assert_eq!(laid.rect("second")[0], 50.);
        assert_eq!(laid.rect("last")[2], 125.);
    });
}

#[test]
fn cyclic_minimum_retains_the_fixed_part_of_calc() {
    on_page(|| {
        let laid = page(
            r#"<div style="display:grid;width:50px;height:50px">
                 <div id="item" style="min-width:calc(100% + 50px)">
                   <div style="width:120px"></div>
                 </div>
               </div>"#,
        );
        assert_eq!(laid.rect("item")[2], 100.);
    });
}

#[test]
fn auto_row_stretches_after_percentage_resolves_against_intrinsic_height() {
    on_page(|| {
        let laid = page(
            r#"<div id="grid" style="display:grid;grid-template-rows:auto 60%">
                 <div id="first"><div style="height:25px"></div></div>
                 <div id="second"><div style="height:50px"></div></div>
               </div>"#,
        );
        assert_eq!(laid.rect("grid")[3], 75.);
        assert_eq!(laid.rect("first")[3], 30.);
        assert_eq!(laid.rect("second")[3], 45.);
    });
}

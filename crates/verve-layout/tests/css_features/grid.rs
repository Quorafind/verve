use super::{on_page, page};

#[test]
fn abspos_area_skips_collapsed_auto_fit_gutters_on_both_edges() {
    on_page(|| {
        let laid = page(
            r#"<style>
                 .grid { display:grid; position:relative; width:250px;
                         grid:10px / repeat(auto-fit,30px) 50px; gap:5px }
                 .flow { grid-column:2/4 }
                 .abs { position:absolute; inset:0; grid-column:2/5 }
               </style>
               <div class="grid">
                 <div class="flow"></div><div class="abs" id="end"></div>
                 <div class="abs" id="start" style="grid-column:4/-1"></div>
               </div>
               <div class="grid" dir="rtl">
                 <div class="flow"></div><div class="abs" id="rtl"></div>
               </div>"#,
        );
        laid.expect_rects(&[
            ("end", [0., 0., 65., 10.]),
            ("start", [70., 0., 50., 10.]),
            ("rtl", [185., 10., 65., 10.]),
        ]);
    });
}

#[test]
fn named_span_fallback_stays_on_its_search_side() {
    on_page(|| {
        let laid = page(
            r#"<style>
                body { margin:0 }
                #grid { display:grid; grid-template-columns:50px 100px; grid-template-rows:20px;
                        grid-auto-columns:10px; grid-auto-rows:10px }
                #item { grid-column:span missing / 2 missing; grid-row:1 }
               </style>
               <div id="grid"><div id="item"></div></div>"#,
        );
        laid.expect_rects(&[("item", [0., 0., 180., 20.])]);
    });
}

#[test]
fn stretch_resolves_auto_axes_before_transferring_aspect_ratio() {
    on_page(|| {
        let laid = page(
            r#"<style>
                 .grid { display:grid; grid-template:80px / 150px; }
                 .item { aspect-ratio:2; justify-self:stretch; align-self:stretch; }
                 #center { justify-self:center; align-self:center; width:60px; }
               </style>
               <div class="grid"><div class="item" id="stretch"></div></div>
               <div class="grid"><div class="item" id="center"></div></div>"#,
        );
        laid.expect_rects(&[
            ("stretch", [0., 0., 150., 80.]),
            ("center", [45., 105., 60., 30.]),
        ]);
    });
}

#[test]
fn replaced_grid_items_respect_stretch_and_explicit_sizes() {
    on_page(|| {
        let picture = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAQAAAACCAYAAAB/qH1jAAAAEklEQVR4nGP4z8DwHxkzoAsAAA8hD/EEN8afAAAAAElFTkSuQmCC";
        let laid = page(&format!(
            r#"<style>
                 .grid {{ display:grid; grid-template:80px / 150px; }}
                 .stretch {{ justify-self:stretch; align-self:stretch; }}
                 .start {{ justify-self:start; align-self:start; }}
               </style>
               <div class="grid"><img id="stretch" class="stretch" src="{picture}"></div>
               <div class="grid"><img id="start" class="start" src="{picture}"></div>
               <div class="grid"><img id="fixed" class="stretch" width="30" height="20" src="{picture}"></div>"#
        ));
        laid.expect_rects(&[
            ("stretch", [0., 0., 150., 80.]),
            ("start", [0., 80., 4., 2.]),
            ("fixed", [0., 160., 30., 20.]),
        ]);
    });
}

#[test]
fn flexible_tracks_include_outer_baseline_contributions() {
    on_page(|| {
        let laid = page(
            r#"<style>
                 #flex { grid-template-columns:50px 100px;
                         align-items:baseline; font:30px/1 sans-serif }
                 #outer, #flex { display:grid; grid-template-rows:minmax(0,1fr) }
                 #percent { height:50% }
                 #tall { writing-mode:vertical-lr; height:80px }
                 #margin { height:20px; margin:6px 0 10px }
               </style>
               <div id="flex">
                 <div id="percent">A</div><div id="tall">A</div>
               </div>
               <div id="outer"><div id="margin"></div></div>"#,
        );
        laid.expect_rects(&[
            ("flex", [0., 0., 800., 86.]),
            ("percent", [0., 56., 50., 43.]),
            ("outer", [0., 86., 800., 36.]),
        ]);
    });
}

#[test]
fn orthogonal_baselines_contribute_to_intrinsic_columns() {
    on_page(|| {
        let laid = page(
            r#"<style>
                .grid { display:grid; width:max-content; justify-items:baseline;
                        text-orientation:sideways; font:20px/1 sans-serif }
                .grid > div { height:60px }
                .small, .large { writing-mode:vertical-lr; padding-left:5px }
                .large { font-size:60px }
                #mixed { text-orientation:mixed }
                #mixed > div { writing-mode:vertical-rl }
               </style>
               <div class="grid" id="turned">
                 <div id="parallel" style="width:70px"></div>
                 <div class="small" id="small">A</div>
                 <div class="large" id="large">A</div>
               </div>
               <div class="grid" id="mixed">
                 <div class="small" id="upright">A</div>
                 <div class="large">A</div>
               </div>"#,
        );
        laid.expect_rects(&[
            ("turned", [0., 0., 87., 180.]),
            ("parallel", [17., 0., 70., 60.]),
            ("small", [8., 60., 25., 60.]),
            ("large", [0., 120., 65., 60.]),
            ("upright", [20., 180., 25., 60.]),
        ]);
    });
}

#[test]
fn synthesized_baselines_only_limit_wrapping_when_shared() {
    on_page(|| {
        let laid = page(
            r#"<style>
                 .grid { display:grid; grid-template-columns:100px 100px;
                         align-items:baseline; font:20px/1 sans-serif }
                 .vertical { writing-mode:vertical-lr }
                 #natural { padding-bottom:10px }
                 #cyclic { height:50% }
               </style>
               <div class="grid" id="shared">
                 <div id="natural">A</div><div class="vertical">AAAA AA AA</div>
               </div>
               <div class="grid" id="alone">
                 <div class="vertical" id="cyclic">A</div><div class="vertical">AAAA AA AA</div>
               </div>"#,
        );
        laid.expect_rects(&[
            ("shared", [0., 0., 800., 54.]),
            ("alone", [0., 54., 800., 100.]),
        ]);
    });
}

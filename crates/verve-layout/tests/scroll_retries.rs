//! 用独立的经典滚动条触发每轮完整计算，对照延后计算的结果。
mod common;

use common::{lay_out, on_page};

#[test]
fn retries_preserve_clipped_overflow_and_inline_static_positions() {
    on_page(|| {
        let scene = r#"<style>
            #box { width:100px; height:100px; overflow:auto }
            #clip { width:100px; height:100px; overflow:clip; overflow-clip-margin:10px }
            #child { width:200px; height:200px; position:relative; top:-50px; left:-50px }
            #text { position:relative; overflow:hidden; width:80px; height:24px;
                    white-space:nowrap; padding:2px 9px 5px 4px }
            #abs { position:absolute; width:10px; height:9px }
            #ratio { width:120px; aspect-ratio:3 / 2 }
            #intrinsic { width:max-content }
        </style>
        <div id="box"><div id="clip"><div id="child"></div></div></div>
        <div id="text"><div>long text with a static position<span id="abs"></span></div></div>
        <div id="intrinsic"><div id="ratio"></div></div>"#;
        let deferred = lay_out(scene, "");
        let eager = lay_out(
            &format!(
                "{scene}<div style='width:40px;height:40px;overflow:scroll;scrollbar-width:thin'></div>"
            ),
            "",
        );
        assert_eq!(
            deferred.engine.scroll_extent(deferred.node("box")),
            Some([110.; 2])
        );
        for id in ["box", "clip", "child", "text", "abs", "ratio", "intrinsic"] {
            assert_eq!(deferred.rect(id), eager.rect(id), "{id}");
            assert_eq!(
                deferred.engine.scroll_extent(deferred.node(id)),
                eager.engine.scroll_extent(eager.node(id)),
                "{id}"
            );
        }
    });
}

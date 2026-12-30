//! 将增量视觉平移与重新布局后的绘制、裁剪和命中逐帧对照。

mod common;

use common::incremental::{engine, run, same};
use common::{Laid, lay_out, on_page};
use verve_dom::Changes;

fn scene() -> Laid {
    lay_out(
        r#"<style>
            body { margin:0 }
            #clip { width:160px; height:100px; overflow:hidden; background:silver }
            #card { width:100px; height:60px; background:red }
            #child { width:40px; height:20px; background:blue }
            #sibling { width:60px; height:30px; background:green }
        </style>
        <div id="clip"><div id="card"><div id="child"></div></div><div id="sibling"></div></div>"#,
        "const parentStyle=document.getElementById('card').style;
         const childStyle=document.getElementById('child').style;",
    )
}

fn compare(page: &mut Laid, script: &str, deferred: bool) {
    run(&mut page.runtime, script);
    let update = page.document.update();
    let mut fresh = engine();
    fresh.update(&update.snapshot, &Changes::default());
    if deferred {
        page.engine
            .update_geometry(&update.snapshot, &update.changes);
        assert_eq!(
            page.engine.rect(page.node("child")),
            fresh.rect(page.node("child"))
        );
        page.engine.ensure_display_list();
    } else {
        page.engine.update(&update.snapshot, &update.changes);
    }
    same(&page.engine, &fresh).unwrap_or_else(|why| panic!("{script}: {why}"));
    for (x, y) in [(5., 5.), (120., 25.), (150., 25.), (165., 25.), (5., 65.)] {
        assert_eq!(
            page.engine.hit_test(x, y),
            fresh.hit_test(x, y),
            "{script} at {x},{y}"
        );
    }
    page.snapshot = update.snapshot;
}

#[test]
fn nested_translations_enter_move_and_leave_a_clipped_stacking_context() {
    on_page(|| {
        for deferred in [false, true] {
            let mut page = scene();
            let sibling = page.rect("sibling");
            compare(
                &mut page,
                "parentStyle.translate='110% 20px'; childStyle.transform='translateX(75%)'",
                deferred,
            );
            page.expect_rects(&[("child", [140., 20., 40., 20.])]);
            page.expect_hits(&[(150., 25., "child"), (120., 25., "card")]);
            compare(
                &mut page,
                "parentStyle.translate='1.25px 0px'; childStyle.transform='translate(13.5px,2px)'",
                deferred,
            );
            compare(
                &mut page,
                "childStyle.transform='none'; parentStyle.translate='none'",
                deferred,
            );
            page.expect_rects(&[("child", [0., 0., 40., 20.])]);
            assert_eq!(page.rect("sibling"), sibling);
        }
    });
}

#[test]
fn non_translation_and_scroll_changes_match_fresh_placement() {
    on_page(|| {
        let mut page = scene();
        compare(&mut page, "parentStyle.transform='scale(1.25)'", false);
        compare(&mut page, "childStyle.translate='3px 4px'", true);
        compare(&mut page, "parentStyle.transform='translateX(10px)'", false);
        compare(&mut page, "parentStyle.width='350px'", false);
        compare(
            &mut page,
            "document.getElementById('clip').scrollLeft=20; childStyle.translate='80px 0px'",
            true,
        );
    });
}

#[test]
fn changing_a_static_ancestors_transform_rebinds_absolute_descendants() {
    on_page(|| {
        for deferred in [false, true] {
            let mut page = scene();
            // 外层定位盒宽 160，静态父盒宽 100。变换建立/移除包含块时，
            // left:50% 必须按新的宽度计算，不能只把原位置平移。
            compare(
                &mut page,
                "document.getElementById('clip').style.position='relative';
                 childStyle.position='absolute'; childStyle.left='50%'; childStyle.top='20px'",
                false,
            );
            page.expect_rects(&[("child", [80., 20., 40., 20.])]);
            for _ in 0..2 {
                compare(
                    &mut page,
                    "parentStyle.transform='translateX(10px)'",
                    deferred,
                );
                page.expect_rects(&[("child", [60., 20., 40., 20.])]);
                page.expect_hits(&[(65., 25., "child")]);
                compare(&mut page, "parentStyle.transform='none'", deferred);
                page.expect_rects(&[("child", [80., 20., 40., 20.])]);
                page.expect_hits(&[(115., 25., "child")]);
            }
        }
    });
}

#[test]
fn offscreen_translations_keep_unrelated_transforms_and_return_inside_the_clip() {
    on_page(|| {
        for deferred in [false, true] {
            let mut page = scene();
            compare(
                &mut page,
                "document.getElementById('sibling').style.transform='rotate(3deg)'",
                false,
            );
            let sibling = page.rect("sibling");
            for dx in [2400, 1700, 100, 30] {
                compare(
                    &mut page,
                    &format!("parentStyle.transform='translateX({dx}px)'"),
                    deferred,
                );
                assert_eq!(page.rect("sibling"), sibling);
                page.expect_rects(&[("child", [dx as f32, 0., 40., 20.])]);
            }
            page.expect_hits(&[(35., 5., "child")]);
            // 从非平移恢复为平移时，需要同时移除旧的变换条目。
            compare(&mut page, "childStyle.transform='rotate(20deg)'", deferred);
            compare(
                &mut page,
                "childStyle.transform='translateX(10px)'",
                deferred,
            );
            page.expect_hits(&[(45., 5., "child")]);
        }
    });
}

#[test]
fn plain_descendants_keep_the_nearest_enclosing_clip() {
    on_page(|| {
        let mut page = lay_out(
            r#"<style>
                body { margin:0 }
                #card { overflow:hidden; width:45px; height:40px }
                #a, #b, #child { width:100px; height:30px }
                #child { background:blue }
            </style>
            <div id="card"><div id="a"><div id="b"><div id="child"></div></div></div></div>"#,
            "const parentStyle=document.getElementById('card').style",
        );
        for script in [
            "parentStyle.transform='translateX(5000px)'",
            "parentStyle.transform='translateX(10px)'",
        ] {
            compare(&mut page, script, true);
        }
        page.expect_hits(&[(30., 10., "child")]);
        assert_ne!(page.engine.hit_test(60., 10.), Some(page.node("child")));
    });
}
